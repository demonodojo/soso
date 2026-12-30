//! Disco live: lee particiones GPT (1=ESP, 2=sosofs, 3=sosomfs; p4 SOSOINSTALL la ignora) sobre un disco 512 B/LBA.
//!
//! Backend: USB mass storage, NVMe (dual-boot en disco dedicado), o virtio-blk0
//! (QEMU `SOSO_QEMU_LIVE`).

use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::{Mutex, Once};

const SECTOR: usize = 512;
const GPT_HDR_LBA: u64 = 1;
const GPT_PARTS_LBA: u64 = 2;
const NVME_SLOTS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveBackend {
    Virtio0,
    Usb,
    Nvme(u8),
}

impl LiveBackend {
    pub(crate) fn nvme_slot(self) -> Option<usize> {
        match self { Self::Nvme(slot) => Some(slot as usize), _ => None }
    }
}

/// NVMe slot of the disk selected at boot (its GPT carries our root). Native OTA
/// addresses this controller only, wherever the firmware enumerated it.
#[allow(dead_code)]
pub(crate) fn nvme_root_slot() -> Option<usize> { backend().and_then(LiveBackend::nvme_slot) }

/// Another NVMe disk also carries a SosoFS root. Discovery takes the first one
/// it finds, so a new native transaction must not start until that is resolved.
#[cfg(feature = "v12-ota")]
fn another_nvme_root() -> bool {
    let Some(root) = nvme_root_slot() else { return true; };
    (0..2usize).filter(|&slot| slot != root && super::nvme::present_slot(slot)).any(|slot| {
        let backend = LiveBackend::Nvme(slot as u8);
        read_gpt_entries(backend, false).and_then(|table| parse_entry(&table, 1, backend))
            .is_some_and(|part| partition_sosofs_state(&part).0)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LivePart {
    backend: LiveBackend,
    first_lba: u64,
    sectors: u64,
    /// GUID único de la partición (bytes 16..32 de la entrada GPT). Identifica
    /// **esta** ESP: `soso-install` genera GUID nuevos al clonar, así que sirve
    /// para distinguir el original de la copia.
    guid: gptdisk::Guid,
}

/// Índices en la tabla GPT del live (particiones 1=ESP, 2=root, 3=modelos, 4=install).
pub const GPT_ESP: usize = 0;
pub const GPT_ROOT: usize = 1;
pub const GPT_MODELS: usize = 2;
pub const GPT_INSTALL: usize = 3;

static LIVE_BACKEND: Once<Option<LiveBackend>> = Once::new();
static LIVE_ESP: Mutex<Option<LivePart>> = Mutex::new(None);
static LIVE_ROOT: Mutex<Option<LivePart>> = Mutex::new(None);
static LIVE_MODELS: Mutex<Option<LivePart>> = Mutex::new(None);
static GPT_RELOADS: AtomicU64 = AtomicU64::new(0);
// Sticky from discovery, before any FAT provisioning or root mount.
static PROTECTED_ROOT: AtomicBool = AtomicBool::new(false);

pub(crate) fn protected_root() -> bool {
    PROTECTED_ROOT.load(Ordering::Acquire)
}

/// The boot disk is a live medium: a USB stick, or virtio standing in for one.
/// What is installed on a machine is always on NVMe.
pub(crate) fn live_medium() -> bool {
    matches!(backend(), Some(LiveBackend::Usb | LiveBackend::Virtio0))
}

/// Legacy geometry, partition and absolute-sector writers must obey the
/// discovery-time fence even before native mount succeeds.
fn legacy_writes_blocked() -> bool {
    protected_root() || super::updslot::native_layout_detected()
        || crate::task::v12_io::root_test()
}

pub fn init() {
    crate::drivers::usb_storage::rescan();
    if try_backend(LiveBackend::Usb).is_some() {
        return;
    }
    for slot in 0..NVME_SLOTS {
        if crate::drivers::nvme::present_slot(slot) {
            if try_backend(LiveBackend::Nvme(slot as u8)).is_some() {
                return;
            }
        }
    }
    let _ = try_backend(LiveBackend::Virtio0);
    if !active() {
        crate::println!("live: sin GPT sosofs (USB/NVMe/virtio); solo kernel-shell");
        register_log_esp();
    }
}

/// Sin live montado no había dónde dejar el log: `fatlog` se apagaba porque
/// `active()` era falso, y en una placa sin puerto serie eso deja el arranque
/// sin ningún canal legible. Pero la ESP es la partición 1 y el root la 2 — son
/// independientes. Si el pendrive se lee, el log puede ir a su ESP igualmente.
///
/// Sólo se mira el USB a propósito: es donde existe `SOSOLOG.TXT`, y así no hay
/// forma de acabar escribiendo en la ESP del disco interno.
fn register_log_esp() {
    let backend = LiveBackend::Usb;
    let Some(ents) = read_gpt_entries(backend, true) else {
        return;
    };
    let Some(esp) = parse_entry(&ents, 0, backend) else {
        return;
    };
    crate::println!(
        "live: sin root, pero hay ESP en {backend:?} LBA {} — el log de arranque va ahí",
        esp.first_lba
    );
    *LIVE_ESP.lock() = Some(esp);
}

/// Lee la cabecera GPT y las 4 primeras entradas. Con `quiet` no imprime nada
/// (el respaldo de log reintenta sobre un backend que ya se quejó una vez).
fn read_gpt_entries(backend: LiveBackend, quiet: bool) -> Option<[u8; SECTOR * 4]> {
    // Antes cada paso devolvía None en silencio: «no hay GPT» y «no pude leer»
    // se veían igual en pantalla, que es lo que escondió durante todo un arranque
    // un pendrive perfectamente detectado pero con capacidad falsa.
    let mut hdr = [0u8; SECTOR];
    if sector_reader(backend, GPT_HDR_LBA, &mut hdr).is_err() {
        if !quiet {
            crate::println!("live: {backend:?}: no pude leer la LBA {GPT_HDR_LBA} (cabecera GPT)");
        }
        return None;
    }
    if &hdr[0..8] != b"EFI PART" {
        if !quiet {
            crate::println!(
                "live: {backend:?}: LBA {GPT_HDR_LBA} sin firma «EFI PART» (empieza por {:02x?})",
                &hdr[0..8]
            );
        }
        return None;
    }
    let mut ents = [0u8; SECTOR * 4];
    for i in 0..4usize {
        let mut sec = [0u8; SECTOR];
        if sector_reader(backend, GPT_PARTS_LBA + i as u64, &mut sec).is_err() {
            if !quiet {
                crate::println!("live: {backend:?}: no pude leer la tabla de particiones");
            }
            return None;
        }
        ents[i * SECTOR..(i + 1) * SECTOR].copy_from_slice(&sec);
    }
    Some(ents)
}

/// Strict geometry validation for v12 admission. Unlike
/// legacy recovery discovery, require both complete GPT copies to agree.
/// Never repair or publish geometry from this path.
fn backend_sectors(backend: LiveBackend) -> Option<u64> {
    match backend {
        LiveBackend::Virtio0 => crate::drivers::virtio_blk::capacity_sectors(),
        LiveBackend::Usb => crate::drivers::usb_storage::sector_count(),
        LiveBackend::Nvme(slot) => {
            let size = crate::drivers::nvme::lba_size_slot(slot as usize)?;
            if !matches!(size, 512 | 4096) { return None; }
            crate::drivers::nvme::capacity_lba_slot(slot as usize)?.checked_mul((size / SECTOR) as u64)
        }
    }
}

fn read_certified_table(backend: LiveBackend, sectors: u64, lba: u64)
    -> Result<(gptdisk::Header, alloc::vec::Vec<u8>), &'static str> {
    let mut sec = [0u8; SECTOR];
    sector_reader(backend, lba, &mut sec).map_err(|_| "GPT header read failed")?;
    let hdr = gptdisk::validate_header(&sec, sectors, lba).map_err(|_| "GPT header/geometry invalid")?;
    let len = usize::try_from(hdr.entries_sectors()).ok().and_then(|n| n.checked_mul(SECTOR))
        .ok_or("GPT entries size overflow")?;
    let mut entries = alloc::vec::Vec::new();
    entries.try_reserve_exact(len).map_err(|_| "GPT entries allocation failed")?;
    entries.resize(len, 0);
    for (i, chunk) in entries.chunks_mut(32 * SECTOR).enumerate() {
        let start = hdr.entries_lba.checked_add((i as u64) * 32).ok_or("GPT entries LBA overflow")?;
        range_reader(backend, start, chunk).map_err(|_| "GPT entries read failed")?;
    }
    gptdisk::validate_entries(&sec, &hdr, &entries).map_err(|_| "GPT entries CRC/partition invalid")?;
    Ok((hdr, entries))
}

/// Return whether the validated disk is also the narrow synthetic
/// ring3 fixture layout: p2 alone, no ESP/models, on a controller whose
/// raw access is already blocked by the root-test guard.
pub(crate) fn validate_v12_geometry(root: &LiveRootDev) -> Result<bool, &'static str> {
    validate_v12_partition(root, Admission::Any, true).map(|(_, fixture)| fixture)
}

/// What a v12 root is admitted as, besides having a coherent table.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Admission {
    Any,
    #[cfg_attr(not(feature = "v12-installed-root"), allow(dead_code))]
    Installed,
    #[cfg_attr(not(feature = "v12-installed-root"), allow(dead_code))]
    Live,
}

/// `aligned` is false only for the v11 root that a conversion will move first.
fn validate_v12_partition(root: &LiveRootDev, admission: Admission, aligned: bool) -> Result<(LivePart,bool), &'static str> {
    let part = root.part().ok_or("missing cached root")?;
    let sectors = backend_sectors(root.backend).ok_or("unknown disk capacity")?;
    let final_lba = sectors.checked_sub(1).ok_or("empty disk")?;
    let (a, entries) = read_certified_table(root.backend, sectors, 1)?;
    let (b, backup) = read_certified_table(root.backend, sectors, final_lba)?;
    gptdisk::validate_mirror(&a, &entries, &b, &backup).map_err(|_| "GPT copies disagree")?;
    if a.num_entries as usize <= GPT_ROOT { return Err("GPT root index absent"); }
    let entry = gptdisk::entry(&entries, &a, GPT_ROOT).ok_or("GPT root entry absent")?;
    let linux = gptdisk::Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4").ok_or("invalid Linux GUID")?;
    if !gptdisk::entry_used(entry) || gptdisk::entry_type(entry) != linux { return Err("GPT root type invalid"); }
    let first = gptdisk::entry_first_lba(entry);
    let count = gptdisk::entry_last_lba(entry).checked_sub(first)
        .and_then(|n| n.checked_add(1)).ok_or("GPT root range overflow")?;
    let per_block = (BLOCK_SIZE / SECTOR) as u64;
    if aligned && (first % per_block != 0 || count % per_block != 0) || count < 2 * per_block {
        return Err("GPT root is not block aligned");
    }
    if part.first_lba != first || part.sectors != count || part.guid != gptdisk::entry_unique(entry) {
        return Err("GPT root changed since discovery");
    }
    let fixture = gptdisk::used_count(&entries, &a) == 1
        && matches!(root.backend, LiveBackend::Virtio0 | LiveBackend::Nvme(0));
    if admission != Admission::Any {
        // Installed is NVMe only, in any slot: the raw disk ABI already protects
        // this controller for mounted v12, and its flush is a real NVMe command.
        let expected = match admission {
            Admission::Live => live_medium(),
            _ => root.backend.nvme_slot().is_some(),
        };
        if !expected || fixture {
            return Err("unsupported v12 backend/layout");
        }
        let esp = gptdisk::entry(&entries, &a, GPT_ESP).ok_or("missing ESP entry")?;
        let esp_type = gptdisk::Guid::parse("C12A7328-F81F-11D2-BA4B-00A0C93EC93B")
            .ok_or("invalid ESP GUID")?;
        if !gptdisk::entry_used(esp) || gptdisk::entry_type(esp) != esp_type {
            return Err("installed ESP type invalid");
        }
        let cached = current_part(GPT_ESP).ok_or("missing cached ESP")?;
        if cached.backend != part.backend || cached.first_lba != gptdisk::entry_first_lba(esp)
            || cached.first_lba.checked_add(cached.sectors).and_then(|n| n.checked_sub(1)) != Some(gptdisk::entry_last_lba(esp))
            || cached.guid != gptdisk::entry_unique(esp) {
            return Err("ESP changed since discovery");
        }
        // GPT bit 60 is the read-only attribute for basic data partitions.
        let attr = u64::from_le_bytes(entry[48..56].try_into().map_err(|_| "invalid root attributes")?);
        if attr & (1u64 << 60) != 0 { return Err("root partition is read-only"); }
    }
    Ok((part, fixture))
}

fn try_backend(backend: LiveBackend) -> Option<()> {
    let ents = read_gpt_entries(backend, false)?;
    let p1 = parse_entry(&ents, 0, backend);
    let Some(p2) = parse_entry(&ents, 1, backend) else {
        crate::println!("live: {backend:?}: GPT sin partición 2");
        return None;
    };
    let p3 = parse_entry(&ents, 2, backend);
    let (recognized, protected) = partition_sosofs_state(&p2);
    // Missing models must not cause a protected root to disappear from
    // device discovery. Legacy layouts retain their original requirement.
    if p3.is_none() && !protected {
        crate::println!("live: {backend:?}: GPT sin partición 3 (imagen live incompleta)");
        return None;
    }
    if !recognized {
        crate::println!(
            "live: {backend:?}: sin raíz SosoFS reconocible en la LBA {} (partición 2)",
            p2.first_lba
        );
        return None;
    }
    crate::println!(
        "live: GPT backend={backend:?} root LBA {} ({} MiB) models LBA {} ({} MiB)",
        p2.first_lba,
        p2.sectors.saturating_mul(SECTOR as u64) / (1024 * 1024),
        p3.map_or(0, |p| p.first_lba),
        p3.map_or(0, |p| p.sectors.saturating_mul(SECTOR as u64) / (1024 * 1024))
    );
    if protected {
        PROTECTED_ROOT.store(true, Ordering::Release);
    }
    LIVE_BACKEND.call_once(|| Some(backend));
    if let Some(esp) = p1 {
        *LIVE_ESP.lock() = Some(esp);
    }
    *LIVE_ROOT.lock() = Some(p2);
    *LIVE_MODELS.lock() = p3;
    GPT_RELOADS.fetch_add(1, Ordering::Relaxed);
    Some(())
}

