//! Conversion of an installed root from v11 to v12 on its own disk.
//!
//! There is no second copy of the root. What makes it reversible is that the
//! conversion only ever writes blocks that are free in the v11 generation, plus
//! the two superblocks, and that both original superblocks travel inside every
//! superblock written since (they use 56 of the 4096 bytes). So going back is
//! rewriting two blocks, and any single surviving superblock says how.
//!
//! ```text
//!   v11 ──convert──▶ Ready ──begin_trial──▶ Trying ──confirm──▶ v12
//!    ▲                 │                      │
//!    └────roll_back────┴──────────────────────┘
//! ```
//!
//! A volume found in `Trying` at boot was started once and never accredited, so
//! the caller rolls it back. While `Trying`, v12 writes normally but every block
//! of the v11 generation stays pinned. Accreditation publishes two generations
//! without the record; after that there is no way back.
use crate::layout::*;
use crate::migration::*;
use crate::policy::{classify, ProductionPolicy};
use crate::{FsError, Sosofs};
use alloc::vec::Vec;
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use core::cell::RefCell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Published and never mounted.
    Ready,
    /// Mounted by some boot that has not accredited it.
    Trying,
}

/// Both v11 superblocks, kept in the unused part of the first sector of a
/// superblock: a disk writes that sector whole or not at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    pub phase: Phase,
    latest: u8,
    headers: [[u8; Superblock::SIZE]; 2],
}

impl Record {
    const AT: usize = 64;
    const MAGIC: [u8; 8] = *b"SOSOCNV1";
    const SIZE: usize = 16 + 2 * Superblock::SIZE;

    /// `None` for an ordinary superblock and for a damaged record alike: the
    /// caller must not treat a record it cannot trust as a way back.
    pub fn parse(block: &Block) -> Option<Self> {
        let raw = &block[Self::AT..Self::AT + Self::SIZE];
        if raw[..8] != Self::MAGIC
            || raw[8..12] != crate::crc32c(&raw[12..]).to_le_bytes() { return None; }
        let phase = match raw[12] { 1 => Phase::Ready, 2 => Phase::Trying, _ => return None };
        if raw[13] > 1 || raw[14..16] != [0; 2] { return None; }
        let mut headers = [[0; Superblock::SIZE]; 2];
        for (i, h) in headers.iter_mut().enumerate() {
            h.copy_from_slice(&raw[16 + i * Superblock::SIZE..][..Superblock::SIZE]);
        }
        let record = Self { phase, latest: raw[13], headers };
        record.original()?;
        Some(record)
    }

    pub(crate) fn write_to_block(&self, block: &mut Block) {
        let raw = &mut block[Self::AT..Self::AT + Self::SIZE];
        raw.fill(0);
        raw[..8].copy_from_slice(&Self::MAGIC);
        raw[12] = match self.phase { Phase::Ready => 1, Phase::Trying => 2 };
        raw[13] = self.latest;
        for (i, h) in self.headers.iter().enumerate() {
            raw[16 + i * Superblock::SIZE..][..Superblock::SIZE].copy_from_slice(h);
        }
        let crc = crate::crc32c(&raw[12..]);
        raw[8..12].copy_from_slice(&crc.to_le_bytes());
    }

    fn header_block(&self, slot: usize) -> Block {
        let mut block = [0; BLOCK_SIZE];
        block[..Superblock::SIZE].copy_from_slice(&self.headers[slot]);
        block
    }

    /// The v11 generation to return to.
    fn original(&self) -> Option<Superblock> {
        Superblock::parse(&self.header_block(self.latest as usize))
    }

    fn same_origin(&self, other: &Self) -> bool {
        self.latest == other.latest && self.headers == other.headers
    }

    fn fence(&self) -> Block {
        let mut block = [0; BLOCK_SIZE];
        block[..8].copy_from_slice(&MAGIC_MIGRATING);
        self.write_to_block(&mut block);
        block
    }

    /// Every block the v11 generation uses, bitmap included.
    pub(crate) fn pinned_blocks<D: BlockDevice>(&self, dev: &mut D) -> Result<Vec<u8>, FsError> {
        let sb = self.original().ok_or(FsError::Corrupt)?;
        let start = sb.bitmap_start.get();
        let n = u64::from(sb.bitmap_blocks.get());
        if n != sb.block_count.get().div_ceil(BLOCK_SIZE as u64 * 8)
            || start.checked_add(n).is_none_or(|end| end > dev.block_count()) {
            return Err(FsError::Corrupt);
        }
        let len = n as usize * BLOCK_SIZE;
        let mut map = Vec::new();
        map.try_reserve_exact(len).map_err(|_| FsError::NoSpace)?;
        map.resize(len, 0);
        for (i, chunk) in map.chunks_exact_mut(BLOCK_SIZE).enumerate() {
            let block: &mut Block = chunk.try_into().map_err(|_| FsError::Corrupt)?;
            dev.read_block(start + i as u64, block).map_err(|_| FsError::Io)?;
        }
        for b in [0, 1].into_iter().chain(start..start + n) {
            map[(b / 8) as usize] |= 1 << (b % 8);
        }
        Ok(map)
    }
}

