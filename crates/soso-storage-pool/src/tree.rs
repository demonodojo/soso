//! The copy-on-write tree with everything the pool knows. A node that the last
//! commit can reach is never written again: a change copies it, and those above
//! it, to free nodes, and the commit switches the root.
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use block_dev::{BlockDevice, BLOCK_SIZE};

use crate::{crc32c, u64_at, Error};

type Result<T> = core::result::Result<T, Error>;

/// Kind of entry, and what each needs to be found in order.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Key(pub u64, pub u64, pub u64);
pub(crate) type Value = [u64; 2];

const HEADER: usize = 32;
const ENTRY: usize = 40;
/// Small in the unit tests, so that a small pool has a deep tree.
pub(crate) const MAX_KEYS: usize = if cfg!(test) { 8 } else { (BLOCK_SIZE - HEADER) / ENTRY };
const CACHED: usize = 1024;
const MAGIC: &[u8; 4] = b"SPTN";

#[derive(Clone)]
pub(crate) struct Node { pub level: u8, pub entries: Vec<(Key, Value)> }

impl Node {
    fn child(&self, i: usize) -> Link { Link { block: self.entries[i].1[0], generation: self.entries[i].1[1] } }
    /// Position of the child that covers `key`.
    fn covering(&self, key: Key) -> usize { self.entries.partition_point(|e| e.0 <= key).saturating_sub(1) }

    pub fn encode(&self, block: u64, generation: u64) -> Box<[u8; BLOCK_SIZE]> {
        let mut b = Box::new([0; BLOCK_SIZE]);
        b[4..8].copy_from_slice(MAGIC);
        b[8..16].copy_from_slice(&block.to_le_bytes());
        b[16..24].copy_from_slice(&generation.to_le_bytes());
        b[24] = self.level;
        b[26..28].copy_from_slice(&(self.entries.len() as u16).to_le_bytes());
        for (i, (k, v)) in self.entries.iter().enumerate() {
            for (j, word) in [k.0, k.1, k.2, v[0], v[1]].into_iter().enumerate() {
                let at = HEADER + i * ENTRY + j * 8;
                b[at..at + 8].copy_from_slice(&word.to_le_bytes());
            }
        }
        let crc = crc32c(&b[4..]);
        b[..4].copy_from_slice(&crc.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8; BLOCK_SIZE], link: Link) -> Result<Self> {
        let count = u16::from_le_bytes([b[26], b[27]]) as usize;
        if b[..4] != crc32c(&b[4..]).to_le_bytes() || &b[4..8] != MAGIC || u64_at(b, 8) != link.block
            || u64_at(b, 16) != link.generation || count > MAX_KEYS { return Err(Error::Corrupt); }
        let entries: Vec<_> = (0..count).map(|i| {
            let word = |j: usize| u64_at(b, HEADER + i * ENTRY + j * 8);
            (Key(word(0), word(1), word(2)), [word(3), word(4)])
        }).collect();
        if entries.windows(2).any(|w| w[0].0 >= w[1].0) || b[24] > 0 && count == 0 { return Err(Error::Corrupt); }
        Ok(Self { level: b[24], entries })
    }
}

/// Where a node is and which commit wrote it, so that a stale one is noticed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Link { pub block: u64, pub generation: u64 }

pub(crate) struct Tree {
    pub root: Link,
    /// Not written yet, by the block where they will be.
    pub dirty: BTreeMap<u64, Node>,
    cache: BTreeMap<u64, Node>,
    /// Free nodes at hand: the caller keeps enough for any single change.
    pub spare: BTreeSet<u64>,
    /// Taken since the last commit and not recorded as in use yet.
    pub taken: BTreeSet<u64>,
    /// Given up, to be recorded as free; and all of those, which cannot be
    /// written to until the next commit is over.
    pub dead: BTreeSet<u64>,
    pub held: BTreeSet<u64>,
}

impl Tree {
    pub fn new(root: Link) -> Self {
        Self { root, dirty: BTreeMap::new(), cache: BTreeMap::new(), spare: BTreeSet::new(),
            taken: BTreeSet::new(), dead: BTreeSet::new(), held: BTreeSet::new() }
    }

