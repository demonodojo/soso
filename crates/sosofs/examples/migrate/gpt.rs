//! Strict, read-only GPT validation for the offline image migration tool.
use super::Result;
use gptdisk::{self as gpt, Header, Guid, SECTOR};
use std::io::{Read, Seek, SeekFrom};

fn read_at<R: Read + Seek>(disk: &mut R, offset: u64, buf: &mut [u8]) -> Result<()> {
    disk.seek(SeekFrom::Start(offset)).and_then(|_| disk.read_exact(buf))
        .map_err(|e| format!("GPT read: {e}"))
}

fn read_table<R: Read + Seek>(disk: &mut R, sectors: u64, lba: u64)
    -> Result<(Header, Vec<u8>)> {
    let mut sec = [0u8; SECTOR];
    read_at(disk, lba.checked_mul(SECTOR as u64).ok_or("GPT offset overflow")?, &mut sec)?;
    let hdr = Header::parse(&sec).map_err(|e| e.to_string())?;
    let crc = u32::from_le_bytes(sec[16..20].try_into().unwrap());
    sec[16..20].fill(0);
    if gpt::crc32_ieee(&sec[..hdr.header_size as usize]) != crc {
        return Err("GPT header CRC mismatch".into());
    }
    // Bound allocations before calling entries_bytes(), even for a
    // deliberately corrupted entry size. No table may touch usable LBAs.
    if hdr.revision != 0x0001_0000 || hdr.entry_size > 4096
        || hdr.my_lba != lba || hdr.disk_guid.is_zero()
        || hdr.first_usable < 2 || hdr.first_usable > hdr.last_usable
        || hdr.last_usable >= sectors - 1 {
        return Err("unsupported or inconsistent GPT geometry".into());
    }
    let end = hdr.entries_lba.checked_add(hdr.entries_sectors())
        .ok_or("GPT table overflow")?;
    let valid = if lba == 1 {
        hdr.alternate_lba == sectors - 1 && hdr.entries_lba >= 2 && end <= hdr.first_usable
    } else {
        hdr.alternate_lba == 1 && hdr.entries_lba > hdr.last_usable && end <= lba
    };
    if !valid { return Err("GPT table overlaps usable space or header".into()); }
    let mut entries = vec![0u8; hdr.entries_bytes()];
    read_at(disk, hdr.entries_lba.checked_mul(SECTOR as u64).ok_or("GPT table offset overflow")?,
        &mut entries)?;
    if gpt::crc32_ieee(&entries) != u32::from_le_bytes(sec[88..92].try_into().unwrap()) {
        return Err("GPT entries CRC mismatch".into());
    }
    Ok((hdr, entries))
}

/// Return the byte offset and length of one explicitly selected partition.
/// Both GPT copies must be valid and agree. All used partitions are checked
/// for overlapping extents. Only the Linux filesystem data GUID used by
/// Soso is accepted; the SosoFS migration layer separately checks its format.
pub(super) fn partition_bounds<R: Read + Seek>(disk: &mut R, bytes: u64, number: usize)
    -> Result<(u64, u64)> {
    let linux = Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4").unwrap();
    bounds_typed(disk, bytes, number, linux, true)
}

/// Installed Soso images use partition 1 for the ESP.
pub(super) fn esp_bounds<R: Read + Seek>(disk: &mut R, bytes: u64) -> Result<(u64, u64)> {
    let esp = Guid::parse("C12A7328-F81F-11D2-BA4B-00A0C93EC93B").unwrap();
    bounds_typed(disk, bytes, 1, esp, false)
}

fn bounds_typed<R: Read + Seek>(disk: &mut R, bytes: u64, number: usize,
    kind: Guid, block_aligned: bool) -> Result<(u64, u64)> {
    if bytes % SECTOR as u64 != 0 || bytes / (SECTOR as u64) < 68 || number == 0 {
        return Err("invalid disk size or partition number".into());
    }
    let sectors = bytes / SECTOR as u64;
    let (a, entries) = read_table(disk, sectors, 1)?;
    let (b, backup) = read_table(disk, sectors, sectors - 1)?;
    if a.disk_guid != b.disk_guid || a.first_usable != b.first_usable
        || a.last_usable != b.last_usable || a.num_entries != b.num_entries
        || a.entry_size != b.entry_size || a.header_size != b.header_size
        || entries != backup {
        return Err("primary and backup GPT disagree".into());
    }
    if number > a.num_entries as usize { return Err("partition number out of range".into()); }
    let mut ranges: Vec<(u64, u64, Guid)> = Vec::new();
    for index in 0..a.num_entries as usize {
        let e = gpt::entry(&entries, &a, index).ok_or("missing GPT entry")?;
        if !gpt::entry_used(e) { continue; }
        let first = gpt::entry_first_lba(e);
        let last = gpt::entry_last_lba(e);
        let id = gpt::entry_unique(e);
        if first < a.first_usable || first > last || last > a.last_usable || id.is_zero()
            || ranges.iter().any(|&(f, l, other)| first <= l && f <= last || other == id) {
            return Err("invalid, overlapping or duplicate GPT partition".into());
        }
        ranges.push((first, last, id));
    }
    let e = gpt::entry(&entries, &a, number - 1).ok_or("missing GPT entry")?;
    if !gpt::entry_used(e) || gpt::entry_type(e) != kind {
        return Err("selected partition has the wrong GPT type".into());
    }
    let first = gpt::entry_first_lba(e);
    let len = gpt::entry_last_lba(e) - first + 1;
    let offset = first.checked_mul(SECTOR as u64).ok_or("partition offset overflow")?;
    let length = len.checked_mul(SECTOR as u64).ok_or("partition size overflow")?;
    if block_aligned && (offset % block_dev::BLOCK_SIZE as u64 != 0 || length % block_dev::BLOCK_SIZE as u64 != 0) {
        return Err("SosoFS partition must be block-aligned".into());
    }
    Ok((offset, length))
}