fn parse_entry(table: &[u8], index: usize, backend: LiveBackend) -> Option<LivePart> {
    let off = index * 128;
    let ent = table.get(off..off + 128)?;
    // GUID type all-zero => partición vacía
    if ent[0..16].iter().all(|&b| b == 0) {
        return None;
    }
    let first = u64::from_le_bytes(ent[32..40].try_into().ok()?);
    let last = u64::from_le_bytes(ent[40..48].try_into().ok()?);
    if last < first {
        return None;
    }
    let mut guid = [0u8; 16];
    guid.copy_from_slice(ent.get(16..32)?);
    Some(LivePart {
        backend,
        first_lba: first,
        sectors: last.checked_sub(first)?.checked_add(1)?,
        guid: gptdisk::Guid(guid),
    })
}

fn partition_sosofs_state(part: &LivePart) -> (bool, bool) {
    let mut first = [0u8; SECTOR];
    let mut second = [0u8; SECTOR];
    let first_ok = part.read_sectors(0, &mut first).is_ok();
    let second_ok = part.read_sectors((BLOCK_SIZE / SECTOR) as u64, &mut second).is_ok();
    // A readable protected marker is enough to reserve the disk. Failed
    // reads cannot be mistaken for an otherwise valid legacy slot pair.
    if first_ok && sosofs::layout::protects_against_reinitialization(&first)
        || second_ok && sosofs::layout::protects_against_reinitialization(&second) {
        return (true, true);
    }
    (first_ok && second_ok && sosofs::layout::reserves_gpt_root(&first, &second), false)
}

fn sector_reader(backend: LiveBackend, lba: u64, buf: &mut [u8; SECTOR]) -> Result<(), ()> {
    match backend {
        LiveBackend::Virtio0 => crate::drivers::virtio_blk::read_sector(lba, buf).map_err(|_| ()),
        LiveBackend::Usb => crate::drivers::usb_storage::read_sector(lba, buf).map_err(|_| ()),
        LiveBackend::Nvme(slot) => nvme_read_sector(slot, lba, buf),
    }
}

fn range_reader(backend: LiveBackend, lba: u64, buf: &mut [u8]) -> Result<(), ()> {
    if buf.is_empty() {
        return Ok(());
    }
    if buf.len() % SECTOR != 0 {
        return Err(());
    }
    match backend {
        LiveBackend::Virtio0 => crate::drivers::virtio_blk::read_sectors(lba, buf).map_err(|_| ()),
        LiveBackend::Usb => crate::drivers::usb_storage::read_sectors(lba, buf).map_err(|_| ()),
        LiveBackend::Nvme(slot) => nvme_read_sectors(slot, lba, buf),
    }
}

/// GPT y `sgdisk` usan LBA de 512 B; el namespace NVMe puede ser 512 o 4096 B.
fn nvme_read_sector(slot: u8, gpt_lba: u64, buf: &mut [u8; SECTOR]) -> Result<(), ()> {
    let slot = slot as usize;
    let lba_size = crate::drivers::nvme::lba_size_slot(slot).ok_or(())?;
    match lba_size {
        512 => crate::drivers::nvme::read_lba_slot(slot, gpt_lba, buf).map_err(|_| ()),
        4096 => {
            let nvme_lba = gpt_lba / 8;
            let off = (gpt_lba % 8) as usize * SECTOR;
            let mut page = [0u8; 4096];
            crate::drivers::nvme::read_lba_slot(slot, nvme_lba, &mut page).map_err(|_| ())?;
            buf.copy_from_slice(&page[off..off + SECTOR]);
            Ok(())
        }
        _ => {
            crate::println!("live: NVMe slot {slot} LBA {lba_size} B no soportado (solo 512/4096)");
            Err(())
        }
    }
}

fn nvme_read_sectors(slot: u8, gpt_lba: u64, buf: &mut [u8]) -> Result<(), ()> {
    crate::drivers::raw_disk::nvme_read_512_range(slot as usize, gpt_lba, buf).map_err(|_| ())
}

fn range_writer(backend: LiveBackend, lba: u64, buf: &[u8]) -> Result<(), ()> {
    if buf.is_empty() {
        return Ok(());
    }
    if buf.len() % SECTOR != 0 {
        return Err(());
    }
    match backend {
        LiveBackend::Virtio0 => {
            for (i, chunk) in buf.chunks(SECTOR).enumerate() {
                let sec: &[u8; SECTOR] = chunk.try_into().map_err(|_| ())?;
                crate::drivers::virtio_blk::write_sector(lba + i as u64, sec).map_err(|_| ())?;
            }
            Ok(())
        }
        LiveBackend::Usb => crate::drivers::usb_storage::write_sectors(lba, buf).map_err(|_| ()),
        LiveBackend::Nvme(slot) => nvme_write_sectors(slot, lba, buf),
    }
}

fn nvme_write_sectors(slot: u8, gpt_lba: u64, buf: &[u8]) -> Result<(), ()> {
    crate::drivers::raw_disk::nvme_write_512_range(slot as usize, gpt_lba, buf).map_err(|_| ())
}

fn nvme_write_sector(slot: u8, gpt_lba: u64, buf: &[u8; SECTOR]) -> Result<(), BlockError> {
    let slot = slot as usize;
    let lba_size = crate::drivers::nvme::lba_size_slot(slot).ok_or(BlockError::Io)?;
    match lba_size {
        512 => crate::drivers::nvme::write_lba_slot(slot, gpt_lba, buf).map_err(|_| BlockError::Io),
        4096 => {
            let nvme_lba = gpt_lba / 8;
            let off = (gpt_lba % 8) as usize * SECTOR;
            let mut page = [0u8; 4096];
            crate::drivers::nvme::read_lba_slot(slot, nvme_lba, &mut page).map_err(|_| BlockError::Io)?;
            page[off..off + SECTOR].copy_from_slice(buf);
            crate::drivers::nvme::write_lba_slot(slot, nvme_lba, &page).map_err(|_| BlockError::Io)
        }
        _ => {
            crate::println!("live: NVMe slot {slot} LBA {lba_size} B no soportado (solo 512/4096)");
            Err(BlockError::Io)
        }
    }
}

impl LivePart {
    fn checked_lba(&self, lba: u64, len: usize) -> Result<u64, BlockError> {
        if len % SECTOR != 0 { return Err(BlockError::OutOfRange); }
        gptdisk::checked_partition_lba(self.first_lba, self.sectors, lba, (len / SECTOR) as u64)
            .ok_or(BlockError::OutOfRange)
    }

    fn read_sectors(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let start = self.checked_lba(lba, buf.len())?;
        range_reader(self.backend, start, buf).map_err(|_| BlockError::Io)
    }

    fn write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        if legacy_writes_blocked() { return Err(BlockError::Io); }
        let start = self.checked_lba(lba, buf.len())?;
        range_writer(self.backend, start, buf).map_err(|_| BlockError::Io)
    }
}

fn current_part(entry_index: usize) -> Option<LivePart> {
    match entry_index {
        GPT_ESP => *LIVE_ESP.lock(),
        GPT_ROOT => *LIVE_ROOT.lock(),
        GPT_MODELS => *LIVE_MODELS.lock(),
        GPT_INSTALL => None,
        _ => None,
    }
}

/// Relee la GPT y sustituye la geometría en RAM. Llamar solo tras un
/// cambio GPT confirmado (resize/recovery), no en el camino de datos.
pub fn refresh_geometry() -> bool {
    if legacy_writes_blocked() { return false; }
    let Some(backend) = backend() else {
        return false;
    };
    let Some(ents) = read_gpt_entries(backend, true) else {
        return false;
    };
    if let Some(esp) = parse_entry(&ents, GPT_ESP, backend) {
        *LIVE_ESP.lock() = Some(esp);
    }
    *LIVE_ROOT.lock() = parse_entry(&ents, GPT_ROOT, backend);
    *LIVE_MODELS.lock() = parse_entry(&ents, GPT_MODELS, backend);
    GPT_RELOADS.fetch_add(1, Ordering::Relaxed);
    LIVE_ROOT.lock().is_some()
}

/// Recargas de la tabla GPT (arranque + refresh explícito). Diagnóstico B6.
#[allow(dead_code)]
pub fn gpt_reloads() -> u64 {
    GPT_RELOADS.load(Ordering::Relaxed)
}

/// Sectores de una partición cacheada (sin releer GPT).
pub fn cached_part_sectors(entry_index: usize) -> Option<u64> {
    current_part(entry_index).map(|p| p.sectors)
}

pub fn backend() -> Option<LiveBackend> {
    LIVE_BACKEND.get().copied().flatten()
}

/// Virtio y NVMe: flush de protocolo. USB: solo si SYNCHRONIZE CACHE(10)
/// contestó al enumerar.
pub fn backend_supports_durable_flush() -> bool {
    match backend() {
        Some(LiveBackend::Virtio0) => true,
        Some(LiveBackend::Usb) => crate::drivers::usb_storage::supports_durable_flush(),
        Some(LiveBackend::Nvme(_)) => true,
        None => false,
    }
}

/// Lee un sector LBA 512 B del disco GPT (cabecera, MBR, datos de particiones).
pub fn disk_read_sector(lba: u64, buf: &mut [u8; SECTOR]) -> Result<(), BlockError> {
    let backend = backend().ok_or(BlockError::Io)?;
    sector_reader(backend, lba, buf).map_err(|_| BlockError::Io)
}

/// Escribe un sector LBA 512 B del disco GPT.
#[allow(dead_code)]
pub fn disk_write_sector(lba: u64, buf: &[u8; SECTOR]) -> Result<(), BlockError> {
    disk_write_sector_nosync(lba, buf)?;
    disk_flush()
}

/// Escritura sin barrera. El resize agrupa el `disk_flush` al final del slide.
pub fn disk_write_sector_nosync(lba: u64, buf: &[u8; SECTOR]) -> Result<(), BlockError> {
    if legacy_writes_blocked() { return Err(BlockError::Io); }
    let backend = backend().ok_or(BlockError::Io)?;
    match backend {
        LiveBackend::Virtio0 => {
            crate::drivers::virtio_blk::write_sector_nosync(lba, buf).map_err(|_| BlockError::Io)
        }
        LiveBackend::Usb => {
            crate::drivers::usb_storage::write_sector(lba, buf).map_err(|_| BlockError::Io)
        }
        LiveBackend::Nvme(slot) => nvme_write_sector(slot, lba, buf),
    }
}

pub fn disk_flush() -> Result<(), BlockError> {
    match backend() {
        Some(LiveBackend::Virtio0) => {
            crate::drivers::virtio_blk::flush().map_err(|_| BlockError::Io)
        }
        Some(LiveBackend::Usb) => {
            crate::drivers::usb_storage::flush().map_err(|_| BlockError::Io)
        }
        Some(LiveBackend::Nvme(slot)) => {
            crate::drivers::nvme::flush_slot(slot as usize).map_err(|_| BlockError::Io)
        }
        None => Err(BlockError::Io),
    }
}

/// Copia `len` sectores dentro del disco (mismo backend), de atrás hacia delante.
#[allow(dead_code)]
pub fn disk_slide_sectors(src_lba: u64, dst_lba: u64, sectors: u64) -> Result<(), BlockError> {
    if sectors == 0 {
        return Ok(());
    }
    if dst_lba <= src_lba {
        return Err(BlockError::Io);
    }
    let mut sec = [0u8; SECTOR];
    for i in (0..sectors).rev() {
        disk_read_sector(src_lba + i, &mut sec)?;
        disk_write_sector(dst_lba + i, &sec)?;
    }
    Ok(())
}

pub struct LiveRootDev {
    backend: LiveBackend,
}

/// A pinned root-only capability. It cannot be constructed from arbitrary
/// LBAs or used to write the ESP, GPT or models. The legacy device paths
/// retain their root_test guards.
#[cfg(feature = "v12-installed-root")]
pub(crate) struct InstalledV12RootDev {
    part: LivePart,
}

#[cfg(feature = "v12-installed-root")]
pub(crate) fn installed_v12_root(root: &LiveRootDev) -> Result<InstalledV12RootDev, &'static str> {
    installed_root_part(root, true).map(|part| InstalledV12RootDev { part })
}

#[cfg(feature = "v12-installed-root")]
fn installed_root_part(root: &LiveRootDev, aligned: bool) -> Result<LivePart, &'static str> {
    let (part, _) = validate_v12_partition(root, Admission::Installed, aligned)?;
    if !super::modo::instalado_declarado() {
        return Err("installed identity missing or belongs to another ESP");
    }
    if !crate::fs_resize::v12_installed_resize_idle() {
        return Err("resize journal missing, corrupt or not idle");
    }
    Ok(part)
}

#[cfg(feature = "v12-installed-root")]
impl BlockDevice for InstalledV12RootDev {
    fn block_count(&self) -> u64 { self.part.sectors / (BLOCK_SIZE / SECTOR) as u64 }

    fn read_block(&mut self, b:u64, out:&mut Block) -> Result<(),BlockError> {
        read_block_512(&self.part,b,out)
    }

