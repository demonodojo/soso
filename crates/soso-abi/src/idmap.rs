//! Pure rootless identity translation. A trusted account allocator must
//! supply the caller identity and exclusively owned subordinate extent.
//! This is not a syscall or an authority to launch a container.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootlessIdMap {
    owner: u32,
    start: u32,
    count: u32,
}

impl RootlessIdMap {
    /// Map guest zero to the nonzero account identity, and guest 1..=count
    /// into a contiguous subordinate extent. Reserve u32::MAX as invalid.
    /// The caller must independently verify ownership and non-overlap
    /// between accounts. Reject an extent containing the owner.
    pub fn from_owned_extent(owner: u32, start: u32, count: u32) -> Option<Self> {
        if owner == 0 || owner == u32::MAX || start == 0 || count == 0 {
            return None;
        }
        let end = start.checked_add(count)?;
        if (start..end).contains(&owner) { return None; }
        Some(Self { owner, start, count })
    }

    pub fn to_host(self, guest: u32) -> Option<u32> {
        if guest == 0 { return Some(self.owner); }
        if guest > self.count { return None; }
        self.start.checked_add(guest - 1)
    }

    pub fn to_guest(self, host: u32) -> Option<u32> {
        if host == self.owner { return Some(0); }
        let offset = host.checked_sub(self.start)?;
        if offset >= self.count { return None; }
        offset.checked_add(1)
    }

    /// Check disjointness for two maps of the same kind (UID or GID).
    /// Allocation and its lifetime must be serialized by the future registry.
    pub fn overlaps(self, other: Self) -> bool {
        self.to_guest(other.owner).is_some()
            || other.to_guest(self.owner).is_some()
            || (self.start < other.start + other.count
                && other.start < self.start + self.count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn translation_and_boundaries() {
        let map = RootlessIdMap::from_owned_extent(1000, 100000, 65535).unwrap();
        for (guest, host) in [(0, 1000), (1, 100000), (65535, 165534)] {
            assert_eq!(map.to_host(guest), Some(host));
            assert_eq!(map.to_guest(host), Some(guest));
        }
        assert_eq!(map.to_host(65536), None);
        for id in [0, 999, 99999, 165535, u32::MAX] {
            assert_eq!(map.to_guest(id), None);
        }
    }

    #[test]
    fn invalid_allocations() {
        for (owner, start, count) in [(0, 100000, 1), (u32::MAX, 1, 1),
            (1000, 0, 1), (1000, 1000, 1), (1000, 999, 2),
            (1000, 100000, 0), (1000, u32::MAX, 1), (1000, u32::MAX - 1, 2)] {
            assert!(RootlessIdMap::from_owned_extent(owner, start, count).is_none());
        }
        let edge = RootlessIdMap::from_owned_extent(1000, u32::MAX - 1, 1).unwrap();
        assert_eq!(edge.to_host(1), Some(u32::MAX - 1));
        assert_eq!(edge.to_guest(u32::MAX), None);
    }

    #[test]
    fn overlapping_accounts() {
        let a = RootlessIdMap::from_owned_extent(1000, 100000, 100).unwrap();
        for (owner, start, count) in [(1000, 200000, 100), (1001, 100099, 100),
            (100050, 200000, 100), (1001, 999, 2)] {
            let b = RootlessIdMap::from_owned_extent(owner, start, count).unwrap();
            assert!(a.overlaps(b) && b.overlaps(a));
        }
        let b = RootlessIdMap::from_owned_extent(1001, 100100, 100).unwrap();
        assert!(!a.overlaps(b) && !b.overlaps(a));
    }
}
