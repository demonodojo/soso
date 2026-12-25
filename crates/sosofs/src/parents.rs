//! In-memory reverse index of directory entries (child -> parents).
//!
//! SosoFS v12 has no reverse dirent index on disk, and every namespace check
//! ("is this inode still inside the root?") needs the parents of an inode.
//! Without this index each step of each ancestry walk reads the whole tree.
//!
//! The index is derived state: it is built from the working tree on first
//! use, follows every dirent written or removed through the two tree mutation
//! entry points, and is dropped whenever it might not match the tree. It never
//! grants anything by itself; a missing index only means scanning again.

use crate::fs::{FsError, Sosofs};
use crate::layout::{DirentItem, ITEM_PAYLOAD, Key, KIND_DIRENT};
use alloc::vec::Vec;
use block_dev::BlockDevice;
use zerocopy::FromBytes;

/// More entries than this are refused, as the bounded scans did.
const MAX_ENTRIES: usize = 1 << 20;

#[derive(Default)]
pub(crate) struct ParentIndex {
    /// Sorted (child, parent) pairs. Two names of one inode in the same
    /// directory are two equal pairs. `None` until the first use.
    pairs: Option<Vec<(u64, u64)>>,
    /// Changed since the last commit, so a rollback invalidates it.
    touched: bool,
}

fn child_of(payload: &[u8; ITEM_PAYLOAD]) -> Option<u64> {
    DirentItem::read_from_prefix(payload).ok().map(|(entry, _)| entry.child.get())
}

impl ParentIndex {
    pub(crate) fn discard(&mut self) { *self = Self::default(); }
    pub(crate) fn committed(&mut self) { self.touched = false; }
    pub(crate) fn rolled_back(&mut self) { if self.touched { self.discard(); } }
    pub(crate) fn active(&self) -> bool { self.pairs.is_some() }

    /// Follow one successful change of the dirent `key`.
    pub(crate) fn replace(&mut self, parent: u64, old: Option<&[u8; ITEM_PAYLOAD]>,
        new: Option<&[u8; ITEM_PAYLOAD]>) {
        let Some(pairs) = self.pairs.as_mut() else { return };
        self.touched = true;
        let mut valid = true;
        if let Some(old) = old {
            match child_of(old).map(|child| pairs.binary_search(&(child, parent))) {
                Some(Ok(at)) => { pairs.remove(at); }
                _ => valid = false,
            }
        }
        if let Some(new) = new {
            match child_of(new) {
                Some(child) if pairs.len() < MAX_ENTRIES && pairs.try_reserve(1).is_ok() => {
                    let at = pairs.partition_point(|pair| *pair < (child, parent));
                    pairs.insert(at, (child, parent));
                }
                _ => valid = false,
            }
        }
        if !valid { self.discard(); }
    }
}

impl<D: BlockDevice> Sosofs<D> {
    /// Every directory holding a name of `child`, once per name. An entry
    /// that cannot be decoded makes the whole answer an error, never a
    /// shorter list.
    pub(crate) fn parents_of(&mut self, child: u64) -> Result<Vec<u64>, FsError> {
        if !self.parents.active() {
            let mut pairs: Vec<(u64, u64)> = Vec::new();
            let mut error = None;
            self.find_first_keyed(Key::MIN, Key::MAX, &mut |key, payload| {
                if key.kind != KIND_DIRENT { return false; }
                match child_of(payload) {
                    None => error = Some(FsError::Corrupt),
                    Some(_) if pairs.len() >= MAX_ENTRIES || pairs.try_reserve(1).is_err() =>
                        error = Some(FsError::NoSpace),
                    Some(child) => pairs.push((child, key.inode)),
                }
                error.is_some()
            })?;
            if let Some(error) = error { return Err(error); }
            pairs.sort_unstable();
            // Built from the working tree: after a rollback it is only valid
            // if nothing had been staged yet.
            self.parents = ParentIndex { pairs: Some(pairs), touched: self.dirty };
        }
        #[cfg(all(test, debug_assertions))]
        self.assert_index_matches_tree();
        let pairs = self.parents.pairs.as_deref().unwrap_or(&[]);
        let from = pairs.partition_point(|pair| pair.0 < child);
        let count = pairs[from..].partition_point(|pair| pair.0 == child);
        let mut out = Vec::new();
        out.try_reserve_exact(count).map_err(|_| FsError::NoSpace)?;
        out.extend(pairs[from..from + count].iter().map(|pair| pair.1));
        Ok(out)
    }

    /// The payload a dirent mutation is about to replace, if it matters.
    pub(crate) fn indexed_dirent(&mut self, key: Key) -> Result<Option<[u8; ITEM_PAYLOAD]>, FsError> {
        if key.kind != KIND_DIRENT || !self.parents.active() { return Ok(None); }
        Ok(self.find_first(key, key, &mut |_| true)?.map(|(_, payload)| payload))
    }

    /// Every debug test that asks for parents also proves that following the
    /// mutations gives the same index as reading the tree again.
    #[cfg(all(test, debug_assertions))]
    fn assert_index_matches_tree(&mut self) {
        let mut pairs = Vec::new();
        self.find_first_keyed(Key::MIN, Key::MAX, &mut |key, payload| {
            if key.kind == KIND_DIRENT { pairs.push((child_of(payload).unwrap(), key.inode)); }
            false
        }).unwrap();
        pairs.sort_unstable();
        assert_eq!(self.parents.pairs.as_deref(), Some(&pairs[..]));
    }
}