/// What the two superblocks of a root say about a conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Ordinary v11 volume.
    Legacy,
    /// Ordinary v12 volume, never converted here or already accredited.
    Native,
    Ready,
    Trying,
    /// A conversion or a return to v11 was cut short: finish going back.
    Interrupted,
}

struct Slots {
    state: State,
    record: Option<Record>,
}

fn inspect<D: BlockDevice>(dev: &mut D) -> Result<Slots, FsError> {
    let mut blocks = [[0; BLOCK_SIZE]; 2];
    for slot in 0..2 { uncached(dev, slot, &mut blocks[slot as usize])?; }
    let markers = [format_marker(&blocks[0]), format_marker(&blocks[1])];
    let plain = |state| Ok(Slots { state, record: None });
    if markers.contains(&FormatMarker::Migrating) {
        // One superblock of the pair may be torn, but not the fence itself.
        let mut found: Option<Record> = None;
        for (block, marker) in blocks.iter().zip(markers) {
            if matches!(marker, FormatMarker::UnknownSosofs | FormatMarker::Legacy10) {
                return Err(FsError::Corrupt);
            }
            if let Some(r) = Record::parse(block) {
                if found.is_some_and(|f| !f.same_origin(&r)) { return Err(FsError::Corrupt); }
                found = Some(r);
            }
        }
        // Without a record this fence belongs to the offline host tool.
        let record = Some(found.ok_or(FsError::Corrupt)?);
        return Ok(Slots { state: State::Interrupted, record });
    }
    if markers == [FormatMarker::Permissions12; 2] {
        let mut newest: Option<(u64, Option<Record>)> = None;
        for block in &blocks {
            let mut legacy = *block;
            legacy[..8].copy_from_slice(&MAGIC);
            let Some(sb) = Superblock::parse(&legacy) else { continue; };
            let (generation, record) = (sb.generation.get(), Record::parse(block));
            newest = match newest {
                Some((g, r)) if g > generation => Some((g, r)),
                // The pair is rewritten one by one when a trial begins.
                Some((g, Some(r))) if g == generation && r.phase == Phase::Trying => Some((g, Some(r))),
                _ => Some((generation, record)),
            };
        }
        let (_, record) = newest.ok_or(FsError::NoValidSuperblock)?;
        return Ok(Slots { record, state: match record.map(|r| r.phase) {
            None => State::Native,
            Some(Phase::Ready) => State::Ready,
            Some(Phase::Trying) => State::Trying,
        }});
    }
    if markers.iter().all(|m| matches!(m, FormatMarker::Legacy11 | FormatMarker::Other))
        && markers.contains(&FormatMarker::Legacy11) { return plain(State::Legacy); }
    Err(FsError::Corrupt)
}

pub fn state<D: BlockDevice>(dev: &mut D) -> Result<State, FsError> {
    inspect(dev).map(|s| s.state)
}

/// Lets the staged candidate and its verification read the same device.
struct Shared<'a, D>(&'a RefCell<&'a mut D>);
impl<D: BlockDevice> BlockDevice for Shared<'_, D> {
    fn block_count(&self) -> u64 { self.0.borrow().block_count() }
    fn read_block(&mut self, b: u64, buf: &mut Block) -> Result<(), BlockError> {
        self.0.borrow_mut().read_block(b, buf)
    }
    fn write_block(&mut self, _: u64, _: &Block) -> Result<(), BlockError> { Err(BlockError::Io) }
    fn flush(&mut self) -> Result<(), BlockError> { Err(BlockError::Io) }
    fn invalidate_block(&mut self, b: u64) { self.0.borrow_mut().invalidate_block(b) }
}

/// The volume as v11 would see it: original superblocks over today's blocks.
struct AsLegacy<'a, D> { dev: &'a mut D, record: Record }
impl<D: BlockDevice> BlockDevice for AsLegacy<'_, D> {
    fn block_count(&self) -> u64 { self.dev.block_count() }
    fn read_block(&mut self, b: u64, buf: &mut Block) -> Result<(), BlockError> {
        if b < 2 { *buf = self.record.header_block(b as usize); return Ok(()); }
        self.dev.read_block(b, buf)
    }
    fn write_block(&mut self, _: u64, _: &Block) -> Result<(), BlockError> { Err(BlockError::Io) }
    fn flush(&mut self) -> Result<(), BlockError> { Err(BlockError::Io) }
    fn invalidate_block(&mut self, b: u64) { self.dev.invalidate_block(b) }
}

/// Order-sensitive summary of a tree without holding it in memory, so that a
/// large root can be compared with its candidate inside the kernel heap.
#[derive(PartialEq, Eq)]
pub(crate) struct Summary {
    pub(crate) items: u64,
    pub(crate) digest: u64,
    pub(crate) extents: Vec<(u64, u32, u32)>,
}

