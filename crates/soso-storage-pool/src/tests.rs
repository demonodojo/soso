use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};

use crate::*;

/// A disk with a volatile cache. When the power goes, any of the writes since
/// the last flush may have reached the disk, in any order, and one only half.
#[derive(Clone, Default)]
struct Disk {
    blocks: u64,
    data: BTreeMap<u64, Vec<u8>>,
    unflushed: BTreeMap<u64, Vec<Vec<u8>>>,
    /// Operations until the power goes.
    left: Option<u64>,
    steps: u64,
}
impl Disk {
    fn new(blocks: u64) -> Self { Self { blocks, ..Self::default() } }
    fn step(&mut self) -> Result<(), BlockError> {
        self.steps += 1;
        if let Some(left) = &mut self.left { *left = left.checked_sub(1).ok_or(BlockError::Io)?; }
        Ok(())
    }
    fn power_cut(mut self, random: &mut Random) -> Self {
        for (b, versions) in core::mem::take(&mut self.unflushed) {
            let kept = random.below(versions.len() as u64 + 1) as usize;
            if kept == 0 { continue; }
            let new = &versions[kept - 1];
            let mut old = self.data.remove(&b).unwrap_or_else(|| vec![0; BLOCK_SIZE]);
            let torn = if random.below(20) == 0 { 512 * random.below(9) as usize } else { BLOCK_SIZE };
            old[..torn].copy_from_slice(&new[..torn]);
            self.data.insert(b, old);
        }
        Self { left: None, steps: 0, ..self }
    }
}
impl BlockDevice for Disk {
    fn block_count(&self) -> u64 { self.blocks }
    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> {
        if b >= self.blocks { return Err(BlockError::OutOfRange); }
        match self.unflushed.get(&b).and_then(|v| v.last()).or_else(|| self.data.get(&b)) {
            Some(d) => out.copy_from_slice(d),
            None => out.fill(0),
        }
        Ok(())
    }
    fn write_block(&mut self, b: u64, data: &Block) -> Result<(), BlockError> {
        if b >= self.blocks { return Err(BlockError::OutOfRange); }
        self.step()?;
        self.unflushed.entry(b).or_default().push(data.to_vec());
        Ok(())
    }
    fn flush(&mut self) -> Result<(), BlockError> {
        self.step()?;
        for (b, mut v) in core::mem::take(&mut self.unflushed) { self.data.insert(b, v.pop().unwrap()); }
        Ok(())
    }
}

struct Random(u64);
impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn stamp(value: u64) -> Block {
    let mut b = [0; BLOCK_SIZE];
    for chunk in b.chunks_exact_mut(8) { chunk.copy_from_slice(&value.to_le_bytes()); }
    b
}

/// What each block of each volume may contain: the last flushed value first,
/// then everything written since. Zero if it was never written.
type Expected = BTreeMap<(VolumeId, u64), Vec<u64>>;

const CAPACITY: u64 = 4096;

