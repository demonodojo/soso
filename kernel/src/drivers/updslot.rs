//! Huecos de actualización en la ESP: `SOSOUPD.TXT`, `SOSOKRN.BIN`, `SOSOKRN.MET`.

use crate::drivers::espfat::{self, SECTOR, Slot};
use spin::Once;
use core::sync::atomic::{AtomicBool, Ordering};
use soso_update_core::txn::bootrec::BootPublication;
use soso_abi as abi;

static MAILBOX: Once<Option<Slot>> = Once::new();
static KERNEL: Once<Option<Slot>> = Once::new();
static META: Once<Option<Slot>> = Once::new();
static NEXT_KERNEL: Once<Option<Slot>> = Once::new();
static NEXT_META: Once<Option<Slot>> = Once::new();
static TXN: Once<Option<Slot>> = Once::new();
static NATIVE_TXN: Once<Option<Slot>> = Once::new();
static MODE: Once<Option<Slot>> = Once::new();
// Serialize the read/validate/write/flush sequence for boot decisions.
static TXN_WRITE: spin::Mutex<()> = spin::Mutex::new(());
// An I/O error can mean a decision reached the medium despite the error.
// Never retry a publication in the same boot after an uncertain outcome.
static TXN_UNCERTAIN: AtomicBool = AtomicBool::new(false);
// An expanded decision record must never be repaired back to legacy size.
static NATIVE_DECISION: AtomicBool = AtomicBool::new(false);

/// A native decision cannot be interpreted as an absent legacy record.
pub(crate) fn native_layout_detected() -> bool {
    NATIVE_DECISION.load(Ordering::Acquire)
}

/// Called immediately after disk discovery, before any FAT writer.
/// A malformed larger-than-legacy file or an unreadable directory is
/// ambiguous: preserve it instead of attempting a legacy repair.
pub(crate) fn detect_layout() {
    if !crate::drivers::live_disk::esp_available() { return; }
    match espfat::declared_size(b"SOSOTXN ",b"BIN") {
        Ok(Some(size)) if size > soso_update_core::UPD_BOOTREC_SIZE => {
            NATIVE_DECISION.store(true, Ordering::Release);
            crate::println!("V12_OTA_NATIVE_LAYOUT_READ_ONLY");
        }
        Err(_) => {
            NATIVE_DECISION.store(true, Ordering::Release);
            crate::println!("V12_OTA_LAYOUT_UNCERTAIN_READ_ONLY");
        }
        _ => {}
    }
}

