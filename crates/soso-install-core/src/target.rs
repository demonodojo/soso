//! What is on the disk before installing.
use crate::device::{Blocks, Fat};
use crate::plan::range_of;
use crate::{CHUNK, Disk, PER_BLOCK, Range, SECTOR};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use block_dev::BLOCK_SIZE;
use espfat_core::Volumen;
use gptdisk::{Guid, Header};
use sosofs::layout::{FormatMarker, format_marker};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// No partition table and no soso.
    Other,
    /// v11 or older.
    Classic,
    /// An installation that did not finish.
    Unfinished,
    V12,
    /// A conversion from v11 cut halfway.
    Converting,
    /// A soso format this version does not know: not ours to replace.
    Unknown,
}

/// Where the mark of an unfinished installation keeps the networks: the same
/// place as `DISK_RETIRE_NOTE_AT`.
pub const FENCE_NOTE: usize = BLOCK_SIZE + SECTOR;

pub struct Target {
    pub state: State,
    pub disk_guid: Option<Guid>,
    /// Models that can be kept.
    pub models: Option<Range>,
    /// Networks this disk knows. Read before the first write.
    pub wifi: String,
}

/// Partition table by its primary copy, as the kernel reads it.
pub(crate) fn table<D: Disk>(disk: &mut D) -> Option<(Header, Vec<u8>)> {
    let mut sec = [0u8; SECTOR];
    disk.read(1, &mut sec).ok()?;
    let hdr = Header::parse(&sec).ok()?;
    let len = hdr.entries_sectors() as usize * SECTOR;
    if len > CHUNK {
        return None;
    }
    let mut entries = vec![0u8; len];
    disk.read(hdr.entries_lba, &mut entries).ok()?;
    Some((hdr, entries))
}

pub fn inspect<D: Disk>(disk: &mut D) -> Target {
    let mut out = Target { state: State::Other, disk_guid: None, models: None, wifi: String::new() };
    let Some((hdr, entries)) = table(disk) else { return out };
    out.disk_guid = Some(hdr.disk_guid);
    let Some(root) = range_of(&hdr, &entries, 1) else { return out };
    let mut head = vec![0u8; 2 * BLOCK_SIZE];
    if root.sectors() < 2 * PER_BLOCK || disk.read(root.first, &mut head).is_err() {
        return out;
    }
    let (a, b) = (format_marker(&head[..BLOCK_SIZE]), format_marker(&head[BLOCK_SIZE..]));
    let any = |m| a == m || b == m;
    out.state = if any(FormatMarker::UnknownSosofs) {
        State::Unknown
    } else if any(FormatMarker::Migrating) {
        State::Converting
    } else if any(FormatMarker::Permissions12) {
        State::V12
    } else if a == FormatMarker::Legacy11 || b == FormatMarker::Legacy11 {
        State::Classic
    } else if a == FormatMarker::Legacy10 {
        State::Unfinished
    } else {
        State::Other
    };
    if matches!(out.state, State::Other | State::Unknown) {
        return out;
    }
    out.models = range_of(&hdr, &entries, 2)
        .filter(|p| models_used(disk, *p).is_some_and(|used| used <= p.sectors()));
    // The boot partition first: it is the copy the kernel uses. It may be
    // damaged, and then the root still has one.
    out.wifi = range_of(&hdr, &entries, 0).map(|esp| esp_wifi(disk, esp)).unwrap_or_default();
    if out.wifi.is_empty() && out.state == State::Unfinished {
        let note = &head[FENCE_NOTE..];
        out.wifi = clean(&note[..note.iter().position(|&b| b == 0).unwrap_or(note.len())]);
    }
    if out.wifi.is_empty() {
        out.wifi = root_wifi(disk, root).unwrap_or_default();
    }
    out
}

fn clean(raw: &[u8]) -> String {
    let nets = soso_red_core::wifi::parsear_redes(core::str::from_utf8(raw).unwrap_or(""));
    soso_red_core::wifi::formatear_redes(&nets)
}

pub(crate) fn esp_wifi<D: Disk>(disk: &mut D, part: Range) -> String {
    let mut raw = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let read = Volumen::abrir(Fat { disk, part }).and_then(|mut v| {
        v.leer_en(&[], b"SOSOWIFI", b"TXT", &mut buf, &mut |_, part| {
            if raw.len() < BLOCK_SIZE {
                raw.extend_from_slice(&part[..part.len().min(BLOCK_SIZE)]);
            }
            Ok(())
        })
    });
    if read.is_ok() { clean(&raw) } else { String::new() }
}

fn root_wifi<D: Disk>(disk: &mut D, part: Range) -> Option<String> {
    const PATH: &str = "/etc/wifi.conf";
    let raw = sosofs::image::read_config(Blocks::new(disk, part), PATH, BLOCK_SIZE).ok()?;
    Some(clean(&raw))
}

/// Sectors in use by a models partition, from its catalogue.
pub(crate) fn models_used<D: Disk>(disk: &mut D, part: Range) -> Option<u64> {
    const PER: u64 = (sosomfs::BLOCK_SIZE / SECTOR) as u64;
    let mut block = vec![0u8; sosomfs::BLOCK_SIZE];
    let mut best: Option<sosomfs::Superblock> = None;
    for slot in 0..sosomfs::SUPERBLOCK_SLOTS {
        if (slot + 1) * PER > part.sectors() || disk.read(part.first + slot * PER, &mut block).is_err() {
            continue;
        }
        if let Ok(sb) = sosomfs::parse_superblock(&block)
            && best.as_ref().is_none_or(|b| sb.generation > b.generation)
        {
            best = Some(sb);
        }
    }
    let sb = best?;
    if sb.catalog_blocks == 0 || sb.catalog_blocks > 256 {
        return None;
    }
    let end = sb.catalog_bucket_root.checked_add(sb.catalog_blocks)?.checked_mul(PER)?;
    if end > part.sectors() {
        return None;
    }
    let mut raw = vec![0u8; sb.catalog_blocks as usize * sosomfs::BLOCK_SIZE];
    for (i, chunk) in raw.chunks_mut(CHUNK).enumerate() {
        let at = part.first + sb.catalog_bucket_root * PER + (i * CHUNK / SECTOR) as u64;
        disk.read(at, chunk).ok()?;
    }
    let catalog = sosomfs::Catalog::parse(&raw).ok()?;
    sosomfs::next_free_lba(&sb, &catalog).checked_mul(PER)
}
