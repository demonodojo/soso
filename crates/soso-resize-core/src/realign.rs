//! Moving one partition entry to the next 4 KiB boundary, in both GPT copies.
//!
//! The copies are written one after the other, backup first, so at every
//! moment one of them is whole. Whoever reads the primary entries sees the old
//! or the new position and nothing else: only one sector of them changes.
//! [`settle`] finishes or undoes what a power cut left between the two.
use crate::{Disk512, Error, SECTOR};
use alloc::vec::Vec;
use gptdisk::{Header, entry, entry_first_lba, entry_last_lba, entry_mut, set_entry_first_lba,
    set_entry_last_lba};

const PER_BLOCK: u64 = 8;

/// Where an extent that starts off a boundary goes: whole blocks, inside the
/// same extent. `None` if it is already aligned or too small.
pub fn aligned_extent(first: u64, last: u64) -> Option<(u64, u64)> {
    if first % PER_BLOCK == 0 { return None; }
    let start = first.checked_next_multiple_of(PER_BLOCK)?;
    let blocks = last.checked_add(1)?.checked_sub(start)? / PER_BLOCK;
    (blocks >= 4).then(|| (start, start + blocks * PER_BLOCK - 1))
}

struct Table { header: Header, entries: Vec<u8>, whole: bool }

impl Table {
    fn read(disk: &impl Disk512, sectors: u64, lba: u64) -> Result<Self, Error> {
        let mut head = [0; SECTOR];
        disk.read_sector(lba, &mut head)?;
        // One sector: a cut leaves it old or new, never damaged.
        let header = gptdisk::validate_header(&head, sectors, lba).map_err(|_| Error::InvalidGeometry)?;
        if lba == 1 && header.entries_lba != 2 { return Err(Error::InvalidGeometry); }
        let mut entries = alloc::vec![0; header.entries_sectors() as usize * SECTOR];
        for (i, chunk) in entries.chunks_exact_mut(SECTOR).enumerate() {
            let sector: &mut [u8; SECTOR] = chunk.try_into().map_err(|_| Error::Io)?;
            disk.read_sector(header.entries_lba + i as u64, sector)?;
        }
        let whole = gptdisk::validate_entries(&head, &header, &entries).is_ok();
        Ok(Self { header, entries, whole })
    }

    /// Both copies, which must describe the same disk even if their entries
    /// do not agree.
    fn pair(disk: &impl Disk512, sectors: u64) -> Result<(Self, Self), Error> {
        let primary = Self::read(disk, sectors, 1)?;
        let backup = Self::read(disk, sectors, sectors.checked_sub(1).ok_or(Error::InvalidGeometry)?)?;
        gptdisk::validate_mirror(&primary.header, &primary.entries, &backup.header, &primary.entries)
            .map_err(|_| Error::InvalidGeometry)?;
        Ok((primary, backup))
    }

    fn agree(&self, other: &Self) -> bool {
        self.whole && other.whole && self.entries == other.entries
    }

    /// Replace the entries of this copy: changed sectors, then the header.
    fn replace<D: Disk512>(&self, disk: &mut D, entries: &[u8]) -> Result<(), Error> {
        for (i, (old, new)) in self.entries.chunks_exact(SECTOR).zip(entries.chunks_exact(SECTOR)).enumerate() {
            if old == new { continue; }
            disk.write_sector(self.header.entries_lba + i as u64, new.try_into().map_err(|_| Error::Io)?)?;
        }
        disk.flush()?;
        disk.write_sector(self.header.my_lba, &self.header.render(entries))?;
        disk.flush()
    }
}

/// Move partition `index` from exactly `from` to `to`, both inclusive. On
/// error the disk may be half way: restart and [`settle`].
pub fn move_partition<D: Disk512>(disk: &mut D, sectors: u64, index: usize, from: (u64, u64), to: (u64, u64))
    -> Result<(), Error> {
    let (primary, backup) = Table::pair(disk, sectors)?;
    if !primary.agree(&backup) || to.0 < from.0 || to.1 > from.1 || to.0 > to.1 {
        return Err(Error::InvalidGeometry);
    }
    let mut entries = primary.entries.clone();
    let e = entry_mut(&mut entries, &primary.header, index).ok_or(Error::InvalidGeometry)?;
    if (entry_first_lba(e), entry_last_lba(e)) != from { return Err(Error::InvalidGeometry); }
    set_entry_first_lba(e, to.0);
    set_entry_last_lba(e, to.1);
    backup.replace(disk, &entries)?;
    primary.replace(disk, &entries)?;
    let (primary, backup) = Table::pair(disk, sectors)?;
    if primary.agree(&backup) && primary.entries == entries { Ok(()) } else { Err(Error::Io) }
}

