//! Experimental hybrid image, regular files only. Not a flash/install/update
//! format: the upstream BIOS stage 1 reads MBR slot 0, and stage 2 expects a
//! 0x20 entry immediately followed by FAT. Preserve the existing GPT p1-p4
//! and the padded UEFI kernel; append the unmodified BIOS payload as p5-p6.
//! See docs/PLAN-LEGACY-HARDWARE.md for the unsupported operations.
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::Command;

use gptdisk::{self as gpt, Guid, Header};

const SECTOR: u64 = 512;
const ALIGN: u64 = 2048;
const MBR_LIMIT: u64 = 1u64 << 32;
type Result<T> = std::result::Result<T, String>;

fn err(e: impl std::fmt::Display) -> String { e.to_string() }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Extent { first: u64, count: u64 }

impl Extent {
    fn end(self) -> Result<u64> {
        if self.count == 0 { return Err("empty extent".into()); }
        self.first.checked_add(self.count).ok_or_else(|| "extent overflow".into())
    }
    fn last(self) -> Result<u64> { Ok(self.end()? - 1) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    stage2: Extent,
    fat: Extent,
    disk_sectors: u64,
    backup_entries: u64,
}

fn aligned(value: u64) -> Result<u64> {
    Ok(value.checked_add(ALIGN - 1).ok_or("alignment overflow")? / ALIGN * ALIGN)
}

fn plan(old_sectors: u64, stage2: u64, fat: u64, entries_sectors: u64) -> Result<Layout> {
    if old_sectors < 68 || entries_sectors == 0 || stage2 == 0 || fat == 0 {
        return Err("invalid source geometry".into());
    }
    let stage2 = Extent { first: aligned(old_sectors)?, count: stage2 };
    let fat = Extent { first: aligned(stage2.end()?)?, count: fat };
    let backup_entries = fat.end()?;
    let disk_sectors = backup_entries.checked_add(entries_sectors)
        .and_then(|n| n.checked_add(1)).ok_or("disk size overflow")?;
    if disk_sectors > MBR_LIMIT { return Err("hybrid image exceeds 32-bit MBR LBA".into()); }
    Ok(Layout { stage2, fat, disk_sectors, backup_entries })
}

fn read_at(file: &mut File, lba: u64, buf: &mut [u8]) -> Result<()> {
    file.seek(SeekFrom::Start(lba.checked_mul(SECTOR).ok_or("LBA overflow")?)).map_err(err)?;
    file.read_exact(buf).map_err(err)
}

fn write_at(file: &mut File, lba: u64, buf: &[u8]) -> Result<()> {
    file.seek(SeekFrom::Start(lba.checked_mul(SECTOR).ok_or("LBA overflow")?)).map_err(err)?;
    file.write_all(buf).map_err(err)
}

fn sectors(file: &File) -> Result<u64> {
    let m = file.metadata().map_err(err)?;
    if !m.is_file() || m.len() == 0 || m.len() % SECTOR != 0 {
        return Err("expected non-empty sector-aligned regular image file".into());
    }
    Ok(m.len() / SECTOR)
}

fn entry(mbr: &[u8; 512], slot: usize) -> &[u8] {
    &mbr[446 + 16 * slot..462 + 16 * slot]
}
fn extent(e: &[u8]) -> Extent {
    Extent {
        first: u32::from_le_bytes(e[8..12].try_into().unwrap()) as u64,
        count: u32::from_le_bytes(e[12..16].try_into().unwrap()) as u64,
    }
}
fn signature(mbr: &[u8; 512]) -> bool { mbr[510..512] == [0x55, 0xaa] }
fn empty(e: &[u8]) -> bool { e.iter().all(|&b| b == 0) }

fn bios_extents(mbr: &[u8; 512], size: u64) -> Result<(Extent, Extent)> {
    // Exact layout from bootloader 0.11.15 src/mbr.rs. Do not treat arbitrary
    // MBR images as bootloader binaries or accept unexpected partitions.
    let a = entry(mbr, 0);
    let b = entry(mbr, 1);
    if !signature(mbr) || a[0] != 0x80 || a[4] != 0x20
        || b[0] != 0x80 || b[4] != 0x0c
        || !empty(entry(mbr, 2)) || !empty(entry(mbr, 3))
    {
        return Err("unexpected bootloader 0.11.15 BIOS MBR".into());
    }
    let stage2 = extent(a);
    let fat = extent(b);
    if stage2.first != 1 || stage2.count > 1024
        || stage2.end()? != fat.first || fat.end()? != size
    {
        return Err("invalid BIOS payload bounds".into());
    }
    Ok((stage2, fat))
}

fn put_mbr_entry(mbr: &mut [u8; 512], slot: usize, active: bool, tag: u8, span: Extent) -> Result<()> {
    let first = u32::try_from(span.first).map_err(err)?;
    let count = u32::try_from(span.count).map_err(err)?;
    if span.end()? > MBR_LIMIT { return Err("MBR entry exceeds address space".into()); }
    let off = 446 + slot * 16;
    let e = &mut mbr[off..off+16];
    e.fill(0);
    e[0] = if active { 0x80 } else { 0 };
    // CHS saturated; bootloader uses INT 13h extended LBA reads.
    e[1..4].copy_from_slice(&[0xfe, 0xff, 0xff]);
    e[4] = tag;
    e[5..8].copy_from_slice(&[0xfe, 0xff, 0xff]);
    e[8..12].copy_from_slice(&first.to_le_bytes());
    e[12..16].copy_from_slice(&count.to_le_bytes());
    Ok(())
}

fn hybrid_mbr(bios: &[u8; 512], layout: Layout) -> Result<[u8; 512]> {
    let mut mbr = *bios;
    mbr[446..510].fill(0);
    // Upstream stage 1 uses slot 0, not the first active entry. Stage 2
    // locates type 0x20 then consumes the NEXT slot as its FAT partition.
    put_mbr_entry(&mut mbr, 0, true, 0x20, layout.stage2)?;
    put_mbr_entry(&mut mbr, 1, true, 0x0c, layout.fat)?;
    // The protective range covers the original GPT and all p1-p4, stopping
    // before the aliases. This is intentionally a hybrid, not a pure PMBR.
    put_mbr_entry(&mut mbr, 2, false, 0xee,
        Extent { first: 1, count: layout.stage2.first - 1 })?;
    Ok(mbr)
}

struct Table {
    header: Header,
    entries: Vec<u8>,
    backup: Header,
}

fn read_table(file: &mut File, size: u64) -> Result<Table> {
    let mut p = [0; 512];
    let mut b = [0; 512];
    let end = size.checked_sub(1).ok_or("empty GPT")?;
    read_at(file, 1, &mut p)?;
    read_at(file, end, &mut b)?;
    let header = gpt::validate_header(&p, size, 1).map_err(err)?;
    let backup = gpt::validate_header(&b, size, end).map_err(err)?;
    let mut entries = vec![0; header.entries_sectors() as usize * 512];
    let mut mirror = vec![0; backup.entries_sectors() as usize * 512];
    read_at(file, header.entries_lba, &mut entries)?;
    read_at(file, backup.entries_lba, &mut mirror)?;
    gpt::validate_entries(&p, &header, &entries).map_err(err)?;
    gpt::validate_entries(&b, &backup, &mirror).map_err(err)?;
    gpt::validate_mirror(&header, &entries, &backup, &mirror).map_err(err)?;
    Ok(Table { header, entries, backup })
}

const ESP: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
const LINUX: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";
const DATA: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";
const BIOS_BOOT: &str = "21686148-6449-6E6F-744E-656564454649";

fn live_esp(table: &Table) -> Result<u64> {
    if table.header.num_entries < 6 || gpt::used_count(&table.entries, &table.header) != 4 {
        return Err("expected exactly four live GPT partitions".into());
    }
    for (i, kind) in [ESP, LINUX, LINUX, DATA].iter().enumerate() {
        let e = gpt::entry(&table.entries, &table.header, i).ok_or("missing live GPT entry")?;
        if gpt::entry_type(e) != Guid::parse(kind).unwrap() {
            return Err(format!("unexpected live partition type p{}", i+1));
        }
    }
    Ok(gpt::entry_first_lba(gpt::entry(&table.entries, &table.header, 0).unwrap()))
}

fn new_guid() -> Result<Guid> {
    // Host-only GPT identifiers. Not a source of entropy for the guest.
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).map_err(err)?;
    bytes[7] = (bytes[7] & 15) | 0x40;
    bytes[8] = (bytes[8] & 63) | 0x80;
    Ok(Guid(bytes))
}

