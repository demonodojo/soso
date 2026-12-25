//! Offline test-image preparation only. Never opens a device for writes,
//! never replaces the source image, never certifies old boot binaries.
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use espfat_core::{FatError, Sectores, Volumen};
use soso_update_core::txn::bootrec::{BootRecord, BootLayout, expand_legacy_offline};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Part { first: u64, sectors: u64, guid: gptdisk::Guid }

fn at(file: &mut File, offset: u64, data: &mut [u8]) -> Result<(), String> {
    file.seek(SeekFrom::Start(offset)).and_then(|_| file.read_exact(data))
        .map_err(|e| e.to_string())
}

/// Discover allocated extents without reading sparse holes. Linux reports a
/// hole as logical zero bytes; the digest below hashes every logical 1 MiB
/// window containing data, including its zero padding. This keeps the digest
/// independent of extent fragmentation while detecting any non-zero write
/// into a formerly sparse region.
#[cfg(target_os = "linux")]
fn sparse_extents(file: &File, start: u64, len: u64) -> Result<Option<Vec<(u64, u64)>>, String> {
    use std::os::fd::AsRawFd;
    const SEEK_DATA: i32 = 3;
    const SEEK_HOLE: i32 = 4;
    let end = start.checked_add(len).ok_or("sparse range overflow")?;
    if end > i64::MAX as u64 {
        return Ok(None);
    }
    let fd = file.as_raw_fd();
    let mut cursor = start;
    let mut extents = Vec::new();
    while cursor < end {
        let data = unsafe { lseek(fd, cursor as i64, SEEK_DATA) };
        if data < 0 {
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(6) => break, // ENXIO: no more data in this range.
                Some(22) | Some(38) | Some(95) => return Ok(None), // Unsupported FS.
                _ => return Err(format!("SEEK_DATA at {cursor}: {error}")),
            }
        }
        let data = data as u64;
        if data >= end {
            break;
        }
        if data < cursor {
            return Err("SEEK_DATA moved backwards".into());
        }
        let hole = unsafe { lseek(fd, data as i64, SEEK_HOLE) };
        if hole < 0 {
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(22) | Some(38) | Some(95) => return Ok(None),
                _ => return Err(format!("SEEK_HOLE at {data}: {error}")),
            }
        }
        let stop = (hole as u64).min(end);
        if stop <= data {
            return Err("SEEK_HOLE returned an empty data extent".into());
        }
        extents.push((data, stop - data));
        cursor = stop;
    }
    Ok(Some(extents))
}

#[cfg(not(target_os = "linux"))]
fn sparse_extents(_file: &File, _start: u64, _len: u64) -> Result<Option<Vec<(u64, u64)>>, String> {
    Ok(None)
}

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn lseek(fd: i32, offset: i64, whence: i32) -> i64;
}

#[cfg(target_os = "linux")]
fn copy_sparse_range(src: &File, dst: &File, start: u64, len: u64) -> Result<Option<()>, String> {
    use std::os::unix::fs::FileExt;
    let Some(extents) = sparse_extents(src, start, len)? else {
        return Ok(None);
    };
    let mut buffer = vec![0u8; 1024 * 1024];
    for (extent_start, extent_len) in extents {
        let mut offset = extent_start;
        let mut remaining = extent_len;
        while remaining != 0 {
            let take = remaining.min(buffer.len() as u64) as usize;
            let read = src.read_at(&mut buffer[..take], offset).map_err(|e| e.to_string())?;
            if read == 0 {
                return Err("short read while copying sparse extent".into());
            }
            let mut written = 0;
            while written < read {
                let n = dst.write_at(&buffer[written..read], offset + written as u64)
                    .map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("short write while copying sparse extent".into());
                }
                written += n;
            }
            offset += read as u64;
            remaining -= read as u64;
        }
    }
    Ok(Some(()))
}

#[cfg(not(target_os = "linux"))]
fn copy_sparse_range(_src: &File, _dst: &File, _start: u64, _len: u64) -> Result<Option<()>, String> {
    Ok(None)
}

/// Add an exact logical-byte fingerprint for a file range. Sparse holes are
/// known zeroes and can be skipped; every 1 MiB window containing data is
/// hashed in full, so a newly written non-zero byte in a hole changes it.
pub(crate) fn update_sparse_range(
    hash: &mut soso_update_core::Hasher,
    file: &File,
    start: u64,
    len: u64,
) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom};
    let file_len = file.metadata().map_err(|e| e.to_string())?.len();
    let end = start.checked_add(len).filter(|end| *end <= file_len)
        .ok_or("sparse hash range outside file")?;
    hash.update(b"SOSO-LOGICAL-RANGE-v1");
    hash.update(&start.to_le_bytes());
    hash.update(&len.to_le_bytes());

    #[cfg(target_os = "linux")]
    if let Some(extents) = sparse_extents(file, start, len)? {
        use std::os::unix::fs::FileExt;
        const WINDOW: u64 = 1024 * 1024;
        let mut windows = Vec::new();
        for (extent_start, extent_len) in extents {
            let extent_end = extent_start.checked_add(extent_len)
                .ok_or("sparse extent overflow")?;
            let first = (extent_start - start) / WINDOW;
            let last = (extent_end - 1 - start) / WINDOW;
            for index in first..=last {
                windows.push(index);
            }
        }
        windows.sort_unstable();
        windows.dedup();
        hash.update(b"SPARSE-WINDOWS-v1");
        let mut buffer = vec![0u8; WINDOW as usize];
        for index in windows {
            let offset = start.checked_add(index.checked_mul(WINDOW).ok_or("window offset overflow")?)
                .ok_or("window offset overflow")?;
            let size = (end - offset).min(WINDOW) as usize;
            let mut position = offset;
            let mut filled = 0usize;
            while filled < size {
                let read = file.read_at(&mut buffer[filled..size], position)
                    .map_err(|e| e.to_string())?;
                if read == 0 {
                    return Err("short read while hashing sparse range".into());
                }
                position += read as u64;
                filled += read;
            }
            // Ignore allocated all-zero windows as well as holes. The
            // fingerprint is over logical bytes, not filesystem allocation.
            if buffer[..size].iter().any(|byte| *byte != 0) {
                hash.update(&offset.to_le_bytes());
                hash.update(&(size as u64).to_le_bytes());
                hash.update(&buffer[..size]);
            }
        }
        return Ok(());
    }

    hash.update(b"FULL-RANGE-v1");
    let mut reader = file.try_clone().map_err(|e| e.to_string())?;
    reader.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    let mut remaining = len;
    let mut buffer = vec![0u8; 1024 * 1024];
    while remaining != 0 {
        let take = remaining.min(buffer.len() as u64) as usize;
        reader.read_exact(&mut buffer[..take]).map_err(|e| e.to_string())?;
        hash.update(&buffer[..take]);
        remaining -= take as u64;
    }
    Ok(())
}

pub(crate) fn hash_sparse_range(file: &File, start: u64, len: u64) -> Result<String, String> {
    let mut hash = soso_update_core::Hasher::new();
    update_sparse_range(&mut hash, file, start, len)?;
    Ok(hash.finish_hex())
}

fn table(file: &mut File, sectors: u64, lba: u64) -> Result<(gptdisk::Header, Vec<u8>), String> {
    let mut raw = [0; 512];
    at(file, lba.checked_mul(512).ok_or("GPT offset overflow")?, &mut raw)?;
    let hdr = gptdisk::validate_header(&raw, sectors, lba).map_err(|e| e.to_string())?;
    if hdr.num_entries > 512 || hdr.entry_size > 4096 { return Err("GPT too large".into()); }
    let mut entries = vec![0; hdr.entries_bytes()];
    at(file, hdr.entries_lba.checked_mul(512).ok_or("GPT entries overflow")?, &mut entries)?;
    gptdisk::validate_entries(&raw, &hdr, &entries).map_err(|e| e.to_string())?;
    Ok((hdr, entries))
}

