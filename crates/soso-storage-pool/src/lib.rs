//! Host-testable, in-memory extent allocator for the experimental storage pool.
//!
//! The allocator alone is NOT a persistent pool or a BlockDevice. Experimental
//! commit and device modules are for disposable host images only, not for
//! mounting live filesystem blocks. Reservations protect block counts, not
//! physical contiguity.
#![no_std]

extern crate alloc;

pub mod commit;
pub mod device;
pub mod image;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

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
    QuotaExceeded,
    ReservedSpace,
    InvalidPolicy,
    InvalidSnapshot,
    NotMapped,
}

/// Physical accounting policy in blocks, independent of logical capacity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Policy {
    pub limit: u64,
    pub guarantee: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Usage {
    pub capacity: u64,
    pub used: u64,
    pub policy: Policy,
}

/// Ownership of an immutable registry allocation. Birth is its creating
/// authenticated pool generation, never a caller-selected reusable ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegistryTag {
    pub owner: [u8;32],
    pub birth: u64,
}

/// Separate classification for mutable root-authenticated volumes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncryptedTag { pub owner:[u8;32], pub birth:u64, pub floor:u64, pub role:EncryptedRole }
/// Old authenticated encodings only represent Unclassified. A retention
/// role is assigned at creation by the primary profile, never inferred
/// from an owner hash or retroactively granted by a legacy decoder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncryptedRole { Unclassified, Retention }

/// Portable in-memory metadata image, not an on-disk encoding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VolumeSnapshot {
    pub id: VolumeId,
    pub capacity: u64,
    pub policy: Policy,
    pub extents: Vec<Extent>,
    pub registry: Option<RegistryTag>,
    pub encrypted: Option<EncryptedTag>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub start: u64,
    pub blocks: u64,
    pub volumes: Vec<VolumeSnapshot>,
}

struct Volume {
    capacity: u64,
    policy: Policy,
    used: u64,
    extents: BTreeMap<u64, Extent>,
    registry: Option<RegistryTag>,
    encrypted: Option<EncryptedTag>,
}

