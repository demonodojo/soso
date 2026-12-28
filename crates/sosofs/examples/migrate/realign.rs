//! Realigning migration of an installed root that does not start on a
//! 4 KiB boundary. Installers before the aligned layout cloned a live image
//! whose partitions start two sectors past a block boundary; v12 roots
//! must be block aligned (whole-block writes are what makes a power cut
//! leave either the old or the new block, never a mix).
//!
//! The ordinary in-place protocol only writes blocks that are free in the
//! v11 generation, so the target stays recoverable from its own contents.
//! Moving the start shifts every block, so here the backup is the only
//! source of truth from the first write on:
//!
//! 1. the original GPT and partition position go to a sidecar next to the
//!    backup (durable before any write to the target);
//! 2. both v11 headers are fenced, so no kernel mounts a half-moved root;
//! 3. the complete v12, built from the backup, is written to the aligned
//!    extent and verified block by block;
//! 4. the GPT entry moves to the aligned extent in both copies.
//!
//! An interruption anywhere is undone by `--recover`, which writes the
//! backup and the saved GPT back and only then removes the sidecar. The
//! aligned extent is up to one block shorter than the old one; the v12
//! filesystem declares that smaller size, so the v11 tail must be free.
use super::{fs_error,gpt,Image,Result,scratch_image,temporary_image};
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use gptdisk::SECTOR;
use sosofs::layout::{InodeItem, InodePermissions, Superblock, MAGIC_MIGRATING};
use sosofs::migration::{publish_copy_on_disk,verify_copy,geometry_work_limit};
use sosofs::FsError;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const PER_BLOCK: u64 = (BLOCK_SIZE / SECTOR) as u64;
const MAGIC: &[u8; 8] = b"SOSORLN1";

/// Where the root is and where it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Plan {
    pub old_first: u64,
    pub old_last: u64,
    pub new_first: u64,
    /// Blocks of the aligned extent, and of the migrated filesystem.
    pub new_blocks: u64,
}

impl Plan {
    fn old_blocks(&self) -> u64 { (self.old_last + 1 - self.old_first) / PER_BLOCK }
    fn new_last(&self) -> u64 { self.new_first + self.new_blocks * PER_BLOCK - 1 }
}

/// `None` when the partition already starts on a block boundary: the
/// ordinary in-place protocol applies.
pub(super) fn plan(disk: &mut File, bytes: u64, number: usize) -> Result<Option<Plan>> {
    let (old_first, old_last) = gpt::root_extent(disk, bytes, number)?;
    if old_first % PER_BLOCK == 0 { return Ok(None); }
    let new_first = old_first.next_multiple_of(PER_BLOCK);
    let new_blocks = (old_last + 1).saturating_sub(new_first) / PER_BLOCK;
    if new_blocks < 4 { return Err("root partition too small to realign".into()); }
    Ok(Some(Plan { old_first, old_last, new_first, new_blocks }))
}

/// The v11 backup as a filesystem of `blocks` blocks: both header slots
/// read as the latest v11 header with the smaller block count. Read-only.
pub(super) struct Shrunk<'a> {
    inner: &'a mut Image,
    blocks: u64,
    header: Block,
}

impl<'a> Shrunk<'a> {
    /// Refuse unless every block from `blocks` on is free in the latest v11
    /// generation and the bitmap keeps its size.
    pub(super) fn new(inner: &'a mut Image, blocks: u64) -> Result<Self> {
        let mut best: Option<(Superblock, Block)> = None;
        for slot in 0..2 {
            let mut block = [0; BLOCK_SIZE];
            inner.read_block(slot, &mut block).map_err(|e| format!("backup read: {e:?}"))?;
            if let Some(sb) = Superblock::parse(&block)
                && best.as_ref().is_none_or(|(b, _)| sb.generation.get() > b.generation.get()) {
                best = Some((sb, block));
            }
        }
        let (mut sb, mut header) = best.ok_or("backup has no valid v11 header")?;
        let old = sb.block_count.get();
        if blocks > old { return Err("aligned extent larger than the filesystem".into()); }
        let bits = BLOCK_SIZE as u64 * 8;
        if blocks.div_ceil(bits) != u64::from(sb.bitmap_blocks.get()) {
            return Err("realigning would change the bitmap size; not supported".into());
        }
        let start = sb.bitmap_start.get();
        let mut map = [0; BLOCK_SIZE];
        for b in blocks..old {
            if b == blocks || b % bits == 0 {
                inner.read_block(start + b / bits, &mut map).map_err(|e| format!("bitmap read: {e:?}"))?;
            }
            let bit = (b % bits) as usize;
            if map[bit / 8] & (1 << (bit % 8)) != 0 {
                return Err(format!("block {b} is in use; the aligned root has only {blocks} blocks"));
            }
        }
        sb.block_count = blocks.into();
        sb.write_to_block(&mut header);
        Ok(Self { inner, blocks, header })
    }
}