fn add_partition(table: &mut Table, slot: usize, kind: &str, name: &str, span: Extent) -> Result<()> {
    let e = gpt::entry_mut(&mut table.entries, &table.header, slot).ok_or("missing GPT slot")?;
    if gpt::entry_used(e) { return Err("GPT slot is already occupied".into()); }
    e.fill(0);
    e[0..16].copy_from_slice(&Guid::parse(kind).ok_or("bad GPT type")?.0);
    e[16..32].copy_from_slice(&new_guid()?.0);
    gpt::set_entry_first_lba(e, span.first);
    gpt::set_entry_last_lba(e, span.last()?);
    for (i, ch) in name.encode_utf16().take(36).enumerate() {
        e[56 + 2*i..58 + 2*i].copy_from_slice(&ch.to_le_bytes());
    }
    Ok(())
}

fn extract_kernel(path: &Path, lba: u64) -> Result<Vec<u8>> {
    let spec = format!("{}@@{}", path.display(), lba.checked_mul(SECTOR).ok_or("FAT offset overflow")?);
    let out = Command::new("mcopy").env("MTOOLS_SKIP_CHECK", "1")
        .args(["-i", &spec, "::kernel-x86_64", "-"]).output().map_err(err)?;
    if !out.status.success() {
        return Err(format!("cannot read kernel from {}: {}", path.display(),
            String::from_utf8_lossy(&out.stderr)));
    }
    if out.stdout.len() > crate::package_live::LIVE_KERNEL_SLOT || !out.stdout.starts_with(b"\x7fELF") {
        return Err("invalid or oversized kernel file".into());
    }
    Ok(out.stdout)
}