pub fn init() {
    if !crate::drivers::live_disk::esp_available() {
        return;
    }
    // Keep the installed identity available read-only, without exposing
    // a legacy-size transaction view of the expanded file.
    if native_layout_detected() {
        NATIVE_TXN.call_once(|| espfat::locate(b"SOSOTXN ",b"BIN",soso_update_core::UPD_BOOTREC_NATIVE_SIZE));
        MAILBOX.call_once(|| espfat::locate(b"SOSOUPD ",b"TXT",abi::UPD_MAILBOX_SIZE));
        KERNEL.call_once(|| espfat::locate(b"SOSOKRN ",b"BIN",abi::UPD_KERNEL_SLOT_SIZE as usize));
        META.call_once(|| espfat::locate(b"SOSOKRN ",b"MET",abi::UPD_KERNEL_META_SIZE));
        NEXT_KERNEL.call_once(|| espfat::locate(b"SOSONXT ",b"BIN",abi::UPD_KERNEL_SLOT_SIZE as usize));
        NEXT_META.call_once(|| espfat::locate(b"SOSONXT ",b"MET",abi::UPD_KERNEL_STAGE_META_SIZE));
        MODE.call_once(|| espfat::locate(b"SOSOMODE", b"TXT", soso_update_core::UPD_MODE_SIZE));
        return;
    }
    // The v12 recovery writer is not enabled. Discover existing slots
    // without repairing, allocating or relocating anything in FAT.
    if crate::drivers::live_disk::protected_root() && crate::drivers::live_disk::es_instalado() {
        MAILBOX.call_once(|| espfat::locate(b"SOSOUPD ", b"TXT", abi::UPD_MAILBOX_SIZE));
        KERNEL.call_once(|| espfat::locate(b"SOSOKRN ", b"BIN", abi::UPD_KERNEL_SLOT_SIZE as usize));
        TXN.call_once(|| espfat::locate(b"SOSOTXN ", b"BIN", soso_update_core::UPD_BOOTREC_SIZE));
        MODE.call_once(|| espfat::locate(b"SOSOMODE", b"TXT", soso_update_core::UPD_MODE_SIZE));
        META.call_once(|| espfat::locate(b"SOSOKRN ", b"MET", abi::UPD_KERNEL_META_SIZE));
        crate::println!("V12_OTA_ESP_READ_ONLY");
        return;
    }
    // A live USB (or a live image on virtio) is a source medium, not
    // the installed system being updated. Never provision/rewrite its ESP
    // during boot: on USB MSC this can block boot for minutes and mutates the
    // installer itself. Existing entries remain discoverable read-only.
    if !crate::drivers::live_disk::es_instalado() {
        MAILBOX.call_once(|| espfat::locate(b"SOSOUPD ", b"TXT", abi::UPD_MAILBOX_SIZE));
        KERNEL.call_once(|| espfat::locate(b"SOSOKRN ", b"BIN", abi::UPD_KERNEL_SLOT_SIZE as usize));
        TXN.call_once(|| espfat::locate(b"SOSOTXN ", b"BIN", soso_update_core::UPD_BOOTREC_SIZE));
        MODE.call_once(|| espfat::locate(b"SOSOMODE", b"TXT", soso_update_core::UPD_MODE_SIZE));
        META.call_once(|| espfat::locate(b"SOSOKRN ", b"MET", abi::UPD_KERNEL_META_SIZE));
        NEXT_KERNEL.call_once(|| espfat::locate(b"SOSONXT ", b"BIN", abi::UPD_KERNEL_SLOT_SIZE as usize));
        NEXT_META.call_once(|| espfat::locate(b"SOSONXT ", b"MET", abi::UPD_KERNEL_STAGE_META_SIZE));
        crate::println!("V12_OTA_LIVE_ESP_READ_ONLY: no se provisiona el medio live");
        return;
    }
    // Los huecos imprescindibles se reponen aquí, en la máquina instalada.
    // Una actualización de kernel recortaba `SOSOKRN.BIN` al tamaño del ELF y
    // la siguiente ya no lo reconocía; reponerlo no puede depender del live.
    if let Some(slot) = hueco(b"SOSOUPD ", b"TXT", abi::UPD_MAILBOX_SIZE, "SOSOUPD.TXT") {
        MAILBOX.call_once(|| Some(slot));
        crate::println!("updslot: SOSOUPD.TXT LBA {}", slot.data_lba);
        crate::otalog!("hueco SOSOUPD.TXT disponible LBA {}", slot.data_lba);
    } else {
        crate::println!("updslot: SOSOUPD.TXT no se pudo reponer; actualizaciones de kernel desactivadas");
        crate::otalog!("hueco SOSOUPD.TXT ausente: OTA de kernel desactivada");
    }
    let ksize = abi::UPD_KERNEL_SLOT_SIZE as usize;
    if let Some(slot) = hueco(b"SOSOKRN ", b"BIN", ksize, "SOSOKRN.BIN") {
        KERNEL.call_once(|| Some(slot));
        crate::println!(
            "updslot: SOSOKRN.BIN LBA {} ({} MiB)",
            slot.data_lba,
            ksize / (1024 * 1024)
        );
    } else {
        crate::println!("updslot: SOSOKRN.BIN no se pudo reponer; sin actualización de kernel");
    }
    // Los de A2 no se crean aquí: sin raíz v12 no se usan, y reservar 64 MiB
    // puede dejar una ESP antigua sin sitio para el kernel siguiente.
    NEXT_KERNEL.call_once(|| espfat::locate(b"SOSONXT ", b"BIN", ksize));
    NEXT_META.call_once(|| espfat::locate(b"SOSONXT ", b"MET", abi::UPD_KERNEL_STAGE_META_SIZE));
    // Huecos de la transacción (U5a) y de la identidad (U2). Que falten no es
    // fatal: sólo desactiva esa vía, como el resto.
    if let Some(slot) = hueco(b"SOSOTXN ", b"BIN", soso_update_core::UPD_BOOTREC_SIZE, "SOSOTXN.BIN") {
        TXN.call_once(|| Some(slot));
    } else {
        crate::println!("updslot: SOSOTXN.BIN no se pudo reponer; sin registro de transacción");
    }
    // `SOSOMODE.TXT` vacío se lee como «sin registro» y la máquina se cree un
    // live. Si falta, no se inventa: sólo se usa el que ya está bien.
    if let Some(slot) = espfat::locate(b"SOSOMODE", b"TXT", soso_update_core::UPD_MODE_SIZE) {
        MODE.call_once(|| Some(slot));
    }
    if let Some(slot) = hueco(b"SOSOKRN ", b"MET", abi::UPD_KERNEL_META_SIZE, "SOSOKRN.MET") {
        META.call_once(|| Some(slot));
        crate::println!("updslot: SOSOKRN.MET LBA {}", slot.data_lba);
    } else {
        crate::println!("updslot: SOSOKRN.MET no se pudo reponer; recuperación OTA limitada");
    }
}

