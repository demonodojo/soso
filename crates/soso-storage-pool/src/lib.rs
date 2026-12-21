//! Host-testable, in-memory extent allocator for the experimental storage pool.
//!
//! This is NOT a persistent pool or a BlockDevice. Callers must not use it to
//! expose data or reclaim live filesystem blocks. Durable publication, I/O
//! lifetimes, zeroing and reservation policy are separate subsequent layers.
#![no_std]

extern crate alloc;
use alloc::collections::BTreeMap;

pub type VolumeId = u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Extent {
    pub logical: u64,
    pub physical: u64,
    pub blocks: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidRange,
    InvalidAlignment,
    DuplicateVolume,
    UnknownVolume,
    Overlap,
    NoSpace,
    NotMapped,
}

struct Volume {
    capacity: u64,
    used: u64,
    extents: BTreeMap<u64, Extent>,
}

/// All ranges are half-open, in 4 KiB blocks. The allocator owns only
/// [start, end); its caller excludes headers and reserved metadata.
/// Mutation requires exclusive access. Extents are currently freed whole.
pub struct Allocator {
    free: BTreeMap<u64, u64>,
    volumes: BTreeMap<VolumeId, Volume>,
    total: u64,
    free_blocks: u64,
}

impl Allocator {
    pub fn new(start: u64, blocks: u64) -> Result<Self, Error> {
        if blocks == 0 || start.checked_add(blocks).is_none() {
            return Err(Error::InvalidRange);
        }
        let mut free = BTreeMap::new();
        free.insert(start, blocks);
        Ok(Self {
            free,
            volumes: BTreeMap::new(),
            total: blocks,
            free_blocks: blocks,
        })
    }

    /// Capacity is a logical address limit, not a physical reservation.
    pub fn create_volume(&mut self, id: VolumeId, capacity: u64) -> Result<(), Error> {
        if id == 0 || capacity == 0 {
            return Err(Error::InvalidRange);
        }
        if self.volumes.contains_key(&id) {
            return Err(Error::DuplicateVolume);
        }
        self.volumes.insert(id, Volume {
            capacity,
            used: 0,
            extents: BTreeMap::new(),
        });
        Ok(())
    }

    pub fn total_blocks(&self) -> u64 {
        self.total
    }

    pub fn free_blocks(&self) -> u64 {
        self.free_blocks
    }

    pub fn used_blocks(&self, id: VolumeId) -> Result<u64, Error> {
        Ok(self.volumes.get(&id).ok_or(Error::UnknownVolume)?.used)
    }

    /// First-fit allocation, with a physical power-of-two block alignment.
    /// No state is changed on validation failure or lack of a suitable run.
    pub fn allocate(
        &mut self,
        id: VolumeId,
        logical: u64,
        blocks: u64,
        alignment: u64,
    ) -> Result<Extent, Error> {
        if !alignment.is_power_of_two() {
            return Err(Error::InvalidAlignment);
        }
        let end = logical.checked_add(blocks).ok_or(Error::InvalidRange)?;
        let volume = self.volumes.get(&id).ok_or(Error::UnknownVolume)?;
        if blocks == 0 || end > volume.capacity {
            return Err(Error::InvalidRange);
        }
        if let Some((_, prev)) = volume.extents.range(..=logical).next_back() {
            if prev.logical + prev.blocks > logical {
                return Err(Error::Overlap);
            }
        }
        if let Some((&next, _)) = volume.extents.range(logical..).next() {
            if next < end {
                return Err(Error::Overlap);
            }
        }
        let (run, len, physical) = self.free.iter().find_map(|(&start, &len)| {
            let aligned = start.checked_add(alignment - 1)? & !(alignment - 1);
            let stop = aligned.checked_add(blocks)?;
            (stop <= start + len).then_some((start, len, aligned))
        }).ok_or(Error::NoSpace)?;

        let stop = physical + blocks;
        self.free.remove(&run);
        if run < physical {
            self.free.insert(run, physical - run);
        }
        if stop < run + len {
            self.free.insert(stop, run + len - stop);
        }
        let extent = Extent { logical, physical, blocks };
        // The volume was checked above and cannot disappear under &mut self.
        let volume = self.volumes.get_mut(&id).expect("validated volume");
        volume.extents.insert(logical, extent);
        volume.used += blocks;
        self.free_blocks -= blocks;
        Ok(extent)
    }

    /// Translate a single logical block; holes are represented by None.
    /// This does not read or expose physical data.
    pub fn translate(&self, id: VolumeId, logical: u64) -> Result<Option<u64>, Error> {
        let volume = self.volumes.get(&id).ok_or(Error::UnknownVolume)?;
        if logical >= volume.capacity {
            return Err(Error::InvalidRange);
        }
        Ok(volume.extents.range(..=logical).next_back().and_then(|(_, extent)| {
            let offset = logical - extent.logical;
            (offset < extent.blocks).then(|| extent.physical + offset)
        }))
    }

