//! Move a v11 root that does not start on a 4 KiB boundary to the next one,
//! inside its own partition and without a second copy.
//!
//! Older installers left every partition two sectors past a boundary. The
//! aligned view starts less than one block further on, so each of its blocks
//! lies on two consecutive blocks of the old one:
//!
//! ```text
//!   old   | 0 | 1 | 2 | 3 | 4 | ...
//!   new     | 0 | 1 | 2 | 3 | ...
//! ```
//!
//! The whole tree is copied into aligned blocks whose two old blocks are both
//! free, and the new superblocks take one sector each, inside the two old
//! superblock blocks but past the sector that v11 uses there. The old root is
//! therefore intact, and mountable, until the caller moves the partition entry
//! in the GPT; that is the commit. A cut before it costs nothing but the work.
use crate::convert::{check_data, summarize, Summary};
use crate::layout::*;
use crate::migration::{preflight, ReadOnly};
use crate::{FsError, Sosofs};
use alloc::boxed::Box;
use alloc::vec::Vec;
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use zerocopy::{FromBytes, IntoBytes};

pub const SECTOR: usize = 512;

/// The aligned view of the partition. It shares its sectors with the old one.
pub trait AlignedRoot: BlockDevice {
    /// Write only the first sector of `block`.
    fn write_first_sector(&mut self, block: u64, data: &[u8; SECTOR]) -> Result<(), BlockError>;
    /// Write whole consecutive blocks.
    fn write_blocks(&mut self, start: u64, data: &[u8]) -> Result<(), BlockError> {
        for (i, chunk) in data.chunks_exact(BLOCK_SIZE).enumerate() {
            self.write_block(start + i as u64, chunk.try_into().map_err(|_| BlockError::OutOfRange)?)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    pub generation: u64,
    /// Blocks in use at the new position, metadata included.
    pub blocks: u64,
}

struct Mover<'a, O: BlockDevice, N> {
    old: Sosofs<ReadOnly<'a, O>>,
    new: &'a mut N,
    /// Blocks of the new filesystem.
    count: u64,
    /// Blocks of the old bitmap, in case its own bits do not say so.
    bitmap: core::ops::Range<u64>,
    used: Vec<u8>,
    next: u64,
    placed: u64,
    data: Vec<u8>,
}

impl<O: BlockDevice, N: AlignedRoot> Mover<'_, O, N> {
    fn old_uses(&self, b: u64) -> bool {
        b < 2 || self.bitmap.contains(&b) || self.old.bloque_en_uso(b)
    }

    /// `n` consecutive blocks that no block of the old root touches. Goes
    /// forward only: with no room left the root is not moved.
    fn place(&mut self, n: u64) -> Result<u64, FsError> {
        let mut start = self.next;
        let mut end = start;
        while end - start < n {
            if end >= self.count { return Err(FsError::NoSpace); }
            end += 1;
            if self.old_uses(end - 1) || self.old_uses(end) { start = end; }
        }
        for b in start..end { self.used[(b / 8) as usize] |= 1 << (b % 8); }
        self.next = end;
        self.placed += n;
        Ok(start)
    }

    fn data(&mut self, e: &mut ExtentItem) -> Result<(), FsError> {
        let (from, n) = (e.start_block.get(), u64::from(e.block_count.get()));
        if from < 2 || n == 0 || n > EXTENT_MAX_BLOCKS { return Err(FsError::Corrupt); }
        let len = n as usize * BLOCK_SIZE;
        // Straight from the disk and in one request, unlike `ReadOnly`.
        let old = &mut *self.old.dev.0;
        for b in from..from + n { old.invalidate_block(b); }
        old.read_blocks(from, &mut self.data[..len]).map_err(|_| FsError::Io)?;
        if crate::crc32c(&self.data[..len]) != e.crc.get() { return Err(FsError::BadChecksum { block: from }); }
        let to = self.place(n)?;
        self.new.write_blocks(to, &self.data[..len]).map_err(|_| FsError::Io)?;
        e.start_block = to.into();
        Ok(())
    }