/// Localiza el hueco y, si no mide lo justo o no es contiguo, lo repone.
fn hueco(name: &[u8; 8], ext: &[u8; 3], size: usize, etiqueta: &str) -> Option<Slot> {
    if let Some(slot) = espfat::locate(name, ext, size) {
        return Some(slot);
    }
    crate::println!("updslot: {etiqueta} no está usable; lo repongo");
    match espfat::asegurar(name, ext, size) {
        Ok(slot) => {
            crate::println!("updslot: {etiqueta} repuesto, LBA {}", slot.data_lba);
            Some(slot)
        }
        Err(e) => {
            crate::println!("updslot: no pude reponer {etiqueta} ({e:?})");
            None
        }
    }
}

/// Por qué no hay hueco: que **no esté** y que esté pero no sirva piden arreglos
/// distintos —reflashear entero o sólo reponerlo—, así que el errno lo dice.
/// Confundirlos manda a quien diagnostica a buscar fragmentación donde sólo
/// había un fichero que nunca se creó.
fn falta(nombre: &[u8; 8], ext: &[u8; 3]) -> i64 {
    if espfat::existe(nombre, ext) {
        -abi::ENOTSUP
    } else {
        -abi::ENOENT
    }
}

fn nombre_83(which: u64) -> (&'static [u8; 8], &'static [u8; 3]) {
    match which {
        abi::UPD_WHICH_MAILBOX => (b"SOSOUPD ", b"TXT"),
        abi::UPD_WHICH_KERNEL => (b"SOSOKRN ", b"BIN"),
        abi::UPD_WHICH_META => (b"SOSOKRN ", b"MET"),
        abi::UPD_WHICH_KERNEL_STAGE => (b"SOSONXT ", b"BIN"),
        abi::UPD_WHICH_KERNEL_STAGE_META => (b"SOSONXT ", b"MET"),
        abi::UPD_WHICH_TXN | abi::UPD_WHICH_TXN_NATIVE => (b"SOSOTXN ", b"BIN"),
        _ => (b"SOSOMODE", b"TXT"),
    }
}

fn slot_for(which: u64) -> Result<Slot, i64> {
    let encontrado = match which {
        abi::UPD_WHICH_MAILBOX => MAILBOX.get().and_then(|s| *s),
        abi::UPD_WHICH_KERNEL => KERNEL.get().and_then(|s| *s),
        abi::UPD_WHICH_TXN => TXN.get().and_then(|s| *s),
        abi::UPD_WHICH_TXN_NATIVE => NATIVE_TXN.get().and_then(|s| *s),
        abi::UPD_WHICH_MODE => MODE.get().and_then(|s| *s),
        abi::UPD_WHICH_META => META.get().and_then(|s| *s),
        abi::UPD_WHICH_KERNEL_STAGE => NEXT_KERNEL.get().and_then(|s| *s),
        abi::UPD_WHICH_KERNEL_STAGE_META => NEXT_META.get().and_then(|s| *s),
        _ => return Err(-abi::EINVAL),
    };
    encontrado.ok_or_else(|| {
        let (n, e) = nombre_83(which);
        falta(n, e)
    })
}

fn max_size(which: u64) -> Result<usize, i64> {
    Ok(match which {
        abi::UPD_WHICH_MAILBOX => abi::UPD_MAILBOX_SIZE,
        abi::UPD_WHICH_KERNEL => abi::UPD_KERNEL_SLOT_SIZE as usize,
        abi::UPD_WHICH_META => abi::UPD_KERNEL_META_SIZE,
        abi::UPD_WHICH_KERNEL_STAGE => abi::UPD_KERNEL_SLOT_SIZE as usize,
        abi::UPD_WHICH_KERNEL_STAGE_META => abi::UPD_KERNEL_STAGE_META_SIZE,
        abi::UPD_WHICH_TXN => soso_update_core::UPD_BOOTREC_SIZE,
        abi::UPD_WHICH_TXN_NATIVE => soso_update_core::UPD_BOOTREC_NATIVE_SIZE,
        abi::UPD_WHICH_MODE => soso_update_core::UPD_MODE_SIZE,
        _ => return Err(-abi::EINVAL),
    })
}

