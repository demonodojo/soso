use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};

use crate::tree::{Key, Link, Node, Tree, MAX_KEYS};
use crate::{crc32c, u64_at, Error, Policy, VolumeId, UNIT_BLOCKS};

type Result<T> = core::result::Result<T, Error>;

const MAGIC: &[u8; 8] = b"SOSOPOOL";
const VERSION: u64 = 2;
/// Two alternating superblocks, each with a second copy.
const SLOTS: u64 = 2;

// Entries of the tree.
/// `(VOLUME, id, 0)` → capacity in blocks, units used;
/// `(VOLUME, id, 1)` → limit and guarantee in units.
pub(crate) const VOLUME: u64 = 1;
/// `(MAP, volume, first unit)` → first physical unit, count.
pub(crate) const MAP: u64 = 2;
/// `(FREE, 0, first unit)` → count.
pub(crate) const FREE: u64 = 3;
/// `(META, 0, unit)` → which of its blocks hold a node.
pub(crate) const META: u64 = 4;

/// Free nodes to have before any single change of the tree: some paths long.
const SPARE: usize = 96;
/// Commit without being asked beyond this many pending changes, so that the
/// memory in use does not depend on how much is written between two flushes.
const PENDING: usize = 2048;

fn io(_: BlockError) -> Error { Error::Io }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Usage { pub capacity: u64, pub used: u64, pub policy: Policy }

/// In blocks. `available` is what a volume without a guarantee could take.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Space { pub total: u64, pub free: u64, pub available: u64, pub metadata: u64 }

#[derive(Clone, Copy)]
pub(crate) struct Super {
    pub generation: u64,
    pub units: u64,
    pub root: Link,
    pub free: u64,
    pub meta: u64,
    /// Units that guarantees still have to hand out.
    pub promised: u64,
}

impl Super {
    fn encode(&self) -> Box<Block> {
        let mut b = Box::new([0; BLOCK_SIZE]);
        b[..8].copy_from_slice(MAGIC);
        for (i, v) in [VERSION, UNIT_BLOCKS, self.generation, self.units, self.root.block, self.root.generation,
            self.free, self.meta, self.promised].into_iter().enumerate() {
            b[16 + i * 8..24 + i * 8].copy_from_slice(&v.to_le_bytes());
        }
        let crc = crc32c(&b[16..]);
        b[8..12].copy_from_slice(&crc.to_le_bytes());
        b
    }

    fn decode(b: &Block, blocks: u64) -> Option<Self> {
        if &b[..8] != MAGIC || b[8..12] != crc32c(&b[16..]).to_le_bytes() { return None; }
        let word = |i: usize| u64_at(b, 16 + i * 8);
        let s = Self { generation: word(2), units: word(3), root: Link { block: word(4), generation: word(5) },
            free: word(6), meta: word(7), promised: word(8) };
        (word(0) == VERSION && word(1) == UNIT_BLOCKS && s.units <= blocks / UNIT_BLOCKS
            && s.root.block >= UNIT_BLOCKS && s.root.block < s.units * UNIT_BLOCKS && s.free < s.units).then_some(s)
    }
}

#[derive(Clone, Copy)]
struct Volume { capacity: u64, used: u64, limit: u64, guarantee: u64, changed: bool }
impl Volume {
    fn promised(&self) -> u64 { self.guarantee.saturating_sub(self.used) }
}

/// The only owner of its device.
pub struct Pool<D: BlockDevice> {
    pub(crate) dev: D,
    pub(crate) sb: Super,
    pub(crate) tree: Tree,
    volumes: BTreeMap<VolumeId, Volume>,
    /// Units given to a volume since the last commit, and which of their
    /// blocks have been written. The others read as zero and are zeroed then.
    fresh: BTreeMap<u64, u16>,
    /// Units given up since the last commit, which still needs them.
    held: BTreeMap<u64, u64>,
    /// Extent of the last access: (volume, first unit, physical, count).
    last: Option<(VolumeId, u64, u64, u64)>,
    hint: u64,
    /// Where to look for more free nodes, and whether there is no use in it
    /// until the next commit.
    search: u64,
    searched: bool,
    changed: bool,
    poisoned: bool,
}