fn geometry(file: &mut File) -> Result<(Part, Part), String> {
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    if len % 512 != 0 || len < 68*512 { return Err("invalid disk length".into()); }
    let sectors = len/512;
    let (a, entries) = table(file, sectors, 1)?;
    let (b, backup) = table(file, sectors, sectors-1)?;
    gptdisk::validate_mirror(&a, &entries, &b, &backup).map_err(|e| e.to_string())?;
    let part = |index, kind: &str| -> Result<Part, String> {
        let e = gptdisk::entry(&entries, &a, index).ok_or("missing partition")?;
        if !gptdisk::entry_used(e) || Some(gptdisk::entry_type(e)) != gptdisk::Guid::parse(kind) {
            return Err("unexpected partition type".into());
        }
        let first = gptdisk::entry_first_lba(e);
        let sectors = gptdisk::entry_last_lba(e).checked_sub(first)
            .and_then(|n| n.checked_add(1)).ok_or("partition length overflow")?;
        Ok(Part { first, sectors, guid: gptdisk::entry_unique(e) })
    };
    Ok((part(0, "C12A7328-F81F-11D2-BA4B-00A0C93EC93B")?,
        part(1, "0FC63DAF-8483-4772-8E79-3D69D8477DE4")?))
}

/// Test fixtures must bind retained points to the actual GPT identity,
/// not an unverified string read from a FAT file.
pub(crate) fn certified_esp_guid(image: &Path) -> Result<String, String> {
    let mut file = File::open(image).map_err(|e|e.to_string())?;
    if !file.metadata().map_err(|e|e.to_string())?.is_file() {
        return Err("expected regular image".into());
    }
    Ok(geometry(&mut file)?.0.guid.to_string())
}

struct Esp<'a> { file: &'a mut File, part: Part }
impl Esp<'_> {
    fn offset(&self, lba: u64, len: usize) -> Result<u64, FatError> {
        if len == 0 || len % 512 != 0 { return Err(FatError::Io); }
        gptdisk::checked_partition_lba(self.part.first, self.part.sectors, lba, (len / 512) as u64)
            .and_then(|n| n.checked_mul(512)).ok_or(FatError::Io)
    }
}
impl Sectores for Esp<'_> {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FatError> {
        let offset = self.offset(lba, buf.len())?;
        at(self.file, offset, buf).map_err(|_| FatError::Io)
    }
    fn escribir(&mut self, lba: u64, buf: &[u8]) -> Result<(), FatError> {
        let offset = self.offset(lba, buf.len())?;
        self.file.seek(SeekFrom::Start(offset)).and_then(|_| self.file.write_all(buf))
            .map_err(|_| FatError::Io)
    }
}

/// Finish offline what the machine does at its next boot after a change to
/// its ESP: release the clusters of a replaced file and match both FATs. A
/// guest that boots afterwards has no excuse to write a single ESP byte.
pub(crate) fn tidy_fixture_esp(image: &Path) -> Result<(), String> {
    let mut file = OpenOptions::new().read(true).write(true).open(image).map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() { return Err("expected regular image".into()); }
    let (esp, _) = geometry(&mut file)?;
    let mut vol = Volumen::abrir(Esp { file: &mut file, part: esp }).map_err(|e| format!("{e:?}"))?;
    let mut map = vec![0; vol.bytes_mapa()];
    vol.sanear(&mut map).map_err(|e| format!("tidy ESP: {e:?}"))?;
    if vol.sanear(&mut map).map_err(|e| format!("tidy ESP: {e:?}"))? != 0 {
        return Err("ESP repair does not converge".into());
    }
    drop(vol);
    file.sync_all().map_err(|e| e.to_string())
}

struct Root<'a> { file: &'a mut File, part: Part }
impl BlockDevice for Root<'_> {
    fn block_count(&self) -> u64 { self.part.sectors / 8 }
    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> {
        let offset = b.checked_mul(8)
            .and_then(|lba| gptdisk::checked_partition_lba(self.part.first, self.part.sectors, lba, 8))
            .and_then(|lba| lba.checked_mul(512)).ok_or(BlockError::OutOfRange)?;
        at(self.file, offset, out).map_err(|_| BlockError::Io)
    }
    fn write_block(&mut self, _: u64, _: &Block) -> Result<(), BlockError> { Err(BlockError::Io) }
    fn flush(&mut self) -> Result<(), BlockError> { Err(BlockError::Io) }
}

fn root_release(file: &mut File, part: Part) -> Result<String, String> {
    use sosofs::permissions::Identity;
    if part.first % 8 != 0 || part.sectors % 8 != 0 || BLOCK_SIZE != 4096 {
        return Err("root is not 4 KiB aligned".into());
    }
    let mut fs = sosofs::migration::OfflineV12::open(Root { file, part },
        sosofs::migration::OFFLINE_LIMIT).map_err(|e| format!("v12 root: {e:?}"))?;
    let report = fs.verify_integrity(sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e| format!("v12 integrity: {e:?}"))?;
    if report.unreferenced_blocks != 0 { return Err("root has unreferenced blocks".into()); }
    let mut view = fs.authorized(Identity { uid: 0, gid: 0, groups: &[] }, 0o077);
    let bytes = view.ota_active_read("etc/soso-release",4096).map_err(|e| format!("release: {e:?}"))?
        .ok_or("missing native release")?;
    soso_update_core::boot_guard::native_root_release(None, &bytes)
        .map_err(|e| format!("native release admission: {e:?}"))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "invalid release text")?;
    let mut versions = text.lines().filter_map(|line| line.strip_prefix("version="));
    let version = versions.next().filter(|s| !s.is_empty()).ok_or("missing release")?;
    if versions.next().is_some() { return Err("ambiguous release".into()); }
    Ok(version.to_owned())
}

fn root_history(file: &mut File, part: Part, record: Option<&BootRecord>, guid: &str)
    -> Result<soso_update_core::txn::history::Report, String>
{
    use soso_update_core::txn::history::{self, HistoryError};
    struct Reader<'a, 'id, D: BlockDevice>(sosofs::permissions::AuthorizedV12<'a, 'id, D>);
    impl<D: BlockDevice> history::Reader for Reader<'_, '_, D> {
        fn directories(&mut self) -> Result<Vec<String>, HistoryError> {
            self.0.ota_history_list().map_err(|_| HistoryError::Io)
        }
        fn read(&mut self, path: &str, max: usize) -> Result<Option<Vec<u8>>, HistoryError> {
            self.0.ota_history_read(path, max).map_err(|_| HistoryError::Io)
        }
        fn measure(&mut self, path: &str, max: u64)
            -> Result<Option<soso_update_core::txn::journal::Contenido>, HistoryError> {
            let mut m = soso_update_core::txn::journal::Medidor::default();
            let found = self.0.ota_history_stream(path, max, &mut |c| m.tramo(c))
                .map_err(|_| HistoryError::Io)?;
            Ok(found.then(|| m.fin()))
        }
    }
    let mut fs = sosofs::migration::OfflineV12::open(Root { file, part },
        sosofs::migration::OFFLINE_LIMIT).map_err(|e| format!("v12 history root: {e:?}"))?;
    let mut reader = Reader(fs.authorized(sosofs::permissions::Identity { uid: 0, gid: 0, groups: &[] }, 0o077));
    history::inspect(&mut reader, record, guid)
        .map_err(|e| format!("native history: {e:?}"))
}