impl BlockDevice for Shrunk<'_> {
    fn block_count(&self) -> u64 { self.blocks }
    fn read_block(&mut self, b: u64, out: &mut Block) -> std::result::Result<(), BlockError> {
        if b >= self.blocks { return Err(BlockError::OutOfRange); }
        if b < 2 { out.copy_from_slice(&self.header); return Ok(()); }
        self.inner.read_block(b, out)
    }
    fn write_block(&mut self, _: u64, _: &Block) -> std::result::Result<(), BlockError> {
        Err(BlockError::Io)
    }
    fn flush(&mut self) -> std::result::Result<(), BlockError> { Ok(()) }
}

/// The sidecar next to `backup`.
pub(super) fn sidecar(backup: &Path) -> PathBuf {
    let mut name = backup.file_name().unwrap_or_default().to_os_string();
    name.push(".realign");
    backup.with_file_name(name)
}

/// Everything recovery needs that the backup does not hold.
struct Record { disk_bytes: u64, plan: Plan, tail: Vec<u8>, gpt: gpt::Snapshot }

fn put(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u64).to_le_bytes());
    out.extend_from_slice(data);
}

impl Record {
    fn encode(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        let p = &self.plan;
        for v in [self.disk_bytes, p.old_first, p.old_last, p.new_first, p.new_blocks] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        put(&mut out, &self.tail);
        for (lba, data) in &self.gpt {
            out.extend_from_slice(&lba.to_le_bytes());
            put(&mut out, data);
        }
        let crc = sosofs::crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    fn decode(raw: &[u8]) -> Result<Self> {
        let bad = || "corrupt realign record".to_string();
        let (body, crc) = raw.split_at_checked(raw.len().checked_sub(4).ok_or_else(bad)?).ok_or_else(bad)?;
        if !body.starts_with(MAGIC) || sosofs::crc32c(body).to_le_bytes() != crc { return Err(bad()); }
        let mut at = MAGIC.len();
        let u64_at = |at: &mut usize| -> Result<u64> {
            let v = body.get(*at..*at + 8).ok_or_else(bad)?;
            *at += 8;
            Ok(u64::from_le_bytes(v.try_into().unwrap()))
        };
        let mut nums = [0u64; 5];
        for n in &mut nums { *n = u64_at(&mut at)?; }
        let bytes = |at: &mut usize| -> Result<Vec<u8>> {
            let len = usize::try_from(u64_at(at)?).map_err(|_| bad())?;
            let v = body.get(*at..at.checked_add(len).ok_or_else(bad)?).ok_or_else(bad)?.to_vec();
            *at += len;
            Ok(v)
        };
        let tail = bytes(&mut at)?;
        let lba0 = u64_at(&mut at)?;
        let gpt0 = bytes(&mut at)?;
        let lba1 = u64_at(&mut at)?;
        let gpt1 = bytes(&mut at)?;
        if at != body.len() { return Err(bad()); }
        let [disk_bytes, old_first, old_last, new_first, new_blocks] = nums;
        Ok(Self { disk_bytes, plan: Plan { old_first, old_last, new_first, new_blocks },
            tail, gpt: [(lba0, gpt0), (lba1, gpt1)] })
    }
}

fn read_exact_at(file: &mut File, offset: u64, buf: &mut [u8]) -> Result<()> {
    file.seek(SeekFrom::Start(offset)).and_then(|_| file.read_exact(buf)).map_err(|e| e.to_string())
}
fn write_all_at(file: &mut File, offset: u64, buf: &[u8]) -> Result<()> {
    file.seek(SeekFrom::Start(offset)).and_then(|_| file.write_all(buf)).map_err(|e| e.to_string())
}
fn sync_dir(path: &Path) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    File::open(parent).and_then(|f| f.sync_all()).map_err(|e| format!("directory sync: {e}"))
}