fn act(pool: &mut Pool<Disk>, random: &mut Random, expected: &mut Expected, next: &mut u64) -> Result<(), Error> {
    let id = 1 + random.below(3);
    let block = random.below(CAPACITY);
    let current = |e: &Expected, b: u64| e.get(&(id, b)).map_or(0, |v| *v.last().unwrap());
    match random.below(100) {
        0..60 => {
            // Short runs and scattered blocks: contiguous extents and holes.
            for b in block..(block + 1 + random.below(24)).min(CAPACITY) {
                *next += 1;
                expected.entry((id, b)).or_insert_with(|| vec![0]).push(*next);
                match pool.write(id, b, &stamp(*next)) {
                    Err(e @ (Error::NoSpace | Error::Quota)) => {
                        expected.get_mut(&(id, b)).unwrap().pop();
                        assert!(e == Error::NoSpace);
                        break;
                    }
                    other => other?,
                }
            }
        }
        60..65 => {
            // Asking for room changes nothing that can be read.
            let count = 1 + random.below(64).min(CAPACITY - block - 1);
            match pool.reserve(id, block, count) {
                Ok(at) => assert!(at == block || at > block && at % UNIT_BLOCKS == 0),
                Err(Error::NoSpace) => {}
                Err(e) => return Err(e),
            }
            if pool.reserve(id, block, count) == Ok(block) {
                for b in block..block + count {
                    *next += 1;
                    expected.entry((id, b)).or_insert_with(|| vec![0]).push(*next);
                    // Promised: it cannot fail for lack of space.
                    pool.write(id, b, &stamp(*next))?;
                }
            }
        }
        65..80 => {
            let count = random.below(600).min(CAPACITY - block);
            // A freed block may be zero already, or keep what it had if the
            // power goes before that is committed.
            let from = block.div_ceil(UNIT_BLOCKS) * UNIT_BLOCKS;
            let to = if block + count == CAPACITY { CAPACITY } else { (block + count) / UNIT_BLOCKS * UNIT_BLOCKS };
            for b in from..to { if let Some(v) = expected.get_mut(&(id, b)) { v.push(0); } }
            pool.discard(id, block, count)?;
        }
        80..95 => {
            let mut out = vec![0xff; 40 * BLOCK_SIZE];
            let first = block.min(CAPACITY - 40);
            pool.read_run(id, first, &mut out)?;
            for (i, chunk) in out.chunks_exact(BLOCK_SIZE).enumerate() {
                assert_eq!(chunk, stamp(current(expected, first + i as u64)), "volume {id} block {}", first + i as u64);
            }
        }
        _ => {
            pool.flush()?;
            for v in expected.values_mut() { v.drain(..v.len() - 1); }
            pool.check()?;
        }
    }
    Ok(())
}

/// Volumes that together want far more than there is, in random order, with
/// the power going at any moment, many times in the life of the same disk.
#[test]
fn random_life_with_power_cuts() {
    let full: u32 = std::thread::scope(|s| {
        let parts: Vec<_> = (0..6).map(|part| s.spawn(move || lives((1..=60).filter(|seed| seed % 6 == part)))).collect();
        parts.into_iter().map(|p| p.join().unwrap()).sum()
    });
    assert!(full > 0, "the disk never filled up");
}

/// Returns how many times it was full.
fn lives(seeds: impl Iterator<Item = u64>) -> u32 {
    let mut full = 0;
    for seed in seeds {
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut pool = Pool::format(Disk::new(200 * UNIT_BLOCKS)).unwrap();
        for id in 1..=3 { pool.create_volume(id, CAPACITY).unwrap(); }
        pool.set_policy(1, Policy { limit: CAPACITY, guarantee: 320 }).unwrap();
        pool.flush().unwrap();
        let (mut expected, mut next) = (Expected::new(), 0);
        for life in 0..12 {
            pool.dev.left = Some(random.below(3000));
            let result = loop {
                if pool.space().available == 0 { full += 1; }
                if let Err(e) = act(&mut pool, &mut random, &mut expected, &mut next) { break e; }
            };
            assert_eq!(result, Error::Io, "seed {seed} life {life}");
            assert_eq!(pool.flush(), Err(Error::Poisoned));
            pool = Pool::open(pool.into_device().power_cut(&mut random)).unwrap();
            pool.check().unwrap_or_else(|e| panic!("seed {seed} life {life}: {e:?}"));
            for (&(id, b), values) in &mut expected {
                let mut out = [0; BLOCK_SIZE];
                pool.read(id, b, &mut out).unwrap();
                // A torn write mixes two versions of the same block, as a disk does.
                for sector in out.chunks_exact(512) {
                    let v = u64::from_le_bytes(sector[..8].try_into().unwrap());
                    assert!(values.contains(&v), "seed {seed} life {life} volume {id} block {b}: {v} not in {values:?}");
                }
                let first = u64::from_le_bytes(out[..8].try_into().unwrap());
                if out != stamp(first) { pool.write(id, b, &stamp(0)).unwrap(); *values = vec![0]; } else { *values = vec![first]; }
            }
            pool.flush().unwrap();
        }
    }
    full
}