fn verify_retained_kernel(vol: &mut Volumen<Esp<'_>>, part: Part,
    history: &soso_update_core::txn::history::Report) -> Result<(), String>
{
    let Some(expected) = &history.referenced_kernel else { return Ok(()); };
    let slot = vol.certificar_exclusivo(b"SOSOKRN ", b"BIN",
        soso_update_core::UPD_KERNEL_SLOT_SIZE, part.sectors)
        .map_err(|e| format!("kernel backup certificate: {e:?}"))?;
    soso_update_core::boot_guard::verify_retained_kernel(expected, |lba, buf| {
        for (i, sector) in buf.chunks_exact_mut(512).enumerate() {
            let at = slot.data_lba.checked_add(lba).and_then(|n| n.checked_add(i as u64)).ok_or(())?;
            vol.dispositivo().leer(at, sector).map_err(|_| ())?;
        }
        Ok(())
    }).map_err(|e| format!("kernel backup verification: {e:?}"))
}

/// Independently certify the retained EFI kernel before the host's
/// disposable root-only application fixture may begin.
pub(crate) fn verify_fixture_backup(image:&Path,expected:&soso_update_core::txn::journal::Contenido)
    ->Result<(),String>
{
    if image.file_name().and_then(|s|s.to_str())!=Some("nvme-v12-ota-native-layout.img") {
        return Err("not a disposable fixture".into());
    }
    let mut file=File::open(image).map_err(|e|e.to_string())?;
    let (esp,_)=geometry(&mut file)?;
    let mut vol=Volumen::abrir(Esp{file:&mut file,part:esp}).map_err(|e|format!("{e:?}"))?;
    let report=soso_update_core::txn::history::Report{
        referenced_kernel:Some(expected.clone()),..Default::default()
    };
    verify_retained_kernel(&mut vol,esp,&report)
}

fn read_slot(vol: &mut Volumen<Esp<'_>>, part: Part, name: &[u8;8], ext: &[u8;3],
             size: usize) -> Result<Vec<u8>, String> {
    let slot = vol.certificar_exclusivo(name, ext, size, part.sectors)
        .map_err(|e| format!("ESP certificate: {e:?}"))?;
    let mut bytes = vec![0; size];
    for (i, sector) in bytes.chunks_mut(512).enumerate() {
        vol.dispositivo().leer(slot.data_lba + i as u64, sector)
            .map_err(|e| format!("ESP read: {e:?}"))?;
    }
    Ok(bytes)
}

/// The kernel advances the A2 kernel-pair record in whole 4 KiB pages and
/// refuses an unaligned one. ESPs older than A2 lack the file: reserve it here
/// too, because the shim provisions it through the firmware FAT driver, which
/// cannot choose an aligned cluster. Returns the preserved contents.
fn align_kernel_pair(vol: &mut Volumen<Esp<'_>>, esp: Part) -> Result<Vec<u8>, String> {
    let size = soso_update_core::txn::kernel_pair::IMAGE_SIZE;
    if !vol.existe(b"SOSONXT ", b"MET") {
        vol.asegurar_contiguo(b"SOSONXT ", b"MET", size as u32)
            .map_err(|e| format!("reserve kernel pair: {e:?}"))?;
    }
    let pair = read_slot(vol, esp, b"SOSONXT ", b"MET", size)?;
    vol.replace_aligned_offline(b"SOSONXT ", b"MET", size, &pair,
        esp.first, esp.sectors, 8).map_err(|e| format!("aligned kernel pair: {e:?}"))?;
    Ok(pair)
}

fn check_kernel_pair_alignment(vol: &mut Volumen<Esp<'_>>, esp: Part) -> Result<(), String> {
    let slot = vol.certificar_exclusivo(b"SOSONXT ", b"MET",
        soso_update_core::txn::kernel_pair::IMAGE_SIZE, esp.sectors)
        .map_err(|e| format!("kernel pair certificate: {e:?}"))?;
    let start = esp.first.checked_add(slot.data_lba).ok_or("kernel pair offset overflow")?;
    if start % 8 != 0 { return Err("kernel pair not 4 KiB aligned".into()); }
    Ok(())
}

fn prepare(file: &mut File) -> Result<Part, String> {
    use soso_update_core::{BootMode, Identidad};
    let (esp, root) = geometry(file)?;
    let release = root_release(file, root)?;
    let mut vol = Volumen::abrir(Esp { file, part: esp }).map_err(|e| format!("{e:?}"))?;
    let mode = read_slot(&mut vol, esp, b"SOSOMODE", b"TXT", soso_update_core::UPD_MODE_SIZE)?;
    if !matches!(soso_update_core::resolver_identidad(Some(&mode), &esp.guid.to_string()),
        Identidad::Explicita(r) if r.modo == BootMode::Installed) {
        return Err("missing installed ESP identity".into());
    }
    let resize = read_slot(&mut vol, esp, b"SOSORES ", b"TXT", 4096)?;
    let resize_head: &[u8;512] = resize[..512].try_into().map_err(|_| "resize size")?;
    if soso_resize_core::Journal::decode(resize_head).ok() != Some(soso_resize_core::Journal::idle()) {
        return Err("resize journal not idle".into());
    }
    let mailbox = read_slot(&mut vol, esp, b"SOSOUPD ", b"TXT", soso_update_core::UPD_MAILBOX_SIZE)?;
    let meta = read_slot(&mut vol, esp, b"SOSOKRN ", b"MET", soso_update_core::UPD_KERNEL_META_SIZE)?;
    soso_update_core::boot_guard::idle_kernel_pair(&mailbox, &meta)
        .map_err(|e| format!("kernel pair is not idle: {e:?}"))?;
    let before = read_slot(&mut vol, esp, b"SOSOTXN ", b"BIN", BootLayout::Legacy.size())?;
    let expanded = expand_legacy_offline(&before, &release).map_err(|e| format!("record expansion: {e:?}"))?;
    soso_update_core::boot_guard::native_readonly(&expanded, &mailbox, &meta)
        .map_err(|e| format!("native shim admission: {e:?}"))?;
    let record = BootRecord::pick_layout(BootLayout::Native, &expanded).ok();
    drop(vol);
    let history = root_history(file, root, record.as_ref(), &esp.guid.to_string())?;
    let mut vol = Volumen::abrir(Esp { file, part: esp }).map_err(|e| format!("{e:?}"))?;
    verify_retained_kernel(&mut vol, esp, &history)?;
    if read_slot(&mut vol, esp, b"SOSOTXN ", b"BIN", BootLayout::Legacy.size())? != before {
        return Err("decision changed during history inspection".into());
    }
    vol.replace_aligned_offline(b"SOSOTXN ", b"BIN", before.len(), &expanded,
        esp.first, esp.sectors, 8).map_err(|e| format!("aligned replacement: {e:?}"))?;
    let pair = align_kernel_pair(&mut vol, esp)?;
    drop(vol);
    file.sync_all().map_err(|e| e.to_string())?;
    let mut vol = Volumen::abrir(Esp { file, part: esp }).map_err(|e| format!("{e:?}"))?;
    let after = read_slot(&mut vol, esp, b"SOSOTXN ", b"BIN", BootLayout::Native.size())?;
    if after != expanded || BootRecord::pick(&before) != BootRecord::pick_layout(BootLayout::Native, &after) {
        return Err("expanded decision verification failed".into());
    }
    check_kernel_pair_alignment(&mut vol, esp)?;
    if read_slot(&mut vol, esp, b"SOSONXT ", b"MET", pair.len())? != pair {
        return Err("aligned kernel pair verification failed".into());
    }
    drop(vol);
    if geometry(file)? != (esp, root) { return Err("GPT changed".into()); }
    Ok(esp)
}