    pub fn taken_or_dead_is_empty(&self) -> bool { self.taken.is_empty() && self.dead.is_empty() }

    pub fn take(&mut self) -> Result<u64> {
        let block = self.spare.pop_first().ok_or(Error::NoSpace)?;
        self.taken.insert(block);
        Ok(block)
    }

    fn give_up(&mut self, block: u64) {
        self.dirty.remove(&block);
        self.cache.remove(&block);
        if self.taken.remove(&block) {
            self.spare.insert(block);
        } else {
            self.dead.insert(block);
            self.held.insert(block);
        }
    }

    fn load<D: BlockDevice>(&mut self, dev: &mut D, link: Link) -> Result<&Node> {
        if !self.dirty.contains_key(&link.block) && !self.cache.contains_key(&link.block) {
            let mut b = Box::new([0; BLOCK_SIZE]);
            dev.read_block(link.block, &mut b).map_err(|_| Error::Io)?;
            let node = Node::decode(&b, link)?;
            if self.cache.len() >= CACHED { self.cache.clear(); }
            self.cache.insert(link.block, node);
        }
        self.dirty.get(&link.block).or_else(|| self.cache.get(&link.block)).ok_or(Error::Corrupt)
    }

    /// A copy of the node that can be changed.
    fn own<D: BlockDevice>(&mut self, dev: &mut D, link: Link) -> Result<u64> {
        if self.dirty.contains_key(&link.block) { return Ok(link.block); }
        let node = self.load(dev, link)?.clone();
        let block = self.take()?;
        self.give_up(link.block);
        self.dirty.insert(block, node);
        Ok(block)
    }

    fn owned(&mut self, block: u64) -> Result<&mut Node> { self.dirty.get_mut(&block).ok_or(Error::Corrupt) }

    /// First entry at `key` or after it.
    pub fn next<D: BlockDevice>(&mut self, dev: &mut D, key: Key) -> Result<Option<(Key, Value)>> {
        // Children to the right of the path, nearest last.
        let mut later = Vec::new();
        let mut link = self.root;
        loop {
            let node = self.load(dev, link)?;
            if node.level == 0 {
                let found = node.entries.get(node.entries.partition_point(|e| e.0 < key)).copied();
                if found.is_some() { return Ok(found); }
                match later.pop() { Some(l) => link = l, None => return Ok(None) }
            } else {
                let i = node.covering(key);
                if i + 1 < node.entries.len() { later.push(node.child(i + 1)); }
                link = node.child(i);
            }
        }
    }

    /// Last entry at `key` or before it.
    pub fn prev<D: BlockDevice>(&mut self, dev: &mut D, key: Key) -> Result<Option<(Key, Value)>> {
        let mut earlier = Vec::new();
        let mut link = self.root;
        loop {
            let node = self.load(dev, link)?;
            if node.level == 0 {
                let i = node.entries.partition_point(|e| e.0 <= key);
                if i > 0 { return Ok(Some(node.entries[i - 1])); }
                match earlier.pop() { Some(l) => link = l, None => return Ok(None) }
            } else {
                let i = node.covering(key);
                if i > 0 { earlier.push(node.child(i - 1)); }
                link = node.child(i);
            }
        }
    }

    pub fn get<D: BlockDevice>(&mut self, dev: &mut D, key: Key) -> Result<Option<Value>> {
        Ok(self.next(dev, key)?.filter(|e| e.0 == key).map(|e| e.1))
    }

    pub fn insert<D: BlockDevice>(&mut self, dev: &mut D, key: Key, value: Value) -> Result<()> {
        let (block, split) = self.insert_at(dev, self.root, key, value)?;
        self.root = Link { block, generation: 0 };
        let Some((right_key, right)) = split else { return Ok(()); };
        let node = self.owned(block)?;
        let (level, left_key) = (node.level + 1, node.entries[0].0);
        let top = self.take()?;
        self.dirty.insert(top, Node { level, entries: Vec::from([(left_key, [block, 0]), (right_key, [right, 0])]) });
        self.root.block = top;
        Ok(())
    }