#[cfg(test)]
pub(super) fn fixture(overlap: bool) -> Vec<u8> {
    let sectors = 4096u64;
    let primary = Header {
        revision: 0x0001_0000, header_size: 92, my_lba: 1, alternate_lba: sectors - 1,
        first_usable: 34, last_usable: sectors - 34, disk_guid: Guid([1; 16]),
        entries_lba: 2, num_entries: 128, entry_size: 128,
    };
    let backup = Header { my_lba: sectors - 1, alternate_lba: 1,
        entries_lba: sectors - 33, ..primary };
    let mut entries = vec![0u8; primary.entries_bytes()];
    let linux = Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4").unwrap();
    for (index, first, last) in [(2, 64, 1087), (4, if overlap { 1024 } else { 2048 }, 3071)] {
        let e = gpt::entry_mut(&mut entries, &primary, index).unwrap();
        e[..16].copy_from_slice(&linux.0);
        e[16..32].copy_from_slice(&[index as u8; 16]);
        gpt::set_entry_first_lba(e, first);
        gpt::set_entry_last_lba(e, last);
    }
    let mut image = vec![0u8; sectors as usize * SECTOR];
    for h in [primary, backup] {
        let offset = h.my_lba as usize * SECTOR;
        image[offset..offset+SECTOR].copy_from_slice(&h.render(&entries));
        let offset = h.entries_lba as usize * SECTOR;
        image[offset..offset+entries.len()].copy_from_slice(&entries);
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn gpt_bounds_validate_both_copies_and_overlap() {
        let image = fixture(false);
        let len = image.len() as u64;
        assert_eq!(partition_bounds(&mut Cursor::new(&image), len, 3).unwrap(),
            (64 * 512, 1024 * 512));
        assert!(partition_bounds(&mut Cursor::new(&image), len, 1).is_err());
        assert!(partition_bounds(&mut Cursor::new(&image), len, 0).is_err());
        assert!(partition_bounds(&mut Cursor::new(&image), len, 129).is_err());
        assert!(partition_bounds(&mut Cursor::new(fixture(true)), len, 3).is_err());
        let mut bad = image.clone();
        bad[512 + 16] ^= 1;
        assert!(partition_bounds(&mut Cursor::new(bad), len, 3).is_err());
        let mut bad = image.clone();
        let last = bad.len() - SECTOR;
        bad[last + 16] ^= 1;
        assert!(partition_bounds(&mut Cursor::new(bad), len, 3).is_err());
        let mut bad = image;
        bad[2 * SECTOR + 1] ^= 1;
        assert!(partition_bounds(&mut Cursor::new(bad), len, 3).is_err());
    }
}


#[cfg(test)]
pub(super) fn fixture_with_esp() -> (Vec<u8>, usize) {
    let mut image = fixture(false);
    let primary = Header::parse(&image[SECTOR..2*SECTOR]).unwrap();
    let mut entries = image[2*SECTOR..2*SECTOR+primary.entries_bytes()].to_vec();
    let esp = gpt::entry_mut(&mut entries, &primary, 0).unwrap();
    esp[..16].copy_from_slice(&Guid::parse("C12A7328-F81F-11D2-BA4B-00A0C93EC93B").unwrap().0);
    esp[16..32].copy_from_slice(&[0x91; 16]);
    gpt::set_entry_first_lba(esp, 1088);
    gpt::set_entry_last_lba(esp, 2047);
    let backup = Header { my_lba: primary.alternate_lba, alternate_lba: 1,
        entries_lba: primary.alternate_lba - primary.entries_sectors(), ..primary };
    for h in [primary, backup] {
        let offset = h.my_lba as usize * SECTOR;
        image[offset..offset+SECTOR].copy_from_slice(&h.render(&entries));
        let offset = h.entries_lba as usize * SECTOR;
        image[offset..offset+entries.len()].copy_from_slice(&entries);
    }
    (image, 1088 * SECTOR)
}