/// Host-only implementation used by the disposable QEMU fixture. It
/// exercises the same publication contract on a regular file, not NVMe.
/// No command-line entry point or device backend is exposed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FixtureFault {
    None,
    /// Explicitly persist a prefix, then return an uncertain write error.
    Prefix(usize),
    /// Persist the complete page but lose the flush acknowledgement.
    FlushAck,
    /// Persist the complete page but fail the post-write readback.
    Readback,
}
struct FixtureDecisionIo<'a> {
    file: &'a mut File,
    start: u64,
    allowed_index: usize,
    writes: usize,
    fenced: bool,
    fault: FixtureFault,
}
impl soso_update_core::txn::native_publish::DecisionIo for FixtureDecisionIo<'_> {
    fn read_image(&mut self) -> Result<Vec<u8>, ()> {
        if self.fault==FixtureFault::Readback && self.writes!=0 { return Err(()); }
        let mut bytes=vec![0;BootLayout::Native.size()];
        at(self.file,self.start,&mut bytes).map_err(|_|())?;
        Ok(bytes)
    }
    fn write_slot(&mut self,index:usize,bytes:&[u8;4096])->Result<(),()> {
        if self.fenced || self.writes!=0 || index!=self.allowed_index || index>=4 {
            return Err(());
        }
        let off=self.start.checked_add(index as u64*4096).ok_or(())?;
        let prefix=match self.fault {
            FixtureFault::Prefix(n) if n<=bytes.len()=>n,
            FixtureFault::Prefix(_)=>return Err(()),
            _=>bytes.len(),
        };
        self.writes+=1;
        self.file.seek(SeekFrom::Start(off)).and_then(|_|self.file.write_all(&bytes[..prefix])).map_err(|_|())?;
        if matches!(self.fault,FixtureFault::Prefix(_)) {
            self.file.sync_all().map_err(|_|())?;
            return Err(());
        }
        Ok(())
    }
    fn flush(&mut self)->Result<(),()> {
        self.file.sync_all().map_err(|_|())?;
        if self.fault==FixtureFault::FlushAck {return Err(());}
        Ok(())
    }
    fn fence_uncertain(&mut self) { self.fenced=true; }
}

fn hash_outside_slot(file:&mut File,start:u64)->Result<soso_update_core::Hash256,String> {
    hash_outside_range(file,start,4096)
}
fn hash_outside_range(file:&mut File,start:u64,size:u64)->Result<soso_update_core::Hash256,String> {
    let len=file.metadata().map_err(|e|e.to_string())?.len();
    let end=start.checked_add(size).filter(|n|*n<=len).ok_or("range outside image")?;
    let mut hash=soso_update_core::Hasher::new();
    update_sparse_range(&mut hash,file,0,start)?;
    update_sparse_range(&mut hash,file,end,len-end)?;
    Ok(hash.finish())
}

/// Independently certify the GPT root range and hash all bytes outside
/// it. Root-only guest application must preserve GPT, ESP and neighbors.
pub(crate) fn guest_fixture_outside_root(image:&Path)->Result<soso_update_core::Hash256,String> {
    if image.file_name().and_then(|s|s.to_str())!=Some("nvme-v12-ota-native-layout.img")
        || !std::fs::symlink_metadata(image).map_err(|e|e.to_string())?.file_type().is_file() {
        return Err("not a disposable guest root fixture".into());
    }
    let mut file=File::open(image).map_err(|e|e.to_string())?;
    let (_,root)=geometry(&mut file)?;
    let start=root.first.checked_mul(512).ok_or("root start overflow")?;
    let size=root.sectors.checked_mul(512).ok_or("root size overflow")?;
    hash_outside_range(&mut file,start,size)
}

/// Observe the complete image except the exact expected guest-write slot.
/// The geometry and FAT allocation are independently certified on the host.
pub(crate) fn guest_fixture_neighbor_digest(image:&Path,index:usize)
    ->Result<soso_update_core::Hash256,String>
{
    if index>=4 || image.file_name().and_then(|s|s.to_str())!=Some("nvme-v12-ota-native-layout.img")
        || !std::fs::symlink_metadata(image).map_err(|e|e.to_string())?.file_type().is_file() {
        return Err("not a disposable guest fixture slot".into());
    }
    let mut file=File::open(image).map_err(|e|e.to_string())?;
    let (esp,_)=geometry(&mut file)?;
    let mut vol=Volumen::abrir(Esp{file:&mut file,part:esp}).map_err(|e|format!("{e:?}"))?;
    let slot=vol.certificar_exclusivo(b"SOSOTXN ",b"BIN",BootLayout::Native.size(),esp.sectors)
        .map_err(|e|format!("{e:?}"))?;
    let start=esp.first.checked_add(slot.data_lba).and_then(|n|n.checked_mul(512))
        .ok_or("guest fixture offset overflow")?;
    if start%4096!=0 {return Err("unaligned guest fixture".into());}
    let offset=start.checked_add(index as u64*4096).ok_or("guest slot offset overflow")?;
    drop(vol);
    hash_outside_slot(&mut file,offset)
}

/// Close a synthetic terminal transaction in the exclusively owned
/// test-install image after QEMU has stopped. All bytes except the target
/// slot must remain unchanged. The 4 KiB failure unit is a fixture
/// assumption; success does not accredit NVMe or real power-loss behavior.
pub(crate) fn publish_terminal_fixture(image:&Path, active_elf:&[u8])->Result<BootRecord,String> {
    run_terminal_fixture(image,active_elf,FixtureFault::None)
}

/// Persist a specifically injected incomplete/uncertain publication.
/// Returns the record selected by a fresh read of the durable file.
pub(crate) fn interrupt_terminal_fixture(image:&Path,active_elf:&[u8],fault:FixtureFault)
    ->Result<BootRecord,String>
{
    if fault==FixtureFault::None {return Err("fault injection required".into());}
    run_terminal_fixture(image,active_elf,fault)
}