    fn max_blocks_per_request(&self) -> usize { request_blocks(self.part.backend) }

    fn read_blocks(&mut self, b:u64, out:&mut [u8]) -> Result<(),BlockError> {
        read_blocks_512(&self.part,b,out)
    }

    fn write_block(&mut self, b:u64, data:&Block) -> Result<(),BlockError> {
        if !crate::task::v12_io::installed_root() || crate::task::v12_io::ota_quarantined() { return Err(BlockError::Io); }
        let relative=b.checked_mul((BLOCK_SIZE / SECTOR) as u64).ok_or(BlockError::OutOfRange)?;
        let absolute=self.part.checked_lba(relative,BLOCK_SIZE)?;
        // The entire aligned 4 KiB request is checked before any I/O. For
        // NVMe 4Kn this is a full native LBA, not read-modify-write.
        let LiveBackend::Nvme(nvme) = self.part.backend else { return Err(BlockError::Io); };
        #[cfg(feature = "v12-ota")]
        let slot = nvme as usize;
        #[cfg(feature = "v12-ota")]
        if native_recovery_open() {
            if absolute%8!=0 || crate::task::current_pid()!=0
                || current_part(GPT_ROOT)!=Some(self.part) {return Err(BlockError::Io);}
            // During recovery there is no fallback to the ordinary
            // namespace writer. Only a scoped root window can authorize it.
            return super::nvme::ota_root_write(slot,absolute/8,data)
                .ok_or(BlockError::Io)?.map_err(|_|BlockError::Io);
        }
        // Arming and PID-1 confirmation also hold the namespace lease, where
        // the ordinary writer is fenced: use the window, or fail if closed.
        #[cfg(feature = "v12-ota")]
        if absolute%8==0 {
            if let Some(result)=super::nvme::ota_root_write(slot,absolute/8,data) {
                return result.map_err(|_|BlockError::Io);
            }
        }
        nvme_write_sectors(nvme,absolute,data).map_err(|_| BlockError::Io)
    }

    fn flush(&mut self) -> Result<(),BlockError> {
        let slot = self.part.backend.nvme_slot().ok_or(BlockError::Io)?;
        if !crate::task::v12_io::installed_root() || crate::task::v12_io::ota_quarantined() {
            return Err(BlockError::Io);
        }
        #[cfg(feature = "v12-ota")]
        if native_recovery_open() {
            if crate::task::current_pid()!=0 || current_part(GPT_ROOT)!=Some(self.part) {
                return Err(BlockError::Io);
            }
            return super::nvme::ota_root_flush(slot).ok_or(BlockError::Io)?.map_err(|_|BlockError::Io);
        }
        #[cfg(feature = "v12-ota")]
        if let Some(result)=super::nvme::ota_root_flush(slot) {
            return result.map_err(|_|BlockError::Io);
        }
        crate::drivers::nvme::flush_slot(slot).map_err(|_| BlockError::Io)
    }
}

/// The v12 root of a live medium. Like the installed one it is pinned to its
/// partition; unlike it, there is no update to protect it from, and the disk
/// is a USB stick.
#[cfg(feature = "v12-installed-root")]
pub(crate) struct LiveV12RootDev { part: LivePart }

#[cfg(feature = "v12-installed-root")]
pub(crate) fn live_v12_root(root: &LiveRootDev) -> Result<LiveV12RootDev, &'static str> {
    let (part, _) = validate_v12_partition(root, Admission::Live, true)?;
    if super::modo::instalado_declarado() {
        return Err("an installed system does not boot from a live medium");
    }
    Ok(LiveV12RootDev { part })
}

#[cfg(feature = "v12-installed-root")]
impl BlockDevice for LiveV12RootDev {
    fn block_count(&self) -> u64 { self.part.sectors / (BLOCK_SIZE / SECTOR) as u64 }

    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> {
        read_block_512(&self.part, b, out)
    }

    fn max_blocks_per_request(&self) -> usize { request_blocks(self.part.backend) }

    fn read_blocks(&mut self, b: u64, out: &mut [u8]) -> Result<(), BlockError> {
        read_blocks_512(&self.part, b, out)
    }

    fn write_block(&mut self, b: u64, data: &Block) -> Result<(), BlockError> {
        if !crate::task::v12_io::live_root() { return Err(BlockError::Io); }
        let relative = b.checked_mul((BLOCK_SIZE / SECTOR) as u64).ok_or(BlockError::OutOfRange)?;
        let absolute = self.part.checked_lba(relative, BLOCK_SIZE)?;
        range_writer(self.part.backend, absolute, data).map_err(|_| BlockError::Io)
    }

    /// An error here would freeze the whole root until the next boot. Sticks
    /// that never answer this command are common, and what is at stake is the
    /// last seconds of a medium that can be written again.
    fn flush(&mut self) -> Result<(), BlockError> {
        static TOLD: AtomicBool = AtomicBool::new(false);
        if disk_flush().is_err() && !TOLD.swap(true, Ordering::Relaxed) {
            crate::println!("live: el pendrive no confirma el vaciado; apaga con «halt» antes de quitarlo");
        }
        Ok(())
    }
}

/// Largest read worth asking for in one go.
#[cfg(feature = "v12-installed-root")]
fn request_blocks(backend: LiveBackend) -> usize {
    match backend.nvme_slot() {
        Some(slot) => crate::drivers::nvme::max_blocks4k_slot(slot).clamp(1, sosomfs::MAX_REQ_BLOCKS),
        None => sosomfs::MAX_REQ_BLOCKS,
    }
}

/// Writer for the conversion of the installed root, before anything mounts it.
/// Pinned to that partition like the mounted root; it exists only while the
/// boot processor is still alone, so it cannot meet another writer.
#[cfg(feature = "v12-installed-root")]
pub(crate) struct ConversionRootDev { part: LivePart }

#[cfg(feature = "v12-installed-root")]
pub(crate) fn conversion_root(root: &LiveRootDev) -> Result<ConversionRootDev, &'static str> {
    before_any_mount()?;
    Ok(ConversionRootDev { part: installed_v12_root(root)?.part })
}

#[cfg(feature = "v12-installed-root")]
fn before_any_mount() -> Result<(), &'static str> {
    if crate::task::current_pid() != 0 || crate::fs::FS.get().is_some()
        || crate::task::v12_io::root_test() {
        return Err("root already mounted");
    }
    Ok(())
}

/// Installed root that starts off a 4 KiB boundary, and where it would go
/// inside its own partition. Both views share their sectors.
#[cfg(feature = "v12-installed-root")]
pub(crate) struct Realignment { from: LivePart, to: LivePart, sectors: u64 }

/// `None` if this root cannot be converted, or needs no realignment. Reads
/// only: it is also what tells user space whether converting is possible.
#[cfg(feature = "v12-installed-root")]
pub(crate) fn realignment(root: &LiveRootDev) -> Option<Realignment> {
    let from = installed_root_part(root, false).ok()?;
    let last = from.first_lba.checked_add(from.sectors)?.checked_sub(1)?;
    let (first, end) = soso_resize_core::realign::aligned_extent(from.first_lba, last)?;
    // The new superblocks go in sectors next to those of v11: a disk with
    // bigger sectors would have to rewrite both.
    let LiveBackend::Nvme(slot) = from.backend else { return None; };
    if crate::drivers::nvme::lba_size_slot(slot as usize) != Some(SECTOR) { return None; }
    Some(Realignment { from, to: LivePart { first_lba: first, sectors: end + 1 - first, ..from },
        sectors: backend_sectors(from.backend)? })
}

#[cfg(feature = "v12-installed-root")]
impl Realignment {
    /// The old and the new position, for the copy.
    pub(crate) fn views(&self) -> Result<(ConversionRootDev, ConversionRootDev), &'static str> {
        before_any_mount()?;
        Ok((ConversionRootDev { part: self.from }, ConversionRootDev { part: self.to }))
    }

    /// The commit. On error the table may be half written: restart.
    pub(crate) fn publish(self) -> Result<(), &'static str> {
        before_any_mount()?;
        let extent = |p: &LivePart| (p.first_lba, p.first_lba + p.sectors - 1);
        soso_resize_core::realign::move_partition(&mut BootDisk(self.from.backend), self.sectors, GPT_ROOT,
            extent(&self.from), extent(&self.to)).map_err(|_| "GPT entry not moved")
    }
}

/// Finish a move of the root entry that lost power between the GPT copies.
#[cfg(feature = "v12-installed-root")]
pub(crate) fn settle_root_entry(root: &LiveRootDev) -> Result<bool, &'static str> {
    before_any_mount()?;
    if root.backend.nvme_slot().is_none() || !super::modo::instalado_declarado() {
        return Err("not an installed root");
    }
    let sectors = backend_sectors(root.backend).ok_or("unknown disk capacity")?;
    soso_resize_core::realign::settle(&mut BootDisk(root.backend), sectors, GPT_ROOT)
        .map_err(|_| "GPT copies disagree")
}

/// The GPT of the installed disk, sector by sector. Only the functions above.
#[cfg(feature = "v12-installed-root")]
struct BootDisk(LiveBackend);

#[cfg(feature = "v12-installed-root")]
impl soso_resize_core::Disk512 for BootDisk {
    fn read_sector(&self, lba: u64, buf: &mut [u8; SECTOR]) -> Result<(), soso_resize_core::Error> {
        sector_reader(self.0, lba, buf).map_err(|_| soso_resize_core::Error::Io)
    }
    fn write_sector(&mut self, lba: u64, buf: &[u8; SECTOR]) -> Result<(), soso_resize_core::Error> {
        let LiveBackend::Nvme(slot) = self.0 else { return Err(soso_resize_core::Error::Io); };
        nvme_write_sector(slot, lba, buf).map_err(|_| soso_resize_core::Error::Io)
    }
    fn flush(&mut self) -> Result<(), soso_resize_core::Error> {
        let slot = self.0.nvme_slot().ok_or(soso_resize_core::Error::Io)?;
        crate::drivers::nvme::flush_slot(slot).map_err(|_| soso_resize_core::Error::Io)
    }
}

#[cfg(feature = "v12-installed-root")]
impl BlockDevice for ConversionRootDev {
    fn block_count(&self) -> u64 { self.part.sectors / (BLOCK_SIZE / SECTOR) as u64 }
    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> {
        read_block_512(&self.part, b, out)
    }
    fn max_blocks_per_request(&self) -> usize { LiveRootDev { backend: self.part.backend }.max_blocks_per_request() }
    fn read_blocks(&mut self, b: u64, out: &mut [u8]) -> Result<(), BlockError> {
        read_blocks_512(&self.part, b, out)
    }
    fn write_block(&mut self, b: u64, data: &Block) -> Result<(), BlockError> { self.write(b, data) }
    fn flush(&mut self) -> Result<(), BlockError> {
        let slot = self.part.backend.nvme_slot().ok_or(BlockError::Io)?;
        crate::drivers::nvme::flush_slot(slot).map_err(|_| BlockError::Io)
    }
}

#[cfg(feature = "v12-installed-root")]
impl sosofs::realign::AlignedRoot for ConversionRootDev {
    fn write_first_sector(&mut self, b: u64, data: &[u8; SECTOR]) -> Result<(), BlockError> {
        self.write(b, data)
    }
    fn write_blocks(&mut self, b: u64, data: &[u8]) -> Result<(), BlockError> { self.write(b, data) }
}

#[cfg(feature = "v12-installed-root")]
impl ConversionRootDev {
    fn write(&self, b: u64, data: &[u8]) -> Result<(), BlockError> {
        let relative = b.checked_mul((BLOCK_SIZE / SECTOR) as u64).ok_or(BlockError::OutOfRange)?;
        let absolute = self.part.checked_lba(relative, data.len())?;
        let LiveBackend::Nvme(slot) = self.part.backend else { return Err(BlockError::Io); };
        nvme_write_sectors(slot, absolute, data).map_err(|_| BlockError::Io)
    }
}

/// Writer for the ESP of an accredited v12 root that is still in the layout of
/// a classic installation. Only `espnativa` uses it, once per boot and before
/// there is any process; on a native layout it cannot be obtained.
#[cfg(feature = "v12-ota")]
pub(crate) struct EspProvisioner { part: LivePart }

/// None when this boot has nothing to prepare.
#[cfg(feature = "v12-ota")]
pub(crate) fn esp_provisioner() -> Result<Option<EspProvisioner>, &'static str> {
    if cfg!(feature = "v12-test-ota-guest-write") || crate::task::current_pid() != 0
        || !crate::task::v12_io::installed_root() || super::updslot::native_layout_detected()
        || crate::task::v12_io::conversion_pending() != Some(false) {
        return Ok(None);
    }
    if !super::nvme::ota_writer_admitted() { return Err("disk not admitted for updates"); }
    let root = installed_v12_root(&root_dev().ok_or("no installed root")?)?;
    let part = current_part(GPT_ESP).ok_or("missing installed ESP")?;
    if part.backend != root.part.backend { return Err("ESP and root on different disks"); }
    Ok(Some(EspProvisioner { part }))
}

#[cfg(feature = "v12-ota")]
impl EspProvisioner {
    pub(crate) fn first_lba(&self) -> u64 { self.part.first_lba }
}

#[cfg(feature = "v12-ota")]
impl espfat_core::Sectores for EspProvisioner {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), espfat_core::FatError> {
        self.part.read_sectors(lba, buf).map_err(|_| espfat_core::FatError::Io)
    }
    fn escribir(&mut self, lba: u64, buf: &[u8]) -> Result<(), espfat_core::FatError> {
        let absolute = self.part.checked_lba(lba, buf.len()).map_err(|_| espfat_core::FatError::Io)?;
        let LiveBackend::Nvme(slot) = self.part.backend else { return Err(espfat_core::FatError::Io); };
        nvme_write_sectors(slot, absolute, buf).map_err(|_| espfat_core::FatError::Io)
    }
    fn vaciar(&mut self) -> Result<(), espfat_core::FatError> {
        let slot = self.part.backend.nvme_slot().ok_or(espfat_core::FatError::Io)?;
        crate::drivers::nvme::flush_slot(slot).map_err(|_| espfat_core::FatError::Io)
    }
}

