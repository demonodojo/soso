//! Where each partition goes.
use crate::{Disk, Failure, PER_BLOCK, SECTOR};
use alloc::vec;
use gptdisk::{Guid, Header, NewPart};

const MIB: u64 = 2048;
/// Boot partition: the active kernel, the retained one and the staged one, 64
/// MiB each, with room to spare. FAT32 with 4 KiB clusters needs over 256 MiB.
pub const ESP_SECTORS: u64 = 512 * MIB;
/// Backup header and entries.
const TAIL: u64 = 33;

/// First and last sector, both included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub first: u64,
    pub last: u64,
}

impl Range {
    pub fn sectors(&self) -> u64 {
        self.last - self.first + 1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub esp: Range,
    pub root: Range,
    pub models: Option<Range>,
    /// `models` is the partition of the previous installation, left as it is.
    pub keep_models: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanError {
    /// Sectors the disk would need.
    DiskTooSmall(u64),
    /// The kept models leave less than the system needs before them.
    ModelsInTheWay,
}

/// Room for the system: what the live uses, half as much again and 512 MiB, so
/// that an update can stage its files next to the ones in use.
fn root_minimum(used: u64) -> u64 {
    (used + used / 2 + 512 * MIB).next_multiple_of(MIB)
}

/// `keep`: models partition to preserve. `new_models`: sectors of models that
/// would be copied otherwise.
pub fn plan(disk_sectors: u64, root_used: u64, keep: Option<Range>, new_models: u64) -> Result<Layout, PlanError> {
    let esp = Range { first: MIB, last: MIB + ESP_SECTORS - 1 };
    let start = esp.last + 1;
    let need = root_minimum(root_used);
    let end = disk_sectors.saturating_sub(TAIL); // first sector of the backup table
    if let Some(models) = keep {
        let stop = models.first / PER_BLOCK * PER_BLOCK;
        if stop < start + need || models.last >= end {
            return Err(PlanError::ModelsInTheWay);
        }
        return Ok(Layout { esp, root: Range { first: start, last: stop - 1 }, models: Some(models), keep_models: true });
    }
    let models_need = new_models.next_multiple_of(MIB).max(MIB);
    if end < start + need + models_need {
        return Err(PlanError::DiskTooSmall(start + need + models_need + TAIL));
    }
    // A quarter of the disk for the system, up to 64 GiB; the rest, models.
    let root = (disk_sectors / 4).min(gptdisk::MAX_ROOT_SECTORS).max(need).min(end - start - models_need) / MIB * MIB;
    let first = start + root;
    let last = first + (end - first) / PER_BLOCK * PER_BLOCK - 1;
    Ok(Layout { esp, root: Range { first: start, last: first - 1 }, models: Some(Range { first, last }), keep_models: false })
}

pub(crate) fn range_of(hdr: &Header, entries: &[u8], i: usize) -> Option<Range> {
    let e = gptdisk::entry(entries, hdr, i).filter(|e| gptdisk::entry_used(e))?;
    let r = Range { first: gptdisk::entry_first_lba(e), last: gptdisk::entry_last_lba(e) };
    (r.first >= 2 && r.last >= r.first).then_some(r)
}

/// Backup first, primary header last. Returns the GUID of the boot partition.
pub(crate) fn write_table<T: Disk>(disk: &mut T, layout: &Layout, rng: &mut gptdisk::Rng) -> Result<Guid, Failure> {
    const FAILED: Failure = "no pude escribir la tabla de particiones";
    let esp_type = Guid::parse(gptdisk::T_ESP).ok_or(FAILED)?;
    let linux = Guid::parse(gptdisk::T_LINUX).ok_or(FAILED)?;
    let esp_guid = rng.guid();
    let part = |kind, unique, r: Range, name| Some(NewPart { kind, unique, first: r.first, last: r.last, name });
    let parts = [
        part(esp_type, esp_guid, layout.esp, "arranque"),
        part(linux, rng.guid(), layout.root, "soso"),
        layout.models.and_then(|m| part(linux, rng.guid(), m, "modelos")),
    ];
    let mut entries = vec![0u8; gptdisk::NEW_ENTRIES_BYTES];
    let (hdr, places) = gptdisk::new_table(disk.sectors(), rng.guid(), &parts, &mut entries).map_err(|_| FAILED)?;
    let mut mbr = [0u8; SECTOR];
    gptdisk::protective_mbr_fix(&mut mbr, disk.sectors());
    let backup = gptdisk::render_backup(&hdr, &entries, &places);
    let primary = gptdisk::render_primary(&hdr, &entries, &places);
    let mut put = |lba, data: &[u8]| disk.write(lba, data).map_err(|_| FAILED);
    put(places.backup_entries_lba, &entries)?;
    put(places.backup_header_lba, &backup)?;
    put(places.primary_entries_lba, &entries)?;
    put(0, &mbr)?;
    put(places.primary_header_lba, &primary)?;
    disk.flush().map_err(|_| FAILED)?;
    Ok(esp_guid)
}

/// The same demands the kernel makes before accepting a v12 root.
pub(crate) fn verify_table<T: Disk>(disk: &mut T, layout: &Layout) -> Result<(), Failure> {
    const WRONG: Failure = "la tabla de particiones no se lee como se escribió";
    let sectors = disk.sectors();
    let mut read = |lba| {
        let mut sec = [0u8; SECTOR];
        disk.read(lba, &mut sec).ok()?;
        let hdr = gptdisk::validate_header(&sec, sectors, lba).ok()?;
        let mut entries = vec![0u8; hdr.entries_sectors() as usize * SECTOR];
        disk.read(hdr.entries_lba, &mut entries).ok()?;
        gptdisk::validate_entries(&sec, &hdr, &entries).ok()?;
        Some((hdr, entries))
    };
    let (a, ea) = read(1).ok_or(WRONG)?;
    let (b, eb) = read(sectors - 1).ok_or(WRONG)?;
    gptdisk::validate_mirror(&a, &ea, &b, &eb).map_err(|_| WRONG)?;
    let same = range_of(&a, &ea, 0) == Some(layout.esp)
        && range_of(&a, &ea, 1) == Some(layout.root)
        && range_of(&a, &ea, 2) == layout.models;
    if same { Ok(()) } else { Err(WRONG) }
}