    /// Release exactly one complete extent by its logical start. This is
    /// only a metadata operation; the eventual I/O layer must establish
    /// that no committed root, reader or outstanding I/O still references it.
    pub fn release(&mut self, id: VolumeId, logical: u64) -> Result<Extent, Error> {
        let volume = self.volumes.get_mut(&id).ok_or(Error::UnknownVolume)?;
        let extent = volume.extents.remove(&logical).ok_or(Error::NotMapped)?;
        volume.used -= extent.blocks;
        self.free_blocks += extent.blocks;

        let mut start = extent.physical;
        let mut len = extent.blocks;
        if let Some((&left, &left_len)) = self.free.range(..start).next_back() {
            if left + left_len == start {
                self.free.remove(&left);
                start = left;
                len += left_len;
            }
        }
        if let Some(&right_len) = self.free.get(&(start + len)) {
            self.free.remove(&(start + len));
            len += right_len;
        }
        self.free.insert(start, len);
        Ok(extent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeSet;

    #[test]
    fn shared_space_and_reuse() {
        let mut a = Allocator::new(8, 100).unwrap();
        a.create_volume(1, 200).unwrap();
        a.create_volume(2, 200).unwrap();
        let first = a.allocate(1, 0, 60, 1).unwrap();
        let second = a.allocate(2, 0, 40, 1).unwrap();
        assert_eq!(a.free_blocks(), 0);
        assert_eq!(a.allocate(2, 40, 1, 1), Err(Error::NoSpace));
        assert_eq!(a.translate(1, 59), Ok(Some(first.physical + 59)));
        assert_eq!(a.translate(2, 39), Ok(Some(second.physical + 39)));
        assert_eq!(a.release(1, 0), Ok(first));
        assert_eq!(a.translate(1, 0), Ok(None));
        assert_eq!(a.allocate(2, 40, 60, 1).unwrap().physical, first.physical);
        assert_eq!(a.used_blocks(2), Ok(100));
        assert_eq!(a.free_blocks(), 0);
    }

    #[test]
    fn alignment_split_and_coalesce() {
        let mut a = Allocator::new(3, 100).unwrap();
        a.create_volume(1, 100).unwrap();
        let e = a.allocate(1, 0, 8, 16).unwrap();
        assert_eq!(e.physical, 16);
        let f = a.allocate(1, 8, 13, 1).unwrap();
        assert_eq!(f.physical, 3);
        a.release(1, 0).unwrap();
        a.release(1, 8).unwrap();
        assert_eq!(a.allocate(1, 0, 100, 1).unwrap().physical, 3);
    }

    #[test]
    fn failed_operations_preserve_accounting() {
        assert!(matches!(Allocator::new(u64::MAX, 1), Err(Error::InvalidRange)));
        let mut a = Allocator::new(0, 64).unwrap();
        a.create_volume(1, 64).unwrap();
        a.allocate(1, 8, 8, 1).unwrap();
        assert_eq!(a.create_volume(1, 64), Err(Error::DuplicateVolume));
        assert_eq!(a.allocate(1, 7, 2, 1), Err(Error::Overlap));
        assert_eq!(a.allocate(1, 15, 2, 1), Err(Error::Overlap));
        assert_eq!(a.allocate(1, 63, 2, 1), Err(Error::InvalidRange));
        assert_eq!(a.allocate(1, u64::MAX, 2, 1), Err(Error::InvalidRange));
        assert_eq!(a.allocate(1, 0, 1, 3), Err(Error::InvalidAlignment));
        assert_eq!(a.allocate(1, 0, 0, 1), Err(Error::InvalidRange));
        assert_eq!(a.allocate(2, 0, 1, 1), Err(Error::UnknownVolume));
        assert_eq!(a.release(1, 9), Err(Error::NotMapped));
        assert_eq!(a.translate(1, 64), Err(Error::InvalidRange));
        assert_eq!(a.used_blocks(1), Ok(8));
        assert_eq!(a.free_blocks(), 56);
    }

    #[test]
    fn deterministic_mixed_operations_never_overlap() {
        let mut a = Allocator::new(32, 128).unwrap();
        for id in 1..=4 {
            a.create_volume(id, 64).unwrap();
        }
        let mut state = 0x1234_5678u64;
        for _ in 0..2000 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let id = (state >> 32) % 4 + 1;
            let logical = (state >> 40) % 64;
            if state >> 63 == 0 {
                let _ = a.allocate(id, logical, 1, 1);
            } else {
                let _ = a.release(id, logical);
            }
            let mut seen = BTreeSet::new();
            for id in 1..=4 {
                let mut used = 0;
                for lba in 0..64 {
                    if let Some(physical) = a.translate(id, lba).unwrap() {
                        assert!((32..160).contains(&physical));
                        assert!(seen.insert(physical));
                        used += 1;
                    }
                }
                assert_eq!(a.used_blocks(id), Ok(used));
            }
            assert_eq!(seen.len() as u64 + a.free_blocks(), a.total_blocks());
        }
    }
}