/// Certified, pinned decision file on the same installed disk as the
/// native root. No public raw LBA or arbitrary-sector write operation.
#[cfg(feature = "v12-installed-root")]
pub(crate) struct NativeOtaDecision {
    part: LivePart,
    slot: espfat_core::Slot,
    layout: soso_update_core::txn::bootrec::BootLayout,
}

#[cfg(feature = "v12-installed-root")]
struct PinnedEspRead(LivePart);

#[cfg(feature = "v12-installed-root")]
impl espfat_core::Sectores for PinnedEspRead {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), espfat_core::FatError> {
        self.0.read_sectors(lba, buf).map_err(|_| espfat_core::FatError::Io)
    }
    fn escribir(&mut self, _: u64, _: &[u8]) -> Result<(), espfat_core::FatError> {
        Err(espfat_core::FatError::Io)
    }
}

#[cfg(feature = "v12-installed-root")]
impl NativeOtaDecision {
    pub(crate) fn certify() -> Result<Self, &'static str> {
        if !protected_root() || !crate::task::v12_io::installed_root() || crate::task::v12_io::ota_quarantined()
            || !native_io_pid_allowed()
        {
            return Err("not early installed native recovery");
        }
        let root = root_dev().ok_or("no installed root")?;
        let _ = installed_v12_root(&root)?;
        let part = current_part(GPT_ESP).ok_or("missing installed ESP")?;
        let mut volume = espfat_core::Volumen::abrir(PinnedEspRead(part))
            .map_err(|_| "invalid installed FAT")?;
        use soso_update_core::txn::bootrec::BootLayout;
        let found = volume.localizar_cualquiera(b"SOSOTXN ", b"BIN")
            .map_err(|_| "missing OTA decision slot")?;
        let layout = BootLayout::from_size(found.size as usize)
            .map_err(|_| "unsupported OTA decision layout")?;
        let slot = volume.certificar_exclusivo(b"SOSOTXN ", b"BIN",
            layout.size(), part.sectors)
            .map_err(|e| {
                crate::println!("V12_OTA_ESP_CERTIFY_ERROR: {e:?}");
                "uncertified OTA decision slot"
            })?;
        part.checked_lba(slot.data_lba, slot.size as usize)
            .map_err(|_| "OTA slot outside ESP")?;
        let capability = Self { part, slot, layout };
        // Expanded files must already have the physical alignment
        // required by the format. Legacy files remain read-only.
        if layout == BootLayout::Native && !capability.independent_logical_slots() {
            return Err("native OTA decision slot is not aligned");
        }
        Ok(capability)
    }

    pub(crate) fn layout(&self) -> soso_update_core::txn::bootrec::BootLayout { self.layout }
    pub(crate) fn decision_start_bytes(&self)->Option<u64> {
        self.part.first_lba.checked_add(self.slot.data_lba)
            .and_then(|lba|lba.checked_mul(SECTOR as u64))
    }

    pub(crate) fn read(&self) -> Result<alloc::vec::Vec<u8>, BlockError> {
        if !crate::task::v12_io::root_candidate() || !native_io_pid_allowed()
            || current_part(GPT_ESP) != Some(self.part)
        {
            return Err(BlockError::Io);
        }
        let mut bytes = alloc::vec![0; self.layout.size()];
        self.part.read_sectors(self.slot.data_lba, &mut bytes)?;
        Ok(bytes)
    }

    pub(crate) fn verify_native_idle_pair(&self)->Result<(), &'static str> {
        let (mailbox,metadata)=self.read_native_pair()?;
        soso_update_core::boot_guard::idle_kernel_pair(&mailbox,&metadata)
            .map_err(|_|"native mailbox or kernel metadata is not idle")
    }

    /// Independently inspect the kernel mailbox and metadata on the same
    /// certified ESP, even when firmware entered the loader without our
    /// shim. Do not rely on cached legacy updslot handles.
    pub(crate) fn verify_native_pair(&self, decision: &[u8]) -> Result<(), &'static str> {
        use soso_update_core::{boot_guard, txn::bootrec::BootLayout};
        let (raw_mailbox, raw_meta) = self.read_native_pair()?;
        // A transitional installed v12 disk may still have the legacy
        // physical decision layout. Even there no kernel update may be in
        // progress; legacy decision/release reconciliation follows below.
        if self.layout==BootLayout::Native {
            // Format 4 is understood only by this A2-capable kernel. A1
            // kernels keep rejecting it through native_readonly.
            match soso_update_core::txn::bootrec::BoundBootRecord::pick(decision) {
                Ok(bound) => {
                    let r=bound.decision();
                    if !matches!(r.decision,soso_update_core::txn::bootrec::Decision::Confirmado
                        |soso_update_core::txn::bootrec::Decision::Revertido) {
                        return Err("decision or release floor");
                    }
                    boot_guard::idle_kernel_pair(&raw_mailbox,&raw_meta)
                        .map_err(|e|match e {
                            boot_guard::GuardError::Mailbox=>"native mailbox not idle",
                            boot_guard::GuardError::Metadata=>"native metadata not idle",
                            _=>"unreadable decision",
                        })?;
                    let release=crate::task::v12_io::boot_native_release()
                        .map_err(|_|"native root release unreadable")?
                        .ok_or("native root release unreadable")?;
                    return boot_guard::native_root_release(Some(r),&release)
                        .map_err(|_|"decision or release floor");
                }
                Err(bound_error) => {
                    if let Err(record_error)=soso_update_core::txn::bootrec::BootRecord::pick_layout(
                        BootLayout::Native,decision) {
                        crate::println!("V12_OTA_BOOT_REJECTED: native decision parse A2={bound_error:?} legacy={record_error:?}");
                    }
                }
            }
        }
        let guard=if self.layout==BootLayout::Native {
            boot_guard::native_readonly(decision,&raw_mailbox,&raw_meta)
        } else {
            boot_guard::settled_legacy_pair(&raw_mailbox,&raw_meta)
        };
        match guard {
            Ok(()) => Ok(()),
            Err(boot_guard::GuardError::Pending | boot_guard::GuardError::Floor) =>
                Err("decision or release floor"),
            Err(boot_guard::GuardError::Mailbox) => Err("native mailbox not idle"),
            Err(boot_guard::GuardError::Metadata) => Err("native metadata not idle"),
            Err(error) => {
                crate::println!("V12_OTA_BOOT_REJECTED: native guard {error:?}");
                Err("unreadable decision")
            }
        }
    }

    pub(crate) fn read_kernel_pair_record(&self)
        ->Result<soso_update_core::txn::kernel_pair::Record,&'static str> {
        use soso_update_core::txn::kernel_pair;
        if self.layout!=soso_update_core::txn::bootrec::BootLayout::Native
            || !crate::task::v12_io::root_candidate() || !native_io_pid_allowed()
            || current_part(GPT_ESP)!=Some(self.part) {
            return Err("native kernel-pair context changed");
        }
        let mut volume=espfat_core::Volumen::abrir(PinnedEspRead(self.part))
            .map_err(|_|"native ESP unreadable")?;
        let meta=volume.certificar_exclusivo(b"SOSONXT ",b"MET",kernel_pair::IMAGE_SIZE,self.part.sectors)
            .map_err(|_|"A2 kernel-pair metadata certificate")?;
        if meta.size as usize!=kernel_pair::IMAGE_SIZE {
            return Err("A2 kernel-pair metadata size mismatch");
        }
        let start=self.part.first_lba.checked_add(meta.data_lba).ok_or("kernel-pair LBA overflow")?;
        if start%8!=0 {return Err("A2 kernel-pair metadata is not 4 KiB aligned");}
        let mut raw=alloc::vec![0;kernel_pair::IMAGE_SIZE];
        self.part.read_sectors(meta.data_lba,&mut raw).map_err(|_|"A2 kernel-pair metadata read")?;
        kernel_pair::pick(&raw).map_err(|_|"A2 kernel-pair metadata invalid")
    }

    pub(crate) fn verify_staged_kernel(&self,expected:&soso_update_core::txn::journal::Contenido)
        ->Result<(), &'static str> {
        if self.layout!=soso_update_core::txn::bootrec::BootLayout::Native
            || !crate::task::v12_io::root_candidate() || !native_io_pid_allowed()
            || current_part(GPT_ESP)!=Some(self.part)
            || expected.size==0 || expected.size>soso_update_core::UPD_KERNEL_SLOT_SIZE as u64 {
            return Err("A2 staged-kernel context or size invalid");
        }
        let mut volume=espfat_core::Volumen::abrir(PinnedEspRead(self.part))
            .map_err(|_|"native ESP unreadable")?;
        let staged=volume.certificar_exclusivo(b"SOSONXT ",b"BIN",
            soso_update_core::UPD_KERNEL_SLOT_SIZE,self.part.sectors)
            .map_err(|_|"A2 staged-kernel certificate")?;
        if staged.size as usize!=soso_update_core::UPD_KERNEL_SLOT_SIZE {
            return Err("A2 staged-kernel slot size mismatch");
        }
        let mut hasher=soso_update_core::Hasher::new();
        let mut buffer=alloc::vec![0u8;64*1024];
        let mut remaining=expected.size;
        let mut offset=0u64;
        while remaining>0 {
            let take=(remaining as usize).min(buffer.len());
            let read_len=(take+511)&!511;
            let lba=staged.data_lba.checked_add(offset/512).ok_or("staged-kernel LBA overflow")?;
            self.part.read_sectors(lba,&mut buffer[..read_len]).map_err(|_|"A2 staged-kernel read")?;
            hasher.update(&buffer[..take]);
            remaining-=take as u64;
            offset+=read_len as u64;
        }
        if hasher.finish_hex()!=expected.hash {
            return Err("A2 staged-kernel hash mismatch");
        }
        Ok(())
    }

    /// The kernel that will boot next must be signed by a key this one trusts:
    /// whoever could install any kernel could bring any key with it. A kernel
    /// built without keys (development) has nobody to trust and asks nothing.
    #[cfg(feature="v12-ota")]
    fn verify_staged_signature(&self,expected:&soso_update_core::txn::journal::Contenido,version:&str)
        ->Result<(), &'static str> {
        if crate::task::elevacion::claves_de_firma().is_empty() {
            crate::println!("V12_OTA_A2_KERNEL_SIGNATURE_NOT_REQUIRED");
            return Ok(());
        }
        if expected.size==0 || expected.size>soso_update_core::UPD_KERNEL_SLOT_SIZE as u64 {
            return Err("A2 staged-kernel size invalid");
        }
        let mut volume=espfat_core::Volumen::abrir(PinnedEspRead(self.part))
            .map_err(|_|"native ESP unreadable")?;
        let staged=volume.certificar_exclusivo(b"SOSONXT ",b"BIN",
            soso_update_core::UPD_KERNEL_SLOT_SIZE,self.part.sectors)
            .map_err(|_|"A2 staged-kernel certificate")?;
        let size=expected.size as usize;
        let mut image=alloc::vec::Vec::new();
        image.try_reserve_exact(size.next_multiple_of(512)).map_err(|_|"no memory for the staged kernel")?;
        image.resize(size.next_multiple_of(512),0);
        for (i,chunk) in image.chunks_mut(64*1024).enumerate() {
            self.part.read_sectors(staged.data_lba+(i*128) as u64,chunk).map_err(|_|"A2 staged-kernel read")?;
        }
        image.truncate(size);
        // Bind the bytes just read to the journal, not to an earlier reading.
        if soso_update_core::hex_sha256(&image)!=expected.hash {return Err("A2 staged-kernel hash mismatch");}
        let claim=crate::task::elevacion::verificar_firma(&image).ok_or("the new kernel is not signed by a trusted key")?;
        let (a,b,c)=claim.version;
        if !claim.is_named("kernel") || alloc::format!("{a}.{b}.{c}")!=version {
            return Err("the kernel signature is for something else");
        }
        crate::println!("V12_OTA_A2_KERNEL_SIGNATURE_OK");
        Ok(())
    }

    #[cfg(feature="v12-ota")]
    pub(crate) fn mark_kernel_pair_booted(&self,bound:&soso_update_core::txn::bootrec::BoundBootRecord,
        lease:&crate::drivers::nvme::OtaNamespaceLease)->Result<(), &'static str> {
        use soso_update_core::txn::{bootrec::Decision,kernel_pair::{self,Phase}};
        if !native_recovery_open() || crate::task::current_pid()!=0
            || !crate::task::v12_io::installed_root() || crate::task::v12_io::ota_quarantined()
            || !super::nvme::ota_writer_admitted() || current_part(GPT_ESP)!=Some(self.part)
            || bound.decision().decision!=Decision::Armado {
            return Err("A2 kernel boot marker is not authorized");
        }
        let mut volume=espfat_core::Volumen::abrir(PinnedEspRead(self.part))
            .map_err(|_|"native ESP unreadable")?;
        let slot=volume.certificar_exclusivo(b"SOSONXT ",b"MET",kernel_pair::IMAGE_SIZE,self.part.sectors)
            .map_err(|_|"A2 kernel-pair metadata certificate")?;
        if slot.size as usize!=kernel_pair::IMAGE_SIZE {return Err("A2 kernel-pair metadata size mismatch");}
        let start=self.part.first_lba.checked_add(slot.data_lba).ok_or("kernel-pair LBA overflow")?;
        if start%8!=0 {return Err("A2 kernel-pair metadata is not 4 KiB aligned");}
        let mut before=alloc::vec![0;kernel_pair::IMAGE_SIZE];
        self.part.read_sectors(slot.data_lba,&mut before).map_err(|_|"A2 kernel-pair metadata read")?;
        let pair=kernel_pair::pick(&before).map_err(|_|"A2 kernel-pair metadata invalid")?;
        pair.validate_for(bound).map_err(|_|"A2 kernel-pair metadata does not match decision")?;
        if pair.phase==Phase::Booted {return Ok(());}
        if pair.phase!=Phase::Installed {return Err("A2 kernel was not installed before boot");}
        let measured=crate::ota_boot_identity::measured().ok_or("A2 running kernel identity unavailable")?;
        if measured.size!=pair.new_kernel.size || measured.hash!=pair.new_kernel.hash {
            return Err("A2 running kernel differs from staged kernel");
        }
        let next=pair.advance(Phase::Booted).map_err(|_|"invalid A2 kernel boot transition")?;
        let publication=kernel_pair::Publication::prepare(&before,next)
            .map_err(|_|"cannot prepare A2 kernel boot marker")?;
        let page:&[u8;4096]=publication.slot().try_into().map_err(|_|"A2 kernel marker page size")?;
        let absolute=start.checked_add((publication.offset()/512) as u64)
            .ok_or("A2 kernel marker LBA overflow")?;
        if absolute%8!=0 {return Err("A2 kernel marker is not a native page");}
        crate::drivers::nvme::write_ota_record_fua(lease,absolute/8,page)
            .map_err(|_|"A2 kernel boot marker write failed")?;
        let mut after=alloc::vec![0;kernel_pair::IMAGE_SIZE];
        self.part.read_sectors(slot.data_lba,&mut after).map_err(|_|"A2 kernel marker readback failed")?;
        publication.verify(&after).map_err(|_|"A2 kernel boot marker readback mismatch")
    }

    pub(crate) fn read_native_pair(&self) -> Result<(alloc::vec::Vec<u8>, [u8; soso_update_core::boot_guard::META_SIZE]), &'static str> {
        use soso_update_core::boot_guard;
        if !crate::task::v12_io::installed_root() || !native_io_pid_allowed()
            || current_part(GPT_ESP) != Some(self.part)
        { return Err("native ESP context changed"); }
        let mut volume = espfat_core::Volumen::abrir(PinnedEspRead(self.part))
            .map_err(|_| "native ESP unreadable")?;
        let mailbox = volume.certificar_exclusivo(b"SOSOUPD ", b"TXT",
            soso_update_core::UPD_MAILBOX_SIZE, self.part.sectors)
            .map_err(|_| "native mailbox certificate")?;
        let meta = volume.certificar_exclusivo(b"SOSOKRN ", b"MET",
            boot_guard::META_SIZE, self.part.sectors)
            .map_err(|_| "native metadata certificate")?;
        let mut raw_mailbox = alloc::vec![0; soso_update_core::UPD_MAILBOX_SIZE];
        let mut raw_meta = [0; boot_guard::META_SIZE];
        self.part.read_sectors(mailbox.data_lba, &mut raw_mailbox)
            .map_err(|_| "native mailbox read")?;
        self.part.read_sectors(meta.data_lba, &mut raw_meta)
            .map_err(|_| "native metadata read")?;
        Ok((raw_mailbox, raw_meta))
    }

    /// Verify the actual EFI backup against the referenced retained point.
    /// No legacy metadata inference or raw disk authority.
    pub(crate) fn verify_retained_kernel(&self, expected: &soso_update_core::txn::journal::Contenido)
        -> Result<(), &'static str>
    {
        use soso_update_core::{boot_guard, txn::bootrec::BootLayout};
        if self.layout != BootLayout::Native || !crate::task::v12_io::root_candidate()
            || !native_io_pid_allowed() || current_part(GPT_ESP) != Some(self.part) {
            return Err("native backup context changed");
        }
        let mut volume = espfat_core::Volumen::abrir(PinnedEspRead(self.part))
            .map_err(|_| "native ESP unreadable")?;
        let backup = volume.certificar_exclusivo(b"SOSOKRN ", b"BIN",
            soso_update_core::UPD_KERNEL_SLOT_SIZE, self.part.sectors)
            .map_err(|_| "native backup certificate")?;
        boot_guard::verify_retained_kernel(expected, |lba, buf| {
            let at = backup.data_lba.checked_add(lba).ok_or(())?;
            self.part.read_sectors(at, buf).map_err(|_| ())
        }).map_err(|e| match e {
            boot_guard::BackupError::Read => "native backup unreadable",
            boot_guard::BackupError::Mismatch => "native backup content mismatch",
            _ => "native backup reference invalid",
        })
    }

    /// Necessary but not sufficient for publication. In particular 4Kn
    /// cannot safely write a 1 KiB slot without sharing a failure unit.
    /// No writer is exposed until the actual power-loss unit is certified.
    #[allow(dead_code)]
    fn independent_logical_slots(&self) -> bool {
        let Some(unit) = self.part.backend.nvme_slot().and_then(crate::drivers::nvme::lba_size_slot) else { return false; };
        let Some(start) = self.part.first_lba.checked_add(self.slot.data_lba)
            .and_then(|lba| lba.checked_mul(SECTOR as u64)) else { return false; };
        // Native layout is always 4 KiB aligned, including on 512-byte
        // logical media (which may be 512e). This is not a power-loss
        // guarantee by itself.
        self.layout.independent_slots(start, unit as u64)
            && (self.layout != soso_update_core::txn::bootrec::BootLayout::Native
                || start % 4096 == 0)
    }
}