/// Every write and flush of one change of each kind.
#[test]
fn a_cut_anywhere_leaves_the_last_flush_or_the_new_one() {
    let mut pool = Pool::format(Disk::new(200 * UNIT_BLOCKS)).unwrap();
    for id in 1..=2 { pool.create_volume(id, CAPACITY).unwrap(); }
    // Alternate units, so that the tree has several levels.
    for u in 0..60 { for id in 1..=2 { pool.write(id, u * 2 * UNIT_BLOCKS, &stamp(id * 1000 + u)).unwrap(); } }
    pool.flush().unwrap();
    assert!(pool.check().unwrap().depth >= 3);
    let base = pool.into_device();
    let mut random = Random(7);
    for cut in 0.. {
        let mut pool = Pool::open(Disk { left: Some(cut), ..base.clone() }).unwrap();
        let mut change = || {
            pool.discard(1, 0, 32 * UNIT_BLOCKS)?;
            for b in 0..20 { pool.write(2, UNIT_BLOCKS + b, &stamp(5))?; }
            pool.flush()
        };
        let done = change().is_ok();
        let mut pool = Pool::open(pool.into_device().power_cut(&mut random)).unwrap();
        pool.check().unwrap();
        let mut value = |id, b| { let mut out = [0; BLOCK_SIZE]; pool.read(id, b, &mut out).unwrap(); out };
        // The two volumes changed in the same commit: both or neither.
        let new = value(1, 0) == stamp(0);
        assert!(new || value(1, 0) == stamp(1000));
        assert_eq!(value(2, UNIT_BLOCKS + 1) == stamp(5), new);
        assert!(new || !done);
        for u in 16..60 { assert_eq!(value(1, u * 2 * UNIT_BLOCKS), stamp(1000 + u)); }
        if done { assert!(cut > 20); break; }
    }
}

#[test]
fn space_given_up_is_used_again_and_shows_nothing_of_its_past() {
    let mut pool = Pool::format(Disk::new(200 * UNIT_BLOCKS)).unwrap();
    for id in 1..=2 { pool.create_volume(id, CAPACITY).unwrap(); }
    let mut b = 0;
    while pool.write(1, b, &stamp(9)).is_ok() { b += 1; }
    assert!(b >= 150 * UNIT_BLOCKS, "{b}");
    assert_eq!(pool.space().available, 0);
    assert_eq!(pool.write(2, 0, &stamp(1)), Err(Error::NoSpace));
    // A full pool still accepts writes to what it already has.
    pool.write(1, 3, &stamp(8)).unwrap();
    pool.flush().unwrap();
    assert_eq!(pool.discard(1, 0, b).unwrap(), b);
    for u in 0..150 {
        pool.write(2, u * UNIT_BLOCKS + 5, &stamp(1)).unwrap();
        let mut unit = vec![0; UNIT_BLOCKS as usize * BLOCK_SIZE];
        pool.read_run(2, u * UNIT_BLOCKS, &mut unit).unwrap();
        assert!(unit[..5 * BLOCK_SIZE].iter().chain(&unit[6 * BLOCK_SIZE..]).all(|&x| x == 0));
    }
    pool.flush().unwrap();
    let mut pool = Pool::open(pool.into_device()).unwrap();
    pool.check().unwrap();
    let mut unit = vec![0; UNIT_BLOCKS as usize * BLOCK_SIZE];
    pool.read_run(2, 0, &mut unit).unwrap();
    assert!(unit[..5 * BLOCK_SIZE].iter().chain(&unit[6 * BLOCK_SIZE..]).all(|&x| x == 0));
    // The nodes that tracked all that are given back as well.
    let before = pool.check().unwrap().metadata_units;
    pool.discard(2, 0, CAPACITY).unwrap();
    for _ in 0..4 { pool.write(2, 0, &stamp(1)).unwrap(); pool.flush().unwrap(); pool.discard(2, 0, CAPACITY).unwrap(); pool.flush().unwrap(); }
    assert!(pool.check().unwrap().metadata_units <= before);
    assert_eq!(pool.check().unwrap().used_units, 0);
}