impl<D: BlockDevice> Pool<D> {
    /// A new pool on the whole device, whose contents are lost.
    pub fn format(mut dev: D) -> Result<Self> {
        let units = dev.block_count() / UNIT_BLOCKS;
        let meta = (SPARE as u64 * 2).div_ceil(UNIT_BLOCKS);
        if units < 1 + 2 * meta { return Err(Error::TooSmall); }
        // Nothing of a previous pool may look newer than this one.
        for slot in 0..2 * SLOTS { dev.write_block(slot, &[0; BLOCK_SIZE]).map_err(io)?; }
        dev.flush().map_err(io)?;
        let mut tree = Tree::new(Link { block: 0, generation: 0 });
        tree.spare.extend(UNIT_BLOCKS..(1 + meta) * UNIT_BLOCKS);
        tree.root.block = tree.take()?;
        tree.dirty.insert(tree.root.block, Node { level: 0, entries: Vec::new() });
        for unit in 1..=meta { tree.insert(&mut dev, Key(META, 0, unit), [0, 0])?; }
        let free = units - 1 - meta;
        tree.insert(&mut dev, Key(FREE, 0, 1 + meta), [free, 0])?;
        let sb = Super { generation: 0, units, root: tree.root, free, meta, promised: 0 };
        let mut pool = Self::with(dev, sb, tree);
        pool.changed = true;
        pool.commit()?;
        Ok(pool)
    }

    pub fn open(mut dev: D) -> Result<Self> {
        let blocks = dev.block_count();
        let mut best: Option<Super> = None;
        for slot in 0..2 * SLOTS {
            let mut b = Box::new([0; BLOCK_SIZE]);
            dev.read_block(slot, &mut b).map_err(io)?;
            if let Some(sb) = Super::decode(&b, blocks) {
                if best.is_none_or(|s| sb.generation > s.generation) { best = Some(sb); }
            }
        }
        let sb = best.ok_or(Error::NoPool)?;
        let mut pool = Self::with(dev, sb, Tree::new(sb.root));
        pool.tree.node(&mut pool.dev, sb.root)?;
        Ok(pool)
    }

    fn with(dev: D, sb: Super, tree: Tree) -> Self {
        Self { dev, sb, tree, volumes: BTreeMap::new(), fresh: BTreeMap::new(), held: BTreeMap::new(),
            last: None, hint: 0, search: 0, searched: false, changed: false, poisoned: false }
    }

    pub fn into_device(self) -> D { self.dev }
    pub fn device(&self) -> &D { &self.dev }
    pub fn generation(&self) -> u64 { self.sb.generation }

    /// Whatever fails in the middle of a change leaves it half done in memory;
    /// the disk still has the last commit.
    fn guarded<T>(&mut self, run: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.poisoned { return Err(Error::Poisoned); }
        self.poisoned = true;
        let result = run(self);
        self.poisoned = matches!(result, Err(Error::Io | Error::Corrupt));
        result
    }

    // ---- space ----

    /// Kept for the tree, which must be able to grow even when full: it is
    /// what giving space back needs.
    fn kept_back(&self) -> u64 {
        let most = 16 + self.sb.units / if cfg!(test) { 16 } else { 256 };
        most.saturating_sub(self.sb.meta).max(8)
    }

    pub fn space(&self) -> Space {
        let held: u64 = self.held.values().sum();
        let free = self.sb.free + held;
        Space { total: self.sb.units * UNIT_BLOCKS, free: free * UNIT_BLOCKS, metadata: self.sb.meta * UNIT_BLOCKS,
            available: free.saturating_sub(self.sb.promised + self.kept_back()) * UNIT_BLOCKS }
    }