    /// Children first, so that each node is written once and complete. The
    /// shape of the tree was checked before; its depth is bounded there.
    fn node(&mut self, block: u64) -> Result<u64, FsError> {
        let mut node: Box<Block> = self.old.read_node(block)?;
        let (mut header, _) = NodeHeader::read_from_prefix(&node[..]).map_err(|_| FsError::Corrupt)?;
        for i in 0..header.nkeys.get() as usize {
            if header.level != 0 {
                let at = NODE_HEADER_SIZE + i * INT_ENTRY + DiskKey::SIZE;
                let child = u64::from_le_bytes(node[at..at + 8].try_into().map_err(|_| FsError::Corrupt)?);
                let moved = self.node(child)?;
                node[at..at + 8].copy_from_slice(&moved.to_le_bytes());
                continue;
            }
            let at = NODE_HEADER_SIZE + i * LEAF_ENTRY;
            let (key, _) = DiskKey::read_from_prefix(&node[at..]).map_err(|_| FsError::Corrupt)?;
            if key.kind != KIND_EXTENT { continue; }
            let at = at + DiskKey::SIZE;
            let (mut extent, _) = ExtentItem::read_from_prefix(&node[at..]).map_err(|_| FsError::Corrupt)?;
            self.data(&mut extent)?;
            node[at..at + core::mem::size_of::<ExtentItem>()].copy_from_slice(extent.as_bytes());
        }
        let to = self.place(1)?;
        header.expected_block = to.into();
        node[..NODE_HEADER_SIZE].copy_from_slice(header.as_bytes());
        let crc = crate::crc32c(&node[4..]);
        node[..4].copy_from_slice(&crc.to_le_bytes());
        self.new.write_block(to, &node).map_err(|_| FsError::Io)?;
        Ok(to)
    }
}

fn same_contents(a: &Summary, b: &Summary) -> bool {
    a.items == b.items && a.digest == b.digest && a.extents.len() == b.extents.len()
        && a.extents.iter().zip(&b.extents).all(|(x, y)| (x.1, x.2) == (y.1, y.2))
}