/// Byte-compare the old extent's whole blocks with the backup.
fn same_as_backup(disk: &mut File, plan: &Plan, backup: &mut Image) -> Result<bool> {
    let mut a = [0; BLOCK_SIZE];
    let mut b = [0; BLOCK_SIZE];
    for block in 0..plan.old_blocks() {
        backup.read_block(block, &mut a).map_err(|e| format!("backup read: {e:?}"))?;
        read_exact_at(disk, plan.old_first * SECTOR as u64 + block * BLOCK_SIZE as u64, &mut b)?;
        if a != b { return Ok(false); }
    }
    Ok(true)
}

/// Migrate the misaligned root of `disk` to v12 at the aligned extent.
pub(super) fn migrate<F>(disk: File, disk_bytes: u64, backup_path: &Path, backup: &mut Image,
    plan: Plan, policy: F) -> Result<()>
where F: FnMut(u64, &InodeItem) -> std::result::Result<InodePermissions, FsError> {
    let mut disk = disk;
    if backup.blocks != plan.old_blocks() {
        return Err("backup must be an exact-size standalone partition image".into());
    }
    // Require a byte-identical backup before touching the target.
    if !same_as_backup(&mut disk, &plan, backup)? {
        return Err("backup differs from the installed root".into());
    }
    let mut shrunk = Shrunk::new(backup, plan.new_blocks)?;
    let tail_at = (plan.old_first + plan.old_blocks() * PER_BLOCK) * SECTOR as u64;
    let mut tail = vec![0u8; ((plan.old_last + 1) * SECTOR as u64 - tail_at) as usize];
    read_exact_at(&mut disk, tail_at, &mut tail)?;
    let record = Record { disk_bytes, plan, tail, gpt: gpt::snapshot(&mut disk, disk_bytes)? };

    // Finish and verify an independent candidate before fencing the
    // old GPT root. Insufficient workspace or policy failures therefore
    // leave the installed disk byte-identical.
    let dir=backup_path.parent().filter(|p|!p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let limit=geometry_work_limit(&shrunk);
    let (_scratch_temp,mut work)=scratch_image(&mut shrunk,dir,limit)?;
    let (_candidate_temp,mut candidate)=temporary_image(dir,"realign",plan.new_blocks)?;
    let report=publish_copy_on_disk(&mut shrunk,&mut work,&mut candidate,limit,policy).map_err(fs_error)?;
    verify_copy(&mut shrunk,&mut candidate,limit).map_err(fs_error)?;
    drop(work);


    // 1. Durable recovery record before the first target write.
    let side = sidecar(backup_path);
    let mut f = OpenOptions::new().write(true).create_new(true).open(&side)
        .map_err(|e| format!("realign record {}: {e}", side.display()))?;
    f.write_all(&record.encode()).and_then(|_| f.sync_all()).map_err(|e| e.to_string())?;
    sync_dir(&side)?;
    let fail = |e: String| format!("{e}; target modified: run --recover with this backup");

    // 2. Fence both v11 headers at the old position.
    let old_at = plan.old_first * SECTOR as u64;
    let mut header = [0; BLOCK_SIZE];
    for slot in 0..2u64 {
        read_exact_at(&mut disk, old_at + slot * BLOCK_SIZE as u64, &mut header)?;
        header[..8].copy_from_slice(&MAGIC_MIGRATING);
        write_all_at(&mut disk, old_at + slot * BLOCK_SIZE as u64, &header).map_err(fail)?;
    }
    disk.sync_all().map_err(|e| fail(e.to_string()))?;

    // 3. Fresh header slots at the aligned extent, then the whole v12.
    let mut target = Image { file: disk, offset: plan.new_first * SECTOR as u64,
        blocks: plan.new_blocks, writable: true };
    let zero = [0; BLOCK_SIZE];
    for slot in 0..2 { target.write_block(slot, &zero).map_err(|e| fail(format!("{e:?}")))?; }
    target.flush().map_err(|e| fail(format!("{e:?}")))?;
    // Copy and verify all non-header blocks before publishing either
    // v12 header. The recovery record is already durable.
    let mut expected=[0;BLOCK_SIZE];
    let mut actual=[0;BLOCK_SIZE];
    for b in 2..plan.new_blocks{
        candidate.read_block(b,&mut expected).map_err(|e|fail(format!("{e:?}")))?;
        target.write_block(b,&expected).map_err(|e|fail(format!("{e:?}")))?;
    }
    target.flush().map_err(|e|fail(format!("{e:?}")))?;
    for b in 2..plan.new_blocks{
        candidate.read_block(b,&mut expected).map_err(|e|fail(format!("{e:?}")))?;
        target.invalidate_block(b);
        target.read_block(b,&mut actual).map_err(|e|fail(format!("{e:?}")))?;
        if actual!=expected{return Err(fail("aligned candidate readback mismatch".into()));}
    }
    for slot in 0..2{
        candidate.read_block(slot,&mut expected).map_err(|e|fail(format!("{e:?}")))?;
        target.write_block(slot,&expected).map_err(|e|fail(format!("{e:?}")))?;
        target.flush().map_err(|e|fail(format!("{e:?}")))?;
        target.invalidate_block(slot);
        target.read_block(slot,&mut actual).map_err(|e|fail(format!("{e:?}")))?;
        if actual!=expected{return Err(fail("aligned header readback mismatch".into()));}
    }
    verify_copy(&mut shrunk,&mut target,limit).map_err(|e|fail(fs_error(e)))?;

    // 4. Point the GPT at it.
    let mut disk = target.file;
    gpt::move_entry(&mut disk, disk_bytes, 2, plan.new_first, plan.new_last()).map_err(fail)?;
    disk.sync_all().map_err(|e| fail(e.to_string()))?;
    println!("{report:?}; root realigned from LBA {} to LBA {} ({} blocks); \
        experimental v12 image, NOT bootable; retain backup and {}",
        plan.old_first, plan.new_first, plan.new_blocks, side.display());
    Ok(())
}

/// `--verify` against a realigned target: the backup as the shrunk v11.
pub(super) fn verify(backup_path: &Path, target: &mut Image) -> Result<Option<String>> {
    let side = sidecar(backup_path);
    let Ok(raw) = std::fs::read(&side) else { return Ok(None) };
    let record = Record::decode(&raw)?;
    let mut backup = Image::open(backup_path)?;
    let mut shrunk = Shrunk::new(&mut backup, record.plan.new_blocks)?;
    let limit=geometry_work_limit(&shrunk);
    let report=verify_copy(&mut shrunk,target,limit).map_err(fs_error)?;
    Ok(Some(format!("{report:?}")))
}

/// Undo a realigning migration, complete or interrupted. `None` when the
/// backup has no realign record: the ordinary recovery applies.
pub(super) fn recover(disk: &mut File, disk_bytes: u64, backup_path: &Path, backup: &mut Image)
    -> Result<Option<()>> {
    let side = sidecar(backup_path);
    let raw = match std::fs::read(&side) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("realign record {}: {e}", side.display())),
    };
    let record = Record::decode(&raw)?;
    let plan = record.plan;
    if record.disk_bytes != disk_bytes { return Err("realign record is for another disk".into()); }
    if backup.blocks != plan.old_blocks() {
        return Err("backup does not match the realign record".into());
    }
    // Data first, GPT last: until the GPT is back, nothing mounts the root.
    let old_at = plan.old_first * SECTOR as u64;
    let mut block = [0; BLOCK_SIZE];
    for b in 0..backup.blocks {
        backup.read_block(b, &mut block).map_err(|e| format!("backup read: {e:?}"))?;
        write_all_at(disk, old_at + b * BLOCK_SIZE as u64, &block)?;
    }
    write_all_at(disk, old_at + backup.blocks * BLOCK_SIZE as u64, &record.tail)?;
    disk.sync_all().map_err(|e| e.to_string())?;
    if !same_as_backup(disk, &plan, backup)? { return Err("restored root did not read back".into()); }
    gpt::restore(disk, &record.gpt)?;
    disk.sync_all().map_err(|e| e.to_string())?;
    if gpt::root_extent(disk, disk_bytes, 2)? != (plan.old_first, plan.old_last) {
        return Err("restored GPT does not hold the original root".into());
    }
    std::fs::remove_file(&side).map_err(|e| e.to_string())?;
    sync_dir(&side)?;
    println!("original generation and partition position restored; retain backup");
    Ok(Some(()))
}