/// The only ESP write besides the decision file on a native layout: one of
/// the two A2 staging files, for the lock-owning updater in the disposable
/// guest. `esp_write_sectors` stays closed for everything else. The FAT
/// allocation is re-certified when a file is started (offset 0) and must be
/// the extent found at boot; the byte range never leaves that extent.
#[cfg(feature = "v12-ota")]
pub(crate) fn write_native_stage(which:u64,slot:&espfat_core::Slot,offset:u64,data:&[u8])
    ->Result<(),BlockError> {
    let name:&[u8;3]=match which {
        soso_abi::UPD_WHICH_KERNEL_STAGE=>b"BIN",
        soso_abi::UPD_WHICH_KERNEL_STAGE_META=>b"MET",
        _=>return Err(BlockError::Io),
    };
    if !super::updslot::native_stage_write_allowed(which) || data.len()%SECTOR!=0
        || offset%SECTOR as u64!=0 {return Err(BlockError::Io);}
    if offset.checked_add(data.len() as u64).is_none_or(|end|end>slot.size as u64) {
        return Err(BlockError::OutOfRange);
    }
    let part=current_part(GPT_ESP).ok_or(BlockError::Io)?;
    let LiveBackend::Nvme(nvme)=part.backend else {return Err(BlockError::Io);};
    if offset==0 {
        let mut volume=espfat_core::Volumen::abrir(PinnedEspRead(part)).map_err(|_|BlockError::Io)?;
        let certified=volume.certificar_exclusivo(b"SOSONXT ",name,slot.size as usize,part.sectors)
            .map_err(|_|BlockError::Io)?;
        if certified!=*slot {return Err(BlockError::Io);}
    }
    let relative=slot.data_lba.checked_add(offset/SECTOR as u64).ok_or(BlockError::OutOfRange)?;
    let absolute=part.checked_lba(relative,data.len())?;
    // Un registro de la pareja se publica por orden, igual que la decisión.
    if which==soso_abi::UPD_WHICH_KERNEL_STAGE_META && data.len()==4096
        && super::nvme::lba_size_slot(nvme as usize)==Some(SECTOR) {
        return soso_update_core::record::write_slot_ordered(data,|at,bytes| {
            nvme_write_sectors(nvme,absolute+(at/SECTOR) as u64,bytes)?;
            super::nvme::flush_slot(nvme as usize).map_err(|_|())
        }).map_err(|_|BlockError::Io);
    }
    nvme_write_sectors(nvme,absolute,data).map_err(|_|BlockError::Io)
}

/// A one-shot, early-boot-only lease. PID 0 alone is insufficient:
/// diagnostic shell/kernel code may also run under PID 0 after recovery.
/// The state never returns to unopened during this boot.
#[cfg(feature = "v12-ota")]
static NATIVE_RECOVERY_PHASE: core::sync::atomic::AtomicU8 =
    core::sync::atomic::AtomicU8::new(0);

#[cfg(feature = "v12-ota")]
static NATIVE_CONFIRMATION_PHASE: core::sync::atomic::AtomicU8 =
    core::sync::atomic::AtomicU8::new(0);
#[cfg(feature = "v12-ota")]
static NATIVE_ARM_PHASE: core::sync::atomic::AtomicU8 =
    core::sync::atomic::AtomicU8::new(0);
#[cfg(feature = "v12-ota")]
static NATIVE_ARM_OWNER: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

#[cfg(feature = "v12-ota")]
pub(crate) struct NativeArmWindow { _private: () }
#[cfg(feature = "v12-ota")]
impl Drop for NativeArmWindow {
    fn drop(&mut self) {
        NATIVE_ARM_OWNER.store(0,Ordering::Release);
        NATIVE_ARM_PHASE.store(2,Ordering::Release);
    }
}
#[cfg(feature = "v12-ota")]
pub(crate) fn begin_native_arm()->Option<NativeArmWindow> {
    let pid=crate::task::current_pid();
    if pid<=1 || !protected_root() || !crate::task::v12_io::installed_root()
        || crate::task::v12_io::ota_quarantined() || crate::task::current_credentials().uid()!=0
        || !super::nvme::ota_writer_admitted()
        || crate::drivers::txnlock::estado(pid)!=soso_abi::TXN_LOCK_MIA
        || another_nvme_root() {
        return None;
    }
    NATIVE_ARM_PHASE.compare_exchange(0,1,Ordering::AcqRel,Ordering::Acquire).ok()?;
    NATIVE_ARM_OWNER.store(pid,Ordering::Release);
    Some(NativeArmWindow{_private:()})
}
#[cfg(feature = "v12-ota")]
fn native_arm_open(pid:u64)->bool {
    NATIVE_ARM_PHASE.load(Ordering::Acquire)==1
        && NATIVE_ARM_OWNER.load(Ordering::Acquire)==pid
}


#[cfg(feature = "v12-ota")]
pub(crate) struct NativeConfirmationWindow { _private: () }
#[cfg(feature = "v12-ota")]
impl Drop for NativeConfirmationWindow {
    fn drop(&mut self) { NATIVE_CONFIRMATION_PHASE.store(2,Ordering::Release); }
}
#[cfg(feature = "v12-ota")]
pub(crate) fn begin_native_confirmation()->Option<NativeConfirmationWindow> {
    if !protected_root() || !crate::task::v12_io::installed_root()
        || crate::task::v12_io::ota_quarantined() || crate::task::current_pid()!=1
        || !super::nvme::ota_writer_admitted() {return None;}
    NATIVE_CONFIRMATION_PHASE.compare_exchange(0,1,Ordering::AcqRel,Ordering::Acquire).ok()?;
    Some(NativeConfirmationWindow{_private:()})
}
#[cfg(feature = "v12-ota")]
fn native_confirmation_open()->bool {
    NATIVE_CONFIRMATION_PHASE.load(Ordering::Acquire)==1
}
#[cfg(feature = "v12-ota")]
pub(crate) fn native_io_pid_allowed()->bool {
    let pid=crate::task::current_pid();
    pid==0 || (pid==1 && native_confirmation_open()) || native_arm_open(pid)
}
#[cfg(not(feature = "v12-ota"))]
pub(crate) fn native_io_pid_allowed()->bool {crate::task::current_pid()==0}


#[cfg(feature = "v12-ota")]
pub(crate) struct NativeRecoveryWindow { _private: () }

#[cfg(feature = "v12-ota")]
impl Drop for NativeRecoveryWindow {
    fn drop(&mut self) { NATIVE_RECOVERY_PHASE.store(2, Ordering::Release); }
}

#[cfg(feature = "v12-ota")]
pub(crate) fn begin_native_recovery() -> Option<NativeRecoveryWindow> {
    if cfg!(feature="storage-pool-ota-offline"){return None;}
    if !protected_root() || !crate::task::v12_io::installed_root() || crate::task::v12_io::ota_quarantined()
        || crate::task::current_pid() != 0 { return None; }
    NATIVE_RECOVERY_PHASE.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).ok()?;
    Some(NativeRecoveryWindow { _private: () })
}

#[cfg(feature = "v12-ota")]
fn native_recovery_open() -> bool { NATIVE_RECOVERY_PHASE.load(Ordering::Acquire) == 1 }