/// All ranges are half-open, in 4 KiB blocks. The allocator owns only
/// [start, end); its caller excludes headers and reserved metadata.
/// Mutation requires exclusive access. Range release changes metadata only.
pub struct Allocator {
    free: BTreeMap<u64, u64>,
    volumes: BTreeMap<VolumeId, Volume>,
    start: u64,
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
            start,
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
            policy: Policy { limit: capacity, guarantee: 0 },
            used: 0,
            extents: BTreeMap::new(),
            registry: None,
            encrypted: None,
        });
        Ok(())
    }

    /// Export only authoritative mappings and policies. Derived free space
    /// and counters must be rebuilt, not trusted as independent metadata.
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            start: self.start,
            blocks: self.total,
            volumes: self.volumes.iter().map(|(&id, v)| VolumeSnapshot {
                id,
                capacity: v.capacity,
                policy: v.policy,
                extents: v.extents.values().copied().collect(),
                registry: v.registry,
                encrypted: v.encrypted,
            }).collect(),
        }
    }

    /// Reconstruct and validate an image against independently established
    /// physical geometry. No partially restored allocator escapes on error.
    /// The caller must bound and authenticate/checksum any serialized input
    /// before decoding it into a Snapshot.
    pub fn restore(start: u64, blocks: u64, image: &Snapshot) -> Result<Self, Error> {
        if image.start != start || image.blocks != blocks {
            return Err(Error::InvalidSnapshot);
        }
        let mut a = Self::new(start, blocks)?;
        for v in &image.volumes {
            a.create_volume(v.id, v.capacity).map_err(|_| Error::InvalidSnapshot)?;
            for &e in &v.extents {
                a.restore_extent(v.id, e).map_err(|_| Error::InvalidSnapshot)?;
            }
        }
        // Apply all guarantees only after reconstructing the actual usage.
        for v in &image.volumes {
            a.set_policy(v.id, v.policy).map_err(|_| Error::InvalidSnapshot)?;
            if let Some(tag)=v.registry {
                a.mark_registry(v.id,tag).map_err(|_|Error::InvalidSnapshot)?;
            }
            if let Some(tag)=v.encrypted{
                a.mark_encrypted(v.id,tag).map_err(|_|Error::InvalidSnapshot)?;
            }
        }
        Ok(a)
    }

    /// Internal trusted metadata classification. Immutable registries
    /// occupy their entire logical capacity and have no unmet guarantee.
    fn mark_registry(&mut self,id:VolumeId,tag:RegistryTag)->Result<(),Error>{
        if tag.owner==[0;32] || tag.birth==0 ||
            self.volumes.values().any(|v|v.registry.is_some_and(|t|t.birth==tag.birth) || v.encrypted.is_some_and(|t|t.birth==tag.birth)){
            return Err(Error::InvalidPolicy);
        }
        let v=self.volumes.get_mut(&id).ok_or(Error::UnknownVolume)?;
        if v.registry.is_some() || v.encrypted.is_some() || v.used!=v.capacity ||
            v.policy!=(Policy{limit:v.capacity,guarantee:0}){
            return Err(Error::InvalidPolicy);
        }
        v.registry=Some(tag);
        Ok(())
    }

    fn mark_encrypted(&mut self,id:VolumeId,tag:EncryptedTag)->Result<(),Error>{
        if tag.owner==[0;32] || tag.birth==0 || self.volumes.values().any(|v|
            v.registry.is_some_and(|t|t.birth==tag.birth) || v.encrypted.is_some_and(|t|t.birth==tag.birth || t.owner==tag.owner)){
            return Err(Error::InvalidPolicy);
        }
        let v=self.volumes.get_mut(&id).ok_or(Error::UnknownVolume)?;
        if v.registry.is_some() || v.encrypted.is_some() || v.policy.limit!=v.capacity ||
            tag.floor>v.capacity || tag.floor>v.policy.guarantee{
            return Err(Error::InvalidPolicy);
        }
        v.encrypted=Some(tag);Ok(())
    }

    fn remove_registry(&mut self,id:VolumeId)->Result<(),Error>{
        let v=self.volumes.get(&id).ok_or(Error::UnknownVolume)?;
        if v.registry.is_none(){return Err(Error::InvalidPolicy);}
        let v=self.volumes.remove(&id).expect("validated registry");
        for e in v.extents.values(){self.return_run(e.physical,e.blocks);}
        Ok(())
    }

    fn restore_extent(&mut self, id: VolumeId, e: Extent) -> Result<(), Error> {
        self.validate_logical_range(id, e.logical, e.blocks)?;
        let stop = e.physical.checked_add(e.blocks).ok_or(Error::InvalidRange)?;
        let (&run, &len) = self.free.range(..=e.physical).next_back().ok_or(Error::Overlap)?;
        if stop > run + len {
            return Err(Error::Overlap);
        }
        self.claim_run(id, run, len, e);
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

    pub fn usage(&self, id: VolumeId) -> Result<Usage, Error> {
        let v = self.volumes.get(&id).ok_or(Error::UnknownVolume)?;
        Ok(Usage { capacity: v.capacity, used: v.used, policy: v.policy })
    }

    /// The sum of unmet guarantees. Admission maintains this <= free_blocks.
    pub fn reserved_free_blocks(&self) -> u64 {
        self.volumes.values().map(|v| v.policy.guarantee.saturating_sub(v.used)).sum()
    }

    pub fn shared_free_blocks(&self) -> u64 {
        self.free_blocks - self.reserved_free_blocks()
    }

    /// Change a policy atomically. A quota cannot be below current usage,
    /// and a guarantee cannot exceed the quota or available pool headroom.
    pub fn set_policy(&mut self, id: VolumeId, policy: Policy) -> Result<(), Error> {
        let v = self.volumes.get(&id).ok_or(Error::UnknownVolume)?;
        if policy.limit > v.capacity || policy.limit < v.used || policy.guarantee > policy.limit {
            return Err(Error::InvalidPolicy);
        }
        let old = v.policy.guarantee.saturating_sub(v.used);
        let new = policy.guarantee.saturating_sub(v.used);
        let available = self.shared_free_blocks() + old;
        if new > available {
            return Err(Error::ReservedSpace);
        }
        self.volumes.get_mut(&id).expect("validated volume").policy = policy;
        Ok(())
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
        self.validate_logical_range(id, logical, blocks)?;
        let volume = self.volumes.get(&id).ok_or(Error::UnknownVolume)?;
        if blocks > volume.policy.limit - volume.used {
            return Err(Error::QuotaExceeded);
        }
        if blocks > self.free_blocks {
            return Err(Error::NoSpace);
        }
        let own_reserve = volume.policy.guarantee.saturating_sub(volume.used);
        if blocks > self.shared_free_blocks() + own_reserve {
            return Err(Error::ReservedSpace);
        }
        let (run, len, physical) = self.free.iter().find_map(|(&start, &len)| {
            let aligned = start.checked_add(alignment - 1)? & !(alignment - 1);
            let stop = aligned.checked_add(blocks)?;
            (stop <= start + len).then_some((start, len, aligned))
        }).ok_or(Error::NoSpace)?;
        let extent = Extent { logical, physical, blocks };
        self.claim_run(id, run, len, extent);
        Ok(extent)
    }

    fn validate_logical_range(&self, id: VolumeId, logical: u64, blocks: u64) -> Result<(), Error> {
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
        Ok(())
    }

    /// Called only after logical and physical bounds and ownership checks.
    fn claim_run(&mut self, id: VolumeId, run: u64, len: u64, extent: Extent) {
        let Extent { logical, physical, blocks } = extent;
        let stop = physical + blocks;
        self.free.remove(&run);
        if run < physical {
            self.free.insert(run, physical - run);
        }
        if stop < run + len {
            self.free.insert(stop, run + len - stop);
        }
        // The volume was checked above and cannot disappear under &mut self.
        let volume = self.volumes.get_mut(&id).expect("validated volume");
        volume.extents.insert(logical, extent);
        volume.used += blocks;
        self.free_blocks -= blocks;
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
        self.return_run(extent.physical, extent.blocks);
        Ok(extent)
    }

    /// Discard a logical range in this candidate allocator. Holes are a
    /// no-op; retained fragments preserve their original physical mapping.
    /// All range checks precede mutation. This does not authorize physical
    /// reuse until the data session has committed and retired old roots.
    pub fn release_range(&mut self, id: VolumeId, logical: u64, blocks: u64)
        -> Result<u64, Error>
    {
        let end = logical.checked_add(blocks).ok_or(Error::InvalidRange)?;
        let volume = self.volumes.get(&id).ok_or(Error::UnknownVolume)?;
        if blocks == 0 || end > volume.capacity {
            return Err(Error::InvalidRange);
        }
        // Only the predecessor of logical can overlap from the left.
        // Seek directly to it, then visit the affected ordered range;
        // never scan unrelated lower extents for a high-offset CoW.
        let first = volume.extents.range(..logical).next_back()
            .filter(|(_, e)| e.logical + e.blocks > logical)
            .map_or(logical, |(&start, _)| start);
        let mut affected = Vec::new();
        for &e in volume.extents.range(first..end).map(|(_, e)| e) {
            affected.try_reserve(1).map_err(|_| Error::NoSpace)?;
            affected.push(e);
        }
        let mut removed = 0;
        for e in affected {
            let from = logical.max(e.logical);
            let to = end.min(e.logical + e.blocks);
            let count = to - from;
            let v = self.volumes.get_mut(&id).expect("validated volume");
            v.extents.remove(&e.logical);
            if e.logical < from {
                v.extents.insert(e.logical, Extent {
                    logical: e.logical, physical: e.physical, blocks: from - e.logical,
                });
            }
            if to < e.logical + e.blocks {
                v.extents.insert(to, Extent {
                    logical: to, physical: e.physical + (to - e.logical),
                    blocks: e.logical + e.blocks - to,
                });
            }
            v.used -= count;
            self.return_run(e.physical + (from - e.logical), count);
            removed += count;
        }
        Ok(removed)
    }

    fn return_run(&mut self, mut start: u64, mut len: u64) {
        self.free_blocks += len;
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeSet;

    #[test]
    fn release_range_seeks_over_sparse_prefix_and_preserves_boundary_fragments() {
        let mut a=Allocator::new(0,128).unwrap();
        a.create_volume(1,1_000_000).unwrap();
        for n in 0..64{a.allocate(1,n*3,1,1).unwrap();}
        let first=a.allocate(1,900_000,8,1).unwrap();
        let second=a.allocate(1,900_010,8,1).unwrap();
        let before=a.free_blocks();
        assert_eq!(a.release_range(1,899_990,10),Ok(0));
        assert_eq!(a.release_range(1,900_004,8),Ok(6));
        assert_eq!(a.free_blocks(),before+6);
        for n in 0..64{assert_eq!(a.translate(1,n*3),Ok(Some(n)));}
        for n in 0..4{assert_eq!(a.translate(1,900_000+n),Ok(Some(first.physical+n)));}
        for n in 900_004..900_012{assert_eq!(a.translate(1,n),Ok(None));}
        for n in 2..8{assert_eq!(a.translate(1,900_010+n),Ok(Some(second.physical+n)));}
        assert_eq!(a.snapshot(),Allocator::restore(0,128,&a.snapshot()).unwrap().snapshot());
    }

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
    fn reservations_protect_root_under_model_and_log_pressure() {
        let mut a = Allocator::new(0, 100).unwrap();
        for id in 1..=3 {
            a.create_volume(id, 200).unwrap();
        }
        a.set_policy(1, Policy { limit: 100, guarantee: 40 }).unwrap();
        a.set_policy(3, Policy { limit: 20, guarantee: 0 }).unwrap();
        assert_eq!(a.reserved_free_blocks(), 40);
        assert_eq!(a.shared_free_blocks(), 60);
        a.allocate(2, 0, 50, 1).unwrap();
        assert_eq!(a.allocate(3, 0, 11, 1), Err(Error::ReservedSpace));
        a.allocate(3, 0, 10, 1).unwrap();
        assert_eq!(a.shared_free_blocks(), 0);
        a.allocate(1, 0, 40, 1).unwrap();
        assert_eq!(a.free_blocks(), 0);
        assert_eq!(a.reserved_free_blocks(), 0);
        a.release(1, 0).unwrap();
        assert_eq!(a.reserved_free_blocks(), 40);
        assert_eq!(a.allocate(2, 50, 1, 1), Err(Error::ReservedSpace));
        a.release(3, 0).unwrap();
        a.allocate(2, 50, 10, 1).unwrap();
        assert_eq!(a.shared_free_blocks(), 0);
    }

    #[test]
    fn policy_updates_are_atomic_and_quotas_are_enforced() {
        let mut a = Allocator::new(0, 100).unwrap();
        a.create_volume(1, 200).unwrap();
        a.create_volume(2, 200).unwrap();
        a.set_policy(1, Policy { limit: 80, guarantee: 70 }).unwrap();
        let before = a.usage(2).unwrap();
        assert_eq!(a.set_policy(2, Policy { limit: 100, guarantee: 31 }), Err(Error::ReservedSpace));
        assert_eq!(a.usage(2), Ok(before));
        a.set_policy(2, Policy { limit: 20, guarantee: 10 }).unwrap();
        a.allocate(2, 0, 20, 1).unwrap();
        assert_eq!(a.allocate(2, 20, 1, 1), Err(Error::QuotaExceeded));
        let before = a.usage(2).unwrap();
        assert_eq!(a.set_policy(2, Policy { limit: 19, guarantee: 10 }), Err(Error::InvalidPolicy));
        assert_eq!(a.usage(2), Ok(before));
        a.set_policy(1, Policy { limit: 80, guarantee: 50 }).unwrap();
        assert_eq!(a.shared_free_blocks(), 30);
        assert_eq!(a.set_policy(1, Policy { limit: 201, guarantee: 0 }), Err(Error::InvalidPolicy));
    }

    #[test]
    fn guarantee_does_not_promise_contiguous_space() {
        let mut a = Allocator::new(0, 12).unwrap();
        a.create_volume(1, 12).unwrap();
        a.create_volume(2, 12).unwrap();
        for lba in 0..12 {
            a.allocate(2, lba, 1, 1).unwrap();
        }
        for lba in (0..12).step_by(2) {
            a.release(2, lba).unwrap();
        }
        a.set_policy(1, Policy { limit: 12, guarantee: 6 }).unwrap();
        assert_eq!(a.allocate(1, 0, 2, 1), Err(Error::NoSpace));
        for lba in 0..6 {
            a.allocate(1, lba, 1, 1).unwrap();
        }
        assert_eq!(a.free_blocks(), 0);
    }

    #[test]
    fn snapshot_roundtrip_preserves_fragmented_mapping_and_policy() {
        let mut a = Allocator::new(8, 100).unwrap();
        a.create_volume(1, 200).unwrap();
        a.create_volume(2, 200).unwrap();
        a.set_policy(1, Policy { limit: 90, guarantee: 40 }).unwrap();
        a.allocate(1, 40, 10, 16).unwrap();
        a.allocate(2, 0, 30, 1).unwrap();
        a.allocate(1, 0, 8, 1).unwrap();
        let image = a.snapshot();
        let mut b = Allocator::restore(8, 100, &image).unwrap();
        assert_eq!(b.snapshot(), image);
        assert_eq!(b.free_blocks(), a.free_blocks());
        assert_eq!(b.reserved_free_blocks(), a.reserved_free_blocks());
        for id in 1..=2 {
            for lba in 0..200 {
                assert_eq!(a.translate(id, lba), b.translate(id, lba));
            }
        }
        assert_eq!(a.release(1, 40), b.release(1, 40));
        assert_eq!(a.allocate(2, 50, 20, 1), b.allocate(2, 50, 20, 1));
    }

    #[test]
    fn restore_rejects_malformed_ownership_and_geometry() {
        let mut a = Allocator::new(8, 100).unwrap();
        a.create_volume(1, 100).unwrap();
        a.create_volume(2, 100).unwrap();
        a.allocate(1, 0, 10, 1).unwrap();
        a.allocate(2, 0, 10, 1).unwrap();
        let image = a.snapshot();
        assert!(matches!(Allocator::restore(9, 100, &image), Err(Error::InvalidSnapshot)));
        let mut bad = image.clone();
        bad.volumes[1].extents[0].physical = 17;
        assert!(matches!(Allocator::restore(8, 100, &bad), Err(Error::InvalidSnapshot)));
        let mut bad = image.clone();
        bad.volumes[0].extents[0].physical = 7;
        assert!(matches!(Allocator::restore(8, 100, &bad), Err(Error::InvalidSnapshot)));
        let mut bad = image.clone();
        bad.volumes[0].extents[0].logical = u64::MAX;
        assert!(matches!(Allocator::restore(8, 100, &bad), Err(Error::InvalidSnapshot)));
        let mut bad = image.clone();
        let duplicate = bad.volumes[0].extents[0];
        bad.volumes[0].extents.push(duplicate);
        assert!(matches!(Allocator::restore(8, 100, &bad), Err(Error::InvalidSnapshot)));
        let mut bad = image.clone();
        bad.volumes[1].id = 1;
        assert!(matches!(Allocator::restore(8, 100, &bad), Err(Error::InvalidSnapshot)));
        let mut bad = image.clone();
        bad.volumes[0].policy = Policy { limit: 100, guarantee: 100 };
        assert!(matches!(Allocator::restore(8, 100, &bad), Err(Error::InvalidSnapshot)));
        let mut bad = image.clone();
        bad.volumes[0].policy.limit = 9;
        assert!(matches!(Allocator::restore(8, 100, &bad), Err(Error::InvalidSnapshot)));
    }

    #[test]
    fn partial_release_preserves_fragments_and_crosses_holes() {
        let mut a = Allocator::new(8, 40).unwrap();
        a.create_volume(1, 80).unwrap();
        let left = a.allocate(1, 0, 10, 1).unwrap();
        let right = a.allocate(1, 20, 10, 1).unwrap();
        assert_eq!(a.release_range(1, 4, 20), Ok(10));
        assert_eq!(a.used_blocks(1), Ok(10));
        assert_eq!(a.free_blocks(), 30);
        assert_eq!(a.translate(1, 3), Ok(Some(left.physical + 3)));
        assert_eq!(a.translate(1, 4), Ok(None));
        assert_eq!(a.translate(1, 23), Ok(None));
        assert_eq!(a.translate(1, 24), Ok(Some(right.physical + 4)));
        assert_eq!(a.release_range(1, 4, 20), Ok(0));
        let before = a.snapshot();
        assert_eq!(a.release_range(1, 79, 2), Err(Error::InvalidRange));
        assert_eq!(a.release_range(1, 0, 0), Err(Error::InvalidRange));
        assert_eq!(a.snapshot(), before);
        assert_eq!(a.release_range(1, 0, 80), Ok(10));
        assert_eq!(a.allocate(1, 0, 40, 1).unwrap().physical, 8);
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