#[test]
fn guarantees_and_limits_hold() {
    let mut pool = Pool::format(Disk::new(200 * UNIT_BLOCKS)).unwrap();
    for id in 1..=2 { pool.create_volume(id, CAPACITY).unwrap(); }
    pool.set_policy(1, Policy { limit: CAPACITY, guarantee: 50 * UNIT_BLOCKS }).unwrap();
    pool.set_policy(2, Policy { limit: 110 * UNIT_BLOCKS, guarantee: 0 }).unwrap();
    let mut units = 0;
    let end = loop { match pool.write(2, units * UNIT_BLOCKS, &stamp(1)) { Ok(()) => units += 1, Err(e) => break e } };
    assert_eq!((end, units), (Error::Quota, 110));
    pool.set_policy(2, Policy { limit: CAPACITY, guarantee: 0 }).unwrap();
    let end = loop { match pool.write(2, units * UNIT_BLOCKS, &stamp(1)) { Ok(()) => units += 1, Err(e) => break e } };
    assert_eq!(end, Error::NoSpace);
    for u in 0..50 { pool.write(1, u * UNIT_BLOCKS, &stamp(2)).unwrap(); }
    assert_eq!(pool.set_policy(1, Policy { limit: CAPACITY, guarantee: 90 * UNIT_BLOCKS }), Err(Error::NoSpace));
    assert_eq!(pool.set_policy(2, Policy { limit: UNIT_BLOCKS, guarantee: 0 }), Err(Error::Quota));
    assert_eq!(pool.create_volume(1, 1), Err(Error::VolumeExists));
    assert_eq!(pool.write(3, 0, &stamp(1)), Err(Error::UnknownVolume));
    assert_eq!(pool.write(1, CAPACITY, &stamp(1)), Err(Error::OutOfRange));
    pool.grow_volume(1, CAPACITY * 2).unwrap();
    pool.flush().unwrap();
    pool.check().unwrap();
    assert_eq!(pool.usage(1).unwrap().capacity, CAPACITY * 2);
    assert_eq!(pool.usage(1).unwrap().policy.limit, CAPACITY * 2);
}

#[test]
fn damage_is_noticed_and_foreign_disks_are_refused() {
    assert_eq!(Pool::open(Disk::new(3200)).err(), Some(Error::NoPool));
    assert_eq!(Pool::format(Disk::new(100)).err(), Some(Error::TooSmall));
    let mut pool = Pool::format(Disk::new(3200)).unwrap();
    pool.create_volume(1, CAPACITY).unwrap();
    pool.write(1, 0, &stamp(1)).unwrap();
    pool.flush().unwrap();
    let (generation, root) = (pool.generation(), pool.sb.root.block);
    let disk = pool.into_device();
    // Either copy of the newest superblock is enough.
    let mut one = disk.clone();
    one.data.insert(generation % 2, vec![0xee; BLOCK_SIZE]);
    assert_eq!(Pool::open(one).unwrap().generation(), generation);
    let mut bad = disk.clone();
    bad.data.get_mut(&root).unwrap()[100] ^= 1;
    assert_eq!(Pool::open(bad).err(), Some(Error::Corrupt));
    // A smaller disk than the pool was made for.
    assert_eq!(Pool::open(Disk { blocks: 1600, ..disk }).err(), Some(Error::NoPool));
}

/// More extents than the previous format could hold, in a pool that says so
/// with little memory, and with many volumes.
#[test]
fn nothing_but_the_disk_bounds_it() {
    let mut pool = Pool::format(Disk::new(1 << 40)).unwrap();
    let ids: BTreeSet<VolumeId> = (0..3000).map(|i| i * 7919).collect();
    for &id in &ids { pool.create_volume(id, u64::MAX / 2).unwrap(); }
    pool.flush().unwrap();
    // One block of every other unit of each: none can be merged.
    for u in 0..14 { for &id in &ids { pool.write(id, (u * 2 + (id << 20)) * UNIT_BLOCKS, &stamp(id + u)).unwrap(); } }
    pool.flush().unwrap();
    let mut pool = Pool::open(pool.into_device()).unwrap();
    let mut out = [0; BLOCK_SIZE];
    for &id in &ids {
        pool.read(id, (26 + (id << 20)) * UNIT_BLOCKS, &mut out).unwrap();
        assert_eq!(out, stamp(id + 13));
    }
    assert_eq!(pool.usage(7919).unwrap().used, 14 * UNIT_BLOCKS);
}
