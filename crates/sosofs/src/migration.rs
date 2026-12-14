//! Read-only preflight for an offline v11 to v12 migration.
//! No operation in this module can publish new filesystem metadata.
use crate::layout::*;
use crate::{FsError, Sosofs};
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationPlan {
    pub generation: u64,
    pub blocks: u64,
    pub next_inode: u64,
    pub free_blocks: u64,
}

/// Prevent even accidental writes while inspecting an installed filesystem.
struct ReadOnly<'a, D>(&'a mut D);
impl<D: BlockDevice> BlockDevice for ReadOnly<'_, D> {
    fn block_count(&self) -> u64 { self.0.block_count() }
    fn read_block(&mut self, b: u64, buf: &mut Block) -> Result<(), BlockError> {
        self.0.invalidate_block(b);
        self.0.read_block(b, buf)
    }
    fn write_block(&mut self, _: u64, _: &Block) -> Result<(), BlockError> { Err(BlockError::Io) }
    fn flush(&mut self) -> Result<(), BlockError> { Err(BlockError::Io) }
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

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::builder::build_image;
    use block_dev::MemBlockDevice;

    fn image() -> MemBlockDevice {
        let dir = std::env::temp_dir().join(format!("sosofs-preflight-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut dev = MemBlockDevice::new(128);
        build_image(&dir, &mut dev).unwrap();
        let _ = std::fs::remove_dir(&dir);
        let mut fs = Sosofs::mount(dev).unwrap();
        let ino = fs.create_file(ROOT_INODE, "original", b"existing content", 17).unwrap();
        fs.link(ino, ROOT_INODE, "alias").unwrap();
        fs.symlink(ROOT_INODE, "symbolic", "original", 18).unwrap();
        fs.into_device()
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