fn same_kernel(bios: &[u8], uefi: &[u8]) -> bool {
    !bios.is_empty() && uefi.starts_with(bios) && uefi[bios.len()..].iter().all(|&x| x == 0)
}

fn copy_extent(src: &mut File, dst: &mut File, from: u64, to: u64, count: u64) -> Result<()> {
    src.seek(SeekFrom::Start(from * SECTOR)).map_err(err)?;
    dst.seek(SeekFrom::Start(to * SECTOR)).map_err(err)?;
    let bytes = count.checked_mul(SECTOR).ok_or("copy overflow")?;
    let mut reader = src.take(bytes);
    if io::copy(&mut reader, dst).map_err(err)? != bytes {
        return Err("truncated source extent".into());
    }
    Ok(())
}

fn copy_sparse(src: &mut File, dst: &mut File, size: u64) -> Result<()> {
    src.seek(SeekFrom::Start(0)).map_err(err)?;
    dst.seek(SeekFrom::Start(0)).map_err(err)?;
    let mut buf = vec![0u8; 1024*1024];
    let mut left = size;
    while left != 0 {
        let n = left.min(buf.len() as u64) as usize;
        src.read_exact(&mut buf[..n]).map_err(err)?;
        if buf[..n].iter().all(|&b| b == 0) {
            dst.seek(SeekFrom::Current(n as i64)).map_err(err)?;
        } else {
            dst.write_all(&buf[..n]).map_err(err)?;
        }
        left -= n as u64;
    }
    Ok(())
}

