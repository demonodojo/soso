//! Volumes that are mounted at the same time.
use block_dev::{Block, BlockDevice, BlockError};

use crate::{Error, Pool, VolumeId};

/// Exclusive access to a pool, with whatever lock its owner uses. It is taken
/// for one operation at a time and nothing else is locked meanwhile, except by
/// the device itself.
pub trait PoolLock {
    type Device: BlockDevice;
    fn with<R>(&self, run: impl FnOnce(&mut Pool<Self::Device>) -> R) -> R;
}

/// A volume that owns its handle to the pool, so that several can live at once.
///
/// `flush` makes durable what all of them have written, not only this one.
pub struct SharedVolume<P: PoolLock> { pool: P, id: VolumeId, capacity: u64, max_request: usize }

impl<P: PoolLock> SharedVolume<P> {
    pub fn new(pool: P, id: VolumeId) -> Result<Self, Error> {
        let (capacity, max_request) = pool.with(|p| p.volume(id).map(|v| (v.block_count(), v.max_blocks_per_request())))?;
        Ok(Self { pool, id, capacity, max_request })
    }

    fn with<R>(&self, run: impl FnOnce(&mut crate::VolumeDevice<'_, P::Device>) -> Result<R, BlockError>) -> Result<R, BlockError> {
        self.pool.with(|p| run(&mut p.volume(self.id).map_err(|_| BlockError::Io)?))
    }
}

impl<P: PoolLock> BlockDevice for SharedVolume<P> {
    fn block_count(&self) -> u64 { self.capacity }
    fn max_blocks_per_request(&self) -> usize { self.max_request }
    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> { self.with(|v| v.read_block(b, out)) }
    fn read_blocks(&mut self, b: u64, out: &mut [u8]) -> Result<(), BlockError> { self.with(|v| v.read_blocks(b, out)) }
    fn write_block(&mut self, b: u64, data: &Block) -> Result<(), BlockError> { self.with(|v| v.write_block(b, data)) }
    fn reserve(&mut self, b: u64, n: u64) -> Result<u64, BlockError> { self.with(|v| v.reserve(b, n)) }
    fn flush(&mut self) -> Result<(), BlockError> { self.with(|v| v.flush()) }
}