/// Build at `new` a v11 root with the contents of the one at `old`, and read
/// all of it back. `new` must start less than one block, and at least one
/// sector, after `old`; nobody may have either mounted. On any error the old
/// root is as it was.
pub fn relocate<O: BlockDevice, N: AlignedRoot>(old: &mut O, new: &mut N, limit: usize)
    -> Result<Report, FsError> {
    let source = preflight(old)?;
    let count = new.block_count();
    if count < 4 || count > old.block_count() { return Err(FsError::Corrupt); }
    let mut fs = Sosofs::mount(ReadOnly(&mut *old))?;
    if fs.generation() != source.generation { return Err(FsError::Corrupt); }
    let before = summarize(&mut fs, false, true, limit)?;
    let sb = fs.sb;
    let start = sb.bitmap_start.get();
    let bitmap_blocks = count.div_ceil(BLOCK_SIZE as u64 * 8);
    let mut used = Vec::new();
    used.try_reserve_exact(bitmap_blocks as usize * BLOCK_SIZE).map_err(|_| FsError::NoSpace)?;
    used.resize(bitmap_blocks as usize * BLOCK_SIZE, 0);
    used[0] = 3;
    let mut mover = Mover { old: fs, new: &mut *new, count, used, next: 2, placed: 2,
        bitmap: start..start + u64::from(sb.bitmap_blocks.get()),
        data: alloc::vec![0; EXTENT_MAX_BLOCKS as usize * BLOCK_SIZE] };
    // A refusal for lack of room should come before hours of copying.
    let wanted: u64 = before.extents.iter().map(|e| u64::from(e.1)).sum();
    let room = (2..count).filter(|&b| !mover.old_uses(b) && !mover.old_uses(b + 1)).count() as u64;
    if room < wanted + bitmap_blocks { return Err(FsError::NoSpace); }

    let tree_root = mover.node(sb.tree_root.get())?;
    let bitmap_start = mover.place(bitmap_blocks)?;
    let Mover { used, placed, .. } = mover;
    new.write_blocks(bitmap_start, &used).map_err(|_| FsError::Io)?;
    new.flush().map_err(|_| FsError::Io)?;

    let mut block = [0; BLOCK_SIZE];
    Superblock { magic: MAGIC, crc: 0.into(), generation: source.generation.into(),
        block_count: count.into(), tree_root: tree_root.into(), bitmap_start: bitmap_start.into(),
        bitmap_blocks: u32::try_from(bitmap_blocks).map_err(|_| FsError::Corrupt)?.into(),
        next_inode: sb.next_inode }.write_to_block(&mut block);
    let head: &[u8; SECTOR] = block[..SECTOR].try_into().map_err(|_| FsError::Corrupt)?;
    for slot in 0..2 { new.write_first_sector(slot, head).map_err(|_| FsError::Io)?; }
    new.flush().map_err(|_| FsError::Io)?;

    new.invalidate_all();
    if preflight(new)?.generation != source.generation { return Err(FsError::Corrupt); }
    let after = summarize(&mut Sosofs::mount(ReadOnly(&mut *new))?, false, true, limit)?;
    if !same_contents(&before, &after) { return Err(FsError::Corrupt); }
    check_data(new, &after.extents)?;
    if preflight(old)? != source { return Err(FsError::Corrupt); }
    Ok(Report { generation: source.generation, blocks: placed })
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::builder::build_image;
    use crate::convert::{self, State};
    use crate::policy::ProductionPolicy;
    use block_dev::MemBlockDevice;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// One disk, seen from two positions. Sectors are written one by one, so
    /// a cut can fall inside a block.
    struct Disk { bytes: Vec<u8>, left: usize }
    struct View { disk: Rc<RefCell<Disk>>, first: usize, blocks: u64 }
    impl View {
        fn write(&self, block: u64, data: &[u8]) -> Result<(), BlockError> {
            let mut disk = self.disk.borrow_mut();
            let at = self.first * SECTOR + block as usize * BLOCK_SIZE;
            for (i, sector) in data.chunks_exact(SECTOR).enumerate() {
                disk.left = disk.left.checked_sub(1).ok_or(BlockError::Io)?;
                disk.bytes[at + i * SECTOR..][..SECTOR].copy_from_slice(sector);
            }
            Ok(())
        }
    }
    impl BlockDevice for View {
        fn block_count(&self) -> u64 { self.blocks }
        fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> {
            if b >= self.blocks { return Err(BlockError::OutOfRange); }
            let at = self.first * SECTOR + b as usize * BLOCK_SIZE;
            out.copy_from_slice(&self.disk.borrow().bytes[at..at + BLOCK_SIZE]);
            Ok(())
        }
        fn write_block(&mut self, b: u64, data: &Block) -> Result<(), BlockError> {
            if b >= self.blocks { return Err(BlockError::OutOfRange); }
            self.write(b, data)
        }
        fn flush(&mut self) -> Result<(), BlockError> { Ok(()) }
    }
    impl AlignedRoot for View {
        fn write_first_sector(&mut self, b: u64, data: &[u8; SECTOR]) -> Result<(), BlockError> { self.write(b, data) }
    }

    const BLOCKS: u64 = 1200;
    fn contents(n: usize) -> Vec<u8> { (0..n * 997 % 90_000).map(|i| (i * 31 + n) as u8).collect() }

    /// The old view `skew` sectors before a boundary, over a used volume with
    /// holes; the byte after the partition belongs to somebody else.
    fn machine(skew: usize, big: usize) -> (Rc<RefCell<Disk>>, View, View) {
        static NEXT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sosofs-realign-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut dev = MemBlockDevice::new(BLOCKS);
        build_image(&dir, &mut dev).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        let mut fs = Sosofs::mount(dev).unwrap();
        let bin = fs.mkdir(ROOT_INODE, "bin", 1).unwrap();
        fs.create_file(bin, "init", b"\x7fELF init", 1).unwrap();
        for n in 0..60 {
            fs.create_file(ROOT_INODE, &format!("f{n}"), &contents(n), n as u64).unwrap();
            fs.commit().unwrap();
        }
        for n in (0..60).step_by(3) { fs.unlink(ROOT_INODE, &format!("f{n}")).unwrap(); }
        fs.create_file(ROOT_INODE, "big", &vec![5; big * BLOCK_SIZE], 1).unwrap();
        fs.commit().unwrap();
        let bytes = fs.into_device().data().to_vec();
        let first = 16 - skew;
        let mut disk = vec![0xa5; first * SECTOR];
        disk.extend_from_slice(&bytes);
        disk.extend_from_slice(&[0xa5; BLOCK_SIZE]);
        let disk = Rc::new(RefCell::new(Disk { bytes: disk, left: usize::MAX }));
        let old = View { disk: disk.clone(), first, blocks: BLOCKS };
        let new = View { disk: disk.clone(), first: 16, blocks: BLOCKS - 1 };
        (disk, old, new)
    }

    fn check(view: &mut View, big: usize) {
        let mut fs = Sosofs::mount(ReadOnly(view)).unwrap();
        for n in 0..60 {
            let found = fs.resolve(&format!("/f{n}"));
            if n % 3 == 0 { assert!(found.is_err()); continue; }
            assert_eq!(fs.read_file(found.unwrap()).unwrap(), contents(n));
        }
        let ino = fs.resolve("/big").unwrap();
        assert_eq!(fs.read_file(ino).unwrap(), vec![5; big * BLOCK_SIZE]);
    }

    #[test]
    fn both_positions_mount_until_the_partition_moves() {
        for skew in 1..8 {
            let (disk, mut old, mut new) = machine(skew, 40);
            let outside = |d: &Rc<RefCell<Disk>>| {
                let d = d.borrow();
                assert!(d.bytes[..(16 - skew) * SECTOR].iter().all(|&b| b == 0xa5));
                assert!(d.bytes[(16 - skew) * SECTOR + BLOCKS as usize * BLOCK_SIZE..].iter().all(|&b| b == 0xa5));
            };
            relocate(&mut old, &mut new, 1 << 16).unwrap();
            outside(&disk);
            check(&mut old, 40);
            check(&mut new, 40);
            // What comes next on the real machine: writes, then v12.
            let mut fs = Sosofs::mount(new).unwrap();
            for n in 0..20 {
                fs.create_file(ROOT_INODE, &format!("after{n}"), &contents(n + 7), 9).unwrap();
                fs.commit().unwrap();
            }
            let mut new = fs.into_device();
            check(&mut new, 40);
            convert::convert(&mut new, 16_384, &ProductionPolicy::default()).unwrap();
            assert_eq!(convert::state(&mut new), Ok(State::Ready));
            crate::migration::check_v12(new, 16_384).unwrap();
            outside(&disk);
        }
    }

    #[test]
    fn a_cut_at_any_sector_leaves_the_old_root_and_can_be_repeated() {
        let (disk, mut old, mut new) = machine(6, 3);
        let pristine = disk.borrow().bytes.clone();
        disk.borrow_mut().left = usize::MAX;
        relocate(&mut old, &mut new, 1 << 16).unwrap();
        let total = usize::MAX - disk.borrow().left;
        for cut in (0..total).step_by(97).chain(total - 12..total) {
            *disk.borrow_mut() = Disk { bytes: pristine.clone(), left: cut };
            assert!(relocate(&mut old, &mut new, 1 << 16).is_err(), "{cut}");
            check(&mut old, 3);
            // v11 goes on living, over what the attempt left in free blocks.
            disk.borrow_mut().left = usize::MAX;
            let mut fs = Sosofs::mount(old).unwrap();
            fs.create_file(ROOT_INODE, "meanwhile", &contents(50), 1).unwrap();
            fs.commit().unwrap();
            old = fs.into_device();
            relocate(&mut old, &mut new, 1 << 16).unwrap();
            check(&mut new, 3);
        }
    }

    #[test]
    fn refuses_without_room_or_with_damaged_data() {
        let (disk, mut old, mut new) = machine(6, 420);
        let before = disk.borrow().bytes.clone();
        assert_eq!(relocate(&mut old, &mut new, 1 << 16), Err(FsError::NoSpace));
        assert_eq!(disk.borrow().bytes, before);

        let (disk, mut old, mut new) = machine(6, 3);
        let at = { let mut fs = Sosofs::mount(ReadOnly(&mut old)).unwrap();
            summarize(&mut fs, false, true, 1 << 16).unwrap().extents[5].0 };
        disk.borrow_mut().bytes[10 * SECTOR + at as usize * BLOCK_SIZE + 9] ^= 1;
        assert!(matches!(relocate(&mut old, &mut new, 1 << 16), Err(FsError::BadChecksum { .. })));
    }
}
