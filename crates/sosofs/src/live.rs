//! Which blocks of a root still matter, so that a thin device under it can
//! take back the rest.
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use block_dev::{Block, BlockDevice, BLOCK_SIZE};

use crate::fs::FsError;
use crate::layout::{Superblock, MAGIC, MAGIC_V12};

/// Blocks in use, as sorted, disjoint `(start, count)` ranges: what either
/// superblock counts as allocated. Nothing outside is read again before being
/// written.
///
/// What a commit frees is still in the older generation, so its space only
/// leaves the list after one more commit. A root that can still go back to v11
/// needs blocks that v12 calls free, and is refused.
///
/// No commit may be under construction: it writes to blocks that no
/// superblock counts yet.
pub fn live_ranges<D: BlockDevice>(dev: &mut D) -> Result<Vec<(u64, u64)>, FsError> {
    let mut found: Vec<(Superblock, bool)> = Vec::new();
    for slot in 0..2 {
        let mut buf: Box<Block> = Box::new([0; BLOCK_SIZE]);
        dev.read_block(slot, &mut buf).map_err(|_| FsError::Io)?;
        let v12 = buf[..8] == MAGIC_V12;
        if v12 {
            if crate::convert::Record::parse(&buf).is_some() { return Err(FsError::ReadOnly); }
            buf[..8].copy_from_slice(&MAGIC);
        }
        if let Some(sb) = Superblock::parse(&buf) { found.push((sb, v12)); }
    }
    let Some(&(_, v12)) = found.first() else { return Err(FsError::NoValidSuperblock); };
    // One of each is a disk halfway between formats.
    if found.iter().any(|f| f.1 != v12) { return Err(FsError::Corrupt); }
    let blocks = found.iter().map(|f| f.0.block_count.get()).max().unwrap_or(0);
    if blocks < 4 || blocks > dev.block_count() { return Err(FsError::Corrupt); }
    let bytes = usize::try_from(blocks.div_ceil(8)).map_err(|_| FsError::NoSpace)?;
    let mut used = Vec::new();
    used.try_reserve_exact(bytes).map_err(|_| FsError::NoSpace)?;
    used.resize(bytes, 0u8);
    used[0] |= 0b11;
    for (sb, _) in &found {
        let (count, start, n) = (sb.block_count.get(), sb.bitmap_start.get(), u64::from(sb.bitmap_blocks.get()));
        if n != count.div_ceil(BLOCK_SIZE as u64 * 8) || start < 2
            || start.checked_add(n).is_none_or(|end| end > count) { return Err(FsError::Corrupt); }
        for i in 0..n {
            let mut map: Box<Block> = Box::new([0; BLOCK_SIZE]);
            dev.read_block(start + i, &mut map).map_err(|_| FsError::Io)?;
            // The older bitmap may already be written over, as nothing leads
            // to it any more: whatever it says can only add blocks.
            for (to, from) in used.iter_mut().skip(i as usize * BLOCK_SIZE).zip(map.iter()) { *to |= from; }
            let b = start + i;
            used[(b / 8) as usize] |= 1 << (b % 8);
        }
    }
    let mut out = vec![(0, 0)];
    for b in (0..blocks).filter(|b| used[(b / 8) as usize] & (1 << (b % 8)) != 0) {
        match out.last_mut() {
            Some((start, count)) if *start + *count == b => *count += 1,
            _ => out.push((b, 1)),
        }
    }
    Ok(out)
}