fn run_terminal_fixture(image:&Path, active_elf:&[u8],fault:FixtureFault)->Result<BootRecord,String> {
    use std::os::unix::fs::MetadataExt;
    use soso_update_core::txn::{native_publish::{TerminalPublication,Session},journal::Contenido,history};
    if image.file_name().and_then(|s|s.to_str())!=Some("nvme-v12-ota-native-layout.img")
        || !std::fs::symlink_metadata(image).map_err(|e|e.to_string())?.file_type().is_file() {
        return Err("not a disposable terminal fixture".into());
    }
    let mut file=OpenOptions::new().read(true).write(true).open(image).map_err(|e|e.to_string())?;
    let meta=file.metadata().map_err(|e|e.to_string())?;
    if !meta.is_file() || meta.nlink()!=1 {return Err("fixture is not an exclusive regular file".into());}
    let (esp,root)=geometry(&mut file)?;
    let _=root_release(&mut file,root)?;
    let mut vol=Volumen::abrir(Esp{file:&mut file,part:esp}).map_err(|e|format!("{e:?}"))?;
    let mode=read_slot(&mut vol,esp,b"SOSOMODE",b"TXT",soso_update_core::UPD_MODE_SIZE)?;
    if !matches!(soso_update_core::resolver_identidad(Some(&mode),&esp.guid.to_string()),
        soso_update_core::Identidad::Explicita(r) if r.modo==soso_update_core::BootMode::Installed
            && !r.esp_guid.is_empty()) {
        return Err("fixture ESP identity not certified".into());
    }
    let resize=read_slot(&mut vol,esp,b"SOSORES ",b"TXT",4096)?;
    let head:&[u8;512]=resize[..512].try_into().map_err(|_|"resize size")?;
    if soso_resize_core::Journal::decode(head).ok()!=Some(soso_resize_core::Journal::idle()) {
        return Err("fixture resize journal not idle".into());
    }
    let mailbox=read_slot(&mut vol,esp,b"SOSOUPD ",b"TXT",soso_update_core::UPD_MAILBOX_SIZE)?;
    let metadata=read_slot(&mut vol,esp,b"SOSOKRN ",b"MET",soso_update_core::UPD_KERNEL_META_SIZE)?;
    soso_update_core::boot_guard::idle_kernel_pair(&mailbox,&metadata).map_err(|e|format!("{e:?}"))?;
    let slot=vol.certificar_exclusivo(b"SOSOTXN ",b"BIN",BootLayout::Native.size(),esp.sectors)
        .map_err(|e|format!("{e:?}"))?;
    let start=esp.first.checked_add(slot.data_lba).and_then(|n|n.checked_mul(512)).ok_or("slot offset")?;
    let before=read_slot(&mut vol,esp,b"SOSOTXN ",b"BIN",BootLayout::Native.size())?;
    drop(vol);
    let current=BootRecord::pick_layout(BootLayout::Native,&before).map_err(|e|format!("{e:?}"))?;
    if current.dir!=current.id.dir() {return Err("noncanonical fixture transaction".into());}
    let mut fs=sosofs::migration::OfflineV12::open(Root{file:&mut file,part:root},
        sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
    let mut view=fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
    let base=format!("{}/{}",history::BASE,current.dir);
    let a=view.ota_history_read(&format!("{base}/diario.0"),history::MAX_RECORD).map_err(|e|format!("{e:?}"))?;
    let b=view.ota_history_read(&format!("{base}/diario.1"),history::MAX_RECORD).map_err(|e|format!("{e:?}"))?;
    let plan=TerminalPublication::from_durable_copies(&before,[a.as_deref(),b.as_deref()],start,4096)
        .map_err(|e|format!("{e:?}"))?;
    let next=plan.prospective_record().clone();
    let release=view.ota_active_read("etc/soso-release",4096).map_err(|e|format!("{e:?}"))?
        .ok_or("fixture release missing")?;
    let measured=Contenido{size:active_elf.len() as u64,hash:soso_update_core::hex_sha256(active_elf)};
    let plan=plan.certify_pair(&release,&measured,|path,max|view.ota_active_read(path,max as usize).map_err(|_|())
        .map(|b|b.map(|b|soso_update_core::txn::journal::Contenido::de(&b))))
        .map_err(|e|format!("{e:?}"))?;
    drop(view);
    drop(fs);
    let history=root_history(&mut file,root,Some(&next),&esp.guid.to_string())?;
    let mut vol=Volumen::abrir(Esp{file:&mut file,part:esp}).map_err(|e|format!("{e:?}"))?;
    verify_retained_kernel(&mut vol,esp,&history)?;
    if vol.certificar_exclusivo(b"SOSOTXN ",b"BIN",BootLayout::Native.size(),esp.sectors)
        .map_err(|e|format!("{e:?}"))?!=slot {
        return Err("fixture allocation changed".into());
    }
    drop(vol);
    let offset=start.checked_add(next.ranura() as u64*4096).ok_or("slot offset")?;
    let neighbors=hash_outside_slot(&mut file,offset)?;
    let mut io=FixtureDecisionIo{file:&mut file,start,allowed_index:next.ranura(),writes:0,fenced:false,fault};
    let mut session=Session::default();
    let result=session.publish(&plan,&mut io);
    use soso_update_core::txn::native_publish::PublishError;
    match fault {
        FixtureFault::None=>result.map_err(|e|format!("fixture publish: {e:?}"))?,
        _=>{
            let expected=match fault {
                FixtureFault::Prefix(_)=>PublishError::Write,
                FixtureFault::FlushAck=>PublishError::Flush,
                FixtureFault::Readback=>PublishError::Read,
                FixtureFault::None=>unreachable!(),
            };
            if result!=Err(expected) || !session.uncertain() || !io.fenced
                || session.publish(&plan,&mut io)!=Err(PublishError::Uncertain) {
                return Err("fixture did not fence the injected failure".into());
            }
        }
    }
    if io.writes!=1 {return Err("unexpected fixture write count".into());}
    drop(io);
    // New read after dropping all session state. No synthetic error
    // remains installed in the backend; observe only persisted bytes.
    let mut durable=vec![0;BootLayout::Native.size()];
    at(&mut file,start,&mut durable)?;
    let selected=BootRecord::pick_layout(BootLayout::Native,&durable).map_err(|e|format!("{e:?}"))?;
    if (fault==FixtureFault::None && selected!=next) || (selected!=current && selected!=next) {
        return Err("unexpected durable fixture decision".into());
    }
    if hash_outside_slot(&mut file,offset)?!=neighbors || geometry(&mut file)?!=(esp,root) {
        return Err("fixture publication changed bytes outside its slot".into());
    }
    Ok(selected)
}

/// Stream a sparse clone into an exclusively created regular file and
/// verify all bytes outside the ESP against the still-open source.
/// On failure remove only the output created by this invocation.
pub(crate) fn prepare_copy(source: &Path, target: &Path) -> Result<(), String> {
    let mut src = File::open(source).map_err(|e| e.to_string())?;
    let meta = src.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() { return Err("source must be an offline regular image".into()); }
    let mut dst = OpenOptions::new().read(true).write(true).create_new(true)
        .open(target).map_err(|e| e.to_string())?;
    let result = (|| {
        let len = meta.len();
        if copy_sparse_range(&src,&dst,0,len)?.is_none() {
            // SEEK_DATA/SEEK_HOLE may have moved the shared file offset before
            // reporting that this filesystem needs the dense fallback.
            src.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            let mut buf = vec![0; 1024*1024];
            let mut off = 0u64;
            while off < len {
                let n = (len-off).min(buf.len() as u64) as usize;
                src.read_exact(&mut buf[..n]).map_err(|e| e.to_string())?;
                if buf[..n].iter().any(|b| *b != 0) {
                    dst.seek(SeekFrom::Start(off)).and_then(|_| dst.write_all(&buf[..n]))
                        .map_err(|e| e.to_string())?;
                }
                off += n as u64;
            }
        }
        dst.set_len(len).map_err(|e| e.to_string())?;
        let esp = prepare(&mut dst)?;
        let first = esp.first.checked_mul(512).ok_or("ESP offset overflow")?;
        let end = esp.first.checked_add(esp.sectors).and_then(|n| n.checked_mul(512)).ok_or("ESP end overflow")?;
        for (start, stop) in [(0, first), (end, len)] {
            let size=stop-start;
            if hash_sparse_range(&src,start,size)? != hash_sparse_range(&dst,start,size)? {
                return Err("data outside ESP changed".into());
            }
        }
        if src.metadata().map_err(|e| e.to_string())?.len() != len { return Err("source size changed".into()); }
        Ok(())
    })();
    drop(dst);
    if result.is_err() { let _ = std::fs::remove_file(target); }
    result
}

struct Scratch(std::path::PathBuf);
impl Scratch {
    fn new() -> Result<Self, String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        use std::os::unix::fs::DirBuilderExt;
        for _ in 0..32 {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("soso-ota-pins-{}-{n}", std::process::id()));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        Err("cannot allocate private scratch directory".into())
    }
}
impl Drop for Scratch {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

fn trusted_pin(s: &str) -> Result<soso_update_core::Hash256, String> {
    if s.len() != 64 || !s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) {
        return Err("expected lowercase SHA-256 from independently trusted build".into());
    }
    soso_update_core::hash::decode_hex_sha256(s).ok_or("invalid SHA-256".into())
}