/// After a cut in [`move_partition`]: make both copies agree on what a reader
/// of the primary entries already sees. Refuses to touch tables that differ
/// in anything but the extent of partition `index`. `true` if it wrote.
pub fn settle<D: Disk512>(disk: &mut D, sectors: u64, index: usize) -> Result<bool, Error> {
    let (primary, backup) = Table::pair(disk, sectors)?;
    if primary.agree(&backup) { return Ok(false); }
    let extentless = |t: &Table| -> Option<Vec<u8>> {
        let mut entries = t.entries.clone();
        entry_mut(&mut entries, &t.header, index)?.get_mut(32..48)?.fill(0);
        Some(entries)
    };
    if extentless(&primary).is_none() || extentless(&primary) != extentless(&backup) {
        return Err(Error::InvalidGeometry);
    }
    // A whole primary wins. Otherwise its entries were already replaced and
    // only its header is missing, which the backup proves.
    let entries = if primary.whole { &primary.entries }
        else if backup.whole && primary.entries == backup.entries { &backup.entries }
        else { return Err(Error::InvalidGeometry); };
    let target = if primary.whole { &backup } else { &primary };
    target.replace(disk, entries)?;
    let (primary, backup) = Table::pair(disk, sectors)?;
    if primary.agree(&backup) && entry(&primary.entries, &primary.header, index).is_some() { Ok(true) }
    else { Err(Error::Io) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gptdisk::Guid;

    const SECTORS: u64 = 4096;
    #[derive(Clone)]
    struct Disk { bytes: Vec<u8>, left: usize }
    impl Disk512 for Disk {
        fn read_sector(&self, lba: u64, buf: &mut [u8; SECTOR]) -> Result<(), Error> {
            buf.copy_from_slice(&self.bytes[lba as usize * SECTOR..][..SECTOR]);
            Ok(())
        }
        fn write_sector(&mut self, lba: u64, buf: &[u8; SECTOR]) -> Result<(), Error> {
            self.left = self.left.checked_sub(1).ok_or(Error::Io)?;
            self.bytes[lba as usize * SECTOR..][..SECTOR].copy_from_slice(buf);
            Ok(())
        }
    }

    fn disk() -> Disk {
        let primary = Header { revision: 0x0001_0000, header_size: 92, my_lba: 1, alternate_lba: SECTORS - 1,
            first_usable: 34, last_usable: SECTORS - 34, disk_guid: Guid([1; 16]),
            entries_lba: 2, num_entries: 128, entry_size: 128 };
        let backup = Header { my_lba: SECTORS - 1, alternate_lba: 1, entries_lba: SECTORS - 33,
            first_usable: 34, last_usable: SECTORS - 34, disk_guid: Guid([1; 16]), ..primary };
        let mut entries = alloc::vec![0; primary.entries_bytes()];
        for (i, first, last) in [(0, 34, 1025), (1, 1026, 2049), (2, 2050, 4000)] {
            let e = entry_mut(&mut entries, &primary, i).unwrap();
            e[..16].fill(7);
            e[16..32].fill(i as u8 + 1);
            set_entry_first_lba(e, first);
            set_entry_last_lba(e, last);
        }
        let mut bytes = alloc::vec![0; SECTORS as usize * SECTOR];
        for h in [&primary, &backup] {
            bytes[h.my_lba as usize * SECTOR..][..SECTOR].copy_from_slice(&h.render(&entries));
            bytes[h.entries_lba as usize * SECTOR..][..entries.len()].copy_from_slice(&entries);
        }
        Disk { bytes, left: usize::MAX }
    }
    /// What the kernel reads: the primary entries, without checksums.
    fn seen(d: &Disk) -> (u64, u64) {
        let e = &d.bytes[2 * SECTOR + 128..];
        (entry_first_lba(e), entry_last_lba(e))
    }

    const FROM: (u64, u64) = (1026, 2049);
    const TO: (u64, u64) = (1032, 2047);

    #[test]
    fn aligned_extent_stays_inside() {
        assert_eq!(aligned_extent(1026, 2049), Some(TO));
        assert_eq!(aligned_extent(393_250, 134_610_977), Some((393_256, 134_610_975)));
        assert_eq!(aligned_extent(1024, 2047), None);
        assert_eq!(aligned_extent(1026, 1040), None);
    }

    #[test]
    fn a_cut_at_any_write_is_settled_without_moving_what_is_seen() {
        let mut whole = disk();
        assert_eq!(settle(&mut whole, SECTORS, 1), Ok(false));
        move_partition(&mut whole, SECTORS, 1, FROM, TO).unwrap();
        assert_eq!(seen(&whole), TO);
        for (cut, wanted) in [(0, FROM), (1, FROM), (2, FROM), (3, TO)] {
            let mut d = Disk { left: cut, ..disk() };
            assert!(move_partition(&mut d, SECTORS, 1, FROM, TO).is_err());
            assert_eq!(seen(&d), wanted, "{cut}");
            for again in 0..2 {
                // The repair may be cut too.
                let mut e = Disk { left: again, ..d.clone() };
                let _ = settle(&mut e, SECTORS, 1);
                e.left = usize::MAX;
                settle(&mut e, SECTORS, 1).unwrap();
                assert_eq!(settle(&mut e, SECTORS, 1), Ok(false));
                assert_eq!(e.bytes, if wanted == TO { whole.bytes.clone() } else { disk().bytes }, "{cut} {again}");
            }
        }
    }

    #[test]
    fn refuses_anything_it_did_not_do() {
        let mut d = disk();
        assert!(move_partition(&mut d, SECTORS, 1, (1026, 2048), TO).is_err());
        assert!(move_partition(&mut d, SECTORS, 1, FROM, (1032, 2055)).is_err());
        assert_eq!(d.bytes, disk().bytes);
        d.bytes[(SECTORS as usize - 33) * SECTOR + 2 * 128 + 40] ^= 1; // another partition
        let before = d.bytes.clone();
        assert!(settle(&mut d, SECTORS, 1).is_err());
        assert_eq!(d.bytes, before);
    }
}