pub fn prepare(bios_path: &Path, live_path: &Path, output: &Path) -> Result<()> {
    let mut bios = File::open(bios_path).map_err(err)?;
    let mut live = File::open(live_path).map_err(err)?;
    let bios_size = sectors(&bios)?;
    let live_size = sectors(&live)?;
    let mut bios_mbr = [0u8; 512];
    let mut pmbr = [0u8; 512];
    read_at(&mut bios, 0, &mut bios_mbr)?;
    read_at(&mut live, 0, &mut pmbr)?;
    let (src_stage2, src_fat) = bios_extents(&bios_mbr, bios_size)?;
    if !signature(&pmbr) || entry(&pmbr, 0)[4] != 0xee
        || extent(entry(&pmbr, 0)).first != 1
        || extent(entry(&pmbr, 0)).count != (live_size-1).min(u32::MAX as u64)
        || (1..4).any(|i| !empty(entry(&pmbr, i)))
    {
        return Err("expected an ordinary protective MBR on the live source".into());
    }
    let mut table = read_table(&mut live, live_size)?;
    let esp_lba = live_esp(&table)?;
    let layout = plan(live_size, src_stage2.count, src_fat.count, table.header.entries_sectors())?;
    let original_entries = table.entries.clone();
    let kernel = extract_kernel(bios_path, src_fat.first)?;
    let esp_kernel = extract_kernel(live_path, esp_lba)?;
    if !same_kernel(&kernel, &esp_kernel) {
        return Err("BIOS and UEFI kernels differ: use images from the same package build".into());
    }
    if kernel.len() >= 30*1024*1024 {
        eprintln!("warning: BIOS kernel {} bytes; historical loader size limit remains unresolved", kernel.len());
    }
    drop(kernel);
    drop(esp_kernel);
    let old_backup = table.backup.entries_lba;
    add_partition(&mut table, 4, BIOS_BOOT, "SOSOBIOS2", layout.stage2)?;
    add_partition(&mut table, 5, DATA, "SOSOBIOSFAT", layout.fat)?;
    table.header.alternate_lba = layout.disk_sectors - 1;
    table.header.last_usable = layout.backup_entries - 1;
    table.backup.my_lba = layout.disk_sectors - 1;
    table.backup.entries_lba = layout.backup_entries;
    table.backup.last_usable = table.header.last_usable;
    let primary = table.header.render(&table.entries);
    let backup = table.backup.render(&table.entries);
    gpt::validate_entries(&primary, &table.header, &table.entries).map_err(err)?;
    gpt::validate_entries(&backup, &table.backup, &table.entries).map_err(err)?;
    gpt::validate_mirror(&table.header, &table.entries, &table.backup, &table.entries).map_err(err)?;
    let mbr = hybrid_mbr(&bios_mbr, layout)?;

    // Never open an existing target, device or symlink for writing.
    let mut dst = OpenOptions::new().read(true).write(true).create_new(true).open(output).map_err(err)?;
    let result = (|| -> Result<()> {
        copy_sparse(&mut live, &mut dst, live_size * SECTOR)?;
        dst.set_len(layout.disk_sectors * SECTOR).map_err(err)?;
        // Old backup GPT is now unallocated; remove it rather than leave a
        // stale recovery header. It was validated to lie after all old partitions.
        let old_backup_len = usize::try_from((live_size-old_backup)*SECTOR).map_err(err)?;
        // The standard table is small; avoid allocating the whole free tail
        // of a pathological but otherwise valid GPT.
        if old_backup_len > 4*1024*1024 { return Err("unexpected old backup GPT gap".into()); }
        write_at(&mut dst, old_backup, &vec![0; old_backup_len])?;
        copy_extent(&mut bios, &mut dst, src_stage2.first, layout.stage2.first, src_stage2.count)?;
        copy_extent(&mut bios, &mut dst, src_fat.first, layout.fat.first, src_fat.count)?;
        write_at(&mut dst, table.header.entries_lba, &table.entries)?;
        write_at(&mut dst, 1, &primary)?;
        write_at(&mut dst, table.backup.entries_lba, &table.entries)?;
        write_at(&mut dst, table.backup.my_lba, &backup)?;
        write_at(&mut dst, 0, &mbr)?;
        dst.sync_all().map_err(err)?;
        let observed = read_table(&mut dst, layout.disk_sectors)?;
        let original_len = 4*table.header.entry_size as usize;
        if observed.entries[..original_len] != original_entries[..original_len]
            || observed.entries != table.entries || observed.header != table.header
            || observed.backup != table.backup
        {
            return Err("read-back GPT mismatch".into());
        }
        let mut observed_mbr = [0; 512];
        read_at(&mut dst, 0, &mut observed_mbr)?;
        if observed_mbr != mbr { return Err("read-back MBR mismatch".into()); }
        Ok(())
    })();
    drop(dst);
    if let Err(e) = result {
        if let Err(cleanup) = std::fs::remove_file(output) {
            return Err(format!("{e}; could not remove incomplete output: {cleanup}"));
        }
        return Err(e);
    }
    println!("QEMU-only hybrid candidate: {} ({} bytes)", output.display(), layout.disk_sectors*SECTOR);
    println!("p5 BIOS stage 2: {:?}; p6 BIOS FAT: {:?}", layout.stage2, layout.fat);
    println!("NOT for flash, install, OTA or use beside the original disk image.");
    Ok(())
}