fn hash_regular(path: &Path) -> Result<soso_update_core::Hash256, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > 128*1024*1024 {
        return Err("invalid boot artifact size".into());
    }
    let mut hasher = soso_update_core::Hasher::new();
    let mut remaining = meta.len();
    let mut buf = vec![0; 1024*1024];
    while remaining != 0 {
        let n = remaining.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..n]).map_err(|e| e.to_string())?;
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    if file.read(&mut buf[..1]).map_err(|e| e.to_string())? != 0 {
        return Err("boot artifact changed during read".into());
    }
    Ok(hasher.finish())
}

/// Install only freshly built UEFI boot artifacts in the disposable A1
/// expanded fixture, never in the migration source or a physical device.
/// FAT changes are prepared in a private bounded copy, then checked against
/// the actual boot source and the pinned GPT/root geometry.
pub(crate) fn install_a1_fixture_boot(image:&Path,boot:&Path,release:&str)->Result<(),String> {
    use std::os::unix::fs::MetadataExt;
    if image.file_name().and_then(|s|s.to_str())!=Some("nvme-v12-ota-native-layout.img")
        || boot.file_name().and_then(|s|s.to_str())!=Some("soso-uefi.img")
        || !std::fs::symlink_metadata(image).map_err(|e|e.to_string())?.file_type().is_file() {
        return Err("A1 requires the disposable expanded image and fresh UEFI build".into());
    }
    let mut dst=OpenOptions::new().read(true).write(true).open(image).map_err(|e|e.to_string())?;
    if dst.metadata().map_err(|e|e.to_string())?.nlink()!=1 {return Err("A1 fixture must be exclusive".into());}
    let (esp,root)=geometry(&mut dst)?;
    if root_release(&mut dst,root)?!=release {return Err("A1 release mismatch".into());}
    let first=esp.first.checked_mul(512).ok_or("ESP offset overflow")?;
    let size=esp.sectors.checked_mul(512).filter(|n|*n>0 && *n<=1024*1024*1024).ok_or("ESP size")?;
    let outside=hash_outside_range(&mut dst,first,size)?;
    let mut vol=Volumen::abrir(Esp{file:&mut dst,part:esp}).map_err(|e|format!("{e:?}"))?;
    let decision=read_slot(&mut vol,esp,b"SOSOTXN ",b"BIN",BootLayout::Native.size())?;
    drop(vol);
    let scratch=Scratch::new()?;
    let fat=scratch.0.join("esp.img");
    let mut copy=OpenOptions::new().write(true).create_new(true).open(&fat).map_err(|e|e.to_string())?;
    dst.seek(SeekFrom::Start(first)).map_err(|e|e.to_string())?;
    if std::io::copy(&mut (&mut dst).take(size),&mut copy).map_err(|e|e.to_string())?!=size {
        return Err("short A1 ESP copy".into());
    }
    drop(copy);
    // Raw legacy FAT writers do not maintain the advisory FSInfo cache.
    // Recount it on the private ESP copy before mtools allocates clusters.
    crate::fat32_write::refresh_offline_fsinfo(&fat)?;
    let source=File::open(boot).map_err(|e|e.to_string())?;
    let (src_first,src_last)=crate::package_live::partition_range(boot,1).ok_or("missing fresh UEFI ESP")?;
    let src_offset=src_first.checked_mul(512).ok_or("source ESP offset")?;
    if !source.metadata().map_err(|e|e.to_string())?.is_file()
        || src_last.checked_add(1).and_then(|n|n.checked_mul(512))
            .is_none_or(|end|end>source.metadata().map(|m|m.len()).unwrap_or(0)) {
        return Err("invalid fresh UEFI image".into());
    }
    let spec=format!("{}@@{src_offset}",boot.display());
    let mut pins=Vec::new();
    for (i,name) in ["::/efi/boot/bootx64.efi","::/efi/boot/bootsoso.efi","::/kernel-x86_64"].iter().enumerate() {
        let local=scratch.0.join(format!("fresh-{i}.bin"));
        let extract=std::process::Command::new("mcopy").args(["-i",&spec,name])
            .arg(&local).status().map_err(|e|format!("A1 mcopy extract {name} from {}: {e}",boot.display()))?;
        if !extract.success() {return Err(format!("fresh UEFI artifact missing: {name}"));}
        pins.push(soso_update_core::hash::hex_of(hash_regular(&local)?));
        let replace=std::process::Command::new("mcopy").arg("-o").arg("-i").arg(&fat)
            .arg(&local).arg(name).status().map_err(|e|format!("A1 mcopy install {name} into {}: {e}",fat.display()))?;
        if !replace.success() {return Err(format!("cannot install A1 boot artifact: {name}"));}
    }
    // Refresh both FSInfo copies from the actual allocation table. Keep
    // fsck read-only and strict: no directory/chain repairs are permitted.
    crate::fat32_write::refresh_offline_fsinfo(&fat)?;
    let check=std::process::Command::new("fsck.fat").arg("-n").arg(&fat).output().map_err(|e|format!("A1 fsck.fat {}: {e}",fat.display()))?;
    if !check.status.success() {return Err(format!("A1 prepared ESP failed read-only FAT check: {} {}",String::from_utf8_lossy(&check.stdout),String::from_utf8_lossy(&check.stderr)));}
    let mut copy=File::open(&fat).map_err(|e|e.to_string())?;
    if copy.metadata().map_err(|e|e.to_string())?.len()!=size {return Err("A1 ESP length changed".into());}
    dst.seek(SeekFrom::Start(first)).map_err(|e|e.to_string())?;
    if std::io::copy(&mut copy,&mut dst).map_err(|e|e.to_string())?!=size {return Err("short A1 ESP write".into());}
    dst.sync_all().map_err(|e|e.to_string())?;
    if geometry(&mut dst)?!=(esp,root) || hash_outside_range(&mut dst,first,size)?!=outside {
        return Err("A1 boot preparation changed neighboring partitions".into());
    }
    let mut vol=Volumen::abrir(Esp{file:&mut dst,part:esp}).map_err(|e|format!("{e:?}"))?;
    if read_slot(&mut vol,esp,b"SOSOTXN ",b"BIN",BootLayout::Native.size())?!=decision {
        return Err("A1 boot preparation changed decision".into());
    }
    drop(vol);drop(dst);
    check_boot_pins(image,release,[&pins[0],&pins[1],&pins[2]])
}