/// `elsewhere`: the same tree at other blocks gives the same digest.
pub(crate) fn summarize<D: BlockDevice>(fs: &mut Sosofs<D>, v12: bool, elsewhere: bool, limit: usize)
    -> Result<Summary, FsError> {
    use zerocopy::FromBytes;
    let mut out = Summary { items: 0, digest: 0xcbf2_9ce4_8422_2325, extents: Vec::new() };
    let total = fs.block_count();
    walk_tree(fs, limit, |record| {
        let TreeRecord::Item(key, payload) = record else { return Ok(()); };
        let mut payload = *payload;
        if key.kind == KIND_INODE {
            if v12 {
                InodePermissions::decode(&payload).ok_or(FsError::Corrupt)?;
                payload[24..40].fill(0);
            }
        } else if key.kind == KIND_EXTENT {
            let (e, _) = ExtentItem::read_from_prefix(&payload).map_err(|_| FsError::Corrupt)?;
            let (start, n) = (e.start_block.get(), e.block_count.get());
            if start < 2 || n == 0 || u64::from(n) > EXTENT_MAX_BLOCKS
                || start.checked_add(n.into()).is_none_or(|end| end > total) {
                return Err(FsError::Corrupt);
            }
            out.extents.try_reserve(1).map_err(|_| FsError::NoSpace)?;
            out.extents.push((start, n, e.crc.get()));
            if elsewhere { payload[..8].fill(0); }
        } else if key.kind != KIND_DIRENT { return Err(FsError::Corrupt); }
        let mut mix = |bytes: &[u8]| for &b in bytes {
            out.digest = (out.digest ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        };
        mix(&key.inode.to_le_bytes());
        mix(&[key.kind]);
        mix(&key.offset.to_le_bytes());
        mix(&payload);
        out.items += 1;
        Ok(())
    })?;
    if out.extents.iter().any(|&(start, n, _)|
        (start..start + u64::from(n)).any(|b| !fs.bloque_en_uso(b))) {
        return Err(FsError::Corrupt);
    }
    Ok(out)
}

/// Read every file block and check it against its checksum.
pub(crate) fn check_data<D: BlockDevice>(dev: &mut D, extents: &[(u64, u32, u32)]) -> Result<(), FsError> {
    let mut bytes = alloc::vec![0; EXTENT_MAX_BLOCKS as usize * BLOCK_SIZE];
    for &(start, n, crc) in extents {
        let data = &mut bytes[..n as usize * BLOCK_SIZE];
        for b in start..start + u64::from(n) { dev.invalidate_block(b); }
        dev.read_blocks(start, data).map_err(|_| FsError::Io)?;
        if crate::crc32c(data) != crc { return Err(FsError::BadChecksum { block: start }); }
    }
    Ok(())
}

/// Convert a v11 root in place and leave it `Ready`. Nothing is written until
/// the whole candidate exists in memory and has been compared with the source,
/// so any refusal (no space, damaged data, too many files) leaves v11 as it was.
/// `limit` bounds inodes and staged blocks, 4 KiB of memory each.
/// The caller must own the device: v11 cannot be mounted.
pub fn convert<D: BlockDevice>(dev: &mut D, limit: usize, policy: &ProductionPolicy)
    -> Result<PreparationReport, FsError> {
    if inspect(dev)?.state != State::Legacy { return Err(FsError::Corrupt); }
    let source = preflight(dev)?;
    let mut original = [[0; BLOCK_SIZE]; 2];
    for slot in 0..2 { uncached(dev, slot, &mut original[slot as usize])?; }
    let latest = latest_legacy_slot(&original)?;
    let mut headers = [[0; Superblock::SIZE]; 2];
    for (h, block) in headers.iter_mut().zip(&original) {
        h.copy_from_slice(&block[..Superblock::SIZE]);
    }
    let mut record = Record { phase: Phase::Ready, latest: latest as u8, headers };
    if record.original().is_none_or(|sb| sb.generation.get() != source.generation) {
        return Err(FsError::Corrupt);
    }
    let pinned = record.pinned_blocks(dev)?;
    let facts = classify(dev, limit)?;
    let before = summarize(&mut Sosofs::mount(ReadOnly(dev))?, false, false, OFFLINE_LIMIT)?;
    check_data(dev, &before.extents)?;

    let shared = RefCell::new(&mut *dev);
    let mut reader = Shared(&shared);
    let (report, mut scratch) = stage(&mut reader, limit, None,
        |ino, inode| policy.permissions(&facts, ino, inode))?;
    drop(facts);
    let mut block = [0; BLOCK_SIZE];
    scratch.read_block(report.candidate_generation % 2, &mut block).map_err(|_| FsError::Io)?;
    let mut candidate = Superblock::parse(&block).ok_or(FsError::Corrupt)?;
    if candidate.generation.get() != report.candidate_generation { return Err(FsError::Corrupt); }
    candidate.magic = MAGIC_V12;
    let mut published = [0; BLOCK_SIZE];
    candidate.write_to_block(&mut published);
    for slot in 0..2 { scratch.blocks.insert(slot, alloc::boxed::Box::new(published)); }
    if scratch.blocks.keys().any(|&b| b >= source.blocks
        || (b >= 2 && pinned[(b / 8) as usize] & (1 << (b % 8)) != 0)) {
        return Err(FsError::Corrupt);
    }
    let mut candidate = Sosofs::mount_format(scratch, MAGIC_V12)?;
    if summarize(&mut candidate, true, false, OFFLINE_LIMIT)? != before { return Err(FsError::Corrupt); }
    let staged = candidate.into_device().blocks;
    drop(before);

    // First write. Fence the stale slot first: with one fence a v11 kernel can
    // at worst refuse the volume, never mount its older generation.
    let fence = record.fence();
    durable_write(dev, 1 - latest as u64, &fence)?;
    durable_write(dev, latest as u64, &fence)?;
    for (&b, data) in staged.iter().filter(|&(&b, _)| b >= 2) {
        dev.write_block(b, data).map_err(|_| FsError::Io)?;
    }
    dev.flush().map_err(|_| FsError::Io)?;
    for (&b, data) in staged.iter().filter(|&(&b, _)| b >= 2) {
        uncached(dev, b, &mut block)?;
        if block != **data { return Err(FsError::Corrupt); }
    }
    record.phase = Phase::Ready;
    record.write_to_block(&mut published);
    durable_write(dev, latest as u64, &published)?;
    durable_write(dev, 1 - latest as u64, &published)?;
    Ok(report)
}

/// Convert an installed partition using an independently reserved
/// disposable workspace. Same Ready/Trying/rollback record as convert;
/// never place the workspace in a live or potentially allocatable
/// block of the root. The trusted caller owns both physical leases.
/// No source writes before the exact candidate has been verified.
pub fn convert_on_disk<D:BlockDevice,W:BlockDevice>(
    dev:&mut D,work:&mut W,limit:usize,policy:&ProductionPolicy,
)->Result<PreparationReport,FsError>{
    if inspect(dev)?.state!=State::Legacy{return Err(FsError::Corrupt);}
    let source=preflight(dev)?;
    let mut original=[[0;BLOCK_SIZE];2];
    for slot in 0..2{uncached(dev,slot,&mut original[slot as usize])?;}
    let latest=latest_legacy_slot(&original)?;
    let mut headers=[[0;Superblock::SIZE];2];
    for (header,block) in headers.iter_mut().zip(&original){
        header.copy_from_slice(&block[..Superblock::SIZE]);
    }
    let record=Record{phase:Phase::Ready,latest:latest as u8,headers};
    if record.original().is_none_or(|sb|sb.generation.get()!=source.generation){
        return Err(FsError::Corrupt);
    }
    let pinned=record.pinned_blocks(dev)?;
    let facts=classify(dev,limit)?;
    let shared=RefCell::new(&mut *dev);
    let mut reader=Shared(&shared);
    let (report,mut scratch)=crate::migration::disk_scratch::stage_disk(
        &mut reader,work,limit,|ino,inode|policy.permissions(&facts,ino,inode))?;
    drop(facts);
    let mut block=[0;BLOCK_SIZE];
    uncached(&mut scratch,report.candidate_generation%2,&mut block)?;
    let mut candidate=Superblock::parse(&block).ok_or(FsError::Corrupt)?;
    if candidate.generation.get()!=report.candidate_generation{return Err(FsError::Corrupt);}
    candidate.magic=MAGIC_V12;
    let mut published=[0;BLOCK_SIZE];
    candidate.write_to_block(&mut published);
    for slot in 0..2{scratch.write_block(slot,&published).map_err(|_|FsError::Io)?;}
    scratch.flush().map_err(|_|FsError::Io)?;
    // Exact ordered comparison, including all data CRCs and the source
    // allocation map, before fencing the real volume.
    verify_copy(&mut Shared(&shared),&mut scratch,limit)?;
    scratch.visit_staged(|b,_|{
        if b>=source.blocks || (b>=2 && pinned[(b/8) as usize] & (1<<(b%8))!=0){
            return Err(FsError::Corrupt);
        }
        Ok(())
    })?;
    {
        let mut disk=shared.borrow_mut();
        let fence=record.fence();
        durable_write(&mut **disk,1-latest as u64,&fence)?;
        durable_write(&mut **disk,latest as u64,&fence)?;
    }
    scratch.visit_staged(|b,data|{
        if b>=2{shared.borrow_mut().write_block(b,data).map_err(|_|FsError::Io)?;}
        Ok(())
    })?;
    shared.borrow_mut().flush().map_err(|_|FsError::Io)?;
    scratch.visit_staged(|b,data|{
        if b>=2{
            uncached(&mut **shared.borrow_mut(),b,&mut block)?;
            if block!=*data{return Err(FsError::Corrupt);}
        }
        Ok(())
    })?;
    drop(scratch);
    let mut disk=shared.borrow_mut();
    record.write_to_block(&mut published);
    durable_write(&mut **disk,latest as u64,&published)?;
    durable_write(&mut **disk,1-latest as u64,&published)?;
    Ok(report)
}

/// Record durably that this boot is about to mount the converted volume. If it
/// does not end in an accreditation, the next boot finds `Trying`.
pub fn begin_trial<D: BlockDevice>(dev: &mut D) -> Result<(), FsError> {
    if inspect(dev)?.state != State::Ready { return Err(FsError::Corrupt); }
    let mut block = [0; BLOCK_SIZE];
    for slot in 0..2 {
        uncached(dev, slot, &mut block)?;
        let mut record = Record::parse(&block).ok_or(FsError::Corrupt)?;
        record.phase = Phase::Trying;
        record.write_to_block(&mut block);
        durable_write(dev, slot, &block)?;
    }
    if inspect(dev)?.state != State::Trying { return Err(FsError::Corrupt); }
    Ok(())
}

/// Verify every extent of the legacy generation without a retained
/// list. Preserve the structural walk, bounds and CRC checks.
fn verify_legacy_data_streaming<D:BlockDevice>(fs:&mut Sosofs<D>,limit:usize)->Result<(),FsError>{
    use zerocopy::FromBytes;
    walk_tree(fs,limit,|record|{
        if let TreeRecord::Item(key,_)=record{
            if !matches!(key.kind,KIND_INODE|KIND_DIRENT|KIND_EXTENT){return Err(FsError::Corrupt);}
        }
        Ok(())
    })?;
    let mut cursor=Some(Key::MIN);
    while let Some(min)=cursor{
        let Some((key,payload))=fs.find_first_keyed(min,Key::MAX,&mut |_,_|true)? else{break;};
        cursor=next_catalog_key(key);
        if key.kind!=KIND_EXTENT{continue;}
        let (extent,_)=ExtentItem::read_from_prefix(&payload).map_err(|_|FsError::Corrupt)?;
        let start=extent.start_block.get();
        let n=extent.block_count.get();
        let end=start.checked_add(u64::from(n)).ok_or(FsError::Corrupt)?;
        if start<2 || n==0 || u64::from(n)>EXTENT_MAX_BLOCKS || end>fs.block_count()
            || (start..end).any(|b|!fs.bloque_en_uso(b)){return Err(FsError::Corrupt);}
        check_data(&mut fs.dev,&[(start,n,extent.crc.get())])?;
    }
    Ok(())
}

/// Return to the v11 generation, discarding whatever v12 wrote meanwhile.
/// The whole v11 volume, file contents included, is checked before the first
/// write; if it is not intact the volume is left as found. Repeatable after a
/// cut at any point.
pub fn roll_back<D: BlockDevice>(dev: &mut D) -> Result<u64, FsError> {
    let found = inspect(dev)?;
    let record = match (found.state, found.record) {
        (State::Ready | State::Trying | State::Interrupted, Some(record)) => record,
        _ => return Err(FsError::Corrupt),
    };
    let original = record.original().ok_or(FsError::Corrupt)?;
    let mut legacy = AsLegacy { dev: &mut *dev, record };
    if preflight(&mut legacy)?.generation != original.generation.get() { return Err(FsError::Corrupt); }
    let limit=geometry_work_limit(&legacy);
    let mut fs=Sosofs::mount(ReadOnly(&mut legacy))?;
    verify_legacy_data_streaming(&mut fs,limit)?;
    drop(fs);
    drop(legacy);

    let latest = u64::from(record.latest);
    if found.state != State::Interrupted {
        let fence = record.fence();
        durable_write(dev, 1 - latest, &fence)?;
        durable_write(dev, latest, &fence)?;
    }
    // The newest generation goes back first, so that no v11 kernel can ever
    // find only the older one.
    durable_write(dev, latest, &record.header_block(latest as usize))?;
    durable_write(dev, 1 - latest, &record.header_block(1 - latest as usize))?;
    if preflight(dev)?.generation != original.generation.get() { return Err(FsError::Corrupt); }
    Ok(original.generation.get())
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::builder::build_image;
    use crate::permissions::Identity;
    use alloc::collections::BTreeMap;
    use block_dev::MemBlockDevice;

    const LIMIT: usize = 16_384;
    const ROOT: Identity<'static> = Identity { uid: 0, gid: 0, groups: &[] };

    fn image(blocks: u64, files: usize) -> MemBlockDevice {
        static NEXT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sosofs-convert-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut dev = MemBlockDevice::new(blocks);
        build_image(&dir, &mut dev).unwrap();
        let _ = std::fs::remove_dir(&dir);
        let mut fs = Sosofs::mount(dev).unwrap();
        let bin = fs.mkdir(ROOT_INODE, "bin", 1).unwrap();
        fs.create_file(bin, "init", b"\x7fELF init", 1).unwrap();
        let etc = fs.mkdir(ROOT_INODE, "etc", 1).unwrap();
        fs.create_file(etc, "ssh_host_key", b"secret", 1).unwrap();
        fs.create_file(ROOT_INODE, "big", &[7; 5 * BLOCK_SIZE + 9], 1).unwrap();
        for n in 0..files { fs.create_file(etc, &format!("f{n}"), format!("v{n}").as_bytes(), 1).unwrap(); }
        fs.commit().unwrap();
        fs.into_device()
    }

    /// Volatile until flushed; a failed write may leave a torn prefix. Every
    /// write and flush counts as one operation.
    #[derive(Clone)]
    struct CrashDisk {
        durable: MemBlockDevice,
        pending: BTreeMap<u64, Block>,
        ops: usize,
        cut: usize,
        torn: bool,
    }
    impl CrashDisk {
        fn new(durable: MemBlockDevice, cut: usize, torn: bool) -> Self {
            Self { durable, pending: BTreeMap::new(), ops: 0, cut, torn }
        }
    }
    impl BlockDevice for CrashDisk {
        fn block_count(&self) -> u64 { self.durable.block_count() }
        fn read_block(&mut self, b: u64, buf: &mut Block) -> Result<(), BlockError> {
            if let Some(data) = self.pending.get(&b) { *buf = *data; return Ok(()); }
            self.durable.read_block(b, buf)
        }
        fn write_block(&mut self, b: u64, buf: &Block) -> Result<(), BlockError> {
            if self.ops >= self.cut {
                if self.torn && self.ops == self.cut {
                    self.ops += 1;
                    let mut old = [0; BLOCK_SIZE];
                    self.durable.read_block(b, &mut old)?;
                    old[..512].copy_from_slice(&buf[..512]);
                    self.durable.write_block(b, &old)?;
                }
                return Err(BlockError::Io);
            }
            self.ops += 1;
            self.pending.insert(b, *buf);
            Ok(())
        }
        fn flush(&mut self) -> Result<(), BlockError> {
            if self.ops >= self.cut { return Err(BlockError::Io); }
            self.ops += 1;
            for (b, data) in core::mem::take(&mut self.pending) { self.durable.write_block(b, &data)?; }
            Ok(())
        }
    }

    /// Delete, replace and create enough to want every free block.
    fn use_v12<D: BlockDevice>(fs: &mut crate::migration::RestrictedV12<D>) -> Result<(), ()> {
        let mut view = fs.authorized(ROOT, 0o022);
        view.unlink_file("/big").map_err(|_| ())?;
        for n in 0..6 {
            let path = format!("/new{}", n % 2);
            let _ = view.unlink_file(&path);
            view.create(&path, &[n as u8; 3 * BLOCK_SIZE], 5, 0o644, false).map_err(|_| ())?;
        }
        Ok(())
    }

    /// Whole life of a conversion on one disk.
    fn life<D: BlockDevice>(dev: &mut D) -> Result<(), ()> {
        convert(dev, LIMIT, &ProductionPolicy::default()).map_err(|_| ())?;
        begin_trial(dev).map_err(|_| ())?;
        let mut fs = RestrictedV12::open_streaming(By(dev), KERNEL_STREAM_LIMIT).map_err(|_| ())?;
        assert!(fs.conversion_pending());
        use_v12(&mut fs)?;
        if !fs.confirm_conversion().map_err(|_| ())? { return Err(()); }
        assert!(!fs.conversion_pending());
        fs.authorized(ROOT, 0o022).create("/after", &[9; 20 * BLOCK_SIZE], 6, 0o644, false).map_err(|_| ())
    }
    struct By<'a, D>(&'a mut D);
    impl<D: BlockDevice> BlockDevice for By<'_, D> {
        fn block_count(&self) -> u64 { self.0.block_count() }
        fn read_block(&mut self, b: u64, buf: &mut Block) -> Result<(), BlockError> { self.0.read_block(b, buf) }
        fn write_block(&mut self, b: u64, buf: &Block) -> Result<(), BlockError> { self.0.write_block(b, buf) }
        fn flush(&mut self) -> Result<(), BlockError> { self.0.flush() }
    }

    fn assert_v11(before: &MemBlockDevice, after: &MemBlockDevice, context: &str) {
        let fs = Sosofs::mount(before.clone()).unwrap();
        for b in 0..fs.block_count() {
            if b >= 2 && !fs.bloque_en_uso(b) { continue; }
            let at = b as usize * BLOCK_SIZE;
            assert_eq!(before.data()[at..at + BLOCK_SIZE], after.data()[at..at + BLOCK_SIZE], "{context}: block {b}");
        }
        let mut fs = Sosofs::mount(after.clone()).unwrap();
        let big = fs.resolve("/big").unwrap();
        assert_eq!(fs.read_file(big).unwrap(), [7; 5 * BLOCK_SIZE + 9]);
    }

    #[test]
    fn converts_in_place_and_applies_the_production_policy() {
        let before = image(256, 40);
        let mut dev = before.clone();
        let report = convert(&mut dev, LIMIT, &ProductionPolicy::default()).unwrap();
        assert_eq!(state(&mut dev), Ok(State::Ready));
        assert!(Sosofs::mount(dev.clone()).is_err(), "v11 must refuse it");
        let integrity = check_v12(dev.clone(), LIMIT).unwrap();
        assert_eq!((integrity.generation, integrity.unreferenced_blocks), (report.candidate_generation, 0));
        let mut fs = Sosofs::mount_format(dev, MAGIC_V12).unwrap();
        for (path, mode) in [("/bin/init", 0o755), ("/etc/ssh_host_key", 0o600), ("/etc/f1", 0o644)] {
            let ino = fs.resolve(path).unwrap();
            assert_eq!(fs.inode_permissions(ino).unwrap(), InodePermissions { uid: 0, gid: 0, mode }, "{path}");
        }
    }

    #[test]
    fn installed_disk_workspace_conversion_preserves_trial_and_rollback(){
        let before=image(256,8);
        let mut dev=before.clone();
        let limit=geometry_work_limit(&dev).max(OFFLINE_LIMIT+1);
        let blocks=scratch_geometry(&mut dev,limit).unwrap().required_blocks();
        let mut too_small=MemBlockDevice::new(blocks-1);
        assert!(convert_on_disk(&mut dev,&mut too_small,limit,&ProductionPolicy::default()).is_err());
        assert_eq!(dev.data(),before.data());
        let mut work=MemBlockDevice::new(blocks);
        convert_on_disk(&mut dev,&mut work,limit,&ProductionPolicy::default()).unwrap();
        assert_eq!(state(&mut dev),Ok(State::Ready));
        let expected=check_v12(dev.clone(),LIMIT).unwrap();
        let mut claims=MemBlockDevice::new(integrity_workspace_blocks(dev.block_count()));
        assert_eq!(check_v12_on_disk(dev.clone(),&mut claims,limit).unwrap(),expected);
        begin_trial(&mut dev).unwrap();
        assert_eq!(state(&mut dev),Ok(State::Trying));
        drop(work);
        roll_back(&mut dev).unwrap();
        assert_eq!(state(&mut dev),Ok(State::Legacy));
        assert_v11(&before,&dev,"disk workspace rollback");
    }

    #[test]
    fn installed_disk_workspace_target_cut_recovers_without_scratch(){
        let before=image(256,8);
        let mut initial=before.clone();
        let limit=geometry_work_limit(&initial);
        let blocks=scratch_geometry(&mut initial,limit).unwrap().required_blocks();
        let mut whole=CrashDisk::new(before.clone(),usize::MAX,false);
        let mut work=MemBlockDevice::new(blocks);
        convert_on_disk(&mut whole,&mut work,limit,&ProductionPolicy::default()).unwrap();
        for torn in [false,true]{
            for cut in 0..whole.ops{
                let mut disk=CrashDisk::new(before.clone(),cut,torn);
                let mut work=MemBlockDevice::new(blocks);
                assert!(convert_on_disk(&mut disk,&mut work,limit,&ProductionPolicy::default()).is_err());
                drop(work);
                let mut disk=disk.durable;
                if state(&mut disk).unwrap()!=State::Legacy{
                    roll_back(&mut disk).unwrap();
                }
                assert_v11(&before,&disk,"disk workspace conversion cut");
            }
        }
    }

    #[test]
    fn every_cut_leaves_an_intact_v11_or_an_accepted_v12() {
        let before = image(256, 8);
        let mut whole = CrashDisk::new(before.clone(), usize::MAX, false);
        life(&mut whole).unwrap();
        assert_eq!(state(&mut whole), Ok(State::Native));
        let mut seen = std::collections::BTreeSet::new();
        for torn in [false, true] {
            for cut in 0..whole.ops {
                let mut disk = CrashDisk::new(before.clone(), cut, torn);
                assert!(life(&mut disk).is_err(), "cut {cut}");
                let context = format!("cut {cut} torn {torn}");
                let mut disk = disk.durable;
                let found = state(&mut disk).unwrap_or_else(|e| panic!("{context}: {e:?}"));
                seen.insert(format!("{found:?}"));
                match found {
                    State::Legacy => {}
                    State::Native => {
                        check_v12(disk, LIMIT).unwrap_or_else(|e| panic!("{context}: {e:?}"));
                        continue;
                    }
                    _ => { roll_back(&mut disk).unwrap_or_else(|e| panic!("{context}: {e:?}")); }
                }
                assert_eq!(state(&mut disk), Ok(State::Legacy));
                assert_v11(&before, &disk, &context);
            }
        }
        assert_eq!(seen.len(), 5, "the cuts must cover every state: {seen:?}");
    }

    #[test]
    fn a_return_to_v11_survives_its_own_cuts() {
        let before = image(256, 8);
        let mut tried = before.clone();
        convert(&mut tried, LIMIT, &ProductionPolicy::default()).unwrap();
        begin_trial(&mut tried).unwrap();
        use_v12(&mut RestrictedV12::open_streaming(By(&mut tried), LIMIT).unwrap()).unwrap();
        assert_eq!(state(&mut tried), Ok(State::Trying));
        let mut whole = CrashDisk::new(tried.clone(), usize::MAX, false);
        roll_back(&mut whole).unwrap();
        for torn in [false, true] {
            for cut in 0..whole.ops {
                let mut disk = CrashDisk::new(tried.clone(), cut, torn);
                assert!(roll_back(&mut disk).is_err());
                let mut disk = disk.durable;
                if state(&mut disk).unwrap() != State::Legacy { roll_back(&mut disk).unwrap(); }
                assert_v11(&before, &disk, &format!("cut {cut} torn {torn}"));
            }
        }
    }

    #[test]
    fn a_trial_reports_and_enforces_the_space_kept_for_v11() {
        let mut dev = image(256, 8);
        convert(&mut dev, LIMIT, &ProductionPolicy::default()).unwrap();
        begin_trial(&mut dev).unwrap();
        let mut fs = RestrictedV12::open_streaming(By(&mut dev), LIMIT).unwrap();
        let free = fs.space().1;
        fs.authorized(ROOT, 0o022).unlink_file("/big").unwrap();
        assert!(fs.space().1 <= free, "deleted v11 data is not free yet");
        let too_much = alloc::vec![1; (free as usize + 1) * BLOCK_SIZE];
        assert!(fs.authorized(ROOT, 0o022).create("/x", &too_much, 1, 0o644, false).is_err());
        assert!(fs.confirm_conversion().unwrap());
        assert!(fs.space().1 > free);
        assert!(!fs.confirm_conversion().unwrap(), "nothing left to accept");
        assert_eq!(fs.verify_integrity(LIMIT).unwrap().unreferenced_blocks, 0);
        drop(fs);
        assert_eq!(roll_back(&mut dev), Err(FsError::Corrupt), "no way back once accepted");
    }

    #[test]
    fn refuses_without_writing() {
        // Data already damaged under v11.
        let mut dev = image(256, 8);
        let big = { let mut fs = Sosofs::mount(dev.clone()).unwrap(); fs.resolve("/big").unwrap() };
        let extents = summarize(&mut Sosofs::mount(dev.clone()).unwrap(), false, false, OFFLINE_LIMIT).unwrap().extents;
        assert!(big > 0);
        let start = extents.iter().max_by_key(|e| e.1).unwrap().0;
        dev.data_mut()[start as usize * BLOCK_SIZE] ^= 1;
        let before = dev.data().to_vec();
        assert!(matches!(convert(&mut dev, LIMIT, &ProductionPolicy::default()), Err(FsError::BadChecksum { .. })));
        assert_eq!(dev.data(), before);

        // No room for the new metadata.
        let mut fs = Sosofs::mount(image(256, 8)).unwrap();
        for n in 0.. {
            if fs.create_file(ROOT_INODE, &format!("fill{n}"), &[1; 4 * BLOCK_SIZE], 1).is_err() { break; }
        }
        let mut dev = fs.into_device();
        let before = dev.data().to_vec();
        assert_eq!(convert(&mut dev, LIMIT, &ProductionPolicy::default()), Err(FsError::NoSpace));
        assert_eq!(dev.data(), before);

        // An interrupted offline migration has no record: not ours to undo.
        let mut dev = image(256, 8);
        dev.data_mut()[..8].copy_from_slice(&MAGIC_MIGRATING);
        let before = dev.data().to_vec();
        assert!(roll_back(&mut dev).is_err());
        assert!(convert(&mut dev, LIMIT, &ProductionPolicy::default()).is_err());
        assert_eq!(dev.data(), before);
    }

    #[test]
    fn a_damaged_v11_generation_is_not_restored() {
        let mut dev = image(256, 8);
        let extents = summarize(&mut Sosofs::mount(dev.clone()).unwrap(), false, false, OFFLINE_LIMIT).unwrap().extents;
        convert(&mut dev, LIMIT, &ProductionPolicy::default()).unwrap();
        begin_trial(&mut dev).unwrap();
        dev.data_mut()[extents[0].0 as usize * BLOCK_SIZE] ^= 1;
        let before = dev.data().to_vec();
        assert!(roll_back(&mut dev).is_err());
        assert_eq!(dev.data(), before);
    }

    #[test]
    fn staging_reuses_what_the_same_transaction_discards() {
        let mut dev = image(8192, 1500);
        let report = convert(&mut dev, LIMIT, &ProductionPolicy::default()).unwrap();
        assert!(report.staged_blocks < report.inodes, "{report:?}");
        assert_eq!(check_v12(dev, LIMIT).unwrap().unreferenced_blocks, 0);
    }
}