/// Rehearse terminal publication under the namespace lease. Only the
/// separate disposable-guest test feature may construct the writer, and
/// only for a matching tagged emulated device and transaction marker.
/// Return true if a test publication occurred; still require a reboot.
#[cfg(feature = "v12-ota")]
pub(crate) fn rehearse_native_terminal(slot: &NativeOtaDecision, before: &[u8])
    -> Result<bool, &'static str>
{
    use soso_update_core::{boot_guard, txn::bootrec::BootLayout};
    if !native_recovery_open() || slot.layout != BootLayout::Native || slot.part.backend.nvme_slot().is_none() {
        return Err("unsupported rehearsal layout");
    }
    // Exercise the same namespace-wide fence needed for real publication.
    // Acquiring the lease does not submit a write or flush.
    let lease = crate::drivers::nvme::acquire_ota_namespace(nvme_root_slot().ok_or("root is not on NVMe")?)?;
    let start = slot.part.first_lba.checked_add(slot.slot.data_lba)
        .and_then(|n| n.checked_mul(512)).ok_or("rehearsal offset overflow")?;
    // Informative only: records are published through one logical block, so
    // the writer does not need advertised 4 KiB power-fail atomicity.
    let advertised = nvme_root_slot().and_then(crate::drivers::nvme::ota_atomic_evidence)
        .is_some_and(|atomic| atomic.permits_decision_file(start));
    crate::println!("V12_OTA_REHEARSAL_ATOMIC_ADVERTISED={advertised}");
    let (mailbox, meta) = slot.read_native_pair()?;
    boot_guard::idle_kernel_pair(&mailbox, &meta).map_err(|_| "kernel pair not idle")?;
    let guid = alloc::string::ToString::to_string(&slot.part.guid);
    #[cfg(feature = "v12-ota")]
    if super::nvme::ota_writer_admitted() {
        if let Ok(bound)=soso_update_core::txn::bootrec::BoundBootRecord::pick(before) {
            if crate::task::v12_io::ota_transaction_admitted(&guid,&bound.decision().id) {
                let initial=crate::task::v12_io::boot_history_bound(&bound,&guid)
                    .map_err(|e| {
                        crate::println!("V12_OTA_A2_HISTORY_REJECTED: {e:?}");
                        "A2 history rejected"
                    })?;
                if matches!(bound.decision().decision,
                    soso_update_core::txn::bootrec::Decision::Armado|
                    soso_update_core::txn::bootrec::Decision::Probando|
                    soso_update_core::txn::bootrec::Decision::Revertir) {
                    crate::drivers::txnlock::tomar_por_el_kernel();
                }
                let pair=slot.read_kernel_pair_record()?;
                pair.validate_for(&bound).map_err(|_|"A2 kernel-pair metadata mismatch")?;
                if let Some(expected)=&initial.referenced_kernel {
                    if expected!=&pair.old_kernel {return Err("A2 old kernel differs from retained history");}
                    slot.verify_retained_kernel(expected)?;
                }
                let measured=crate::ota_boot_identity::measured().ok_or("A2 running kernel identity absent")?;
                match bound.decision().decision {
                    soso_update_core::txn::bootrec::Decision::Armado
                    |soso_update_core::txn::bootrec::Decision::Probando
                    |soso_update_core::txn::bootrec::Decision::Confirmado=>{
                        if measured.size!=pair.new_kernel.size || measured.hash!=pair.new_kernel.hash {
                            return Err("A2 running kernel is not the new kernel");
                        }
                        if bound.decision().decision==soso_update_core::txn::bootrec::Decision::Armado {
                            if pair.phase==soso_update_core::txn::kernel_pair::Phase::Installed {
                                slot.verify_staged_kernel(&pair.new_kernel)?;
                                slot.mark_kernel_pair_booted(&bound,&lease)?;
                            } else if pair.phase!=soso_update_core::txn::kernel_pair::Phase::Booted {
                                return Err("A2 kernel boot marker is missing");
                            }
                        } else if !matches!(pair.phase,
                            soso_update_core::txn::kernel_pair::Phase::Booted
                            |soso_update_core::txn::kernel_pair::Phase::Confirmed) {
                            return Err("A2 trial kernel-pair phase mismatch");
                        }
                    }
                    soso_update_core::txn::bootrec::Decision::Revertir
                    |soso_update_core::txn::bootrec::Decision::Revertido=>{
                        if measured.size!=pair.old_kernel.size || measured.hash!=pair.old_kernel.hash {
                            return Err("A2 running kernel is not the retained kernel");
                        }
                        if !matches!(pair.phase,soso_update_core::txn::kernel_pair::Phase::Reverting
                            |soso_update_core::txn::kernel_pair::Phase::Restored) {
                            return Err("A2 rollback kernel-pair phase mismatch");
                        }
                    }
                    _=>return Err("A2 decision not supported by kernel-pair recovery"),
                }
                let pinned=installed_v12_root(&root_dev().ok_or("missing guest root")?)?;
                let part=pinned.part;
                let end=part.first_lba.checked_add(part.sectors).ok_or("root window overflow")?;
                if part.first_lba%8!=0 || end%8!=0 || part.backend.nvme_slot().is_none()
                    || current_part(GPT_ROOT)!=Some(part) {
                    return Err("invalid A2 root window geometry");
                }
                if let Some((direction,retained))=crate::task::v12_io::boot_root_work_a2(&bound)
                    .map_err(|_|"invalid A2 root work")? {
                    slot.verify_retained_kernel(&retained)?;
                    let window=lease.root_window(part.first_lba/8,end/8)?;
                    let result=crate::task::v12_io::boot_apply_root_a2(&bound,&guid,&retained,direction);
                    drop(window);
                    if let Err(e)=result {
                        lease.poison();
                        crate::println!("V12_OTA_A2_ROOT_FAILED: {e:?}");
                        return Err("A2 root application failed");
                    }
                    let fresh=NativeOtaDecision::certify()?;
                    if fresh.part!=slot.part || fresh.slot!=slot.slot || fresh.layout!=slot.layout
                        || fresh.read().map_err(|_|"decision reread failed")?.as_slice()!=before
                        || fresh.read_native_pair()? != (mailbox.clone(),meta) {
                        lease.poison();
                        return Err("ESP changed during A2 root work");
                    }
                    crate::println!("V12_OTA_A2_ROOT_APPLIED_REBOOT_REQUIRED");
                }
                if bound.decision().decision==soso_update_core::txn::bootrec::Decision::Probando {
                    let window=lease.root_window(part.first_lba/8,end/8)?;
                    let attempt=crate::task::v12_io::boot_consume_trial_a2(&bound,&guid);
                    drop(window);
                    match attempt {
                        Ok(Some(true))=>{
                            crate::println!("V12_OTA_A2_TRIAL_LAUNCH_PERMITTED seq={}",bound.decision().seq);
                            return Ok(false);
                        }
                        Ok(Some(false))=>crate::println!("V12_OTA_A2_TRIAL_ALREADY_CONSUMED_REVERTING"),
                        Ok(None)=>{},
                        Err(_)=>return Err("A2 trial receipt rejected"),
                    }
                }
                let (plan,report)=crate::task::v12_io::boot_terminal_plan_a2(
                    before,start,4096,&guid).map_err(|e| {
                        crate::println!("V12_OTA_A2_PLAN_REJECTED: {e:?}");
                        "A2 terminal evidence rejected"
                    })?;
                if let Some(expected)=&report.referenced_kernel {
                    slot.verify_retained_kernel(expected)?;
                }
                let fresh=NativeOtaDecision::certify()?;
                if fresh.part!=slot.part || fresh.slot!=slot.slot || fresh.layout!=slot.layout
                    || fresh.read().map_err(|_|"decision reread failed")?.as_slice()!=before
                    || fresh.read_native_pair()? != (mailbox.clone(),meta) {
                    return Err("ESP changed during A2 publication rehearsal");
                }
                let mut writer=NativeDecisionWriter {
                    capability:fresh,lease:&lease,certified_failure_unit:4096,
                    allowed_index:plan.slot_index(),owner_pid:0,wrote:false,
                };
                let mut session=soso_update_core::txn::native_publish::BoundSession::default();
                session.publish(&plan,&mut writer).map_err(|e| {
                    crate::println!("V12_OTA_A2_PUBLISH_FAILED: {e:?}");
                    "A2 guest decision publication failed"
                })?;
                crate::println!("V12_OTA_A2_DECISION_PUBLISHED_REBOOT_REQUIRED state={:?} seq={}",
                    plan.prospective_record().decision().decision,
                    plan.prospective_record().decision().seq);
                return Ok(true);
            }
        }
    }
    #[cfg(feature = "v12-test-ota-guest-write")]
    if super::nvme::is_ota_guest_fixture() {
        use soso_update_core::txn::bootrec::BootRecord;
        let record=BootRecord::pick_layout(BootLayout::Native,before).map_err(|_|"invalid guest decision")?;
        if crate::task::v12_io::ota_guest_fixture_matches(&guid,&record.id) {
            if let Some((report,binding))=crate::task::v12_io::boot_observe_trial(&record,&guid)
                .map_err(|e| {
                    crate::println!("V12_OTA_TEST_TRIAL_OBSERVATION_REJECTED: {e:?}");
                    "trial observation rejected"
                })?
            {
                let retained=report.referenced_kernel.as_ref().ok_or("trial point missing")?;
                slot.verify_retained_kernel(retained)?;
                let fresh=NativeOtaDecision::certify()?;
                if fresh.part!=slot.part || fresh.slot!=slot.slot || fresh.layout!=slot.layout
                    || fresh.read().map_err(|_|"decision reread failed")?.as_slice()!=before
                    || fresh.read_native_pair()? != (mailbox.clone(),meta) {
                    return Err("ESP changed during trial observation");
                }
                crate::println!("V12_OTA_TEST_TRIAL_PAIR_OBSERVED seq={}",record.seq);
                // Exercise the one-shot durable receipt only on an
                // explicit matching test request. No userspace is run.
                if crate::task::v12_io::boot_trial_receipt_requested(&binding)
                    .map_err(|_|"invalid trial receipt or request")?
                {
                    let pinned=installed_v12_root(&root_dev().ok_or("missing guest root")?)?;
                    let part=pinned.part;
                    let end=part.first_lba.checked_add(part.sectors).ok_or("root window overflow")?;
                    if part.first_lba%8!=0 || end%8!=0 || part.backend.nvme_slot().is_none()
                        || current_part(GPT_ROOT)!=Some(part) {
                        return Err("invalid guest receipt geometry");
                    }
                    let window=lease.root_window(part.first_lba/8,end/8)?;
                    let result=crate::task::v12_io::boot_consume_trial_receipt(binding);
                    drop(window);
                    if let Err(e)=result {
                        lease.poison();
                        crate::println!("V12_OTA_TEST_TRIAL_RECEIPT_FAILED: {e:?}");
                        return Err("trial receipt failed");
                    }
                    let checked=(||->Result<(),&'static str>{
                        let again=NativeOtaDecision::certify()?;
                        if again.part!=slot.part || again.slot!=slot.slot || again.layout!=slot.layout
                            || again.read().map_err(|_|"decision reread failed")?.as_slice()!=before
                            || again.read_native_pair()? != (mailbox,meta) {
                            return Err("ESP changed during trial receipt");
                        }
                        Ok(())
                    })();
                    if let Err(e)=checked {lease.poison();return Err(e);}
                    crate::println!("V12_OTA_TEST_TRIAL_RECEIPT_CONSUMED_NO_LAUNCH");
                    return Ok(true);
                }
                // Consistency and receipt consumption are not successful
                // userspace boot evidence. Keep init blocked.
                return Err("trial not accredited");
            }
            if let Some((direction,retained))=crate::task::v12_io::boot_root_work(&record)
                .map_err(|_|"invalid guest root work")?
            {
                slot.verify_retained_kernel(&retained)?;
                let pinned=installed_v12_root(&root_dev().ok_or("missing guest root")?)?;
                let part=pinned.part;
                let end=part.first_lba.checked_add(part.sectors).ok_or("root window overflow")?;
                if part.first_lba%8!=0 || end%8!=0 || part.backend.nvme_slot().is_none()
                    || current_part(GPT_ROOT)!=Some(part) {
                    return Err("invalid guest root window geometry");
                }
                // Root and EFI mutations are deliberately separate boots.
                let window=lease.root_window(part.first_lba/8,end/8)?;
                let result=crate::task::v12_io::boot_apply_root(&record,&guid,&retained,direction);
                drop(window);
                let journal=result.map_err(|e| {
                    crate::println!("V12_OTA_TEST_ROOT_FAILED: {e:?}");
                    lease.poison();
                    "guest root application failed"
                })?;
                let checked=(|| -> Result<(), &'static str> {
                    let fresh=NativeOtaDecision::certify()?;
                    if fresh.part!=slot.part || fresh.slot!=slot.slot || fresh.layout!=slot.layout
                        || fresh.read().map_err(|_|"decision reread failed")?.as_slice()!=before
                        || fresh.read_native_pair()? != (mailbox.clone(),meta) {
                        return Err("ESP changed during root work");
                    }
                    Ok(())
                })();
                if let Err(e)=checked {
                    lease.poison();
                    return Err(e);
                }
                crate::println!("V12_OTA_TEST_ROOT_REBOOT_REQUIRED state={} seq={}",journal.estado.as_str(),journal.seq);
                return Ok(true);
            }
        }
    }
    #[cfg(feature = "v12-test-ota-guest-write")]
    let allow_trial=super::nvme::is_ota_guest_fixture()
        && soso_update_core::BootRecord::pick_layout(BootLayout::Native,before).ok()
            .is_some_and(|r|crate::task::v12_io::ota_guest_fixture_matches(&guid,&r.id));
    #[cfg(not(feature = "v12-test-ota-guest-write"))]
    let allow_trial=false;
    let (plan, history) = crate::task::v12_io::boot_terminal_plan(before, start, 4096, &guid,allow_trial)
        .map_err(|e| {
            crate::println!("V12_OTA_TERMINAL_PLAN_REJECTED: {e:?}");
            "terminal evidence rejected"
        })?;
    if let Some(expected) = &history.referenced_kernel {
        slot.verify_retained_kernel(expected)?;
    }
    let fresh = NativeOtaDecision::certify()?;
    if fresh.part != slot.part || fresh.slot != slot.slot || fresh.layout != slot.layout
        || fresh.read().map_err(|_| "decision reread failed")?.as_slice() != before
        || fresh.read_native_pair()? != (mailbox, meta) {
        return Err("ESP changed during rehearsal");
    }
    #[cfg(feature = "v12-test-ota-guest-write")]
    if crate::drivers::nvme::is_ota_guest_fixture()
        && crate::task::v12_io::ota_guest_fixture_matches(&guid, &plan.prospective_record().id)
    {
        let mut writer=NativeDecisionWriter {
            capability:fresh, lease:&lease, certified_failure_unit:4096,
            allowed_index:plan.slot_index(), owner_pid:0,wrote:false,
        };
        let mut session=soso_update_core::txn::native_publish::Session::default();
        session.publish(&plan,&mut writer).map_err(|e| {
            crate::println!("V12_OTA_TEST_PUBLISH_FAILED: {e:?}");
            "guest test publication failed"
        })?;
        if plan.prospective_record().decision==soso_update_core::txn::bootrec::Decision::Probando {
            crate::println!("V12_OTA_TEST_TRIAL_PUBLISHED seq={} slot={}",
                plan.prospective_record().seq,plan.slot_index());
        } else {
            crate::println!("V12_OTA_TEST_PUBLISHED_REBOOT_REQUIRED seq={} slot={}",
                plan.prospective_record().seq,plan.slot_index());
        }
        return Ok(true);
    }
    // Normal development builds only rehearse. Even a successful test
    // publication must return to diagnostics until a fresh boot.
    let _ = (plan,lease);
    Ok(false)
}