    fn insert_at<D: BlockDevice>(&mut self, dev: &mut D, link: Link, key: Key, value: Value)
        -> Result<(u64, Option<(Key, u64)>)> {
        let block = self.own(dev, link)?;
        let node = self.owned(block)?;
        if node.level == 0 {
            let i = node.entries.partition_point(|e| e.0 < key);
            match node.entries.get_mut(i) {
                Some(e) if e.0 == key => e.1 = value,
                _ => node.entries.insert(i, (key, value)),
            }
        } else {
            let i = node.covering(key);
            let child = node.child(i);
            let (child, split) = self.insert_at(dev, child, key, value)?;
            let node = self.owned(block)?;
            node.entries[i].0 = node.entries[i].0.min(key);
            node.entries[i].1 = [child, 0];
            if let Some((k, right)) = split { node.entries.insert(i + 1, (k, [right, 0])); }
        }
        let node = self.owned(block)?;
        if node.entries.len() <= MAX_KEYS { return Ok((block, None)); }
        // Entries usually arrive in order: leave the left one nearly full.
        let level = node.level;
        let entries = node.entries.split_off(node.entries.len() * 3 / 4);
        let (first, right) = (entries[0].0, self.take()?);
        self.dirty.insert(right, Node { level, entries });
        Ok((block, Some((first, right))))
    }

    pub fn remove<D: BlockDevice>(&mut self, dev: &mut D, key: Key) -> Result<()> {
        if self.get(dev, key)?.is_none() { return Err(Error::Corrupt); }
        let block = self.remove_at(dev, self.root, key)?;
        self.root = Link { block, generation: 0 };
        loop {
            let node = self.load(dev, self.root)?;
            if node.level == 0 || node.entries.len() > 1 { return Ok(()); }
            let only = node.child(0);
            let old = self.root.block;
            self.give_up(old);
            self.root = only;
        }
    }

    fn remove_at<D: BlockDevice>(&mut self, dev: &mut D, link: Link, key: Key) -> Result<u64> {
        let block = self.own(dev, link)?;
        let node = self.owned(block)?;
        if node.level == 0 {
            node.entries.retain(|e| e.0 != key);
            return Ok(block);
        }
        let i = node.covering(key);
        let child = node.child(i);
        let child = self.remove_at(dev, child, key)?;
        let node = self.owned(block)?;
        node.entries[i].1 = [child, 0];
        let siblings = node.entries.len();
        let left = self.owned(child)?.entries.len();
        if left == 0 {
            // An empty internal node must not exist; the caller drops ours too.
            self.owned(block)?.entries.remove(i);
            self.give_up(child);
        } else if left <= MAX_KEYS / 4 && siblings > 1 {
            let (a, b) = if i + 1 < siblings { (i, i + 1) } else { (i - 1, i) };
            let node = self.owned(block)?;
            let (into, from) = (node.child(a), node.child(b));
            if self.load(dev, into)?.entries.len() + self.load(dev, from)?.entries.len() <= MAX_KEYS * 3 / 4 {
                let into = self.own(dev, into)?;
                let moved = self.load(dev, from)?.entries.clone();
                self.owned(into)?.entries.extend(moved);
                self.give_up(from.block);
                let node = self.owned(block)?;
                node.entries[a].1 = [into, 0];
                node.entries.remove(b);
            }
        }
        Ok(block)
    }

    /// Write what changed. The nodes stay at hand for reading.
    pub fn write<D: BlockDevice>(&mut self, dev: &mut D, generation: u64) -> Result<()> {
        let mut dirty = core::mem::take(&mut self.dirty);
        let blocks: BTreeSet<u64> = dirty.keys().copied().collect();
        for (&block, node) in &mut dirty {
            if node.level > 0 {
                for e in &mut node.entries { if blocks.contains(&e.1[0]) { e.1[1] = generation; } }
            }
            dev.write_block(block, &node.encode(block, generation)).map_err(|_| Error::Io)?;
        }
        if blocks.contains(&self.root.block) { self.root.generation = generation; }
        if self.cache.len() + dirty.len() > CACHED { self.cache.clear(); }
        self.cache.append(&mut dirty);
        Ok(())
    }

    pub fn node<D: BlockDevice>(&mut self, dev: &mut D, link: Link) -> Result<Node> { self.load(dev, link).cloned() }
}