/// Nombre del hueco para el registro de actualizaciones.
fn nombre(which: u64) -> &'static str {
    match which {
        abi::UPD_WHICH_MAILBOX => "SOSOUPD.TXT",
        abi::UPD_WHICH_TXN | abi::UPD_WHICH_TXN_NATIVE => "SOSOTXN.BIN",
        abi::UPD_WHICH_MODE => "SOSOMODE.TXT",
        abi::UPD_WHICH_KERNEL => "SOSOKRN.BIN",
        abi::UPD_WHICH_META => "SOSOKRN.MET",
        abi::UPD_WHICH_KERNEL_STAGE => "SOSONXT.BIN",
        abi::UPD_WHICH_KERNEL_STAGE_META => "SOSONXT.MET",
        _ => "?",
    }
}

/// A1 keeps every public OTA writer closed even if mount/admission fails.
pub(crate) fn ota_disabled() -> bool {
    cfg!(feature="storage-pool-ota-offline") || crate::drivers::live_disk::protected_root() || native_layout_detected()
        || crate::task::v12_io::root_test()
}

/// An accredited v12 root whose ESP already has everything A2 needs.
fn native_ota_ready() -> bool {
    if cfg!(feature="storage-pool-ota-offline"){return false;}
    #[cfg(feature="v12-ota")]
    {
        native_layout_detected() && crate::task::v12_io::installed_root()
            && !crate::task::v12_io::ota_quarantined()
            && crate::task::v12_io::conversion_pending()==Some(false)
            && crate::drivers::nvme::ota_writer_admitted()
            && NATIVE_TXN.get().and_then(|s|*s).is_some()
            && NEXT_KERNEL.get().and_then(|s|*s).is_some()
            && NEXT_META.get().and_then(|s|*s).is_some()
    }
    #[cfg(not(feature="v12-ota"))]
    { false }
}

/// The two staging slots of the next kernel, for the owner of the update
/// exclusion on an installed v12 root. Nothing boots from them until armed.
pub(crate) fn native_stage_write_allowed(which:u64)->bool {
    if cfg!(feature="storage-pool-ota-offline"){return false;}
    if !matches!(which,abi::UPD_WHICH_KERNEL_STAGE|abi::UPD_WHICH_KERNEL_STAGE_META) {
        return false;
    }
    #[cfg(feature="v12-ota")]
    {
        native_layout_detected()
            && crate::task::v12_io::installed_root()
            && crate::drivers::nvme::ota_writer_admitted()
            && crate::drivers::txnlock::estado(crate::task::current_pid())==abi::TXN_LOCK_MIA
            && NEXT_KERNEL.get().and_then(|s|*s).is_some()
            && NEXT_META.get().and_then(|s|*s).is_some()
    }
    #[cfg(not(feature="v12-ota"))]
    { false }
}

