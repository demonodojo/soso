//! A partition of a [`Disk`], as the FAT and sosofs libraries want it.
use crate::{CHUNK, Disk, PER_BLOCK, Range, SECTOR};
use alloc::vec::Vec;
use block_dev::{BLOCK_SIZE, Block, BlockDevice, BlockError};
use espfat_core::{FatError, Sectores};

pub(crate) struct Fat<'d, D: Disk> {
    pub disk: &'d mut D,
    pub part: Range,
}

impl<D: Disk> Fat<'_, D> {
    fn place(&self, lba: u64, len: usize) -> Result<u64, FatError> {
        gptdisk::checked_partition_lba(self.part.first, self.part.sectors(), lba, len.div_ceil(SECTOR) as u64)
            .ok_or(FatError::Io)
    }
}

impl<D: Disk> Sectores for Fat<'_, D> {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FatError> {
        let at = self.place(lba, buf.len())?;
        self.disk.read(at, buf).map_err(|_| FatError::Io)
    }
    fn escribir(&mut self, lba: u64, buf: &[u8]) -> Result<(), FatError> {
        let at = self.place(lba, buf.len())?;
        self.disk.write(at, buf).map_err(|_| FatError::Io)
    }
    fn vaciar(&mut self) -> Result<(), FatError> {
        self.disk.flush().map_err(|_| FatError::Io)
    }
}

/// Root partition. The image is written block by block and in order: runs are
/// gathered into one transfer. Anything else forces them out first.
pub(crate) struct Blocks<'d, D: Disk> {
    disk: &'d mut D,
    part: Range,
    run: Vec<u8>,
    run_start: u64,
    /// Shown instead of blocks 0 and 1, to check an image not yet published.
    superblock: Option<&'d Block>,
}

impl<'d, D: Disk> Blocks<'d, D> {
    pub fn new(disk: &'d mut D, part: Range) -> Self {
        Self { disk, part, run: Vec::new(), run_start: 0, superblock: None }
    }

    pub fn unpublished(disk: &'d mut D, part: Range, superblock: &'d Block) -> Self {
        Self { superblock: Some(superblock), ..Self::new(disk, part) }
    }

    fn lba(&self, block: u64, len: usize) -> Result<u64, BlockError> {
        let at = block.checked_mul(PER_BLOCK).ok_or(BlockError::OutOfRange)?;
        gptdisk::checked_partition_lba(self.part.first, self.part.sectors(), at, (len / SECTOR) as u64)
            .ok_or(BlockError::OutOfRange)
    }

    fn put_run(&mut self) -> Result<(), BlockError> {
        if self.run.is_empty() {
            return Ok(());
        }
        let at = self.lba(self.run_start, self.run.len())?;
        self.disk.write(at, &self.run).map_err(|_| BlockError::Io)?;
        self.run.clear();
        Ok(())
    }
}

impl<D: Disk> BlockDevice for Blocks<'_, D> {
    fn block_count(&self) -> u64 {
        self.part.sectors() / PER_BLOCK
    }

    fn read_block(&mut self, block: u64, buf: &mut Block) -> Result<(), BlockError> {
        self.read_blocks(block, buf)
    }

    fn max_blocks_per_request(&self) -> usize {
        CHUNK / BLOCK_SIZE
    }

    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        if buf.len() % BLOCK_SIZE != 0 {
            return Err(BlockError::OutOfRange);
        }
        self.put_run()?;
        for (i, part) in buf.chunks_mut(CHUNK).enumerate() {
            let at = self.lba(start + (i * (CHUNK / BLOCK_SIZE)) as u64, part.len())?;
            self.disk.read(at, part).map_err(|_| BlockError::Io)?;
        }
        if let Some(sb) = self.superblock {
            for (b, out) in (start..2).zip(buf.chunks_exact_mut(BLOCK_SIZE)) {
                debug_assert!(b < 2);
                out.copy_from_slice(sb);
            }
        }
        Ok(())
    }

    fn write_block(&mut self, block: u64, buf: &Block) -> Result<(), BlockError> {
        // Superblocks are published on their own, never as part of the image.
        if block < 2 || self.superblock.is_some() {
            return Err(BlockError::Io);
        }
        self.lba(block, BLOCK_SIZE)?;
        let next = self.run_start + (self.run.len() / BLOCK_SIZE) as u64;
        if block != next || self.run.len() == CHUNK {
            self.put_run()?;
        }
        if self.run.is_empty() {
            self.run.reserve_exact(CHUNK);
            self.run_start = block;
        }
        self.run.extend_from_slice(buf);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.put_run()?;
        self.disk.flush().map_err(|_| BlockError::Io)
    }
}
