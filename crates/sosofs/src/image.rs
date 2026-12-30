//! Writes a filesystem image from scratch, in one pass and without `std`.
//!
//! The host `mkfs` (`builder`) and the installer inside soso share this
//! writer; they differ in where the files come from. Blocks are handed out in
//! order, items are kept sorted in memory and the tree is written bottom-up at
//! the end, with leaves about 85 % full.
//!
//! Nothing here publishes the image: [`ImageWriter::finish`] returns the
//! superblock and the caller decides when both copies reach the disk.
use crate::layout::*;
use crate::policy::{InodeFacts, ProductionPolicy, is_executable};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use block_dev::{BLOCK_SIZE, Block, BlockDevice};
use zerocopy::IntoBytes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageError {
    Device,
    DiskFull,
    NameTooLong,
    /// The permission policy rejects the inode, or its name is reserved.
    Invalid,
    /// The source could not be read, or gave more or less than it declared.
    Source,
}

pub struct FinishedImage {
    /// Contents of blocks 0 and 1.
    pub superblock: Block,
    pub inodes: u64,
    pub blocks_used: u64,
}

pub struct ImageWriter<'d, D: BlockDevice> {
    dev: &'d mut D,
    next_block: u64,
    next_inode: u64,
    items: BTreeMap<Key, [u8; ITEM_PAYLOAD]>,
    /// `Some` makes a v12 image, `None` a v11 one.
    policy: Option<&'d ProductionPolicy>,
}

impl<'d, D: BlockDevice> ImageWriter<'d, D> {
    /// The first inode handed out is the root directory.
    pub fn new(dev: &'d mut D, policy: Option<&'d ProductionPolicy>) -> Result<Self, ImageError> {
        let bitmap = dev.block_count().div_ceil(BLOCK_SIZE as u64 * 8);
        if dev.block_count() < 4 || u32::try_from(bitmap).is_err() {
            return Err(ImageError::DiskFull);
        }
        // After superblocks A and B.
        Ok(Self { dev, next_block: 2, next_inode: ROOT_INODE, items: BTreeMap::new(), policy })
    }

    pub fn device(&mut self) -> &mut D {
        self.dev
    }

    pub fn alloc_inode(&mut self) -> u64 {
        let ino = self.next_inode;
        self.next_inode += 1;
        ino
    }

    fn alloc_blocks(&mut self, n: u64) -> Result<u64, ImageError> {
        let end = self.next_block.checked_add(n).ok_or(ImageError::DiskFull)?;
        if end > self.dev.block_count() {
            return Err(ImageError::DiskFull);
        }
        Ok(core::mem::replace(&mut self.next_block, end))
    }

    fn put(&mut self, key: Key, payload: &[u8]) {
        let mut buf = [0u8; ITEM_PAYLOAD];
        buf[..payload.len()].copy_from_slice(payload);
        self.items.insert(key, buf);
    }

    fn put_inode(&mut self, ino: u64, inode: &InodeItem, rel: &str, executable: bool) -> Result<(), ImageError> {
        let mut payload = [0; ITEM_PAYLOAD];
        payload[..inode.as_bytes().len()].copy_from_slice(inode.as_bytes());
        if let Some(policy) = self.policy {
            let mut path = String::from("/");
            path.push_str(rel);
            let facts = InodeFacts { paths: vec![path], executable };
            let perms = policy.permissions_for_facts(&facts, inode).map_err(|_| ImageError::Invalid)?;
            if !perms.encode(&mut payload) {
                return Err(ImageError::Invalid);
            }
        }
        self.put(Key::inode(ino), &payload);
        Ok(())
    }

    /// Directory at `rel`, relative to the root and without a leading slash.
    pub fn put_dir(&mut self, ino: u64, rel: &str, mtime: u64) -> Result<(), ImageError> {
        let inode = InodeItem { file_type: FT_DIR, _pad: [0; 7], size: 0.into(), mtime: mtime.into() };
        self.put_inode(ino, &inode, rel, false)
    }