    /// Before each change: enough free nodes for the longest it could need.
    fn prepare(&mut self) -> Result<()> {
        if self.tree.spare.len() >= SPARE { return Ok(()); }
        while !self.searched && self.tree.spare.len() < 2 * SPARE {
            let Some((Key(META, _, unit), [mask, _])) = self.tree.next(&mut self.dev, Key(META, 0, self.search))? else {
                self.searched = true;
                break;
            };
            for bit in (0..UNIT_BLOCKS).filter(|bit| mask & 1 << bit == 0) {
                let block = unit * UNIT_BLOCKS + bit;
                // In use since the last commit, whether or not its mask says so yet.
                if !self.tree.dirty.contains_key(&block) && !self.tree.held.contains(&block) { self.tree.spare.insert(block); }
            }
            self.search = unit + 1;
        }
        while self.tree.spare.len() < SPARE {
            let unit = self.take_unit(None)?;
            self.tree.insert(&mut self.dev, Key(META, 0, unit), [0, 0])?;
            self.sb.meta += 1;
            self.tree.spare.extend(unit * UNIT_BLOCKS..(unit + 1) * UNIT_BLOCKS);
        }
        Ok(())
    }

    /// A free unit, `wanted` if possible. The caller has prepared the tree.
    fn take_unit(&mut self, wanted: Option<u64>) -> Result<u64> {
        let mut found = None;
        if let Some(unit) = wanted {
            if let Some((Key(FREE, _, start), [count, _])) = self.tree.prev(&mut self.dev, Key(FREE, 0, unit))? {
                if unit < start + count && self.held_until(unit).is_none() { found = Some((start, count, unit)); }
            }
        }
        for from in [self.hint, 0] {
            let mut from = from;
            while found.is_none() {
                let Some((Key(FREE, _, start), [count, _])) = self.tree.next(&mut self.dev, Key(FREE, 0, from))? else { break; };
                // While committing, what was just given up is already listed.
                let mut unit = start;
                while let Some(end) = self.held_until(unit) { unit = end; }
                if unit < start + count { found = Some((start, count, unit)); }
                from = start + count;
            }
        }
        let (start, count, unit) = found.ok_or(Error::NoSpace)?;
        let (before, after) = (unit - start, start + count - unit - 1);
        // Insert first: the tree never shrinks and grows for the same change.
        if after > 0 { self.tree.insert(&mut self.dev, Key(FREE, 0, unit + 1), [after, 0])?; }
        if before > 0 { self.tree.insert(&mut self.dev, Key(FREE, 0, start), [before, 0])?; }
        else { self.tree.remove(&mut self.dev, Key(FREE, 0, start))?; }
        self.sb.free -= 1;
        self.hint = unit + 1;
        self.changed = true;
        Ok(unit)
    }

    /// If the unit is held, the first one after it that is not.
    fn held_until(&self, unit: u64) -> Option<u64> {
        self.held.range(..=unit).next_back().map(|(&s, &n)| s + n).filter(|&end| unit < end)
    }

    fn hold(&mut self, mut start: u64, mut count: u64) {
        if let Some((s, n)) = self.held.range(..start).next_back().map(|(&s, &n)| (s, n)).filter(|&(s, n)| s + n == start) {
            self.held.remove(&s);
            (start, count) = (s, count + n);
        }
        if let Some(n) = self.held.remove(&(start + count)) { count += n; }
        self.held.insert(start, count);
        self.changed = true;
    }

    fn list_free(&mut self, mut start: u64, mut count: u64) -> Result<()> {
        self.prepare()?;
        self.sb.free += count;
        if let Some((Key(FREE, _, s), [n, _])) = self.tree.prev(&mut self.dev, Key(FREE, 0, start))? {
            if s + n == start { (start, count) = (s, count + n); }
        }
        if let Some([n, _]) = self.tree.get(&mut self.dev, Key(FREE, 0, start + count))? {
            self.tree.remove(&mut self.dev, Key(FREE, 0, start + count))?;
            count += n;
        }
        // No `prepare` in between: it could take a unit from this same run.
        self.tree.insert(&mut self.dev, Key(FREE, 0, start), [count, 0])
    }

    // ---- volumes ----