/// Admission check for the test harness: exact aliases of the GPT p5/p6,
/// both GPT copies valid, no extra GPT/MBR entries. Never attach arbitrary
/// disks. The source remains read-only through QEMU's temporary overlay.
fn check_candidate(file: &mut File) -> Result<()> {
    let n = sectors(file)?;
    let table = read_table(file, n)?;
    if gpt::used_count(&table.entries, &table.header) != 6 {
        return Err("not a six-partition hybrid candidate".into());
    }
    for (i, kind) in [ESP, LINUX, LINUX, DATA, BIOS_BOOT, DATA].iter().enumerate() {
        let e = gpt::entry(&table.entries, &table.header, i).ok_or("missing GPT partition")?;
        if gpt::entry_type(e) != Guid::parse(kind).unwrap() {
            return Err(format!("wrong GPT type p{}", i+1));
        }
    }
    let mut mbr = [0; 512];
    read_at(file, 0, &mut mbr)?;
    let stage = extent(entry(&mbr, 0));
    let fat = extent(entry(&mbr, 1));
    let protect = extent(entry(&mbr, 2));
    if !signature(&mbr) || entry(&mbr, 0)[4] != 0x20 || entry(&mbr, 1)[4] != 0x0c
        || entry(&mbr, 0)[0] != 0x80 || entry(&mbr, 1)[0] != 0x80
        || entry(&mbr, 2)[4] != 0xee || entry(&mbr, 2)[0] != 0
        || !empty(entry(&mbr, 3)) || protect.first != 1
        || protect.end()? != stage.first || stage.end()? > fat.first
        || fat.end()? > table.backup.entries_lba
    {
        return Err("invalid candidate MBR".into());
    }
    for (i, span) in [(4, stage), (5, fat)] {
        let e = gpt::entry(&table.entries, &table.header, i).ok_or("missing BIOS GPT entry")?;
        if gpt::entry_first_lba(e) != span.first || gpt::entry_last_lba(e) != span.last()? {
            return Err("BIOS MBR/GPT geometry disagrees".into());
        }
    }
    for i in 0..4 {
        let e = gpt::entry(&table.entries, &table.header, i).unwrap();
        if gpt::entry_last_lba(e) >= stage.first {
            return Err("protective entry does not cover original live partitions".into());
        }
    }
    Ok(())
}


