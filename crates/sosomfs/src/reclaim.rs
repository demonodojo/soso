//! Which blocks of a models volume still matter, so that a thin device under
//! it can take back the rest.
use alloc::vec;
use alloc::vec::Vec;

use block_dev::{BlockDevice, BLOCK_SIZE};

use crate::catalog::Catalog;
use crate::fs::{parse_superblock, validate_single, FsError};
use crate::import::{publish_catalog, ImportError};
use crate::layout::{Superblock, SUPERBLOCK_SLOTS};

/// Publish the same catalog again. After a removal the alternate superblock
/// still lists the model, and with it all its blocks; after this neither does.
pub fn settle<D: BlockDevice>(dev: &mut D, sb: &Superblock, catalog: &Catalog) -> Result<Superblock, ImportError> {
    publish_catalog(dev, sb, catalog, catalog)
}

/// Blocks in use, as sorted, disjoint `(start, count)` ranges: the superblocks
/// and whatever either of them can lead to. Nothing outside is ever read again
/// before being written.
///
/// Blocks of an import that is not committed yet are not in any catalog, so
/// this must not be used to give space back while one is in progress.
pub fn live_ranges<D: BlockDevice>(dev: &mut D) -> Result<Vec<(u64, u64)>, FsError> {
    let mut found = Vec::new();
    for slot in 0..SUPERBLOCK_SLOTS {
        let mut block = [0; BLOCK_SIZE];
        dev.read_block(slot, &mut block).map_err(|_| FsError::Io)?;
        if let Ok(sb) = parse_superblock(&block) { found.push(sb); }
    }
    found.sort_by_key(|sb| core::cmp::Reverse(sb.generation));
    if found.is_empty() { return Err(FsError::SinSuperbloque); }
    let mut used = vec![(0, SUPERBLOCK_SLOTS)];
    for (age, sb) in found.iter().enumerate() {
        match read_catalog(dev, sb) {
            Ok(catalog) => {
                used.push((sb.catalog_bucket_root, sb.catalog_blocks));
                for m in &catalog.models {
                    used.extend([(m.manifest_lba, m.manifest_blocks), (m.index_lba, m.index_blocks)]);
                    used.extend(m.shards.iter().flat_map(|s| &s.extents).map(|e| (e.start_lba, e.block_count)));
                }
            }
            // The space of a superseded catalog may have been written over.
            Err(FsError::Corrupt) if age > 0 => {}
            Err(e) => return Err(e),
        }
    }
    used.retain(|&(_, count)| count != 0);
    used.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (start, count) in used {
        match out.last_mut() {
            Some((first, len)) if start <= *first + *len => *len = (*len).max(start + count - *first),
            _ => out.push((start, count)),
        }
    }
    Ok(out)
}

fn read_catalog<D: BlockDevice>(dev: &mut D, sb: &Superblock) -> Result<Catalog, FsError> {
    let capacity = dev.block_count();
    // Geometry first: it bounds what is read.
    validate_single(sb, &Catalog { models: Vec::new() }, capacity)?;
    let mut bytes = vec![0; sb.catalog_blocks as usize * BLOCK_SIZE];
    for (i, chunk) in bytes.chunks_exact_mut(BLOCK_SIZE).enumerate() {
        let block = chunk.try_into().map_err(|_| FsError::Corrupt)?;
        dev.read_block(sb.catalog_bucket_root + i as u64, block).map_err(|_| FsError::Io)?;
    }
    let catalog = Catalog::parse(&bytes).map_err(|_| FsError::Corrupt)?;
    validate_single(sb, &catalog, capacity)?;
    Ok(catalog)
}