    pub fn put_dirent(&mut self, dir: u64, name: &str, child: u64) -> Result<(), ImageError> {
        if self.policy.is_some() && name == crate::permissions::V12_WHITEOUT_DIR {
            return Err(ImageError::Invalid);
        }
        if name.len() > NAME_MAX {
            return Err(ImageError::NameTooLong);
        }
        let mut de = DirentItem { child: child.into(), name_len: name.len() as u8, _pad: [0; 7], name: [0; NAME_MAX] };
        de.name[..name.len()].copy_from_slice(name.as_bytes());
        // Linear probing, in case two names share a hash.
        let mut off = name_hash(name.as_bytes());
        while self.items.contains_key(&Key { inode: dir, kind: KIND_DIRENT, offset: off }) {
            off = off.wrapping_add(1);
        }
        self.put(Key { inode: dir, kind: KIND_DIRENT, offset: off }, de.as_bytes());
        Ok(())
    }

    /// File or symbolic link of exactly `size` bytes. `read` must fill the
    /// whole buffer it is given; it is called in order, one extent at a time.
    pub fn put_file(
        &mut self,
        ino: u64,
        kind: u8,
        rel: &str,
        mtime: u64,
        size: u64,
        read: &mut dyn FnMut(&mut [u8]) -> Result<(), ImageError>,
    ) -> Result<(), ImageError> {
        let max = EXTENT_MAX_BLOCKS as usize * BLOCK_SIZE;
        let mut executable = false;
        let mut done = 0u64;
        let mut buf = Vec::new();
        while done < size {
            let len = (size - done).min(max as u64) as usize;
            let blocks = len.div_ceil(BLOCK_SIZE);
            buf.clear();
            buf.resize(blocks * BLOCK_SIZE, 0);
            read(&mut buf[..len])?;
            if done == 0 {
                executable = kind == FT_FILE && is_executable(&buf[..len]);
            }
            let start = self.alloc_blocks(blocks as u64)?;
            for (j, block) in buf.chunks_exact(BLOCK_SIZE).enumerate() {
                self.dev.write_block(start + j as u64, block.try_into().unwrap()).map_err(|_| ImageError::Device)?;
            }
            let extent = ExtentItem {
                start_block: start.into(),
                block_count: (blocks as u32).into(),
                crc: crate::crc32c(&buf).into(),
            };
            self.put(Key { inode: ino, kind: KIND_EXTENT, offset: done }, extent.as_bytes());
            done += len as u64;
        }
        let inode = InodeItem { file_type: kind, _pad: [0; 7], size: size.into(), mtime: mtime.into() };
        self.put_inode(ino, &inode, rel, executable)
    }

    pub fn put_bytes(&mut self, ino: u64, kind: u8, rel: &str, mtime: u64, data: &[u8]) -> Result<(), ImageError> {
        let mut rest = data;
        self.put_file(ino, kind, rel, mtime, data.len() as u64, &mut |out| {
            let (now, later) = rest.split_at(out.len());
            out.copy_from_slice(now);
            rest = later;
            Ok(())
        })
    }

    fn write_node(&mut self, level: u8, entries: &[(Key, &[u8])], entry_size: usize) -> Result<u64, ImageError> {
        let block = self.alloc_blocks(1)?;
        let mut buf: Block = [0; BLOCK_SIZE];
        let hdr = NodeHeader {
            crc: 0.into(),
            generation: 1.into(),
            expected_block: block.into(),
            level,
            _pad: 0,
            nkeys: (entries.len() as u16).into(),
            _pad2: [0; 8],
        };
        buf[..NODE_HEADER_SIZE].copy_from_slice(hdr.as_bytes());
        for (i, (key, payload)) in entries.iter().enumerate() {
            let off = NODE_HEADER_SIZE + i * entry_size;
            buf[off..off + DiskKey::SIZE].copy_from_slice(DiskKey::from_key(*key).as_bytes());
            buf[off + DiskKey::SIZE..off + DiskKey::SIZE + payload.len()].copy_from_slice(payload);
        }
        let crc = crate::crc32c(&buf[4..]);
        buf[..4].copy_from_slice(&crc.to_le_bytes());
        self.dev.write_block(block, &buf).map_err(|_| ImageError::Device)?;
        Ok(block)
    }