/// Construct a four-partition disposable source from the standalone UEFI
/// diagnostic's ESP. p2-p4 contain only known sentinels, not filesystems.
/// This tests the real hybrid assembly with small images before involving
/// the live root, firmware bundles, models or any disk driver.
fn probe_source(uefi: &Path, output: &Path) -> Result<()> {
    let mut source = File::open(uefi).map_err(err)?;
    let source_size = sectors(&source)?;
    let t = read_table(&mut source, source_size)?;
    let e = gpt::entry(&t.entries, &t.header, 0).ok_or("missing source ESP")?;
    if gpt::used_count(&t.entries, &t.header) != 1
        || gpt::entry_type(e) != Guid::parse(ESP).unwrap() {
        return Err("expected standalone UEFI diagnostic with one ESP".into());
    }
    let old_first = gpt::entry_first_lba(e);
    let count = gpt::entry_last_lba(e).checked_sub(old_first)
        .and_then(|v| v.checked_add(1)).ok_or("invalid ESP span")?;
    let esp = Extent { first: ALIGN, count };
    let p2 = Extent { first: aligned(esp.end()?)?, count: ALIGN };
    let p3 = Extent { first: p2.end()?, count: ALIGN };
    let p4 = Extent { first: p3.end()?, count: ALIGN };
    let backup_lba = p4.end()?;
    let n = backup_lba.checked_add(33).ok_or("fixture size overflow")?;
    if n > MBR_LIMIT { return Err("fixture too large".into()); }
    let header = Header {
        revision: 0x0001_0000, header_size: 92,
        my_lba: 1, alternate_lba: n - 1, first_usable: 34,
        last_usable: backup_lba - 1, disk_guid: new_guid()?,
        entries_lba: 2, num_entries: 128, entry_size: 128,
    };
    let backup = Header { my_lba: n - 1, alternate_lba: 1,
        entries_lba: backup_lba, ..header };
    let mut table = Table { header, entries: vec![0; header.entries_bytes()], backup };
    for (i, kind, name, span) in [(0, ESP, "SOSOESP", esp), (1, LINUX, "SOSOROOT", p2),
        (2, LINUX, "SOSOMFS", p3), (3, DATA, "SOSOINSTALL", p4)] {
        add_partition(&mut table, i, kind, name, span)?;
    }
    let mut dst = OpenOptions::new().read(true).write(true).create_new(true).open(output).map_err(err)?;
    dst.set_len(n * SECTOR).map_err(err)?;
    let mut pmbr = [0; 512];
    pmbr[510..].copy_from_slice(&[0x55, 0xaa]);
    put_mbr_entry(&mut pmbr, 0, false, 0xee, Extent { first: 1, count: n - 1 })?;
    write_at(&mut dst, 0, &pmbr)?;
    write_at(&mut dst, 1, &table.header.render(&table.entries))?;
    write_at(&mut dst, 2, &table.entries)?;
    write_at(&mut dst, backup_lba, &table.entries)?;
    write_at(&mut dst, n - 1, &table.backup.render(&table.entries))?;
    copy_extent(&mut source, &mut dst, old_first, esp.first, esp.count)?;
    for (span, value) in [(p2, 0x52), (p3, 0x4d), (p4, 0x49)] {
        write_at(&mut dst, span.first, &[value; 512])?;
        write_at(&mut dst, span.last()?, &[value ^ 0xff; 512])?;
    }
    dst.sync_all().map_err(err)?;
    read_table(&mut dst, n)?;
    Ok(())
}

fn digest_range(file: &mut File, first: u64, count: u64) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let size = count.checked_mul(SECTOR).ok_or("hash size overflow")?;
    file.seek(SeekFrom::Start(first.checked_mul(SECTOR).ok_or("hash offset overflow")?)).map_err(err)?;
    let mut h = Sha256::new();
    let mut remaining = size;
    let mut buf = vec![0; 1024 * 1024];
    while remaining != 0 {
        let n = remaining.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..n]).map_err(err)?;
        h.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(h.finalize().into())
}

fn partition_digests(path: &Path) -> Result<[[u8; 32]; 4]> {
    let mut file = File::open(path).map_err(err)?;
    let n = sectors(&file)?;
    let table = read_table(&mut file, n)?;
    let mut out = [[0; 32]; 4];
    for (i, digest) in out.iter_mut().enumerate() {
        let e = gpt::entry(&table.entries, &table.header, i).ok_or("missing p1-p4")?;
        if !gpt::entry_used(e) { return Err("unused p1-p4".into()); }
        let first = gpt::entry_first_lba(e);
        let count = gpt::entry_last_lba(e).checked_sub(first)
            .and_then(|n| n.checked_add(1)).ok_or("partition size overflow")?;
        *digest = digest_range(&mut file, first, count)?;
    }
    Ok(out)
}