/// Writer of the certified decision allocation, and of nothing else. Every
/// operation rechecks the phase that allows it and the disk evidence.
#[cfg(feature = "v12-ota")]
#[allow(dead_code)]
struct NativeDecisionWriter<'a> {
    capability: NativeOtaDecision,
    lease: &'a crate::drivers::nvme::OtaNamespaceLease,
    // Required even when the device reports logical 4 KiB sectors.
    certified_failure_unit: u64,
    allowed_index: usize,
    owner_pid: u64,
    wrote: bool,
}

#[cfg(feature = "v12-ota")]
impl NativeDecisionWriter<'_> {
    fn check(&self) -> Result<(), ()> {
        use soso_update_core::txn::bootrec::BootLayout;
        let c = &self.capability;
        let phase_ok=match self.owner_pid {
            0=>native_recovery_open(),
            1=>native_confirmation_open(),
            pid=>native_arm_open(pid),
        };
        if !phase_ok || crate::task::current_pid()!=self.owner_pid
            || c.layout != BootLayout::Native || c.part.backend.nvme_slot().is_none()
            || !protected_root() || !crate::task::v12_io::installed_root() || crate::task::v12_io::ota_quarantined()
            || current_part(GPT_ESP) != Some(c.part) || !c.independent_logical_slots() {
            return Err(());
        }
        let start = c.part.first_lba.checked_add(c.slot.data_lba)
            .and_then(|n| n.checked_mul(512)).ok_or(())?;
        if !BootLayout::Native.independent_slots(start, self.certified_failure_unit) {
            return Err(());
        }
        // Records are committed through one logical block, which NVMe never
        // tears; check that this namespace and allocation allow it.
        let evidence = c.part.backend.nvme_slot()
            .and_then(crate::drivers::nvme::ota_atomic_evidence).ok_or(())?;
        if !evidence.permits_ordered_file(start) { return Err(()); }
        if !crate::drivers::nvme::ota_writer_admitted() { return Err(()); }
        // Recheck identity, resize journal, GPT and FAT allocation before
        // every write. Cached LBAs never suffice for granting authority.
        let fresh = NativeOtaDecision::certify().map_err(|_| ())?;
        if fresh.part != c.part || fresh.slot != c.slot || fresh.layout != c.layout {
            return Err(());
        }
        Ok(())
    }
}

/// The NVMe lease with the root window already open.
///
/// While the lease is held and the window is closed, an ordinary write to the
/// root fails, and one failed write fences the whole filesystem until the next
/// boot. So the root is borrowed whenever the two states change apart: a
/// concurrent writer waits for a moment instead of losing the volume.
#[cfg(feature = "v12-ota")]
fn with_root_lease<T>(body: impl for<'l> FnOnce(&'l crate::drivers::nvme::OtaNamespaceLease,
    &mut Option<crate::drivers::nvme::OtaRootWindow<'l>>, &mut Option<crate::task::v12_io::QuietRoot>)
    -> Result<T, &'static str>) -> Result<T, &'static str> {
    let part=installed_v12_root(&root_dev().ok_or("missing guest root")?)?.part;
    let end=part.first_lba.checked_add(part.sectors).ok_or("root window overflow")?;
    if part.first_lba%8!=0 || end%8!=0 || part.backend.nvme_slot().is_none() {
        return Err("invalid A2 root window geometry");
    }
    let nvme=nvme_root_slot().ok_or("root is not on NVMe")?;
    let entering=crate::task::v12_io::quiesce_root().ok_or("A2 root is not mounted")?;
    let lease=crate::drivers::nvme::acquire_ota_namespace(nvme)?;
    let mut window=Some(lease.root_window(part.first_lba/8,end/8)?);
    drop(entering);
    let mut quiet=None;
    let result=if current_part(GPT_ROOT)==Some(part) {
        body(&lease,&mut window,&mut quiet)
    } else {
        Err("invalid A2 root window geometry")
    };
    if quiet.is_none() {quiet=crate::task::v12_io::quiesce_root();}
    drop(window);
    drop(lease);
    drop(quiet);
    result
}

/// Arm a fully staged native A2 transaction. Only the lock owner may call
/// this disposable-guest entry point; all staging evidence and the old active
/// root are re-read and certified before a single EFI slot is published.
#[cfg(feature = "v12-ota")]
pub(crate) fn arm_a2()->Result<(), &'static str> {
    let pid=crate::task::current_pid();
    let _arm=begin_native_arm().ok_or("A2 arm lease unavailable")?;
    let _pause=crate::drivers::fb::pausar_vigilante();
    let seq=with_root_lease(|lease,root_window,quiet| arm_a2_leased(pid,lease,root_window,quiet))?;
    if crate::drivers::txnlock::armado(pid).is_err() {
        crate::drivers::txnlock::tomar_por_el_kernel();
        crate::task::v12_io::quarantine_ota_root();
        return Err("A2 decision published but transaction lock could not be armed");
    }
    crate::println!("V12_OTA_A2_ARMED seq={}",seq);
    Ok(())
}

#[cfg(feature = "v12-ota")]
fn arm_a2_leased<'l>(pid:u64,lease:&'l crate::drivers::nvme::OtaNamespaceLease,
    root_window:&mut Option<crate::drivers::nvme::OtaRootWindow<'l>>,
    quiet:&mut Option<crate::task::v12_io::QuietRoot>)->Result<u64,&'static str> {
    use soso_update_core::txn::bootrec::BootLayout;
    let slot=NativeOtaDecision::certify()?;
    if slot.layout!=BootLayout::Native {return Err("A2 requires the native 16 KiB decision file");}
    let before=slot.read().map_err(|_|"A2 decision read failed")?;
    let (mailbox,kernel_meta)=slot.read_native_pair()?;
    soso_update_core::boot_guard::idle_kernel_pair(&mailbox,&kernel_meta)
        .map_err(|_|"kernel mailbox and metadata must be idle before arming")?;
    let guid=alloc::string::ToString::to_string(&slot.part.guid);
    let start=slot.decision_start_bytes().ok_or("A2 decision offset overflow")?;
    let pair=slot.read_kernel_pair_record()?;
    let plan=crate::task::v12_io::boot_prepare_arm_a2(pair.id,&before,&guid,start,4096)
        .map_err(|e| {
            crate::println!("V12_OTA_A2_ARM_REJECTED: {e:?}");
            "A2 staged evidence rejected"
        })?;
    let journal=plan.journal();
    pair.validate_for(plan.prospective_record()).map_err(|_|"A2 staged kernel-pair identity mismatch")?;
    if pair.phase!=soso_update_core::txn::kernel_pair::Phase::Staged
        || journal.kernel_nuevo.as_ref()!=Some(&pair.new_kernel)
        || journal.kernel_anterior.as_ref()!=Some(&pair.old_kernel)
        || journal.version_nueva!=pair.version_new || journal.version_anterior!=pair.version_old {
        return Err("A2 staged kernel-pair differs from the durable journal");
    }
    slot.verify_staged_kernel(&pair.new_kernel)?;
    slot.verify_staged_signature(&pair.new_kernel,&pair.version_new)?;
    let fresh=NativeOtaDecision::certify()?;
    if fresh.part!=slot.part || fresh.slot!=slot.slot || fresh.layout!=slot.layout
        || fresh.read().map_err(|_|"A2 decision reread failed")?.as_slice()!=before
        || fresh.read_native_pair()? != (mailbox,kernel_meta)
        || fresh.read_kernel_pair_record()? != pair
        || fresh.verify_staged_kernel(&pair.new_kernel).is_err() {
        lease.poison();
        return Err("A2 EFI evidence changed during arm");
    }
    // The EFI writer refuses to run while the root window is open. Close it,
    // but keep the root borrowed so that a concurrent writer waits for the
    // lease to end instead of hitting the fence and failing the filesystem.
    *quiet=Some(crate::task::v12_io::quiesce_root().ok_or("A2 root is not mounted")?);
    drop(root_window.take());
    let mut writer=NativeDecisionWriter{
        capability:fresh,lease,certified_failure_unit:4096,
        allowed_index:plan.slot_index(),owner_pid:pid,wrote:false,
    };
    let mut session=soso_update_core::txn::native_publish::BoundSession::default();
    let published=session.publish(&plan,&mut writer);
    drop(writer);
    published.map_err(|e| {
        crate::println!("V12_OTA_A2_ARM_PUBLISH_FAILED: {e:?}");
        "A2 arm publication failed"
    })?;
    Ok(plan.prospective_record().decision().seq)
}

/// Full PID-1 A2 confirmation transaction. The root window and EFI namespace
/// lease span the health recheck, durable journal advance and format-4 slot
/// publication so managed files cannot change between certification steps.
#[cfg(feature = "v12-ota")]
pub(crate) fn confirm_a2_trial_after_health()->Result<bool,&'static str> {
    // An ordinary boot has nothing to accredit, and that is not a rejection.
    if !crate::task::v12_io::a2_trial_admitted() {return Ok(false);}
    if crate::task::current_pid()!=1 || !super::nvme::ota_writer_admitted()
        || crate::drivers::txnlock::estado(crate::task::current_pid())!=soso_abi::TXN_LOCK_ARMADA {
        return Err("A2 confirmation is PID-1 only and requires the armed transaction lock");
    }
    let _confirmation=begin_native_confirmation().ok_or("A2 confirmation lease unavailable")?;
    let _pause=crate::drivers::fb::pausar_vigilante();
    let (accredited,published)=with_root_lease(confirm_a2_leased)?;
    if published {
        crate::drivers::txnlock::liberar_del_kernel();
        crate::println!("V12_OTA_A2_PAIR_CONFIRMED");
    }
    Ok(accredited)
}

/// Whether the pair is accredited, and whether this call is what did it.
#[cfg(feature = "v12-ota")]
fn confirm_a2_leased<'l>(lease:&'l crate::drivers::nvme::OtaNamespaceLease,
    root_window:&mut Option<crate::drivers::nvme::OtaRootWindow<'l>>,
    quiet:&mut Option<crate::task::v12_io::QuietRoot>)->Result<(bool,bool),&'static str> {
    use soso_update_core::txn::bootrec::{BoundBootRecord,BootRecord,BootLayout,Decision,BootRecError};
    use soso_update_core::RecordError;
    let slot=NativeOtaDecision::certify()?;
    if slot.layout!=BootLayout::Native {return Ok((false,false));}
    let before=slot.read().map_err(|_|"A2 decision read failed")?;
    let bound=match BoundBootRecord::pick(&before) {
        Ok(bound)=>bound,
        Err(_)=>match BootRecord::pick_layout(BootLayout::Native,&before) {
            Err(BootRecError::Registro(RecordError::Vacia))=>return Ok((true,false)),
            Ok(old)=>return Ok((matches!(old.decision,Decision::Idle|Decision::Confirmado|Decision::Revertido),false)),
            _=>return Ok((false,false)),
        },
    };
    match bound.decision().decision {
        Decision::Confirmado|Decision::Revertido=>return Ok((true,false)),
        Decision::Probando=>{},
        _=>return Ok((false,false)),
    }
    let guid=alloc::string::ToString::to_string(&slot.part.guid);
    if !crate::task::v12_io::ota_transaction_admitted(&guid,&bound.decision().id)
        || !crate::task::v12_io::a2_trial_permit_active(&bound) {
        return Ok((false,false));
    }
    let (mailbox,metadata)=slot.read_native_pair()?;
    soso_update_core::boot_guard::idle_kernel_pair(&mailbox,&metadata)
        .map_err(|_|"A2 confirmation requires idle kernel mailbox and metadata")?;
    let start=slot.decision_start_bytes().ok_or("A2 decision offset overflow")?;
    crate::task::v12_io::boot_confirm_trial_a2(&bound,&guid)
        .map_err(|_|"A2 trial health evidence rejected")?;
    let (plan,report)=crate::task::v12_io::boot_terminal_plan_a2(&before,start,4096,&guid)
        .map_err(|e| {
            crate::println!("V12_OTA_A2_CONFIRM_PLAN_REJECTED: {e:?}");
            "A2 confirmation plan rejected"
        })?;
    if report.referenced_kernel.as_ref().is_none_or(|k|slot.verify_retained_kernel(k).is_err()) {
        return Err("A2 retained kernel evidence rejected");
    }
    let fresh=NativeOtaDecision::certify()?;
    if fresh.part!=slot.part || fresh.slot!=slot.slot || fresh.layout!=slot.layout
        || fresh.read().map_err(|_|"A2 decision reread failed")?.as_slice()!=before
        || fresh.read_native_pair()? != (mailbox,metadata) {
        lease.poison();
        return Err("A2 EFI evidence changed during confirmation");
    }
    // The EFI writer refuses to run while the root window is open. Close it,
    // but keep the root borrowed so that a concurrent writer waits for the
    // lease to end instead of hitting the fence and failing the filesystem.
    *quiet=Some(crate::task::v12_io::quiesce_root().ok_or("A2 root is not mounted")?);
    drop(root_window.take());
    let mut writer=NativeDecisionWriter{
        capability:fresh,lease,certified_failure_unit:4096,
        allowed_index:plan.slot_index(),owner_pid:1,wrote:false,
    };
    let mut session=soso_update_core::txn::native_publish::BoundSession::default();
    let published=session.publish(&plan,&mut writer);
    drop(writer);
    published.map_err(|e| {
        crate::println!("V12_OTA_A2_CONFIRM_PUBLISH_FAILED: {e:?}");
        "A2 confirmation publication failed"
    })?;
    Ok((true,true))
}