    fn volume_at(&mut self, id: VolumeId) -> Result<Volume> {
        if let Some(v) = self.volumes.get(&id) { return Ok(*v); }
        let [capacity, used] = self.tree.get(&mut self.dev, Key(VOLUME, id, 0))?.ok_or(Error::UnknownVolume)?;
        let [limit, guarantee] = self.tree.get(&mut self.dev, Key(VOLUME, id, 1))?.ok_or(Error::Corrupt)?;
        let v = Volume { capacity, used, limit, guarantee, changed: false };
        self.volumes.insert(id, v);
        Ok(v)
    }

    fn set_volume(&mut self, id: VolumeId, v: Volume) {
        let before = self.volumes.get(&id).map_or(0, Volume::promised);
        self.sb.promised = self.sb.promised - before + v.promised();
        self.volumes.insert(id, Volume { changed: true, ..v });
        self.changed = true;
    }

    /// A volume of `capacity` blocks, all zero and taking no space yet. The
    /// sum of capacities may exceed the disk; guarantees may not.
    pub fn create_volume(&mut self, id: VolumeId, capacity: u64) -> Result<()> {
        self.guarded(|p| {
            match p.volume_at(id) { Err(Error::UnknownVolume) => {} Ok(_) => return Err(Error::VolumeExists), Err(e) => return Err(e) }
            if capacity == 0 { return Err(Error::OutOfRange); }
            let limit = capacity.div_ceil(UNIT_BLOCKS);
            p.set_volume(id, Volume { capacity, used: 0, limit, guarantee: 0, changed: true });
            Ok(())
        })
    }

    /// Enlarge a volume; its filesystem has to be told.
    pub fn grow_volume(&mut self, id: VolumeId, capacity: u64) -> Result<()> {
        self.guarded(|p| {
            let v = p.volume_at(id)?;
            if capacity < v.capacity { return Err(Error::OutOfRange); }
            let limit = if v.limit == v.capacity.div_ceil(UNIT_BLOCKS) { capacity.div_ceil(UNIT_BLOCKS) } else { v.limit };
            p.set_volume(id, Volume { capacity, limit, ..v });
            Ok(())
        })
    }

    pub fn set_policy(&mut self, id: VolumeId, policy: Policy) -> Result<()> {
        self.guarded(|p| {
            let v = p.volume_at(id)?;
            let new = Volume { limit: policy.limit / UNIT_BLOCKS, guarantee: policy.guarantee.div_ceil(UNIT_BLOCKS), ..v };
            if new.limit < v.used || new.guarantee > new.limit { return Err(Error::Quota); }
            if p.sb.promised - v.promised() + new.promised() + p.kept_back() > p.sb.free { return Err(Error::NoSpace); }
            p.set_volume(id, new);
            Ok(())
        })
    }

    pub fn usage(&mut self, id: VolumeId) -> Result<Usage> {
        self.guarded(|p| p.volume_at(id)).map(|v| Usage { capacity: v.capacity, used: v.used * UNIT_BLOCKS,
            policy: Policy { limit: v.limit * UNIT_BLOCKS, guarantee: v.guarantee * UNIT_BLOCKS } })
    }