pub(crate) fn test_probe(probes: &Path, output: &Path) -> Result<()> {
    let bios = probes.join("probe-bios.img").canonicalize().map_err(err)?;
    let uefi = probes.join("probe-uefi.img").canonicalize().map_err(err)?;
    std::fs::create_dir(output).map_err(err)?;
    let output = output.canonicalize().map_err(err)?;
    let live = output.join("synthetic-live.img");
    let hybrid = output.join("hybrid-probe.img");
    probe_source(&uefi, &live)?;
    let expected = partition_digests(&live)?;
    prepare(&bios, &live, &hybrid)?;
    check_candidate(&mut File::open(&hybrid).map_err(err)?)?;
    if partition_digests(&hybrid)? != expected { return Err("hybrid changed p1-p4 contents".into()); }
    let mut f = File::open(&hybrid).map_err(err)?;
    let n = sectors(&f)?;
    let before = digest_range(&mut f, 0, n)?;
    let (code, vars) = super::ovmf_paths().ok_or("OVMF code/vars not found")?;
    let mut failures = Vec::new();
    for fw in ["bios", "uefi"] {
        for usb in [false, true] {
            let name = format!("Nehalem-{fw}-{}", if usb { "usb" } else { "virtio" });
            match super::legacy_fpu_probe::run_one(&output.join(&name), "Nehalem", fw,
                &hybrid, &code, &vars, true, "q35", usb) {
                Ok(()) => println!("PASS {name}"),
                Err(e) => { eprintln!("FAIL {name}: {e}"); failures.push(format!("{name}: {e}")); }
            }
        }
    }
    let after = digest_range(&mut f, 0, n)?;
    if before != after || partition_digests(&hybrid)? != expected {
        failures.push("QEMU altered original hybrid image".into());
    }
    std::fs::write(output.join("result.txt"), format!(
        "cases=4\nsource_unchanged={}\n{}\n", before == after,
        if failures.is_empty() { "PASS".into() } else { failures.join("\n") })).map_err(err)?;
    if failures.is_empty() { Ok(()) } else { Err(failures.join("; ")) }
}

fn qemu_path(path: &Path) -> Result<String> {
    let s = path.to_str().ok_or("QEMU path is not UTF-8")?;
    // Escape the comma separator used by QEMU -drive.
    Ok(s.replace(',', ",,"))
}

fn reached_shell(serial: &str) -> bool {
    serial.contains("SOSO_KERNEL_SYMBOL kernel_main=")
        && serial.contains("live: GPT backend=")
        && serial.contains("sosh —")
}