    fn write_tree(&mut self) -> Result<u64, ImageError> {
        // Room for later insertions.
        let leaf_fill = (LEAF_CAP * 85 / 100).max(1);
        let int_fill = (INT_CAP * 85 / 100).max(2);
        let items = core::mem::take(&mut self.items);
        let mut level_nodes: Vec<(Key, u64)> = Vec::new(); // (lowest key, block)
        let mut group: Vec<(Key, &[u8])> = Vec::with_capacity(leaf_fill);
        for (key, payload) in &items {
            group.push((*key, payload));
            if group.len() == leaf_fill {
                level_nodes.push((group[0].0, self.write_node(0, &group, LEAF_ENTRY)?));
                group.clear();
            }
        }
        if !group.is_empty() {
            level_nodes.push((group[0].0, self.write_node(0, &group, LEAF_ENTRY)?));
        }
        if level_nodes.is_empty() {
            return self.write_node(0, &[], LEAF_ENTRY);
        }
        let mut level = 1u8;
        while level_nodes.len() > 1 {
            let children: Vec<(Key, [u8; 8])> = level_nodes.iter().map(|(k, b)| (*k, b.to_le_bytes())).collect();
            level_nodes.clear();
            for chunk in children.chunks(int_fill) {
                let refs: Vec<(Key, &[u8])> = chunk.iter().map(|(k, b)| (*k, &b[..])).collect();
                level_nodes.push((refs[0].0, self.write_node(level, &refs, INT_ENTRY)?));
            }
            level += 1;
        }
        Ok(level_nodes[0].1)
    }

    fn write_bitmap(&mut self) -> Result<(u64, u64), ImageError> {
        let per_block = BLOCK_SIZE as u64 * 8;
        let blocks = self.dev.block_count().div_ceil(per_block);
        let start = self.alloc_blocks(blocks)?;
        // Everything handed out so far is in use, the bitmap itself included.
        let used = self.next_block;
        for b in 0..blocks {
            let mut buf: Block = [0; BLOCK_SIZE];
            let here = used.saturating_sub(b * per_block).min(per_block) as usize;
            buf[..here / 8].fill(0xff);
            if here % 8 != 0 {
                buf[here / 8] = (1u8 << (here % 8)) - 1;
            }
            self.dev.write_block(start + b, &buf).map_err(|_| ImageError::Device)?;
        }
        Ok((start, blocks))
    }

    /// Write the tree and the bitmap, make them durable and return the
    /// superblock that would publish them.
    pub fn finish(mut self) -> Result<FinishedImage, ImageError> {
        let tree_root = self.write_tree()?;
        let (bitmap_start, bitmap_blocks) = self.write_bitmap()?;
        self.dev.flush().map_err(|_| ImageError::Device)?;
        let sb = Superblock {
            magic: if self.policy.is_some() { MAGIC_V12 } else { MAGIC },
            crc: 0.into(),
            generation: 1.into(),
            block_count: self.dev.block_count().into(),
            tree_root: tree_root.into(),
            bitmap_start: bitmap_start.into(),
            bitmap_blocks: (bitmap_blocks as u32).into(),
            next_inode: self.next_inode.into(),
        };
        let mut superblock: Block = [0; BLOCK_SIZE];
        sb.write_to_block(&mut superblock);
        Ok(FinishedImage { superblock, inodes: self.next_inode - 1, blocks_used: self.next_block })
    }
}

/// A volume of either format, for the installer to read from. Offline: no
/// permissions are checked.
pub fn mount_any<D: BlockDevice>(mut dev: D) -> Result<crate::Sosofs<D>, crate::FsError> {
    let mut head: Block = [0; BLOCK_SIZE];
    dev.read_block(0, &mut head).map_err(|_| crate::FsError::Io)?;
    let magic = if head.starts_with(&MAGIC_V12) { MAGIC_V12 } else { MAGIC };
    crate::Sosofs::mount_format(dev, magic)
}

/// Read one file of a volume of either format, to carry over a setting of the
/// installation being replaced.
pub fn read_config<D: BlockDevice>(dev: D, path: &str, max: usize) -> Result<Vec<u8>, crate::FsError> {
    let mut fs = mount_any(dev)?;
    let ino = fs.resolve(path)?;
    if fs.stat_inode(ino)?.size.get() > max as u64 {
        return Err(crate::FsError::NoSpace);
    }
    fs.read_file(ino)
}