    /// The volume as a disk. Several can be used in turns, not at once.
    pub fn volume(&mut self, id: VolumeId) -> Result<VolumeDevice<'_, D>> {
        let capacity = self.usage(id)?.capacity;
        Ok(VolumeDevice { pool: self, id, capacity })
    }

    // ---- mapping ----

    /// Physical unit of a logical one, and how many follow it contiguously.
    fn find(&mut self, id: VolumeId, unit: u64) -> Result<Option<(u64, u64)>> {
        let hit = |(v, first, physical, count): (u64, u64, u64, u64)|
            (v == id && unit >= first && unit - first < count).then(|| (physical + (unit - first), count - (unit - first)));
        if let Some(found) = self.last.and_then(hit) { return Ok(Some(found)); }
        let Some((Key(MAP, v, first), [physical, count])) = self.tree.prev(&mut self.dev, Key(MAP, id, unit))? else { return Ok(None); };
        let extent = (v, first, physical, count);
        let found = hit(extent);
        if found.is_some() { self.last = Some(extent); }
        Ok(found)
    }

    fn map(&mut self, id: VolumeId, unit: u64) -> Result<u64> {
        let v = self.volume_at(id)?;
        if v.used >= v.limit { return Err(Error::Quota); }
        let spoken_for = if v.promised() > 0 { 0 } else { self.sb.promised };
        if self.sb.free <= spoken_for + self.kept_back() { return Err(Error::NoSpace); }
        self.prepare()?;
        let before = self.tree.prev(&mut self.dev, Key(MAP, id, unit))?
            .filter(|&(k, [_, n])| k.0 == MAP && k.1 == id && k.2 + n == unit);
        let physical = self.take_unit(before.map(|(_, [p, n])| p + n))?;
        let (mut first, mut start, mut count) = (unit, physical, 1);
        if let Some((k, [p, n])) = before.filter(|&(_, [p, n])| p + n == physical) { (first, start, count) = (k.2, p, n + 1); }
        self.prepare()?;
        if let Some([p, n]) = self.tree.get(&mut self.dev, Key(MAP, id, unit + 1))?.filter(|&[p, _]| p == physical + 1) {
            debug_assert_eq!(p, physical + 1);
            self.tree.remove(&mut self.dev, Key(MAP, id, unit + 1))?;
            count += n;
        }
        self.prepare()?;
        self.tree.insert(&mut self.dev, Key(MAP, id, first), [start, count])?;
        self.set_volume(id, Volume { used: v.used + 1, ..v });
        self.fresh.insert(physical, 0);
        self.last = Some((id, first, start, count));
        Ok(physical)
    }

    /// See `BlockDevice::reserve`. Takes all the range needs or nothing.
    pub fn reserve(&mut self, id: VolumeId, block: u64, blocks: u64) -> Result<u64> {
        self.guarded(|p| {
            let v = p.volume_at(id)?;
            let end = block.checked_add(blocks).filter(|&end| end <= v.capacity).ok_or(Error::OutOfRange)?;
            let units = block / UNIT_BLOCKS..end.div_ceil(UNIT_BLOCKS);
            let mut missing = Vec::new();
            let mut unit = units.start;
            while unit < units.end {
                match p.find(id, unit)? { Some((_, n)) => unit += n, None => { missing.push(unit); unit += 1; } }
            }
            let Some(&first) = missing.first() else { return Ok(block); };
            let free = p.sb.free + p.held.values().sum::<u64>();
            let room = (v.promised() + free.saturating_sub(p.sb.promised + p.kept_back())).min(v.limit - v.used);
            if missing.len() as u64 > room {
                // The next place the volume already has.
                return match p.tree.next(&mut p.dev, Key(MAP, id, first))? {
                    Some((Key(MAP, v, unit), _)) if v == id => Ok(unit * UNIT_BLOCKS),
                    _ => Err(Error::NoSpace),
                };
            }
            for unit in missing { p.map_new(id, unit)?; }
            Ok(block)
        })
    }

    /// Room for a write to a unit that the volume does not have yet.
    fn map_new(&mut self, id: VolumeId, unit: u64) -> Result<u64> {
        if self.tree.dirty.len() > PENDING || self.fresh.len() > PENDING { self.commit()?; }
        match self.map(id, unit) {
            // What was given up can be used after a commit.
            Err(Error::NoSpace) if !self.held.is_empty() => { self.commit()?; self.map(id, unit) }
            other => other,
        }
    }

    fn unmap(&mut self, id: VolumeId, from: u64, to: u64) -> Result<u64> {
        let (mut at, mut freed) = (from, 0);
        self.last = None;
        while at < to {
            let found = match self.tree.prev(&mut self.dev, Key(MAP, id, at))? {
                Some(e @ (k, [_, n])) if k.0 == MAP && k.1 == id && k.2 + n > at => Some(e),
                _ => self.tree.next(&mut self.dev, Key(MAP, id, at))?,
            };
            let Some((Key(MAP, v, first), [physical, count])) = found else { break; };
            if v != id || first >= to { break; }
            let (a, b) = (first.max(at), (first + count).min(to));
            self.prepare()?;
            if b < first + count { self.tree.insert(&mut self.dev, Key(MAP, id, b), [physical + (b - first), first + count - b])?; }
            if a > first { self.tree.insert(&mut self.dev, Key(MAP, id, first), [physical, a - first])?; }
            else { self.tree.remove(&mut self.dev, Key(MAP, id, first))?; }
            let gone = physical + (a - first)..physical + (b - first);
            let news: Vec<u64> = self.fresh.range(gone.clone()).map(|(&u, _)| u).collect();
            for unit in news { self.fresh.remove(&unit); }
            self.hold(gone.start, b - a);
            let v = self.volume_at(id)?;
            self.set_volume(id, Volume { used: v.used - (b - a), ..v });
            freed += b - a;
            at = b;
            if self.tree.dirty.len() > PENDING { self.commit()?; }
        }
        Ok(freed)
    }

    // ---- data ----

    pub fn read(&mut self, id: VolumeId, block: u64, out: &mut Block) -> Result<()> { self.read_run(id, block, out) }

    /// Whole blocks from `block`. What was never written reads as zero.
    pub fn read_run(&mut self, id: VolumeId, block: u64, out: &mut [u8]) -> Result<()> {
        out.fill(0);
        let blocks = (out.len() / BLOCK_SIZE) as u64;
        self.guarded(|p| {
            let capacity = p.volume_at(id)?.capacity;
            if out.len() % BLOCK_SIZE != 0 || block.checked_add(blocks).is_none_or(|end| end > capacity) { return Err(Error::OutOfRange); }
            let mut done = 0;
            while done < blocks {
                let (unit, within) = ((block + done) / UNIT_BLOCKS, (block + done) % UNIT_BLOCKS);
                let found = p.find(id, unit)?;
                let run = found.map_or(1, |(_, n)| n) * UNIT_BLOCKS - within;
                let mut n = run.min(blocks - done);
                if let Some((physical, _)) = found {
                    let fresh = p.fresh.range(physical..physical + (within + n).div_ceil(UNIT_BLOCKS)).next().map(|(&u, &m)| (u, m));
                    let part = |n: u64| done as usize * BLOCK_SIZE..(done + n) as usize * BLOCK_SIZE;
                    match fresh {
                        Some((u, mask)) if u == physical => {
                            // Block by block: some may not be there yet.
                            n = 1;
                            if mask & 1 << within != 0 { p.dev.read_blocks(physical * UNIT_BLOCKS + within, &mut out[part(1)]).map_err(io)?; }
                        }
                        fresh => {
                            if let Some((u, _)) = fresh { n = n.min((u - physical) * UNIT_BLOCKS - within); }
                            p.dev.read_blocks(physical * UNIT_BLOCKS + within, &mut out[part(n)]).map_err(io)?;
                        }
                    }
                }
                done += n;
            }
            Ok(())
        }).inspect_err(|_| out.fill(0))
    }

    /// Durable only after `flush`.
    pub fn write(&mut self, id: VolumeId, block: u64, data: &Block) -> Result<()> {
        self.guarded(|p| {
            if block >= p.volume_at(id)?.capacity { return Err(Error::OutOfRange); }
            let (unit, within) = (block / UNIT_BLOCKS, block % UNIT_BLOCKS);
            let physical = match p.find(id, unit)? {
                Some((physical, _)) => physical,
                None => p.map_new(id, unit)?,
            };
            p.dev.write_block(physical * UNIT_BLOCKS + within, data).map_err(io)?;
            if let Some(mask) = p.fresh.get_mut(&physical) { *mask |= 1 << within; }
            Ok(())
        })
    }

    /// Give back the units wholly inside the range. Nothing may refer to their
    /// contents any more, not even an older superblock of the filesystem. What
    /// is only partly inside stays as it was. Returns the blocks given back.
    pub fn discard(&mut self, id: VolumeId, block: u64, blocks: u64) -> Result<u64> {
        self.guarded(|p| {
            let capacity = p.volume_at(id)?.capacity;
            let end = block.checked_add(blocks).filter(|&end| end <= capacity).ok_or(Error::OutOfRange)?;
            let to = if end == capacity { end.div_ceil(UNIT_BLOCKS) } else { end / UNIT_BLOCKS };
            Ok(p.unmap(id, block.div_ceil(UNIT_BLOCKS), to)? * UNIT_BLOCKS)
        })
    }

    /// Discard everything outside `keep`: sorted, disjoint `(block, count)`.
    pub fn retain_only(&mut self, id: VolumeId, keep: &[(u64, u64)]) -> Result<u64> {
        let capacity = self.usage(id)?.capacity;
        let mut from = 0;
        for &(start, count) in keep {
            if start < from || start.checked_add(count).is_none_or(|end| end > capacity) { return Err(Error::OutOfRange); }
            from = start + count;
        }
        let (mut from, mut freed) = (0, 0);
        for &(start, count) in keep.iter().chain(&[(capacity, 0)]) {
            if start > from { freed += self.discard(id, from, start - from)?; }
            from = start + count;
        }
        Ok(freed)
    }

    /// Everything written so far, to any volume, survives a power cut.
    pub fn flush(&mut self) -> Result<()> {
        self.guarded(|p| if p.changed { p.commit() } else { p.dev.flush().map_err(io) })
    }

    fn commit(&mut self) -> Result<()> {
        // Nothing here may fail for lack of space; if it did, only opening the
        // pool again would tell what it has.
        self.publish().map_err(|e| if e == Error::NoSpace { Error::Corrupt } else { e })
    }

    fn publish(&mut self) -> Result<()> {
        for (&unit, &mask) in &self.fresh {
            for i in (0..UNIT_BLOCKS).filter(|i| mask & 1 << i == 0) {
                self.dev.write_block(unit * UNIT_BLOCKS + i, &[0; BLOCK_SIZE]).map_err(io)?;
            }
        }
        for (id, v) in core::mem::take(&mut self.volumes) {
            if !v.changed { continue; }
            self.prepare()?;
            self.tree.insert(&mut self.dev, Key(VOLUME, id, 0), [v.capacity, v.used])?;
            self.prepare()?;
            self.tree.insert(&mut self.dev, Key(VOLUME, id, 1), [v.limit, v.guarantee])?;
        }
        let held: Vec<_> = self.held.iter().map(|(&s, &n)| (s, n)).collect();
        for (start, count) in held { self.list_free(start, count)?; }
        // Recording which nodes are in use changes nodes: until it settles,
        // which it does because each path is copied only once.
        let mut first = true;
        while !self.tree.taken_or_dead_is_empty() {
            let mut units: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
            for b in core::mem::take(&mut self.tree.taken) { units.entry(b / UNIT_BLOCKS).or_default().0 |= 1 << (b % UNIT_BLOCKS); }
            for b in core::mem::take(&mut self.tree.dead) { units.entry(b / UNIT_BLOCKS).or_default().1 |= 1 << (b % UNIT_BLOCKS); }
            for (unit, (set, clear)) in units {
                self.prepare()?;
                let [mask, _] = self.tree.get(&mut self.dev, Key(META, 0, unit))?.ok_or(Error::Corrupt)?;
                if mask & set != 0 || mask & clear != clear { return Err(Error::Corrupt); }
                let mask = mask & !clear | set;
                let ours = unit * UNIT_BLOCKS..(unit + 1) * UNIT_BLOCKS;
                let mine = self.tree.spare.range(ours.clone()).count();
                if first && mask == 0 && self.tree.spare.len() - mine >= 2 * SPARE && self.tree.taken.range(ours.clone()).next().is_none() {
                    // An empty one goes back to the volumes.
                    for b in ours { self.tree.spare.remove(&b); }
                    self.tree.remove(&mut self.dev, Key(META, 0, unit))?;
                    self.sb.meta -= 1;
                    self.list_free(unit, 1)?;
                    self.hold(unit, 1);
                } else {
                    self.tree.insert(&mut self.dev, Key(META, 0, unit), [mask, 0])?;
                }
            }
            first = false;
        }
        let generation = self.sb.generation + 1;
        self.tree.write(&mut self.dev, generation)?;
        self.dev.flush().map_err(io)?;
        self.sb.generation = generation;
        self.sb.root = self.tree.root;
        let sb = self.sb.encode();
        // The other slot, with the previous commit, stays whole meanwhile.
        self.dev.write_block(generation % SLOTS, &sb).map_err(io)?;
        self.dev.flush().map_err(io)?;
        self.dev.write_block(SLOTS + generation % SLOTS, &sb).map_err(io)?;
        self.fresh.clear();
        for b in core::mem::take(&mut self.tree.held) {
            if self.tree.spare.len() < 4 * SPARE && self.held_until(b / UNIT_BLOCKS).is_none() { self.tree.spare.insert(b); }
        }
        self.held.clear();
        self.search = 0;
        self.searched = false;
        self.hint = 0;
        self.changed = false;
        Ok(())
    }
}