pub fn test_boot(image: &Path, logdir: &Path, firmware: &str, transport: &str) -> Result<()> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    if !matches!(firmware, "bios" | "uefi") || !matches!(transport, "virtio" | "usb") {
        return Err("expected bios|uefi and virtio|usb".into());
    }
    let image = image.canonicalize().map_err(err)?;
    check_candidate(&mut File::open(&image).map_err(err)?)?;
    // Fresh evidence only; never accept an old serial log or overwrite one.
    std::fs::create_dir(logdir).map_err(err)?;
    let logdir = logdir.canonicalize().map_err(err)?;
    let serial = logdir.join("serial.log");
    let stderr = File::create(logdir.join("qemu.stderr")).map_err(err)?;
    let stdout = File::create(logdir.join("qemu.stdout")).map_err(err)?;
    let cpu = super::qemu_cpu();
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", "q35", "-accel", "tcg", "-cpu", &cpu,
        "-m", "2G", "-smp", "2", "-display", "none", "-monitor", "none",
        "-no-reboot", "-nic", "none", "-boot", "strict=on"]);
    if firmware == "uefi" {
        let (code, vars) = super::ovmf_paths().ok_or("OVMF code/vars not found")?;
        let private_vars = logdir.join("OVMF_VARS.fd");
        std::fs::copy(vars, &private_vars).map_err(err)?;
        qemu.args(["-drive", &format!("if=pflash,format=raw,readonly=on,file={}", qemu_path(&code)?),
            "-drive", &format!("if=pflash,format=raw,file={}", qemu_path(&private_vars)?)]);
    }
    qemu.args(["-drive", &format!("file={},format=raw,if=none,id=live0,snapshot=on", qemu_path(&image)?)]);
    if transport == "usb" {
        qemu.args(["-device", "qemu-xhci,id=xhci",
            "-device", "usb-storage,bus=xhci.0,drive=live0,bootindex=1"]);
    } else {
        qemu.args(["-device", "virtio-blk-pci,drive=live0,bootindex=1"]);
    }
    // Unlike -drive, the serial file backend does not parse a comma list.
    qemu.args(["-serial", &format!("file:{}", serial.display())]);
    qemu.stdin(Stdio::null()).stdout(Stdio::from(stdout)).stderr(Stdio::from(stderr));
    std::fs::write(logdir.join("command.txt"), format!("{qemu:?}\n")).map_err(err)?;
    println!("legacy hybrid boot: firmware={firmware} transport={transport} CPU={cpu}");
    let mut child = qemu.spawn().map_err(err)?;
    let result = (|| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            let text = std::fs::read(&serial).map(|s| String::from_utf8_lossy(&s).into_owned())
                .unwrap_or_default();
            if reached_shell(&text) { return Ok(()); }
            if let Some(status) = child.try_wait().map_err(err)? {
                return Err(format!("QEMU exited before reaching live sosh: {status}"));
            }
            if Instant::now() >= deadline {
                return Err("timeout before reaching live sosh".into());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    })();
    // Always reap the child even if polling or the guest fails.
    let _ = child.kill();
    child.wait().map_err(err)?;
    println!("legacy hybrid evidence: {}", logdir.display());
    result?;
    println!("PASS: kernel, live GPT and sosh reached");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn source_mbr() -> [u8; 512] {
        let mut m = [0; 512];
        m[510..].copy_from_slice(&[0x55, 0xaa]);
        put_mbr_entry(&mut m, 0, true, 0x20, Extent { first: 1, count: 32 }).unwrap();
        put_mbr_entry(&mut m, 1, true, 0x0c, Extent { first: 33, count: 4096 }).unwrap();
        m
    }
    #[test]
    fn bios_source_contract_is_strict() {
        let mut m = source_mbr();
        assert_eq!(bios_extents(&m, 4129).unwrap().1.first, 33);
        assert!(bios_extents(&m, 4128).is_err());
        m[446+4] = 0xee;
        assert!(bios_extents(&m, 4129).is_err());
    }
    #[test]
    fn appended_layout_keeps_old_disk_and_both_aliases_disjoint() {
        let p = plan(100_001, 32, 4096, 32).unwrap();
        assert!(p.stage2.first >= 100_001);
        assert_eq!(p.stage2.first % ALIGN, 0);
        assert_eq!(p.fat.first % ALIGN, 0);
        assert!(p.stage2.end().unwrap() <= p.fat.first);
        assert_eq!(p.fat.end().unwrap(), p.backup_entries);
        assert_eq!(p.disk_sectors, p.backup_entries + 33);
        let m = hybrid_mbr(&source_mbr(), p).unwrap();
        assert_eq!(entry(&m, 0)[4], 0x20);
        assert_eq!(entry(&m, 1)[4], 0x0c);
        assert_eq!(entry(&m, 2)[4], 0xee);
        assert_eq!(extent(entry(&m, 0)), p.stage2);
        assert_eq!(extent(entry(&m, 1)), p.fat);
        assert_eq!(extent(entry(&m, 2)).end().unwrap(), p.stage2.first);
        assert!(signature(&m));
    }
    #[test]
    fn refuses_oversized_and_wrapping_layouts() {
        assert!(plan(MBR_LIMIT, 1, 1, 32).is_err());
        assert!(plan(u64::MAX, 1, 1, 32).is_err());
        assert!(plan(100, 0, 1, 32).is_err());
        assert!(plan(100, 1, u64::MAX, 32).is_err());
    }
    #[test]
    fn shell_gate_requires_kernel_live_gpt_and_userspace() {
        assert!(!reached_shell("SOSO_KERNEL_SYMBOL kernel_main=0x1000"));
        assert!(!reached_shell("live: GPT backend=Virtio0\nsosh —"));
        assert!(!reached_shell("SOSO_KERNEL_SYMBOL kernel_main=0x1000\nsosh —"));
        assert!(reached_shell("SOSO_KERNEL_SYMBOL kernel_main=0x1000\nlive: GPT backend=Virtio0\nsosh —"));
    }
    #[test]
    fn kernel_identity_allows_only_zero_padding() {
        assert!(same_kernel(b"ELF", b"ELF"));
        assert!(same_kernel(b"ELF", b"ELF\0\0"));
        assert!(!same_kernel(b"ELF", b"ELF\0x"));
        assert!(!same_kernel(b"ELF", b"EL"));
        assert!(!same_kernel(b"", b"\0"));
    }
}