/// Verify actual firmware-visible paths from a bounded ESP copy. Pin values
/// must come from an independently trusted release/build, never from the
/// image being checked. This is a read-only diagnostic, not Secure Boot.
/// mtools resolves long filenames (not an arbitrary ELF or short alias).
pub(crate) fn check_boot_pins(image: &Path, release: &str, pins: [&str;3]) -> Result<(), String> {
    let expected = [trusted_pin(pins[0])?, trusted_pin(pins[1])?, trusted_pin(pins[2])?];
    let mut file = File::open(image).map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("expected an offline regular image".into());
    }
    let (esp, root) = geometry(&mut file)?;
    if root_release(&mut file, root)? != release { return Err("root release differs from trusted release".into()); }
    let mut vol = Volumen::abrir(Esp { file: &mut file, part: esp }).map_err(|e| format!("{e:?}"))?;
    let mode = read_slot(&mut vol, esp, b"SOSOMODE", b"TXT", soso_update_core::UPD_MODE_SIZE)?;
    if !matches!(soso_update_core::resolver_identidad(Some(&mode), &esp.guid.to_string()),
        soso_update_core::Identidad::Explicita(r) if r.modo == soso_update_core::BootMode::Installed) {
        return Err("missing installed ESP identity".into());
    }
    let resize = read_slot(&mut vol, esp, b"SOSORES ", b"TXT", 4096)?;
    let head: &[u8;512] = resize[..512].try_into().map_err(|_| "resize size")?;
    if soso_resize_core::Journal::decode(head).ok() != Some(soso_resize_core::Journal::idle()) {
        return Err("resize journal not idle".into());
    }
    let slot = vol.certificar_exclusivo(b"SOSOTXN ", b"BIN", BootLayout::Native.size(), esp.sectors)
        .map_err(|e| format!("decision certificate: {e:?}"))?;
    let start = esp.first.checked_add(slot.data_lba).and_then(|n| n.checked_mul(512))
        .ok_or("decision offset overflow")?;
    if !BootLayout::Native.independent_slots(start, 4096) {
        return Err("expanded decision not 4 KiB aligned".into());
    }
    check_kernel_pair_alignment(&mut vol, esp)?;
    let raw = read_slot(&mut vol, esp, b"SOSOTXN ", b"BIN", BootLayout::Native.size())?;
    let mailbox = read_slot(&mut vol, esp, b"SOSOUPD ", b"TXT", soso_update_core::UPD_MAILBOX_SIZE)?;
    let meta = read_slot(&mut vol, esp, b"SOSOKRN ", b"MET", soso_update_core::UPD_KERNEL_META_SIZE)?;
    soso_update_core::boot_guard::native_readonly(&raw, &mailbox, &meta).map_err(|e| format!("native admission: {e:?}"))?;
    if let Ok(rec) = BootRecord::pick_layout(BootLayout::Native, &raw) {
        if rec.version_efectiva() != release { return Err("decision release differs from trusted release".into()); }
    }
    drop(vol);
    let record = BootRecord::pick_layout(BootLayout::Native, &raw).ok();
    let history = root_history(&mut file, root, record.as_ref(), &esp.guid.to_string())?;
    let mut vol = Volumen::abrir(Esp { file: &mut file, part: esp }).map_err(|e| format!("{e:?}"))?;
    verify_retained_kernel(&mut vol, esp, &history)?;
    drop(vol);
    let len = esp.sectors.checked_mul(512).ok_or("ESP length overflow")?;
    if len == 0 || len > 1024*1024*1024 { return Err("ESP exceeds diagnostic limit".into()); }
    let scratch = Scratch::new()?;
    let fat = scratch.0.join("esp.img");
    let mut copy = OpenOptions::new().write(true).create_new(true).open(&fat).map_err(|e| e.to_string())?;
    file.seek(SeekFrom::Start(esp.first.checked_mul(512).ok_or("ESP offset overflow")?))
        .map_err(|e| e.to_string())?;
    if std::io::copy(&mut (&mut file).take(len), &mut copy).map_err(|e| e.to_string())? != len {
        return Err("short ESP copy".into());
    }
    drop(copy);
    let check = std::process::Command::new("fsck.fat").arg("-n").arg(&fat)
        .output().map_err(|e| format!("fsck.fat required: {e}"))?;
    if !check.status.success() { return Err("ESP failed read-only FAT check".into()); }
    for (i, name) in ["::/efi/boot/bootx64.efi", "::/efi/boot/bootsoso.efi", "::/kernel-x86_64"].iter().enumerate() {
        let out = scratch.0.join(format!("boot-{i}.bin"));
        let status = std::process::Command::new("mcopy").arg("-i").arg(&fat)
            .arg(name).arg(&out).status().map_err(|e| format!("mcopy required: {e}"))?;
        if !status.success() { return Err(format!("cannot resolve {name}")); }
        if hash_regular(&out)? != expected[i] { return Err(format!("trusted SHA-256 mismatch: {name}")); }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp_paths() -> (std::path::PathBuf, std::path::PathBuf) {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let prefix = format!("soso-ota-image-{}-{n}", std::process::id());
        let dir = std::env::temp_dir();
        (dir.join(format!("{prefix}-source.img")), dir.join(format!("{prefix}-target.img")))
    }

    #[test]
    fn fixture_backend_writes_only_the_authorized_page_once() {
        use soso_update_core::txn::native_publish::DecisionIo;
        let (src, _) = temp_paths();
        let data=vec![0x42;6*4096];
        std::fs::write(&src,&data).unwrap();
        let mut file=OpenOptions::new().read(true).write(true).open(&src).unwrap();
        let outside=hash_outside_slot(&mut file,3*4096).unwrap();
        let mut io=FixtureDecisionIo{file:&mut file,start:4096,allowed_index:2,writes:0,fenced:false,fault:FixtureFault::None};
        assert_eq!(io.read_image().unwrap(),vec![0x42;4*4096]);
        assert!(io.write_slot(0,&[0x11;4096]).is_err());
        assert_eq!(io.writes,0);
        io.write_slot(2,&[0x11;4096]).unwrap();
        io.flush().unwrap();
        assert!(io.write_slot(2,&[0x22;4096]).is_err());
        assert_eq!(io.writes,1);
        let after=io.read_image().unwrap();
        assert_eq!(&after[8192..12288],&[0x11;4096]);
        drop(io);
        assert_eq!(hash_outside_slot(&mut file,3*4096).unwrap(),outside);
        drop(file);
        std::fs::remove_file(src).unwrap();
    }

    #[test]
    fn fixture_prefix_persists_only_requested_bytes() {
        use soso_update_core::txn::native_publish::DecisionIo;
        let (src, _) = temp_paths();
        for n in [0,64,512,4096] {
            std::fs::write(&src,vec![0x42;6*4096]).unwrap();
            let mut file=OpenOptions::new().read(true).write(true).open(&src).unwrap();
            let outside=hash_outside_slot(&mut file,3*4096).unwrap();
            let mut io=FixtureDecisionIo{file:&mut file,start:4096,allowed_index:2,
                writes:0,fenced:false,fault:FixtureFault::Prefix(n)};
            assert!(io.write_slot(2,&[0x11;4096]).is_err());
            io.fence_uncertain();
            assert!(io.write_slot(2,&[0x22;4096]).is_err());
            assert_eq!(io.writes,1);
            drop(io);
            drop(file);
            let mut fresh=File::open(&src).unwrap();
            let mut page=[0;4096];
            at(&mut fresh,3*4096,&mut page).unwrap();
            assert!(page[..n].iter().all(|&b|b==0x11));
            assert!(page[n..].iter().all(|&b|b==0x42));
            assert_eq!(hash_outside_slot(&mut fresh,3*4096).unwrap(),outside);
        }
        std::fs::remove_file(src).unwrap();
    }

    #[test]
    fn sparse_range_digest_detects_data_and_new_nonzero_bytes_in_holes() {
        use std::io::{Seek,SeekFrom,Write};
        let (src,_) = temp_paths();
        let file=OpenOptions::new().read(true).write(true).create_new(true).open(&src).unwrap();
        let len=64*1024*1024u64;
        file.set_len(len).unwrap();
        let empty=hash_sparse_range(&file,0,len).unwrap();
        let mut writer=file.try_clone().unwrap();
        writer.seek(SeekFrom::Start(2*1024*1024)).unwrap();
        writer.write_all(b"first allocated range").unwrap();
        let first=hash_sparse_range(&file,0,len).unwrap();
        assert_ne!(empty,first);
        writer.seek(SeekFrom::Start(48*1024*1024)).unwrap();
        writer.write_all(b"new non-zero bytes in a former hole").unwrap();
        let second=hash_sparse_range(&file,0,len).unwrap();
        assert_ne!(first,second);
        drop(writer);
        drop(file);
        std::fs::remove_file(src).unwrap();
    }

    #[test]
    fn sparse_copy_preserves_logical_bytes_and_file_length() {
        let (src, dst) = temp_paths();
        let source = OpenOptions::new().read(true).write(true).create_new(true).open(&src).unwrap();
        let target = OpenOptions::new().read(true).write(true).create_new(true).open(&dst).unwrap();
        let len = 32 * 1024 * 1024u64;
        source.set_len(len).unwrap();
        let mut writer = source.try_clone().unwrap();
        writer.seek(SeekFrom::Start(3 * 1024 * 1024)).unwrap();
        writer.write_all(b"first sparse extent").unwrap();
        writer.seek(SeekFrom::Start(25 * 1024 * 1024)).unwrap();
        writer.write_all(b"second sparse extent").unwrap();
        drop(writer);
        if copy_sparse_range(&source, &target, 0, len).unwrap().is_some() {
            target.set_len(len).unwrap();
            assert_eq!(source.metadata().unwrap().len(), target.metadata().unwrap().len());
            assert_eq!(
                hash_sparse_range(&source, 0, len).unwrap(),
                hash_sparse_range(&target, 0, len).unwrap()
            );
        }
        drop(source);
        drop(target);
        std::fs::remove_file(src).unwrap();
        std::fs::remove_file(dst).unwrap();
    }

    #[test]
    fn sparse_digest_ignores_all_zero_allocation_layout() {
        let (sparse_path, dense_path) = temp_paths();
        let sparse = OpenOptions::new().read(true).write(true).create_new(true)
            .open(&sparse_path).unwrap();
        let dense = OpenOptions::new().read(true).write(true).create_new(true)
            .open(&dense_path).unwrap();
        let len = 8 * 1024 * 1024u64;
        sparse.set_len(len).unwrap();
        dense.set_len(len).unwrap();
        let mut writer = dense.try_clone().unwrap();
        writer.write_all(&vec![0u8; len as usize]).unwrap();
        assert_eq!(
            hash_sparse_range(&sparse, 0, len).unwrap(),
            hash_sparse_range(&dense, 0, len).unwrap()
        );
        drop(writer);
        drop(sparse);
        drop(dense);
        std::fs::remove_file(sparse_path).unwrap();
        std::fs::remove_file(dense_path).unwrap();
    }

    #[test]
    fn boot_pin_requires_exact_external_digest() {
        assert!(trusted_pin(&"a".repeat(64)).is_ok());
        assert!(trusted_pin(&"A".repeat(64)).is_err());
        assert!(trusted_pin(&"z".repeat(64)).is_err());
        assert!(trusted_pin("abc").is_err());
        let (src, _) = temp_paths();
        std::fs::write(&src, b"boot binary").unwrap();
        assert_eq!(hash_regular(&src).unwrap(), soso_update_core::sha256(b"boot binary"));
        std::fs::write(&src, b"boot binary changed").unwrap();
        assert_ne!(hash_regular(&src).unwrap(), soso_update_core::sha256(b"boot binary"));
        std::fs::remove_file(src).unwrap();
    }

    /// FAT32 with one-sector clusters inside a partition whose first LBA is
    /// itself unaligned, so only absolute arithmetic can pass.
    fn fat_image(path: &Path) -> Part {
        let part = Part { first: 5, sectors: 80_000, guid: gptdisk::Guid([0; 16]) };
        let fat = path.with_extension("fat");
        File::create(&fat).unwrap().set_len(part.sectors * 512).unwrap();
        let out = std::process::Command::new("mkfs.fat").args(["-F", "32", "-s", "1"]).arg(&fat)
            .output().expect("mkfs.fat (dosfstools) is required");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let mut img = File::create(path).unwrap();
        img.seek(SeekFrom::Start(part.first * 512)).unwrap();
        std::io::copy(&mut File::open(&fat).unwrap(), &mut img).unwrap();
        std::fs::remove_file(&fat).unwrap();
        part
    }

    fn fsck(path: &Path, part: Part) {
        let fat = path.with_extension("fat");
        let mut img = File::open(path).unwrap();
        img.seek(SeekFrom::Start(part.first * 512)).unwrap();
        std::io::copy(&mut img.take(part.sectors * 512), &mut File::create(&fat).unwrap()).unwrap();
        crate::fat32_write::refresh_offline_fsinfo(&fat).unwrap();
        let out = std::process::Command::new("fsck.fat").arg("-n").arg(&fat).output().unwrap();
        std::fs::remove_file(&fat).unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    }

    #[test]
    fn kernel_pair_is_aligned_from_every_offset_and_created_when_missing() {
        const SIZE: usize = soso_update_core::txn::kernel_pair::IMAGE_SIZE;
        let (path, _) = temp_paths();
        let mut unaligned = 0;
        // None: ESP older than A2. Some(n): n sectors allocated before it.
        for padding in std::iter::once(None).chain((1..=8).map(Some)) {
            let esp = fat_image(&path);
            let mut file = OpenOptions::new().read(true).write(true).open(&path).unwrap();
            let mut vol = Volumen::abrir(Esp { file: &mut file, part: esp }).unwrap();
            let want: Vec<u8> = if let Some(n) = padding {
                vol.asegurar_contiguo(b"PADDING ", b"BIN", n * 512).unwrap();
                let slot = vol.asegurar_contiguo(b"SOSONXT ", b"MET", SIZE as u32).unwrap();
                let data: Vec<u8> = (0..SIZE).map(|i| (i / 512 + i) as u8).collect();
                for (i, sector) in data.chunks(512).enumerate() {
                    vol.dispositivo().escribir(slot.data_lba + i as u64, sector).unwrap();
                }
                if check_kernel_pair_alignment(&mut vol, esp).is_err() { unaligned += 1; }
                data
            } else {
                assert!(check_kernel_pair_alignment(&mut vol, esp).is_err());
                vec![0; SIZE]
            };
            let neighbor = vol.asegurar_contiguo(b"NEIGHBOR", b"BIN", 1024).unwrap();
            vol.dispositivo().escribir(neighbor.data_lba, &[0xa5; 512]).unwrap();

            assert_eq!(align_kernel_pair(&mut vol, esp).unwrap(), want);
            check_kernel_pair_alignment(&mut vol, esp).unwrap();
            drop(vol);

            // Reopen: the result must be on disk, not in the volume state.
            let mut vol = Volumen::abrir(Esp { file: &mut file, part: esp }).unwrap();
            check_kernel_pair_alignment(&mut vol, esp).unwrap();
            assert_eq!(read_slot(&mut vol, esp, b"SOSONXT ", b"MET", SIZE).unwrap(), want);
            assert_eq!(vol.localizar(b"NEIGHBOR", b"BIN", 1024).unwrap(), neighbor);
            assert_eq!(read_slot(&mut vol, esp, b"NEIGHBOR", b"BIN", 1024).unwrap()[..512], [0xa5; 512]);
            drop(vol);
            drop(file);
            fsck(&path, esp); // no leaked or cross-linked chains
        }
        assert_eq!(unaligned, 7, "the fixture must really start unaligned");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn failed_preparation_never_overwrites_or_leaves_output() {
        let (src, dst) = temp_paths();
        let data = vec![0x42; 512*128];
        std::fs::write(&src, &data).unwrap();
        std::fs::write(&dst, b"existing output").unwrap();
        assert!(prepare_copy(&src, &dst).is_err());
        assert_eq!(std::fs::read(&dst).unwrap(), b"existing output");
        assert!(prepare_copy(&src, &src).is_err());
        std::fs::remove_file(&dst).unwrap();
        assert!(prepare_copy(&src, &dst).is_err());
        assert!(!dst.exists());
        assert_eq!(std::fs::read(&src).unwrap(), data);
        std::fs::remove_file(&src).unwrap();
    }
}