pub fn write(which: u64, offset: u64, data: &[u8]) -> Result<(), i64> {
    if which==abi::UPD_WHICH_TXN_NATIVE {return Err(-abi::EROFS);}
    let staging=matches!(which,abi::UPD_WHICH_KERNEL_STAGE|abi::UPD_WHICH_KERNEL_STAGE_META);
    if staging {
        if !native_stage_write_allowed(which) {return Err(-abi::EROFS);}
    } else if ota_disabled() {
        return Err(-abi::EROFS);
    }
    if data.is_empty() {
        return Ok(());
    }
    if offset % SECTOR as u64 != 0 || data.len() % SECTOR != 0 {
        return Err(-abi::EINVAL);
    }
    let slot = slot_for(which)?;
    let cap = max_size(which)?;
    let end = usize::try_from(offset).ok().and_then(|off| off.checked_add(data.len()))
        .ok_or(-abi::EINVAL)?;
    if end > cap {
        return Err(-abi::EINVAL);
    }
    let _txn_guard = if which == abi::UPD_WHICH_TXN {
        Some(TXN_WRITE.lock())
    } else {
        None
    };
    let publication = if which == abi::UPD_WHICH_TXN {
        if TXN_UNCERTAIN.load(Ordering::Acquire) { return Err(-abi::EIO); }
        if !crate::drivers::live_disk::backend_supports_durable_flush() {
            return Err(-abi::ENOTSUP);
        }
        let mut current = alloc::vec![0u8; soso_update_core::UPD_BOOTREC_SIZE];
        if read(which, 0, &mut current)? != current.len() { return Err(-abi::EIO); }
        Some(BootPublication::prepare(&current, offset as usize, data)
            .map_err(|_| -abi::EINVAL)?)
    } else { None };
    let ok = crate::drivers::logbuf::run_without_capture(|| {
        // The generic ESP writer is closed on a native layout by design.
        #[cfg(feature="v12-ota")]
        if staging {
            return crate::drivers::live_disk::write_native_stage(which,&slot,offset,data).is_ok()
                && crate::drivers::live_disk::disk_flush().is_ok();
        }
        let mut lba = slot.data_lba + offset / SECTOR as u64;
        for chunk in data.chunks(SECTOR) {
            if espfat::write(lba, chunk).is_err() {
                return false;
            }
            lba += 1;
        }
        // A successful publication must survive loss of power, not merely
        // reach the controller's volatile write cache.
        if which == abi::UPD_WHICH_TXN {
            if crate::drivers::live_disk::disk_flush().is_err() {return false;}
        }
        true
    });
    // The writer lock still covers readback of the complete record, not
    // merely the slot we wrote. A failed write, flush or verification
    // leaves the durable decision uncertain until recovery on next boot.
    let ok = if let Some(publication) = publication {
        let mut after = alloc::vec![0u8; soso_update_core::UPD_BOOTREC_SIZE];
        let verified = ok && read(which, 0, &mut after).ok() == Some(after.len())
            && publication.verify(&after).is_ok();
        if !verified {
            TXN_UNCERTAIN.store(true, Ordering::Release);
            crate::println!("updslot: decision publication uncertain; reboot for recovery");
        }
        verified
    } else if staging && which==abi::UPD_WHICH_KERNEL_STAGE_META {
        let mut after=alloc::vec![0u8;data.len()];
        ok && read(which,offset,&mut after).ok()==Some(after.len()) && after==data
    } else { ok };
    // Los huecos pequeños son las decisiones durables de la actualización, así
    // que se registran enteros. El kernel llega en miles de trozos: sólo se
    // anotan el principio, el final y un hito cada 16 MiB, para no ahogar el
    // registro con lo mismo repetido.
    const HITO: u64 = 16 * 1024 * 1024;
    let hito = offset == 0
        || end == cap
        || offset / HITO != (offset + data.len() as u64 - 1) / HITO;
    if !matches!(which, abi::UPD_WHICH_KERNEL | abi::UPD_WHICH_KERNEL_STAGE) || hito || !ok {
        crate::otalog!(
            "hueco {} escritura off={} len={} {}",
            nombre(which),
            offset,
            data.len(),
            if ok { "ok" } else { "FALLO" }
        );
    }
    ok.then_some(()).ok_or(-abi::EIO)
}

pub fn read(which: u64, offset: u64, out: &mut [u8]) -> Result<usize, i64> {
    if which==abi::UPD_WHICH_POLICY {
        if offset!=0 || out.len()!=abi::UPD_POLICY_SIZE {return Err(-abi::EINVAL);}
        out.fill(0);
        let policy=if cfg!(feature="storage-pool-ota-offline") {abi::UPD_POLICY_PRIMARY_OFFLINE}
            else if native_ota_ready() {abi::UPD_POLICY_NATIVE}
            else if ota_disabled() {abi::UPD_POLICY_DISABLED} else {abi::UPD_POLICY_LEGACY};
        out[..policy.len()].copy_from_slice(policy);
        return Ok(out.len());
    }
    if which==abi::UPD_WHICH_CONVERSION {
        if offset!=0 || out.len()!=abi::UPD_POLICY_SIZE {return Err(-abi::EINVAL);}
        out.fill(0);
        #[cfg(feature="v12-installed-root")]
        let state=super::conversion::describe();
        #[cfg(not(feature="v12-installed-root"))]
        let state=abi::UPD_CONVERSION_UNAVAILABLE;
        out[..state.len()].copy_from_slice(state);
        return Ok(out.len());
    }
    if out.is_empty() {
        return Ok(0);
    }
    if offset % SECTOR as u64 != 0 || out.len() % SECTOR != 0 {
        return Err(-abi::EINVAL);
    }
    let slot = slot_for(which)?;
    let cap = max_size(which)?;
    if offset as usize >= cap {
        return Ok(0);
    }
    let n = out.len().min(cap - offset as usize);
    crate::drivers::logbuf::run_without_capture(|| {
        let mut lba = slot.data_lba + offset / SECTOR as u64;
        let mut written = 0usize;
        while written < n {
            if espfat::read(lba, &mut out[written..written + SECTOR]).is_err() {
                return false;
            }
            lba += 1;
            written += SECTOR;
        }
        true
    })
    .then_some(n)
    .ok_or(-abi::EIO)
}
