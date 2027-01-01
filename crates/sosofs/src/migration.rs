//! Offline v11 to v12 migration. Regular writable v12 mounting is disabled.
//! In-place publication is internal and requires an independent durable backup.
use crate::layout::*;
use crate::{FsError, Sosofs};
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use alloc::vec::Vec;

pub(crate) mod disk_scratch;
mod disk_check;
pub use disk_check::{check_v12_on_disk,integrity_workspace_blocks};
pub use disk_scratch::{ScratchGeometry,scratch_geometry,prepare_on_disk,publish_copy_on_disk};
#[cfg(any(feature="std",test))]
pub use disk_scratch::stage_in_place_on_disk;

/// Geometry-based upper bound for structurally valid trees. Callers
/// may request a smaller resource budget; no artificial inode ceiling.
pub fn geometry_work_limit<D:BlockDevice>(dev:&D)->usize{
    usize::try_from(dev.block_count()).unwrap_or(usize::MAX).saturating_mul(LEAF_CAP.max(1))
}

/// Legacy small-mount budget retained for explicit constrained callers.
pub const KERNEL_LIMIT: usize = 16_384;
/// Legacy streaming budget; full kernel mounts use actual geometry.
pub const KERNEL_STREAM_LIMIT: usize = 1 << 20;
/// Bound for offline host tools: inodes walked and blocks staged in memory
/// (each staged block costs 4 KiB of RAM, so at most 4 GiB). An installed
/// rootfs with toolchains needs far more than the kernel bound.
pub const OFFLINE_LIMIT: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationPlan {
    pub generation: u64,
    pub blocks: u64,
    pub next_inode: u64,
    pub free_blocks: u64,
}

/// Prevent even accidental writes while inspecting an installed filesystem.
pub(crate) struct ReadOnly<'a, D>(pub(crate) &'a mut D);
impl<D: BlockDevice> BlockDevice for ReadOnly<'_, D> {
    fn block_count(&self) -> u64 { self.0.block_count() }
    fn read_block(&mut self, b: u64, buf: &mut Block) -> Result<(), BlockError> {
        self.0.invalidate_block(b);
        self.0.read_block(b, buf)
    }
    fn write_block(&mut self, _: u64, _: &Block) -> Result<(), BlockError> { Err(BlockError::Io) }
    fn flush(&mut self) -> Result<(), BlockError> { Err(BlockError::Io) }
}

/// Inspect both raw markers without changing the image. Report them
/// separately, since a mixed pair may be evidence of an interrupted migration.
pub fn probe<D: BlockDevice>(dev: &mut D) -> Result<[FormatMarker; 2], FsError> {
    let mut markers = [FormatMarker::Other; 2];
    let mut block = [0; BLOCK_SIZE];
    for slot in 0..2 {
        dev.invalidate_block(slot);
        dev.read_block(slot, &mut block).map_err(|_| FsError::Io)?;
        markers[slot as usize] = format_marker(&block);
    }
    Ok(markers)
}

/// Only two successfully read, unrecognized markers permit a caller to
/// try a different filesystem driver. A read failure is not evidence that
/// the device is unrelated to SosoFS, even if the first slot was readable.
pub fn permits_other_filesystem(probe_result: &core::result::Result<[FormatMarker; 2], FsError>) -> bool {
    matches!(probe_result, Ok([FormatMarker::Other, FormatMarker::Other]))
}

/// Validate superblock geometry before allocating the legacy bitmap.
/// This is a preliminary check, not a full fsck or a migration-space guarantee.
pub fn preflight<D: BlockDevice>(dev: &mut D) -> Result<MigrationPlan, FsError> {
    let count = dev.block_count();
    let mut best: Option<Superblock> = None;
    for slot in 0..2 {
        let mut block = [0; BLOCK_SIZE];
        dev.invalidate_block(slot);
        dev.read_block(slot, &mut block).map_err(|_| FsError::Io)?;
        if incompatible_superblock_marker(&block) { return Err(FsError::NoValidSuperblock); }
        if let Some(sb) = Superblock::parse(&block) {
            if best.is_none_or(|b| sb.generation.get() > b.generation.get()) { best = Some(sb); }
        }
    }
    let sb = best.ok_or(FsError::NoValidSuperblock)?;
    let blocks = sb.block_count.get();
    let start = sb.bitmap_start.get();
    let n = u64::from(sb.bitmap_blocks.get());
    let root = sb.tree_root.get();
    if blocks < 4 || blocks > count || start < 2 || n == 0
        || start.checked_add(n).is_none_or(|end| end > blocks)
        || n != blocks.div_ceil(BLOCK_SIZE as u64 * 8)
        || root < 2 || root >= blocks || (root >= start && root < start + n)
        || sb.next_inode.get() <= ROOT_INODE || sb.generation.get() == u64::MAX
        || n > (usize::MAX / BLOCK_SIZE) as u64 {
        return Err(FsError::Corrupt);
    }
    let mut fs = Sosofs::mount(ReadOnly(dev))?;
    if fs.generation() != sb.generation.get() || !fs.bloque_en_uso(root)
        || fs.stat_inode(ROOT_INODE)?.file_type != FT_DIR {
        return Err(FsError::Corrupt);
    }
    Ok(MigrationPlan { generation: sb.generation.get(), blocks,
        next_inode: sb.next_inode.get(), free_blocks: fs.free_blocks() })
}


/// Result of simulating a complete metadata transaction. No staged block
/// is written to the source device, including either superblock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreparationReport {
    pub source_generation: u64,
    pub candidate_generation: u64,
    pub inodes: usize,
    pub staged_blocks: usize,
    pub write_operations: usize,
}

// Bounded scratch overlay. The original device is only ever read.
// Even the ordinary v11 commit is redirected into this private overlay;
// its candidate superblock must NEVER be copied to the original device.
pub(crate) struct Scratch<'a, D> {
    source: &'a mut D,
    pub(crate) blocks: alloc::collections::BTreeMap<u64, alloc::boxed::Box<Block>>,
    limit: usize,
    writes: usize,
    fail_after: Option<usize>,
}
impl<D: BlockDevice> BlockDevice for Scratch<'_, D> {
    fn block_count(&self) -> u64 { self.source.block_count() }
    fn read_block(&mut self, b: u64, buf: &mut Block) -> Result<(), BlockError> {
        if let Some(data) = self.blocks.get(&b) { buf.copy_from_slice(&data[..]); return Ok(()); }
        self.source.invalidate_block(b);
        self.source.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &Block) -> Result<(), BlockError> {
        if b >= self.block_count() { return Err(BlockError::OutOfRange); }
        if self.fail_after.is_some_and(|n| self.writes >= n)
            || (!self.blocks.contains_key(&b) && self.blocks.len() >= self.limit) {
            return Err(BlockError::Io);
        }
        self.blocks.insert(b, alloc::boxed::Box::new(*buf));
        self.writes += 1;
        Ok(())
    }
    fn flush(&mut self) -> Result<(), BlockError> { Ok(()) }
}

// Iterative bounded walk for migration, rather than recursing through
// potentially malformed child pointers. Require strictly descending levels,
// allocated nodes, unique blocks and increasing keys.
fn inode_payloads<D: BlockDevice>(fs: &mut Sosofs<D>, limit: usize)
    -> Result<alloc::vec::Vec<(Key, [u8; ITEM_PAYLOAD])>, FsError> {
    let mut result = alloc::vec::Vec::new();
    walk_inode_payloads(fs, limit, |key, payload| {
        result.try_reserve(1).map_err(|_| FsError::NoSpace)?;
        result.push((key, *payload));
        Ok(())
    })?;
    Ok(result)
}

/// Stream inode payloads in verified tree order. A repeated node either
/// has the wrong expected level/minimum, or repeats a leaf key. Strict
/// global leaf ordering and decreasing child levels reject both aliases
/// and cycles without retaining a set of every visited block.
fn walk_inode_payloads<D: BlockDevice>(
    fs: &mut Sosofs<D>, limit: usize,
    mut visit: impl FnMut(Key, &[u8; ITEM_PAYLOAD]) -> Result<(), FsError>,
) -> Result<(), FsError> {
    walk_tree(fs, limit, |record| match record {
        TreeRecord::Item(key, payload) if key.kind == KIND_INODE => visit(key, payload),
        _ => Ok(()),
    })
}

pub(crate) enum TreeRecord<'a> {
    Node(u64),
    Item(Key, &'a [u8; ITEM_PAYLOAD]),
}

pub(crate) fn walk_tree<D: BlockDevice>(fs: &mut Sosofs<D>, limit: usize,
    mut visit: impl for<'a> FnMut(TreeRecord<'a>) -> Result<(), FsError>,
) -> Result<(), FsError> {
    use zerocopy::FromBytes;
    let mut pending = alloc::vec![(fs.tree_root, None::<u8>, None::<Key>)];
    let mut visited = 0usize;
    let mut inodes = 0usize;
    let mut previous = None::<Key>;
    while let Some((block, expected, minimum)) = pending.pop() {
        visited = visited.checked_add(1).ok_or(FsError::Corrupt)?;
        if !fs.bloque_en_uso(block) || visited > limit {
            return Err(FsError::Corrupt);
        }
        visit(TreeRecord::Node(block))?;
        let node = fs.read_node(block)?;
        let (hdr, _) = NodeHeader::read_from_prefix(&node[..]).map_err(|_| FsError::Corrupt)?;
        let level = hdr.level;
        let n = hdr.nkeys.get() as usize;
        let (cap, entry) = if level == 0 { (LEAF_CAP, LEAF_ENTRY) } else { (INT_CAP, INT_ENTRY) };
        if level > 16 || expected.is_some_and(|e| e != level) || n == 0 || n > cap {
            return Err(FsError::Corrupt);
        }
        let mut last = None::<Key>;
        let mut children = alloc::vec::Vec::new();
        if level!=0{children.try_reserve_exact(n).map_err(|_|FsError::NoSpace)?;}
        for i in 0..n {
            let off = NODE_HEADER_SIZE + i * entry;
            let (dk, _) = DiskKey::read_from_prefix(&node[off..]).map_err(|_| FsError::Corrupt)?;
            let key = dk.key();
            if last.is_some_and(|k| k >= key) || (i == 0 && minimum.is_some_and(|k| k != key)) {
                return Err(FsError::Corrupt);
            }
            last = Some(key);
            if level != 0 {
                let child = u64::from_le_bytes(node[off + DiskKey::SIZE..off + INT_ENTRY].try_into().unwrap());
                children.push((child, Some(level - 1), Some(key)));
            } else {
                if previous.is_some_and(|k| k >= key) { return Err(FsError::Corrupt); }
                previous = Some(key);
                if key.kind == KIND_INODE {
                    if key.offset != 0 || key.inode < ROOT_INODE || key.inode >= fs.next_inode
                        || inodes >= limit { return Err(FsError::Corrupt); }
                    if inodes == 0 && key != Key::inode(ROOT_INODE) { return Err(FsError::Corrupt); }
                    inodes += 1;
                }
                let payload: &[u8; ITEM_PAYLOAD] = (&node[off + DiskKey::SIZE..off + LEAF_ENTRY])
                    .try_into().map_err(|_| FsError::Corrupt)?;
                visit(TreeRecord::Item(key, payload))?;
            }
        }
        if visited.saturating_add(pending.len()).saturating_add(children.len()) > limit {
            return Err(FsError::Corrupt);
        }
        pending.try_reserve(children.len()).map_err(|_|FsError::NoSpace)?;
        pending.extend(children.into_iter().rev());
    }
    if inodes == 0 { return Err(FsError::Corrupt); }
    Ok(())
}

/// Report for an explicitly requested, read-only consistency pass. The
/// work limit bounds tree nodes and retained leaf items; this is not the
/// ordinary fast mount. Leaked allocations are reported separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntegrityReport {
    pub generation: u64,
    pub inodes: usize,
    pub dirents: usize,
    pub extents: usize,
    pub data_blocks: u64,
    pub unreferenced_blocks: u64,
}

fn verify_integrity<D: BlockDevice>(fs: &mut Sosofs<D>, limit: usize) -> Result<IntegrityReport, FsError> {
    verified_allocation(fs, limit).map(|(report, _)| report)
}

/// Return the exact set of claimed blocks only after complete validation.
/// A missing allocation, duplicate reference or invalid data CRC is fatal.
fn verified_allocation<D: BlockDevice>(fs: &mut Sosofs<D>, limit: usize)
    -> Result<(IntegrityReport, Vec<u8>), FsError> {
    use alloc::collections::{BTreeMap, BTreeSet};
    use alloc::vec::Vec;
    use zerocopy::FromBytes;
    if limit == 0 || limit > OFFLINE_LIMIT || fs.sb.magic != MAGIC_V12
        || fs.dirty || fs.write_fenced { return Err(FsError::Corrupt); }
    let mut claimed = Vec::new();
    claimed.try_reserve_exact(fs.bitmap.len()).map_err(|_| FsError::NoSpace)?;
    claimed.resize(fs.bitmap.len(), 0u8);
    let mut nodes = Vec::new();
    let mut items = Vec::new();
    walk_tree(fs, limit, |record| {
        match record {
            TreeRecord::Node(block) => {
                nodes.try_reserve(1).map_err(|_| FsError::NoSpace)?;
                nodes.push(block);
            }
            TreeRecord::Item(key, payload) => {
                if items.len() >= limit { return Err(FsError::NoSpace); }
                items.try_reserve(1).map_err(|_| FsError::NoSpace)?;
                items.push((key, *payload));
            }
        }
        Ok(())
    })?;
    let mut mark = |block: u64| -> Result<(), FsError> {
        if block >= fs.block_count() || (block >= 2 && !fs.bloque_en_uso(block)) {
            return Err(FsError::Corrupt);
        }
        let byte = claimed.get_mut((block / 8) as usize).ok_or(FsError::Corrupt)?;
        let bit = 1u8 << (block % 8);
        if *byte & bit != 0 { return Err(FsError::Corrupt); }
        *byte |= bit;
        Ok(())
    };
    // Mark metadata and data before reading any extent.
    if fs.bitmap.first().is_none_or(|b| b & 3 != 3) { return Err(FsError::Corrupt); }
    mark(0)?; mark(1)?;
    for b in fs.bitmap_start()..fs.bitmap_start() + u64::from(fs.bitmap_blocks()) { mark(b)?; }
    for b in nodes { mark(b)?; }
    let mut inodes = BTreeMap::new();
    for (key, payload) in &items {
        if key.kind == KIND_INODE {
            let (inode, _) = InodeItem::read_from_prefix(payload).map_err(|_| FsError::Corrupt)?;
            if InodePermissions::decode(payload).is_none()
                || !matches!(inode.file_type, FT_FILE | FT_DIR | FT_SYMLINK)
                || (inode.file_type == FT_DIR && inode.size.get() != 0)
                || inodes.insert(key.inode, inode).is_some() { return Err(FsError::Corrupt); }
        }
    }
    if inodes.get(&ROOT_INODE).is_none_or(|i| i.file_type != FT_DIR) { return Err(FsError::Corrupt); }
    let mut refs: BTreeMap<u64, u32> = BTreeMap::new();
    let mut parents: BTreeMap<u64, u64> = BTreeMap::new();
    let mut names = BTreeSet::new();
    let mut extent_ends: BTreeMap<u64, u64> = BTreeMap::new();
    let mut data = Vec::new();
    let mut report = IntegrityReport { generation: fs.generation(), inodes: inodes.len(),
        dirents: 0, extents: 0, data_blocks: 0, unreferenced_blocks: 0 };
    for (key, payload) in &items {
        let inode = inodes.get(&key.inode).ok_or(FsError::Corrupt)?;
        match key.kind {
            KIND_INODE => {},
            KIND_DIRENT => {
                if inode.file_type != FT_DIR { return Err(FsError::Corrupt); }
                let (entry, _) = DirentItem::read_from_prefix(payload).map_err(|_| FsError::Corrupt)?;
                if entry.name_len as usize > NAME_MAX { return Err(FsError::Corrupt); }
                let name = core::str::from_utf8(entry.name_bytes()).map_err(|_| FsError::Corrupt)?;
                if name.is_empty() || name == "." || name == ".." || name.contains('/')
                    || name.as_bytes().contains(&0) || !names.insert((key.inode, name.as_bytes().to_vec())) {
                    return Err(FsError::Corrupt);
                }
                let child = entry.child.get();
                let target = inodes.get(&child).ok_or(FsError::Corrupt)?;
                if child == ROOT_INODE { return Err(FsError::Corrupt); }
                let count = refs.entry(child).or_insert(0);
                *count = count.checked_add(1).ok_or(FsError::Corrupt)?;
                if target.file_type == FT_DIR && parents.insert(child, key.inode).is_some() {
                    return Err(FsError::Corrupt);
                }
                report.dirents += 1;
            }
            KIND_EXTENT => {
                if inode.file_type == FT_DIR { return Err(FsError::Corrupt); }
                let (ext, _) = ExtentItem::read_from_prefix(payload).map_err(|_| FsError::Corrupt)?;
                let count = u64::from(ext.block_count.get());
                let start = ext.start_block.get();
                let end = extent_ends.entry(key.inode).or_insert(0);
                if count == 0 || count > EXTENT_MAX_BLOCKS || start < 2
                    || key.offset != *end || key.offset >= inode.size.get() {
                    return Err(FsError::Corrupt);
                }
                *end = end.checked_add(count * BLOCK_SIZE as u64).ok_or(FsError::Corrupt)?;
                for b in start..start.checked_add(count).ok_or(FsError::Corrupt)? { mark(b)?; }
                data.try_reserve(1).map_err(|_| FsError::NoSpace)?;
                data.push(ext);
                report.extents += 1;
                report.data_blocks += count;
            }
            _ => return Err(FsError::Corrupt),
        }
    }
    drop(mark);
    // Every non-root directory has exactly one parent and must reach root.
    // The memoized set keeps the traversal linear in the directory graph.
    let mut rooted = BTreeSet::new();
    rooted.insert(ROOT_INODE);
    for (&ino, inode) in &inodes {
        let count = refs.get(&ino).copied().unwrap_or(0);
        if inode.file_type == FT_DIR {
            if ino != ROOT_INODE && count != 1 { return Err(FsError::Corrupt); }
            let mut chain = BTreeSet::new();
            let mut current = ino;
            while !rooted.contains(&current) {
                if !chain.insert(current) { return Err(FsError::Corrupt); }
                current = *parents.get(&current).ok_or(FsError::Corrupt)?;
            }
            rooted.extend(chain);
        } else {
            if count == 0 || count != inode.nlink() { return Err(FsError::Corrupt); }
            let end = extent_ends.get(&ino).copied().unwrap_or(0);
            let expected = inode.size.get().div_ceil(BLOCK_SIZE as u64)
                .checked_mul(BLOCK_SIZE as u64).ok_or(FsError::Corrupt)?;
            if end != expected { return Err(FsError::Corrupt); }
        }
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(EXTENT_MAX_BLOCKS as usize * BLOCK_SIZE).map_err(|_| FsError::NoSpace)?;
    for ext in data {
        let n = ext.block_count.get() as usize;
        bytes.resize(n * BLOCK_SIZE, 0);
        for (i, chunk) in bytes.chunks_exact_mut(BLOCK_SIZE).enumerate() {
            let out: &mut Block = chunk.try_into().map_err(|_| FsError::Corrupt)?;
            fs.dev.read_block(ext.start_block.get() + i as u64, out).map_err(|_| FsError::Io)?;
        }
        if crate::crc32c(&bytes) != ext.crc.get() { return Err(FsError::BadChecksum { block: ext.start_block.get() }); }
    }
    for b in 2..fs.block_count() {
        if fs.bloque_en_uso(b) && claimed[(b / 8) as usize] & (1u8 << (b % 8)) == 0 {
            report.unreferenced_blocks += 1;
        }
    }
    Ok((report, claimed))
}

/// Read-only verification of the committed generation, including data CRCs.
/// The input is consumed, but no repair or mutation is performed.
pub fn check_v12<D: BlockDevice>(dev: D, limit: usize) -> Result<IntegrityReport, FsError> {
    let mut fs = Sosofs::mount_format(dev, MAGIC_V12)?;
    verify_integrity(&mut fs, limit)
}

/// Simulate an offline metadata migration with an explicit permission policy.
/// This is intentionally a dry run: no actual format switch or publication.
/// The bound limits both metadata walk and scratch space; the caller must
/// choose an adequate limit for the volume.
pub fn prepare<D: BlockDevice, F>(dev: &mut D, limit: usize, policy: F)
    -> Result<PreparationReport, FsError>
where F: FnMut(u64, &InodeItem) -> Result<InodePermissions, FsError> {
    prepare_inner(dev, limit, None, policy)
}

fn prepare_inner<D: BlockDevice, F>(dev: &mut D, limit: usize, fail_after: Option<usize>, policy: F)
    -> Result<PreparationReport, FsError>
where F: FnMut(u64, &InodeItem) -> Result<InodePermissions, FsError> {
    stage(dev, limit, fail_after, policy).map(|(report, _)| report)
}

pub(crate) fn stage<D: BlockDevice, F>(dev: &mut D, limit: usize, fail_after: Option<usize>, mut policy: F)
    -> Result<(PreparationReport, Scratch<'_, D>), FsError>
where F: FnMut(u64, &InodeItem) -> Result<InodePermissions, FsError> {
    use zerocopy::FromBytes;
    // Keep this first staging implementation bounded on host and kernel.
    if limit == 0 || limit > OFFLINE_LIMIT { return Err(FsError::NoSpace); }
    let source = preflight(dev)?;
    let scratch = Scratch { source: dev, blocks: alloc::collections::BTreeMap::new(),
        limit, writes: 0, fail_after };
    let mut fs = Sosofs::mount(scratch)?;
    if fs.generation() != source.generation { return Err(FsError::Corrupt); }
    let mut expected = inode_payloads(&mut fs, limit)?;
    for (n, (key, payload)) in expected.iter_mut().enumerate() {
        // Each insertion rewrites a path of nodes. Return the search to the
        // start now and then, so that the nodes this same transaction already
        // discarded are reused instead of staging ever more blocks in memory.
        if n % 64 == 0 { fs.alloc_hint = 2; }
        let (inode, _) = InodeItem::read_from_prefix(payload).map_err(|_| FsError::Corrupt)?;
        if !matches!(inode.file_type, FT_FILE | FT_DIR | FT_SYMLINK)
            || payload[24..40].iter().any(|b| *b != 0) { return Err(FsError::Corrupt); }
        let perms = policy(key.inode, &inode)?;
        if !perms.encode(payload) { return Err(FsError::Corrupt); }
        fs.tree_insert(*key, payload)?;
    }
    // Exercise the real CoW bitmap and alternate-superblock commit, entirely
    // in memory. An error drops the scratch device, never the source.
    fs.commit()?;
    let mut candidate = Sosofs::mount(fs.into_device())?;
    if candidate.generation() != source.generation + 1
        || inode_payloads(&mut candidate, limit)? != expected { return Err(FsError::Corrupt); }
    let report = PreparationReport { source_generation: source.generation,
        candidate_generation: candidate.generation(), inodes: expected.len(),
        staged_blocks: candidate.dev.blocks.len(), write_operations: candidate.dev.writes };
    Ok((report, candidate.into_device()))
}


/// Publish a verified candidate into a NEW, separate, exclusively owned
/// block device. The caller must guarantee source and destination do not
/// alias physically, and must not expose the destination until success.
/// Never use this API for in-place conversion of an installed partition.
/// V12 is intentionally not writable by the regular filesystem yet.
pub fn publish_copy<S: BlockDevice, T: BlockDevice, F>(
    source: &mut S, destination: &mut T, limit: usize, policy: F,
) -> Result<PreparationReport, FsError>
where F: FnMut(u64, &InodeItem) -> Result<InodePermissions, FsError> {
    let (report,scratch)=stage(source,limit,None,policy)?;
    publish_staged_copy(report,scratch,destination)
}

fn publish_staged_copy<S:BlockDevice,T:BlockDevice>(
    report:PreparationReport,mut scratch:S,destination:&mut T,
)->Result<PreparationReport,FsError>{
    if destination.block_count() != scratch.block_count() {
        return Err(FsError::Corrupt);
    }
    let mut block = [0; BLOCK_SIZE];
    // Require unused superblock slots. This rejects ordinary existing images
    // and interrupted candidates: a retry uses a fresh destination.
    for slot in 0..2 {
        destination.invalidate_block(slot);
        destination.read_block(slot, &mut block).map_err(|_| FsError::Io)?;
        if block.iter().any(|b| *b != 0) { return Err(FsError::Corrupt); }
    }
    scratch.read_block(report.candidate_generation % 2, &mut block).map_err(|_| FsError::Io)?;
    let mut sb = Superblock::parse(&block).ok_or(FsError::Corrupt)?;
    if sb.generation.get() != report.candidate_generation { return Err(FsError::Corrupt); }
    // Both slots are fenced before copying any tree or data blocks.
    let mut fence = [0; BLOCK_SIZE];
    fence[..8].copy_from_slice(&MAGIC_MIGRATING);
    for slot in 0..2 {
        destination.write_block(slot, &fence).map_err(|_| FsError::Io)?;
    }
    destination.flush().map_err(|_| FsError::Io)?;
    for b in 2..sb.block_count.get() {
        scratch.read_block(b, &mut block).map_err(|_| FsError::Io)?;
        destination.write_block(b, &block).map_err(|_| FsError::Io)?;
    }
    destination.flush().map_err(|_| FsError::Io)?;
    // Verify every copied block before publishing. The source remains untouched.
    let mut actual = [0; BLOCK_SIZE];
    for b in 2..sb.block_count.get() {
        scratch.read_block(b, &mut block).map_err(|_| FsError::Io)?;
        destination.invalidate_block(b);
        destination.read_block(b, &mut actual).map_err(|_| FsError::Io)?;
        if actual != block { return Err(FsError::Corrupt); }
    }
    sb.magic = MAGIC_V12;
    block.fill(0);
    sb.write_to_block(&mut block);
    for slot in 0..2 {
        destination.write_block(slot, &block).map_err(|_| FsError::Io)?;
        destination.flush().map_err(|_| FsError::Io)?;
        destination.invalidate_block(slot);
        destination.read_block(slot, &mut actual).map_err(|_| FsError::Io)?;
        if actual != block { return Err(FsError::Corrupt); }
    }
    Ok(report)
}


/// Private adapter for offline inspection only. The regular mount path
/// continues to reject v12. Neither the source nor candidate can be written.
struct V12ReadOnly<'a, D>(&'a mut D);
impl<D: BlockDevice> BlockDevice for V12ReadOnly<'_, D> {
    fn block_count(&self) -> u64 { self.0.block_count() }
    fn read_block(&mut self, b: u64, buf: &mut Block) -> Result<(), BlockError> {
        self.0.invalidate_block(b);
        self.0.read_block(b, buf)?;
        if b < 2 {
            if buf[..8] != MAGIC_V12 { return Err(BlockError::Io); }
            buf[..8].copy_from_slice(&MAGIC);
        }
        Ok(())
    }
    fn write_block(&mut self, _: u64, _: &Block) -> Result<(), BlockError> { Err(BlockError::Io) }
    fn flush(&mut self) -> Result<(), BlockError> { Err(BlockError::Io) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerificationReport {
    pub generation: u64,
    pub inodes: usize,
    pub extents: usize,
    pub data_blocks: u64,
}

/// Verify a completed offline copy against its original. Require matching
/// v12 slots, identical keys and legacy payloads, valid permission metadata,
/// identical extent bytes and matching extent CRCs. Not a general fsck.
// Successor in the canonical (inode, kind, offset) key order.
pub(crate) fn next_catalog_key(key:Key)->Option<Key>{
    if let Some(offset)=key.offset.checked_add(1){return Some(Key{offset,..key});}
    if let Some(kind)=key.kind.checked_add(1){return Some(Key{kind,offset:0,..key});}
    key.inode.checked_add(1).map(|inode|Key{inode,kind:0,offset:0})
}

pub fn verify_copy<S: BlockDevice, T: BlockDevice>(source: &mut S, target: &mut T, limit: usize)
    -> Result<VerificationReport, FsError> {
    use zerocopy::FromBytes;
    if limit == 0 { return Err(FsError::NoSpace); }
    let source_plan = preflight(source)?;
    let mut a = [0; BLOCK_SIZE];
    let mut b = [0; BLOCK_SIZE];
    for slot in 0..2 {
        target.invalidate_block(slot);
    }
    target.read_block(0, &mut a).map_err(|_| FsError::Io)?;
    target.read_block(1, &mut b).map_err(|_| FsError::Io)?;
    if a != b || a[..8] != MAGIC_V12 { return Err(FsError::Corrupt); }
    a[..8].copy_from_slice(&MAGIC);
    let sb = Superblock::parse(&a).ok_or(FsError::Corrupt)?;
    if sb.generation.get() != source_plan.generation + 1
        || sb.block_count.get() != source_plan.blocks || sb.next_inode.get() != source_plan.next_inode {
        return Err(FsError::Corrupt);
    }
    let mut target = V12ReadOnly(target);
    preflight(&mut target)?;
    let mut src = Sosofs::mount(ReadOnly(source))?;
    let mut dst = Sosofs::mount(target)?;
    // Validate tree structure, minima and ordering before using the
    // keyed search cursor. Keep only the current item from either tree.
    walk_tree(&mut src,limit,|_|Ok(()))?;
    walk_tree(&mut dst,limit,|_|Ok(()))?;
    let mut inodes=0usize;
    let mut extents=0usize;
    let mut data_blocks=0u64;
    let mut seen=Vec::new();
    seen.try_reserve_exact(src.bitmap.len()).map_err(|_|FsError::NoSpace)?;
    seen.resize(src.bitmap.len(),0u8);
    let mut bytes=Vec::new();
    bytes.try_reserve_exact(EXTENT_MAX_BLOCKS as usize*BLOCK_SIZE).map_err(|_|FsError::NoSpace)?;
    let mut cursor=Some(Key::MIN);
    while let Some(min)=cursor{
        let old=src.find_first_keyed(min,Key::MAX,&mut |_,_|true)?;
        let new=dst.find_first_keyed(min,Key::MAX,&mut |_,_|true)?;
        let ((ok,op),(nk,np))=match (old,new){
            (None,None)=>break,
            (Some(old),Some(new))=>(old,new),
            _=>return Err(FsError::Corrupt),
        };
        if ok!=nk{return Err(FsError::Corrupt);}
        cursor=next_catalog_key(ok);
        match ok.kind {
            KIND_INODE => {
                if op[..24] != np[..24] || op[40..] != np[40..]
                    || InodePermissions::decode(&np).is_none() {
                    return Err(FsError::Corrupt);
                }
                inodes=inodes.checked_add(1).ok_or(FsError::Corrupt)?;
            }
            KIND_DIRENT => if op != np { return Err(FsError::Corrupt); },
            KIND_EXTENT => {
                if op != np { return Err(FsError::Corrupt); }
                let (extent, _) = ExtentItem::read_from_prefix(&op).map_err(|_| FsError::Corrupt)?;
                let start = extent.start_block.get();
                let n = u64::from(extent.block_count.get());
                if start < 2 || n == 0 || n > EXTENT_MAX_BLOCKS
                    || start.checked_add(n).is_none_or(|end| end > source_plan.blocks) {
                    return Err(FsError::Corrupt);
                }
                bytes.resize(n as usize*BLOCK_SIZE,0);
                for i in 0..n {
                    let block = start + i;
                    let cell=seen.get_mut(usize::try_from(block/8).map_err(|_|FsError::Corrupt)?)
                        .ok_or(FsError::Corrupt)?;
                    let mask=1u8<<(block%8);
                    if !src.bloque_en_uso(block) || !dst.bloque_en_uso(block) || *cell&mask!=0{
                        return Err(FsError::Corrupt);
                    }
                    *cell|=mask;
                    uncached(&mut src.dev,block,&mut a)?;
                    uncached(&mut dst.dev,block,&mut b)?;
                    if a != b { return Err(FsError::Corrupt); }
                    let offset = i as usize * BLOCK_SIZE;
                    bytes[offset..offset + BLOCK_SIZE].copy_from_slice(&a);
                }
                if crate::crc32c(&bytes) != extent.crc.get() { return Err(FsError::Corrupt); }
                extents=extents.checked_add(1).ok_or(FsError::Corrupt)?;
                data_blocks=data_blocks.checked_add(n).ok_or(FsError::Corrupt)?;
            }
            _ => return Err(FsError::Corrupt),
        }
    }
    Ok(VerificationReport { generation: sb.generation.get(), inodes, extents, data_blocks })
}


/// Read a block without trusting a prior cached copy.
pub(crate) fn uncached<D: BlockDevice>(dev: &mut D, block: u64, out: &mut Block) -> Result<(), FsError> {
    dev.invalidate_block(block);
    dev.read_block(block, out).map_err(|_| FsError::Io)
}

pub(crate) fn durable_write<D: BlockDevice>(dev: &mut D, block: u64, data: &Block) -> Result<(), FsError> {
    dev.write_block(block, data).map_err(|_| FsError::Io)?;
    dev.flush().map_err(|_| FsError::Io)?;
    let mut actual = [0; BLOCK_SIZE];
    uncached(dev, block, &mut actual)?;
    if actual != *data { return Err(FsError::Corrupt); }
    Ok(())
}

pub(crate) fn latest_legacy_slot(headers: &[Block; 2]) -> Result<usize, FsError> {
    match (Superblock::parse(&headers[0]), Superblock::parse(&headers[1])) {
        (Some(a), Some(b)) => {
            if a.generation == b.generation && headers[0][..Superblock::SIZE] != headers[1][..Superblock::SIZE] {
                return Err(FsError::Corrupt);
            }
            Ok(usize::from(b.generation.get() > a.generation.get()))
        }
        (Some(_), None) => Ok(0),
        (None, Some(_)) => Ok(1),
        (None, None) => Err(FsError::NoValidSuperblock),
    }
}

/// Experimental offline in-place protocol. Never wired to the kernel.
/// The backup must be a durable, independent, immutable full-device copy,
/// and target must be exclusively offline. A separate recovery gate is
/// is implemented by recover_in_place; callers must retain the backup.
#[cfg(any(feature = "std", test))]
pub fn stage_in_place<B: BlockDevice, T: BlockDevice, F>(
    backup: &mut B, target: &mut T, limit: usize, policy: F,
) -> Result<PreparationReport, FsError>
where F: FnMut(u64, &InodeItem) -> Result<InodePermissions, FsError> {
    if limit == 0 || limit > OFFLINE_LIMIT { return Err(FsError::NoSpace); }
    let source = preflight(backup)?;
    if backup.block_count() != target.block_count() { return Err(FsError::Corrupt); }
    let mut a = [0; BLOCK_SIZE];
    let mut b = [0; BLOCK_SIZE];
    // Require a byte-identical independently stored backup before touching target.
    for block in 0..backup.block_count() {
        uncached(backup, block, &mut a)?;
        uncached(target, block, &mut b)?;
        if a != b { return Err(FsError::Corrupt); }
    }
    let mut headers = [[0; BLOCK_SIZE]; 2];
    for slot in 0..2 { uncached(backup, slot, &mut headers[slot as usize])?; }
    let latest = latest_legacy_slot(&headers)?;
    let old = Superblock::parse(&headers[latest]).ok_or(FsError::Corrupt)?;
    if old.generation.get() != source.generation { return Err(FsError::Corrupt); }
    let original = Sosofs::mount(ReadOnly(&mut *target))?;
    let frozen = original.frozen.clone();
    drop(original);
    let (report, mut scratch) = stage(backup, limit, None, policy)?;
    scratch.read_block(report.candidate_generation % 2, &mut a).map_err(|_| FsError::Io)?;
    let mut candidate = Superblock::parse(&a).ok_or(FsError::Corrupt)?;
    candidate.magic = MAGIC_V12;
    let mut published = [0; BLOCK_SIZE];
    candidate.write_to_block(&mut published);
    // Verify the exact candidate before any durable mutation. Both private
    // scratch slots present v12, but only the original target is read here.
    for slot in 0..2 {
        scratch.blocks.insert(slot, alloc::boxed::Box::new(published));
    }
    verify_copy(target, &mut scratch, limit)?;
    let bitmap_end = old.bitmap_start.get() + u64::from(old.bitmap_blocks.get());
    for &block in scratch.blocks.keys().filter(|&&b| b >= 2) {
        if block >= source.blocks || frozen[(block / 8) as usize] & (1 << (block % 8)) != 0
            || (block >= old.bitmap_start.get() && block < bitmap_end) {
            return Err(FsError::Corrupt);
        }
    }
    // Fence the stale slot first. If power fails here, an old kernel can
    // at worst see the latest intact legacy generation, not a stale one.
    // Once both fences are durable no legacy parser can mount the target.
    let mut fence = headers[latest];
    fence[..8].copy_from_slice(&MAGIC_MIGRATING);
    durable_write(target, (1 - latest) as u64, &fence)?;
    durable_write(target, latest as u64, &fence)?;

    // Only blocks free in the original generation may be overwritten.
    for (&block, data) in &scratch.blocks {
        if block >= 2 { target.write_block(block, data).map_err(|_| FsError::Io)?; }
    }
    target.flush().map_err(|_| FsError::Io)?;
    for (&block, data) in &scratch.blocks {
        if block >= 2 {
            uncached(target, block, &mut a)?;
            if a != **data { return Err(FsError::Corrupt); }
        }
    }
    durable_write(target, latest as u64, &published)?;
    durable_write(target, (1 - latest) as u64, &published)?;
    drop(scratch);
    verify_copy(backup, target, limit)?;
    Ok(report)
}


/// Restore the original generation after an interrupted offline migration.
/// The backup must be independently stored and immutable. Never use after a
/// v12 filesystem has been mounted writable or modified by another tool.
/// Every originally allocated block must match before either header changes.
/// Free blocks may retain staged data; they are free again under legacy v11.
#[cfg(any(feature = "std", test))]
pub fn recover_in_place<B: BlockDevice, T: BlockDevice>(
    backup: &mut B, target: &mut T, limit: usize,
) -> Result<(), FsError> {
    let source = preflight(backup)?;
    if backup.block_count() != target.block_count() { return Err(FsError::Corrupt); }
    let mut headers = [[0; BLOCK_SIZE]; 2];
    for slot in 0..2 { uncached(backup, slot, &mut headers[slot as usize])?; }
    let latest = latest_legacy_slot(&headers)?;
    let mut original = Sosofs::mount(ReadOnly(&mut *backup))?;
    walk_inode_payloads(&mut original,limit,|_,_|Ok(()))?;
    let frozen = original.frozen.clone();
    let old = original.sb;
    drop(original);
    let bitmap_end = old.bitmap_start.get() + u64::from(old.bitmap_blocks.get());
    let mut a = [0; BLOCK_SIZE];
    let mut b = [0; BLOCK_SIZE];
    for block in 2..source.blocks {
        if frozen[(block / 8) as usize] & (1 << (block % 8)) == 0
            && !(block >= old.bitmap_start.get() && block < bitmap_end) { continue; }
        uncached(backup, block, &mut a)?;
        uncached(target, block, &mut b)?;
        if a != b { return Err(FsError::Corrupt); }
    }
    // Do not turn recovery into an implicit downgrade after a writable
    // v12 mount. Superblock::parse accepts only legacy magic; inspect a
    // valid v12 header with the same CRC coverage explicitly.
    let candidate = source.generation.checked_add(1).ok_or(FsError::Corrupt)?;
    let mut recognized = false;
    for slot in 0..2 {
        uncached(target, slot, &mut a)?;
        match format_marker(&a) {
            FormatMarker::Legacy11 => {
                if let Some(sb) = Superblock::parse(&a) {
                    if a != headers[slot as usize] && a != headers[latest]
                        || sb.generation.get() > source.generation { return Err(FsError::Corrupt); }
                    recognized = true;
                }
            }
            FormatMarker::Permissions12 => {
                a[..8].copy_from_slice(&MAGIC);
                if let Some(sb) = Superblock::parse(&a) {
                    if sb.generation.get() != candidate || sb.block_count.get() != source.blocks
                        || sb.next_inode.get() != source.next_inode { return Err(FsError::Corrupt); }
                    recognized = true;
                }
            }
            FormatMarker::Migrating => {
                a[..8].copy_from_slice(&MAGIC);
                if a == headers[slot as usize] || a == headers[latest] {
                    recognized = true;
                }
            }
            FormatMarker::Legacy10 | FormatMarker::UnknownSosofs => return Err(FsError::Corrupt),
            FormatMarker::Other => {}
        }
    }
    // A torn slot may be unrecognizable, but not both slots. Merely
    // matching some old allocated blocks does not identify a target.
    if !recognized { return Err(FsError::Corrupt); }
    // Restore the newest valid header first. The legacy kernel must never
    // see only a stale valid generation, including during recovery itself.
    durable_write(target, latest as u64, &headers[latest])?;
    durable_write(target, (1 - latest) as u64, &headers[1 - latest])?;
    if preflight(target)?.generation != source.generation { return Err(FsError::Corrupt); }
    Ok(())
}

/// A permission-checked v12 filesystem that never exposes the raw Sosofs
/// mutation interface. For now this is used by isolated tests, not the
/// production root mount. Identity must come from a trusted kernel caller.
pub struct RestrictedV12<D: BlockDevice>(Sosofs<D>, crate::permissions::DescriptorTable);

/// A spawn candidate holds the exact committed generation from which
/// its ELF, DSOs and cwd must be resolved. Publication must compare the
/// generation again under the same lock as reservation installation.
/// Any intervening write (even disjoint) causes a conservative retry.
#[derive(Clone,Debug)]
pub struct PreparedOverlay {
    table:crate::permissions::OverlayMountTable,
    generation:u64,
}
impl PreparedOverlay {
    pub fn topology(&self)->&crate::permissions::OverlayRoots {self.table.root()}
    pub fn mounts(&self)->&crate::permissions::OverlayMountTable {&self.table}
}

impl<D: BlockDevice> RestrictedV12<D> {
    pub fn open(dev: D, limit: usize) -> Result<Self, FsError> {
        Self::open_streaming(dev, limit)
    }

    /// Full streaming validation bounded by real device geometry.
    /// No fixed maximum inode or node count is imposed on the mount.
    /// Each leaf occupies a block and can encode at most LEAF_CAP
    /// inodes. The walker still checks levels, keys and allocation.
    pub fn open_full(dev:D)->Result<Self,FsError>{
        let limit=usize::try_from(dev.block_count()).unwrap_or(usize::MAX)
            .saturating_mul(LEAF_CAP.max(1));
        Self::open_streaming(dev,limit)
    }

    /// Larger experimental volumes: validate every inode without retaining
    /// its payload or a visited-node table. Keep an explicit work budget.
    pub fn open_streaming(dev: D, limit: usize) -> Result<Self, FsError> {
        if limit == 0 { return Err(FsError::NoSpace); }
        let mut fs = Sosofs::mount_format(dev, MAGIC_V12)?;
        walk_inode_payloads(&mut fs, limit, |_, payload| {
            InodePermissions::decode(payload).ok_or(FsError::Corrupt)?;
            Ok(())
        })?;
        Ok(Self(fs, crate::permissions::DescriptorTable::new()))
    }

    /// Trusted mount administrator: optional budgets for the live
    /// descriptor and namespace registries. Lowering a budget does
    /// not revoke live leases; new admission waits for room.
    pub fn set_registry_limits(&mut self,limits:crate::permissions::RegistryLimits){
        self.1.set_limits(limits);
    }

    /// Aggregate descriptor budget across all processes in one admitted
    /// overlay namespace. Lowering a budget leaves live descriptors valid;
    /// no new open/dup is admitted until usage drops below it.
    pub fn set_overlay_descriptor_limit(&mut self,namespace:u64,limit:Option<usize>)
        ->Result<(),crate::permissions::AuthorizationError>{
        self.1.set_overlay_descriptor_limit(namespace,limit)
    }
    pub fn overlay_descriptor_usage(&self,namespace:u64)->Result<usize,crate::permissions::AuthorizationError>{
        self.1.overlay_descriptor_usage(namespace)
    }

    /// Experimental policy-aware mount. The trusted caller must load an
    /// authenticated external registry and independently verify the real
    /// device identity and policy revision. No writable view is returned
    /// until all roots, owners and existing usage have been checked.
    /// Never fall back to open_streaming if a required registry fails.
    pub fn open_streaming_with_shared_policy(dev:D,limit:usize,registry:&[u8],
        expected_volume:[u8;16],expected_revision:u64)->Result<Self,FsError> {
        let policy=crate::shared_policy::SharedVolumePolicy::decode(
            registry,expected_volume,expected_revision)?;
        let mut mounted=Self::open_streaming(dev,limit)?;
        crate::permissions::restore_shared_policy(&mut mounted.0,policy)?;
        Ok(mounted)
    }
    /// Recover the externally authorized revision before exposing a
    /// writable view. Never fall back to another slot or the ordinary
    /// mount API if recovery fails. The caller must fence the filesystem
    /// and journal against concurrent updates throughout this operation.
    pub fn open_streaming_with_shared_journal(dev:D,limit:usize,
        store:&mut impl crate::shared_policy::journal::PolicyJournal,
        expected_volume:[u8;16])->Result<Self,FsError> {
        let (_,policy)=crate::shared_policy::journal::recover(store,expected_volume)?;
        let mut mounted=Self::open_streaming(dev,limit)?;
        crate::permissions::restore_shared_policy(&mut mounted.0,policy)?;
        Ok(mounted)
    }
    /// Offline policy maintenance, with no live namespaces or descriptors.
    /// The caller must exclusively own the filesystem device and journal
    /// and keep all other writers fenced until this call succeeds. On any
    /// error no writable view is returned, even after an ambiguous CAS.
    /// This first profile permits additions and limit changes, not removal
    /// or ownership transfer of existing quota roots.
    pub fn update_shared_journal_offline(dev:D,limit:usize,
        store:&mut impl crate::shared_policy::journal::PolicyJournal,
        expected_volume:[u8;16],expected_revision:u64,
        next:&crate::shared_policy::SharedVolumePolicy)->Result<Self,FsError> {
        use crate::shared_policy::journal;
        let (old,current)=journal::recover(store,expected_volume)?;
        if old.revision!=expected_revision {return Err(FsError::Corrupt);}
        Self::update_authenticated_shared_policy_offline(dev,limit,current,next,|candidate|{
            journal::publish(store,expected_volume,expected_revision,candidate,|_|Ok(()))?;
            Ok(())
        })
    }

    /// Trusted offline maintenance for independently authenticated
    /// registry profiles. The caller must authenticate current and
    /// successor, bind them to the actual volume and hold exclusive
    /// filesystem, registry and authority leases. Publish must stage,
    /// commit and recover the exact candidate before returning success.
    /// No writable handle is returned on validation or publication error.
    pub fn update_authenticated_shared_policy_offline(dev:D,limit:usize,
        current:crate::shared_policy::SharedVolumePolicy,
        next:&crate::shared_policy::SharedVolumePolicy,
        publish:impl FnOnce(&crate::shared_policy::SharedVolumePolicy)->Result<(),FsError>)
        ->Result<Self,FsError>{
        if current.volume_id()!=next.volume_id() ||
            current.revision().checked_add(1)!=Some(next.revision()){
            return Err(FsError::Corrupt);
        }
        for entry in current.entries(){
            let index=next.entries().binary_search_by_key(&entry.root_inode,|e|e.root_inode)
                .map_err(|_|FsError::ReadOnly)?;
            if next.entries()[index].owner_uid!=entry.owner_uid{return Err(FsError::ReadOnly);}
        }
        let mut mounted=Self::open_streaming(dev,limit)?;
        crate::permissions::restore_shared_policy(&mut mounted.0,current)?;
        // Validate real committed ownership, aliases and usage against
        // the successor before allowing the independent publication.
        mounted.0.shared_policy=None;
        crate::permissions::restore_shared_policy(&mut mounted.0,next.clone())?;
        publish(next)?;
        Ok(mounted)
    }
    /// Total and free 4 KiB blocks.
    pub fn space(&self) -> (u64, u64) { (self.0.block_count(), self.0.free_blocks()) }
    pub fn verify_integrity(&mut self, limit: usize) -> Result<IntegrityReport, FsError> {
        verify_integrity(&mut self.0, limit)
    }
    /// The volume is a converted v11 root still waiting for accreditation.
    pub fn conversion_pending(&self) -> bool { self.0.conversion.is_some() }
    /// Accept the conversion: from here on there is no way back to v11.
    /// Returns false when there was nothing to accept.
    pub fn confirm_conversion(&mut self) -> Result<bool, FsError> { self.0.confirm_conversion() }
    pub fn authorized<'a, 'id>(&'a mut self, id: crate::permissions::Identity<'id>, umask: u16)
        -> crate::permissions::AuthorizedV12<'a, 'id, D> {
        crate::permissions::AuthorizedV12::new(&mut self.0, id, umask)
    }
    /// Internal foundation for a confined mount view. No descriptor or
    /// namespace ID is accepted from userspace. The caller selects the
    /// host root and identities from its trusted mount configuration.
    pub fn namespace_root(&mut self,setup:crate::permissions::Identity<'_>,host_root:&str,read_only:bool)
        -> core::result::Result<(crate::permissions::NamespaceRoot,alloc::string::String),crate::permissions::AuthorizationError> {
        crate::permissions::AuthorizedV12::namespace_root(&mut self.0,setup,host_root,read_only)
    }
    /// Construct a root capability with a logical data quota. An already
    /// over-limit tree may still be opened to remove or shrink files; any
    /// growth is checked under the same exclusive borrow as publication.
    pub fn namespace_root_with_quota(&mut self,setup:crate::permissions::Identity<'_>,host_root:&str,
        read_only:bool,quota_bytes:u64)
        -> core::result::Result<(crate::permissions::NamespaceRoot,alloc::string::String),crate::permissions::AuthorizationError> {
        let (root,canonical)=self.namespace_root(setup,host_root,read_only)?;
        Ok((root.with_quota(quota_bytes),canonical))
    }

    /// Prepare a layered namespace from trusted host paths. This is
    /// not a publication: the caller must pin and protect all roots.
    pub fn prepare_overlay_roots(&mut self,setup:crate::permissions::Identity<'_>,
        upper:&str,lowers:&[&str],quota:u64)
        -> core::result::Result<crate::permissions::OverlayRoots,crate::permissions::AuthorizationError> {
        crate::permissions::prepare_overlay_roots(&mut self.0,setup,upper,lowers,quota)
    }

    /// A named writable volume is an exclusive direct mount, not a
    /// synthetic lower layer or a copy of the user's persistent data.
    pub fn prepare_direct_mount(&mut self,setup:crate::permissions::Identity<'_>,root:&str,quota:u64)
        ->core::result::Result<crate::permissions::OverlayRoots,crate::permissions::AuthorizationError> {
        crate::permissions::prepare_mount_roots(&mut self.0,setup,root,&[],quota)
    }

    /// Shared mutable data, with per-mount read-only policy.
    pub fn prepare_shared_volume(&mut self,setup:crate::permissions::Identity<'_>,root:&str,ro:bool)
        ->core::result::Result<crate::permissions::OverlayRoots,crate::permissions::AuthorizationError> {
        crate::permissions::prepare_shared_volume(&mut self.0,setup,root,ro)
    }

    /// One host file, read-only inside the namespace.
    pub fn prepare_file_mount(&mut self,setup:crate::permissions::Identity<'_>,path:&str)
        ->core::result::Result<crate::permissions::OverlayRoots,crate::permissions::AuthorizationError> {
        crate::permissions::prepare_file_mount(&mut self.0,setup,path)
    }

    /// A read-only direct mount is frozen for the lifetime of its leases.
    pub fn prepare_readonly_mount(&mut self,setup:crate::permissions::Identity<'_>,root:&str)
        ->core::result::Result<crate::permissions::OverlayRoots,crate::permissions::AuthorizationError> {
        crate::permissions::prepare_readonly_mount(&mut self.0,setup,root)
    }

    /// Validate every mount's physical reservations as one candidate.
    /// No registry entries or immutable guards are installed by this call.
    pub fn revalidate_overlay_mounts(&mut self,setup:crate::permissions::Identity<'_>,
        table:&crate::permissions::OverlayMountTable,external:&[crate::permissions::RootReservation])
        ->core::result::Result<bool,crate::permissions::AuthorizationError> {
        table.revalidate(&mut self.0,setup,external)
    }

    /// Prepare a generation-bound candidate for a multi-step spawn.
    pub fn prepare_overlay_spawn(&mut self,setup:crate::permissions::Identity<'_>,
        upper:&str,lowers:&[&str],quota:u64)
        ->core::result::Result<PreparedOverlay,crate::permissions::AuthorizationError> {
        if self.0.dirty || self.0.write_fenced {return Err(FsError::Io.into());}
        let topology=self.prepare_overlay_roots(setup,upper,lowers,quota)?;
        self.prepare_mounted_spawn(setup,crate::permissions::OverlayMountTable::new(topology))
    }
    /// Validate every candidate before taking the shared generation snapshot.
    pub fn prepare_mounted_spawn(&mut self,setup:crate::permissions::Identity<'_>,
        table:crate::permissions::OverlayMountTable)
        ->core::result::Result<PreparedOverlay,crate::permissions::AuthorizationError> {
        if self.0.dirty || self.0.write_fenced {return Err(FsError::Io.into());}
        let live=self.1.overlay_reservations()?;
        if !table.revalidate(&mut self.0,setup,&live)? {
            return Err(crate::permissions::AuthorizationError::Denied);
        }
        Ok(PreparedOverlay{table,generation:self.0.generation()})
    }
    pub fn overlay_spawn_current(&self,candidate:&PreparedOverlay)
        ->core::result::Result<bool,crate::permissions::AuthorizationError> {
        if self.0.dirty || self.0.write_fenced {return Err(FsError::Io.into());}
        Ok(self.0.generation()==candidate.generation)
    }
    pub fn prepared_overlay_executable(&mut self,candidate:&PreparedOverlay,
        identity:crate::permissions::Identity<'_>,path:&str)
        ->core::result::Result<Vec<u8>,crate::permissions::AuthorizationError> {
        if !self.overlay_spawn_current(candidate)? {return Err(crate::permissions::AuthorizationError::Denied);}
        let canonical=crate::permissions::mount_canonical(&mut self.0,identity,&candidate.table,path,true,false)?;
        let (topology,local)=candidate.table.route(&canonical)?;
        crate::permissions::overlay_load_executable(&mut self.0,identity,topology,local)
    }
    pub fn prepared_overlay_directory(&mut self,candidate:&PreparedOverlay,
        identity:crate::permissions::Identity<'_>,path:&str)
        ->core::result::Result<(u64,alloc::string::String),crate::permissions::AuthorizationError> {
        if !self.overlay_spawn_current(candidate)? {return Err(crate::permissions::AuthorizationError::Denied);}
        let canonical=crate::permissions::mount_canonical(&mut self.0,identity,&candidate.table,path,true,false)?;
        let (topology,local)=candidate.table.route(&canonical)?;
        let (ino,_)=crate::permissions::overlay_directory_identity(&mut self.0,identity,topology,local)?;
        Ok((ino,canonical))
    }
    /// A false result means the caller must discard its entire prepared
    /// task, including loaded executable/DSOs, and retry from scratch.
    pub fn publish_overlay_spawn(&mut self,namespace:u64,setup:crate::permissions::Identity<'_>,
        candidate:PreparedOverlay,external:&[crate::permissions::RootReservation])
        ->core::result::Result<bool,crate::permissions::AuthorizationError> {
        if !self.overlay_spawn_current(&candidate)? {return Ok(false);}
        self.admit_overlay_mounts(namespace,setup,candidate.table,external)?;
        Ok(true)
    }

    /// Revalidate the prepared paths and reservation conflict matrix
    /// while holding the process-table and volume locks.
    pub fn revalidate_overlay_roots(&mut self,setup:crate::permissions::Identity<'_>,
        prepared:&crate::permissions::OverlayRoots,live:&[crate::permissions::RootReservation])
        -> core::result::Result<bool,crate::permissions::AuthorizationError> {
        crate::permissions::revalidate_overlay_roots(&mut self.0,setup,prepared,live)
    }

    pub fn reservation_conflicts(&mut self,candidate:crate::permissions::RootReservation,
        live:crate::permissions::RootReservation)
        -> core::result::Result<bool,crate::permissions::AuthorizationError> {
        crate::permissions::reservation_conflicts(&mut self.0,candidate,live)
    }

    /// Replace the mount-local immutable-image guard set from the
    /// authoritative live reservations. The caller must serialize
    /// publication and last-reference release under its lifecycle lock.
    /// On failure the previous guards remain in force.
    pub fn install_image_guards(&mut self, live:&[crate::permissions::RootReservation])
        -> core::result::Result<(),crate::permissions::AuthorizationError> {
        if self.1.has_overlays(){return Err(crate::permissions::AuthorizationError::Denied);}
        crate::permissions::install_image_guards(&mut self.0,live)
    }

    /// Publish an admitted overlay and its image guards under the
    /// caller's process-table lock. Namespace IDs must never be reused.
    pub fn admit_overlay_namespace(&mut self,namespace:u64,setup:crate::permissions::Identity<'_>,
        topology:crate::permissions::OverlayRoots,external:&[crate::permissions::RootReservation])
        -> core::result::Result<(),crate::permissions::AuthorizationError> {
        self.1.admit_overlay(&mut self.0,namespace,setup,topology,external)
    }

    /// Register the complete mount table and guard set atomically.
    /// Legacy single-overlay lookups deliberately reject multi-mount namespaces.
    pub fn admit_overlay_mounts(&mut self,namespace:u64,setup:crate::permissions::Identity<'_>,
        table:crate::permissions::OverlayMountTable,external:&[crate::permissions::RootReservation])
        ->core::result::Result<(),crate::permissions::AuthorizationError> {
        self.1.admit_overlay_mounts(&mut self.0,namespace,setup,table,external)
    }
    pub fn registered_overlay_mounts(&self,namespace:u64)
        ->core::result::Result<&crate::permissions::OverlayMountTable,crate::permissions::AuthorizationError> {
        self.1.registered_mounts(namespace)
    }

    /// Resolve a virtual path across the registered mount table. The
    /// result is a namespace path, not an independently usable capability.
    pub fn canonical_overlay_mount_path(&mut self,namespace:u64,identity:crate::permissions::Identity<'_>,
        path:&str,follow_final:bool,allow_missing:bool)
        ->core::result::Result<alloc::string::String,crate::permissions::AuthorizationError> {
        let table=self.1.registered_mounts(namespace)?;
        crate::permissions::mount_canonical(&mut self.0,identity,table,path,follow_final,allow_missing)
    }

    pub fn open_mounted_read_descriptor(&mut self,owner:crate::permissions::DescriptorOwner,
        identity:crate::permissions::Identity<'_>,path:&str,follow_final:bool)
        ->core::result::Result<u64,crate::permissions::AuthorizationError> {
        self.1.open_mounted_read(&mut self.0,owner,identity,path,follow_final)
    }
    pub fn open_mounted_mutating_descriptor(&mut self,owner:crate::permissions::DescriptorOwner,
        identity:crate::permissions::Identity<'_>,path:&str,mode:crate::permissions::FileAccess,
        create:bool,exclusive:bool,truncate:bool,nofollow:bool,requested:u16,umask:u16,mtime:u64)
        ->core::result::Result<u64,crate::permissions::AuthorizationError> {
        self.1.open_mounted_mutating(&mut self.0,owner,identity,path,mode,
            create,exclusive,truncate,nofollow,requested,umask,mtime)
    }

    /// Resolve within the entire namespace under the same volume borrow.
    pub fn mounted_path_metadata(&mut self,namespace:u64,identity:crate::permissions::Identity<'_>,path:&str,follow:bool)
        ->core::result::Result<(u64,InodeItem,InodePermissions),crate::permissions::AuthorizationError> {
        let table=self.1.registered_mounts(namespace)?;
        let canonical=crate::permissions::mount_canonical(&mut self.0,identity,table,path,follow,false)?;
        let (topology,local)=table.route(&canonical)?;
        crate::permissions::overlay_path_metadata(&mut self.0,identity,topology,local,false)
    }

    pub fn mounted_readlink(&mut self,namespace:u64,identity:crate::permissions::Identity<'_>,path:&str)
        ->core::result::Result<alloc::string::String,crate::permissions::AuthorizationError> {
        let table=self.1.registered_mounts(namespace)?;
        let canonical=crate::permissions::mount_canonical(&mut self.0,identity,table,path,false,false)?;
        let (topology,local)=table.route(&canonical)?;
        crate::permissions::overlay_readlink(&mut self.0,identity,topology,local)
    }

    pub fn mounted_check_access(&mut self,namespace:u64,identity:crate::permissions::Identity<'_>,path:&str,mode:u8)->core::result::Result<(),crate::permissions::AuthorizationError> {
        let table=self.1.registered_mounts(namespace)?;
        let canonical=crate::permissions::mount_canonical(&mut self.0,identity,table,path,true,false)?;
        let (topology,local)=table.route(&canonical)?;
        if topology.upper().read_only() && mode&2!=0 {return Err(crate::permissions::AuthorizationError::Denied);}
        crate::permissions::overlay_check_access(&mut self.0,identity,topology,local,mode)
    }

    pub fn mounted_create(&mut self,namespace:u64,identity:crate::permissions::Identity<'_>,path:&str,target:Option<&str>,mode:u16,umask:u16,mtime:u64)->core::result::Result<(),crate::permissions::AuthorizationError> {
        let table=self.1.registered_mounts(namespace)?;
        let limit=table.transaction_limit();
        crate::permissions::with_transaction_limit(&mut self.0,limit,|fs| {
            let canonical=crate::permissions::mounted_mutation_path(fs,identity,table,path,false,true)?;
            let (topology,local)=table.route(&canonical)?;
            crate::permissions::overlay_create(fs,identity,topology,local,target,mode,umask,mtime)
        })
    }

    pub fn mounted_update(&mut self,namespace:u64,identity:crate::permissions::Identity<'_>,path:&str,update:crate::permissions::OverlayUpdate,now:u64)->core::result::Result<(),crate::permissions::AuthorizationError> {
        let table=self.1.registered_mounts(namespace)?;
        let limit=table.transaction_limit();
        crate::permissions::with_transaction_limit(&mut self.0,limit,|fs| {
            let canonical=crate::permissions::mounted_mutation_path(fs,identity,table,path,true,false)?;
            let (topology,local)=table.route(&canonical)?;
            crate::permissions::overlay_update(fs,identity,topology,local,update,now)
        })
    }

    pub fn mounted_remove(&mut self,namespace:u64,identity:crate::permissions::Identity<'_>,path:&str,directory:bool,mtime:u64)->core::result::Result<(),crate::permissions::AuthorizationError> {
        let table=self.1.registered_mounts(namespace)?;
        let limit=table.transaction_limit();
        crate::permissions::with_transaction_limit(&mut self.0,limit,|fs| {
            let canonical=crate::permissions::mounted_mutation_path(fs,identity,table,path,false,false)?;
            let (topology,local)=table.route(&canonical)?;
            if directory {crate::permissions::overlay_rmdir(fs,identity,topology.upper(),topology.lowers(),local,mtime)}
            else {crate::permissions::overlay_unlink(fs,identity,topology.upper(),topology.lowers(),local,mtime)}
        })
    }

    pub fn mounted_rename(&mut self,namespace:u64,identity:crate::permissions::Identity<'_>,old:&str,new:&str,mtime:u64)->core::result::Result<(),crate::permissions::AuthorizationError> {
        let table=self.1.registered_mounts(namespace)?;
        let limit=table.transaction_limit();
        crate::permissions::with_transaction_limit(&mut self.0,limit,|fs| {
            let old=crate::permissions::mounted_mutation_path(fs,identity,table,old,false,false)?;
            let new=crate::permissions::mounted_mutation_path(fs,identity,table,new,false,true)?;
            if table.mount_path(&old)?!=table.mount_path(&new)? {return Err(crate::permissions::AuthorizationError::Denied);}
            let (source,old)=table.route(&old)?;
            let (dest,new)=table.route(&new)?;
            if source!=dest {return Err(crate::permissions::AuthorizationError::Denied);}
            crate::permissions::overlay_rename(fs,identity,source.upper(),source.lowers(),old,new,mtime)
        })
    }

    pub fn mounted_link(&mut self,namespace:u64,identity:crate::permissions::Identity<'_>,old:&str,new:&str)->core::result::Result<(),crate::permissions::AuthorizationError> {
        let table=self.1.registered_mounts(namespace)?;
        let limit=table.transaction_limit();
        crate::permissions::with_transaction_limit(&mut self.0,limit,|fs| {
            let old=crate::permissions::mounted_mutation_path(fs,identity,table,old,true,false)?;
            let new=crate::permissions::mounted_mutation_path(fs,identity,table,new,false,true)?;
            if table.mount_path(&old)?!=table.mount_path(&new)? {return Err(crate::permissions::AuthorizationError::Denied);}
            let (source,old)=table.route(&old)?;
            let (dest,new)=table.route(&new)?;
            if source!=dest {return Err(crate::permissions::AuthorizationError::Denied);}
            crate::permissions::overlay_link(fs,identity,source,old,new)
        })
    }

    /// Actual physical availability for the global CoW allocator, not a
    /// logical quota or the sum of per-root limits.
    pub fn allocatable_blocks(&self)->Result<u64,FsError> {
        self.0.allocatable_blocks()
    }

    /// Trusted experimental mount-local reservation of physical headroom.
    /// All allocation paths must leave at least this many reusable blocks.
    /// Explicit administrative release is required to spend the reserve.
    /// It is not persisted, not a guarantee of contiguous extents, and
    /// must not be exposed as a container option or production policy.
    pub fn set_global_capacity_reserve(&mut self,blocks:Option<u64>)->Result<(),FsError> {
        if self.0.dirty || self.0.write_fenced {return Err(FsError::Io);}
        if blocks.is_some_and(|n|n>0) {
            if self.0.conversion.is_some() {return Err(FsError::ReadOnly);}
            if blocks.unwrap()>self.0.allocatable_blocks()? {return Err(FsError::NoSpace);}
        }
        self.0.global_capacity_reserve=blocks.filter(|&n|n>0);
        Ok(())
    }

    pub fn global_capacity_reserve(&self)->Option<u64> {
        self.0.global_capacity_reserve
    }

    /// Trusted volume-wide work limit; never configurable by a container.
    /// Cumulative successful allocations are charged even if freed before
    /// commit, so repeated tree rewrites cannot evade this ceiling.
    pub fn set_transaction_block_limit(&mut self,limit:Option<u64>)->Result<(),FsError> {
        if self.0.dirty || self.0.write_fenced {return Err(FsError::Io);}
        self.0.transaction_block_limit=limit;
        self.0.transaction_allocated=0;
        Ok(())
    }

    /// Committed storage usage, excluding immutable lowers and read-only mounts.
    pub fn mounted_storage_usage(&mut self,namespace:u64,limit:usize)
        ->core::result::Result<crate::permissions::RootStorageUsage,crate::permissions::AuthorizationError> {
        let table=self.1.registered_mounts(namespace)?;
        table.storage_usage(&mut self.0,limit)
    }

    /// Report committed physical metadata blocks without charging shared
    /// tree nodes exclusively to any one namespace.
    pub fn mounted_metadata_block_usage(&mut self,namespace:u64,limit:usize)
        ->core::result::Result<crate::permissions::MetadataBlockUsage,crate::permissions::AuthorizationError> {
        let table=self.1.registered_mounts(namespace)?;
        table.metadata_block_usage(&mut self.0,limit)
    }

    pub fn mount_namespace_for_root(&self,scope:Option<crate::permissions::NamespaceRoot>)
        ->core::result::Result<Option<u64>,crate::permissions::AuthorizationError> {
        self.1.mount_namespace_for_root(scope)
    }

    pub fn mounted_directory_path_for_inode(&mut self,namespace:u64,identity:crate::permissions::Identity<'_>,
        ino:u64,hint:&str)->core::result::Result<alloc::string::String,crate::permissions::AuthorizationError> {
        let table=self.1.registered_mounts(namespace)?;
        crate::permissions::mounted_directory_path_for_inode(&mut self.0,identity,table,ino,hint)
    }

    pub fn mounted_directory_identity(&mut self,namespace:u64,identity:crate::permissions::Identity<'_>,path:&str)
        ->core::result::Result<(u64,alloc::string::String),crate::permissions::AuthorizationError> {
        let table=self.1.registered_mounts(namespace)?;
        let canonical=crate::permissions::mount_canonical(&mut self.0,identity,table,path,true,false)?;
        let (topology,local)=table.route(&canonical)?;
        let (ino,_)=crate::permissions::overlay_directory_identity(&mut self.0,identity,topology,local)?;
        Ok((ino,canonical))
    }

    pub fn mounted_load_executable(&mut self,namespace:u64,identity:crate::permissions::Identity<'_>,path:&str)
        ->core::result::Result<Vec<u8>,crate::permissions::AuthorizationError> {
        let table=self.1.registered_mounts(namespace)?;
        let canonical=crate::permissions::mount_canonical(&mut self.0,identity,table,path,true,false)?;
        let (topology,local)=table.route(&canonical)?;
        crate::permissions::overlay_load_executable(&mut self.0,identity,topology,local)
    }

    /// Active and retired-but-still-pinned overlay roots for the kernel's
    /// exclusive single-root admission and directory relocation checks.
    pub fn live_overlay_reservations(&self)
        -> core::result::Result<Vec<crate::permissions::RootReservation>,crate::permissions::AuthorizationError> {
        self.1.overlay_reservations()
    }

    pub fn retire_overlay_namespace(&mut self,namespace:u64)
        -> core::result::Result<(),crate::permissions::AuthorizationError> {
        self.1.retire_overlay(&mut self.0,namespace)
    }

    pub fn reap_overlay_namespaces(&mut self)
        -> core::result::Result<(),crate::permissions::AuthorizationError> {
        self.1.reap_overlays(&mut self.0)
    }

    pub fn registered_overlay(&self,namespace:u64)
        -> core::result::Result<&crate::permissions::OverlayRoots,crate::permissions::AuthorizationError> {
        self.1.registered_overlay(namespace)
    }

    /// Resolve a live overlay by its exclusive upper scope. Retired
    /// namespaces cannot silently fall back to physical upper lookup.
    pub fn overlay_for_upper(&self,scope:Option<crate::permissions::NamespaceRoot>)
        ->core::result::Result<Option<&crate::permissions::OverlayRoots>,crate::permissions::AuthorizationError> {
        self.1.overlay_for_upper(scope)
    }

    pub fn overlay_path_metadata(&mut self,identity:crate::permissions::Identity<'_>,
        topology:&crate::permissions::OverlayRoots,path:&str,follow:bool)
        ->core::result::Result<(u64,InodeItem,InodePermissions),crate::permissions::AuthorizationError> {
        crate::permissions::overlay_path_metadata(&mut self.0,identity,topology,path,follow)
    }
    pub fn overlay_check_access(&mut self,identity:crate::permissions::Identity<'_>,
        topology:&crate::permissions::OverlayRoots,path:&str,mode:u8)
        ->core::result::Result<(),crate::permissions::AuthorizationError> {
        crate::permissions::overlay_check_access(&mut self.0,identity,topology,path,mode)
    }
    pub fn overlay_readlink(&mut self,identity:crate::permissions::Identity<'_>,
        topology:&crate::permissions::OverlayRoots,path:&str)
        ->core::result::Result<alloc::string::String,crate::permissions::AuthorizationError> {
        crate::permissions::overlay_readlink(&mut self.0,identity,topology,path)
    }
    pub fn overlay_directory_identity(&mut self,identity:crate::permissions::Identity<'_>,
        topology:&crate::permissions::OverlayRoots,path:&str)
        ->core::result::Result<(u64,alloc::string::String),crate::permissions::AuthorizationError> {
        crate::permissions::overlay_directory_identity(&mut self.0,identity,topology,path)
    }
    pub fn overlay_directory_path_for_inode(&mut self,identity:crate::permissions::Identity<'_>,
        topology:&crate::permissions::OverlayRoots,ino:u64,hint:&str)
        ->core::result::Result<alloc::string::String,crate::permissions::AuthorizationError> {
        crate::permissions::overlay_directory_path_for_inode(&mut self.0,identity,topology,ino,hint)
    }

    /// Atomic single-entry copy-up foundation for a trusted layer resolver.
    /// Both scopes refer to this volume. This does not select a winning
    /// layer, create missing parents, interpret whiteouts or admit overlays.
    pub fn copy_up_entry(&mut self, identity:crate::permissions::Identity<'_>,
        lower:crate::permissions::NamespaceRoot, upper:crate::permissions::NamespaceRoot, path:&str)
        -> core::result::Result<(),crate::permissions::AuthorizationError> {
        crate::permissions::copy_up_entry(&mut self.0,identity,lower,upper,path)
    }

    /// Open a regular-file read lease on the merged winner. Caller must
    /// bind the admitted topology to the authenticated owner namespace.
    pub fn open_overlay_read_descriptor(&mut self,owner:crate::permissions::DescriptorOwner,
        identity:crate::permissions::Identity<'_>,topology:&crate::permissions::OverlayRoots,
        path:&str,follow_final:bool)->core::result::Result<u64,crate::permissions::AuthorizationError> {
        self.1.open_overlay_read(&mut self.0,owner,identity,topology,path,follow_final)
    }

    /// Open a merged directory anchored to its physical identity.
    /// Only registered namespaces can obtain this descriptor.
    pub fn open_overlay_directory_descriptor(&mut self,owner:crate::permissions::DescriptorOwner,
        identity:crate::permissions::Identity<'_>,path:&str,nofollow:bool)
        ->core::result::Result<u64,crate::permissions::AuthorizationError> {
        self.1.open_overlay_directory(&mut self.0,owner,identity,path,nofollow)
    }

    pub fn overlay_directory_page(&mut self,owner:crate::permissions::DescriptorOwner,fd:u64,
        identity:crate::permissions::Identity<'_>,skip:usize,max:usize,posix:bool)
        ->core::result::Result<Vec<(alloc::string::String,u64,u8)>,crate::permissions::AuthorizationError> {
        self.1.overlay_dir_page(&mut self.0,owner,fd,identity,skip,max,posix)
    }

    pub fn overlay_directory_relative(&mut self,owner:crate::permissions::DescriptorOwner,fd:u64,
        identity:crate::permissions::Identity<'_>,tail:&str)
        ->core::result::Result<alloc::string::String,crate::permissions::AuthorizationError> {
        self.1.overlay_dir_relative(&mut self.0,owner,fd,identity,tail)
    }

    pub fn overlay_directory_metadata(&mut self,owner:crate::permissions::DescriptorOwner,fd:u64,
        identity:crate::permissions::Identity<'_>)
        ->core::result::Result<(u64,crate::layout::InodeItem,crate::layout::InodePermissions),
            crate::permissions::AuthorizationError> {
        self.1.overlay_dir_metadata(&mut self.0,owner,fd,identity)
    }

    /// Open a writable regular-file lease in the upper layer. Copy-up,
    /// creation and requested initial truncation are transactional.
    pub fn open_overlay_mutating_descriptor(&mut self,owner:crate::permissions::DescriptorOwner,
        identity:crate::permissions::Identity<'_>,topology:&crate::permissions::OverlayRoots,
        path:&str,mode:crate::permissions::FileAccess,create:bool,exclusive:bool,
        truncate:bool,nofollow:bool,requested:u16,umask:u16,mtime:u64)
        -> core::result::Result<u64,crate::permissions::AuthorizationError> {
        self.1.open_overlay_mutating(&mut self.0,owner,identity,topology,path,mode,
            create,exclusive,truncate,nofollow,requested,umask,mtime)
    }

    /// Load an ELF snapshot from the merged view with both read and
    /// execute rights on the winning inode.
    pub fn overlay_load_executable(&mut self,identity:crate::permissions::Identity<'_>,
        topology:&crate::permissions::OverlayRoots,path:&str)
        ->core::result::Result<Vec<u8>,crate::permissions::AuthorizationError> {
        crate::permissions::overlay_load_executable(&mut self.0,identity,topology,path)
    }

    /// Select a winning layer without following a final symlink. The
    /// same exclusive volume borrow must cover any subsequent operation.
    pub fn overlay_entry(&mut self, identity:crate::permissions::Identity<'_>,
        upper:crate::permissions::NamespaceRoot, lowers:&[crate::permissions::NamespaceRoot], path:&str)
        -> core::result::Result<(crate::permissions::NamespaceRoot,u8),crate::permissions::AuthorizationError> {
        crate::permissions::overlay_entry(&mut self.0,identity,upper,lowers,path)
    }

    /// Resolve a virtual path to its canonical merged spelling. Absolute
    /// symlinks restart at the virtual root, not at a physical layer.
    /// The caller must retain the volume lock across lookup and use.
    pub fn overlay_canonical(&mut self, identity:crate::permissions::Identity<'_>,
        upper:crate::permissions::NamespaceRoot, lowers:&[crate::permissions::NamespaceRoot],
        path:&str, follow_final:bool, allow_missing:bool)
        -> core::result::Result<alloc::string::String,crate::permissions::AuthorizationError> {
        crate::permissions::overlay_canonical(&mut self.0,identity,upper,lowers,path,follow_final,allow_missing)
    }

    /// Bounded merged name snapshot. No raw inode handles are returned.
    pub fn overlay_names(&mut self, identity:crate::permissions::Identity<'_>,
        upper:crate::permissions::NamespaceRoot, lowers:&[crate::permissions::NamespaceRoot], path:&str)
        -> core::result::Result<Vec<(alloc::string::String,u8)>,crate::permissions::AuthorizationError> {
        crate::permissions::overlay_names(&mut self.0,identity,upper,lowers,path)
    }

    /// Copy the visible lower entry, including missing directory parents,
    /// in one transaction. Follow intermediate links in the merged view,
    /// but copy a final symlink literally.
    pub fn copy_up_visible(&mut self, identity:crate::permissions::Identity<'_>,
        upper:crate::permissions::NamespaceRoot, lowers:&[crate::permissions::NamespaceRoot], path:&str)
        -> core::result::Result<(),crate::permissions::AuthorizationError> {
        crate::permissions::copy_up_visible(&mut self.0,identity,upper,lowers,path)
    }

    /// Atomic overlay file/symlink unlink. No lower inode is modified;
    /// upper parent materialization and whiteout are one transaction.
    pub fn overlay_unlink(&mut self, identity:crate::permissions::Identity<'_>,
        upper:crate::permissions::NamespaceRoot, lowers:&[crate::permissions::NamespaceRoot],
        path:&str, mtime:u64) -> core::result::Result<(),crate::permissions::AuthorizationError> {
        crate::permissions::overlay_unlink(&mut self.0,identity,upper,lowers,path,mtime)
    }

    /// Remove an empty merged directory, including its private markers.
    pub fn overlay_rmdir(&mut self, identity:crate::permissions::Identity<'_>,
        upper:crate::permissions::NamespaceRoot, lowers:&[crate::permissions::NamespaceRoot],
        path:&str, mtime:u64) -> core::result::Result<(),crate::permissions::AuthorizationError> {
        crate::permissions::overlay_rmdir(&mut self.0,identity,upper,lowers,path,mtime)
    }

    /// Atomic rename in the merged view. Directory moves materialize
    /// bounded lower contributions and preserve existing upper inodes.
    pub fn overlay_rename(&mut self, identity:crate::permissions::Identity<'_>,
        upper:crate::permissions::NamespaceRoot, lowers:&[crate::permissions::NamespaceRoot],
        old:&str, new:&str, mtime:u64) -> core::result::Result<(),crate::permissions::AuthorizationError> {
        crate::permissions::overlay_rename(&mut self.0,identity,upper,lowers,old,new,mtime)
    }

    /// Create a directory or literal symlink in the merged view.
    pub fn overlay_create(&mut self,identity:crate::permissions::Identity<'_>,
        topology:&crate::permissions::OverlayRoots,path:&str,target:Option<&str>,mode:u16,umask:u16,mtime:u64)
        ->core::result::Result<(),crate::permissions::AuthorizationError> {
        crate::permissions::overlay_create(&mut self.0,identity,topology,path,target,mode,umask,mtime)
    }

    /// Update visible metadata or resize a file with transactional copy-up.
    pub fn overlay_update(&mut self,identity:crate::permissions::Identity<'_>,
        topology:&crate::permissions::OverlayRoots,path:&str,update:crate::permissions::OverlayUpdate,now:u64)
        ->core::result::Result<(),crate::permissions::AuthorizationError> {
        crate::permissions::overlay_update(&mut self.0,identity,topology,path,update,now)
    }

    /// Create an upper hardlink without ever sharing a writable inode
    /// with an immutable lower layer.
    pub fn overlay_link(&mut self,identity:crate::permissions::Identity<'_>,
        topology:&crate::permissions::OverlayRoots,old:&str,new:&str)
        ->core::result::Result<(),crate::permissions::AuthorizationError> {
        crate::permissions::overlay_link(&mut self.0,identity,topology,old,new)
    }

    /// Compare mount-local capabilities by verified directory ancestry.
    /// Kernel admission keeps the process-table lock until publication.
    pub fn roots_overlap(&mut self, a:crate::permissions::NamespaceRoot, b:crate::permissions::NamespaceRoot)
        -> core::result::Result<bool,crate::permissions::AuthorizationError> {
        crate::permissions::roots_overlap(&mut self.0,a,b)
    }

    pub fn authorized_scoped<'a,'id>(&'a mut self,id:crate::permissions::Identity<'id>,umask:u16,
        scope:Option<crate::permissions::NamespaceRoot>)
        -> core::result::Result<crate::permissions::AuthorizedV12<'a,'id,D>,crate::permissions::AuthorizationError> {
        match scope {
            Some(root)=>crate::permissions::AuthorizedV12::scoped(&mut self.0,id,umask,root),
            None=>Ok(self.authorized(id,umask)),
        }
    }
    pub fn open_scoped_descriptor(&mut self,owner:crate::permissions::DescriptorOwner,
        id:crate::permissions::Identity<'_>,path:&str,mode:crate::permissions::FileAccess,
        scope:Option<crate::permissions::NamespaceRoot>)
        -> core::result::Result<u64,crate::permissions::AuthorizationError> {
        self.1.open_scoped(&mut self.0,owner,id,path,mode,scope)
    }
    pub fn create_scoped_descriptor(&mut self,owner:crate::permissions::DescriptorOwner,
        id:crate::permissions::Identity<'_>,path:&str,requested:u16,umask:u16,mtime:u64,
        scope:Option<crate::permissions::NamespaceRoot>)
        -> core::result::Result<u64,crate::permissions::AuthorizationError> {
        self.1.create_exclusive_scoped(&mut self.0,owner,id,path,requested,umask,mtime,scope)
    }
    /// Atomically authorize an existing or newly created regular file and
    /// apply optional truncate before publishing the descriptor.
    pub fn open_mutating_scoped_descriptor(&mut self, owner: crate::permissions::DescriptorOwner,
        identity: crate::permissions::Identity<'_>, path: &str, mode: crate::permissions::FileAccess,
        create: bool, exclusive: bool, truncate: bool, requested: u16, umask: u16, mtime: u64,
        scope: Option<crate::permissions::NamespaceRoot>)
        -> core::result::Result<u64, crate::permissions::AuthorizationError> {
        self.1.open_mutating_scoped(&mut self.0, owner, identity, path, mode,
            create, exclusive, truncate, requested, umask, mtime, scope)
    }
    pub fn confined_read_only<'a, 'id>(&'a mut self,
        setup: crate::permissions::Identity<'_>, identity: crate::permissions::Identity<'id>, host_root: &str)
        -> core::result::Result<crate::permissions::AuthorizedV12<'a, 'id, D>, crate::permissions::AuthorizationError> {
        crate::permissions::AuthorizedV12::confined_read_only(&mut self.0, setup, identity, host_root)
    }
    pub fn open_descriptor(&mut self, owner: crate::permissions::DescriptorOwner,
        identity: crate::permissions::Identity<'_>, path: &str, mode: crate::permissions::FileAccess)
        -> core::result::Result<u64, crate::permissions::AuthorizationError> {
        self.1.open(&mut self.0, owner, identity, path, mode)
    }
    /// Exclusive empty regular-file creation with an authenticated writer.
    /// The caller must enforce mount write policy and reserve its own FD slot.
    pub fn create_exclusive_descriptor(&mut self, owner: crate::permissions::DescriptorOwner,
        identity: crate::permissions::Identity<'_>, path: &str, requested: u16, umask: u16,
        mtime: u64) -> core::result::Result<u64, crate::permissions::AuthorizationError> {
        self.1.create_exclusive(&mut self.0, owner, identity, path, requested, umask, mtime)
    }
    pub fn descriptor<'a, 'id>(&'a mut self, owner: crate::permissions::DescriptorOwner,
        id: u64, identity: crate::permissions::Identity<'id>)
        -> core::result::Result<crate::permissions::AuthorizedFile<'a, 'id, D>, crate::permissions::AuthorizationError> {
        self.1.file(&mut self.0, owner, id, identity)
    }
    pub fn duplicate_descriptor(&mut self, owner: crate::permissions::DescriptorOwner, id: u64,
        identity: crate::permissions::Identity<'_>, mode: crate::permissions::FileAccess)
        -> core::result::Result<u64, crate::permissions::AuthorizationError> {
        self.1.duplicate(&mut self.0, owner, id, identity, mode)
    }
    pub fn delegate_descriptor(&mut self, owner: crate::permissions::DescriptorOwner, id: u64,
        identity: crate::permissions::Identity<'_>, target: crate::permissions::DescriptorOwner,
        target_identity: crate::permissions::Identity<'_>)
        -> core::result::Result<u64, crate::permissions::AuthorizationError> {
        self.1.delegate(&mut self.0, owner, id, identity, target, target_identity)
    }
    /// Hand a write-only host file to a new container; see `delegate_output`.
    pub fn delegate_output_descriptor(&mut self, owner: crate::permissions::DescriptorOwner, id: u64,
        identity: crate::permissions::Identity<'_>, target: crate::permissions::DescriptorOwner,
        target_identity: crate::permissions::Identity<'_>)
        -> core::result::Result<u64, crate::permissions::AuthorizationError> {
        self.1.delegate_output(&mut self.0, owner, id, identity, target, target_identity)
    }
    pub fn close_descriptor(&mut self, owner: crate::permissions::DescriptorOwner, id: u64,
        identity: crate::permissions::Identity<'_>)
        -> core::result::Result<(), crate::permissions::AuthorizationError> {
        self.1.close(owner, id, identity)?;
        // A failed guard rebuild is conservative: retain the retired
        // reservation and retry through reap_overlay_namespaces.
        let _=self.1.reap_overlays(&mut self.0);
        Ok(())
    }
    pub fn revoke_descriptors(&mut self, owner: crate::permissions::DescriptorOwner) {
        self.1.revoke(owner);
        let _=self.1.reap_overlays(&mut self.0);
    }
}

/// A strictly read-only permission-checked inspection of a v12 device.
/// No raw inode operations, writable handles or administrative setters.
pub struct InspectionV12<'a, D: BlockDevice>(RestrictedV12<ReadOnly<'a, D>>);
impl<'a, D: BlockDevice> InspectionV12<'a, D> {
    pub fn open(dev: &'a mut D, limit: usize) -> Result<Self, FsError> {
        Ok(Self(RestrictedV12::open(ReadOnly(dev), limit)?))
    }
    pub fn open_full(dev:&'a mut D)->Result<Self,FsError>{
        Ok(Self(RestrictedV12::open_full(ReadOnly(dev))?))
    }
    pub fn open_streaming(dev: &'a mut D, limit: usize) -> Result<Self, FsError> {
        Ok(Self(RestrictedV12::open_streaming(ReadOnly(dev), limit)?))
    }
    /// Only read or executable-copy rights can be issued by the inspection
    /// adapter. It never exposes a raw inode or an AuthorizedFile to callers.
    pub fn open_read_descriptor(&mut self, owner: crate::permissions::DescriptorOwner,
        id: crate::permissions::Identity<'_>, path: &str, executable: bool)
        -> core::result::Result<u64, crate::permissions::AuthorizationError> {
        use crate::permissions::FileAccess;
        self.0.open_descriptor(owner, id, path,
            if executable { FileAccess::Execute } else { FileAccess::Read })
    }
    pub fn read_descriptor(&mut self, owner: crate::permissions::DescriptorOwner, fd: u64,
        id: crate::permissions::Identity<'_>, offset: usize, out: &mut [u8])
        -> core::result::Result<usize, crate::permissions::AuthorizationError> {
        self.0.descriptor(owner, fd, id)?.read_at(offset, out)
    }
    pub fn read_executable_descriptor(&mut self, owner: crate::permissions::DescriptorOwner,
        fd: u64, id: crate::permissions::Identity<'_>, offset: usize, out: &mut [u8; 4096])
        -> core::result::Result<usize, crate::permissions::AuthorizationError> {
        self.0.descriptor(owner, fd, id)?.executable_page(offset, out)
    }
    pub fn close_descriptor(&mut self, owner: crate::permissions::DescriptorOwner, fd: u64,
        id: crate::permissions::Identity<'_>)
        -> core::result::Result<(), crate::permissions::AuthorizationError> {
        self.0.close_descriptor(owner, fd, id)
    }
    pub fn read_prefix(&mut self, id: crate::permissions::Identity<'_>, path: &str, max: usize)
        -> core::result::Result<alloc::vec::Vec<u8>, crate::permissions::AuthorizationError> {
        self.0.authorized(id, 0o777).read_prefix(path, max)
    }
    pub fn executable(&mut self, id: crate::permissions::Identity<'_>, path: &str)
        -> core::result::Result<(), crate::permissions::AuthorizationError> {
        self.0.authorized(id, 0o777).executable(path)
    }
    pub fn read(&mut self, id: crate::permissions::Identity<'_>, path: &str)
        -> core::result::Result<alloc::vec::Vec<u8>, crate::permissions::AuthorizationError> {
        self.0.authorized(id, 0o777).read(path)
    }
}

/// Complete image of one unaliased regular file for offline OTA maintenance.
#[cfg(feature = "std")]
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct OfflineFileImage {
    pub data:Vec<u8>,
    pub permissions:InodePermissions,
    pub mtime:u64,
}

/// Explicit, trusted offline editor; never used by the normal boot mount.
/// The caller must exclusively own the device and retain a backup.
#[cfg(feature = "std")]
pub struct OfflineV12<D: BlockDevice>(Sosofs<D>);

#[cfg(feature = "std")]
impl<D: BlockDevice> OfflineV12<D> {
    pub fn open(dev: D, limit: usize) -> Result<Self, FsError> {
        if limit==0{return Err(FsError::NoSpace);}
        let mut fs=Sosofs::mount_format(dev,MAGIC_V12)?;
        walk_inode_payloads(&mut fs,limit,|_,payload|{
            if InodePermissions::decode(payload).is_none(){return Err(FsError::Corrupt);}
            Ok(())
        })?;
        Ok(Self(fs))
    }
    pub fn fs(&mut self) -> &mut Sosofs<D> { &mut self.0 }

    /// Check the entire committed filesystem before and after maintenance.
    pub fn verify_integrity(&mut self, limit: usize) -> Result<IntegrityReport, FsError> {
        verify_integrity(&mut self.0, limit)
    }

    /// Expand within existing device capacity only. Do not repair a damaged
    /// filesystem implicitly; the caller must investigate fsck findings.
    pub fn grow_checked(&mut self, blocks: u64, limit: usize) -> Result<(), FsError> {
        let report = self.verify_integrity(limit)?;
        if report.unreferenced_blocks != 0 { return Err(FsError::Corrupt); }
        self.0.grow_to(blocks)
    }

    /// Reclaim only allocated blocks proven unreachable from the committed
    /// tree. Never allocate from those blocks before publishing a new
    /// superblock: frozen still contains the original on-disk allocation.
    /// Requires a trusted, exclusively opened offline device.
    pub fn reclaim_unreferenced(&mut self, limit: usize) -> Result<u64, FsError> {
        self.0.dev.invalidate_all();
        let (report, claimed) = verified_allocation(&mut self.0, limit)?;
        if report.unreferenced_blocks == 0 { return Ok(0); }
        for b in 2..self.0.block_count() {
            let byte = (b / 8) as usize;
            let bit = 1u8 << (b % 8);
            if claimed[byte] & bit == 0 {
                self.0.bitmap[byte] &= !bit;
            }
        }
        self.0.dirty = true;
        self.0.commit()?;
        Ok(report.unreferenced_blocks)
    }

    pub fn authorized<'a, 'id>(&'a mut self, id: crate::permissions::Identity<'id>, umask: u16)
        -> crate::permissions::AuthorizedV12<'a, 'id, D> {
        crate::permissions::AuthorizedV12::new(&mut self.0, id, umask)
    }
    /// Maintenance primitives for the caller-authenticated OTA inventory.
    /// These are deliberately absent from the mounted/kernel view. The
    /// caller must enforce the managed-file policy and own an offline copy.
    pub fn ota_file_image(&mut self,relative:&str,max:usize)
        -> core::result::Result<Option<OfflineFileImage>,crate::permissions::AuthorizationError> {
        let id=crate::permissions::Identity{uid:0,gid:0,groups:&[]};
        self.authorized(id,0o077).offline_ota_file_image(relative,max)
    }

    pub fn set_permissions(&mut self, ino: u64, perms: InodePermissions) -> Result<(), FsError> {
        self.0.set_permissions_offline(ino, perms)
    }
    pub fn into_device(self) -> D { self.0.into_device() }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::builder::build_image;
    use block_dev::MemBlockDevice;

    fn image() -> MemBlockDevice { image_with_blocks(128) }

    fn image_with_blocks(blocks: u64) -> MemBlockDevice {
        static NEXT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sosofs-preflight-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut dev = MemBlockDevice::new(blocks);
        build_image(&dir, &mut dev).unwrap();
        let _ = std::fs::remove_dir(&dir);
        let mut fs = Sosofs::mount(dev).unwrap();
        let ino = fs.create_file(ROOT_INODE, "original", b"existing content", 17).unwrap();
        fs.link(ino, ROOT_INODE, "alias").unwrap();
        fs.symlink(ROOT_INODE, "symbolic", "original", 18).unwrap();
        fs.into_device()
    }

    /// The staging limit is enforced, and the bounded kernel open refuses the
    /// limits reserved for the offline tools.
    #[test]
    fn offline_limit_migrates_volume_larger_than_kernel_limit() {
        let mut dev = image_with_blocks(65_536);
        let mut fs = Sosofs::mount(dev).unwrap();
        let dir = fs.mkdir(ROOT_INODE, "many", 1).unwrap();
        for i in 0..6_000 {
            fs.create_file(dir, &alloc::format!("f{i}"), b"x", 1).unwrap();
        }
        fs.commit().unwrap();
        dev = fs.into_device();
        let policy = |_: u64, i: &InodeItem| Ok(InodePermissions { uid: 0, gid: 0,
            mode: if i.file_type == FT_DIR { 0o755 } else { 0o644 } });
        let report = prepare(&mut dev, OFFLINE_LIMIT, policy).unwrap();
        // Discarded nodes are reused, so staging is bounded by the metadata.
        assert!(report.staged_blocks < report.inodes, "{report:?}");
        assert!(prepare(&mut dev, report.staged_blocks - 1, policy).is_err());
        assert_eq!(prepare(&mut dev, OFFLINE_LIMIT + 1, policy), Err(FsError::NoSpace));
        let mut dst = MemBlockDevice::new(dev.block_count());
        publish_copy(&mut dev, &mut dst, OFFLINE_LIMIT, policy).unwrap();
        let v = verify_copy(&mut dev, &mut dst, OFFLINE_LIMIT).unwrap();
        assert!(v.inodes > 6_000);
        assert!(RestrictedV12::open(dst.clone(), OFFLINE_LIMIT).is_ok());
        assert!(RestrictedV12::open_full(dst.clone()).is_ok());
        assert!(RestrictedV12::open_streaming(dst.clone(), KERNEL_STREAM_LIMIT).is_ok());
        assert!(OfflineV12::open(dst, OFFLINE_LIMIT).is_ok());
    }

    #[test]
    fn streaming_kernel_mount_accepts_over_16384_actual_inodes() {
        let dir = std::env::temp_dir().join(format!("sosofs-large-v12-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for group in 0..20 {
            let sub = dir.join(format!("d{group}"));
            std::fs::create_dir(&sub).unwrap();
            for index in 0..900 {
                std::fs::write(sub.join(format!("f{index}")), b"").unwrap();
            }
        }
        let mut src = MemBlockDevice::new(16_384);
        build_image(&dir, &mut src).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let perms = |_: u64, inode: &InodeItem| Ok(InodePermissions { uid: 0, gid: 0,
            mode: if inode.file_type == FT_DIR { 0o755 } else { 0o644 } });
        let mut dst = MemBlockDevice::new(src.block_count());
        // More inodes than the kernel bound: only the offline limit takes it.
        assert!(prepare(&mut src, KERNEL_LIMIT, perms).is_err());
        publish_copy(&mut src, &mut dst, OFFLINE_LIMIT, perms).unwrap();
        drop(src);
        assert!(RestrictedV12::open(dst.clone(), KERNEL_LIMIT).is_err());
        let report = check_v12(dst.clone(), OFFLINE_LIMIT).unwrap();
        assert_eq!(report.inodes, 18_021);
        let mut restricted = RestrictedV12::open_full(dst).unwrap();
        let root = crate::permissions::Identity { uid: 0, gid: 0, groups: &[] };
        let mut view = restricted.authorized(root, 0o077);
        assert!(view.read("/d19/f899").unwrap().is_empty());
        view.create("/new", b"after mount", 0, 0o600, false).unwrap();
        drop(view);
        let after = restricted.verify_integrity(OFFLINE_LIMIT).unwrap();
        assert_eq!(after.inodes, report.inodes + 1);
    }

    #[test]
    fn preflight_leaves_installed_image_byte_identical() {
        let mut dev = image();
        let before = dev.data().to_vec();
        let first = preflight(&mut dev).unwrap();
        assert_eq!(preflight(&mut dev).unwrap(), first);
        assert_eq!(dev.data(), before.as_slice());
        let mut fs = Sosofs::mount(dev).unwrap();
        let ino = fs.resolve("/original").unwrap();
        assert_eq!(fs.resolve("/alias").unwrap(), ino);
        assert_eq!(fs.stat_inode(ino).unwrap().nlink(), 2);
        assert_eq!(fs.read_file(ino).unwrap(), b"existing content");
        let link = fs.resolve("/symbolic").unwrap();
        assert_eq!(fs.readlink(link).unwrap(), "original");
    }

    fn policy(_: u64, inode: &InodeItem) -> Result<InodePermissions, FsError> {
        Ok(InodePermissions { uid: 0, gid: 0, mode: if inode.file_type == FT_DIR { 0o700 } else { 0o600 } })
    }

    #[test]
    fn cow_preparation_preserves_source_and_is_repeatable() {
        let mut dev = image();
        let before = dev.data().to_vec();
        let report = prepare(&mut dev, 128, policy).unwrap();
        assert_eq!(report.inodes, 3); // root, regular inode, symlink
        assert_eq!(report.candidate_generation, report.source_generation + 1);
        assert!(report.staged_blocks > 0 && report.write_operations > 0);
        assert_eq!(prepare(&mut dev, 128, policy).unwrap(), report);
        assert_eq!(dev.data(), before.as_slice());
        let mut fs = Sosofs::mount(dev).unwrap();
        let ino = fs.resolve("/original").unwrap();
        assert_eq!(fs.resolve("/alias").unwrap(), ino);
        assert_eq!(fs.stat_inode(ino).unwrap().nlink(), 2);
        assert_eq!(fs.read_file(ino).unwrap(), b"existing content");
        let link = fs.resolve("/symbolic").unwrap();
        assert_eq!(fs.readlink(link).unwrap(), "original");
    }

    #[test]
    fn every_staged_write_failure_preserves_legacy_image() {
        let mut dev = image();
        let before = dev.data().to_vec();
        let report = prepare(&mut dev, 128, policy).unwrap();
        for n in 0..report.write_operations {
            assert!(prepare_inner(&mut dev, 128, Some(n), policy).is_err(), "write {n}");
            assert_eq!(dev.data(), before.as_slice(), "write {n}");
        }
        assert_eq!(prepare(&mut dev, 128, policy).unwrap(), report);
    }

    #[test]
    fn no_free_blocks_and_policy_failure_leave_source_unchanged() {
        let mut dev = image();
        let before = dev.data().to_vec();
        assert_eq!(prepare(&mut dev, 128, |_, _| Err(FsError::Corrupt)), Err(FsError::Corrupt));
        assert_eq!(dev.data(), before.as_slice());
        let fs = Sosofs::mount(dev).unwrap();
        let bitmap = fs.bitmap_start();
        let mut dev = fs.into_device();
        // Simulate a fully allocated volume without changing its live tree.
        dev.write_block(bitmap, &[255; BLOCK_SIZE]).unwrap();
        let before = dev.data().to_vec();
        assert_eq!(prepare(&mut dev, 128, policy), Err(FsError::NoSpace));
        assert_eq!(dev.data(), before.as_slice());
    }

    #[test]
    fn published_copy_never_exposes_legacy_superblock() {
        let mut src = image();
        let before = src.data().to_vec();
        let mut dst = MemBlockDevice::new(src.block_count());
        let report = publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        assert_eq!(report.candidate_generation, report.source_generation + 1);
        assert_eq!(src.data(), before.as_slice());
        for slot in 0..2 {
            let mut block = [0; BLOCK_SIZE];
            dst.read_block(slot, &mut block).unwrap();
            assert_eq!(&block[..8], &MAGIC_V12);
            assert!(Superblock::parse(&block).is_none());
        }
        assert!(Sosofs::mount(dst.clone()).is_err());
        let before_dst = dst.data().to_vec();
        assert_eq!(publish_copy(&mut src, &mut dst, 128, policy), Err(FsError::Corrupt));
        assert_eq!(dst.data(), before_dst.as_slice());
    }

    // Model a write-back disk: writes are volatile until a successful flush.
    // A cut discards volatile writes; a failed write may persist a torn prefix.
    struct CrashDisk {
        durable: MemBlockDevice,
        pending: alloc::collections::BTreeMap<u64, Block>,
        ops: usize,
        cut: usize,
        torn: bool,
    }

    impl BlockDevice for CrashDisk {
        fn block_count(&self) -> u64 { self.durable.block_count() }
        fn read_block(&mut self, b: u64, buf: &mut Block) -> Result<(), BlockError> {
            if let Some(data) = self.pending.get(&b) { *buf = *data; return Ok(()); }
            self.durable.read_block(b, buf)
        }
        fn write_block(&mut self, b: u64, buf: &Block) -> Result<(), BlockError> {
            if self.ops == self.cut {
                if self.torn {
                    let mut old = [0; BLOCK_SIZE];
                    self.durable.read_block(b, &mut old)?;
                    old[..BLOCK_SIZE / 2].copy_from_slice(&buf[..BLOCK_SIZE / 2]);
                    self.durable.write_block(b, &old)?;
                }
                return Err(BlockError::Io);
            }
            self.ops += 1;
            self.pending.insert(b, *buf);
            Ok(())
        }
        fn flush(&mut self) -> Result<(), BlockError> {
            if self.ops == self.cut { return Err(BlockError::Io); }
            self.ops += 1;
            for (b, data) in core::mem::take(&mut self.pending) {
                self.durable.write_block(b, &data)?;
            }
            Ok(())
        }
    }

    #[test]
    fn disk_scratch_matches_memory_candidate_without_offline_ceiling(){
        let mut source=image();
        let before=source.clone();
        let expected=prepare(&mut source,128,policy).unwrap();
        let limit=OFFLINE_LIMIT+1;
        let geometry=scratch_geometry(&mut source,limit).unwrap();
        assert_eq!(geometry.inode_count(),expected.inodes);
        let mut work=MemBlockDevice::new(geometry.required_blocks());
        // Arbitrary stale workspace bytes must not participate in reads.
        for b in 0..work.block_count(){
            work.write_block(b,&[0x5a;BLOCK_SIZE]).unwrap();
        }
        let mut calls=0usize;
        let actual=prepare_on_disk(&mut source,&mut work,limit,|ino,inode|{
            calls+=1;policy(ino,inode)
        }).unwrap();
        assert_eq!(actual,expected);
        assert_eq!(calls,expected.inodes);
        assert_eq!(source.data(),before.data());
        let mut small=MemBlockDevice::new(geometry.required_blocks()-1);
        let initial=small.clone();
        assert_eq!(prepare_on_disk(&mut source,&mut small,limit,policy),Err(FsError::NoSpace));
        assert_eq!(small.data(),initial.data());
        let mut target=MemBlockDevice::new(source.block_count());
        let mut reference=MemBlockDevice::new(source.block_count());
        publish_copy(&mut source,&mut reference,128,policy).unwrap();
        publish_copy_on_disk(&mut source,&mut work,&mut target,limit,policy).unwrap();
        assert_eq!(target.data(),reference.data());
        assert_eq!(verify_copy(&mut source,&mut target,limit).unwrap().inodes,expected.inodes);
        assert_eq!(source.data(),before.data());
    }

    #[test]
    fn disk_scratch_each_workspace_write_or_flush_cut_leaves_destination_untouched(){
        let mut source=image();
        let before=source.clone();
        let blocks=scratch_geometry(&mut source,128).unwrap().required_blocks();
        let new_work=|cut,torn|CrashDisk{durable:MemBlockDevice::new(blocks),
            pending:alloc::collections::BTreeMap::new(),ops:0,cut,torn};
        let mut complete=new_work(usize::MAX,false);
        prepare_on_disk(&mut source,&mut complete,128,policy).unwrap();
        assert!(complete.pending.is_empty());
        for torn in [false,true]{
            for cut in 0..complete.ops{
                let mut work=new_work(cut,torn);
                let mut target=MemBlockDevice::new(source.block_count());
                let original=target.clone();
                assert!(publish_copy_on_disk(&mut source,&mut work,&mut target,128,policy).is_err(),
                    "workspace cut {cut}");
                assert_eq!(source.data(),before.data());
                assert_eq!(target.data(),original.data());
            }
        }
        // Reusing a dirty disposable workspace starts from its reset
        // bitmap, not an interrupted candidate.
        let mut work=new_work(complete.ops/2,true);
        assert!(prepare_on_disk(&mut source,&mut work,128,policy).is_err());
        let mut reused=work.durable;
        let mut target=MemBlockDevice::new(source.block_count());
        publish_copy_on_disk(&mut source,&mut reused,&mut target,128,policy).unwrap();
        verify_copy(&mut source,&mut target,128).unwrap();
        assert_eq!(source.data(),before.data());
    }

    #[test]
    fn disk_scratch_in_place_target_cuts_recover_without_workspace(){
        let mut backup=image();
        let original=backup.clone();
        let generation=preflight(&mut backup).unwrap().generation;
        let blocks=scratch_geometry(&mut backup,128).unwrap().required_blocks();
        let mut complete=CrashDisk{durable:backup.clone(),
            pending:alloc::collections::BTreeMap::new(),ops:0,cut:usize::MAX,torn:false};
        let mut work=MemBlockDevice::new(blocks);
        stage_in_place_on_disk(&mut backup,&mut work,&mut complete,128,policy).unwrap();
        for torn in [false,true]{
            for cut in 0..complete.ops{
                let mut target=CrashDisk{durable:backup.clone(),
                    pending:alloc::collections::BTreeMap::new(),ops:0,cut,torn};
                let mut work=MemBlockDevice::new(blocks);
                assert!(stage_in_place_on_disk(&mut backup,&mut work,&mut target,128,policy).is_err(),
                    "target cut {cut}");
                drop(work);
                let mut recovered=target.durable;
                recover_in_place(&mut backup,&mut recovered,128).unwrap();
                recover_in_place(&mut backup,&mut recovered,128).unwrap();
                let mut fs=Sosofs::mount(recovered).unwrap();
                assert_eq!(fs.generation(),generation);
                let ino=fs.resolve("/original").unwrap();
                assert_eq!(fs.resolve("/alias").unwrap(),ino);
                assert_eq!(fs.read_file(ino).unwrap(),b"existing content");
                assert_eq!(backup.data(),original.data());
            }
        }
    }

    #[test]
    fn cuts_during_copy_publication_never_damage_original_or_expose_v11() {
        let mut src = image();
        let before = src.data().to_vec();
        let mut complete = CrashDisk { durable: MemBlockDevice::new(src.block_count()),
            pending: alloc::collections::BTreeMap::new(), ops: 0, cut: usize::MAX, torn: false };
        publish_copy(&mut src, &mut complete, 128, policy).unwrap();
        let operations = complete.ops;
        assert!(complete.pending.is_empty());
        for torn in [false, true] {
            for cut in 0..operations {
                let mut dst = CrashDisk { durable: MemBlockDevice::new(src.block_count()),
                    pending: alloc::collections::BTreeMap::new(), ops: 0, cut, torn };
                assert!(publish_copy(&mut src, &mut dst, 128, policy).is_err(), "cut {cut}");
                assert_eq!(src.data(), before.as_slice(), "cut {cut}");
                assert!(Sosofs::mount(dst.durable.clone()).is_err(), "cut {cut}");
                // Every valid-looking v12 header must point to already durable data.
                for slot in 0..2 {
                    let mut block = [0; BLOCK_SIZE];
                    dst.durable.read_block(slot, &mut block).unwrap();
                    if block[..8] == MAGIC_V12 {
                        block[..8].copy_from_slice(&MAGIC);
                        if Superblock::parse(&block).is_some() {
                            assert_eq!(&dst.durable.data()[2 * BLOCK_SIZE..],
                                &complete.durable.data()[2 * BLOCK_SIZE..], "cut {cut}");
                        }
                    }
                }
            }
        }
        assert_eq!(src.data(), before.as_slice());
    }

    #[test]
    fn verify_copy_checks_all_data_and_rejects_mixed_slots() {
        let mut src = image();
        let before = src.data().to_vec();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let verified = verify_copy(&mut src, &mut dst, 128).unwrap();
        assert_eq!(verified.inodes, 3);
        assert!(verified.extents >= 2 && verified.data_blocks >= 2);
        let clean = dst.data().to_vec();
        assert_eq!(src.data(), before.as_slice());
        assert_eq!(verify_copy(&mut src, &mut dst, 128).unwrap(), verified);
        assert_eq!(dst.data(), clean.as_slice());
        let mut fs = Sosofs::mount(src.clone()).unwrap();
        let mut items = alloc::vec::Vec::new();
        fs.scan_range(Key::MIN, Key::MAX, &mut items).unwrap();
        use zerocopy::FromBytes;
        let (_, payload) = items.iter().find(|(k, _)| k.kind == KIND_EXTENT).unwrap();
        let (extent, _) = ExtentItem::read_from_prefix(payload).unwrap();
        dst.data_mut()[extent.start_block.get() as usize * BLOCK_SIZE] ^= 1;
        assert_eq!(verify_copy(&mut src, &mut dst, 128), Err(FsError::Corrupt));
        dst.data_mut().copy_from_slice(&clean);
        dst.data_mut()[..8].copy_from_slice(&MAGIC);
        assert_eq!(verify_copy(&mut src, &mut dst, 128), Err(FsError::Corrupt));
        assert!(Sosofs::mount(dst).is_err());
    }

    #[test]
    fn probe_reports_mixed_interrupted_and_unknown_markers_without_writes() {
        let mut dev = image();
        assert_eq!(probe(&mut dev).unwrap(), [FormatMarker::Legacy11; 2]);
        for (marker, kind) in [(MAGIC_V12, FormatMarker::Permissions12),
            (MAGIC_MIGRATING, FormatMarker::Migrating), (*b"SOSOFS99", FormatMarker::UnknownSosofs)] {
            dev.data_mut()[..8].copy_from_slice(&marker);
            let before = dev.data().to_vec();
            assert_eq!(probe(&mut dev).unwrap(), [kind, FormatMarker::Legacy11]);
            assert_eq!(dev.data(), before.as_slice());
            assert!(preflight(&mut dev).is_err());
        }
    }

    #[test]
    fn other_filesystem_fallback_requires_two_readable_unrecognized_slots() {
        let kinds = [FormatMarker::Other, FormatMarker::Legacy10, FormatMarker::Legacy11, FormatMarker::Permissions12,
            FormatMarker::Migrating, FormatMarker::UnknownSosofs];
        for first in kinds {
            for second in kinds {
                assert_eq!(permits_other_filesystem(&Ok([first, second])),
                    first == FormatMarker::Other && second == FormatMarker::Other);
            }
        }
        let mut blank = MemBlockDevice::new(4);
        let before = blank.data().to_vec();
        assert!(permits_other_filesystem(&probe(&mut blank)));
        assert_eq!(blank.data(), before.as_slice());

        struct FailingRead {
            inner: MemBlockDevice,
            slot: u64,
        }
        impl BlockDevice for FailingRead {
            fn block_count(&self) -> u64 { self.inner.block_count() }
            fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> {
                if b == self.slot { return Err(BlockError::Io); }
                self.inner.read_block(b, out)
            }
            fn write_block(&mut self, _: u64, _: &Block) -> Result<(), BlockError> {
                panic!("format probe attempted a write")
            }
            fn flush(&mut self) -> Result<(), BlockError> {
                panic!("format probe attempted a flush")
            }
        }
        for slot in 0..2 {
            for marked in [false, true] {
                let mut disk = FailingRead { inner: MemBlockDevice::new(4), slot };
                if marked {
                    let offset = (1 - slot as usize) * BLOCK_SIZE;
                    disk.inner.data_mut()[offset..offset + 8].copy_from_slice(&MAGIC_V12);
                }
                let before = disk.inner.data().to_vec();
                let result = probe(&mut disk);
                assert_eq!(result, Err(FsError::Io));
                assert!(!permits_other_filesystem(&result));
                assert_eq!(disk.inner.data(), before.as_slice());
            }
        }
    }

    #[test]
    fn migration_preserves_multilevel_tree_and_container_volume_contents() {
        let mut fs = Sosofs::mount(image_with_blocks(512)).unwrap();
        let var = fs.mkdir(ROOT_INODE, "var", 11).unwrap();
        let volumes = fs.mkdir(var, "volumenes", 12).unwrap();
        let volume = fs.mkdir(volumes, "example", 13).unwrap();
        let data = fs.mkdir(volume, "datos", 14).unwrap();
        let mut files = alloc::vec::Vec::new();
        for n in 0..32u8 {
            let name = alloc::format!("file-{n:02}");
            let bytes = alloc::vec![n; 4097 + n as usize];
            let ino = fs.create_file(data, &name, &bytes, n as u64).unwrap();
            files.push((ino, name, bytes));
        }
        let link = fs.symlink(data, "relative", "file-00", 19).unwrap();
        fs.link(files[0].0, data, "hard-alias").unwrap();
        let mut src = fs.into_device();
        let before = src.data().to_vec();
        let mut dst = MemBlockDevice::new(src.block_count());
        let report = publish_copy(&mut src, &mut dst, 512, |ino, st| {
            Ok(InodePermissions { uid: if ino == data { 1000 } else { 0 }, gid: 0,
                mode: if st.file_type == FT_DIR { 0o700 } else { 0o600 } })
        }).unwrap();
        assert_eq!(report.inodes, 40);
        let verified = verify_copy(&mut src, &mut dst, 512).unwrap();
        assert_eq!(verified.inodes, report.inodes);
        assert!(verified.data_blocks >= 64);
        assert_eq!(src.data(), before.as_slice());

        // The private read-only adapter is for testing/inspection, not mount activation.
        let mut candidate = Sosofs::mount(V12ReadOnly(&mut dst)).unwrap();
        let payloads = inode_payloads(&mut candidate, 512).unwrap();
        let (_, payload) = payloads.iter().find(|(k, _)| *k == Key::inode(data)).unwrap();
        assert_eq!(InodePermissions::decode(payload).unwrap().uid, 1000);
        assert_eq!(candidate.resolve("/var/volumenes/example/datos").unwrap(), data);
        for (ino, name, bytes) in files {
            assert_eq!(candidate.lookup(data, &name).unwrap(), ino);
            assert_eq!(candidate.read_file(ino).unwrap(), bytes);
        }
        assert_eq!(candidate.lookup(data, "relative").unwrap(), link);
        assert_eq!(candidate.readlink(link).unwrap(), "file-00");
        assert_eq!(candidate.lookup(data, "hard-alias").unwrap(),
            candidate.lookup(data, "file-00").unwrap());
    }

    #[test]
    fn in_place_protocol_requires_matching_backup_and_preserves_live_blocks() {
        let mut backup = image();
        let before = backup.data().to_vec();
        let mut target = backup.clone();
        let mut wrong = backup.clone();
        wrong.data_mut()[127 * BLOCK_SIZE] ^= 1;
        let wrong_before = wrong.data().to_vec();
        assert_eq!(stage_in_place(&mut backup, &mut wrong, 128, policy), Err(FsError::Corrupt));
        assert_eq!(wrong.data(), wrong_before.as_slice());

        let original = Sosofs::mount(backup.clone()).unwrap();
        let allocated: alloc::vec::Vec<_> = (2..original.block_count())
            .filter(|&b| original.bloque_en_uso(b)).collect();
        let report = stage_in_place(&mut backup, &mut target, 128, policy).unwrap();
        assert_eq!(verify_copy(&mut backup, &mut target, 128).unwrap().generation,
            report.candidate_generation);
        assert_eq!(backup.data(), before.as_slice());
        for b in allocated {
            let start = b as usize * BLOCK_SIZE;
            assert_eq!(&target.data()[start..start + BLOCK_SIZE], &before[start..start + BLOCK_SIZE]);
        }
        assert!(Sosofs::mount(target).is_err());
    }

    #[test]
    fn in_place_every_write_and_flush_cut_can_restore_original_generation() {
        let mut backup = image();
        let before = backup.data().to_vec();
        let generation = preflight(&mut backup).unwrap().generation;
        let mut complete = CrashDisk { durable: backup.clone(),
            pending: alloc::collections::BTreeMap::new(), ops: 0, cut: usize::MAX, torn: false };
        stage_in_place(&mut backup, &mut complete, 128, policy).unwrap();
        for torn in [false, true] {
            for cut in 0..complete.ops {
                let mut disk = CrashDisk { durable: backup.clone(),
                    pending: alloc::collections::BTreeMap::new(), ops: 0, cut, torn };
                assert!(stage_in_place(&mut backup, &mut disk, 128, policy).is_err(), "cut {cut}");
                assert_eq!(backup.data(), before.as_slice());
                let mut recovered = disk.durable;
                let mut valid = alloc::vec::Vec::new();
                for slot in 0..2 {
                    let mut block = [0; BLOCK_SIZE];
                    recovered.read_block(slot, &mut block).unwrap();
                    if let Some(sb) = Superblock::parse(&block) { valid.push(sb.generation.get()); }
                }
                // A pre-migration kernel either sees the most recent legacy
                // generation or cannot mount; it never falls back to stale data.
                if let Some(max) = valid.into_iter().max() { assert_eq!(max, generation); }
                recover_in_place(&mut backup, &mut recovered, 128).unwrap();
                recover_in_place(&mut backup, &mut recovered, 128).unwrap();
                let mut fs = Sosofs::mount(recovered).unwrap();
                assert_eq!(fs.generation(), generation);
                let ino = fs.resolve("/original").unwrap();
                assert_eq!(fs.resolve("/alias").unwrap(), ino);
                assert_eq!(fs.stat_inode(ino).unwrap().nlink(), 2);
                assert_eq!(fs.read_file(ino).unwrap(), b"existing content");
            }
        }
        // Interrupted rollback is itself repeatable.
        for cut in 0..4 {
            let mut disk = CrashDisk { durable: complete.durable.clone(),
                pending: alloc::collections::BTreeMap::new(), ops: 0, cut, torn: true };
            assert!(recover_in_place(&mut backup, &mut disk, 128).is_err());
            let mut restored = disk.durable;
            recover_in_place(&mut backup, &mut restored, 128).unwrap();
            assert_eq!(preflight(&mut restored).unwrap().generation, generation);
        }
        assert_eq!(backup.data(), before.as_slice());
    }

    #[test]
    fn recovery_refuses_newer_v12_generation_even_if_legacy_blocks_match() {
        let mut backup = image();
        let mut target = backup.clone();
        let report = stage_in_place(&mut backup, &mut target, 128, policy).unwrap();
        let mut block = [0; BLOCK_SIZE];
        target.read_block(0, &mut block).unwrap();
        block[..8].copy_from_slice(&MAGIC);
        let mut sb = Superblock::parse(&block).unwrap();
        sb.magic = MAGIC_V12;
        sb.generation = (report.candidate_generation + 1).into();
        sb.write_to_block(&mut block);
        target.write_block(0, &block).unwrap();
        let before = target.data().to_vec();
        assert_eq!(recover_in_place(&mut backup, &mut target, 128), Err(FsError::Corrupt));
        assert_eq!(target.data(), before.as_slice());

        // Even a target with matching old data is not a valid recovery
        // destination if both format markers have been replaced.
        let mut target = backup.clone();
        let zero = [0; BLOCK_SIZE];
        target.write_block(0, &zero).unwrap();
        target.write_block(1, &zero).unwrap();
        let before = target.data().to_vec();
        assert_eq!(recover_in_place(&mut backup, &mut target, 128), Err(FsError::Corrupt));
        assert_eq!(target.data(), before.as_slice());
    }

    #[test]
    fn recovery_refuses_damaged_original_allocated_blocks() {
        let mut backup = image();
        let mut target = backup.clone();
        stage_in_place(&mut backup, &mut target, 128, policy).unwrap();
        let fs = Sosofs::mount(backup.clone()).unwrap();
        let b = fs.bitmap_start() as usize * BLOCK_SIZE;
        target.data_mut()[b] ^= 1;
        let before = target.data().to_vec();
        assert_eq!(recover_in_place(&mut backup, &mut target, 128), Err(FsError::Corrupt));
        assert_eq!(target.data(), before.as_slice());
    }

    #[test]
    fn v12_writes_preserve_permissions_and_never_publish_v11() {
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        let ino = editor.fs().resolve("/original").unwrap();
        let perms = InodePermissions { uid: 1000, gid: 100, mode: 0o640 };
        editor.set_permissions(ino, perms).unwrap();
        editor.fs().append_file(ino, b"!", 20).unwrap();
        editor.fs().truncate_file(ino, 8, 21).unwrap();
        editor.fs().set_mtime(ino, 22).unwrap();
        editor.fs().rename(ROOT_INODE, "original", ROOT_INODE, "renamed", 23).unwrap();
        editor.fs().link(ino, ROOT_INODE, "second-alias").unwrap();
        editor.fs().unlink(ROOT_INODE, "second-alias").unwrap();
        assert_eq!(editor.fs().inode_permissions(ino).unwrap(), perms);
        assert_eq!(editor.fs().stat_inode(ino).unwrap().nlink(), 2);
        let new = editor.fs().create_file(ROOT_INODE, "new", b"new", 0).unwrap();
        assert_eq!(editor.fs().inode_permissions(new).unwrap().mode, 0o600);
        let dst = editor.into_device();
        assert_eq!(probe(&mut dst.clone()).unwrap(), [FormatMarker::Permissions12; 2]);
        assert!(Sosofs::mount(dst.clone()).is_err());
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        assert_eq!(editor.fs().resolve("/renamed").unwrap(), ino);
        assert_eq!(editor.fs().inode_permissions(ino).unwrap(), perms);
        assert_eq!(editor.fs().read_file(ino).unwrap(), b"existing");
    }

    #[test]
    fn v12_directory_move_preserves_subtree_and_rejects_cycles() {
        use crate::permissions::{Identity, AuthorizationError};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        let other = Identity { uid: 2000, gid: 200, groups: &[] };
        {
            let mut view = editor.authorized(user, 0o022);
            for path in ["/tree", "/tree/child", "/parent", "/parent/empty", "/busy"] {
                view.create(path, b"", 0, 0o755, true).unwrap();
            }
            view.create("/tree/child/data", b"preserve", 0, 0o644, false).unwrap();
            view.create("/busy/file", b"busy", 0, 0o644, false).unwrap();
            view.symlink("/shortcut", "/tree/child", 0).unwrap();
        }
        editor.authorized(other, 0o022).create("/foreign-dir", b"", 0, 0o755, true).unwrap();
        let ino = editor.fs().resolve("/tree").unwrap();
        let child = editor.fs().resolve("/tree/child/data").unwrap();
        let generation = editor.fs().generation();
        {
            let mut view = editor.authorized(user, 0o022);
            for target in ["/tree/child/nested", "/shortcut/nested"] {
                assert_eq!(view.rename_directory("/tree", target, 1), Err(AuthorizationError::InvalidPath));
            }
            assert_eq!(view.rename_directory("/tree", "/busy", 1), Err(AuthorizationError::Filesystem(FsError::DirNotEmpty)));
            assert_eq!(view.rename_directory("/tree", "/foreign-dir", 1), Err(AuthorizationError::Denied));
            assert_eq!(view.rename_directory("/tree", "/shortcut", 1), Err(AuthorizationError::Denied));
            view.rename_directory("/tree", "/tree", 1).unwrap();
        }
        assert_eq!(editor.fs().generation(), generation);
        editor.authorized(user, 0o022).rename_directory("/tree", "/parent/empty", 2).unwrap();
        assert_eq!(editor.fs().generation(), generation + 1);
        assert_eq!(editor.fs().resolve("/parent/empty").unwrap(), ino);
        assert_eq!(editor.fs().resolve("/parent/empty/child/data").unwrap(), child);
        let mut editor = OfflineV12::open(editor.into_device(), 128).unwrap();
        let mut view = editor.authorized(user, 0o022);
        assert_eq!(view.read("/parent/empty/child/data").unwrap(), b"preserve");
        assert_eq!(view.read("/busy/file").unwrap(), b"busy");
        assert!(matches!(view.path_metadata("/tree", false), Err(AuthorizationError::Filesystem(FsError::NotFound))));
        assert_eq!(view.path_metadata("/parent/empty", true).unwrap().2.uid, 1000);
    }

    #[test]
    fn v12_group_change_is_owner_and_membership_bound() {
        use crate::permissions::{Identity, AuthorizationError};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        let ino = editor.fs().resolve("/original").unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o755 }).unwrap();
        editor.set_permissions(ino, InodePermissions { uid: 1000, gid: 100, mode: 0o6640 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[300] };
        let root = Identity { uid: 0, gid: 0, groups: &[300] };
        let other = Identity { uid: 2000, gid: 300, groups: &[] };
        let generation = editor.fs().generation();
        assert_eq!(editor.authorized(root, 0).change_group("/original", 300), Err(AuthorizationError::Denied));
        assert_eq!(editor.authorized(other, 0).change_group("/original", 300), Err(AuthorizationError::Denied));
        assert_eq!(editor.authorized(user, 0).change_group("/alias", 400), Err(AuthorizationError::Denied));
        assert_eq!(editor.authorized(user, 0).change_group("/alias", u32::MAX), Err(AuthorizationError::Denied));
        editor.authorized(user, 0).change_group("/alias", 100).unwrap();
        assert_eq!(editor.fs().generation(), generation);
        editor.authorized(user, 0).change_group("/alias", 300).unwrap();
        assert_eq!(editor.fs().generation(), generation + 1);
        let mut editor = OfflineV12::open(editor.into_device(), 128).unwrap();
        assert_eq!(editor.fs().inode_permissions(ino).unwrap(), InodePermissions { uid: 1000, gid: 300, mode: 0o640 });
        assert_eq!(editor.authorized(other, 0).read("/original").unwrap(), b"existing content");
        assert_eq!(editor.authorized(user, 0).read("/alias").unwrap(), b"existing content");
    }

    #[test]
    fn v12_fsck_matches_restricted_view_after_mutation_stress() {
        use crate::permissions::{Identity, FileAccess};
        let mut src = image_with_blocks(512);
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 512, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 512).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        for i in 0..64 {
            let mut view = editor.authorized(user, 0o022);
            view.create("/scratch", b"hello", i, 0o644, false).unwrap();
            view.link_file("/scratch", "/alias-stress").unwrap();
            {
                let mut file = view.open_file("/scratch", FileAccess::ReadWrite).unwrap();
                file.write_at(2, b"XYZ", i).unwrap();
                file.truncate(5000, i).unwrap();
                file.truncate(5, i).unwrap();
            }
            view.rename_entry("/scratch", "/renamed", i).unwrap();
            view.unlink_file("/alias-stress").unwrap();
            view.unlink_file("/renamed").unwrap();
        }
        let disk = editor.into_device();
        let report = check_v12(disk.clone(), 4096).unwrap();
        let mut fs = RestrictedV12::open_streaming(disk, 4096).unwrap();
        assert_eq!(fs.verify_integrity(4096).unwrap(), report);
        assert_eq!(report.unreferenced_blocks, 0);
    }

    // A device with spare capacity beyond the committed filesystem.
    // Avoid allocating a full 128 MiB image merely to cross the first
    // bitmap-block boundary.
    struct ExpandedDisk {
        original: MemBlockDevice,
        capacity: u64,
        extra: alloc::collections::BTreeMap<u64, Block>,
    }
    impl BlockDevice for ExpandedDisk {
        fn block_count(&self) -> u64 { self.capacity }
        fn read_block(&mut self, b:u64, out:&mut Block) -> Result<(),BlockError> {
            if b>=self.capacity { return Err(BlockError::Io); }
            if b<self.original.block_count() { return self.original.read_block(b,out); }
            if let Some(data)=self.extra.get(&b) { *out=*data; }
            else { out.fill(0); }
            Ok(())
        }
        fn write_block(&mut self, b:u64, data:&Block) -> Result<(),BlockError> {
            if b>=self.capacity { return Err(BlockError::Io); }
            if b<self.original.block_count() { return self.original.write_block(b,data); }
            self.extra.insert(b,*data);
            Ok(())
        }
        fn flush(&mut self) -> Result<(),BlockError> { self.original.flush() }
    }

    #[test]
    fn v12_grow_across_bitmap_boundary_preserves_tree_and_free_space() {
        let mut src=image_with_blocks(129);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,128,policy).unwrap();
        let disk=ExpandedDisk{original:dst,capacity:BLOCK_SIZE as u64*8+9,
            extra:alloc::collections::BTreeMap::new()};
        let mut fs=Sosofs::mount_format(disk,MAGIC_V12).unwrap();
        let generation=fs.generation();
        let free=fs.free_blocks();
        let root=fs.tree_root;
        let ino=fs.resolve("/original").unwrap();
        let target=fs.dev.block_count();
        assert_eq!(fs.grow_to(target+1),Err(FsError::NoSpace));
        assert_eq!(fs.block_count(),129);
        // Force a reservation failure without allowing writes.
        fs.transaction_block_limit=Some(0);
        let bitmap=fs.bitmap.clone();
        assert_eq!(fs.grow_to(target),Err(FsError::NoSpace));
        assert_eq!(fs.bitmap,bitmap);
        assert_eq!(fs.frozen,bitmap);
        assert_eq!(fs.generation(),generation);
        assert!(!fs.dirty && !fs.write_fenced);
        fs.transaction_block_limit=None;
        fs.grow_to(target).unwrap();
        assert_eq!(fs.block_count(),target);
        assert_eq!(fs.bitmap_blocks(),2);
        assert_eq!(fs.generation(),generation+1);
        assert_eq!(fs.tree_root,root);
        assert_eq!(fs.free_blocks(),free+target-129-1);
        // Idempotence, and never shrink the volume.
        fs.grow_to(target).unwrap();
        fs.grow_to(129).unwrap();
        assert_eq!(fs.generation(),generation+1);
        let mut fs=Sosofs::mount_format(fs.into_device(),MAGIC_V12).unwrap();
        assert_eq!(fs.block_count(),target);
        assert_eq!(fs.resolve("/alias").unwrap(),ino);
        assert_eq!(fs.read_file(ino).unwrap(),b"existing content");
        assert_eq!(verify_integrity(&mut fs,1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_grow_survives_every_bitmap_and_superblock_publication_cut() {
        let mut src=image();
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,128,policy).unwrap();
        let mut extended=MemBlockDevice::new(256);
        let mut block=[0;BLOCK_SIZE];
        for b in 0..dst.block_count() {
            dst.read_block(b,&mut block).unwrap();
            extended.write_block(b,&block).unwrap();
        }
        let generation=Sosofs::mount_format(extended.clone(),MAGIC_V12).unwrap().generation();
        let attempt=|cut,torn| {
            let disk=CrashDisk{durable:extended.clone(),pending:alloc::collections::BTreeMap::new(),
                ops:0,cut,torn};
            let mut fs=Sosofs::mount_format(disk,MAGIC_V12).unwrap();
            let bitmap=fs.bitmap.clone();
            let result=fs.grow_to(256);
            if result.is_err() {
                assert_eq!(result,Err(FsError::Io));
                assert_eq!(fs.block_count(),128);
                assert_eq!(fs.generation(),generation);
                assert_eq!(fs.bitmap,bitmap);
                assert_eq!(fs.frozen,bitmap);
                assert!(!fs.dirty && fs.write_fenced);
                assert_eq!(fs.grow_to(256),Err(FsError::Io));
            }
            (result,fs.into_device())
        };
        let (ok,complete)=attempt(usize::MAX,false);
        ok.unwrap();
        assert!(complete.ops>0 && complete.pending.is_empty());
        for torn in [false,true] {
            for cut in 0..complete.ops {
                let (result,disk)=attempt(cut,torn);
                assert!(result.is_err(),"cut {cut}");
                let mut fs=Sosofs::mount_format(disk.durable,MAGIC_V12).unwrap();
                assert!(matches!((fs.block_count(),fs.generation()),
                    (128,g) if g==generation) || matches!((fs.block_count(),fs.generation()),
                    (256,g) if g==generation+1));
                let ino=fs.resolve("/original").unwrap();
                assert_eq!(fs.read_file(ino).unwrap(),b"existing content");
                assert_eq!(verify_integrity(&mut fs,1024).unwrap().unreferenced_blocks,0);
                fs.grow_to(256).unwrap();
                assert_eq!(fs.block_count(),256);
            }
        }
    }

    #[test]
    fn v12_firmware_reader_rejects_escape_aliases_and_untrusted_permissions() {
        use crate::permissions::Identity;
        let mut src=image_with_blocks(256);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,128,policy).unwrap();
        let mut editor=OfflineV12::open(dst,1024).unwrap();
        let mut view=editor.authorized(Identity{uid:0,gid:0,groups:&[]},0);
        for dir in ["/lib","/lib/firmware","/lib/firmware/device"] {
            view.create(dir,&[],1,0o755,true).unwrap();
        }
        let blob="/lib/firmware/device/blob";
        view.create(blob,b"firmware",2,0o644,false).unwrap();
        assert_eq!(view.read_service_firmware(blob).unwrap(),b"firmware");
        assert!(view.read_service_firmware("/original").is_err());
        assert!(view.read_service_firmware("/lib/firmware/../../original").is_err());
        view.symlink("/lib/firmware/escape","/original",3).unwrap();
        assert!(view.read_service_firmware("/lib/firmware/escape").is_err());
        view.link_file(blob,"/lib/firmware/alias").unwrap();
        assert!(view.read_service_firmware(blob).is_err());
        view.unlink_file("/lib/firmware/alias").unwrap();
        view.chmod("/lib/firmware/device",0o777).unwrap();
        assert!(view.read_service_firmware(blob).is_err());
        view.chmod("/lib/firmware/device",0o755).unwrap();
        view.chmod(blob,0o600).unwrap();
        assert!(view.read_service_firmware(blob).is_err());
        view.chmod(blob,0o644).unwrap();
        assert_eq!(view.read_service_firmware(blob).unwrap(),b"firmware");
        let mut ordinary=editor.authorized(Identity{uid:1000,gid:1000,groups:&[]},0);
        assert!(ordinary.read_service_firmware(blob).is_err());
    }

    #[test]
    fn v12_service_logs_rotate_and_reject_links_without_mutating_target() {
        use crate::permissions::{Identity,AuthorizationError};
        let mut src=image_with_blocks(2048);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,1024,policy).unwrap();
        let mut editor=OfflineV12::open(dst,4096).unwrap();
        let root=Identity{uid:0,gid:0,groups:&[]};
        {
            let mut view=editor.authorized(root,0);
            assert_eq!(view.append_private_log("kernel.log",b"first",1).unwrap(),(5,false));
            assert_eq!(view.path_metadata("/var/log/kernel.log",false).unwrap().2.mode,0o600);
            assert_eq!(view.append_private_log("kernel.log",b" second",2).unwrap(),(12,false));
            assert_eq!(view.read("/var/log/kernel.log").unwrap(),b"first second");
            assert!(view.append_private_log("../original",b"x",3).is_err());
            assert!(view.append_private_log("kernel.log",&[0;4097],3).is_err());
            // A historical symlink must not redirect even a normal append.
            view.symlink("/var/log/kernel.log.1","/original",4).unwrap();
            assert!(matches!(view.append_private_log("kernel.log",b"bad",5),Err(AuthorizationError::Denied)));
            assert_eq!(view.read("/original").unwrap(),b"existing content");
            view.unlink_file("/var/log/kernel.log.1").unwrap();
            view.link_file("/original","/var/log/kernel.log.1").unwrap();
            assert!(matches!(view.append_private_log("kernel.log",b"bad",5),Err(AuthorizationError::Denied)));
            view.unlink_file("/var/log/kernel.log.1").unwrap();
            view.replace("/var/log/kernel.log",&alloc::vec![b'a';1024*1024],6).unwrap();
            assert_eq!(view.append_private_log("kernel.log",b"new",7).unwrap(),(3,true));
            assert_eq!(view.read("/var/log/kernel.log.1").unwrap().len(),1024*1024);
        }
        let mut editor=OfflineV12::open(editor.into_device(),4096).unwrap();
        assert_eq!(editor.verify_integrity(4096).unwrap().unreferenced_blocks,0);
        let mut view=editor.authorized(root,0);
        assert_eq!(view.read("/var/log/kernel.log").unwrap(),b"new");
        let mut ordinary=editor.authorized(Identity{uid:1000,gid:1000,groups:&[]},0);
        assert!(ordinary.read("/var/log/kernel.log").is_err());
        assert!(ordinary.append_private_log("kernel.log",b"bad",8).is_err());
    }

    // Simulate leaked allocation bits in an otherwise valid committed map.
    fn v12_leaked_image() -> (MemBlockDevice,u64) {
        let mut src=image();
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,128,policy).unwrap();
        let mut fs=Sosofs::mount_format(dst,MAGIC_V12).unwrap();
        let leak=(2..fs.block_count()).rev().find(|&b|!fs.bloque_en_uso(b)).unwrap();
        fs.bitmap[(leak/8) as usize]|=1u8<<(leak%8);
        fs.dirty=true;
        fs.commit().unwrap();
        assert_eq!(verify_integrity(&mut fs,1024).unwrap().unreferenced_blocks,1);
        (fs.into_device(),leak)
    }

    #[test]
    fn v12_reclaim_leaked_bitmap_is_idempotent_and_preserves_data() {
        let (disk,leak)=v12_leaked_image();
        let mut editor=OfflineV12::open(disk,128).unwrap();
        let before=editor.verify_integrity(1024).unwrap();
        let root=editor.fs().tree_root;
        let free=editor.fs().free_blocks();
        editor.fs().transaction_block_limit=Some(0);
        assert_eq!(editor.reclaim_unreferenced(1024),Err(FsError::NoSpace));
        assert_eq!(editor.verify_integrity(1024).unwrap(),before);
        editor.fs().transaction_block_limit=None;
        assert_eq!(editor.reclaim_unreferenced(1024).unwrap(),1);
        assert_eq!(editor.fs().free_blocks(),free+1);
        assert!(!editor.fs().bloque_en_uso(leak));
        assert_eq!(editor.fs().tree_root,root);
        let mut editor=OfflineV12::open(editor.into_device(),128).unwrap();
        let after=editor.verify_integrity(1024).unwrap();
        assert_eq!(after,IntegrityReport{generation:before.generation+1,unreferenced_blocks:0,..before});
        let ino=editor.fs().resolve("/original").unwrap();
        assert_eq!(editor.fs().resolve("/alias").unwrap(),ino);
        assert_eq!(editor.fs().read_file(ino).unwrap(),b"existing content");
        assert_eq!(editor.reclaim_unreferenced(1024).unwrap(),0);
        assert_eq!(editor.verify_integrity(1024).unwrap(),after);
    }

    #[test]
    fn v12_reclaim_survives_every_publication_cut() {
        let (before,_)=v12_leaked_image();
        let attempt=|cut,torn| {
            let disk=CrashDisk{durable:before.clone(),pending:alloc::collections::BTreeMap::new(),
                ops:0,cut,torn};
            let mut editor=OfflineV12::open(disk,128).unwrap();
            let original=editor.fs().bitmap.clone();
            let result=editor.reclaim_unreferenced(1024);
            if result.is_err() {
                assert_eq!(result,Err(FsError::Io));
                assert_eq!(editor.fs().bitmap,original);
                assert!(editor.fs().write_fenced);
            }
            (result,editor.into_device())
        };
        let (ok,complete)=attempt(usize::MAX,false);
        assert_eq!(ok,Ok(1));
        assert!(complete.ops>0 && complete.pending.is_empty());
        for torn in [false,true] {
            for cut in 0..complete.ops {
                let (result,disk)=attempt(cut,torn);
                assert!(result.is_err(),"cut {cut}");
                let mut editor=OfflineV12::open(disk.durable,128).unwrap();
                let observed=editor.verify_integrity(1024).unwrap();
                assert!(observed.unreferenced_blocks<=1);
                let ino=editor.fs().resolve("/original").unwrap();
                assert_eq!(editor.fs().read_file(ino).unwrap(),b"existing content");
                assert_eq!(editor.reclaim_unreferenced(1024).unwrap(),observed.unreferenced_blocks);
                assert_eq!(editor.verify_integrity(1024).unwrap().unreferenced_blocks,0);
            }
        }
    }

    #[test]
    fn v12_reclaim_refuses_missing_live_allocation_without_writes() {
        let (disk,_)=v12_leaked_image();
        let mut fs=Sosofs::mount_format(disk,MAGIC_V12).unwrap();
        // Clear the allocation of the published bitmap itself on disk.
        let b=fs.bitmap_start();
        let index=(b/8) as usize;
        let physical=b+(index/BLOCK_SIZE) as u64;
        let mut block=[0;BLOCK_SIZE];
        fs.dev.read_block(physical,&mut block).unwrap();
        block[index%BLOCK_SIZE]&=!(1u8<<(b%8));
        fs.dev.write_block(physical,&block).unwrap();
        let disk=CrashDisk{durable:fs.into_device(),pending:alloc::collections::BTreeMap::new(),
            ops:0,cut:usize::MAX,torn:false};
        let mut editor=OfflineV12::open(disk,128).unwrap();
        assert_eq!(editor.reclaim_unreferenced(1024),Err(FsError::Corrupt));
        assert_eq!(editor.fs().dev.ops,0);
    }

    #[test]
    fn v12_generation_exhaustion_rejects_mutation_and_publication_without_io() {
        let mut src=image();
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,128,policy).unwrap();
        // Install a valid final-generation superblock in both slots.
        let mut fs=Sosofs::mount_format(dst,MAGIC_V12).unwrap();
        let mut sb=fs.sb;
        sb.generation=u64::MAX.into();
        let mut block=[0;BLOCK_SIZE];
        sb.write_to_block(&mut block);
        for slot in 0..2 { fs.dev.write_block(slot,&block).unwrap(); }
        fs.dev.flush().unwrap();
        let disk=CrashDisk{durable:fs.into_device(),pending:alloc::collections::BTreeMap::new(),
            ops:0,cut:usize::MAX,torn:false};
        let mut fs=Sosofs::mount_format(disk,MAGIC_V12).unwrap();
        let bitmap=fs.bitmap.clone();
        let root=fs.tree_root;
        assert_eq!(fs.create_owned(ROOT_INODE,"exhausted",b"data",0,
            InodePermissions{uid:0,gid:0,mode:0o600},false),Err(FsError::Corrupt));
        fs.dirty=true;
        assert_eq!(fs.commit(),Err(FsError::Corrupt));
        assert_eq!(fs.generation(),u64::MAX);
        assert_eq!(fs.tree_root,root);
        assert_eq!(fs.bitmap,bitmap);
        assert!(!fs.dirty && !fs.write_fenced);
        assert_eq!(fs.dev.ops,0);
        assert_eq!(fs.resolve("/exhausted"),Err(FsError::NotFound));
    }

    #[test]
    fn v12_direct_commit_failure_discards_staged_state_and_fences() {
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let disk = CrashDisk { durable: dst,
            pending: alloc::collections::BTreeMap::new(), ops: 0, cut: 0, torn: false };
        let mut fs = Sosofs::mount_format(disk, MAGIC_V12).unwrap();
        let generation = fs.generation();
        let bitmap = fs.bitmap.clone();
        let root = fs.tree_root;
        fs.dirty = true;
        assert_eq!(fs.commit(), Err(FsError::Io));
        assert_eq!(fs.generation(), generation);
        assert_eq!(fs.bitmap, bitmap);
        assert_eq!(fs.tree_root, root);
        assert!(!fs.dirty);
        assert_eq!(fs.transaction_allocated, 0);
        assert_eq!(fs.commit(), Err(FsError::Io));
    }

    #[test]
    fn v12_io_failure_fences_until_fresh_mount() {
        use crate::permissions::Identity;
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        let disk = CrashDisk { durable: editor.into_device(),
            pending: alloc::collections::BTreeMap::new(), ops: 0, cut: 0, torn: false };
        let mut editor = OfflineV12::open(disk, 128).unwrap();
        assert!(editor.authorized(user, 0o022).create("/failure", b"x", 0, 0o644, false).is_err());
        assert_eq!(editor.fs().commit(), Err(FsError::Io));
        assert!(editor.authorized(user, 0o022).create("/retry", b"x", 0, 0o644, false).is_err());
        let disk = editor.into_device();
        assert!(check_v12(disk.durable, 1024).is_ok());
    }

    #[test]
    fn v12_general_mutations_survive_every_host_write_and_flush_cut() {
        use crate::permissions::{Identity, FileAccess, AuthorizationError};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[200] };
        {
            let mut view = editor.authorized(user, 0o022);
            view.create("/file", b"before", 0, 0o644, false).unwrap();
            view.create("/empty", b"", 0, 0o755, true).unwrap();
        }
        let generation = editor.fs().generation();
        let before = editor.into_device();
        for op in 0..10 {
            let attempt = |disk: CrashDisk| {
                let mut editor = OfflineV12::open(disk, 128).unwrap();
                let result: core::result::Result<(), AuthorizationError> = (|| {
                    let mut view = editor.authorized(user, 0o022);
                    match op {
                        0 => view.create("/new", b"data", 1, 0o644, false),
                        1 => view.unlink_file("/file"),
                        2 => view.create("/newdir", b"", 1, 0o755, true),
                        3 => view.remove_directory("/empty"),
                        4 => view.symlink("/sym", "/file", 1),
                        5 => view.link_file("/file", "/hard"),
                        6 => view.chmod("/file", 0o600),
                        7 => view.change_group("/file", 200),
                        8 => view.open_file("/file", FileAccess::ReadWrite)?.write_at(1, b"XYZ", 1).map(|_| ()),
                        _ => view.open_file("/file", FileAccess::ReadWrite)?.truncate(5000, 1),
                    }
                })();
                (result, editor.into_device())
            };
            let make = |cut, torn| CrashDisk { durable: before.clone(),
                pending: alloc::collections::BTreeMap::new(), ops: 0, cut, torn };
            let (ok, complete) = attempt(make(usize::MAX, false));
            ok.unwrap();
            let final_report = check_v12(complete.durable.clone(), 1024).unwrap();
            assert_eq!(final_report.generation, generation + 1);
            for torn in [false, true] {
                for cut in 0..complete.ops {
                    let (result, disk) = attempt(make(cut, torn));
                    assert!(result.is_err(), "op {op}, cut {cut}");
                    let report = check_v12(disk.durable.clone(), 1024).unwrap();
                    assert!(report.generation == generation || report == final_report, "op {op}, cut {cut}");
                    let mut recovered = OfflineV12::open(disk.durable, 128).unwrap();
                    let committed = report.generation == generation + 1;
                    let mut view = recovered.authorized(user, 0o022);
                    match op {
                        0 => assert_eq!(view.read("/new").ok(), committed.then(|| b"data".to_vec())),
                        1 => assert_eq!(view.read("/file").is_err(), committed),
                        2 => assert_eq!(view.list("/newdir").is_ok(), committed),
                        3 => assert_eq!(view.list("/empty").is_err(), committed),
                        4 => assert_eq!(view.readlink("/sym").ok(), committed.then(|| alloc::string::String::from("/file"))),
                        5 => assert_eq!(view.read("/hard").ok(), committed.then(|| b"before".to_vec())),
                        6 => assert_eq!(view.path_metadata("/file", true).unwrap().2.mode, if committed { 0o600 } else { 0o644 }),
                        7 => assert_eq!(view.path_metadata("/file", true).unwrap().2.gid, if committed { 200 } else { 100 }),
                        8 => assert_eq!(view.read("/file").unwrap(), if committed { b"bXYZre" } else { b"before" }),
                        _ => {
                            let data = view.read("/file").unwrap();
                            assert_eq!(&data[..6], b"before");
                            assert_eq!(data.len(), if committed { 5000 } else { 6 });
                            assert!(data[6..].iter().all(|&b| b == 0));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn v12_rename_replacement_survives_each_write_and_flush_cut() {
        use crate::permissions::Identity;
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        {
            let mut view = editor.authorized(user, 0o022);
            view.create("/source", b"new", 0, 0o644, false).unwrap();
            view.create("/destination", b"old", 0, 0o644, false).unwrap();
            view.link_file("/destination", "/saved").unwrap();
            view.create("/tree", b"", 0, 0o755, true).unwrap();
            view.create("/tree/data", b"subtree", 0, 0o644, false).unwrap();
            view.create("/empty", b"", 0, 0o755, true).unwrap();
        }
        let generation = editor.fs().generation();
        let before = editor.into_device();
        for directory in [false, true] {
            let attempt = |disk: CrashDisk| {
                let mut fs = OfflineV12::open(disk, 128).unwrap();
                let result = if directory {
                    fs.authorized(user, 0o022).rename_directory("/tree", "/empty", 7)
                } else {
                    fs.authorized(user, 0o022).rename_replace_file("/source", "/destination", 7)
                };
                (result, fs.into_device())
            };
            let (ok, complete) = attempt(CrashDisk { durable: before.clone(),
                pending: alloc::collections::BTreeMap::new(), ops: 0, cut: usize::MAX, torn: false });
            ok.unwrap();
            assert!(complete.pending.is_empty());
            assert!(complete.ops > 0);
            let operations = complete.ops;
            for torn in [false, true] {
                for cut in 0..operations {
                    let (result, disk) = attempt(CrashDisk { durable: before.clone(),
                        pending: alloc::collections::BTreeMap::new(), ops: 0, cut, torn });
                    assert!(result.is_err(), "cut {cut}, directory {directory}");
                    assert!(Sosofs::mount(disk.durable.clone()).is_err());
                    let mut fs = OfflineV12::open(disk.durable, 128).unwrap();
                    let observed = fs.fs().generation();
                    assert!(observed == generation || observed == generation + 1);
                    let mut view = fs.authorized(user, 0o022);
                    assert_eq!(view.read("/saved").unwrap(), b"old");
                    if directory {
                        if observed == generation {
                            assert_eq!(view.read("/tree/data").unwrap(), b"subtree");
                            assert!(view.list("/empty").unwrap().is_empty());
                        } else {
                            assert_eq!(view.read("/empty/data").unwrap(), b"subtree");
                            assert!(view.list("/tree").is_err());
                        }
                    } else if observed == generation {
                        assert_eq!(view.read("/source").unwrap(), b"new");
                        assert_eq!(view.read("/destination").unwrap(), b"old");
                    } else {
                        assert!(view.read("/source").is_err());
                        assert_eq!(view.read("/destination").unwrap(), b"new");
                    }
                }
            }
        }
    }

    fn ota_offline_fixture()->OfflineV12<MemBlockDevice> {
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,1024,policy).unwrap();
        let mut editor=OfflineV12::open(dst,1024).unwrap();
        let root=crate::permissions::Identity{uid:0,gid:0,groups:&[]};
        {
            let mut view=editor.authorized(root,0);
            view.create("/bin",&[],0,0o755,true).unwrap();
            view.create("/etc",&[],0,0o755,true).unwrap();
            view.create("/bin/file",b"old",1,0o600,false).unwrap();
            view.create("/bin/aliased",b"alias",1,0o600,false).unwrap();
            view.link_file("/bin/aliased","/bin/second").unwrap();
            view.symlink("/bin/link","/bin/file",1).unwrap();
            view.symlink("/lib","/bin",1).unwrap();
            view.create("/bin/writable",&[],0,0o777,true).unwrap();
            view.create("/etc/soso-release",b"version=1.0.0\n",1,0o600,false).unwrap();
        }
        editor
    }

    const OTA_STAGE:&str="/var/lib/soso-update/0123456789abcdef/etapa";
    fn ota_stage<D:BlockDevice>(editor:&mut OfflineV12<D>,files:&[(&str,&[u8])]) {
        let mut view=editor.authorized(crate::permissions::Identity{uid:0,gid:0,groups:&[]},0);
        for (i,_) in OTA_STAGE.match_indices('/').skip(1).chain([(OTA_STAGE.len(),"")]) {
            view.create(&OTA_STAGE[..i],&[],0,0o700,true).unwrap();
        }
        for (name,data) in files {
            view.create(&alloc::format!("{OTA_STAGE}/{name}"),data,0,0o600,false).unwrap();
        }
    }
    fn ota_publish<D:BlockDevice>(editor:&mut OfflineV12<D>,path:&str,expected:Option<&OfflineFileImage>,
        target:Option<(&str,&[u8],InodePermissions,u64)>)
        ->core::result::Result<(),crate::permissions::AuthorizationError> {
        use crate::permissions::{Identity,OtaFileStat};
        let expected=expected.map(|i|OtaFileStat{size:i.data.len() as u64,permissions:i.permissions,mtime:i.mtime});
        let source=target.map(|t|alloc::format!("{OTA_STAGE}/{}",t.0));
        let mut copied=Vec::new();
        let data=target.map_or(&b""[..],|t|t.1);
        editor.authorized(Identity{uid:0,gid:0,groups:&[]},0o077).ota_publish_file_from(path,expected,
            target.map(|t|(source.as_deref().unwrap(),
                OtaFileStat{size:t.1.len() as u64,permissions:t.2,mtime:t.3})),
            &mut |chunk|match chunk {
                Some(c)=>{copied.extend_from_slice(c);true}
                None=>copied==data,
            })
    }

    /// Bigger than the old 64 MiB whole-image cap and than the device cache.
    #[test]
    fn v12_ota_streams_files_beyond_the_old_image_cap() {
        use crate::permissions::{Identity,OtaFileStat};
        let id=Identity{uid:0,gid:0,groups:&[]};
        let mut src=image_with_blocks(40_000);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,1024,policy).unwrap();
        let mut editor=OfflineV12::open(dst,1024).unwrap();
        let big:Vec<u8>=(0..65*1024*1024u32+123).map(|i|(i^(i>>9)^(i>>17)) as u8).collect();
        ota_stage(&mut editor,&[("big",&big)]);
        {
            let mut view=editor.authorized(id,0);
            view.create("/bin",&[],0,0o755,true).unwrap();
            view.create("/bin/file",b"old",1,0o600,false).unwrap();
        }
        let old=editor.ota_file_image("bin/file",1024).unwrap().unwrap();
        let ino=editor.fs().resolve("/bin/file").unwrap();
        let perms=InodePermissions{uid:0,gid:0,mode:0o755};
        let generation=editor.fs().generation();
        // A copy that differs from what was announced leaves the old file.
        let mut wrong=big.clone();*wrong.last_mut().unwrap()^=1;
        assert!(ota_publish(&mut editor,"bin/file",Some(&old),Some(("big",&wrong,perms,2))).is_err());
        drop(wrong);
        assert_eq!(editor.fs().generation(),generation);
        assert_eq!(editor.ota_file_image("bin/file",1024).unwrap(),Some(old.clone()));
        ota_publish(&mut editor,"bin/file",Some(&old),Some(("big",&big,perms,2))).unwrap();
        assert_eq!(editor.fs().generation(),generation+1);
        let mut editor=OfflineV12::open(editor.into_device(),1024).unwrap();
        assert_eq!(editor.fs().resolve("/bin/file").unwrap(),ino);
        let (mut at,mut largest)=(0,0);
        let stat=editor.authorized(id,0o077).ota_active_file_stream("bin/file",u64::MAX,&mut |c|{
            assert!(big[at..at+c.len()]==*c);at+=c.len();largest=largest.max(c.len());
        }).unwrap();
        assert_eq!(stat,Some(OtaFileStat{size:big.len() as u64,permissions:perms,mtime:2}));
        assert_eq!(at,big.len());
        assert!(largest<=1024*1024);
        assert!(editor.authorized(id,0o077)
            .ota_active_file_stream("bin/file",big.len() as u64-1,&mut |_|{}).is_err());
        assert_eq!(editor.verify_integrity(OFFLINE_LIMIT).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_offline_ota_images_reject_aliases_and_wrong_expected_state() {
        let mut editor=ota_offline_fixture();
        ota_stage(&mut editor,&[("new",b"new")]);
        let original=editor.ota_file_image("bin/file",1024).unwrap().unwrap();
        let target=InodePermissions{uid:42,gid:7,mode:0o751};
        let generation=editor.fs().generation();
        let mut stale=original.clone();
        stale.mtime+=1;
        assert!(ota_publish(&mut editor,"bin/file",Some(&stale),Some(("new",b"new",target,2))).is_err());
        for path in ["bin/aliased","bin/second","bin/link","lib/file","bin/absent/x",
            "bin/writable/x","bin/../etc/soso-release","models/file","var/lib/soso-update/x"] {
            assert!(editor.ota_file_image(path,1024).is_err(),"{path}");
            assert!(ota_publish(&mut editor,path,None,Some(("new",b"new",target,2))).is_err(),"{path}");
        }
        assert!(ota_publish(&mut editor,"bin/file",Some(&original),
            Some(("new",b"new",InodePermissions{mode:0o4755,..target},2))).is_err());
        let release=editor.ota_file_image("etc/soso-release",1024).unwrap().unwrap();
        assert!(ota_publish(&mut editor,"etc/soso-release",Some(&release),None).is_err());
        assert_eq!(editor.fs().generation(),generation);
        assert_eq!(editor.ota_file_image("bin/file",1024).unwrap(),Some(original));
        assert!(editor.ota_file_image("bin/new",1024).unwrap().is_none());
    }

    #[test]
    fn v12_offline_ota_file_images_are_atomic_at_every_write_and_flush() {
        let mut editor=ota_offline_fixture();
        ota_stage(&mut editor,&[("created",b"created"),("replaced",b"replaced"),("old",b"old")]);
        let old=editor.ota_file_image("bin/file",1024).unwrap().unwrap();
        let original_ino=editor.fs().resolve("/bin/file").unwrap();
        let generation=editor.fs().generation();
        let before=editor.into_device();
        let perms=InodePermissions{uid:42,gid:7,mode:0o751};
        for op in 0..4 {
            let (path,expected,target)=match op {
                0=>("bin/new",None,Some(("created",&b"created"[..],perms,2))),
                1=>("bin/file",Some(&old),Some(("replaced",&b"replaced"[..],perms,3))),
                2=>("bin/file",Some(&old),None),
                _=>("bin/file",Some(&old),Some(("old",old.data.as_slice(),perms,4))),
            };
            let attempt=|disk:CrashDisk| {
                let mut editor=OfflineV12::open(disk,1024).unwrap();
                let result=ota_publish(&mut editor,path,expected,target);
                (result,editor.into_device())
            };
            let make=|cut,torn|CrashDisk{durable:before.clone(),pending:alloc::collections::BTreeMap::new(),
                ops:0,cut,torn};
            let (ok,complete)=attempt(make(usize::MAX,false));
            ok.unwrap();
            let final_report=check_v12(complete.durable.clone(),1024).unwrap();
            assert_eq!(final_report.generation,generation+1);
            let final_image=target.map(|(_,data,permissions,mtime)|OfflineFileImage{data:data.to_vec(),permissions,mtime});
            for torn in [false,true] {
                for cut in 0..complete.ops {
                    let (result,disk)=attempt(make(cut,torn));
                    assert!(result.is_err(),"op {op}, cut {cut}");
                    let report=check_v12(disk.durable.clone(),1024).unwrap();
                    assert!(report.generation==generation || report==final_report,"op {op}, cut {cut}");
                    let mut recovered=OfflineV12::open(disk.durable,1024).unwrap();
                    let committed=report.generation==generation+1;
                    let want=if committed {final_image.as_ref()} else {expected};
                    assert_eq!(recovered.ota_file_image(path,1024).unwrap().as_ref(),want,
                        "op {op}, cut {cut}, torn {torn}");
                    if path=="bin/file" && want.is_some() {
                        assert_eq!(recovered.fs().resolve("/bin/file").unwrap(),original_ino);
                    }
                }
            }
        }
    }

    #[test]
    fn v12_native_ota_metadata_applicator_on_real_offline_cow() {
        use alloc::collections::BTreeMap;
        use soso_update_core::txn::{self,TxnId,TxnState,bootrec::{BootRecord,Decision},
            journal::{Journal,Entrada,Accion,Contenido,Medidor,Progreso},punto::Punto,
            history::{self,HistoryError},metadata::{NativeMetadata,FileMetadata},
            native_apply::{self,Direction,FileImage}};
        use crate::permissions::{Identity,OtaFileStat};

        // Test-only adapter: no kernel, physical device, or CLI authority.
        struct Store<'a> {
            editor:&'a mut OfflineV12<MemBlockDevice>,
            fenced:bool,
        }
        impl history::Reader for Store<'_> {
            fn directories(&mut self)->core::result::Result<Vec<alloc::string::String>,HistoryError> {
                self.editor.authorized(Identity{uid:0,gid:0,groups:&[]},0o077)
                    .ota_history_list().map_err(|_|HistoryError::Io)
            }
            fn read(&mut self,path:&str,max:usize)->core::result::Result<Option<Vec<u8>>,HistoryError> {
                self.editor.authorized(Identity{uid:0,gid:0,groups:&[]},0o077)
                    .ota_history_read(path,max).map_err(|_|HistoryError::Io)
            }
            fn measure(&mut self,path:&str,max:u64)->core::result::Result<Option<Contenido>,HistoryError> {
                let mut m=Medidor::default();
                let found=self.editor.authorized(Identity{uid:0,gid:0,groups:&[]},0o077)
                    .ota_history_stream(path,max,&mut |c|m.tramo(c)).map_err(|_|HistoryError::Io)?;
                Ok(found.then(||m.fin()))
            }
        }
        impl native_apply::Store for Store<'_> {
            fn active(&mut self,path:&str,max:usize)->core::result::Result<Option<Vec<u8>>,()> {
                self.editor.authorized(Identity{uid:0,gid:0,groups:&[]},0o077)
                    .ota_active_read(path,max).map_err(|_|())
            }
            fn replace_existing(&mut self,_:&str,_:&[u8])->core::result::Result<(),()> {Err(())}
            fn save_copy(&mut self,path:&str,data:&[u8])->core::result::Result<(),()> {
                if self.fenced {return Err(());}
                self.editor.authorized(Identity{uid:0,gid:0,groups:&[]},0o077)
                    .ota_save_journal_copy(path,data,0).map_err(|_|())
            }
            fn fence_uncertain(&mut self) {self.fenced=true;}
            fn active_image(&mut self,path:&str,max:u64)->core::result::Result<Option<FileImage>,()> {
                if !soso_update_core::es_administrada(path) && path!="etc/soso-release" {return Err(());}
                let mut m=Medidor::default();
                let stat=self.editor.authorized(Identity{uid:0,gid:0,groups:&[]},0o077)
                    .ota_active_file_stream(path,max,&mut |c|m.tramo(c)).map_err(|_|())?;
                Ok(stat.map(|s|FileImage{content:m.fin(),metadata:FileMetadata{uid:s.permissions.uid,
                    gid:s.permissions.gid,mode:s.permissions.mode,mtime:s.mtime}}))
            }
            fn publish_image(&mut self,path:&str,expected:Option<&FileImage>,
                target:Option<(&str,&FileImage)>)->core::result::Result<(),()> {
                if self.fenced || self.active_image(path,u64::MAX)?.as_ref()!=expected {return Err(());}
                let stat=|i:&FileImage|OtaFileStat{size:i.content.size,permissions:InodePermissions{
                    uid:i.metadata.uid,gid:i.metadata.gid,mode:i.metadata.mode},mtime:i.metadata.mtime};
                let mut m=Some(Medidor::default());
                self.editor.authorized(Identity{uid:0,gid:0,groups:&[]},0o077).ota_publish_file_from(path,
                    expected.map(stat),target.map(|(from,i)|(from,stat(i))),&mut |c|match c {
                        Some(c)=>m.as_mut().is_some_and(|m|{m.tramo(c);true}),
                        None=>m.take().map(|m|m.fin()).as_ref()==target.map(|(_,i)|&i.content),
                    }).map_err(|_|())
            }
        }
        let content=|bytes:&[u8]|Contenido{size:bytes.len() as u64,hash:soso_update_core::hex_sha256(bytes)};
        let mut editor=ota_offline_fixture();
        let id=TxnId::from_manifest(b"a2 offline cow fixture");
        let base=alloc::format!("{}/{}",history::BASE,id.dir());
        let old_kernel=content(b"old kernel");
        let new_kernel=content(b"new kernel");
        let mut j=Journal::nuevo(id,"1.1.0","1.0.0");
        j.estado=TxnState::Armado;j.seq=1;
        j.kernel_anterior=Some(old_kernel.clone());j.kernel_nuevo=Some(new_kernel.clone());
        let old_m=FileMetadata{uid:0,gid:0,mode:0o600,mtime:1};
        let new_m=FileMetadata{uid:42,gid:7,mode:0o751,mtime:2};
        let release_m=FileMetadata{mtime:2,..old_m};
        let mut before=BTreeMap::new();
        let mut after=BTreeMap::new();
        {
            let mut view=editor.authorized(Identity{uid:0,gid:0,groups:&[]},0o077);
            view.create("/bin/remove",b"remove",1,0o600,false).unwrap();
            for dir in ["/var","/var/lib",history::BASE] {
                view.create(dir,&[],0,0o700,true).unwrap();
            }
            for suffix in ["","/etapa","/respaldo","/etapa/bin","/etapa/etc",
                "/respaldo/bin","/respaldo/etc"] {
                view.create(&alloc::format!("{base}{suffix}"),&[],0,0o700,true).unwrap();
            }
            let entries=[
                ("bin/file",Accion::Reemplazar,Some((&b"old"[..],old_m)),Some((&b"new"[..],new_m))),
                ("bin/add",Accion::Crear,None,Some((&b"add"[..],new_m))),
                ("bin/remove",Accion::Borrar,Some((&b"remove"[..],old_m)),None),
                ("etc/soso-release",Accion::Reemplazar,
                    Some((&b"version=1.0.0\n"[..],old_m)),Some((&b"version=1.1.0\n"[..],release_m))),
            ];
            for (path,accion,old,new) in entries {
                for (side,image,map) in [("respaldo",old,&mut before),("etapa",new,&mut after)] {
                    if let Some((data,metadata))=image {
                        view.create(&alloc::format!("{base}/{side}/{path}"),data,0,0o600,false).unwrap();
                        map.insert(path.into(),metadata);
                    }
                }
                j.entradas.push(Entrada{path:path.into(),accion,progreso:Progreso::Respaldado,
                    respaldo:old.map(|(data,_)|content(data)),nuevo:new.map(|(data,_)|content(data))});
            }
            let mut point_entries=j.entradas.clone();
            for e in &mut point_entries {e.nuevo=None;}
            let point=Punto::nuevo(id,"1.0.0","fixture","esp",old_kernel.clone(),point_entries);
            view.create(&alloc::format!("{base}/punto.rec"),&point.format(),0,0o600,false).unwrap();
            view.ota_save_journal_copy(&alloc::format!("{base}/diario.1"),&j.format(),0).unwrap();
        }
        let meta=NativeMetadata::new(&j,before,after).unwrap();
        editor.authorized(Identity{uid:0,gid:0,groups:&[]},0o077)
            .create(&alloc::format!("{base}/metadata.native.rec"),&meta.format(&j).unwrap(),0,0o600,false).unwrap();
        let mut rec=BootRecord::nuevo(Decision::Armado,id,"1.1.0","1.0.0",1).con_punto(id);
        let original=editor.ota_file_image("bin/file",1024).unwrap().unwrap();
        let removed=editor.ota_file_image("bin/remove",1024).unwrap().unwrap();
        let ino=editor.fs().resolve("/bin/file").unwrap();
        for direction in [Direction::Apply,Direction::Revert] {
            if direction==Direction::Revert {rec.decision=Decision::Revertir;rec.seq+=1;}
            let active_kernel=if direction==Direction::Apply {&new_kernel} else {&old_kernel};
            {
                let mut store=Store{editor:&mut editor,fenced:false};
                let result=native_apply::run_with_metadata(&mut store,&rec,"esp",
                    active_kernel,&old_kernel,direction,&meta).unwrap();
                assert_eq!(result.estado,if direction==Direction::Apply {TxnState::Probando} else {TxnState::Revertido});
                assert!(!store.fenced);
            }
            editor=OfflineV12::open(editor.into_device(),1024).unwrap();
            assert_eq!(editor.fs().resolve("/bin/file").unwrap(),ino);
            let report=editor.verify_integrity(1024).unwrap();
            assert_eq!(report.unreferenced_blocks,0);
            let file=editor.ota_file_image("bin/file",1024).unwrap().unwrap();
            if direction==Direction::Apply {
                assert_eq!(file.data,b"new");
                assert_eq!(file.permissions,InodePermissions{uid:42,gid:7,mode:0o751});
                assert_eq!(file.mtime,2);
                assert!(editor.ota_file_image("bin/remove",1024).unwrap().is_none());
                assert_eq!(editor.ota_file_image("bin/add",1024).unwrap().unwrap().data,b"add");
            } else {
                assert_eq!(file,original);
                assert_eq!(editor.ota_file_image("bin/remove",1024).unwrap(),Some(removed.clone()));
                assert!(editor.ota_file_image("bin/add",1024).unwrap().is_none());
            }
        }
    }

    #[test]
    fn v12_atomic_regular_upsert_preserves_metadata_and_rejects_aliases() {
        use crate::permissions::{Identity, AuthorizationError};
        let mut src=image();
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,128,policy).unwrap();
        let mut editor=OfflineV12::open(dst,128).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let user=Identity{uid:1000,gid:100,groups:&[]};
        let mut view=editor.authorized(user,0o022);
        view.replace_or_create_regular("/ota",b"old",1,0o640).unwrap();
        let (ino,_,perms)=view.path_metadata("/ota",false).unwrap();
        view.replace_or_create_regular("/ota",b"new",2,0o755).unwrap();
        let (after,st,actual)=view.path_metadata("/ota",false).unwrap();
        assert_eq!(after,ino);
        assert_eq!(actual,perms);
        assert_eq!(actual,InodePermissions{uid:1000,gid:100,mode:0o640});
        assert_eq!(st.mtime.get(),2);
        view.symlink("/sym","/ota",0).unwrap();
        assert_eq!(view.replace_or_create_regular("/sym",b"bad",3,0o600),Err(AuthorizationError::Denied));
        // The base image already has /alias.
        view.link_file("/ota","/ota-alias").unwrap();
        assert_eq!(view.replace_or_create_regular("/ota",b"bad",3,0o600),Err(AuthorizationError::Denied));
        assert_eq!(view.read("/ota-alias").unwrap(),b"new");
        drop(view);
        let mut editor=OfflineV12::open(editor.into_device(),128).unwrap();
        let mut view=editor.authorized(user,0o022);
        assert_eq!(view.read("/ota").unwrap(),b"new");
        assert_eq!(view.path_metadata("/ota",false).unwrap().2,perms);
    }

    #[test]
    fn v12_directory_removal_and_atomic_file_replacement() {
        use crate::permissions::{Identity, AuthorizationError};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        let other = Identity { uid: 2000, gid: 200, groups: &[] };
        {
            let mut view = editor.authorized(user, 0o022);
            view.create("/empty", b"", 0, 0o755, true).unwrap();
            view.create("/nonempty", b"", 0, 0o755, true).unwrap();
            view.create("/nonempty/child", b"child", 0, 0o644, false).unwrap();
            view.symlink("/dirlink", "/empty", 0).unwrap();
            view.create("/source", b"new", 0, 0o644, false).unwrap();
            view.link_file("/source", "/same").unwrap();
            view.create("/destination", b"old", 0, 0o644, false).unwrap();
            view.link_file("/destination", "/saved").unwrap();
        }
        {
            let mut view = editor.authorized(other, 0o022);
            view.create("/foreign", b"foreign", 0, 0o644, false).unwrap();
            assert_eq!(view.remove_directory("/empty"), Err(AuthorizationError::Denied));
            assert_eq!(view.rename_replace_file("/foreign", "/destination", 1), Err(AuthorizationError::Denied));
        }
        let generation = editor.fs().generation();
        {
            let mut view = editor.authorized(user, 0o022);
            assert_eq!(view.remove_directory("/dirlink"), Err(AuthorizationError::Denied));
            assert_eq!(view.remove_directory("/nonempty"), Err(AuthorizationError::Filesystem(FsError::DirNotEmpty)));
            assert_eq!(view.remove_directory("/"), Err(AuthorizationError::InvalidPath));
            assert_eq!(view.rename_replace_file("/source", "/foreign", 1), Err(AuthorizationError::Denied));
            assert_eq!(view.rename_replace_file("/source", "/empty", 1), Err(AuthorizationError::Denied));
            view.rename_replace_file("/source", "/same", 1).unwrap();
        }
        assert_eq!(editor.fs().generation(), generation);
        let source = editor.fs().resolve("/source").unwrap();
        let old = editor.fs().resolve("/destination").unwrap();
        let before = editor.fs().generation();
        editor.authorized(user, 0o022).rename_replace_file("/source", "/destination", 2).unwrap();
        assert_eq!(editor.fs().generation(), before + 1);
        assert_eq!(editor.fs().resolve("/destination").unwrap(), source);
        assert_eq!(editor.fs().resolve("/saved").unwrap(), old);
        assert_eq!(editor.fs().stat_inode(old).unwrap().nlink(), 1);
        assert_eq!(editor.fs().inode_permissions(source).unwrap().uid, 1000);
        {
            let mut view = editor.authorized(user, 0o022);
            view.remove_directory("/empty").unwrap();
            view.unlink_file("/nonempty/child").unwrap();
            view.remove_directory("/nonempty").unwrap();
            view.rename_replace_file("/dirlink", "/same", 3).unwrap();
        }
        let mut editor = OfflineV12::open(editor.into_device(), 128).unwrap();
        let mut view = editor.authorized(user, 0o022);
        assert_eq!(view.read("/destination").unwrap(), b"new");
        assert_eq!(view.read("/saved").unwrap(), b"old");
        assert_eq!(view.read("/foreign").unwrap(), b"foreign");
        assert_eq!(view.readlink("/same").unwrap(), "/empty");
        for path in ["/source", "/empty", "/nonempty", "/dirlink"] {
            assert!(matches!(view.path_metadata(path, false), Err(AuthorizationError::Filesystem(FsError::NotFound))));
        }
    }

    #[test]
    fn v12_authorized_operations_enforce_identity_and_atomic_creation() {
        use crate::permissions::{Identity, AuthorizationError};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        let ino = editor.fs().resolve("/original").unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        editor.set_permissions(ino, InodePermissions { uid: 1000, gid: 100, mode: 0o640 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        let other = Identity { uid: 2000, gid: 200, groups: &[100] };
        {
            let mut view = editor.authorized(other, 0o027);
            assert_eq!(view.read("/alias").unwrap(), b"existing content");
            assert_eq!(view.replace("/alias", b"no", 0), Err(AuthorizationError::Denied));
            assert_eq!(view.unlink_file("/original"), Err(AuthorizationError::Denied));
            assert_eq!(view.chmod("/original", 0o777), Err(AuthorizationError::Denied));
            assert_eq!(view.read("/symbolic").unwrap(), b"existing content");
            view.create("/mine", b"mine", 0, 0o666, false).unwrap();
        }
        let mine = editor.fs().resolve("/mine").unwrap();
        assert_eq!(editor.fs().inode_permissions(mine).unwrap(),
            InodePermissions { uid: 2000, gid: 200, mode: 0o640 });
        {
            let mut view = editor.authorized(user, 0o077);
            view.replace("/original", b"changed", 0).unwrap();
            assert_eq!(view.read("/alias").unwrap(), b"changed");
            assert_eq!(view.read("/mine"), Err(AuthorizationError::Denied));
            assert_eq!(view.read("/../mine"), Err(AuthorizationError::InvalidPath));
            view.rename_file("/original", "/renamed", 0).unwrap();
            view.chmod("/renamed", 0o600).unwrap();
            view.create("/private", b"", 0, 0o777, true).unwrap();
            view.create("/private/secret", b"secret", 0, 0o666, false).unwrap();
        }
        {
            let mut view = editor.authorized(other, 0o027);
            assert_eq!(view.read("/alias"), Err(AuthorizationError::Denied));
            assert_eq!(view.read("/private/secret"), Err(AuthorizationError::Denied));
        }
        let mut editor = OfflineV12::open(editor.into_device(), 128).unwrap();
        assert_eq!(editor.authorized(user, 0o077).read("/renamed").unwrap(), b"changed");
    }

    #[test]
    fn restricted_v12_uses_authenticated_identity_and_inspection_is_read_only() {
        use crate::permissions::{Identity, AuthorizationError};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        let ino = editor.fs().resolve("/original").unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o755 }).unwrap();
        editor.set_permissions(ino, InodePermissions { uid: 1000, gid: 100, mode: 0o700 }).unwrap();
        let mut dst = editor.into_device();
        let before = dst.data().to_vec();
        let owner = Identity { uid: 1000, gid: 100, groups: &[] };
        let root = Identity { uid: 0, gid: 0, groups: &[] };
        {
            let mut view = InspectionV12::open(&mut dst, 128).unwrap();
            assert!(view.executable(owner, "/original").is_ok());
            assert_eq!(view.read(root, "/original"), Err(AuthorizationError::Denied));
            assert_eq!(view.read(owner, "/original").unwrap(), b"existing content");
            assert_eq!(view.read_prefix(owner, "/original", 4).unwrap(), b"exis");
            // Eight ML-DSA-65 keys and one byte more, as the SSH server asks.
            assert!(view.read_prefix(owner, "/original", 8 * 1952 + 1).is_ok());
            assert!(view.read_prefix(owner, "/original", 16 * 1024 + 1).is_err());
        }
        assert_eq!(dst.data(), before.as_slice());
        let mut restricted = RestrictedV12::open(dst, 128).unwrap();
        assert_eq!(restricted.authorized(root, 0o077).replace("/alias", b"no", 0), Err(AuthorizationError::Denied));
        restricted.authorized(owner, 0o077).replace("/alias", b"yes", 0).unwrap();
        assert_eq!(restricted.authorized(owner, 0o077).read("/original").unwrap(), b"yes");
    }

    #[test]
    fn v12_symlinks_require_target_and_every_directory_permission() {
        use crate::permissions::{Identity, AuthorizationError};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o755 }).unwrap();
        let dir = editor.fs().mkdir(ROOT_INODE, "private", 0).unwrap();
        let ino = editor.fs().create_file(dir, "secret", b"secret", 0).unwrap();
        editor.set_permissions(dir, InodePermissions { uid: 1000, gid: 100, mode: 0o700 }).unwrap();
        editor.set_permissions(ino, InodePermissions { uid: 1000, gid: 100, mode: 0o600 }).unwrap();
        for (name, target) in [("absolute", "/private/secret"), ("relative", "private/secret"),
            ("loop-a", "loop-b"), ("loop-b", "loop-a"), ("escape", "../private/secret"),
            ("trailing", "private/secret/"), ("dot-bypass", "private/../symbolic")] {
            editor.fs().symlink(ROOT_INODE, name, target, 0).unwrap();
        }
        editor.fs().symlink(dir, "parent", "../original", 0).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        let other = Identity { uid: 2000, gid: 200, groups: &[] };
        {
            let mut view = editor.authorized(other, 0o077);
            for path in ["/absolute", "/relative", "/private/parent", "/dot-bypass"] {
                assert_eq!(view.read(path), Err(AuthorizationError::Denied));
            }
        }
        {
            let mut view = editor.authorized(user, 0o077);
            assert_eq!(view.read("/absolute").unwrap(), b"secret");
            assert_eq!(view.read("/relative").unwrap(), b"secret");
            view.replace("/relative", b"updated", 0).unwrap();
            assert_eq!(view.read("/private/secret").unwrap(), b"updated");
            assert_eq!(view.read("/loop-a"), Err(AuthorizationError::Filesystem(FsError::SymlinkLoop)));
            assert_eq!(view.read("/escape"), Err(AuthorizationError::InvalidPath));
            assert_eq!(view.read("/trailing"), Err(AuthorizationError::Denied));
        }
        assert_eq!(editor.fs().read_file(ino).unwrap(), b"updated");
    }

    #[test]
    fn v12_link_creation_and_removal_preserve_ownership_and_sticky_rules() {
        use crate::permissions::{Identity, AuthorizationError};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let ino = editor.fs().resolve("/original").unwrap();
        editor.set_permissions(ino, InodePermissions { uid: 1000, gid: 100, mode: 0o644 }).unwrap();
        let owner = Identity { uid: 1000, gid: 100, groups: &[] };
        let other = Identity { uid: 2000, gid: 200, groups: &[] };
        {
            let mut view = editor.authorized(other, 0o077);
            assert_eq!(view.link_file("/original", "/foreign"), Err(AuthorizationError::Denied));
            assert_eq!(view.link_file("/", "/dirlink"), Err(AuthorizationError::Denied));
            view.symlink("/mine", "/original", 0).unwrap();
            assert_eq!(view.readlink("/mine").unwrap(), "/original");
            assert_eq!(view.read("/mine").unwrap(), b"existing content");
            assert_eq!(view.replace("/mine", b"no", 0), Err(AuthorizationError::Denied));
        }
        let link = editor.fs().lookup(ROOT_INODE, "mine").unwrap();
        assert_eq!(editor.fs().inode_permissions(link).unwrap().uid, 2000);
        {
            let mut view = editor.authorized(owner, 0o077);
            assert_eq!(view.unlink_file("/mine"), Err(AuthorizationError::Denied));
            view.link_file("/original", "/owned").unwrap();
            assert!(view.link_file("/original", "/mine").is_err());
        }
        assert_eq!(editor.fs().lookup(ROOT_INODE, "owned").unwrap(), ino);
        assert_eq!(editor.fs().stat_inode(ino).unwrap().nlink(), 3);
        {
            let mut view = editor.authorized(other, 0o077);
            view.rename_file("/mine", "/moved", 0).unwrap();
            view.unlink_file("/moved").unwrap();
            assert_eq!(view.read("/original").unwrap(), b"existing content");
        }
        let mut editor = OfflineV12::open(editor.into_device(), 128).unwrap();
        assert_eq!(editor.fs().inode_permissions(ino).unwrap().uid, 1000);
        assert_eq!(editor.fs().stat_inode(ino).unwrap().nlink(), 3);
    }

    #[test]
    fn v12_open_handles_limit_operations_and_executable_pages() {
        use crate::permissions::{Identity, FileAccess, AuthorizationError};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        let ino = editor.fs().resolve("/original").unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o755 }).unwrap();
        editor.set_permissions(ino, InodePermissions { uid: 1000, gid: 100, mode: 0o750 }).unwrap();
        let owner = Identity { uid: 1000, gid: 100, groups: &[] };
        let group = Identity { uid: 2000, gid: 200, groups: &[100] };
        let mut page = [0xff; 4096];
        {
            let mut view = editor.authorized(group, 0o077);
            assert!(matches!(view.open_file("/alias", FileAccess::Write), Err(AuthorizationError::Denied)));
            assert!(matches!(view.open_file("/", FileAccess::Read), Err(AuthorizationError::Denied)));
            let mut file = view.open_file("/symbolic", FileAccess::Read).unwrap();
            assert_eq!(file.read_at(9, &mut page).unwrap(), 7);
            assert_eq!(&page[..7], b"content");
            assert_eq!(file.read_at(usize::MAX, &mut page).unwrap(), 0);
            assert_eq!(file.append(b"no", 0), Err(AuthorizationError::Denied));
            assert_eq!(file.truncate(0, 0), Err(AuthorizationError::Denied));
            assert_eq!(file.executable_page(0, &mut page), Err(AuthorizationError::Denied));
        }
        {
            let mut view = editor.authorized(group, 0o077);
            let mut file = view.open_file("/alias", FileAccess::Execute).unwrap();
            assert_eq!(file.executable_page(0, &mut page).unwrap(), 16);
            assert_eq!(&page[..16], b"existing content");
            assert!(page[16..].iter().all(|&b| b == 0));
            assert_eq!(file.append(b"no", 0), Err(AuthorizationError::Denied));
        }
        {
            let mut view = editor.authorized(owner, 0o077);
            let mut file = view.open_file("/original", FileAccess::Write).unwrap();
            assert_eq!(file.read_at(0, &mut page), Err(AuthorizationError::Denied));
            file.append(b"!", 0).unwrap();
            file.truncate(8, 0).unwrap();
            file.truncate(9, 0).unwrap();
            file.truncate(8, 0).unwrap();
        }
        {
            let mut view = editor.authorized(owner, 0o077);
            view.chmod("/original", 0o600).unwrap();
        }
        {
            let mut view = editor.authorized(group, 0o077);
            assert!(matches!(view.open_file("/alias", FileAccess::Read), Err(AuthorizationError::Denied)));
            assert!(matches!(view.open_file("/alias", FileAccess::Execute), Err(AuthorizationError::Denied)));
        }
        let mut editor = OfflineV12::open(editor.into_device(), 128).unwrap();
        assert_eq!(editor.authorized(owner, 0o077).read("/original").unwrap(), b"existing");
    }

    #[test]
    fn v12_exclusive_descriptor_creation_is_owned_and_never_replaces() {
        use crate::permissions::{Identity, DescriptorOwner, FileAccess, AuthorizationError};
        let mut src = image();
        let original = src.data().to_vec();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        editor.fs().symlink(ROOT_INODE, "dangling", "absent", 0).unwrap();
        let mut fs = RestrictedV12::open(editor.into_device(), 128).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        let other = Identity { uid: 2000, gid: 200, groups: &[] };
        let owner = DescriptorOwner { process: 7, epoch: 1, namespace: 0 };
        let foreign = DescriptorOwner { process: 8, ..owner };
        let confined = DescriptorOwner { namespace: 1, ..owner };
        assert_eq!(fs.create_exclusive_descriptor(confined, user, "/denied", 0o666, 0o077, 0),
            Err(AuthorizationError::Denied));
        assert_eq!(fs.create_exclusive_descriptor(owner, user, "/denied", 0o400, 0o077, 0),
            Err(AuthorizationError::Denied));
        for path in ["/original", "/alias", "/symbolic", "/dangling"] {
            assert_eq!(fs.create_exclusive_descriptor(owner, user, path, 0o666, 0o077, 0),
                Err(AuthorizationError::Filesystem(FsError::Exists)));
        }
        let fd = fs.create_exclusive_descriptor(owner, user, "/created", 0o666, 0o077, 123).unwrap();
        assert_eq!(fs.create_exclusive_descriptor(foreign, other, "/created", 0o666, 0o077, 0),
            Err(AuthorizationError::Filesystem(FsError::Exists)));
        assert!(matches!(fs.descriptor(foreign, fd, other), Err(AuthorizationError::Denied)));
        assert_eq!(fs.authorized(other, 0o077).read("/created"), Err(AuthorizationError::Denied));
        fs.descriptor(owner, fd, user).unwrap().append(b"persist", 124).unwrap();
        assert_eq!(fs.descriptor(owner, fd, user).unwrap().read_at(0, &mut [0; 7]), Err(AuthorizationError::Denied));
        fs.close_descriptor(owner, fd, user).unwrap();
        fs.set_registry_limits(crate::permissions::RegistryLimits{descriptors:Some(320),namespaces:None});
        let mut ids = alloc::vec::Vec::new();
        for _ in 0..320 {
            ids.push(fs.open_descriptor(owner, user, "/created", FileAccess::Read).unwrap());
        }
        assert_eq!(fs.create_exclusive_descriptor(owner, user, "/no-slot", 0o666, 0o077, 0),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        assert!(matches!(fs.authorized(user, 0o077).path_metadata("/no-slot", false),
            Err(AuthorizationError::Filesystem(FsError::NotFound))));
        for id in ids { fs.close_descriptor(owner, id, user).unwrap(); }
        let RestrictedV12(inner, _) = fs;
        let mut fs = RestrictedV12::open(inner.into_device(), 128).unwrap();
        let (_, st, perms) = fs.authorized(user, 0o077).path_metadata("/created", true).unwrap();
        assert_eq!(perms, InodePermissions { uid: 1000, gid: 100, mode: 0o600 });
        assert_eq!(st.mtime.get(), 124);
        assert_eq!(fs.authorized(user, 0o077).read("/created").unwrap(), b"persist");
        assert_eq!(src.data(), original.as_slice());
    }

    #[test]
    fn v12_large_positioned_writes_and_zero_extension_preserve_data() {
        use crate::permissions::{Identity, FileAccess, AuthorizationError};
        let mut src = image_with_blocks(2048);
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 2048, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 2048).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        let mut expected = (0..(2 * 1024 * 1024 + 19)).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        let mut view = editor.authorized(user, 0o022);
        view.create("/large", &expected, 0, 0o644, false).unwrap();
        view.link_file("/large", "/large-alias").unwrap();
        {
            let mut file = view.open_file("/large", FileAccess::ReadWrite).unwrap();
            let boundary = EXTENT_MAX_BLOCKS as usize * BLOCK_SIZE;
            for offset in [0, boundary - 7, 1024 * 1024 + 3, expected.len() - 3] {
                let payload = b"positioned-data!";
                let end = offset + payload.len();
                expected.resize(expected.len().max(end), 0);
                expected[offset..end].copy_from_slice(payload);
                assert_eq!(file.write_at(offset, payload, 1).unwrap(), payload.len());
            }
            let payload=alloc::vec![0x4bu8;300*1024+3];
            let offset=boundary-7;
            assert_eq!(file.write_at(offset,&payload,1).unwrap(),payload.len());
            expected[offset..offset+payload.len()].copy_from_slice(&payload);
            assert_eq!(file.write_at(expected.len() + 1, b"x", 1), Err(AuthorizationError::InvalidPath));
            let new_size = expected.len() + 5003;
            file.truncate(new_size as u64, 2).unwrap();
            expected.resize(new_size, 0);
            let extended=new_size+1024*1024+1;
            file.truncate(extended as u64,3).unwrap();
            expected.resize(extended,0);
            let mut last=[9u8;8];
            assert_eq!(file.read_at(extended-8,&mut last).unwrap(),8);
            assert_eq!(last,[0;8]);
            let shorter = boundary + 123;
            file.truncate(shorter as u64, 4).unwrap();
            expected.truncate(shorter);
            file.truncate((shorter + 8193) as u64, 5).unwrap();
            expected.resize(shorter + 8193, 0);
        }
        assert_eq!(view.read("/large-alias").unwrap(), expected);
        drop(view);
        let mut editor = OfflineV12::open(editor.into_device(), 2048).unwrap();
        let mut view = editor.authorized(user, 0o022);
        assert_eq!(view.read("/large").unwrap(), expected);
        let (_, st, perms) = view.path_metadata("/large-alias", true).unwrap();
        assert_eq!(st.nlink(), 2);
        assert_eq!(perms.uid, 1000);
        assert_eq!(st.mtime.get(), 5);
    }

    #[test]
    fn v12_enospc_rolls_back_and_reuses_space_after_remount() {
        use crate::permissions::{Identity, FileAccess, AuthorizationError};
        let mut src = image_with_blocks(512);
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 512, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 512).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        let chunk = alloc::vec![0x5a; 8 * BLOCK_SIZE];
        let mut names = Vec::new();
        editor.authorized(user, 0o022).create("/anchor", b"keep", 0, 0o600, false).unwrap();
        for i in 0..512 {
            let name = alloc::format!("/fill{i}");
            let generation = editor.fs().generation();
            match editor.authorized(user, 0o022).create(&name, &chunk, 0, 0o600, false) {
                Ok(_) => names.push(name),
                Err(AuthorizationError::Filesystem(FsError::NoSpace)) => {
                    assert_eq!(editor.fs().generation(), generation);
                    assert!(editor.authorized(user, 0o022).path_metadata(&name, false).is_err());
                    break;
                }
                Err(e) => panic!("unexpected allocation failure: {e:?}"),
            }
        }
        assert!(!names.is_empty() && names.len() < 512);
        let generation = editor.fs().generation();
        let mut editor = OfflineV12::open(editor.into_device(), 512).unwrap();
        assert_eq!(editor.fs().generation(), generation);
        assert_eq!(editor.authorized(user, 0o022).read("/anchor").unwrap(), b"keep");
        for name in &names {
            assert_eq!(editor.authorized(user, 0o022).read(name).unwrap(), chunk);
        }
        // Free alternating allocations, then exercise the dense writer
        // using the resulting fragmented free space.
        for name in names.iter().step_by(2) {
            editor.authorized(user, 0o022).unlink_file(name).unwrap();
        }
        {
            let mut view = editor.authorized(user, 0o022);
            let mut fd = view.open_file("/anchor", FileAccess::ReadWrite).unwrap();
            fd.truncate((16 * BLOCK_SIZE + 17) as u64, 1).unwrap();
            fd.write_at(BLOCK_SIZE - 2, b"cross", 2).unwrap();
            fd.truncate((9 * BLOCK_SIZE + 11) as u64, 3).unwrap();
        }
        let mut expected = alloc::vec![0; 9 * BLOCK_SIZE + 11];
        expected[..4].copy_from_slice(b"keep");
        expected[BLOCK_SIZE - 2..BLOCK_SIZE + 3].copy_from_slice(b"cross");
        let mut fs = RestrictedV12::open(editor.into_device(), 512).unwrap();
        assert_eq!(fs.authorized(user, 0o022).read("/anchor").unwrap(), expected);
        for name in names.iter().skip(1).step_by(2) {
            assert_eq!(fs.authorized(user, 0o022).read(name).unwrap(), chunk);
        }
        assert_eq!(fs.verify_integrity(4096).unwrap().unreferenced_blocks, 0);
    }

    #[test]
    fn v12_repeated_append_reclaims_old_extents() {
        use crate::permissions::{Identity, FileAccess};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        editor.authorized(user, 0o022).create("/log", b"x", 0, 0o644, false).unwrap();
        let free = editor.fs().free_blocks();
        {
            let mut view = editor.authorized(user, 0o022);
            let mut file = view.open_file("/log", FileAccess::Write).unwrap();
            for _ in 0..256 { file.append(b"x", 1).unwrap(); }
        }
        assert_eq!(editor.fs().free_blocks(), free);
        let mut editor = OfflineV12::open(editor.into_device(), 128).unwrap();
        assert_eq!(editor.authorized(user, 0o022).read("/log").unwrap(), alloc::vec![b'x'; 257]);
    }

    #[test]
    fn v12_mutating_open_preserves_inode_and_denies_unauthorized_truncate() {
        use crate::permissions::{Identity, DescriptorOwner, FileAccess, AuthorizationError};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        let other = Identity { uid: 2000, gid: 200, groups: &[] };
        let owner = DescriptorOwner { process: 7, epoch: 1, namespace: 0 };
        let foreign = DescriptorOwner { process: 8, ..owner };
        let mut fs = RestrictedV12::open(editor.into_device(), 128).unwrap();
        let mode = FileAccess::WritePositioned;
        let fd = fs.open_mutating_scoped_descriptor(owner, user, "/scratch", mode,
            true, false, false, 0o600, 0o077, 1, None).unwrap();
        let ino;
        {
            let mut file = fs.descriptor(owner, fd, user).unwrap();
            assert_eq!(file.write_at(0, b"abcdef", 2).unwrap(), 6);
            assert_eq!(file.read_at(0, &mut [0; 6]), Err(AuthorizationError::Denied));
            ino = file.metadata().unwrap().0;
        }
        fs.close_descriptor(owner, fd, user).unwrap();
        fs.authorized(user, 0o077).link_file("/scratch", "/scratch-link").unwrap();
        let fd = fs.open_mutating_scoped_descriptor(owner, user, "/scratch-link", mode,
            true, false, false, 0o600, 0o077, 3, None).unwrap();
        assert_eq!(fs.descriptor(owner, fd, user).unwrap().metadata().unwrap().0, ino);
        fs.descriptor(owner, fd, user).unwrap().write_at(0, b"XY", 4).unwrap();
        fs.close_descriptor(owner, fd, user).unwrap();
        assert_eq!(fs.authorized(user, 0o077).read("/scratch").unwrap(), b"XYcdef");
        assert_eq!(fs.open_mutating_scoped_descriptor(foreign, other, "/scratch", mode,
            true, false, true, 0o600, 0o077, 5, None), Err(AuthorizationError::Denied));
        assert_eq!(fs.open_mutating_scoped_descriptor(owner, user, "/scratch", mode,
            true, true, true, 0o600, 0o077, 5, None), Err(FsError::Exists.into()));
        assert_eq!(fs.authorized(user, 0o077).read("/scratch").unwrap(), b"XYcdef");
        fs.authorized(user, 0o077).symlink("/dangling", "/missing", 6).unwrap();
        assert_eq!(fs.open_mutating_scoped_descriptor(owner, user, "/dangling", mode,
            true, false, false, 0o600, 0o077, 7, None), Err(FsError::Exists.into()));
        let fd = fs.open_mutating_scoped_descriptor(owner, user, "/scratch", FileAccess::ReadWrite,
            false, false, true, 0o600, 0o077, 8, None).unwrap();
        assert_eq!(fs.descriptor(owner, fd, user).unwrap().metadata().unwrap().0, ino);
        fs.descriptor(owner, fd, user).unwrap().write_at(0, b"z", 9).unwrap();
        fs.close_descriptor(owner, fd, user).unwrap();
        let RestrictedV12(inner, _) = fs;
        let mut fs = RestrictedV12::open(inner.into_device(), 128).unwrap();
        assert_eq!(fs.authorized(user, 0o077).read("/scratch-link").unwrap(), b"z");
        assert_eq!(fs.authorized(user, 0o077).path_metadata("/scratch", true).unwrap().1.nlink(), 2);
    }

    /// One call may span several 128 KiB extents at any alignment.
    #[test]
    fn v12_descriptor_io_spans_extents_and_matches_a_flat_model() {
        use crate::permissions::{Identity, DescriptorOwner, FileAccess, AuthorizationError, DESCRIPTOR_IO_MAX};
        let mut src = image_with_blocks(2048);
        let mut dst = MemBlockDevice::new(2048);
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let mut fs = RestrictedV12::open(editor.into_device(), 1024).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        let owner = DescriptorOwner { process: 7, epoch: 1, namespace: 0 };
        let mut model: Vec<u8> = Vec::new();
        let fill = |seed: usize, n: usize| -> Vec<u8> { (0..n).map(|i| (i * 7 + seed * 31 + i / 253) as u8).collect() };
        let fd = fs.open_mutating_scoped_descriptor(owner, user, "/big", FileAccess::ReadWrite,
            true, true, false, 0o600, 0o077, 1, None).unwrap();
        for (seed, (offset, len)) in [(0, DESCRIPTOR_IO_MAX), (DESCRIPTOR_IO_MAX, 5001),
            (131_071, DESCRIPTOR_IO_MAX), (1, 131_072), (393_000, 200_000), (4096, 4096)].into_iter().enumerate() {
            let data = fill(seed, len);
            assert_eq!(fs.descriptor(owner, fd, user).unwrap().write_at(offset, &data, 2).unwrap(), len, "{offset}");
            model.resize(model.len().max(offset + len), 0);
            model[offset..offset + len].copy_from_slice(&data);
            assert!(fs.authorized(user, 0o077).read("/big").unwrap() == model, "{offset}+{len}");
        }
        fs.close_descriptor(owner, fd, user).unwrap();
        let fd = fs.open_descriptor(owner, user, "/big", FileAccess::Write).unwrap();
        for seed in 9..11 {
            let data = fill(seed, DESCRIPTOR_IO_MAX - seed);
            fs.descriptor(owner, fd, user).unwrap().append(&data, 3).unwrap();
            model.extend(&data);
        }
        fs.close_descriptor(owner, fd, user).unwrap();
        let fd = fs.open_descriptor(owner, user, "/big", FileAccess::Read).unwrap();
        for step in [DESCRIPTOR_IO_MAX, 100_003] {
            let (mut got, mut buf) = (Vec::<u8>::new(), alloc::vec![0; step]);
            loop {
                let n = fs.descriptor(owner, fd, user).unwrap().read_at(got.len(), &mut buf).unwrap();
                if n == 0 { break; }
                got.extend(&buf[..n]);
            }
            assert!(got == model, "{step}");
        }
        let mut larger=alloc::vec![0;DESCRIPTOR_IO_MAX+1];
        let n=fs.descriptor(owner,fd,user).unwrap().read_at(0,&mut larger).unwrap();
        assert_eq!(&larger[..n],&model[..n]);
        fs.verify_integrity(1024).unwrap();
    }

    #[test]
    fn v12_positioned_write_preserves_links_metadata_and_permissions() {
        use crate::permissions::{Identity, DescriptorOwner, FileAccess, AuthorizationError};
        let mut src = image();
        let original = src.data().to_vec();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        let ino = editor.fs().resolve("/original").unwrap();
        let perms = InodePermissions { uid: 1000, gid: 100, mode: 0o640 };
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o755 }).unwrap();
        editor.set_permissions(ino, perms).unwrap();
        let mut fs = RestrictedV12::open(editor.into_device(), 128).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        let other = Identity { uid: 2000, gid: 100, groups: &[] };
        let owner = DescriptorOwner { process: 7, epoch: 1, namespace: 0 };
        let foreign = DescriptorOwner { process: 8, ..owner };
        assert_eq!(fs.open_descriptor(foreign, other, "/alias", FileAccess::ReadWrite),
            Err(AuthorizationError::Denied));
        for mode in [FileAccess::Read, FileAccess::Write] {
            let fd = fs.open_descriptor(owner, user, "/original", mode).unwrap();
            assert_eq!(fs.descriptor(owner, fd, user).unwrap().write_at(0, b"x", 99),
                Err(AuthorizationError::Denied));
            fs.close_descriptor(owner, fd, user).unwrap();
        }
        let fd = fs.open_descriptor(owner, user, "/alias", FileAccess::ReadWrite).unwrap();
        {
            let mut file = fs.descriptor(owner, fd, user).unwrap();
            assert_eq!(file.write_at(17, b"x", 99), Err(AuthorizationError::InvalidPath));
            assert_eq!(file.write_at(usize::MAX, b"x", 99), Err(AuthorizationError::InvalidPath));
            // A write larger than the actual device must roll back, not
            // fail merely because it exceeds a fixed request size.
            assert!(file.write_at(0,&alloc::vec![0;128*BLOCK_SIZE+1],99).is_err());
            assert_eq!(file.write_at(0, &[], 99).unwrap(), 0);
            assert_eq!(file.metadata().unwrap().1.mtime.get(), 17);
            assert_eq!(file.write_at(9, b"DATA", 101).unwrap(), 4);
            assert_eq!(file.write_at(16, b"!", 102).unwrap(), 1);
            let (after_ino, st, after_perms) = file.metadata().unwrap();
            assert_eq!(after_ino, ino);
            assert_eq!(st.nlink(), 2);
            assert_eq!(st.mtime.get(), 102);
            assert_eq!(after_perms, perms);
        }
        assert_eq!(fs.authorized(other, 0o077).read("/original").unwrap(), b"existing DATAent!");
        fs.authorized(user, 0o077).chmod("/original", 0o440).unwrap();
        assert_eq!(fs.descriptor(owner, fd, user).unwrap().write_at(0, b"x", 103),
            Err(AuthorizationError::Denied));
        fs.close_descriptor(owner, fd, user).unwrap();
        let RestrictedV12(inner, _) = fs;
        let mut fs = RestrictedV12::open(inner.into_device(), 128).unwrap();
        assert_eq!(fs.authorized(user, 0o077).read("/alias").unwrap(), b"existing DATAent!");
        let (_, st, mode) = fs.authorized(user, 0o077).path_metadata("/alias", true).unwrap();
        assert_eq!(st.nlink(), 2);
        assert_eq!(st.mtime.get(), 102);
        assert_eq!(mode, InodePermissions { mode: 0o440, ..perms });
        assert_eq!(src.data(), original.as_slice());
    }

    #[test]
    fn v12_canonical_directory_paths_check_search_before_dot_components() {
        use crate::permissions::{Identity, AuthorizationError};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        let other = Identity { uid: 2000, gid: 200, groups: &[] };
        let mut view = editor.authorized(user, 0o022);
        view.create("/dir", b"", 0, 0o755, true).unwrap();
        view.create("/dir/sub", b"", 0, 0o711, true).unwrap();
        view.create("/secret", b"", 0, 0o700, true).unwrap();
        view.symlink("/shortcut", "/dir/sub", 0).unwrap();
        assert_eq!(view.directory_path("/shortcut/..").unwrap(), "/dir");
        assert_eq!(view.directory_path("/dir//sub/./").unwrap(), "/dir/sub");
        assert_eq!(view.directory_path("/dir/sub/../..").unwrap(), "/");
        assert_eq!(view.directory_path("/dir/../.."), Err(AuthorizationError::InvalidPath));
        assert!(view.directory_path("/original/").is_err());
        drop(view);
        let mut view = editor.authorized(other, 0o022);
        assert_eq!(view.directory_path("/dir/sub").unwrap(), "/dir/sub");
        assert_eq!(view.directory_path("/secret/.."), Err(AuthorizationError::Denied));
    }

    #[test]
    fn v12_overlay_directory_rename_survives_every_write_and_flush_cut() {
        use crate::permissions::{Identity,AuthorizationError};
        let mut src=image_with_blocks(256);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,256,policy).unwrap();
        let mut editor=OfflineV12::open(dst,256).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/lower","/lower/tree","/lower/tree/sub","/upper","/upper/tree","/upper/dest","/lower/dest"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/lower/tree/sub/low",b"lower",0,0o600,false).unwrap();
            v.create("/upper/tree/high",b"upper",0,0o600,false).unwrap();
            v.create("/lower/dest/foreign",b"foreign",0,0o600,false).unwrap();
        }
        let mut initial=RestrictedV12::open(editor.into_device(),256).unwrap();
        let (lo,_)=initial.namespace_root(id,"/lower",true).unwrap();
        let (hi,_)=initial.namespace_root(id,"/upper",false).unwrap();
        initial.overlay_unlink(id,hi,&[lo],"/dest/foreign",0).unwrap();
        let original=initial.authorized_scoped(id,0o022,Some(hi)).unwrap().path_metadata("/tree",false).unwrap().0;
        let generation=initial.0.generation();
        let before=initial.0.into_device();
        let attempt=|disk:CrashDisk| {
            let mut fs=RestrictedV12::open(disk,256).unwrap();
            let (lo,_)=fs.namespace_root(id,"/lower",true).unwrap();
            let (hi,_)=fs.namespace_root(id,"/upper",false).unwrap();
            let result=fs.overlay_rename(id,hi,&[lo],"/tree","/dest",9);
            (result,fs.0.into_device())
        };
        let (ok,complete)=attempt(CrashDisk{durable:before.clone(),pending:alloc::collections::BTreeMap::new(),
            ops:0,cut:usize::MAX,torn:false});
        ok.unwrap();
        assert!(complete.ops>0 && complete.pending.is_empty());
        for torn in [false,true] {
            for cut in 0..complete.ops {
                let (result,disk)=attempt(CrashDisk{durable:before.clone(),pending:alloc::collections::BTreeMap::new(),
                    ops:0,cut,torn});
                assert!(result.is_err(),"cut {cut}");
                let mut fs=RestrictedV12::open(disk.durable,256).unwrap();
                let observed=fs.0.generation();
                assert!(observed==generation || observed==generation+1);
                let (lo,_)=fs.namespace_root(id,"/lower",true).unwrap();
                let (hi,_)=fs.namespace_root(id,"/upper",false).unwrap();
                let layers=[lo];
                assert_eq!(fs.authorized_scoped(id,0o022,Some(lo)).unwrap().read("/tree/sub/low").unwrap(),b"lower");
                assert!(fs.overlay_entry(id,hi,&layers,"/dest/foreign").is_err());
                if observed==generation {
                    assert_eq!(fs.overlay_entry(id,hi,&layers,"/tree/sub/low"),Ok((lo,FT_FILE)));
                    assert!(fs.overlay_names(id,hi,&layers,"/dest").unwrap().is_empty());
                    assert_eq!(fs.authorized_scoped(id,0o022,Some(hi)).unwrap().path_metadata("/tree",false).unwrap().0,original);
                } else {
                    assert_eq!(fs.overlay_entry(id,hi,&layers,"/tree"),Err(AuthorizationError::Filesystem(FsError::NotFound)));
                    let mut v=fs.authorized_scoped(id,0o022,Some(hi)).unwrap();
                    assert_eq!(v.path_metadata("/dest",false).unwrap().0,original);
                    assert_eq!(v.read("/dest/sub/low").unwrap(),b"lower");
                    assert_eq!(v.read("/dest/high").unwrap(),b"upper");
                }
                assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
            }
        }
    }

    #[test]
    fn v12_overlay_rename_directory_materializes_visible_subtree_and_keeps_upper_identity() {
        use crate::permissions::{Identity,AuthorizationError};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/lower","/lower/tree","/lower/tree/sub","/lower/dest","/lower/only",
                "/lower/only/sub","/lower/linked","/upper","/upper/tree","/upper/tree/sub",
                "/upper/dest","/tight"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            for (p,data) in [("/lower/tree/file",b"lower".as_slice()),("/lower/tree/sub/a",b"a"),
                ("/lower/tree/hidden",b"hidden"),("/lower/tree/masked",b"lower"),
                ("/upper/tree/masked",b"upper"),("/upper/tree/sub/b",b"b"),
                ("/lower/dest/foreign",b"foreign"),("/lower/only/sub/file",b"only"),
                ("/lower/linked/file",b"link")] {
                v.create(p,data,0,0o600,false).unwrap();
            }
            v.link_file("/upper/tree/sub/b","/upper/alias").unwrap();
            // The second name lives outside /linked: moving it would split the group.
            v.link_file("/lower/linked/file","/lower/linked-alias").unwrap();
            v.symlink("/lower/tree/link","sub/a",0).unwrap();
            v.symlink("/upper/into-tree","/tree/sub",0).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let (lo,_)=fs.namespace_root(id,"/lower",true).unwrap();
        let (hi,_)=fs.namespace_root(id,"/upper",false).unwrap();
        let (tight,_)=fs.namespace_root_with_quota(id,"/tight",false,2).unwrap();
        let layers=[lo];
        fs.overlay_unlink(id,hi,&layers,"/tree/hidden",0).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        assert_eq!(fs.overlay_rename(id,hi,&layers,"/tree","/dest",0),
            Err(AuthorizationError::Filesystem(FsError::DirNotEmpty)));
        assert_eq!(fs.overlay_rename(id,hi,&layers,"/tree","/into-tree/cycle",0),
            Err(AuthorizationError::InvalidPath));
        // Complete visible alias groups now move together, tested after the failed operations.
        assert_eq!(fs.overlay_rename(id,tight,&layers,"/only","/new-only",0),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        fs.overlay_rename(id,hi,&layers,"/linked","/new-linked",0).unwrap();
        {
            let mut view=fs.authorized_scoped(id,0o022,Some(hi)).unwrap();
            assert_eq!(view.path_metadata("/new-linked/file",false).unwrap().0,
                view.path_metadata("/linked-alias",false).unwrap().0);
            assert_eq!(view.read("/linked-alias").unwrap(),b"link");
        }
        // Whiteout of the last destination child makes the merged victim
        // empty. Moving into it must not resurrect its lower contents.
        fs.overlay_unlink(id,hi,&layers,"/dest/foreign",0).unwrap();
        let tree=fs.authorized_scoped(id,0o022,Some(hi)).unwrap().path_metadata("/tree",false).unwrap().0;
        let sub=fs.authorized_scoped(id,0o022,Some(hi)).unwrap().path_metadata("/tree/sub",false).unwrap().0;
        fs.overlay_rename(id,hi,&layers,"/tree","/dest",10).unwrap();
        assert!(fs.overlay_entry(id,hi,&layers,"/tree").is_err());
        assert!(fs.overlay_entry(id,hi,&layers,"/dest/foreign").is_err());
        assert!(fs.overlay_entry(id,hi,&layers,"/dest/hidden").is_err());
        {
            let mut v=fs.authorized_scoped(id,0o022,Some(hi)).unwrap();
            assert_eq!(v.path_metadata("/dest",false).unwrap().0,tree);
            assert_eq!(v.path_metadata("/dest/sub",false).unwrap().0,sub);
            assert_eq!(v.read("/dest/file").unwrap(),b"lower");
            assert_eq!(v.read("/dest/masked").unwrap(),b"upper");
            assert_eq!(v.read("/dest/sub/a").unwrap(),b"a");
            assert_eq!(v.path_metadata("/dest/sub/b",false).unwrap().0,v.path_metadata("/alias",false).unwrap().0);
            assert_eq!(v.read("/dest/link").unwrap(),b"a");
        }
        fs.overlay_rename(id,hi,&layers,"/only","/new-only",11).unwrap();
        assert!(fs.overlay_entry(id,hi,&layers,"/only").is_err());
        assert_eq!(fs.authorized_scoped(id,0o022,Some(hi)).unwrap().read("/new-only/sub/file").unwrap(),b"only");
        assert_eq!(fs.authorized_scoped(id,0o022,Some(lo)).unwrap().read("/tree/hidden").unwrap(),b"hidden");
        assert_eq!(fs.authorized_scoped(id,0o022,Some(lo)).unwrap().read("/dest/foreign").unwrap(),b"foreign");
        let mut fs=RestrictedV12::open(fs.0.into_device(),512).unwrap();
        let (lo,_)=fs.namespace_root(id,"/lower",true).unwrap();
        let (hi,_)=fs.namespace_root(id,"/upper",false).unwrap();
        assert!(fs.overlay_entry(id,hi,&[lo],"/tree").is_err());
        assert!(fs.overlay_entry(id,hi,&[lo],"/dest/foreign").is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_overlay_rmdir_and_rename_preserve_lower_and_enforce_merged_permissions() {
        use crate::permissions::{Identity,AuthorizationError};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/lower","/lower/a","/lower/a/b","/lower/a/c","/lower/empty",
                "/lower/nonempty","/lower/sticky","/upper","/upper/sticky","/tight"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/lower/nonempty/file",b"lower",0,0o600,false).unwrap();
            v.create("/lower/a/b/source",b"source",0,0o600,false).unwrap();
            v.create("/lower/a/c/dest",b"dest",0,0o600,false).unwrap();
            v.create("/lower/old",b"base",0,0o600,false).unwrap();
            v.create("/upper/old",b"upper",0,0o600,false).unwrap();
            v.link_file("/upper/old","/upper/saved").unwrap();
            v.create("/upper/replaced",b"victim",0,0o600,false).unwrap();
            v.link_file("/upper/replaced","/upper/victim-alias").unwrap();
            v.create("/upper/sticky/victim",b"protected",0,0o600,false).unwrap();
            v.symlink("/lower/link","/a/b/source",0).unwrap();
        }
        let sticky=editor.fs().resolve("/upper/sticky").unwrap();
        let victim=editor.fs().resolve("/upper/sticky/victim").unwrap();
        editor.set_permissions(sticky,InodePermissions{uid:2000,gid:200,mode:0o1777}).unwrap();
        editor.set_permissions(victim,InodePermissions{uid:2000,gid:200,mode:0o644}).unwrap();
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let (lo,_)=fs.namespace_root(id,"/lower",true).unwrap();
        let (hi,_)=fs.namespace_root(id,"/upper",false).unwrap();
        let (tight,_)=fs.namespace_root_with_quota(id,"/tight",false,2).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        assert_eq!(fs.overlay_rmdir(id,hi,&[lo],"/nonempty",0),
            Err(AuthorizationError::Filesystem(FsError::DirNotEmpty)));
        assert!(fs.overlay_rmdir(id,hi,&[lo],"/old",0).is_err());
        assert!(fs.overlay_rename(id,hi,&[lo],"/old","/empty",0).is_err());
        assert!(fs.overlay_rename(id,hi,&[lo],"/empty","/old",0).is_err());
        assert_eq!(fs.overlay_rename(id,hi,&[lo],"/old","/sticky/victim",0),Err(AuthorizationError::Denied));
        assert_eq!(fs.overlay_rename(id,tight,&[lo],"/a/b/source","/a/c/dest",0),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        // Missing parents share /a. One publication must create both
        // branches without copying the lower destination or source twice.
        fs.overlay_rename(id,hi,&[lo],"/a/b/source","/a/c/dest",3).unwrap();
        assert_eq!(fs.overlay_entry(id,hi,&[lo],"/a/b/source"),
            Err(AuthorizationError::Filesystem(FsError::NotFound)));
        assert_eq!(fs.overlay_entry(id,hi,&[lo],"/a/c/dest"),Ok((hi,FT_FILE)));
        assert_eq!(fs.authorized_scoped(id,0o022,Some(hi)).unwrap().read("/a/c/dest").unwrap(),b"source");
        fs.overlay_rename(id,hi,&[lo],"/link","/moved-link",4).unwrap();
        assert_eq!(fs.authorized_scoped(id,0o022,Some(hi)).unwrap().readlink("/moved-link").unwrap(),"/a/b/source");
        let before=fs.verify_integrity(1024).unwrap();
        fs.overlay_rename(id,hi,&[lo],"/old","/saved",0).unwrap();
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        let source=fs.authorized_scoped(id,0o022,Some(hi)).unwrap().path_metadata("/old",false).unwrap().0;
        fs.overlay_rename(id,hi,&[lo],"/old","/replaced",5).unwrap();
        {
            let mut v=fs.authorized_scoped(id,0o022,Some(hi)).unwrap();
            assert_eq!(v.path_metadata("/replaced",false).unwrap().0,source);
            assert_eq!(v.path_metadata("/saved",false).unwrap().0,source);
            assert_eq!(v.read("/replaced").unwrap(),b"upper");
            assert_eq!(v.read("/victim-alias").unwrap(),b"victim");
        }
        assert!(fs.overlay_entry(id,hi,&[lo],"/old").is_err());
        fs.overlay_rmdir(id,hi,&[lo],"/empty",6).unwrap();
        fs.overlay_unlink(id,hi,&[lo],"/nonempty/file",7).unwrap();
        fs.overlay_rmdir(id,hi,&[lo],"/nonempty",8).unwrap();
        assert!(fs.overlay_entry(id,hi,&[lo],"/empty").is_err());
        assert!(fs.overlay_entry(id,hi,&[lo],"/nonempty").is_err());
        // Recreated directory is opaque; its old lower children cannot
        // reappear after removal of the obsolete internal markers.
        fs.authorized_scoped(id,0o022,Some(hi)).unwrap()
            .create("/nonempty",b"",9,0o755,true).unwrap();
        assert!(fs.overlay_names(id,hi,&[lo],"/nonempty").unwrap().is_empty());
        assert!(fs.overlay_entry(id,hi,&[lo],"/nonempty/file").is_err());
        let mut fs=RestrictedV12::open(fs.0.into_device(),512).unwrap();
        let (lo,_)=fs.namespace_root(id,"/lower",true).unwrap();
        let (hi,_)=fs.namespace_root(id,"/upper",false).unwrap();
        assert!(fs.overlay_names(id,hi,&[lo],"/nonempty").unwrap().is_empty());
        {
            let mut v=fs.authorized_scoped(id,0o022,Some(lo)).unwrap();
            assert_eq!(v.read("/a/b/source").unwrap(),b"source");
            assert_eq!(v.read("/a/c/dest").unwrap(),b"dest");
            assert_eq!(v.read("/old").unwrap(),b"base");
            assert_eq!(v.read("/nonempty/file").unwrap(),b"lower");
        }
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_overlay_rename_and_rmdir_survive_every_publication_cut() {
        use crate::permissions::{Identity,AuthorizationError};
        let mut src=image_with_blocks(256);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,256,policy).unwrap();
        let mut editor=OfflineV12::open(dst,256).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/lower","/lower/a","/lower/a/b","/lower/a/c","/lower/tree","/upper"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/lower/a/b/source",b"source",0,0o600,false).unwrap();
            v.create("/lower/a/c/dest",b"dest",0,0o600,false).unwrap();
            v.create("/lower/tree/hidden",b"hidden",0,0o600,false).unwrap();
            v.create("/upper/old",b"upper",0,0o600,false).unwrap();
            v.create("/upper/replaced",b"victim",0,0o600,false).unwrap();
        }
        let mut initial=RestrictedV12::open(editor.into_device(),256).unwrap();
        let (lo,_)=initial.namespace_root(id,"/lower",true).unwrap();
        let (hi,_)=initial.namespace_root(id,"/upper",false).unwrap();
        initial.overlay_unlink(id,hi,&[lo],"/tree/hidden",0).unwrap();
        let generation=initial.0.generation();
        let before=initial.0.into_device();
        for op in 0..3 {
            let attempt=|disk:CrashDisk| {
                let mut fs=RestrictedV12::open(disk,256).unwrap();
                let (lo,_)=fs.namespace_root(id,"/lower",true).unwrap();
                let (hi,_)=fs.namespace_root(id,"/upper",false).unwrap();
                let result=match op {
                    0=>fs.overlay_rename(id,hi,&[lo],"/a/b/source","/a/c/dest",0),
                    1=>fs.overlay_rename(id,hi,&[lo],"/old","/replaced",0),
                    _=>fs.overlay_rmdir(id,hi,&[lo],"/tree",0),
                };
                (result,fs.0.into_device())
            };
            let (ok,complete)=attempt(CrashDisk{durable:before.clone(),pending:alloc::collections::BTreeMap::new(),
                ops:0,cut:usize::MAX,torn:false});
            ok.unwrap();
            assert!(complete.ops>0 && complete.pending.is_empty());
            for torn in [false,true] {
                for cut in 0..complete.ops {
                    let (result,disk)=attempt(CrashDisk{durable:before.clone(),pending:alloc::collections::BTreeMap::new(),
                        ops:0,cut,torn});
                    assert!(result.is_err(),"op {op}, cut {cut}");
                    let mut fs=RestrictedV12::open(disk.durable,256).unwrap();
                    let observed=fs.0.generation();
                    assert!(observed==generation || observed==generation+1);
                    let (lo,_)=fs.namespace_root(id,"/lower",true).unwrap();
                    let (hi,_)=fs.namespace_root(id,"/upper",false).unwrap();
                    let old=observed==generation;
                    if op==0 {
                        assert_eq!(fs.overlay_entry(id,hi,&[lo],"/a/b/source"),
                            if old {Ok((lo,FT_FILE))}else{Err(AuthorizationError::Filesystem(FsError::NotFound))});
                        assert_eq!(fs.overlay_entry(id,hi,&[lo],"/a/c/dest"),Ok((if old{lo}else{hi},FT_FILE)));
                        if old {assert!(fs.authorized_scoped(id,0o022,Some(hi)).unwrap().list("/a").is_err());}
                        else {assert_eq!(fs.authorized_scoped(id,0o022,Some(hi)).unwrap().read("/a/c/dest").unwrap(),b"source");}
                    } else if op==1 {
                        assert_eq!(fs.overlay_entry(id,hi,&[lo],"/old"),
                            if old{Ok((hi,FT_FILE))}else{Err(AuthorizationError::Filesystem(FsError::NotFound))});
                        assert_eq!(fs.authorized_scoped(id,0o022,Some(hi)).unwrap().read("/replaced").unwrap(),
                            if old{b"victim".as_slice()}else{b"upper".as_slice()});
                    } else if old {
                        assert!(fs.overlay_names(id,hi,&[lo],"/tree").unwrap().is_empty());
                    } else {
                        assert!(fs.overlay_entry(id,hi,&[lo],"/tree").is_err());
                    }
                    assert_eq!(fs.authorized_scoped(id,0o022,Some(lo)).unwrap().read("/tree/hidden").unwrap(),b"hidden");
                    assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
                }
            }
        }
    }

    #[test]
    fn v12_overlay_parent_copy_and_whiteouts_are_persistent_and_private() {
        use crate::permissions::{Identity,AuthorizationError,FileAccess,V12_WHITEOUT_DIR};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/lower","/lower/deep","/lower/deep/nested","/lower/missing",
                "/lower/missing/child","/upper","/tight","/lower/sticky","/lower/locked"] {
                v.create(p,b"",17,0o755,true).unwrap();
            }
            v.create("/lower/deep/nested/file",b"data",23,0o600,false).unwrap();
            v.create("/lower/missing/child/file",b"hidden",0,0o600,false).unwrap();
            v.create("/lower/locked/file",b"locked",0,0o600,false).unwrap();
            v.chmod("/lower/locked",0o555).unwrap();
            v.symlink("/lower/link","/deep/nested/file",0).unwrap();
            v.create("/lower/sticky/file",b"sticky",0,0o600,false).unwrap();
            v.chmod("/lower/sticky",0o1777).unwrap();
            v.create("/upper/keep",b"keep",0,0o600,false).unwrap();
        }
        let sticky=editor.fs().resolve("/lower/sticky/file").unwrap();
        let sticky_dir=editor.fs().resolve("/lower/sticky").unwrap();
        editor.set_permissions(sticky,InodePermissions{uid:2000,gid:200,mode:0o644}).unwrap();
        editor.set_permissions(sticky_dir,InodePermissions{uid:2000,gid:200,mode:0o1777}).unwrap();
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let (lo,_)=fs.namespace_root(id,"/lower",true).unwrap();
        let (hi,_)=fs.namespace_root(id,"/upper",false).unwrap();
        let (tight,_)=fs.namespace_root_with_quota(id,"/tight",false,3).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        assert_eq!(fs.copy_up_visible(id,tight,&[lo],"/deep/nested/file"),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        assert!(fs.authorized_scoped(id,0o022,Some(tight)).unwrap().list("/").unwrap().is_empty());
        assert_eq!(fs.copy_up_visible(id,hi,&[lo],"/locked/file"),Err(AuthorizationError::Denied));
        assert_eq!(fs.overlay_unlink(id,hi,&[lo],"/sticky/file",0),Err(AuthorizationError::Denied));
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        fs.copy_up_visible(id,hi,&[lo],"/deep/nested/file").unwrap();
        {
            let mut v=fs.authorized_scoped(id,0o022,Some(hi)).unwrap();
            assert_eq!(v.read("/deep/nested/file").unwrap(),b"data");
            let (_,st,p)=v.path_metadata("/deep/nested",false).unwrap();
            assert_eq!(st.mtime.get(),17);
            assert_eq!(p,InodePermissions{uid:1000,gid:100,mode:0o755});
        }
        // Both deleting a copied file and deleting a lower-only file
        // with absent upper parents must hide the lower name persistently.
        fs.overlay_unlink(id,hi,&[lo],"/deep/nested/file",31).unwrap();
        fs.overlay_unlink(id,hi,&[lo],"/missing/child/file",32).unwrap();
        fs.overlay_unlink(id,hi,&[lo],"/link",33).unwrap();
        for path in ["/deep/nested/file","/missing/child/file","/link"] {
            assert_eq!(fs.overlay_entry(id,hi,&[lo],path),Err(AuthorizationError::Filesystem(FsError::NotFound)));
            assert!(fs.copy_up_visible(id,hi,&[lo],path).is_err());
        }
        assert!(fs.overlay_names(id,hi,&[lo],"/deep/nested").unwrap().is_empty());
        assert!(fs.overlay_names(id,hi,&[lo],"/missing/child").unwrap().is_empty());
        assert!(!fs.overlay_names(id,hi,&[lo],"/").unwrap().iter().any(|(n,_)|n=="link" || n==V12_WHITEOUT_DIR));
        {
            let mut v=fs.authorized_scoped(id,0o022,Some(hi)).unwrap();
            let marker="/deep/nested/.soso-v12-whiteouts";
            assert!(v.list(marker).is_err());
            assert!(v.create(marker,b"",0,0o700,true).is_err());
            assert!(v.rename_entry(marker,"/stolen",0).is_err());
            assert!(v.remove_entry(marker).is_err());
            assert!(v.chmod(marker,0o777).is_err());
            v.symlink("/escape","/deep/nested/.soso-v12-whiteouts/file",0).unwrap();
            assert!(v.read("/escape").is_err());
            v.unlink_file("/escape").unwrap();
            assert!(v.list("/deep/nested").unwrap().is_empty());
        }
        let directory_owner=crate::permissions::DescriptorOwner{process:1,epoch:1,namespace:1};
        let dir_fd=fs.open_scoped_descriptor(directory_owner,id,"/deep/nested",FileAccess::Directory,Some(hi)).unwrap();
        assert!(fs.descriptor(directory_owner,dir_fd,id).unwrap().directory_page(0,1).unwrap().is_empty());
        assert!(fs.descriptor(directory_owner,dir_fd,id).unwrap().directory_page(1,1).unwrap().is_empty());
        fs.close_descriptor(directory_owner,dir_fd,id).unwrap();
        assert!(fs.namespace_root(id,"/upper/deep/nested/.soso-v12-whiteouts",false).is_err());
        // Upper recreation wins over its marker; another deletion does
        // not expose the lower file. All metadata remains inaccessible.
        fs.authorized_scoped(id,0o022,Some(hi)).unwrap().create("/deep/nested/file",b"new",0,0o600,false).unwrap();
        assert_eq!(fs.overlay_entry(id,hi,&[lo],"/deep/nested/file"),Ok((hi,FT_FILE)));
        fs.overlay_unlink(id,hi,&[lo],"/deep/nested/file",34).unwrap();
        assert!(fs.overlay_entry(id,hi,&[lo],"/deep/nested/file").is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
        let mut fs=RestrictedV12::open(fs.0.into_device(),512).unwrap();
        let (lo,_)=fs.namespace_root(id,"/lower",true).unwrap();
        let (hi,_)=fs.namespace_root(id,"/upper",false).unwrap();
        assert!(fs.overlay_names(id,hi,&[lo],"/deep/nested").unwrap().is_empty());
        assert!(fs.overlay_names(id,hi,&[lo],"/missing/child").unwrap().is_empty());
        assert_eq!(fs.authorized_scoped(id,0o022,Some(lo)).unwrap().read("/deep/nested/file").unwrap(),b"data");
        assert_eq!(fs.authorized_scoped(id,0o022,Some(lo)).unwrap().read("/missing/child/file").unwrap(),b"hidden");
        assert_eq!(fs.authorized_scoped(id,0o022,Some(lo)).unwrap().readlink("/link").unwrap(),"/deep/nested/file");
    }

    #[test]
    fn v12_overlay_chain_and_whiteout_survive_every_publication_cut() {
        use crate::permissions::{Identity,AuthorizationError};
        let mut src=image_with_blocks(256);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,256,policy).unwrap();
        let mut editor=OfflineV12::open(dst,256).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/lower","/lower/a","/lower/a/b","/upper","/upper/existing","/lower/existing"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/lower/a/b/file",b"base",0,0o600,false).unwrap();
            v.create("/lower/existing/file",b"base",0,0o600,false).unwrap();
            v.create("/upper/existing/file",b"upper",0,0o600,false).unwrap();
        }
        let generation=editor.fs().generation();
        let before=editor.into_device();
        for op in 0..3 {
            let attempt=|disk:CrashDisk| {
                let mut fs=RestrictedV12::open(disk,256).unwrap();
                let (lo,_)=fs.namespace_root(id,"/lower",true).unwrap();
                let (hi,_)=fs.namespace_root(id,"/upper",false).unwrap();
                let result=match op {
                    0=>fs.copy_up_visible(id,hi,&[lo],"/a/b/file"),
                    1=>fs.overlay_unlink(id,hi,&[lo],"/a/b/file",0),
                    _=>fs.overlay_unlink(id,hi,&[lo],"/existing/file",0),
                };
                (result,fs.0.into_device())
            };
            let (ok,complete)=attempt(CrashDisk{durable:before.clone(),pending:alloc::collections::BTreeMap::new(),
                ops:0,cut:usize::MAX,torn:false});
            ok.unwrap();
            assert!(complete.ops>0 && complete.pending.is_empty());
            for torn in [false,true] {
                for cut in 0..complete.ops {
                    let (result,disk)=attempt(CrashDisk{durable:before.clone(),pending:alloc::collections::BTreeMap::new(),
                        ops:0,cut,torn});
                    assert!(result.is_err(),"op {op}, cut {cut}");
                    let mut fs=RestrictedV12::open(disk.durable,256).unwrap();
                    let observed=fs.0.generation();
                    assert!(observed==generation || observed==generation+1);
                    let (lo,_)=fs.namespace_root(id,"/lower",true).unwrap();
                    let (hi,_)=fs.namespace_root(id,"/upper",false).unwrap();
                    let path=if op==2{"/existing/file"}else{"/a/b/file"};
                    assert_eq!(fs.authorized_scoped(id,0o022,Some(lo)).unwrap().read(path).unwrap(),b"base");
                    let winner=fs.overlay_entry(id,hi,&[lo],path);
                    if observed==generation {
                        assert_eq!(winner,Ok((if op==2{hi}else{lo},FT_FILE)));
                        assert!(fs.authorized_scoped(id,0o022,Some(hi)).unwrap().path_metadata("/a",false).is_err());
                        if op==2 {assert_eq!(fs.authorized_scoped(id,0o022,Some(hi)).unwrap().read(path).unwrap(),b"upper");}
                    } else if op==0 {
                        assert_eq!(winner,Ok((hi,FT_FILE)));
                        assert_eq!(fs.authorized_scoped(id,0o022,Some(hi)).unwrap().read(path).unwrap(),b"base");
                    } else {
                        assert_eq!(winner,Err(AuthorizationError::Filesystem(FsError::NotFound)));
                    }
                    assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
                }
            }
        }
    }

    #[test]
    fn v12_overlay_resolver_merges_names_and_never_falls_through_denial() {
        use crate::permissions::{Identity,AuthorizationError};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/middle","/upper","/base/sub","/middle/sub","/upper/sub",
                "/base/blocked","/base/masked","/upper/masked","/base/private-parent"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            for (p,data) in [("/base/sub/a",b"base".as_slice()),("/base/sub/same",b"base"),
                ("/middle/sub/b",b"middle"),("/middle/sub/same",b"middle"),("/upper/sub/c",b"upper"),
                ("/base/blocked/child",b"hidden"),("/middle/blocked",b"file"),
                ("/base/masked/child",b"hidden"),("/middle/masked",b"file"),
                ("/base/private",b"public"),("/upper/private",b"secret"),
                ("/base/private-parent/child",b"public")] {
                v.create(p,data,0,0o600,false).unwrap();
            }
            v.create("/upper/private-parent",b"",0,0o700,true).unwrap();
            v.chmod("/upper/private-parent",0o600).unwrap();
            v.chmod("/upper/private",0o000).unwrap();
            v.symlink("/upper/link","/sub",0).unwrap();
            v.symlink("/base/lower-link","/sub",0).unwrap();
            v.symlink("/middle/sub/relative","../sub/c",0).unwrap();
            v.symlink("/upper/loop","/loop",0).unwrap();
            v.symlink("/base/escape","../original",0).unwrap();
            v.symlink("/upper/denied-link","/private-parent/child",0).unwrap();
            v.symlink("/base/host-link","/original",0).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let (base,_)=fs.namespace_root(id,"/base",true).unwrap();
        let (middle,_)=fs.namespace_root(id,"/middle",true).unwrap();
        let (upper,_)=fs.namespace_root(id,"/upper",false).unwrap();
        let layers=[base,middle];
        assert_eq!(fs.overlay_entry(id,upper,&layers,"/sub/same"),Ok((middle,FT_FILE)));
        assert_eq!(fs.overlay_entry(id,upper,&layers,"/sub/a"),Ok((base,FT_FILE)));
        assert_eq!(fs.overlay_entry(id,upper,&layers,"/sub/c"),Ok((upper,FT_FILE)));
        assert_eq!(fs.overlay_entry(id,upper,&layers,"/link"),Ok((upper,FT_SYMLINK)));
        let names=fs.overlay_names(id,upper,&layers,"/sub").unwrap();
        assert_eq!(names,["a","b","c","relative","same"].into_iter().map(|n|
            (alloc::string::String::from(n),if n=="relative"{FT_SYMLINK}else{FT_FILE})).collect::<Vec<_>>());
        assert_eq!(fs.overlay_names(id,upper,&layers,"/link").unwrap(),names);
        assert_eq!(fs.overlay_entry(id,upper,&layers,"/link/a"),Ok((base,FT_FILE)));
        assert_eq!(fs.overlay_entry(id,upper,&layers,"/lower-link/c"),Ok((upper,FT_FILE)));
        assert_eq!(fs.overlay_entry(id,upper,&layers,"/sub//a"),Ok((base,FT_FILE)));
        assert_eq!(fs.overlay_entry(id,upper,&layers,"/link/../sub/a"),Ok((base,FT_FILE)));
        assert_eq!(fs.overlay_canonical(id,upper,&layers,"/sub/relative",true,false).unwrap(),"/sub/c");
        assert_eq!(fs.overlay_canonical(id,upper,&layers,"/sub/relative",false,false).unwrap(),"/sub/relative");
        assert_eq!(fs.overlay_canonical(id,upper,&layers,"/link/new",false,true).unwrap(),"/sub/new");
        assert_eq!(fs.overlay_canonical(id,upper,&layers,"/loop",true,false),
            Err(AuthorizationError::Filesystem(FsError::SymlinkLoop)));
        for p in ["/escape","/host-link","/denied-link"] {
            assert!(fs.overlay_canonical(id,upper,&layers,p,true,false).is_err(),"{p}");
        }
        for p in ["/blocked/child","/masked/child","/../sub","/private-parent/../sub/a",
            "/private","/private-parent/child","/.socker-ocultos"] {
            assert!(fs.overlay_entry(id,upper,&layers,p).is_err(),"{p}");
        }
        assert!(fs.overlay_names(id,upper,&layers,"/masked").unwrap().is_empty());
        assert_eq!(fs.overlay_entry(id,upper,&layers,"/private"),Err(AuthorizationError::Denied));
        assert!(fs.overlay_entry(id,upper,&[base,base],"/sub/a").is_err());
        assert!(fs.overlay_entry(id,upper,&[upper],"/sub/a").is_err());
        fs.copy_up_visible(id,upper,&layers,"/lower-link/same").unwrap();
        fs.copy_up_visible(id,upper,&layers,"/sub/same").unwrap();
        assert_eq!(fs.overlay_entry(id,upper,&layers,"/sub/same"),Ok((upper,FT_FILE)));
        assert_eq!(fs.authorized_scoped(id,0o022,Some(upper)).unwrap().read("/sub/same").unwrap(),b"middle");
        // Legacy whiteout metadata must never be treated as an ordinary
        // name or a reason to resurrect lower entries.
        fs.authorized_scoped(id,0o022,Some(upper)).unwrap()
            .create("/sub/.socker-ocultos",b"",0,0o700,true).unwrap();
        assert!(fs.overlay_entry(id,upper,&layers,"/sub/a").is_err());
        assert!(fs.overlay_names(id,upper,&layers,"/sub").is_err());
        assert!(fs.copy_up_visible(id,upper,&layers,"/sub/a").is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_copy_up_preserves_data_and_permissions_without_cross_layer_aliases() {
        use crate::permissions::{Identity, AuthorizationError};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        let data:Vec<u8>=(0..(17*BLOCK_SIZE+13)).map(|i|(i%251) as u8).collect();
        {
            let mut view=editor.authorized(id,0o022);
            for p in ["/lower","/upper","/lower/sub","/tight","/locked"] {
                view.create(p,b"",0,0o755,true).unwrap();
            }
            view.create("/lower/sub/file",&data,123,0o600,false).unwrap();
            view.chmod("/lower/sub/file",0o750).unwrap();
            view.symlink("/lower/sym","/sub/file",456).unwrap();
            view.symlink("/lower/alias","/sub",0).unwrap();
            view.create("/lower/private",b"secret",0,0o000,false).unwrap();
            view.create("/lower/shared",b"shared",0,0o600,false).unwrap();
            view.link_file("/lower/shared","/shared-outside").unwrap();
            view.chmod("/locked",0o500).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let (lo,_)=fs.namespace_root(id,"/lower",true).unwrap();
        let (hi,_)=fs.namespace_root(id,"/upper",false).unwrap();
        let (rwlo,_)=fs.namespace_root(id,"/lower",false).unwrap();
        let (rohi,_)=fs.namespace_root(id,"/upper",true).unwrap();
        let (tight,_)=fs.namespace_root_with_quota(id,"/tight",false,1).unwrap();
        let (locked,_)=fs.namespace_root(id,"/locked",false).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        for (lower,upper,path) in [(rwlo,hi,"/sub"),(lo,rohi,"/sub"),(lo,rwlo,"/sub"),
            (lo,hi,"/private"),(lo,hi,"/shared"),(lo,hi,"/alias/file"),(lo,hi,"/../shared"),
            (lo,hi,"/sub/file"),(lo,locked,"/sym")] {
            assert!(fs.copy_up_entry(id,lower,upper,path).is_err(),"{path}");
        }
        assert_eq!(fs.copy_up_entry(id,lo,tight,"/sym"),Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        fs.copy_up_entry(id,lo,hi,"/sub").unwrap();
        assert!(fs.authorized_scoped(id,0o022,Some(hi)).unwrap().list("/sub").unwrap().is_empty());
        fs.copy_up_entry(id,lo,hi,"/sub/file").unwrap();
        fs.copy_up_entry(id,lo,hi,"/sym").unwrap();
        assert_eq!(fs.copy_up_entry(id,lo,hi,"/sym"),Err(AuthorizationError::Filesystem(FsError::Exists)));
        let lower=fs.authorized_scoped(id,0o022,Some(lo)).unwrap().path_metadata("/sub/file",false).unwrap();
        let upper=fs.authorized_scoped(id,0o022,Some(hi)).unwrap().path_metadata("/sub/file",false).unwrap();
        assert_ne!(lower.0,upper.0);
        assert_eq!(lower.2,upper.2);
        assert_eq!(upper.1.mtime.get(),123);
        assert_eq!(upper.1.size.get(),data.len() as u64);
        {
            let mut view=fs.authorized_scoped(id,0o022,Some(hi)).unwrap();
            assert_eq!(view.read("/sub/file").unwrap(),data);
            assert_eq!(view.readlink("/sym").unwrap(),"/sub/file");
            view.replace("/sub/file",b"changed",0).unwrap();
            assert_eq!(view.read("/sym").unwrap(),b"changed");
        }
        assert_eq!(fs.authorized_scoped(id,0o022,Some(lo)).unwrap().read("/sym").unwrap(),data);
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_copy_up_survives_each_write_and_flush_cut() {
        use crate::permissions::Identity;
        let mut src=image_with_blocks(128);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,128,policy).unwrap();
        let mut editor=OfflineV12::open(dst,128).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        let data=alloc::vec![0x5a;BLOCK_SIZE+17];
        {
            let mut v=editor.authorized(id,0o022);
            v.create("/lower",b"",0,0o755,true).unwrap();
            v.create("/upper",b"",0,0o755,true).unwrap();
            v.create("/lower/file",&data,77,0o600,false).unwrap();
        }
        let generation=editor.fs().generation();
        let before=editor.into_device();
        let attempt=|disk:CrashDisk| {
            let mut fs=RestrictedV12::open(disk,128).unwrap();
            let (lo,_)=fs.namespace_root(id,"/lower",true).unwrap();
            let (hi,_)=fs.namespace_root(id,"/upper",false).unwrap();
            let result=fs.copy_up_entry(id,lo,hi,"/file");
            (result,fs.0.into_device())
        };
        let (ok,complete)=attempt(CrashDisk{durable:before.clone(),pending:alloc::collections::BTreeMap::new(),
            ops:0,cut:usize::MAX,torn:false});
        ok.unwrap();
        assert!(complete.ops>0 && complete.pending.is_empty());
        for torn in [false,true] {
            for cut in 0..complete.ops {
                let (result,disk)=attempt(CrashDisk{durable:before.clone(),pending:alloc::collections::BTreeMap::new(),
                    ops:0,cut,torn});
                assert!(result.is_err(),"cut {cut}");
                let mut fs=OfflineV12::open(disk.durable,128).unwrap();
                let observed=fs.fs().generation();
                assert!(observed==generation || observed==generation+1);
                let mut v=fs.authorized(id,0o022);
                assert_eq!(v.read("/lower/file").unwrap(),data);
                if observed==generation {assert!(v.path_metadata("/upper/file",false).is_err());}
                else {
                    assert_eq!(v.read("/upper/file").unwrap(),data);
                    let (_,st,p)=v.path_metadata("/upper/file",false).unwrap();
                    assert_eq!(st.mtime.get(),77);
                    assert_eq!(p,InodePermissions{uid:1000,gid:100,mode:0o600});
                }
            }
        }
    }

    #[test]
    fn v12_overlay_read_leases_and_exec_snapshots_bind_winner_and_owner() {
        use crate::permissions::{Identity,DescriptorOwner,FileAccess,AuthorizationError};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/bin","/a","/a/bin","/b"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/base/bin/tool",b"lower",0,0o600,false).unwrap();
            v.chmod("/base/bin/tool",0o700).unwrap();
            v.create("/a/bin/tool",b"upper",0,0o600,false).unwrap();
            v.chmod("/a/bin/tool",0o700).unwrap();
            v.create("/base/bin/hidden",b"lower-hidden",0,0o600,false).unwrap();
            v.chmod("/base/bin/hidden",0o700).unwrap();
            v.create("/a/bin/hidden",b"denied",0,0o000,false).unwrap();
            v.symlink("/base/tool","/bin/tool",0).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let a=fs.prepare_overlay_roots(id,"/a",&["/base"],0).unwrap();
        let b=fs.prepare_overlay_roots(id,"/b",&["/base"],0).unwrap();
        let oa=DescriptorOwner{process:1,epoch:1,namespace:11};
        let ob=DescriptorOwner{process:2,epoch:1,namespace:22};
        let child=DescriptorOwner{process:3,epoch:2,namespace:22};
        assert_eq!(fs.overlay_load_executable(id,&a,"/tool").unwrap(),b"upper");
        assert_eq!(fs.overlay_load_executable(id,&b,"/tool").unwrap(),b"lower");
        assert_eq!(fs.overlay_load_executable(id,&a,"/bin/hidden"),Err(AuthorizationError::Denied));
        assert_eq!(fs.open_overlay_read_descriptor(oa,id,&a,"/tool",false),
            Err(AuthorizationError::Filesystem(FsError::SymlinkLoop)));
        assert!(fs.open_overlay_read_descriptor(DescriptorOwner{namespace:0,..oa},id,&a,"/tool",true).is_err());
        let fa=fs.open_overlay_read_descriptor(oa,id,&a,"/tool",true).unwrap();
        let fb=fs.open_overlay_read_descriptor(ob,id,&b,"/tool",true).unwrap();
        let mut buf=[0u8;16];
        assert_eq!(fs.descriptor(oa,fa,id).unwrap().read_at(0,&mut buf).unwrap(),5);
        assert_eq!(&buf[..5],b"upper");
        assert_eq!(fs.descriptor(ob,fb,id).unwrap().read_at(0,&mut buf).unwrap(),5);
        assert_eq!(&buf[..5],b"lower");
        assert!(fs.descriptor(oa,fb,id).is_err());
        assert!(fs.duplicate_descriptor(ob,fb,id,FileAccess::Write).is_err());
        assert!(fs.delegate_descriptor(ob,fb,id,DescriptorOwner{epoch:2,..oa},id).is_err());
        let inherited=fs.delegate_descriptor(ob,fb,id,child,id).unwrap();
        fs.copy_up_visible(id,b.upper(),b.lowers(),"/bin/tool").unwrap();
        fs.authorized_scoped(id,0o022,Some(b.upper())).unwrap().replace("/bin/tool",b"new",0).unwrap();
        // An existing lower read lease remains attached to its original
        // inode; a new lookup sees the copy-up. It cannot acquire write.
        assert_eq!(fs.descriptor(child,inherited,id).unwrap().read_at(0,&mut buf).unwrap(),5);
        assert_eq!(&buf[..5],b"lower");
        let new=fs.open_overlay_read_descriptor(ob,id,&b,"/tool",true).unwrap();
        assert_eq!(fs.descriptor(ob,new,id).unwrap().read_at(0,&mut buf).unwrap(),3);
        assert_eq!(&buf[..3],b"new");
        fs.revoke_descriptors(child);
        assert!(fs.descriptor(child,inherited,id).is_err());
        fs.close_descriptor(oa,fa,id).unwrap();
        fs.close_descriptor(ob,fb,id).unwrap();
        fs.close_descriptor(ob,new,id).unwrap();
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_overlay_mutating_open_copy_up_truncate_and_create_are_scoped() {
        use crate::permissions::{Identity,DescriptorOwner,FileAccess,AuthorizationError};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/sub","/base/locked","/upper","/tight"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/base/sub/file",b"lower",0,0o600,false).unwrap();
            v.create("/base/sub/write-only",b"secret",0,0o200,false).unwrap();
            v.create("/base/sub/denied",b"secret",0,0o400,false).unwrap();
            v.create("/base/locked/file",b"locked",0,0o600,false).unwrap();
            v.chmod("/base/locked",0o555).unwrap();
            v.symlink("/base/link","/sub/file",0).unwrap();
            v.symlink("/base/dangling","/sub/new",0).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let topology=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let tight=fs.prepare_overlay_roots(id,"/tight",&["/base"],1).unwrap();
        fs.admit_overlay_namespace(11,id,topology.clone(),&[]).unwrap();
        fs.admit_overlay_namespace(12,id,tight.clone(),&[]).unwrap();
        let owner=DescriptorOwner{process:1,epoch:1,namespace:11};
        let before=fs.verify_integrity(1024).unwrap();
        for path in ["/sub/denied","/sub/write-only","/locked/file"] {
            assert!(fs.open_overlay_mutating_descriptor(owner,id,&topology,path,FileAccess::ReadWrite,
                false,false,false,false,0o600,0o022,0).is_err());
        }
        assert_eq!(fs.open_overlay_mutating_descriptor(owner,id,&topology,"/link",FileAccess::Write,
            false,false,true,true,0o600,0o022,0),Err(AuthorizationError::Filesystem(FsError::SymlinkLoop)));
        assert_eq!(fs.open_overlay_mutating_descriptor(owner,id,&topology,"/dangling",FileAccess::Write,
            true,true,false,false,0o600,0o022,0),Err(AuthorizationError::Filesystem(FsError::Exists)));
        assert_eq!(fs.open_overlay_mutating_descriptor(DescriptorOwner{namespace:12,..owner},id,&tight,"/sub/file",FileAccess::ReadWrite,
            false,false,false,false,0o600,0o022,0),Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        let fd=fs.open_overlay_mutating_descriptor(owner,id,&topology,"/link",FileAccess::ReadWrite,
            false,false,false,false,0o600,0o022,0).unwrap();
        let mut page=[0;16];
        assert_eq!(fs.descriptor(owner,fd,id).unwrap().read_at(0,&mut page).unwrap(),5);
        assert_eq!(&page[..5],b"lower");
        fs.descriptor(owner,fd,id).unwrap().write_at(0,b"upper",0).unwrap();
        let trunc=fs.open_overlay_mutating_descriptor(owner,id,&topology,"/sub/write-only",FileAccess::Write,
            false,false,true,false,0o600,0o022,0).unwrap();
        assert_eq!(fs.descriptor(owner,trunc,id).unwrap().metadata().unwrap().1.size.get(),0);
        fs.descriptor(owner,trunc,id).unwrap().append(b"x",0).unwrap();
        let new=fs.open_overlay_mutating_descriptor(owner,id,&topology,"/dangling",FileAccess::Write,
            true,false,false,false,0o600,0o022,0).unwrap();
        fs.descriptor(owner,new,id).unwrap().append(b"new",0).unwrap();
        assert_eq!(fs.authorized_scoped(id,0o022,Some(topology.upper())).unwrap().read("/sub/new").unwrap(),b"new");
        assert_eq!(fs.authorized_scoped(id,0o022,Some(topology.upper())).unwrap().read("/sub/file").unwrap(),b"upper");
        assert_eq!(fs.authorized(id,0o022).read("/base/sub/file").unwrap(),b"lower");
        assert_eq!(fs.authorized(id,0o022).path_metadata("/base/sub/write-only",false).is_err(),true);
        for fd in [fd,trunc,new] {fs.close_descriptor(owner,fd,id).unwrap();}
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_immutable_lowers_fence_host_mutations_and_preexisting_descriptors() {
        use crate::permissions::{Identity,DescriptorOwner,FileAccess,AuthorizationError,RootReservation};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/images","/images/base","/images/base/sub","/upper","/other"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/images/base/file",b"lower",0,0o600,false).unwrap();
            v.create("/images/base/sub/aliased",b"alias",0,0o600,false).unwrap();
            v.link_file("/images/base/sub/aliased","/other/alias").unwrap();
            v.symlink("/images/base/link","/file",0).unwrap();
            v.symlink("/other/base","/images/base",0).unwrap();
            v.create("/other/file",b"outside",0,0o600,false).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let topology=fs.prepare_overlay_roots(id,"/upper",&["/images/base"],0).unwrap();
        let owner=DescriptorOwner{process:1,epoch:1,namespace:0};
        let fd=fs.open_scoped_descriptor(owner,id,"/images/base/file",FileAccess::ReadWrite,None).unwrap();
        let alias=fs.open_scoped_descriptor(owner,id,"/other/alias",FileAccess::ReadWrite,None).unwrap();
        let guards=topology.reservations().unwrap();
        fs.install_image_guards(&guards).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        let denied=Err(AuthorizationError::Filesystem(FsError::ReadOnly));
        assert_eq!(fs.descriptor(owner,fd,id).unwrap().append(b"x",1),denied);
        assert_eq!(fs.descriptor(owner,fd,id).unwrap().truncate(0,1),denied);
        assert_eq!(fs.descriptor(owner,alias,id).unwrap().write_at(0,b"x",1),
            Err(AuthorizationError::Filesystem(FsError::ReadOnly)));
        {
            let mut v=fs.authorized(id,0o022);
            assert_eq!(v.replace("/other/base/file",b"x",0),denied);
            assert_eq!(v.chmod("/images/base/file",0o777),denied);
            assert_eq!(v.set_mtime("/images/base/file",1),denied);
            assert_eq!(v.create("/images/base/new",b"x",0,0o600,false),denied);
            assert_eq!(v.create("/images/base/newdir",b"",0,0o755,true),denied);
            assert_eq!(v.symlink("/images/base/newlink","/file",0),denied);
            assert_eq!(v.unlink_file("/images/base/link"),denied);
            assert_eq!(v.unlink_file("/other/alias"),denied);
            assert_eq!(v.link_file("/other/alias","/other/newalias"),denied);
            assert_eq!(v.rename_file("/other/file","/images/base/new",0),denied);
            assert_eq!(v.rename_replace_file("/other/file","/images/base/file",0),denied);
            assert_eq!(v.rename_directory("/images","/moved",0),denied);
            assert_eq!(v.rename_directory("/images/base/sub","/other/sub",0),denied);
        }
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        // Disjoint host writes and upper copy-up remain permitted.
        fs.authorized(id,0o022).replace("/other/file",b"changed",0).unwrap();
        fs.copy_up_visible(id,topology.upper(),topology.lowers(),"/file").unwrap();
        fs.authorized_scoped(id,0o022,Some(topology.upper())).unwrap().replace("/file",b"upper",0).unwrap();
        assert_eq!(fs.authorized(id,0o022).read("/images/base/file").unwrap(),b"lower");
        // Failed rebuilding of guards must retain the old protection.
        let (stale,_)=fs.namespace_root(id,"/other",true).unwrap();
        fs.authorized(id,0o022).rename_directory("/other","/new-other",0).unwrap();
        fs.authorized(id,0o022).create("/other",b"",0,0o755,true).unwrap();
        // This token still denotes the moved inode; use an actually
        // deleted empty root to exercise the failed rebuild path.
        fs.authorized(id,0o022).create("/gone",b"",0,0o755,true).unwrap();
        let (gone,_)=fs.namespace_root(id,"/gone",true).unwrap();
        fs.authorized(id,0o022).remove_directory("/gone").unwrap();
        assert!(fs.install_image_guards(&[RootReservation::shared_lower(gone).unwrap()]).is_err());
        assert_eq!(fs.descriptor(owner,fd,id).unwrap().append(b"x",1),denied);
        // One of two owners leaving must not drop the same image pin.
        let shared=RootReservation::shared_lower(topology.lowers()[0]).unwrap();
        fs.install_image_guards(&[shared,shared]).unwrap();
        fs.install_image_guards(&[shared]).unwrap();
        assert_eq!(fs.descriptor(owner,fd,id).unwrap().append(b"x",1),denied);
        fs.install_image_guards(&[]).unwrap();
        fs.descriptor(owner,fd,id).unwrap().append(b"!",1).unwrap();
        assert_eq!(fs.authorized(id,0o022).read("/images/base/file").unwrap(),b"lower!");
        fs.close_descriptor(owner,fd,id).unwrap();
        fs.close_descriptor(owner,alias,id).unwrap();
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
        let _=stale;
    }

    #[test]
    fn v12_overlay_write_open_survives_each_copy_or_truncate_publication_cut() {
        use crate::permissions::{Identity,DescriptorOwner,FileAccess};
        let mut src=image_with_blocks(256);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,256,policy).unwrap();
        let mut editor=OfflineV12::open(dst,256).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/sub","/upper"] {v.create(p,b"",0,0o755,true).unwrap();}
            v.create("/base/sub/file",b"lower",0,0o600,false).unwrap();
        }
        let generation=editor.fs().generation();
        let before=editor.into_device();
        for op in 0..3 {
            let attempt=|disk:CrashDisk| {
                let mut fs=RestrictedV12::open(disk,256).unwrap();
                let topo=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
                fs.admit_overlay_namespace(11,id,topo.clone(),&[]).unwrap();
                let owner=DescriptorOwner{process:1,epoch:1,namespace:11};
                let path=if op==2{"/sub/new"}else{"/sub/file"};
                let result=fs.open_overlay_mutating_descriptor(owner,id,&topo,path,FileAccess::ReadWrite,
                    op==2,op==2,op==1,false,0o600,0o022,9);
                (result,fs.0.into_device())
            };
            let (ok,complete)=attempt(CrashDisk{durable:before.clone(),pending:alloc::collections::BTreeMap::new(),
                ops:0,cut:usize::MAX,torn:false});
            ok.unwrap();
            assert!(complete.ops>0 && complete.pending.is_empty());
            for torn in [false,true] {
                for cut in 0..complete.ops {
                    let (result,disk)=attempt(CrashDisk{durable:before.clone(),pending:alloc::collections::BTreeMap::new(),
                        ops:0,cut,torn});
                    assert!(result.is_err(),"op {op}, cut {cut}");
                    let mut fs=RestrictedV12::open(disk.durable,256).unwrap();
                    let observed=fs.0.generation();
                    assert!(observed==generation || observed==generation+1);
                    let topo=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
                    if observed==generation {
                        assert!(fs.authorized_scoped(id,0o022,Some(topo.upper())).unwrap().list("/sub").is_err());
                    } else {
                        let path=if op==2{"/sub/new"}else{"/sub/file"};
                        let data=fs.authorized_scoped(id,0o022,Some(topo.upper())).unwrap().read(path).unwrap();
                        assert_eq!(data,if op==0{b"lower".as_slice()}else{b"".as_slice()});
                    }
                    assert_eq!(fs.authorized(id,0o022).read("/base/sub/file").unwrap(),b"lower");
                    assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
                }
            }
        }
    }

    #[test]
    fn v12_overlay_path_mutation_publication_cuts_are_atomic() {
        use crate::permissions::{Identity,OverlayUpdate};
        let mut src=image_with_blocks(256);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,256,policy).unwrap();
        let mut editor=OfflineV12::open(dst,256).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/a","/base/a/b","/base/a/c","/upper"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/base/a/b/file",b"lower",0,0o600,false).unwrap();
        }
        let generation=editor.fs().generation();
        let before=editor.into_device();
        for op in 0..5 {
            let attempt=|disk:CrashDisk| {
                let mut fs=RestrictedV12::open(disk,256).unwrap();
                let topo=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
                fs.admit_overlay_namespace(11,id,topo.clone(),&[]).unwrap();
                let result=match op {
                    0=>fs.overlay_create(id,&topo,"/a/b/new",None,0o755,0o022,9),
                    1=>fs.overlay_create(id,&topo,"/a/b/new",Some("file"),0o666,0o022,9),
                    2=>fs.overlay_update(id,&topo,"/a/b/file",OverlayUpdate::Chmod(0o640),9),
                    3=>fs.overlay_update(id,&topo,"/a/b/file",OverlayUpdate::Truncate(2),9),
                    _=>fs.overlay_link(id,&topo,"/a/b/file","/a/c/alias"),
                };
                (result,fs.0.into_device())
            };
            let (ok,complete)=attempt(CrashDisk{durable:before.clone(),pending:alloc::collections::BTreeMap::new(),
                ops:0,cut:usize::MAX,torn:false});
            ok.unwrap();
            assert!(complete.ops>0 && complete.pending.is_empty());
            for torn in [false,true] {
                for cut in 0..complete.ops {
                    let (result,disk)=attempt(CrashDisk{durable:before.clone(),pending:alloc::collections::BTreeMap::new(),
                        ops:0,cut,torn});
                    assert!(result.is_err(),"op {op}, cut {cut}");
                    let mut fs=RestrictedV12::open(disk.durable,256).unwrap();
                    let observed=fs.0.generation();
                    assert!(observed==generation || observed==generation+1);
                    let topo=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
                    assert_eq!(fs.authorized(id,0o022).read("/base/a/b/file").unwrap(),b"lower");
                    let mut v=fs.authorized_scoped(id,0o022,Some(topo.upper())).unwrap();
                    if observed==generation {
                        assert!(v.list("/a").is_err());
                    } else {
                        match op {
                            0=>assert_eq!(v.path_metadata("/a/b/new",false).unwrap().1.file_type,FT_DIR),
                            1=>assert_eq!(v.readlink("/a/b/new").unwrap(),"file"),
                            2=>assert_eq!(v.path_metadata("/a/b/file",false).unwrap().2.mode,0o640),
                            3=>assert_eq!(v.read("/a/b/file").unwrap(),b"lo"),
                            _=>{
                                let (ino,st,_)=v.path_metadata("/a/b/file",false).unwrap();
                                assert_eq!(st.nlink(),2);
                                assert_eq!(v.path_metadata("/a/c/alias",false).unwrap().0,ino);
                            }
                        }
                    }
                    assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
                }
            }
        }
    }

    #[test]
    fn v12_overlay_path_mutations_copy_up_atomically_and_preserve_image() {
        use crate::permissions::{Identity,OverlayUpdate,AuthorizationError};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[101]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/a","/base/a/b","/base/a/c","/base/locked","/upper","/tight"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            for (p,data) in [("/base/a/b/file",b"abcdef".as_slice()),("/base/a/b/alias-source",b"data"),
                ("/base/a/b/hidden",b"h"),("/base/locked/file",b"lock")] {
                v.create(p,data,0,0o600,false).unwrap();
            }
            v.create("/base/a/b/write-only",b"secret",0,0o200,false).unwrap();
            v.chmod("/base/locked",0o555).unwrap();
            v.symlink("/base/link","/a/b/file",0).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let topo=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let tight=fs.prepare_overlay_roots(id,"/tight",&["/base"],2).unwrap();
        fs.admit_overlay_namespace(11,id,topo.clone(),&[]).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        assert_eq!(fs.overlay_create(id,&topo,"/a/b/file",None,0o755,0o022,0),
            Err(AuthorizationError::Filesystem(FsError::Exists)));
        assert!(fs.overlay_create(id,&topo,"/locked/new",None,0o755,0o022,0).is_err());
        assert!(fs.overlay_update(id,&topo,"/",OverlayUpdate::Chmod(0o777),0).is_err());
        assert!(fs.overlay_update(id,&topo,"/a/b/file",OverlayUpdate::Chown(Some(2000),None),0).is_err());
        assert!(fs.overlay_update(id,&topo,"/a/b/file",OverlayUpdate::Chmod(0o4755),0).is_err());
        assert!(fs.overlay_update(id,&topo,"/a/b/file",OverlayUpdate::Chown(None,Some(999)),0).is_err());
        assert_eq!(fs.overlay_link(id,&tight,"/a/b/alias-source","/a/c/alias"),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        fs.overlay_create(id,&topo,"/a/c/newdir",None,0o755,0o022,1).unwrap();
        fs.overlay_create(id,&topo,"/a/c/newdir/link",Some("../../b/file"),0o666,0o022,2).unwrap();
        assert_eq!(fs.overlay_readlink(id,&topo,"/a/c/newdir/link").unwrap(),"../../b/file");
        fs.overlay_update(id,&topo,"/link",OverlayUpdate::Chmod(0o640),3).unwrap();
        fs.overlay_update(id,&topo,"/link",OverlayUpdate::Chown(None,Some(101)),4).unwrap();
        fs.overlay_update(id,&topo,"/link",OverlayUpdate::Utime(123),5).unwrap();
        let (_,st,p)=fs.overlay_path_metadata(id,&topo,"/link",true).unwrap();
        assert_eq!(p,InodePermissions{uid:1000,gid:101,mode:0o640});
        assert_eq!(st.mtime.get(),123);
        fs.overlay_update(id,&topo,"/link",OverlayUpdate::Truncate(3),6).unwrap();
        fs.overlay_update(id,&topo,"/link",OverlayUpdate::Truncate(5),7).unwrap();
        assert_eq!(fs.authorized_scoped(id,0o022,Some(topo.upper())).unwrap().read("/a/b/file").unwrap(),b"abc\0\0");
        fs.overlay_update(id,&topo,"/a/b/write-only",OverlayUpdate::Truncate(0),8).unwrap();
        fs.overlay_link(id,&topo,"/a/b/alias-source","/a/c/alias").unwrap();
        let (one,st,_)=fs.overlay_path_metadata(id,&topo,"/a/b/alias-source",true).unwrap();
        assert_eq!(st.nlink(),2);
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/a/c/alias",true).unwrap().0,one);
        fs.overlay_update(id,&topo,"/a/c/alias",OverlayUpdate::Truncate(0),9).unwrap();
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/a/b/alias-source",true).unwrap().1.size.get(),0);
        fs.overlay_unlink(id,topo.upper(),topo.lowers(),"/a/b/hidden",10).unwrap();
        fs.overlay_create(id,&topo,"/a/b/hidden",None,0o755,0o022,11).unwrap();
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/a/b/hidden",true).unwrap().1.file_type,FT_DIR);
        {
            let mut v=fs.authorized(id,0o022);
            assert_eq!(v.read("/base/a/b/file").unwrap(),b"abcdef");
            assert_eq!(v.read("/base/a/b/alias-source").unwrap(),b"data");
            assert_eq!(v.path_metadata("/base/a/b/alias-source",true).unwrap().1.nlink(),1);
            assert_eq!(v.path_metadata("/base/a/b/file",true).unwrap().2.mode,0o600);
        }
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_overlay_rejects_split_lower_hardlinks_before_publication() {
        use crate::permissions::{Identity};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/sub","/upper"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/base/sub/file",b"data",0,0o600,false).unwrap();
            v.link_file("/base/sub/file","/base/alias").unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let topo=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        fs.admit_overlay_namespace(11,id,topo.clone(),&[]).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        // Renaming to an existing alias is a no-op, not a copy-up.
        fs.overlay_rename(id,topo.upper(),topo.lowers(),"/alias","/sub/file",0).unwrap();
        assert!(fs.overlay_path_metadata(id,&topo,"/moved",true).is_err());
        assert!(fs.overlay_path_metadata(id,&topo,"/moved-dir",true).is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        let (ino,st,_)=fs.overlay_path_metadata(id,&topo,"/alias",true).unwrap();
        assert_eq!(st.nlink(),2);
        assert_eq!(st.size.get(),4);
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/sub/file",true).unwrap().0,ino);
        fs.overlay_rename(id,topo.upper(),topo.lowers(),"/alias","/moved",0).unwrap();
        assert!(fs.overlay_path_metadata(id,&topo,"/alias",true).is_err());
        let (moved,st,_)=fs.overlay_path_metadata(id,&topo,"/moved",true).unwrap();
        assert_eq!(st.nlink(),2);
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/sub/file",true).unwrap().0,moved);
        assert_eq!(fs.authorized(id,0o022).read("/base/alias").unwrap(),b"data");
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_overlay_rename_preserves_complete_lower_hardlink_group() {
        use crate::permissions::{Identity,OverlayUpdate};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/sub","/base/sub/nested","/upper"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/base/sub/file",b"data",0,0o600,false).unwrap();
            v.link_file("/base/sub/file","/base/sub/nested/alias").unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let topo=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        fs.admit_overlay_namespace(11,id,topo.clone(),&[]).unwrap();
        fs.overlay_rename(id,topo.upper(),topo.lowers(),"/sub","/moved",0).unwrap();
        let (ino,st,_)=fs.overlay_path_metadata(id,&topo,"/moved/file",true).unwrap();
        assert_eq!(st.nlink(),2);
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/moved/nested/alias",true).unwrap().0,ino);
        fs.overlay_update(id,&topo,"/moved/nested/alias",OverlayUpdate::Truncate(0),0).unwrap();
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/moved/file",true).unwrap().1.size.get(),0);
        assert_eq!(fs.authorized(id,0o022).read("/base/sub/file").unwrap(),b"data");
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_overlay_write_open_preserves_same_parent_hardlinks() {
        use crate::permissions::{Identity,DescriptorOwner,FileAccess};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/sub","/upper"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/base/sub/file",b"data",0,0o600,false).unwrap();
            v.link_file("/base/sub/file","/base/sub/alias").unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let topo=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        fs.admit_overlay_namespace(11,id,topo.clone(),&[]).unwrap();
        let owner=DescriptorOwner{process:1,epoch:1,namespace:11};
        let fd=fs.open_overlay_mutating_descriptor(owner,id,&topo,"/sub/alias",
            FileAccess::ReadWrite,false,false,false,false,0o600,0o022,0).unwrap();
        fs.descriptor(owner,fd,id).unwrap().write_at(0,b"new!",0).unwrap();
        let (ino,st,_)=fs.overlay_path_metadata(id,&topo,"/sub/file",true).unwrap();
        assert_eq!(st.nlink(),2);
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/sub/alias",true).unwrap().0,ino);
        assert_eq!(fs.authorized_scoped(id,0o022,Some(topo.upper())).unwrap().read("/sub/file").unwrap(),b"new!");
        assert_eq!(fs.authorized(id,0o022).read("/base/sub/file").unwrap(),b"data");
        fs.close_descriptor(owner,fd,id).unwrap();
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_overlay_write_open_preserves_cross_directory_hardlinks() {
        use crate::permissions::{Identity,DescriptorOwner,FileAccess};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/sub","/upper"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/base/sub/file",b"data",0,0o600,false).unwrap();
            v.link_file("/base/sub/file","/base/alias").unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let topo=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        fs.admit_overlay_namespace(11,id,topo.clone(),&[]).unwrap();
        let owner=DescriptorOwner{process:1,epoch:1,namespace:11};
        let fd=fs.open_overlay_mutating_descriptor(owner,id,&topo,"/alias",
            FileAccess::ReadWrite,false,false,false,false,0o600,0o022,0).unwrap();
        fs.descriptor(owner,fd,id).unwrap().write_at(0,b"new!",0).unwrap();
        let (ino,st,_)=fs.overlay_path_metadata(id,&topo,"/sub/file",true).unwrap();
        assert_eq!(st.nlink(),2);
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/alias",true).unwrap().0,ino);
        assert_eq!(fs.authorized_scoped(id,0o022,Some(topo.upper())).unwrap().read("/sub/file").unwrap(),b"new!");
        assert_eq!(fs.authorized(id,0o022).read("/base/sub/file").unwrap(),b"data");
        fs.close_descriptor(owner,fd,id).unwrap();
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_overlay_metadata_copy_up_preserves_cross_directory_aliases() {
        use crate::permissions::{Identity,OverlayUpdate};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/sub","/upper"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/base/sub/file",b"data",0,0o600,false).unwrap();
            v.link_file("/base/sub/file","/base/alias").unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let topo=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        fs.admit_overlay_namespace(11,id,topo.clone(),&[]).unwrap();
        fs.overlay_update(id,&topo,"/sub/file",OverlayUpdate::Chmod(0o640),0).unwrap();
        let (ino,st,p)=fs.overlay_path_metadata(id,&topo,"/alias",true).unwrap();
        assert_eq!(st.nlink(),2);
        assert_eq!(p.mode,0o640);
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/sub/file",true).unwrap().0,ino);
        fs.overlay_update(id,&topo,"/alias",OverlayUpdate::Truncate(0),0).unwrap();
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/sub/file",true).unwrap().1.size.get(),0);
        assert_eq!(fs.authorized(id,0o022).read("/base/sub/file").unwrap(),b"data");
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_overlay_link_extends_lower_hardlink_group_atomically() {
        use crate::permissions::{Identity,OverlayUpdate};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/sub","/base/other","/upper","/tight"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/base/sub/file",b"data",0,0o600,false).unwrap();
            v.link_file("/base/sub/file","/base/alias").unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let topo=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let tight=fs.prepare_overlay_roots(id,"/tight",&["/base"],3).unwrap();
        fs.admit_overlay_namespace(11,id,topo.clone(),&[]).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        assert!(fs.overlay_link(id,&tight,"/alias","/other/new").is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        fs.overlay_link(id,&topo,"/alias","/other/new").unwrap();
        let (ino,st,_)=fs.overlay_path_metadata(id,&topo,"/alias",true).unwrap();
        assert_eq!(st.nlink(),3);
        for p in ["/sub/file","/other/new"] {
            assert_eq!(fs.overlay_path_metadata(id,&topo,p,true).unwrap().0,ino);
        }
        fs.overlay_update(id,&topo,"/other/new",OverlayUpdate::Truncate(0),0).unwrap();
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/sub/file",true).unwrap().1.size.get(),0);
        assert_eq!(fs.authorized(id,0o022).read("/base/sub/file").unwrap(),b"data");
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_overlay_tree_rename_preserves_external_hardlink_alias() {
        use crate::permissions::{Identity,OverlayUpdate};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/sub","/base/other","/upper"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/base/sub/file",b"data",0,0o600,false).unwrap();
            v.link_file("/base/sub/file","/base/other/alias").unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let topo=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        fs.admit_overlay_namespace(11,id,topo.clone(),&[]).unwrap();
        fs.overlay_rename(id,topo.upper(),topo.lowers(),"/sub","/moved",0).unwrap();
        let (ino,st,_)=fs.overlay_path_metadata(id,&topo,"/moved/file",true).unwrap();
        assert_eq!(st.nlink(),2);
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/other/alias",true).unwrap().0,ino);
        fs.overlay_update(id,&topo,"/other/alias",OverlayUpdate::Truncate(0),0).unwrap();
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/moved/file",true).unwrap().1.size.get(),0);
        assert!(fs.overlay_path_metadata(id,&topo,"/sub/file",true).is_err());
        assert_eq!(fs.authorized(id,0o022).read("/base/sub/file").unwrap(),b"data");
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_multi_mount_table_routes_components_and_checks_reservations() {
        use crate::permissions::{Identity,OverlayMountTable};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/root","/data","/nested"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let root=fs.prepare_overlay_roots(id,"/root",&["/base"],0).unwrap();
        let data=fs.prepare_overlay_roots(id,"/data",&["/base"],0).unwrap();
        let nested=fs.prepare_overlay_roots(id,"/nested",&["/base"],0).unwrap();
        let mut table=OverlayMountTable::new(root.clone());
        table.add("/data",data.clone()).unwrap();
        table.add("/data/log",nested.clone()).unwrap();
        assert_eq!(table.route("/data/log/file").unwrap(),(&nested,"/file"));
        assert_eq!(table.route("/data").unwrap(),(&data,"/"));
        assert_eq!(table.route("/database").unwrap(),(&root,"/database"));
        assert_eq!(table.mount_path("/data/log/file").unwrap(),"/data/log");
        assert_eq!(table.mount_path("/data/logbook").unwrap(),"/data");
        assert_eq!(table.mount_path("/database").unwrap(),"/");
        for bad in ["/data/../file","/data//file","/data/.socker-ocultos/file","data/file","/data/"] {
            assert!(table.route(bad).is_err());
            assert!(table.mount_path(bad).is_err());
        }
        assert!(table.add("/data",root.clone()).is_err());
        assert!(table.add("/bad//path",root.clone()).is_err());
        assert!(fs.revalidate_overlay_mounts(id,&table,&[]).unwrap());
        assert_eq!(table.reservations().unwrap().len(),6);
        let mut conflict=table.clone();
        conflict.add("/conflict",root.clone()).unwrap();
        assert!(!fs.revalidate_overlay_mounts(id,&conflict,&[]).unwrap());
        assert!(fs.admit_overlay_mounts(1,id,conflict,&[]).is_err());
        assert!(fs.live_overlay_reservations().unwrap().is_empty());
        fs.admit_overlay_mounts(1,id,table.clone(),&[]).unwrap();
        assert_eq!(fs.registered_overlay_mounts(1).unwrap(),&table);
        assert_eq!(fs.live_overlay_reservations().unwrap().len(),6);
        assert!(fs.registered_overlay(1).is_err());
        assert_eq!(fs.mount_namespace_for_root(Some(root.upper())).unwrap(),Some(1));
        assert!(fs.mount_namespace_for_root(Some(data.upper())).is_err());
        assert!(fs.overlay_for_upper(Some(data.upper())).is_err());
        assert!(fs.admit_overlay_namespace(2,id,root.clone(),&[]).is_err());
        fs.retire_overlay_namespace(1).unwrap();
        assert!(fs.registered_overlay_mounts(1).is_err());
        assert!(fs.live_overlay_reservations().unwrap().is_empty());
        assert!(fs.admit_overlay_mounts(1,id,table,&[]).is_err());
        fs.admit_overlay_namespace(2,id,root.clone(),&[]).unwrap();
        assert_eq!(fs.registered_overlay(2).unwrap(),&root);
    }

    #[test]
    fn v12_multi_mount_canonical_walk_crosses_links_and_parent_components() {
        use crate::permissions::{Identity,OverlayMountTable};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/root","/data","/root/mnt","/root/locked","/nested"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/root/file",b"root",0,0o600,false).unwrap();
            v.create("/data/file",b"data",0,0o600,false).unwrap();
            v.symlink("/root/link","/mnt/file",0).unwrap();
            v.symlink("/data/back","../file",0).unwrap();
            v.symlink("/data/absolute","/file",0).unwrap();
            v.chmod("/root/locked",0o000).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let root=fs.prepare_overlay_roots(id,"/root",&["/base"],0).unwrap();
        let data=fs.prepare_overlay_roots(id,"/data",&["/base"],0).unwrap();
        let nested=fs.prepare_overlay_roots(id,"/nested",&["/base"],0).unwrap();
        let mut table=OverlayMountTable::new(root);
        table.add("/mnt",data).unwrap();
        table.add("/locked",nested).unwrap();
        fs.admit_overlay_mounts(1,id,table,&[]).unwrap();
        for (path,expected) in [("/link","/mnt/file"),("/mnt/back","/file"),
            ("/mnt/absolute","/file"),("/mnt/../file","/file")] {
            assert_eq!(fs.canonical_overlay_mount_path(1,id,path,true,false).unwrap(),expected);
        }
        assert_eq!(fs.canonical_overlay_mount_path(1,id,"/mnt/back",false,false).unwrap(),"/mnt/back");
        assert_eq!(fs.canonical_overlay_mount_path(1,id,"/mnt/new",true,true).unwrap(),"/mnt/new");
        assert!(fs.canonical_overlay_mount_path(1,id,"/locked/file",true,true).is_err());
        assert!(fs.canonical_overlay_mount_path(1,id,"/mnt/../../file",true,false).is_err());
        use crate::permissions::{DescriptorOwner,FileAccess};
        let owner=DescriptorOwner{process:1,epoch:1,namespace:1};
        let fd=fs.open_mounted_read_descriptor(owner,id,"/link",true).unwrap();
        let mut buf=[0u8;4];
        fs.descriptor(owner,fd,id).unwrap().read_at(0,&mut buf).unwrap();
        assert_eq!(&buf,b"data");
        fs.close_descriptor(owner,fd,id).unwrap();
        let fd=fs.open_mounted_mutating_descriptor(owner,id,"/mnt/back",FileAccess::ReadWrite,
            false,false,true,false,0o600,0o022,0).unwrap();
        fs.descriptor(owner,fd,id).unwrap().write_at(0,b"new",0).unwrap();
        fs.close_descriptor(owner,fd,id).unwrap();
        assert_eq!(fs.authorized(id,0o022).read("/root/file").unwrap(),b"new");
        assert_eq!(fs.authorized(id,0o022).read("/data/file").unwrap(),b"data");
        assert!(fs.open_mounted_mutating_descriptor(owner,id,"/locked/new",FileAccess::ReadWrite,
            true,false,false,false,0o600,0o022,0).is_err());
        let root_fd=fs.open_overlay_directory_descriptor(owner,id,"/",false).unwrap();
        let mount_fd=fs.open_overlay_directory_descriptor(owner,id,"/mnt",false).unwrap();
        let root_ino=fs.overlay_directory_metadata(owner,root_fd,id).unwrap().0;
        let mount_ino=fs.overlay_directory_metadata(owner,mount_fd,id).unwrap().0;
        assert_eq!(fs.mounted_directory_identity(1,id,"/mnt").unwrap(),(mount_ino,alloc::string::String::from("/mnt")));
        assert_eq!(fs.mounted_directory_path_for_inode(1,id,mount_ino,"/mnt").unwrap(),"/mnt");
        assert!(fs.mounted_directory_path_for_inode(1,id,mount_ino,"/").is_err());
        assert_eq!(fs.mounted_directory_path_for_inode(1,id,root_ino,"/").unwrap(),"/");
        let page=fs.overlay_directory_page(owner,mount_fd,id,0,64,true).unwrap();
        assert_eq!(page[0].1,mount_ino);
        assert_eq!(page[1].1,root_ino);
        let root_page=fs.overlay_directory_page(owner,root_fd,id,0,64,true).unwrap();
        assert!(root_page.iter().any(|(name,ino,_)|name=="mnt" && *ino==mount_ino));
        let relative=fs.overlay_directory_relative(owner,mount_fd,id,"../file").unwrap();
        assert_eq!(fs.canonical_overlay_mount_path(1,id,&relative,true,false).unwrap(),"/file");
        fs.close_descriptor(owner,root_fd,id).unwrap();
        fs.close_descriptor(owner,mount_fd,id).unwrap();
        use crate::permissions::OverlayUpdate;
        fs.mounted_create(1,id,"/mnt/dir",None,0o755,0o022,0).unwrap();
        fs.mounted_create(1,id,"/mnt/dir/link",Some("/file"),0o777,0o022,0).unwrap();
        assert_eq!(fs.mounted_readlink(1,id,"/mnt/dir/link").unwrap(),"/file");
        fs.mounted_check_access(1,id,"/mnt/dir/link",4).unwrap();
        fs.mounted_update(1,id,"/mnt/dir/link",OverlayUpdate::Chmod(0o640),0).unwrap();
        assert_eq!(fs.mounted_path_metadata(1,id,"/file",true).unwrap().2.mode,0o640);
        fs.mounted_link(1,id,"/mnt/file","/mnt/dir/alias").unwrap();
        fs.mounted_rename(1,id,"/mnt/dir/alias","/mnt/dir/moved",0).unwrap();
        assert_eq!(fs.mounted_path_metadata(1,id,"/mnt/file",true).unwrap().0,
            fs.mounted_path_metadata(1,id,"/mnt/dir/moved",true).unwrap().0);
        let before=fs.verify_integrity(1024).unwrap();
        assert!(fs.mounted_link(1,id,"/file","/mnt/cross").is_err());
        assert!(fs.mounted_rename(1,id,"/mnt/file","/cross",0).is_err());
        assert!(fs.mounted_rename(1,id,"/mnt","/elsewhere",0).is_err());
        assert!(fs.mounted_remove(1,id,"/mnt",true,0).is_err());
        assert!(fs.mounted_update(1,id,"/mnt",OverlayUpdate::Chmod(0),0).is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        fs.mounted_remove(1,id,"/mnt/dir/moved",false,0).unwrap();
        fs.mounted_remove(1,id,"/mnt/dir/link",false,0).unwrap();
        fs.mounted_remove(1,id,"/mnt/dir",true,0).unwrap();
        assert!(fs.mounted_path_metadata(1,id,"/mnt/dir",true).is_err());
    }

    #[test]
    fn v12_prepared_overlay_spawn_rejects_stale_elf_and_cwd_generation() {
        use crate::permissions::Identity;
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/bin","/base/work","/upper","/outside"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/base/bin/tool",b"old",0,0o600,false).unwrap();
            v.chmod("/base/bin/tool",0o700).unwrap();
            v.create("/outside/file",b"x",0,0o600,false).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let stale=fs.prepare_overlay_spawn(id,"/upper",&["/base"],0).unwrap();
        assert_eq!(fs.prepared_overlay_executable(&stale,id,"/bin/tool").unwrap(),b"old");
        assert_eq!(fs.prepared_overlay_directory(&stale,id,"/work").unwrap().1,"/work");
        fs.authorized(id,0o022).replace("/base/bin/tool",b"new",0).unwrap();
        assert!(!fs.overlay_spawn_current(&stale).unwrap());
        assert!(fs.prepared_overlay_executable(&stale,id,"/bin/tool").is_err());
        assert!(fs.prepared_overlay_directory(&stale,id,"/work").is_err());
        assert!(!fs.publish_overlay_spawn(11,id,stale,&[]).unwrap());
        assert!(fs.live_overlay_reservations().unwrap().is_empty());
        let candidate=fs.prepare_overlay_spawn(id,"/upper",&["/base"],0).unwrap();
        fs.authorized(id,0o022).replace("/outside/file",b"y",0).unwrap();
        assert!(!fs.publish_overlay_spawn(11,id,candidate,&[]).unwrap());
        let current=fs.prepare_overlay_spawn(id,"/upper",&["/base"],0).unwrap();
        assert_eq!(fs.prepared_overlay_executable(&current,id,"/bin/tool").unwrap(),b"new");
        assert!(fs.publish_overlay_spawn(11,id,current,&[]).unwrap());
        assert!(fs.authorized(id,0o022).replace("/base/bin/tool",b"bad",0).is_err());
        fs.retire_overlay_namespace(11).unwrap();
        fs.authorized(id,0o022).replace("/base/bin/tool",b"released",0).unwrap();
    }

    #[test]
    fn v12_shared_volume_allows_live_reader_and_writer_but_not_image_alias() {
        use crate::permissions::{Identity,OverlayMountTable,DescriptorOwner,FileAccess};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/data","/a","/b","/c","/volume"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/volume/file",b"old",0,0o600,false).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let mut a=OverlayMountTable::new(fs.prepare_overlay_roots(id,"/a",&["/base"],0).unwrap());
        let mut b=OverlayMountTable::new(fs.prepare_overlay_roots(id,"/b",&["/base"],0).unwrap());
        a.add("/data",fs.prepare_shared_volume(id,"/volume",true).unwrap()).unwrap();
        b.add("/data",fs.prepare_shared_volume(id,"/volume",false).unwrap()).unwrap();
        fs.admit_overlay_mounts(1,id,a,&[]).unwrap();
        fs.admit_overlay_mounts(2,id,b,&[]).unwrap();
        let image=fs.prepare_overlay_roots(id,"/c",&["/volume"],0).unwrap();
        assert!(fs.admit_overlay_namespace(3,id,image,&[]).is_err());
        let reader=DescriptorOwner{process:1,epoch:1,namespace:1};
        let writer=DescriptorOwner{process:2,epoch:1,namespace:2};
        let r=fs.open_mounted_read_descriptor(reader,id,"/data/file",true).unwrap();
        let w=fs.open_mounted_mutating_descriptor(writer,id,"/data/file",FileAccess::ReadWrite,
            false,false,true,false,0o600,0o022,0).unwrap();
        fs.descriptor(writer,w,id).unwrap().write_at(0,b"new",0).unwrap();
        let mut buf=[0;3];
        fs.descriptor(reader,r,id).unwrap().read_at(0,&mut buf).unwrap();
        assert_eq!(&buf,b"new");
        assert!(fs.open_mounted_mutating_descriptor(reader,id,"/data/file",FileAccess::ReadWrite,
            false,false,true,false,0o600,0o022,0).is_err());
        fs.close_descriptor(writer,w,id).unwrap();
        fs.close_descriptor(reader,r,id).unwrap();
        fs.retire_overlay_namespace(1).unwrap();
        fs.retire_overlay_namespace(2).unwrap();
    }

    #[test]
    fn v12_namespace_registry_scales_beyond_256_and_preserves_retired_leases(){
        use crate::permissions::{Identity,OverlayMountTable,DescriptorOwner,RegistryLimits};
        let mut src=image_with_blocks(128);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,128,policy).unwrap();
        let mut editor=OfflineV12::open(dst,128).unwrap();
        let id=Identity{uid:0,gid:0,groups:&[]};
        {
            let mut view=editor.authorized(id,0o022);
            view.create("/shared",b"",0,0o755,true).unwrap();
            view.create("/shared/file",b"data",0,0o600,false).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),128).unwrap();
        let topology=OverlayMountTable::new(fs.prepare_shared_volume(id,"/shared",true).unwrap());
        fs.set_registry_limits(RegistryLimits{descriptors:None,namespaces:Some(270)});
        for ns in 1..=270{
            fs.admit_overlay_mounts(ns,id,topology.clone(),&[]).unwrap();
        }
        assert!(fs.admit_overlay_mounts(271,id,topology.clone(),&[]).is_err());
        let owner=DescriptorOwner{process:7,epoch:1,namespace:270};
        let fd=fs.open_mounted_read_descriptor(owner,id,"/file",true).unwrap();
        fs.retire_overlay_namespace(270).unwrap();
        assert!(fs.admit_overlay_mounts(271,id,topology.clone(),&[]).is_err());
        let mut out=[0;4];
        assert_eq!(fs.descriptor(owner,fd,id).unwrap().read_at(0,&mut out).unwrap(),4);
        assert_eq!(&out,b"data");
        fs.close_descriptor(owner,fd,id).unwrap();
        fs.admit_overlay_mounts(271,id,topology.clone(),&[]).unwrap();
        assert!(fs.admit_overlay_mounts(270,id,topology,&[]).is_err());
        for ns in 1..270{fs.retire_overlay_namespace(ns).unwrap();}
        fs.retire_overlay_namespace(271).unwrap();
    }

    #[test]
    fn v12_shared_policy_rejects_cross_root_links_and_nested_roots() {
        use crate::permissions::{Identity,SharedVolumeLimits,AuthorizationError};
        use crate::shared_policy::{SharedVolumePolicy,SharedVolumePolicyEntry};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut view=editor.authorized(id,0o022);
            for p in ["/a","/b","/outside","/empty"] {
                view.create(p,b"",0,0o755,true).unwrap();
            }
            view.create("/a/file",b"a",0,0o600,false).unwrap();
            view.create("/outside/file",b"x",0,0o600,false).unwrap();
            view.link_file("/a/file","/a/inside").unwrap();
        }
        let a=editor.fs().resolve("/a").unwrap();
        let b=editor.fs().resolve("/b").unwrap();
        let empty=editor.fs().resolve("/empty").unwrap();
        let limits=SharedVolumeLimits{logical_bytes:4096,data_blocks:1,metadata_items:16};
        let volume_id=[11;16];
        let registry=SharedVolumePolicy::new(volume_id,1,alloc::vec![
            SharedVolumePolicyEntry{root_inode:a,owner_uid:id.uid,limits},
            SharedVolumePolicyEntry{root_inode:b,owner_uid:id.uid,limits},
            SharedVolumePolicyEntry{root_inode:empty,owner_uid:id.uid,limits},
        ]).unwrap().encode().unwrap();
        let mut fs=RestrictedV12::open_streaming_with_shared_policy(
            editor.into_device(),512,&registry,volume_id,1).unwrap();
        // Internal aliases are not a second data charge.
        let (root,_)=fs.namespace_root(id,"/a",false).unwrap();
        let mut budget=1024;
        let usage=crate::permissions::root_storage_usage(&mut fs.0,root,&mut budget).unwrap();
        assert_eq!(usage.logical_bytes,1);
        assert_eq!(usage.data_blocks,1);
        assert_eq!(usage.inode_items,2);
        assert_eq!(usage.dirent_items,2);
        let before=fs.verify_integrity(1024).unwrap();
        for (old,new) in [("/a/file","/outside/escape"),("/a/file","/b/escape"),
                          ("/outside/file","/b/import")] {
            assert_eq!(fs.authorized(id,0o022).link_file(old,new),
                Err(AuthorizationError::Filesystem(FsError::ReadOnly)));
            assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        }
        // Moving just one name of an internally linked file also creates
        // a cross-root alias and must roll back.
        assert_eq!(fs.authorized(id,0o022).rename_file("/a/inside","/outside/escape",0),
            Err(AuthorizationError::Filesystem(FsError::ReadOnly)));
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        assert!(fs.authorized(id,0o022).rename_directory("/b","/a/nested",0).is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        assert!(fs.authorized(id,0o022).remove_directory("/empty").is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        // Positive control: an entire root may be renamed without changing
        // identity or its charge. An internal link may be removed.
        fs.authorized(id,0o022).rename_directory("/a","/renamed",0).unwrap();
        fs.authorized(id,0o022).unlink_file("/renamed/inside").unwrap();
        assert_eq!(fs.authorized(id,0o022).link_file("/renamed/file","/outside/escape"),
            Err(AuthorizationError::Filesystem(FsError::ReadOnly)));
        fs.verify_integrity(1024).unwrap();

        // A preexisting cross-root link created on an unprotected offline
        // image is also rejected at restoration, before a writer exists.
        let mut offline=OfflineV12::open(fs.0.into_device(),512).unwrap();
        offline.authorized(id,0o022).link_file("/renamed/file","/outside/escape").unwrap();
        assert!(matches!(RestrictedV12::open_streaming_with_shared_policy(
            offline.into_device(),512,&registry,volume_id,1),Err(FsError::ReadOnly)));
    }

    #[test]
    fn v12_restored_shared_policy_survives_last_lease_and_reopen() {
        use crate::permissions::{Identity,OverlayMountTable,SharedVolumeLimits,
            AuthorizationError};
        use crate::shared_policy::{SharedVolumePolicy,SharedVolumePolicyEntry};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut view=editor.authorized(id,0o022);
            for p in ["/base","/base/data","/upper","/volume"] {
                view.create(p,b"",0,0o755,true).unwrap();
            }
            view.create("/volume/one",b"a",0,0o600,false).unwrap();
            view.create("/volume/two",b"",0,0o600,false).unwrap();
        }
        let ino=editor.fs().resolve("/volume").unwrap();
        let limits=SharedVolumeLimits{logical_bytes:4096,data_blocks:1,metadata_items:16};
        let volume_id=[9;16];
        let registry=SharedVolumePolicy::new(volume_id,1,alloc::vec![
            SharedVolumePolicyEntry{root_inode:ino,owner_uid:id.uid,limits}
        ]).unwrap().encode().unwrap();
        let mut fs=RestrictedV12::open_streaming_with_shared_policy(
            editor.into_device(),512,&registry,volume_id,1).unwrap();
        // No namespace has been created yet. A host mutation must still
        // respect the policy and leave the committed tree unchanged.
        let before=fs.verify_integrity(1024).unwrap();
        assert_eq!(fs.authorized(id,0o022).replace("/volume/two",b"b",0),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        let mut bad=OverlayMountTable::new(fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap());
        bad.add("/data",fs.prepare_shared_volume(id,"/volume",true).unwrap()
            .with_shared_volume_limits(SharedVolumeLimits{data_blocks:2,..limits}).unwrap()).unwrap();
        assert!(fs.admit_overlay_mounts(1,id,bad,&[]).is_err());
        let mut table=OverlayMountTable::new(fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap());
        table.add("/data",fs.prepare_shared_volume(id,"/volume",false).unwrap()).unwrap();
        fs.admit_overlay_mounts(1,id,table,&[]).unwrap();
        fs.retire_overlay_namespace(1).unwrap();
        assert!(fs.live_overlay_reservations().unwrap().is_empty());
        assert_eq!(fs.authorized(id,0o022).replace("/volume/two",b"b",0),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        // Simulate reboot through the journal-aware mount, with the
        // independently selected revision and its full SHA-256 digest.
        use crate::shared_policy::journal::{BlockPolicyJournal,PolicyAnchor,
            PolicyAuthority,JOURNAL_BLOCKS};
        struct TestAuthority(PolicyAnchor);
        impl PolicyAuthority for TestAuthority {
            fn read_anchor(&mut self)->Result<PolicyAnchor,FsError>{Ok(self.0)}
            fn compare_exchange_anchor(&mut self,old:PolicyAnchor,new:PolicyAnchor)->Result<(),FsError>{
                if self.0!=old || old.revision.checked_add(1)!=Some(new.revision)
                    || old.volume_id!=new.volume_id || old.slot==new.slot {
                    return Err(FsError::Corrupt);
                }
                self.0=new;
                Ok(())
            }
            fn sha256(&self,bytes:&[u8])->[u8;32]{soso_update_core::sha256(bytes)}
        }
        let mut authority=TestAuthority(PolicyAnchor{volume_id,revision:1,slot:0,
            digest:soso_update_core::sha256(&registry)});
        let mut journal_device=MemBlockDevice::new(JOURNAL_BLOCKS);
        journal_device.data_mut()[..registry.len()].copy_from_slice(&registry);
        let device=fs.0.into_device();
        authority.0.digest[0]^=1;
        {
            let mut store=BlockPolicyJournal::new(&mut journal_device,&mut authority).unwrap();
            assert!(matches!(RestrictedV12::open_streaming_with_shared_journal(
                device.clone(),512,&mut store,volume_id),Err(FsError::Corrupt)));
        }
        authority.0.digest[0]^=1;
        let mut store=BlockPolicyJournal::new(&mut journal_device,&mut authority).unwrap();
        let mut fs=RestrictedV12::open_streaming_with_shared_journal(
            device,512,&mut store,volume_id).unwrap();
        assert_eq!(fs.authorized(id,0o022).replace("/volume/two",b"b",0),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        fs.authorized(id,0o022).replace("/volume/one",b"",0).unwrap();
        fs.authorized(id,0o022).replace("/volume/two",b"b",0).unwrap();
        fs.verify_integrity(1024).unwrap();

        // Offline maintenance must validate the actual used block before
        // committing a tightened ceiling, and cannot remove a root or
        // transfer ownership in this experimental profile.
        let device=fs.0.into_device();
        let lower=SharedVolumePolicy::new(volume_id,2,alloc::vec![
            SharedVolumePolicyEntry{root_inode:ino,owner_uid:id.uid,
                limits:SharedVolumeLimits{data_blocks:0,..limits}}
        ]).unwrap();
        assert!(matches!(RestrictedV12::update_shared_journal_offline(
            device.clone(),512,&mut store,volume_id,1,&lower),Err(FsError::NoSpace)));
        let remove=SharedVolumePolicy::new(volume_id,2,alloc::vec![]).unwrap();
        assert!(matches!(RestrictedV12::update_shared_journal_offline(
            device.clone(),512,&mut store,volume_id,1,&remove),Err(FsError::ReadOnly)));
        let transfer=SharedVolumePolicy::new(volume_id,2,alloc::vec![
            SharedVolumePolicyEntry{root_inode:ino,owner_uid:id.uid+1,limits}
        ]).unwrap();
        assert!(matches!(RestrictedV12::update_shared_journal_offline(
            device.clone(),512,&mut store,volume_id,1,&transfer),Err(FsError::ReadOnly)));
        assert_eq!(crate::shared_policy::journal::recover(&mut store,volume_id).unwrap().0.revision,1);

        let higher=SharedVolumePolicy::new(volume_id,2,alloc::vec![
            SharedVolumePolicyEntry{root_inode:ino,owner_uid:id.uid,
                limits:SharedVolumeLimits{data_blocks:2,..limits}}
        ]).unwrap();
        let mut fs=RestrictedV12::update_shared_journal_offline(
            device,512,&mut store,volume_id,1,&higher).unwrap();
        assert_eq!(crate::shared_policy::journal::recover(&mut store,volume_id).unwrap().1,higher);
        fs.authorized(id,0o022).replace("/volume/one",b"a",0).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        assert_eq!(fs.authorized(id,0o022).create("/volume/three",b"c",0,0o600,false),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        let mut fs=RestrictedV12::open_streaming_with_shared_journal(
            fs.0.into_device(),512,&mut store,volume_id).unwrap();
        assert_eq!(fs.authorized(id,0o022).create("/volume/three",b"c",0,0o600,false),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
    }

    #[test]
    fn overlay_descriptor_budget_is_aggregate_across_processes(){
        use crate::permissions::{Identity,OverlayMountTable,DescriptorOwner,FileAccess,AuthorizationError};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/upper"]{v.create(p,b"",0,0o755,true).unwrap();}
            v.create("/base/file",b"x",0,0o600,false).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let table=OverlayMountTable::new(fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap());
        fs.admit_overlay_mounts(1,id,table,&[]).unwrap();
        fs.set_overlay_descriptor_limit(1,Some(2)).unwrap();
        let a=DescriptorOwner{process:1,epoch:1,namespace:1};
        let b=DescriptorOwner{process:2,epoch:1,namespace:1};
        let x=fs.open_mounted_read_descriptor(a,id,"/file",true).unwrap();
        let y=fs.open_mounted_read_descriptor(b,id,"/file",true).unwrap();
        assert_eq!(fs.overlay_descriptor_usage(1).unwrap(),2);
        assert_eq!(fs.duplicate_descriptor(a,x,id,FileAccess::Read),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        assert_eq!(fs.open_mounted_read_descriptor(b,id,"/file",true),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        fs.set_overlay_descriptor_limit(1,Some(1)).unwrap();
        fs.close_descriptor(a,x,id).unwrap();
        assert_eq!(fs.overlay_descriptor_usage(1).unwrap(),1);
        assert!(fs.open_mounted_read_descriptor(a,id,"/file",true).is_err());
        fs.revoke_descriptors(b);
        assert_eq!(fs.overlay_descriptor_usage(1).unwrap(),0);
        let z=fs.open_mounted_read_descriptor(a,id,"/file",true).unwrap();
        fs.retire_overlay_namespace(1).unwrap();
        assert_eq!(fs.overlay_descriptor_usage(1).unwrap(),1);
        assert!(fs.close_descriptor(b,y,id).is_err());
        fs.close_descriptor(a,z,id).unwrap();
        fs.reap_overlay_namespaces().unwrap();
        assert!(fs.overlay_descriptor_usage(1).is_err());
    }

    #[test]
    fn v12_shared_volume_limit_is_common_and_survives_retired_leases() {
        use crate::permissions::{Identity,OverlayMountTable,DescriptorOwner,FileAccess,
            SharedVolumeLimits,AuthorizationError,OverlayUpdate};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/data","/a","/b","/c","/volume"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/volume/one",b"",0,0o600,false).unwrap();
            v.create("/volume/two",b"",0,0o600,false).unwrap();
            v.symlink("/volume-alias","/volume",0).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let limits=SharedVolumeLimits{logical_bytes:4096,data_blocks:1,metadata_items:16};
        let mut a=OverlayMountTable::new(fs.prepare_overlay_roots(id,"/a",&["/base"],0).unwrap());
        let mut b=OverlayMountTable::new(fs.prepare_overlay_roots(id,"/b",&["/base"],0).unwrap());
        a.add("/data",fs.prepare_shared_volume(id,"/volume",false).unwrap()
            .with_shared_volume_limits(limits).unwrap()).unwrap();
        b.add("/data",fs.prepare_shared_volume(id,"/volume-alias",false).unwrap()
            .with_shared_volume_limits(limits).unwrap()).unwrap();
        fs.admit_overlay_mounts(1,id,a,&[]).unwrap();
        fs.admit_overlay_mounts(2,id,b,&[]).unwrap();

        // An alias without a ceiling or with a different ceiling must not
        // change the policy. RO aliases also have to agree.
        for (ro,policy) in [(false,None),(true,None),(false,Some(SharedVolumeLimits{
            data_blocks:2,..limits}))] {
            let mut c=OverlayMountTable::new(fs.prepare_overlay_roots(id,"/c",&["/base"],0).unwrap());
            let volume=fs.prepare_shared_volume(id,"/volume-alias",ro).unwrap();
            let volume=match policy {
                Some(limit)=>volume.with_shared_volume_limits(limit).unwrap(),
                None=>volume,
            };
            c.add("/data",volume).unwrap();
            assert!(fs.admit_overlay_mounts(3,id,c,&[]).is_err());
        }
        let owner_a=DescriptorOwner{process:1,epoch:1,namespace:1};
        let owner_b=DescriptorOwner{process:2,epoch:1,namespace:2};
        let x=fs.open_mounted_mutating_descriptor(owner_a,id,"/data/one",FileAccess::ReadWrite,
            false,false,false,false,0o600,0o022,0).unwrap();
        let y=fs.open_mounted_mutating_descriptor(owner_b,id,"/data/two",FileAccess::ReadWrite,
            false,false,false,false,0o600,0o022,0).unwrap();
        fs.descriptor(owner_a,x,id).unwrap().write_at(0,b"a",0).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        assert_eq!(fs.descriptor(owner_b,y,id).unwrap().write_at(0,b"b",0),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        // Space released by the first writer becomes available to the second.
        fs.mounted_update(1,id,"/data/one",OverlayUpdate::Truncate(0),0).unwrap();
        fs.descriptor(owner_b,y,id).unwrap().write_at(0,b"b",0).unwrap();
        fs.retire_overlay_namespace(1).unwrap();
        fs.close_descriptor(owner_b,y,id).unwrap();
        fs.retire_overlay_namespace(2).unwrap();

        // Only a retired namespace with a descriptor remains. The common
        // ceiling must still be enforced even for an administrative write.
        let mut c=OverlayMountTable::new(fs.prepare_overlay_roots(id,"/c",&["/base"],0).unwrap());
        c.add("/data",fs.prepare_shared_volume(id,"/volume",false).unwrap()).unwrap();
        assert!(fs.admit_overlay_mounts(3,id,c.clone(),&[]).is_err());
        let before=fs.verify_integrity(1024).unwrap();
        assert!(fs.authorized(id,0o022).replace("/volume/one",b"x",0).is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        fs.close_descriptor(owner_a,x,id).unwrap();
        fs.reap_overlay_namespaces().unwrap();
        // This is a lease-scoped policy, not yet a persistent disk quota.
        fs.admit_overlay_mounts(3,id,c,&[]).unwrap();
        fs.retire_overlay_namespace(3).unwrap();

        // Admission measures actual committed contents, not a fresh zero
        // counter. Zero blocks must reject the existing nonempty file.
        let mut c=OverlayMountTable::new(fs.prepare_overlay_roots(id,"/c",&["/base"],0).unwrap());
        let volume=fs.prepare_shared_volume(id,"/volume",true).unwrap();
        c.add("/data",volume.with_shared_volume_limits(SharedVolumeLimits{
            data_blocks:0,..limits}).unwrap()).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        assert_eq!(fs.admit_overlay_mounts(4,id,c,&[]),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        assert!(fs.live_overlay_reservations().unwrap().is_empty());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);

        // Independently exercise logical and metadata ceilings with a
        // physical block ceiling that has ample room.
        let mut c=OverlayMountTable::new(fs.prepare_overlay_roots(id,"/c",&["/base"],0).unwrap());
        let volume=fs.prepare_shared_volume(id,"/volume",false).unwrap();
        let mut budget=1024;
        let usage=crate::permissions::root_storage_usage(&mut fs.0,volume.upper(),&mut budget).unwrap();
        assert_eq!(usage.logical_bytes,1);
        assert_eq!(usage.data_blocks,1);
        c.add("/data",volume.with_shared_volume_limits(SharedVolumeLimits{
            logical_bytes:1,data_blocks:4,
            metadata_items:usage.inode_items+usage.dirent_items+usage.extent_items,
        }).unwrap()).unwrap();
        fs.admit_overlay_mounts(4,id,c,&[]).unwrap();
        let owner_c=DescriptorOwner{process:3,epoch:1,namespace:4};
        let z=fs.open_mounted_mutating_descriptor(owner_c,id,"/data/two",FileAccess::ReadWrite,
            false,false,false,false,0o600,0o022,0).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        assert_eq!(fs.descriptor(owner_c,z,id).unwrap().write_at(1,b"x",0),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        assert_eq!(fs.mounted_create(4,id,"/data/new",None,0o755,0o022,0),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        // Existing content can still be overwritten at the ceiling.
        fs.descriptor(owner_c,z,id).unwrap().write_at(0,b"c",0).unwrap();
        fs.close_descriptor(owner_c,z,id).unwrap();
        fs.retire_overlay_namespace(4).unwrap();
    }

    #[test]
    fn v12_single_file_mount_is_read_only_pinned_and_confined() {
        use crate::permissions::{Identity,OverlayMountTable,DescriptorOwner,FileAccess,OverlayUpdate};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/a","/a/run","/a/dir","/b","/b/run","/project"] {v.create(p,b"",0,0o755,true).unwrap();}
            for p in ["/a/run/token","/b/run/token"] {v.create(p,b"",0,0o600,false).unwrap();}
            v.create("/project/token",b"safe",0,0o600,false).unwrap();
            v.create("/project/other",b"other",0,0o600,false).unwrap();
            v.symlink("/project/link","/project/token",0).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        assert!(fs.prepare_file_mount(id,"/project").is_err());
        assert!(fs.prepare_file_mount(id,"/project/link").is_err());
        assert!(fs.prepare_file_mount(Identity{uid:7,gid:7,groups:&[]},"/project/token").is_err());
        // A file may not cover a directory.
        let mut bad=OverlayMountTable::new(fs.prepare_direct_mount(id,"/a",0).unwrap());
        bad.add("/dir",fs.prepare_file_mount(id,"/project/token").unwrap()).unwrap();
        let bad=fs.prepare_mounted_spawn(id,bad).unwrap();
        assert!(fs.prepared_overlay_executable(&bad,id,"/dir").is_err());
        // Two containers use the same file at once.
        for (ns,root) in [(1,"/a"),(2,"/b")] {
            let mut table=OverlayMountTable::new(fs.prepare_direct_mount(id,root,0).unwrap());
            table.add("/run/token",fs.prepare_file_mount(id,"/project/token").unwrap()).unwrap();
            fs.admit_overlay_mounts(ns,id,table,&[]).unwrap();
        }
        let owner=DescriptorOwner{process:1,epoch:1,namespace:1};
        let fd=fs.open_mounted_read_descriptor(owner,id,"/run/token",true).unwrap();
        let mut buf=[0;4];
        fs.descriptor(owner,fd,id).unwrap().read_at(0,&mut buf).unwrap();
        assert_eq!(&buf,b"safe");
        assert_eq!(fs.mounted_path_metadata(1,id,"/run/token",true).unwrap().1.size.get(),4);
        let dir=fs.open_overlay_directory_descriptor(owner,id,"/run",false).unwrap();
        let names=fs.overlay_directory_page(owner,dir,id,0,8,false).unwrap();
        assert_eq!(names.len(),1);
        assert_eq!(names[0].0,"token");
        assert_eq!(names[0].2,FT_FILE);
        for mode in [FileAccess::Write,FileAccess::ReadWrite] {
            assert!(fs.open_mounted_mutating_descriptor(owner,id,"/run/token",mode,
                false,false,true,false,0o600,0,0).is_err());
        }
        assert!(fs.mounted_check_access(1,id,"/run/token",2).is_err());
        assert!(fs.mounted_update(1,id,"/run/token",OverlayUpdate::Chmod(0o777),0).is_err());
        assert!(fs.mounted_remove(1,id,"/run/token",false,0).is_err());
        assert!(fs.mounted_rename(1,id,"/run/token","/run/moved",0).is_err());
        assert!(fs.mounted_link(1,id,"/run/token","/run/alias").is_err());
        assert!(fs.open_mounted_read_descriptor(owner,id,"/run/token/x",true).is_err());
        assert!(fs.open_mounted_read_descriptor(owner,id,"/run/token/../other",true).is_err());
        {
            // The host keeps its file, but not under another or no name.
            let mut v=fs.authorized(id,0o022);
            assert!(v.remove_entry("/project/token").is_err());
            assert!(v.rename_entry("/project/token","/project/moved",0).is_err());
            assert!(v.rename_entry("/project/other","/project/token",0).is_err());
            assert!(v.link_file("/project/token","/project/alias").is_err());
            v.replace("/project/token",b"new!",0).unwrap();
        }
        fs.descriptor(owner,fd,id).unwrap().read_at(0,&mut buf).unwrap();
        assert_eq!(&buf,b"new!");
        fs.close_descriptor(owner,fd,id).unwrap();
        fs.close_descriptor(owner,dir,id).unwrap();
        fs.retire_overlay_namespace(1).unwrap();
        fs.retire_overlay_namespace(2).unwrap();
        fs.authorized(id,0o022).remove_entry("/project/token").unwrap();
    }

    #[test]
    fn v12_readonly_volume_denies_mutations_and_pins_data() {
        use crate::permissions::{Identity,OverlayMountTable,DescriptorOwner,FileAccess,OverlayUpdate};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/data","/upper","/volume"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/volume/file",b"old",0,0o600,false).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let root=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let volume=fs.prepare_readonly_mount(id,"/volume").unwrap();
        let mut table=OverlayMountTable::new(root);
        table.add("/data",volume).unwrap();
        fs.admit_overlay_mounts(1,id,table,&[]).unwrap();
        let owner=DescriptorOwner{process:1,epoch:1,namespace:1};
        let fd=fs.open_mounted_read_descriptor(owner,id,"/data/file",true).unwrap();
        let mut buf=[0;3];
        fs.descriptor(owner,fd,id).unwrap().read_at(0,&mut buf).unwrap();
        assert_eq!(&buf,b"old");
        assert!(fs.open_mounted_mutating_descriptor(owner,id,"/data/file",FileAccess::ReadWrite,
            false,false,true,false,0o600,0o022,0).is_err());
        assert!(fs.mounted_create(1,id,"/data/new",None,0o755,0o022,0).is_err());
        assert!(fs.mounted_update(1,id,"/data/file",OverlayUpdate::Truncate(0),0).is_err());
        assert!(fs.mounted_remove(1,id,"/data/file",false,0).is_err());
        assert!(fs.mounted_rename(1,id,"/data/file","/data/new",0).is_err());
        assert!(fs.mounted_link(1,id,"/data/file","/data/new").is_err());
        assert!(fs.mounted_check_access(1,id,"/data/file",2).is_err());
        fs.retire_overlay_namespace(1).unwrap();
        assert!(fs.authorized(id,0o022).replace("/volume/file",b"bad",0).is_err());
        fs.close_descriptor(owner,fd,id).unwrap();
        fs.authorized(id,0o022).replace("/volume/file",b"new",0).unwrap();
    }

    #[test]
    fn v12_logical_quota_leaves_shared_volumes_out() {
        use crate::permissions::{Identity,OverlayMountTable,DescriptorOwner,FileAccess};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/data","/upper","/volume"] {v.create(p,b"",0,0o755,true).unwrap();}
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let mut table=OverlayMountTable::new(fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap());
        table.add("/data",fs.prepare_shared_volume(id,"/volume",false).unwrap()).unwrap();
        table.partition_logical_quota(4).unwrap();
        // The whole quota belongs to the container's own layer.
        assert_eq!(table.logical_quota().unwrap(),Some(4));
        fs.admit_overlay_mounts(1,id,table,&[]).unwrap();
        let owner=DescriptorOwner{process:1,epoch:1,namespace:1};
        let mut open=|p:&str|fs.open_mounted_mutating_descriptor(owner,id,p,FileAccess::ReadWrite,
            true,false,false,false,0o600,0o022,0).unwrap();
        let (own,shared)=(open("/file"),open("/data/file"));
        fs.descriptor(owner,shared,id).unwrap().write_at(0,b"123456789",0).unwrap();
        fs.descriptor(owner,own,id).unwrap().write_at(0,b"1234",0).unwrap();
        assert!(fs.descriptor(owner,own,id).unwrap().write_at(4,b"5",0).is_err());
    }

    #[test]
    fn v12_parent_index_follows_mutations_and_rollback() {
        use crate::permissions::Identity;
        let mut src=image_with_blocks(4096);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,4096,policy).unwrap();
        let mut editor=OfflineV12::open(dst,4096).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:0,gid:0,groups:&[]};
        let mut fs=RestrictedV12::open(editor.into_device(),4096).unwrap();
        for p in ["/a","/b"] {fs.authorized(id,0o077).create(p,b"",0,0o755,true).unwrap();}
        fs.authorized(id,0o077).create("/a/f",b"x",0,0o644,false).unwrap();
        let ino=|fs:&mut RestrictedV12<MemBlockDevice>,p:&str|
            fs.authorized(id,0o077).path_metadata(p,false).unwrap().0;
        let (a,b,f)=(ino(&mut fs,"/a"),ino(&mut fs,"/b"),ino(&mut fs,"/a/f"));
        // parents_of also compares the whole index with the tree in debug.
        assert_eq!(fs.0.parents_of(f).unwrap(),[a]);
        assert!(fs.0.parents.active());
        fs.authorized(id,0o077).link_file("/a/f","/a/g").unwrap();
        assert_eq!(fs.0.parents_of(f).unwrap(),[a,a]);
        fs.authorized(id,0o077).rename_entry("/a/g","/b/g",0).unwrap();
        let mut both=[a,b]; both.sort();
        assert_eq!(fs.0.parents_of(f).unwrap(),both);
        // A refused operation stages nothing and keeps the index.
        assert!(fs.0.unlink(a,"missing").is_err());
        assert!(fs.0.parents.active());
        fs.authorized(id,0o077).unlink_file("/a/f").unwrap();
        assert_eq!(fs.0.parents_of(f).unwrap(),[b]);
        // A staged but unpublished removal is visible, then undone.
        let (min,max)=Key::range(b,KIND_DIRENT);
        let (key,_)=fs.0.find_first(min,max,&mut |_|true).unwrap().unwrap();
        fs.0.tree_delete(key).unwrap();
        assert!(fs.0.parents_of(f).unwrap().is_empty());
        fs.0.rollback();
        assert_eq!(fs.0.parents_of(f).unwrap(),[b]);
    }

    #[test]
    fn v12_direct_named_volume_persists_without_copy_up() {
        use crate::permissions::{Identity,OverlayMountTable,DescriptorOwner,FileAccess};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/data","/upper","/volume"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/volume/file",b"old",0,0o600,false).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let root=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let volume=fs.prepare_direct_mount(id,"/volume",0).unwrap();
        let mut table=OverlayMountTable::new(root);
        table.add("/data",volume).unwrap();
        fs.admit_overlay_mounts(1,id,table.clone(),&[]).unwrap();
        let owner=DescriptorOwner{process:1,epoch:1,namespace:1};
        let fd=fs.open_mounted_mutating_descriptor(owner,id,"/data/file",FileAccess::ReadWrite,
            false,false,true,false,0o600,0o022,0).unwrap();
        fs.descriptor(owner,fd,id).unwrap().write_at(0,b"new",0).unwrap();
        fs.close_descriptor(owner,fd,id).unwrap();
        fs.retire_overlay_namespace(1).unwrap();
        assert_eq!(fs.authorized(id,0o022).read("/volume/file").unwrap(),b"new");
        fs.admit_overlay_mounts(2,id,table,&[]).unwrap();
        assert_eq!(fs.mounted_path_metadata(2,id,"/data/file",true).unwrap().1.size.get(),3);
    }

    #[test]
    fn v12_metadata_and_transaction_limits_rollback_cleanly() {
        use crate::permissions::{Identity,OverlayMountTable};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/upper"] {v.create(p,b"",0,0o755,true).unwrap();}
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let root=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let mut table=OverlayMountTable::new(root);
        table.set_metadata_item_limit(3).unwrap();
        let candidate=fs.prepare_mounted_spawn(id,table).unwrap();
        assert!(fs.publish_overlay_spawn(11,id,candidate,&[]).unwrap());
        fs.mounted_create(11,id,"/a",None,0o755,0o022,0).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        assert!(fs.mounted_create(11,id,"/b",None,0o755,0o022,0).is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        fs.set_transaction_block_limit(Some(0)).unwrap();
        assert!(fs.mounted_remove(11,id,"/a",true,0).is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        fs.set_transaction_block_limit(None).unwrap();
        fs.mounted_remove(11,id,"/a",true,0).unwrap();
        fs.mounted_create(11,id,"/b",None,0o755,0o022,0).unwrap();
        assert_eq!(fs.mounted_storage_usage(11,1024).unwrap().inode_items,2);
    }

    #[test]
    fn v12_global_capacity_reserve_applies_to_all_writers() {
        use crate::permissions::{Identity,OverlayMountTable,DescriptorOwner,FileAccess};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/upper","/other"] {v.create(p,b"",0,0o755,true).unwrap();}
            v.create("/upper/file",b"old",0,0o600,false).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        for (namespace,path) in [(11,"/upper"),(12,"/other")] {
            let root=fs.prepare_overlay_roots(id,path,&["/base"],0).unwrap();
            let candidate=fs.prepare_mounted_spawn(id,OverlayMountTable::new(root)).unwrap();
            assert!(fs.publish_overlay_spawn(namespace,id,candidate,&[]).unwrap());
        }
        let owner=DescriptorOwner{process:1,epoch:1,namespace:11};
        let fd=fs.open_mounted_mutating_descriptor(owner,id,"/file",FileAccess::ReadWrite,
            false,false,false,false,0o600,0o022,0).unwrap();
        let available=fs.allocatable_blocks().unwrap();
        fs.set_global_capacity_reserve(Some(available)).unwrap();
        assert_eq!(fs.set_global_capacity_reserve(Some(available+1)),Err(FsError::NoSpace));
        assert_eq!(fs.global_capacity_reserve(),Some(available));
        let before=fs.verify_integrity(1024).unwrap();
        assert!(fs.mounted_create(11,id,"/blocked",None,0o755,0o022,0).is_err());
        assert!(fs.mounted_create(12,id,"/blocked",None,0o755,0o022,0).is_err());
        assert!(fs.descriptor(owner,fd,id).unwrap().write_at(0,b"new",0).is_err());
        assert!(fs.authorized(id,0o022).create("/host-blocked",b"new",0,0o600,false).is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        assert_eq!(fs.allocatable_blocks().unwrap(),available);
        // Only the trusted administrator can release the protected floor.
        fs.set_global_capacity_reserve(None).unwrap();
        fs.mounted_create(12,id,"/allowed",None,0o755,0o022,0).unwrap();
        fs.descriptor(owner,fd,id).unwrap().write_at(0,b"new",0).unwrap();
        fs.close_descriptor(owner,fd,id).unwrap();
    }

    #[test]
    fn v12_namespace_transaction_budget_isolated_from_other_namespaces() {
        use crate::permissions::{Identity,OverlayMountTable};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/upper","/other"] {v.create(p,b"",0,0o755,true).unwrap();}
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let root=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let mut table=OverlayMountTable::new(root);
        table.set_transaction_block_limit(0);
        let candidate=fs.prepare_mounted_spawn(id,table).unwrap();
        assert!(fs.publish_overlay_spawn(11,id,candidate,&[]).unwrap());
        let root=fs.prepare_overlay_roots(id,"/other",&["/base"],0).unwrap();
        let candidate=fs.prepare_mounted_spawn(id,OverlayMountTable::new(root)).unwrap();
        assert!(fs.publish_overlay_spawn(12,id,candidate,&[]).unwrap());
        let before=fs.verify_integrity(1024).unwrap();
        assert!(fs.mounted_create(11,id,"/blocked",None,0o755,0o022,0).is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        fs.mounted_create(12,id,"/allowed",None,0o755,0o022,0).unwrap();
        assert!(fs.mounted_path_metadata(11,id,"/blocked",false).is_err());
        assert!(fs.mounted_path_metadata(12,id,"/allowed",false).is_ok());
    }

    #[test]
    fn v12_descriptor_transaction_budget_survives_retirement() {
        use crate::permissions::{Identity,OverlayMountTable,DescriptorOwner,FileAccess};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/upper","/other"] {v.create(p,b"",0,0o755,true).unwrap();}
            v.create("/upper/file",b"old",0,0o600,false).unwrap();
            v.create("/other/file",b"old",0,0o600,false).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let root=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let mut table=OverlayMountTable::new(root);
        table.set_transaction_block_limit(0);
        let candidate=fs.prepare_mounted_spawn(id,table).unwrap();
        assert!(fs.publish_overlay_spawn(11,id,candidate,&[]).unwrap());
        let root=fs.prepare_overlay_roots(id,"/other",&["/base"],0).unwrap();
        let candidate=fs.prepare_mounted_spawn(id,OverlayMountTable::new(root)).unwrap();
        assert!(fs.publish_overlay_spawn(12,id,candidate,&[]).unwrap());
        let a=DescriptorOwner{process:1,epoch:1,namespace:11};
        let b=DescriptorOwner{process:2,epoch:1,namespace:12};
        let fd=fs.open_mounted_mutating_descriptor(a,id,"/file",FileAccess::ReadWrite,
            false,false,false,false,0o600,0o022,0).unwrap();
        let other=fs.open_mounted_mutating_descriptor(b,id,"/file",FileAccess::ReadWrite,
            false,false,false,false,0o600,0o022,0).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        assert!(fs.descriptor(a,fd,id).unwrap().write_at(0,b"x",0).is_err());
        assert!(fs.descriptor(a,fd,id).unwrap().truncate(0,0).is_err());
        assert!(fs.descriptor(a,fd,id).unwrap().truncate(8,0).is_err());
        assert!(fs.descriptor(a,fd,id).unwrap().append(b"x",0).is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        fs.retire_overlay_namespace(11).unwrap();
        assert!(fs.descriptor(a,fd,id).unwrap().write_at(0,b"x",0).is_err());
        fs.descriptor(b,other,id).unwrap().write_at(0,b"new",0).unwrap();
        fs.close_descriptor(a,fd,id).unwrap();
        fs.close_descriptor(b,other,id).unwrap();
        fs.retire_overlay_namespace(12).unwrap();
    }

    #[test]
    fn v12_metadata_blocks_distinguish_shared_tree_and_bound_scan() {
        use crate::permissions::{Identity,OverlayMountTable};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/upper","/other"] {v.create(p,b"",0,0o755,true).unwrap();}
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let root=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let candidate=fs.prepare_mounted_spawn(id,OverlayMountTable::new(root)).unwrap();
        assert!(fs.publish_overlay_spawn(11,id,candidate,&[]).unwrap());
        let before=fs.verify_integrity(1024).unwrap();
        let usage=fs.mounted_metadata_block_usage(11,1024).unwrap();
        assert!(usage.shared_leaf_blocks+usage.shared_internal_blocks>0);
        assert!(fs.mounted_metadata_block_usage(11,1).is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        for i in 0..24 {
            let path=alloc::format!("/entry{i}");
            fs.mounted_create(11,id,&path,None,0o755,0o022,0).unwrap();
        }
        let usage=fs.mounted_metadata_block_usage(11,1024).unwrap();
        assert!(usage.exclusive_leaf_blocks>0);
        assert!(usage.shared_internal_blocks>0);
        fs.retire_overlay_namespace(11).unwrap();
        assert!(fs.mounted_metadata_block_usage(11,1024).is_err());
    }

    #[test]
    fn v12_metadata_leaf_quota_is_stable_across_unrelated_mutations() {
        use crate::permissions::{Identity,OverlayMountTable};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/upper","/other"] {v.create(p,b"",0,0o755,true).unwrap();}
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let root=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let mut table=OverlayMountTable::new(root);
        table.set_metadata_leaf_limit(1).unwrap();
        let candidate=fs.prepare_mounted_spawn(id,table).unwrap();
        assert!(fs.publish_overlay_spawn(11,id,candidate,&[]).unwrap());
        let root=fs.prepare_overlay_roots(id,"/other",&["/base"],0).unwrap();
        let candidate=fs.prepare_mounted_spawn(id,OverlayMountTable::new(root)).unwrap();
        assert!(fs.publish_overlay_spawn(12,id,candidate,&[]).unwrap());
        let max_dirs=(crate::layout::LEAF_CAP-1)/2;
        for i in 0..max_dirs {
            fs.mounted_create(11,id,&alloc::format!("/entry{i}"),None,0o755,0o022,0).unwrap();
        }
        let usage=fs.mounted_storage_usage(11,1024).unwrap();
        assert_eq!(usage.metadata_leaf_equivalents(),Some(1));
        let before=fs.verify_integrity(1024).unwrap();
        assert!(fs.mounted_create(11,id,"/overflow",None,0o755,0o022,0).is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        for i in 0..24 {
            fs.mounted_create(12,id,&alloc::format!("/other{i}"),None,0o755,0o022,0).unwrap();
        }
        assert_eq!(fs.mounted_storage_usage(11,1024).unwrap(),usage);
        fs.mounted_remove(11,id,"/entry0",true,0).unwrap();
        fs.mounted_create(11,id,"/replacement",None,0o755,0o022,0).unwrap();
        assert_eq!(fs.mounted_storage_usage(11,1024).unwrap(),usage);
    }

    #[test]
    fn v12_physical_data_limit_rolls_back_before_publication() {
        use crate::permissions::{Identity,OverlayMountTable,DescriptorOwner,FileAccess};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/data","/upper","/dataupper","/database"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let root=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let data=fs.prepare_overlay_roots(id,"/dataupper",&["/database"],0).unwrap();
        let mut table=OverlayMountTable::new(root);
        table.add("/data",data).unwrap();
        table.set_physical_data_limit(1).unwrap();
        let candidate=fs.prepare_mounted_spawn(id,table).unwrap();
        assert!(fs.publish_overlay_spawn(11,id,candidate,&[]).unwrap());
        let owner=DescriptorOwner{process:1,epoch:1,namespace:11};
        let a=fs.open_mounted_mutating_descriptor(owner,id,"/file",FileAccess::ReadWrite,
            true,false,false,false,0o600,0o022,0).unwrap();
        let b=fs.open_mounted_mutating_descriptor(owner,id,"/data/file",FileAccess::ReadWrite,
            true,false,false,false,0o600,0o022,0).unwrap();
        fs.descriptor(owner,a,id).unwrap().write_at(0,b"a",0).unwrap();
        let before=fs.verify_integrity(1024).unwrap();
        assert!(fs.descriptor(owner,b,id).unwrap().write_at(0,b"b",0).is_err());
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        assert_eq!(fs.mounted_storage_usage(11,1024).unwrap().data_blocks,1);
        fs.mounted_update(11,id,"/file",crate::permissions::OverlayUpdate::Truncate(0),0).unwrap();
        fs.descriptor(owner,b,id).unwrap().write_at(0,b"b",0).unwrap();
        assert_eq!(fs.mounted_storage_usage(11,1024).unwrap().data_blocks,1);
        fs.close_descriptor(owner,a,id).unwrap();
        fs.close_descriptor(owner,b,id).unwrap();
        fs.retire_overlay_namespace(11).unwrap();
    }

    #[test]
    fn v12_multimount_partitioned_quota_caps_descriptor_growth() {
        use crate::permissions::{Identity,OverlayMountTable,DescriptorOwner,FileAccess};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/data","/upper","/dataupper","/database","/extra","/shared","/readonly"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let root=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let data=fs.prepare_overlay_roots(id,"/dataupper",&["/database"],0).unwrap();
        let mut table=OverlayMountTable::new(root);
        table.add("/data",data).unwrap();
        assert!(table.partition_logical_quota(1).is_err());
        assert_eq!(table.logical_quota().unwrap(),None);
        // A shared writable volume cannot be partitioned into per-root
        // shares; rejection must preserve the whole original candidate.
        let mut shared=table.clone();
        shared.add("/shared",fs.prepare_shared_volume(id,"/shared",false).unwrap()).unwrap();
        let before=shared.clone();
        assert!(shared.partition_logical_quota(9).is_err());
        assert_eq!(shared,before);

        table.partition_logical_quota(9).unwrap();
        assert_eq!(table.logical_quota().unwrap(),Some(9));
        let before=table.clone();
        for quota in [0,1] {
            let late=fs.prepare_direct_mount(id,"/extra",quota).unwrap();
            assert!(table.add("/extra",late).is_err());
            assert_eq!(table,before);
        }
        let late_shared=fs.prepare_shared_volume(id,"/shared",false).unwrap();
        assert!(table.add("/shared",late_shared).is_err());
        assert_eq!(table,before);
        assert!(table.partition_logical_quota(1).is_err());
        assert_eq!(table,before);
        // Read-only mounts do not consume a share. Test separately to
        // retain the original two-mount end-to-end usage assertions.
        let mut readonly=table.clone();
        readonly.add("/readonly",fs.prepare_readonly_mount(id,"/readonly").unwrap()).unwrap();
        assert_eq!(readonly.logical_quota().unwrap(),Some(9));
        assert!(fs.revalidate_overlay_mounts(id,&readonly,&[]).unwrap());

        let candidate=fs.prepare_mounted_spawn(id,table).unwrap();
        assert!(fs.publish_overlay_spawn(11,id,candidate,&[]).unwrap());
        let owner=DescriptorOwner{process:1,epoch:1,namespace:11};
        let a=fs.open_mounted_mutating_descriptor(owner,id,"/file",FileAccess::ReadWrite,
            true,false,false,false,0o600,0o022,0).unwrap();
        let b=fs.open_mounted_mutating_descriptor(owner,id,"/data/file",FileAccess::ReadWrite,
            true,false,false,false,0o600,0o022,0).unwrap();
        fs.descriptor(owner,a,id).unwrap().write_at(0,b"12345",0).unwrap();
        fs.descriptor(owner,b,id).unwrap().write_at(0,b"1234",0).unwrap();
        let usage=fs.mounted_storage_usage(11,1024).unwrap();
        assert_eq!(usage.logical_bytes,9);
        assert_eq!(usage.data_blocks,2);
        assert_eq!(usage.inode_items,4);
        assert_eq!(usage.dirent_items,2);
        assert_eq!(usage.extent_items,2);
        assert_eq!(usage.data_bytes(),Some(2*block_dev::BLOCK_SIZE as u64));
        assert!(fs.mounted_storage_usage(11,1).is_err());
        assert!(fs.descriptor(owner,a,id).unwrap().write_at(5,b"x",0).is_err());
        assert!(fs.descriptor(owner,b,id).unwrap().write_at(4,b"x",0).is_err());
        fs.close_descriptor(owner,a,id).unwrap();
        fs.close_descriptor(owner,b,id).unwrap();
    }

    #[test]
    fn v12_prepared_multimount_spawn_revalidates_all_layers() {
        use crate::permissions::{Identity,OverlayMountTable,DescriptorOwner};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/bin","/tools","/tools/work","/upper","/toolupper"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/tools/tool",b"old",0,0o700,false).unwrap();
            v.chmod("/tools/tool",0o700).unwrap();
            v.symlink("/base/tool","/bin/tool",0).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let root=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let tools=fs.prepare_overlay_roots(id,"/toolupper",&["/tools"],0).unwrap();
        let mut table=OverlayMountTable::new(root);
        table.add("/bin",tools).unwrap();
        let stale=fs.prepare_mounted_spawn(id,table.clone()).unwrap();
        assert_eq!(fs.prepared_overlay_executable(&stale,id,"/tool").unwrap(),b"old");
        assert_eq!(fs.prepared_overlay_directory(&stale,id,"/bin/work").unwrap().1,"/bin/work");
        fs.authorized(id,0o022).replace("/tools/tool",b"new",0).unwrap();
        assert!(!fs.publish_overlay_spawn(11,id,stale,&[]).unwrap());
        assert!(fs.live_overlay_reservations().unwrap().is_empty());
        let current=fs.prepare_mounted_spawn(id,table).unwrap();
        assert_eq!(fs.prepared_overlay_executable(&current,id,"/tool").unwrap(),b"new");
        assert!(fs.publish_overlay_spawn(11,id,current,&[]).unwrap());
        let owner=DescriptorOwner{process:1,epoch:1,namespace:11};
        let fd=fs.open_mounted_read_descriptor(owner,id,"/bin/tool",true).unwrap();
        fs.retire_overlay_namespace(11).unwrap();
        assert!(fs.authorized(id,0o022).replace("/tools/tool",b"bad",0).is_err());
        fs.close_descriptor(owner,fd,id).unwrap();
        fs.authorized(id,0o022).replace("/tools/tool",b"released",0).unwrap();
    }

    #[test]
    fn v12_container_output_is_write_only_and_survives_its_starter() {
        use crate::permissions::{Identity,DescriptorOwner,FileAccess,OverlayMountTable};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        let other=Identity{uid:2000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/upper"] {v.create(p,b"",0,0o755,true).unwrap();}
            v.create("/base/file",b"lower",0,0o600,false).unwrap();
            v.create("/log",b"",0,0o666,false).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let host=DescriptorOwner{process:1,epoch:1,namespace:0};
        let seed=DescriptorOwner{process:2,epoch:2,namespace:21};
        let log=fs.open_descriptor(host,id,"/log",FileAccess::Write).unwrap();
        let read=fs.open_descriptor(host,id,"/log",FileAccess::Read).unwrap();
        let both=fs.open_descriptor(host,id,"/log",FileAccess::ReadWrite).unwrap();
        let dir=fs.open_descriptor(host,id,"/base",FileAccess::Directory).unwrap();
        let image=fs.open_descriptor(host,id,"/base/file",FileAccess::Write).unwrap();
        // The general delegation still refuses to change namespace.
        assert!(fs.delegate_descriptor(host,log,id,seed,id).is_err());
        for fd in [read,both,dir] {
            assert!(fs.delegate_output_descriptor(host,fd,id,seed,id).is_err());
        }
        assert!(fs.delegate_output_descriptor(host,log,id,seed,other).is_err());
        assert!(fs.delegate_output_descriptor(host,log,id,DescriptorOwner{namespace:0,..seed},id).is_err());
        assert!(fs.delegate_output_descriptor(seed,log,id,DescriptorOwner{epoch:3,..seed},id).is_err());
        // The handover comes before the namespace is published.
        let out=fs.delegate_output_descriptor(host,log,id,seed,id).unwrap();
        let topology=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let candidate=fs.prepare_mounted_spawn(id,OverlayMountTable::new(topology)).unwrap();
        assert!(fs.publish_overlay_spawn(21,id,candidate,&[]).unwrap());
        // A mounted image is never an output, however early it was opened.
        assert!(fs.delegate_output_descriptor(host,image,id,DescriptorOwner{namespace:22,..seed},id).is_err());
        // The starter exits; the container and its children keep writing.
        fs.revoke_descriptors(host);
        fs.descriptor(seed,out,id).unwrap().append(b"one",1).unwrap();
        assert!(fs.duplicate_descriptor(seed,out,id,FileAccess::Read).is_err());
        let mut buf=[0u8;8];
        assert!(fs.descriptor(seed,out,id).unwrap().read_at(0,&mut buf).is_err());
        let child=DescriptorOwner{process:3,epoch:3,namespace:21};
        let inherited=fs.delegate_descriptor(seed,out,id,child,id).unwrap();
        fs.close_descriptor(seed,out,id).unwrap();
        fs.descriptor(child,inherited,id).unwrap().append(b"two",2).unwrap();
        // The log keeps a dead container's roots reserved until it closes.
        fs.retire_overlay_namespace(21).unwrap();
        assert!(!fs.live_overlay_reservations().unwrap().is_empty());
        fs.close_descriptor(child,inherited,id).unwrap();
        assert!(fs.live_overlay_reservations().unwrap().is_empty());
        assert_eq!(fs.authorized(id,0o022).read("/log").unwrap(),b"onetwo");
    }

    /// `-v` on a container without an image: a plain writable root plus data.
    #[test]
    fn v12_plain_root_accepts_a_volume_without_an_image() {
        use crate::permissions::{Identity,DescriptorOwner,FileAccess,OverlayMountTable};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/root-dir","/root-dir/bin","/root-dir/data","/volume"] {v.create(p,b"",0,0o755,true).unwrap();}
            v.create("/root-dir/bin/tool",b"tool",0,0o600,false).unwrap();
            v.chmod("/root-dir/bin/tool",0o700).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let mut table=OverlayMountTable::new(fs.prepare_direct_mount(id,"/root-dir",0).unwrap());
        table.add("/data",fs.prepare_direct_mount(id,"/volume",0).unwrap()).unwrap();
        let candidate=fs.prepare_mounted_spawn(id,table).unwrap();
        let root=candidate.topology().upper();
        assert_eq!(fs.prepared_overlay_executable(&candidate,id,"/bin/tool").unwrap(),b"tool");
        assert!(fs.publish_overlay_spawn(31,id,candidate,&[]).unwrap());
        assert_eq!(fs.mount_namespace_for_root(Some(root)).unwrap(),Some(31));
        assert_eq!(fs.mounted_load_executable(31,id,"/bin/tool").unwrap(),b"tool");
        let owner=DescriptorOwner{process:4,epoch:4,namespace:31};
        for path in ["/data/kept","/own"] {
            let fd=fs.open_mounted_mutating_descriptor(owner,id,path,FileAccess::Write,
                true,true,false,false,0o600,0,1).unwrap();
            fs.descriptor(owner,fd,id).unwrap().append(path.as_bytes(),1).unwrap();
            fs.close_descriptor(owner,fd,id).unwrap();
        }
        fs.retire_overlay_namespace(31).unwrap();
        let mut v=fs.authorized(id,0o022);
        assert_eq!(v.read("/volume/kept").unwrap(),b"/data/kept");
        assert_eq!(v.read("/root-dir/own").unwrap(),b"/own");
    }

    #[test]
    fn v12_registered_overlay_lifecycle_retains_guards_until_last_lease() {
        use crate::permissions::{Identity,DescriptorOwner,FileAccess,AuthorizationError,RootReservation};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/a","/b","/c"] {v.create(p,b"",0,0o755,true).unwrap();}
            v.create("/base/file",b"lower",0,0o600,false).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let a=fs.prepare_overlay_roots(id,"/a",&["/base"],0).unwrap();
        let b=fs.prepare_overlay_roots(id,"/b",&["/base"],0).unwrap();
        let c=fs.prepare_overlay_roots(id,"/c",&["/base"],0).unwrap();
        let owner=DescriptorOwner{process:1,epoch:1,namespace:11};
        let other=DescriptorOwner{process:2,epoch:1,namespace:12};
        let external=[RootReservation::exclusive(a.upper())];
        assert!(fs.admit_overlay_namespace(11,id,a.clone(),&external).is_err());
        fs.admit_overlay_namespace(11,id,a.clone(),&[]).unwrap();
        fs.admit_overlay_namespace(12,id,b.clone(),&[]).unwrap();
        assert_eq!(fs.live_overlay_reservations().unwrap().len(),4);
        assert!(fs.admit_overlay_namespace(13,id,a.clone(),&[]).is_err());
        assert!(fs.install_image_guards(&[]).is_err());
        assert!(fs.open_scoped_descriptor(owner,id,"/file",FileAccess::Read,Some(a.lowers()[0])).is_err());
        assert!(fs.open_overlay_read_descriptor(owner,id,&b,"/file",true).is_err());
        let fd=fs.open_overlay_read_descriptor(owner,id,&a,"/file",true).unwrap();
        let dir=fs.open_overlay_directory_descriptor(other,id,"/",false).unwrap();
        fs.retire_overlay_namespace(11).unwrap();
        assert!(fs.registered_overlay(11).is_err());
        assert!(fs.overlay_for_upper(Some(a.upper())).is_err());
        assert!(fs.open_overlay_read_descriptor(owner,id,&a,"/file",true).is_err());
        assert!(fs.duplicate_descriptor(owner,fd,id,FileAccess::Read).is_err());
        let mut out=[0u8;8];
        assert_eq!(fs.descriptor(owner,fd,id).unwrap().read_at(0,&mut out).unwrap(),5);
        assert_eq!(&out[..5],b"lower");
        fs.retire_overlay_namespace(12).unwrap();
        // Existing directory leases remain usable, but cannot mint a new
        // lease or be used by a different owner after retirement.
        assert!(fs.open_overlay_directory_descriptor(other,id,"/",false).is_err());
        assert!(fs.duplicate_descriptor(other,dir,id,FileAccess::Directory).is_err());
        assert!(fs.overlay_directory_page(owner,dir,id,0,64,true).is_err());
        assert_eq!(fs.overlay_directory_metadata(other,dir,id).unwrap().1.file_type,crate::layout::FT_DIR);
        fs.close_descriptor(owner,fd,id).unwrap();
        assert_eq!(fs.live_overlay_reservations().unwrap().len(),2);
        assert_eq!(fs.authorized(id,0o022).replace("/base/file",b"bad",0),
            Err(AuthorizationError::Filesystem(FsError::ReadOnly)));
        assert!(fs.overlay_directory_page(other,dir,id,0,64,true).unwrap().iter().any(|(n,_,_)|n=="file"));
        fs.revoke_descriptors(other);
        assert!(fs.live_overlay_reservations().unwrap().is_empty());
        fs.authorized(id,0o022).replace("/base/file",b"released",0).unwrap();
        assert!(fs.admit_overlay_namespace(11,id,c.clone(),&[]).is_err());
        fs.admit_overlay_namespace(13,id,c,&[]).unwrap();
        fs.retire_overlay_namespace(13).unwrap();
        assert!(fs.live_overlay_reservations().unwrap().is_empty());
    }

    #[test]
    fn v12_registered_overlay_directory_lease_anchors_and_merged_pages() {
        use crate::permissions::{Identity,DescriptorOwner,FileAccess};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/base","/base/sub","/base/only","/upper","/upper/sub"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.create("/base/sub/a",b"a",0,0o600,false).unwrap();
            v.create("/base/sub/hidden",b"h",0,0o600,false).unwrap();
            v.create("/upper/sub/b",b"b",0,0o600,false).unwrap();
            v.create("/base/only/file",b"f",0,0o600,false).unwrap();
            v.symlink("/base/link","/sub",0).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let topo=fs.prepare_overlay_roots(id,"/upper",&["/base"],0).unwrap();
        let owner=DescriptorOwner{process:1,epoch:1,namespace:11};
        let child=DescriptorOwner{process:2,epoch:2,namespace:11};
        fs.admit_overlay_namespace(11,id,topo.clone(),&[]).unwrap();
        fs.overlay_unlink(id,topo.upper(),topo.lowers(),"/sub/hidden",0).unwrap();
        assert!(fs.open_overlay_directory_descriptor(owner,id,"/link",true).is_err());
        let fd=fs.open_overlay_directory_descriptor(owner,id,"/link",false).unwrap();
        let root=fs.open_overlay_directory_descriptor(owner,id,"/",false).unwrap();
        let only=fs.open_overlay_directory_descriptor(owner,id,"/only",false).unwrap();
        let root_ino=fs.overlay_directory_metadata(owner,root,id).unwrap().0;
        let sub_ino=fs.overlay_directory_metadata(owner,fd,id).unwrap().0;
        assert_eq!(fs.overlay_for_upper(Some(topo.upper())).unwrap(),Some(&topo));
        assert!(fs.overlay_for_upper(None).unwrap().is_none());
        assert_eq!(fs.overlay_directory_identity(id,&topo,"/link").unwrap(),
            (sub_ino,alloc::string::String::from("/sub")));
        assert_eq!(fs.overlay_readlink(id,&topo,"/link").unwrap(),"/sub");
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/link",false).unwrap().1.file_type,FT_SYMLINK);
        assert_eq!(fs.overlay_path_metadata(id,&topo,"/link",true).unwrap().0,sub_ino);
        assert!(fs.overlay_path_metadata(id,&topo,"/sub/hidden",true).is_err());
        assert!(fs.overlay_check_access(id,&topo,"/sub/hidden",0).is_err());
        assert!(fs.overlay_check_access(id,&topo,"/sub/a",4).is_ok());
        assert!(fs.overlay_check_access(id,&topo,"/sub/a",1).is_err());
        assert!(fs.overlay_check_access(id,&topo,"/sub/a",8).is_err());
        assert!(fs.descriptor(owner,fd,id).is_err());
        assert_eq!(fs.overlay_directory_page(owner,fd,id,0,1,true).unwrap(),
            alloc::vec![(alloc::string::String::from("."),sub_ino,FT_DIR)]);
        assert_eq!(fs.overlay_directory_page(owner,fd,id,1,1,true).unwrap(),
            alloc::vec![(alloc::string::String::from(".."),root_ino,FT_DIR)]);
        let names=fs.overlay_directory_page(owner,fd,id,2,64,true).unwrap();
        assert_eq!(names.iter().map(|(n,_,_)|n.as_str()).collect::<Vec<_>>(),alloc::vec!["a","b"]);
        assert!(fs.overlay_directory_page(owner,fd,id,4,64,true).unwrap().is_empty());
        assert_eq!(fs.overlay_directory_relative(owner,fd,id,"../link/a").unwrap(),"/sub/../link/a");
        assert!(fs.overlay_directory_relative(owner,fd,id,"/a").is_err());
        assert!(fs.overlay_directory_page(child,fd,id,0,64,false).is_err());
        let dup=fs.duplicate_descriptor(owner,fd,id,FileAccess::Directory).unwrap();
        let inherited=fs.delegate_descriptor(owner,fd,id,child,id).unwrap();
        // Copy-up adds an upper contributor without invalidating the
        // original lower directory anchor.
        let lower_ino=fs.overlay_directory_metadata(owner,only,id).unwrap().0;
        fs.copy_up_visible(id,topo.upper(),topo.lowers(),"/only/file").unwrap();
        assert_eq!(fs.overlay_directory_relative(owner,only,id,"file").unwrap(),"/only/file");
        assert_eq!(fs.overlay_directory_path_for_inode(id,&topo,lower_ino,"/only").unwrap(),"/only");
        // Upper inode survives rename. Its stale spelling can be reused
        // without redirecting the descriptor to a different directory.
        fs.overlay_rename(id,topo.upper(),topo.lowers(),"/sub","/moved",0).unwrap();
        fs.authorized_scoped(id,0o022,Some(topo.upper())).unwrap().create("/sub",b"",0,0o755,true).unwrap();
        assert_eq!(fs.overlay_directory_relative(owner,dup,id,"a").unwrap(),"/moved/a");
        assert_eq!(fs.overlay_directory_path_for_inode(id,&topo,sub_ino,"/sub").unwrap(),"/moved");
        assert_eq!(fs.overlay_directory_metadata(child,inherited,id).unwrap().0,sub_ino);
        assert!(fs.overlay_directory_path_for_inode(id,&topo,root_ino,"/wrong").is_ok());
        assert_eq!(fs.overlay_directory_page(child,inherited,id,0,64,false).unwrap().len(),2);
        fs.revoke_descriptors(owner);
        fs.revoke_descriptors(child);
        fs.retire_overlay_namespace(11).unwrap();
        assert!(fs.live_overlay_reservations().unwrap().is_empty());
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_overlay_reservations_share_only_identical_read_only_lower_roots() {
        use crate::permissions::{Identity,RootReservation,AuthorizationError};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut v=editor.authorized(id,0o022);
            for p in ["/images","/images/base","/images/base/sub","/images/other",
                "/containers","/containers/a","/containers/b","/containers/c"] {
                v.create(p,b"",0,0o755,true).unwrap();
            }
            v.symlink("/base-alias","/images/base",0).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let first=fs.prepare_overlay_roots(id,"/containers/a",&["/images/base"],100).unwrap();
        let second=fs.prepare_overlay_roots(id,"/containers/b",&["/base-alias"],200).unwrap();
        assert_eq!(second.canonical_lowers()[0],"/images/base");
        assert_eq!(first.lowers(),second.lowers());
        assert_ne!(first.upper(),second.upper());
        let live=first.reservations().unwrap();
        assert!(fs.revalidate_overlay_roots(id,&second,&live).unwrap());
        assert!(!fs.revalidate_overlay_roots(id,&first,&live).unwrap());
        for path in ["/images","/images/base/sub"] {
            let candidate=fs.prepare_overlay_roots(id,"/containers/c",&[path],0).unwrap();
            assert!(!fs.revalidate_overlay_roots(id,&candidate,&live).unwrap());
        }
        let other=fs.prepare_overlay_roots(id,"/containers/c",&["/images/other"],0).unwrap();
        assert!(fs.revalidate_overlay_roots(id,&other,&live).unwrap());
        let (exclusive_ro,_)=fs.namespace_root(id,"/images/base",true).unwrap();
        let (exclusive_rw,_)=fs.namespace_root(id,"/images/base",false).unwrap();
        let (quota_ro,_)=fs.namespace_root_with_quota(id,"/images/base",true,1).unwrap();
        assert!(RootReservation::shared_lower(exclusive_rw).is_err());
        assert!(RootReservation::shared_lower(quota_ro).is_err());
        for token in [exclusive_ro,exclusive_rw] {
            assert!(fs.reservation_conflicts(RootReservation::exclusive(token),live[1]).unwrap());
            assert!(fs.reservation_conflicts(live[1],RootReservation::exclusive(token)).unwrap());
        }
        assert!(fs.prepare_overlay_roots(id,"/images",&["/images/base"],0).is_err());
        assert!(fs.prepare_overlay_roots(id,"/containers/c",&["/images/base","/base-alias"],0).is_err());
        assert!(fs.prepare_overlay_roots(id,"/containers/c",&["/images/base","/images/base/sub"],0).is_err());
        assert!(fs.prepare_overlay_roots(id,"/containers/c",&[],0).is_err());
        // A prepared but not yet published name must not authorize its
        // replacement after a concurrent rename of the physical root.
        {
            let mut v=fs.authorized_scoped(id,0o022,None).unwrap();
            v.rename_directory("/containers/b","/containers/old-b",0).unwrap();
            v.create("/containers/b",b"",0,0o755,true).unwrap();
        }
        assert!(matches!(fs.revalidate_overlay_roots(id,&second,&live),Err(AuthorizationError::Denied)));
    }

    #[test]
    fn v12_root_overlap_and_topology_guards_use_inodes_not_spelling() {
        use crate::permissions::Identity;
        let mut src = image_with_blocks(512);
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 512, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 512).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let id = Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut view=editor.authorized(id,0o022);
            for path in ["/outer","/outer/root","/outer/root/child","/other"] {
                view.create(path,b"",0,0o755,true).unwrap();
            }
            view.create("/outer/root/file",b"x",0,0o600,false).unwrap();
            view.symlink("/root-link","/outer/root",0).unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let (outer,_)=fs.namespace_root(id,"/outer",false).unwrap();
        let (root,_)=fs.namespace_root_with_quota(id,"/outer/root",false,100).unwrap();
        let (alias,canonical)=fs.namespace_root(id,"/root-link",true).unwrap();
        let (child,_)=fs.namespace_root(id,"/outer/root/child",false).unwrap();
        let (other,_)=fs.namespace_root(id,"/other",false).unwrap();
        assert_eq!(canonical,"/outer/root");
        for (a,b) in [(root,alias),(outer,root),(root,outer),(root,child),(child,root)] {
            assert!(fs.roots_overlap(a,b).unwrap());
        }
        assert!(!fs.roots_overlap(root,other).unwrap());
        assert!(!fs.roots_overlap(other,child).unwrap());
        {
            let mut view=fs.authorized(id,0o022);
            assert!(view.directory_change_conflicts("/outer",false,&[root]).unwrap());
            assert!(view.directory_change_conflicts("/outer/root",false,&[root]).unwrap());
            assert!(!view.directory_change_conflicts("/outer/root/child",false,&[root]).unwrap());
            assert!(!view.directory_change_conflicts("/root-link",false,&[root]).unwrap());
            assert!(!view.directory_change_conflicts("/outer/root/file",false,&[root]).unwrap());
            assert!(!view.directory_change_conflicts("/other",false,&[root]).unwrap());
            assert!(!view.directory_change_conflicts("/missing",true,&[root]).unwrap());
            assert!(view.directory_change_conflicts("/missing",false,&[root]).is_err());
            // With no live reservations (offline host operation), rename
            // the tree and ensure the old root capability still conflicts.
            view.rename_directory("/outer","/renamed",0).unwrap();
        }
        let (renamed,_)=fs.namespace_root(id,"/renamed/root",false).unwrap();
        assert!(fs.roots_overlap(root,renamed).unwrap());
        assert!(fs.roots_overlap(root,child).unwrap());
        assert!(!fs.roots_overlap(root,other).unwrap());
        let mut view=fs.authorized(id,0o022);
        assert!(view.directory_change_conflicts("/renamed",false,&[root]).unwrap());
        assert!(view.directory_change_conflicts("/renamed/root",false,&[root]).unwrap());
        assert!(view.directory_change_conflicts("/outer",false,&[root]).is_err());
    }

    #[test]
    fn v12_namespace_quota_accounts_live_inodes_and_delegated_growth() {
        use crate::permissions::{Identity, DescriptorOwner, FileAccess, AuthorizationError};
        let full = AuthorizationError::Filesystem(FsError::NoSpace);
        let mut src = image_with_blocks(512);
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 512, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 512).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let user = Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut view = editor.authorized(user, 0o022);
            view.create("/quota", b"", 0, 0o755, true).unwrap();
            view.create("/quota/a", b"abcd", 0, 0o600, false).unwrap();
            view.link_file("/quota/a", "/quota/alias").unwrap();
            view.create("/quota/hidden", b"xyz", 0, 0o000, false).unwrap();
            view.symlink("/quota/sym", "/a", 0).unwrap();
            view.create("/outside", &[9; 100], 0, 0o600, false).unwrap();
        }
        let mut fs = RestrictedV12::open(editor.into_device(), 512).unwrap();
        let (scope, _) = fs.namespace_root_with_quota(user, "/quota", false, 12).unwrap();
        // Exercise the same bounded traversal with a tiny entry limit.
        // Four names exist, even though a and alias share one inode.
        use crate::permissions::check_quota_admission;
        assert!(check_quota_admission(&mut fs.0,Some(scope),0,1,5).is_ok());
        assert_eq!(check_quota_admission(&mut fs.0,Some(scope),0,1,4),Err(full));
        assert_eq!(check_quota_admission(&mut fs.0,Some(scope),0,0,3),Err(full));
        let owner = DescriptorOwner{process:7,epoch:1,namespace:42};
        // Delegation targets a new address space: a distinct epoch.
        let child = DescriptorOwner{process:8,epoch:2,namespace:42};
        let fd = fs.open_scoped_descriptor(owner,user,"/a",FileAccess::ReadWrite,Some(scope)).unwrap();
        let inherited = fs.delegate_descriptor(owner,fd,user,child,user).unwrap();
        // 4 regular bytes (not 8 for the hardlink), 3 hidden bytes,
        // 2 link bytes: precisely three bytes remain.
        fs.descriptor(owner,fd,user).unwrap().write_at(4,b"efg",0).unwrap();
        let before = fs.verify_integrity(1024).unwrap();
        assert_eq!(fs.descriptor(child,inherited,user).unwrap().write_at(7,b"h",0),Err(full));
        assert_eq!(fs.descriptor(child,inherited,user).unwrap().truncate(8,0),Err(full));
        {
            let mut view = fs.authorized_scoped(user,0o022,Some(scope)).unwrap();
            assert_eq!(view.replace("/a",b"abcdefgh",0),Err(full));
            assert_eq!(view.create("/new",b"x",0,0o600,false),Err(full));
            assert_eq!(view.symlink("/newlink","a",0),Err(full));
            assert_eq!(view.read("/alias").unwrap(),b"abcdefg");
            assert_eq!(view.create("/a",b"ignored",0,0o600,false),
                Err(AuthorizationError::Filesystem(FsError::Exists)));
        }
        assert_eq!(fs.verify_integrity(1024).unwrap(),before);
        // Zero-byte names are admissible at the byte limit, but each
        // consumes a slot in the independently bounded traversal.
        {
            let mut view=fs.authorized_scoped(user,0o022,Some(scope)).unwrap();
            view.create("/empty",b"",0,0o600,false).unwrap();
            view.create("/dir",b"",0,0o700,true).unwrap();
            view.link_file("/a","/dir/alias").unwrap();
        }
        assert_eq!(check_quota_admission(&mut fs.0,Some(scope),0,1,7),Err(full));
        assert!(check_quota_admission(&mut fs.0,Some(scope),0,1,8).is_ok());
        {
            let mut view=fs.authorized_scoped(user,0o022,Some(scope)).unwrap();
            view.unlink_file("/empty").unwrap();
            view.unlink_file("/dir/alias").unwrap();
            view.remove_directory("/dir").unwrap();
        }
        // Overwriting in place remains legal at the limit. Shrinking
        // through a delegated handle makes capacity visible to all peers.
        fs.descriptor(child,inherited,user).unwrap().write_at(0,b"z",0).unwrap();
        fs.descriptor(child,inherited,user).unwrap().truncate(5,0).unwrap();
        let append = fs.open_scoped_descriptor(owner,user,"/alias",FileAccess::Write,Some(scope)).unwrap();
        fs.descriptor(owner,append,user).unwrap().append(b"ij",0).unwrap();
        assert_eq!(fs.descriptor(owner,append,user).unwrap().append(b"k",0),Err(full));
        {
            let mut view = fs.authorized_scoped(user,0o022,Some(scope)).unwrap();
            view.unlink_file("/alias").unwrap();
            assert_eq!(view.create("/new",b"x",0,0o600,false),Err(full));
            view.unlink_file("/hidden").unwrap();
            view.create("/new",b"xyz",0,0o600,false).unwrap();
            assert_eq!(view.read("/a").unwrap(),b"zbcdeij");
        }
        fs.close_descriptor(owner,append,user).unwrap();
        fs.close_descriptor(child,inherited,user).unwrap();
        fs.close_descriptor(owner,fd,user).unwrap();
        // Rename the root on the host: the quota capability follows its
        // inode, not the old spelling. Existing usage above a new lower
        // limit permits cleanup, but not growth.
        fs.authorized(user,0o022).rename_directory("/quota","/renamed-quota",0).unwrap();
        {
            let mut view = fs.authorized_scoped(user,0o022,Some(scope)).unwrap();
            assert_eq!(view.create("/extra",b"x",0,0o600,false),Err(full));
        }
        let (tight, _) = fs.namespace_root_with_quota(user,"/renamed-quota",false,2).unwrap();
        let mut view = fs.authorized_scoped(user,0o022,Some(tight)).unwrap();
        assert_eq!(view.create("/empty",b"",0,0o600,false),Err(full));
        assert_eq!(view.create("/dir",b"",0,0o700,true),Err(full));
        assert_eq!(view.link_file("/a","/alias"),Err(full));
        assert_eq!(view.replace("/a",b"abcdefgh",0),Err(full));
        view.replace("/a",b"",0).unwrap();
        view.unlink_file("/new").unwrap();
        assert_eq!(view.create("/extra",b"x",0,0o600,false),Err(full));
        view.unlink_file("/sym").unwrap();
        view.create("/extra",b"xy",0,0o600,false).unwrap();
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_writable_namespace_handles_reject_cross_root_links_and_moves() {
        use crate::permissions::{Identity,DescriptorOwner,FileAccess};
        let mut src=image_with_blocks(512);
        let mut dst=MemBlockDevice::new(src.block_count());
        publish_copy(&mut src,&mut dst,512,policy).unwrap();
        let mut editor=OfflineV12::open(dst,512).unwrap();
        editor.set_permissions(ROOT_INODE,InodePermissions{uid:0,gid:0,mode:0o1777}).unwrap();
        let user=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut view=editor.authorized(user,0o022);
            view.create("/jail",b"",0,0o755,true).unwrap();
            view.create("/jail/inside",b"x",0,0o600,false).unwrap();
            view.create("/outside",b"outside",0,0o600,false).unwrap();
            view.link_file("/outside","/jail/shared").unwrap();
        }
        let mut fs=RestrictedV12::open(editor.into_device(),512).unwrap();
        let (rw,_)=fs.namespace_root(user,"/jail",false).unwrap();
        let (ro,_)=fs.namespace_root(user,"/jail",true).unwrap();
        let owner=DescriptorOwner{process:7,epoch:1,namespace:42};
        {
            let mut view=fs.authorized_scoped(user,0o022,Some(rw)).unwrap();
            assert!(view.read("/shared").is_err());
            assert!(view.check_access("/shared",0).is_err());
            assert!(view.check_access("/../outside",0).is_err());
            assert!(view.check_access("/inside",6).is_ok());
            assert!(view.check_access("/inside",1).is_err());
            assert!(view.check_access("/inside",8).is_err());
            view.create("/write-only",b"",0,0o200,false).unwrap();
            assert!(view.check_access("/write-only",0).is_ok());
            assert!(view.check_access("/write-only",2).is_ok());
            assert!(view.check_access("/write-only",4).is_err());
            view.chmod("/write-only",0o100).unwrap();
            assert!(view.check_access("/write-only",1).is_ok());
            assert!(view.check_access("/write-only",4).is_err());
            assert!(view.path_metadata("/shared", true).is_err());
            assert!(view.path_metadata("/shared", false).is_err());
            assert!(view.executable("/shared").is_err());
            assert!(view.open_file("/shared", FileAccess::Read).is_err());
            assert!(view.replace("/shared",b"bad",0).is_err());
            assert!(view.link_file("/shared","/bad").is_err());
            assert!(view.unlink_file("/shared").is_err());
            assert!(view.chmod("/",0o777).is_err());
            view.create("/sub",b"",0,0o755,true).unwrap();
            view.rename_directory("/sub","/moved",0).unwrap();
            view.create("/moved/new",b"new",0,0o600,false).unwrap();
            view.symlink("/sym","/inside",0).unwrap();
            view.symlink("/dangling","/absent",0).unwrap();
            assert_eq!(view.reject_final_symlink("/sym",false),
                Err(crate::permissions::AuthorizationError::Filesystem(FsError::SymlinkLoop)));
            assert_eq!(view.reject_final_symlink("/dangling",true),
                Err(crate::permissions::AuthorizationError::Filesystem(FsError::SymlinkLoop)));
            assert!(view.reject_final_symlink("/absent",true).is_ok());
            assert!(view.reject_final_symlink("/absent",false).is_err());
            assert!(view.reject_final_symlink("/write-only",false).is_ok());
            assert!(view.reject_final_symlink("/shared",false).is_err());
        }
        {
            let mut view=fs.authorized_scoped(user,0o022,Some(ro)).unwrap();
            assert!(view.check_access("/inside",0).is_ok());
            assert!(view.check_access("/inside",4).is_ok());
            assert!(view.check_access("/inside",2).is_err());
            assert!(view.check_access("/write-only",1).is_ok());
        }
        let root_fd=fs.open_scoped_descriptor(owner,user,"/",FileAccess::Directory,Some(ro)).unwrap();
        let root=fs.descriptor(owner,root_fd,user).unwrap().metadata().unwrap().0;
        {
            let mut handle=fs.descriptor(owner,root_fd,user).unwrap();
            assert_eq!(handle.directory_page_posix("/",0,1).unwrap(),alloc::vec![(String::from("."),root,FT_DIR)]);
            assert_eq!(handle.directory_page_posix("/",1,1).unwrap(),alloc::vec![(String::from(".."),root,FT_DIR)]);
            assert_eq!(handle.directory_page_posix("/",2,64).unwrap(),handle.directory_page(0,64).unwrap());
        }
        let child_fd=fs.open_scoped_descriptor(owner,user,"/moved",FileAccess::Directory,Some(rw)).unwrap();
        let child=fs.descriptor(owner,child_fd,user).unwrap().metadata().unwrap().0;
        fs.authorized_scoped(user,0o022,Some(rw)).unwrap().rename_directory("/moved","/shifted",0).unwrap();
        assert_eq!(fs.descriptor(owner,child_fd,user).unwrap().directory_page_posix("/moved",0,2).unwrap(),
            alloc::vec![(String::from("."),child,FT_DIR),(String::from(".."),root,FT_DIR)]);
        fs.authorized_scoped(user,0o022,Some(rw)).unwrap().rename_directory("/shifted","/moved",0).unwrap();
        fs.close_descriptor(owner,child_fd,user).unwrap();
        fs.close_descriptor(owner,root_fd,user).unwrap();
        assert!(fs.open_scoped_descriptor(owner,user,"/inside",FileAccess::ReadWrite,Some(ro)).is_err());
        assert!(fs.create_scoped_descriptor(owner,user,"/new",0o600,0,0,Some(ro)).is_err());
        let fd=fs.open_scoped_descriptor(owner,user,"/inside",FileAccess::ReadWrite,Some(rw)).unwrap();
        assert!(fs.descriptor(DescriptorOwner{namespace:43,..owner},fd,user).is_err());
        fs.authorized(user,0o022).link_file("/jail/inside","/outside-alias").unwrap();
        assert!(fs.descriptor(owner,fd,user).unwrap().write_at(0,b"z",0).is_err());
        fs.authorized(user,0o022).unlink_file("/outside-alias").unwrap();
        fs.descriptor(owner,fd,user).unwrap().write_at(0,b"y",0).unwrap();
        fs.authorized(user,0o022).rename_file("/jail/inside","/moved-out",0).unwrap();
        assert!(fs.descriptor(owner,fd,user).unwrap().write_at(0,b"z",0).is_err());
        fs.close_descriptor(owner,fd,user).unwrap();
        // Renaming the namespace root must not replace its identity.
        fs.authorized(user,0o022).rename_directory("/jail","/renamed",0).unwrap();
        fs.authorized(user,0o022).create("/jail",b"",0,0o755,true).unwrap();
        assert_eq!(fs.authorized_scoped(user,0o022,Some(rw)).unwrap().read("/moved/new").unwrap(),b"new");
        assert_eq!(fs.authorized(user,0o022).read("/outside").unwrap(),b"outside");
        assert_eq!(fs.authorized(user,0o022).read("/moved-out").unwrap(),b"y");
        assert_eq!(fs.verify_integrity(1024).unwrap().unreferenced_blocks,0);
    }

    #[test]
    fn v12_confined_view_denies_escape_and_every_mutation() {
        use crate::permissions::{Identity, FileAccess};
        let mut src = image_with_blocks(512);
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 512, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 512).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        {
            let mut view = editor.authorized(user, 0o022);
            view.create("/jail", b"", 0, 0o755, true).unwrap();
            view.create("/jail/sub", b"", 0, 0o755, true).unwrap();
            view.create("/jail/inside", b"inside", 0, 0o700, false).unwrap();
            // New files never get execute bits; grant it explicitly.
            view.chmod("/jail/inside", 0o700).unwrap();
            view.create("/outside", b"outside", 0, 0o700, false).unwrap();
            view.symlink("/jail/absolute", "/inside", 0).unwrap();
            view.symlink("/jail/escape", "../outside", 0).unwrap();
            view.symlink("/jail/hostpath", "/outside", 0).unwrap();
        }
        let mut fs = RestrictedV12::open(editor.into_device(), 512).unwrap();
        let before = fs.verify_integrity(1024).unwrap();
        {
            let outside = fs.authorized(user, 0o022).path_metadata("/outside", true).unwrap().0;
            let mut scoped = fs.confined_read_only(user, user, "/jail").unwrap();
            assert_eq!(scoped.read("/absolute").unwrap(), b"inside");
            assert_eq!(scoped.directory_path("/sub/..").unwrap(), "/");
            for path in ["/outside", "/escape", "/hostpath", "/../outside", "/sub/../../outside"] {
                assert!(scoped.read(path).is_err(), "{path}");
            }
            assert!(scoped.directory_path_for_inode(outside, "/").is_err());
            assert!(scoped.open_file("/inside", FileAccess::ReadWrite).is_err());
            assert!(scoped.open_file("/inside", FileAccess::Write).is_err());
            let mut fd = scoped.open_file("/inside", FileAccess::Read).unwrap();
            assert!(fd.append(b"x", 0).is_err());
            assert!(fd.truncate(0, 0).is_err());
            drop(fd);
            assert!(scoped.create("/new", b"x", 0, 0o644, false).is_err());
            assert!(scoped.create("/newdir", b"", 0, 0o755, true).is_err());
            assert!(scoped.replace("/inside", b"x", 0).is_err());
            assert!(scoped.unlink_file("/inside").is_err());
            assert!(scoped.remove_directory("/sub").is_err());
            assert!(scoped.rename_entry("/inside", "/new", 0).is_err());
            assert!(scoped.link_file("/inside", "/new").is_err());
            assert!(scoped.symlink("/new", "/inside", 0).is_err());
            assert!(scoped.chmod("/inside", 0o777).is_err());
            assert!(scoped.change_owner("/inside", None, Some(100)).is_err());
            assert!(scoped.transfer_owner_as_admin("/inside", Some(2000), None).is_err());
            assert!(scoped.set_mtime("/inside", 123).is_err());
            assert!(scoped.remove_entry("/inside").is_err());
            assert!(scoped.rename_file("/inside", "/new", 0).is_err());
            assert!(scoped.rename_replace_file("/inside", "/new", 0).is_err());
            assert!(scoped.rename_directory("/sub", "/newdir", 0).is_err());
            assert!(scoped.change_group("/inside", 100).is_err());
            assert_eq!(scoped.load_executable("/inside").unwrap(), b"inside");
        }
        assert_eq!(fs.verify_integrity(1024).unwrap(), before);
        assert!(fs.confined_read_only(user, user, "/").is_err());
    }

    #[test]
    fn v12_directory_anchor_survives_rename_and_delegation_checks_owner() {
        use crate::permissions::{Identity, DescriptorOwner, FileAccess};
        let mut src = image_with_blocks(512);
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 512, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 512).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        let other = Identity { uid: 2000, gid: 100, groups: &[] };
        {
            let mut view = editor.authorized(user, 0o022);
            view.create("/anchor", b"", 0, 0o755, true).unwrap();
            view.create("/anchor/inside", b"x", 0, 0o600, false).unwrap();
        }
        let mut fs = RestrictedV12::open(editor.into_device(), 512).unwrap();
        let parent = DescriptorOwner { process: 11, epoch: 1, namespace: 0 };
        let child = DescriptorOwner { process: 12, epoch: 2, namespace: 0 };
        let foreign = DescriptorOwner { namespace: 1, ..child };
        let id = fs.open_descriptor(parent, user, "/anchor", FileAccess::Directory).unwrap();
        let ino = fs.descriptor(parent, id, user).unwrap().metadata().unwrap().0;
        assert!(fs.delegate_descriptor(parent, id, user, foreign, user).is_err());
        assert!(fs.delegate_descriptor(parent, id, user, child, other).is_err());
        assert!(fs.delegate_descriptor(parent, id, user, DescriptorOwner { epoch: 1, ..child }, user).is_err());
        let delegated = fs.delegate_descriptor(parent, id, user, child, user).unwrap();
        assert!(fs.descriptor(parent, delegated, user).is_err());
        assert!(fs.descriptor(child, id, user).is_err());
        {
            let mut view = fs.authorized(user, 0o022);
            view.rename_directory("/anchor", "/moved", 1).unwrap();
            view.create("/anchor", b"", 1, 0o755, true).unwrap();
            assert_eq!(view.directory_path_for_inode(ino, "/anchor").unwrap(), "/moved");
        }
        fs.close_descriptor(parent, id, user).unwrap();
        assert_eq!(fs.descriptor(child, delegated, user).unwrap().directory_page(0, 1).unwrap()[0].0, "inside");
        fs.authorized(user, 0o022).chmod("/moved", 0o000).unwrap();
        assert!(fs.descriptor(child, delegated, user).unwrap().directory_page(0, 1).is_err());
        fs.close_descriptor(child, delegated, user).unwrap();
    }

    #[test]
    fn v12_directory_descriptors_page_and_revalidate_permissions() {
        use crate::permissions::{Identity, DescriptorOwner, FileAccess, AuthorizationError};
        let mut src = image_with_blocks(512);
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 512, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 512).unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o1777 }).unwrap();
        let user = Identity { uid: 1000, gid: 100, groups: &[] };
        let other = Identity { uid: 2000, gid: 200, groups: &[] };
        {
            let mut view = editor.authorized(user, 0o022);
            view.create("/dir", b"", 0, 0o755, true).unwrap();
            for i in 0..70 {
                view.create(&alloc::format!("/dir/f{i}"), b"", 0, 0o600, false).unwrap();
            }
            view.create("/empty", b"", 0, 0o755, true).unwrap();
        }
        let mut fs = RestrictedV12::open(editor.into_device(), 512).unwrap();
        let owner = DescriptorOwner { process: 7, epoch: 1, namespace: 0 };
        let foreign = DescriptorOwner { process: 8, ..owner };
        let fd = fs.open_descriptor(owner, user, "/dir", FileAccess::Directory).unwrap();
        assert!(fs.open_descriptor(owner, user, "/dir/f0", FileAccess::Directory).is_err());
        assert!(fs.descriptor(foreign, fd, user).is_err());
        assert!(fs.descriptor(owner, fd, other).is_err());
        assert!(fs.duplicate_descriptor(owner, fd, user, FileAccess::Read).is_err());
        {
            let mut d = fs.descriptor(owner, fd, user).unwrap();
            let mut page = [0; 8];
            assert!(d.read_at(0, &mut page).is_err());
            assert!(d.append(b"x", 0).is_err());
            assert!(d.directory_page(0, 65).is_err());
            let mut names = d.directory_page(0, 64).unwrap();
            assert_eq!(names.len(), 64);
            names.extend(d.directory_page(64, 64).unwrap());
            assert_eq!(names.len(), 70);
            names.sort_by(|a,b| a.0.cmp(&b.0));
            names.dedup_by(|a,b| a.0 == b.0);
            assert_eq!(names.len(), 70);
            assert!(names.iter().all(|(_,_,kind)| *kind == FT_FILE));
            assert!(d.directory_page(70, 64).unwrap().is_empty());
        }
        let empty = fs.open_descriptor(owner, user, "/empty", FileAccess::Directory).unwrap();
        fs.authorized(user, 0o022).remove_directory("/empty").unwrap();
        assert!(fs.descriptor(owner, empty, user).unwrap().directory_page(0, 1).is_err());
        fs.authorized(user, 0o022).chmod("/dir", 0o000).unwrap();
        assert_eq!(fs.descriptor(owner, fd, user).unwrap().directory_page(0, 1), Err(AuthorizationError::Denied));
        fs.close_descriptor(owner, fd, user).unwrap();
        fs.close_descriptor(owner, empty, user).unwrap();
    }

    #[test]
    fn v12_persistent_descriptors_deny_foreign_owners_and_stale_handles() {
        use crate::permissions::{Identity, DescriptorOwner, FileAccess, AuthorizationError};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        let ino = editor.fs().resolve("/original").unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 1000, gid: 100, mode: 0o755 }).unwrap();
        editor.set_permissions(ino, InodePermissions { uid: 1000, gid: 100, mode: 0o750 }).unwrap();
        let mut fs = RestrictedV12::open(editor.into_device(), 128).unwrap();
        let identity = Identity { uid: 1000, gid: 100, groups: &[] };
        let other_id = Identity { uid: 2000, gid: 100, groups: &[] };
        let owner = DescriptorOwner { process: 7, epoch: 1, namespace: 0 };
        let other = DescriptorOwner { process: 8, ..owner };
        let reused = DescriptorOwner { epoch: 2, ..owner };
        let confined = DescriptorOwner { namespace: 1, ..owner };
        assert_eq!(fs.open_descriptor(confined, identity, "/original", FileAccess::Read), Err(AuthorizationError::Denied));
        let fd = fs.open_descriptor(owner, identity, "/original", FileAccess::ReadWrite).unwrap();
        for caller in [other, reused, confined] {
            assert!(matches!(fs.descriptor(caller, fd, identity), Err(AuthorizationError::Denied)));
            assert_eq!(fs.close_descriptor(caller, fd, identity), Err(AuthorizationError::Denied));
        }
        assert!(matches!(fs.descriptor(owner, fd, other_id), Err(AuthorizationError::Denied)));
        assert_eq!(fs.duplicate_descriptor(owner, fd, identity, FileAccess::Execute), Err(AuthorizationError::Denied));
        let exec_fd = fs.delegate_descriptor(owner, fd, identity, reused, identity).unwrap();
        assert!(fs.descriptor(owner, exec_fd, identity).is_err());
        assert!(fs.descriptor(reused, fd, identity).is_err());
        fs.close_descriptor(reused, exec_fd, identity).unwrap();
        let read = fs.duplicate_descriptor(owner, fd, identity, FileAccess::Read).unwrap();
        assert_eq!(fs.descriptor(owner, read, identity).unwrap().append(b"x", 0), Err(AuthorizationError::Denied));
        let mut buf = [0; 16];
        assert_eq!(fs.descriptor(owner, read, identity).unwrap().read_at(0, &mut buf).unwrap(), 16);
        assert_eq!(&buf, b"existing content");
        fs.authorized(identity, 0o077).rename_file("/original", "/renamed", 0).unwrap();
        assert_eq!(fs.descriptor(owner, read, identity).unwrap().read_at(0, &mut buf).unwrap(), 16);
        fs.authorized(identity, 0o077).chmod("/renamed", 0o400).unwrap();
        assert_eq!(fs.descriptor(owner, fd, identity).unwrap().append(b"x", 0), Err(AuthorizationError::Denied));
        fs.close_descriptor(owner, fd, identity).unwrap();
        assert!(matches!(fs.descriptor(owner, fd, identity), Err(AuthorizationError::Denied)));
        let fresh = fs.open_descriptor(owner, identity, "/alias", FileAccess::Read).unwrap();
        assert!(fresh > fd && fresh > read);
        fs.authorized(identity, 0o077).unlink_file("/renamed").unwrap();
        fs.authorized(identity, 0o077).unlink_file("/alias").unwrap();
        fs.authorized(identity, 0o077).create("/alias", b"new", 0, 0o600, false).unwrap();
        assert!(fs.descriptor(owner, fresh, identity).unwrap().read_at(0, &mut buf).is_err());
        fs.revoke_descriptors(owner);
        assert!(matches!(fs.descriptor(owner, read, identity), Err(AuthorizationError::Denied)));
        let live = fs.open_descriptor(reused, identity, "/alias", FileAccess::Read).unwrap();
        assert!(live > fresh);
        fs.set_registry_limits(crate::permissions::RegistryLimits{descriptors:Some(600),namespaces:None});
        for _ in 1..600 {
            fs.duplicate_descriptor(reused, live, identity, FileAccess::Read).unwrap();
        }
        assert_eq!(fs.duplicate_descriptor(reused, live, identity, FileAccess::Read),
            Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        fs.revoke_descriptors(reused);
        assert!(fs.open_descriptor(reused, identity, "/alias", FileAccess::Read).is_ok());
    }

    #[test]
    fn inspection_descriptors_cannot_cross_identity_or_expand_execution_rights() {
        use crate::permissions::{Identity, DescriptorOwner, AuthorizationError};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        let ino = editor.fs().resolve("/original").unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o755 }).unwrap();
        editor.set_permissions(ino, InodePermissions { uid: 0, gid: 0, mode: 0o755 }).unwrap();
        let mut dst = editor.into_device();
        let before = dst.data().to_vec();
        let root = Identity { uid: 0, gid: 0, groups: &[] };
        let other = Identity { uid: 1000, gid: 1000, groups: &[] };
        let owner = DescriptorOwner { process: 7, epoch: 1, namespace: 0 };
        let mut page = [0; 4096];
        {
            let mut view = InspectionV12::open(&mut dst, 128).unwrap();
            let read = view.open_read_descriptor(owner, root, "/alias", false).unwrap();
            assert_eq!(view.read_descriptor(owner, read, root, 0, &mut page).unwrap(), 16);
            assert_eq!(view.read_executable_descriptor(owner, read, root, 0, &mut page), Err(AuthorizationError::Denied));
            assert_eq!(view.read_descriptor(owner, read, other, 0, &mut page), Err(AuthorizationError::Denied));
            let stale = DescriptorOwner { epoch: 2, ..owner };
            assert_eq!(view.read_descriptor(stale, read, root, 0, &mut page), Err(AuthorizationError::Denied));
            let exec = view.open_read_descriptor(owner, root, "/original", true).unwrap();
            assert_eq!(view.read_executable_descriptor(owner, exec, root, 0, &mut page).unwrap(), 16);
            assert_eq!(&page[..16], b"existing content");
            view.close_descriptor(owner, exec, root).unwrap();
            assert_eq!(view.read_descriptor(owner, exec, root, 0, &mut page), Err(AuthorizationError::Denied));
        }
        assert_eq!(dst.data(), before.as_slice());
    }

    #[test]
    fn v12_executable_snapshot_requires_both_rights_and_checks_links() {
        use crate::permissions::{Identity, AuthorizationError};
        let mut src = image();
        let mut dst = MemBlockDevice::new(src.block_count());
        publish_copy(&mut src, &mut dst, 128, policy).unwrap();
        let mut editor = OfflineV12::open(dst, 128).unwrap();
        let ino = editor.fs().resolve("/original").unwrap();
        editor.set_permissions(ROOT_INODE, InodePermissions { uid: 0, gid: 0, mode: 0o755 }).unwrap();
        let owner = Identity { uid: 1000, gid: 100, groups: &[] };
        let other = Identity { uid: 2000, gid: 200, groups: &[] };
        for mode in [0o400, 0o100] {
            editor.set_permissions(ino, InodePermissions { uid: 1000, gid: 100, mode }).unwrap();
            assert_eq!(editor.authorized(owner, 0o077).load_executable("/alias"), Err(AuthorizationError::Denied));
        }
        editor.set_permissions(ino, InodePermissions { uid: 1000, gid: 100, mode: 0o500 }).unwrap();
        assert_eq!(editor.authorized(owner, 0o077).load_executable("/symbolic").unwrap(), b"existing content");
        assert_eq!(editor.authorized(other, 0o077).load_executable("/symbolic"), Err(AuthorizationError::Denied));
        assert_eq!(editor.authorized(owner, 0o077).load_executable("/"), Err(AuthorizationError::Denied));
    }

    #[test]
    fn invalid_geometry_is_rejected_without_writes() {
        let mut dev = image();
        let mut block = [0; BLOCK_SIZE];
        for slot in 0..2 {
            dev.read_block(slot, &mut block).unwrap();
            let mut sb = Superblock::parse(&block).unwrap();
            sb.bitmap_blocks = u32::MAX.into();
            sb.write_to_block(&mut block);
            dev.write_block(slot, &block).unwrap();
        }
        let before = dev.data().to_vec();
        assert_eq!(preflight(&mut dev), Err(FsError::Corrupt));
        assert_eq!(dev.data(), before.as_slice());
    }
}