/// Part of a device, as a device.
pub struct Region<D: BlockDevice> { dev: D, first: u64, blocks: u64 }
impl<D: BlockDevice> Region<D> {
    pub fn new(dev: D, first: u64, blocks: u64) -> Result<Self> {
        if first.checked_add(blocks).is_none_or(|end| end > dev.block_count()) { return Err(Error::OutOfRange); }
        Ok(Self { dev, first, blocks })
    }
    fn at(&self, block: u64, count: u64) -> core::result::Result<u64, BlockError> {
        if block.checked_add(count).is_none_or(|end| end > self.blocks) { return Err(BlockError::OutOfRange); }
        Ok(self.first + block)
    }
}
impl<D: BlockDevice> BlockDevice for Region<D> {
    fn block_count(&self) -> u64 { self.blocks }
    fn read_block(&mut self, b: u64, out: &mut Block) -> core::result::Result<(), BlockError> { let b = self.at(b, 1)?; self.dev.read_block(b, out) }
    fn write_block(&mut self, b: u64, data: &Block) -> core::result::Result<(), BlockError> { let b = self.at(b, 1)?; self.dev.write_block(b, data) }
    fn flush(&mut self) -> core::result::Result<(), BlockError> { self.dev.flush() }
    fn max_blocks_per_request(&self) -> usize { self.dev.max_blocks_per_request() }
    fn read_blocks(&mut self, b: u64, out: &mut [u8]) -> core::result::Result<(), BlockError> {
        let b = self.at(b, (out.len() / BLOCK_SIZE) as u64)?;
        self.dev.read_blocks(b, out)
    }
}