#[cfg(feature = "v12-ota")]
impl soso_update_core::txn::native_publish::DecisionIo for NativeDecisionWriter<'_> {
    fn read_image(&mut self) -> Result<alloc::vec::Vec<u8>, ()> {
        self.check()?;
        self.capability.read().map_err(|_| ())
    }
    fn write_slot(&mut self, index: usize, bytes: &[u8; 4096]) -> Result<(), ()> {
        self.check()?;
        use soso_update_core::txn::bootrec::BootLayout;
        let c = &self.capability;
        if self.wrote || index!=self.allowed_index || index >= BootLayout::Native.size()/4096 {
            return Err(());
        }
        let within = (index as u64).checked_mul(8).ok_or(())?;
        let relative = c.slot.data_lba.checked_add(within).ok_or(())?;
        let absolute = c.part.checked_lba(relative, bytes.len()).map_err(|_| ())?;
        if absolute % 8 != 0 { return Err(()); }
        self.wrote=true;
        crate::drivers::nvme::write_ota_record_fua(self.lease, absolute/8, bytes).map_err(|_| ())
    }
    fn flush(&mut self) -> Result<(), ()> {
        // Only the lease holder may issue the corresponding flush.
        self.lease.flush().map_err(|_| ())
    }
    fn fence_uncertain(&mut self) {
        self.lease.poison();
    }
}

/// A read-only pinned model partition, deliberately not a LiveModelsDev.
#[cfg(feature="v12-installed-root")]
pub(crate) struct CandidateModelsDev { part:LivePart }

#[cfg(feature="v12-installed-root")]
pub(crate) fn candidate_models_dev()->Result<CandidateModelsDev,&'static str>{
    if !crate::task::v12_io::root_candidate(){return Err("no candidate root");}
    let root=root_dev().ok_or("no installed root")?;
    let admission=if live_medium() {Admission::Live} else {Admission::Installed};
    let (root_part,_)=validate_v12_partition(&root,admission,true)?;
    let sectors=backend_sectors(root_part.backend).ok_or("unknown capacity")?;
    let (a,entries)=read_certified_table(root_part.backend,sectors,1)?;
    let (b,backup)=read_certified_table(root_part.backend,sectors,sectors.checked_sub(1).ok_or("empty disk")?)?;
    gptdisk::validate_mirror(&a,&entries,&b,&backup).map_err(|_|"GPT copies disagree")?;
    let e=gptdisk::entry(&entries,&a,GPT_MODELS).ok_or("missing models entry")?;
    let linux=gptdisk::Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4").ok_or("invalid GUID")?;
    if !gptdisk::entry_used(e) || gptdisk::entry_type(e)!=linux {return Err("invalid models partition type");}
    let first=gptdisk::entry_first_lba(e);
    let count=gptdisk::entry_last_lba(e).checked_sub(first).and_then(|n|n.checked_add(1)).ok_or("models range overflow")?;
    let part=current_part(GPT_MODELS).ok_or("no cached models partition")?;
    let per=(BLOCK_SIZE/SECTOR) as u64;
    // A final partial block is never exposed by block_count/read bounds.
    // Off a 4 KiB boundary is fine here: this device only reads.
    if count<2*per
        || part.backend!=root_part.backend || part.first_lba!=first || part.sectors!=count
        || part.guid!=gptdisk::entry_unique(e) {
        return Err("models partition changed or too small");
    }
    Ok(CandidateModelsDev{part})
}

#[cfg(feature="v12-installed-root")]
impl BlockDevice for CandidateModelsDev {
    fn block_count(&self)->u64{self.part.sectors/(BLOCK_SIZE/SECTOR) as u64}
    fn read_block(&mut self,b:u64,out:&mut Block)->Result<(),BlockError>{read_block_512(&self.part,b,out)}
    fn read_blocks(&mut self,b:u64,out:&mut [u8])->Result<(),BlockError>{
        if out.len()%BLOCK_SIZE!=0 || out.len()/BLOCK_SIZE>self.max_blocks_per_request(){
            return Err(BlockError::OutOfRange);
        }
        if b.checked_add((out.len()/BLOCK_SIZE) as u64).is_none_or(|end|end>self.block_count()) {
            return Err(BlockError::OutOfRange);
        }
        read_blocks_512(&self.part,b,out)
    }
    fn max_blocks_per_request(&self)->usize {
        request_blocks(self.part.backend)
    }
    fn write_block(&mut self,_:u64,_:&Block)->Result<(),BlockError>{Err(BlockError::Io)}
    fn flush(&mut self)->Result<(),BlockError>{Err(BlockError::Io)}
}

/// Escritor de la partición de modelos, para importar y borrar. Pinned to the
/// partition that `candidate_models_dev` certifies against the GPT when each
/// operation starts, on the disk that holds the root; nothing else is reachable.
#[cfg(feature="v12-installed-root")]
pub(crate) struct CandidateModelsWriter { dev:CandidateModelsDev }

#[cfg(feature="v12-installed-root")]
pub(crate) fn candidate_models_writer()->Result<CandidateModelsWriter,&'static str>{
    candidate_models_dev().map(|dev|CandidateModelsWriter{dev})
}

#[cfg(feature="v12-installed-root")]
impl CandidateModelsWriter {
    fn backend(&self)->Result<LiveBackend,BlockError>{
        if crate::task::v12_io::ota_quarantined() || current_part(GPT_MODELS)!=Some(self.dev.part) {
            return Err(BlockError::Io);
        }
        Ok(self.dev.part.backend)
    }
}

#[cfg(feature="v12-installed-root")]
impl BlockDevice for CandidateModelsWriter {
    fn block_count(&self)->u64{self.dev.block_count()}
    fn read_block(&mut self,b:u64,out:&mut Block)->Result<(),BlockError>{self.dev.read_block(b,out)}
    fn write_block(&mut self,b:u64,data:&Block)->Result<(),BlockError>{
        let backend=self.backend()?;
        let relative=b.checked_mul((BLOCK_SIZE/SECTOR) as u64).ok_or(BlockError::OutOfRange)?;
        // The whole block is checked before its first sector is written. An
        // OTA in progress holds the namespace and makes this fail.
        let absolute=self.dev.part.checked_lba(relative,BLOCK_SIZE)?;
        range_writer(backend,absolute,data).map_err(|_|BlockError::Io)
    }
    fn flush(&mut self)->Result<(),BlockError>{
        self.backend()?;
        disk_flush()
    }
}

pub struct LiveModelsDev {
    backend: LiveBackend,
}

impl LiveRootDev {
    fn part(&self) -> Option<LivePart> {
        current_part(GPT_ROOT).filter(|p| p.backend == self.backend)
    }
}

impl LiveModelsDev {
    fn part(&self) -> Option<LivePart> {
        current_part(GPT_MODELS).filter(|p| p.backend == self.backend)
    }
}

impl BlockDevice for LiveRootDev {
    fn block_count(&self) -> u64 {
        self.part()
            .map(|p| p.sectors / (BLOCK_SIZE / SECTOR) as u64)
            .unwrap_or(0)
    }

    fn read_block(&mut self, block: u64, buf: &mut Block) -> Result<(), BlockError> {
        let part = self.part().ok_or(BlockError::Io)?;
        read_block_512(&part, block, buf)
    }

    fn write_block(&mut self, block: u64, buf: &Block) -> Result<(), BlockError> {
        let part = self.part().ok_or(BlockError::Io)?;
        write_block_512(&part, block, buf)
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        disk_flush()
    }

    fn max_blocks_per_request(&self) -> usize {
        sosomfs::MAX_REQ_BLOCKS
    }

    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let part = self.part().ok_or(BlockError::Io)?;
        read_blocks_512(&part, start, buf)
    }
}

impl BlockDevice for LiveModelsDev {
    fn block_count(&self) -> u64 {
        self.part()
            .map(|p| p.sectors / (BLOCK_SIZE / SECTOR) as u64)
            .unwrap_or(0)
    }

    fn read_block(&mut self, block: u64, buf: &mut Block) -> Result<(), BlockError> {
        let part = self.part().ok_or(BlockError::Io)?;
        read_block_512(&part, block, buf)
    }

    fn write_block(&mut self, block: u64, buf: &Block) -> Result<(), BlockError> {
        let part = self.part().ok_or(BlockError::Io)?;
        write_block_512(&part, block, buf)
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        disk_flush()
    }

    fn max_blocks_per_request(&self) -> usize {
        sosomfs::MAX_REQ_BLOCKS
    }

    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let part = self.part().ok_or(BlockError::Io)?;
        read_blocks_512(&part, start, buf)
    }
}

/// Un bloque de 4 KiB = 8 sectores, en **una** transacción.
///
/// Antes eran ocho: ocho peticiones al dispositivo y ocho `copy_from_slice` de
/// rebote por cada bloque del FS. Sobre USB eso son ocho CBW/datos/CSW.
fn read_block_512(part: &LivePart, block: u64, buf: &mut Block) -> Result<(), BlockError> {
    let lba = block.checked_mul((BLOCK_SIZE / SECTOR) as u64).ok_or(BlockError::OutOfRange)?;
    part.read_sectors(lba, buf)
}

fn read_blocks_512(part: &LivePart, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
    if buf.len() % BLOCK_SIZE != 0 {
        return Err(BlockError::OutOfRange);
    }
    let lba = start.checked_mul((BLOCK_SIZE / SECTOR) as u64).ok_or(BlockError::OutOfRange)?;
    part.read_sectors(lba, buf)
}

fn write_block_512(part: &LivePart, block: u64, buf: &Block) -> Result<(), BlockError> {
    let base = block.checked_mul((BLOCK_SIZE / SECTOR) as u64).ok_or(BlockError::OutOfRange)?;
    // Reject the complete block before writing its first sector.
    part.checked_lba(base, BLOCK_SIZE)?;
    for i in 0..(BLOCK_SIZE / SECTOR) {
        let mut sec = [0u8; SECTOR];
        sec.copy_from_slice(&buf[i * SECTOR..(i + 1) * SECTOR]);
        write_sector(part, base + i as u64, &sec)?;
    }
    Ok(())
}

fn write_sector(part: &LivePart, lba: u64, buf: &[u8; SECTOR]) -> Result<(), BlockError> {
    if legacy_writes_blocked() { return Err(BlockError::Io); }
    let lba = part.checked_lba(lba, SECTOR)?;
    match part.backend {
        LiveBackend::Virtio0 => crate::drivers::virtio_blk::write_sector(lba, buf)
            .map_err(|_| BlockError::Io),
        LiveBackend::Usb => crate::drivers::usb_storage::write_sector(lba, buf)
            .map_err(|_| BlockError::Io),
        LiveBackend::Nvme(slot) => nvme_write_sector(slot, lba, buf),
    }
}

pub fn root_dev() -> Option<LiveRootDev> {
    LIVE_BACKEND
        .get()
        .and_then(|b| b.map(|backend| LiveRootDev { backend }))
}

pub fn models_dev() -> Option<LiveModelsDev> {
    LIVE_BACKEND
        .get()
        .and_then(|b| b.map(|backend| LiveModelsDev { backend }))
}

pub fn active() -> bool {
    LIVE_ROOT.lock().is_some()
}

/// Arranque nativo desde NVMe instalado (puede omitir hwscan si hay inventario).
pub fn es_instalado() -> bool {
    matches!(backend(), Some(LiveBackend::Nvme(_)))
}

/// GUID único de la ESP desde la que arrancamos.
pub fn esp_guid() -> Option<gptdisk::Guid> {
    LIVE_ESP.lock().map(|p| p.guid)
}

/// ¿Hay una ESP donde escribir los logs? Puede haberla sin live montado.
pub fn esp_available() -> bool {
    LIVE_ESP.lock().is_some()
}

/// Lee sectores de la partición 1 (ESP FAT).
pub fn esp_read_sectors(lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
    let part = LIVE_ESP.lock().ok_or(BlockError::Io)?;
    part.read_sectors(lba, buf)
}

/// Escribe sectores de la partición 1 (ESP FAT).
pub fn esp_write_sectors(lba: u64, buf: &[u8]) -> Result<(), BlockError> {
    // Never let early legacy FAT provisioning, log or mailbox writers
    // alter the ESP of a discovered v12/interrupted/unknown root, even
    // if mount or GPT certification fails later in this boot. A live medium
    // has no update to protect: its log, WiFi networks and requests to the
    // shim live there, whatever its root is.
    let live = cfg!(feature = "v12-installed-root") && live_medium()
        && !super::updslot::native_layout_detected();
    if !live && legacy_writes_blocked() { return Err(BlockError::Io); }
    let part = LIVE_ESP.lock().ok_or(BlockError::Io)?;
    let start = part.checked_lba(lba, buf.len())?;
    range_writer(part.backend, start, buf).map_err(|_| BlockError::Io)
}
