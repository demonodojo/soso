//! Does everything add up? Reads the whole tree of the last commit.
use alloc::vec;
use alloc::vec::Vec;
use block_dev::BlockDevice;

use crate::pool::{Pool, FREE, MAP, META, VOLUME};
use crate::tree::{Key, Value};
use crate::{Error, VolumeId, UNIT_BLOCKS};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Report {
    pub volumes: u64,
    /// Contiguous runs that the volumes have, all together.
    pub extents: u64,
    pub used_units: u64,
    pub free_units: u64,
    pub metadata_units: u64,
    pub nodes: u64,
    pub depth: u8,
}

struct Units(Vec<u8>);
impl Units {
    /// No unit may have two owners.
    fn claim(&mut self, start: u64, count: u64, units: u64) -> Result<(), Error> {
        if count == 0 || start == 0 || start.checked_add(count).is_none_or(|end| end > units) { return Err(Error::Corrupt); }
        for u in start..start + count {
            let (byte, bit) = ((u / 8) as usize, 1 << (u % 8));
            if self.0[byte] & bit != 0 { return Err(Error::Corrupt); }
            self.0[byte] |= bit;
        }
        Ok(())
    }
}

impl<D: BlockDevice> Pool<D> {
    /// Verify the last commit. Changes still pending must be flushed first.
    pub fn check(&mut self) -> Result<Report, Error> {
        let units = self.sb.units;
        let mut owned = Units(vec![0; usize::try_from(units.div_ceil(8)).map_err(|_| Error::NoSpace)?]);
        let mut report = Report::default();
        let mut nodes = Vec::new();
        let mut masks: Vec<(u64, u64)> = Vec::new();
        let (mut last, mut volume): (Option<(Key, Value)>, Option<(VolumeId, u64, u64)>) = (None, None);
        let (mut volumes, mut mapped, mut promised) = (Vec::new(), 0, 0);
        let mut limits = None;
        // Depth first, left to right: entries come in order.
        let mut pending = vec![(self.sb.root, None::<u8>, None::<Key>)];
        while let Some((link, level, least)) = pending.pop() {
            let node = self.tree.node(&mut self.dev, link)?;
            if level.is_some_and(|l| l != node.level) { return Err(Error::Corrupt); }
            if least.zip(node.entries.first()).is_some_and(|(least, e)| e.0 < least) { return Err(Error::Corrupt); }
            report.depth = report.depth.max(node.level + 1);
            nodes.push(link.block);
            if node.level > 0 {
                pending.extend(node.entries.iter().rev().map(|(k, v)|
                    (crate::tree::Link { block: v[0], generation: v[1] }, Some(node.level - 1), Some(*k))));
                continue;
            }
            for (key, value) in node.entries {
                let previous = last.replace((key, value));
                if previous.is_some_and(|(k, _)| k >= key) { return Err(Error::Corrupt); }
                match key.0 {
                    VOLUME if key.2 == 0 => { report.volumes += 1; limits = Some((key.1, value)); }
                    VOLUME if key.2 == 1 => {
                        let Some((id, [capacity, used])) = limits.take().filter(|l| l.0 == key.1) else { return Err(Error::Corrupt); };
                        if used > value[0] || value[1] > value[0] { return Err(Error::Corrupt); }
                        promised += value[1].saturating_sub(used);
                        volumes.push((id, capacity, used));
                    }
                    MAP => {
                        let (id, end, _) = volume.filter(|v| v.0 == key.1).unwrap_or((key.1, 0, 0));
                        let capacity = volumes.iter().find(|v| v.0 == id).ok_or(Error::Corrupt)?.1;
                        if key.2 < end || key.2 + value[1] > capacity.div_ceil(UNIT_BLOCKS) { return Err(Error::Corrupt); }
                        owned.claim(value[0], value[1], units)?;
                        volumes.iter_mut().find(|v| v.0 == id).ok_or(Error::Corrupt)?.2 = volumes.iter().find(|v| v.0 == id)
                            .and_then(|v| v.2.checked_sub(value[1])).ok_or(Error::Corrupt)?;
                        volume = Some((id, key.2 + value[1], 0));
                        report.extents += 1;
                        mapped += value[1];
                    }
                    FREE => {
                        // Neighbours are always merged.
                        if previous.is_some_and(|(k, v)| k.0 == FREE && k.2 + v[0] >= key.2) { return Err(Error::Corrupt); }
                        owned.claim(key.2, value[0], units)?;
                        report.free_units += value[0];
                    }
                    META => {
                        owned.claim(key.2, 1, units)?;
                        masks.push((key.2, value[0]));
                        report.metadata_units += 1;
                    }
                    _ => return Err(Error::Corrupt),
                }
            }
        }
        nodes.sort_unstable();
        report.nodes = nodes.len() as u64;
        report.used_units = mapped;
        let listed = masks.iter().flat_map(|&(unit, mask)| (0..UNIT_BLOCKS).filter(move |b| mask & 1 << b != 0).map(move |b| unit * UNIT_BLOCKS + b));
        // Every node is listed once, and nothing else is.
        if !nodes.iter().copied().eq(listed) || volumes.iter().any(|v| v.2 != 0) || limits.is_some()
            || 1 + mapped + report.free_units + report.metadata_units != units
            || (self.sb.free, self.sb.meta, self.sb.promised) != (report.free_units, report.metadata_units, promised) {
            return Err(Error::Corrupt);
        }
        Ok(report)
    }
}