pub struct VolumeDevice<'a, D: BlockDevice> { pool: &'a mut Pool<D>, id: VolumeId, capacity: u64 }

fn block_error(e: Error) -> BlockError {
    match e {
        Error::OutOfRange => BlockError::OutOfRange,
        Error::NoSpace | Error::Quota => BlockError::NoSpace,
        _ => BlockError::Io,
    }
}

impl<D: BlockDevice> BlockDevice for VolumeDevice<'_, D> {
    fn block_count(&self) -> u64 { self.capacity }
    fn reserve(&mut self, b: u64, n: u64) -> core::result::Result<u64, BlockError> { self.pool.reserve(self.id, b, n).map_err(block_error) }
    fn read_block(&mut self, b: u64, out: &mut Block) -> core::result::Result<(), BlockError> { self.pool.read(self.id, b, out).map_err(block_error) }
    fn write_block(&mut self, b: u64, data: &Block) -> core::result::Result<(), BlockError> { self.pool.write(self.id, b, data).map_err(block_error) }
    fn flush(&mut self) -> core::result::Result<(), BlockError> { self.pool.flush().map_err(block_error) }
    fn max_blocks_per_request(&self) -> usize { self.pool.dev.max_blocks_per_request() }
    fn read_blocks(&mut self, b: u64, out: &mut [u8]) -> core::result::Result<(), BlockError> { self.pool.read_run(self.id, b, out).map_err(block_error) }
}

const _: () = assert!(MAX_KEYS >= 8 && UNIT_BLOCKS == 16);
