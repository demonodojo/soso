//! Kernel entry points for update recovery and accreditation.
//!
//! Classic (v11) roots go to `txnclasica`, which applies, confirms and rolls
//! back the staged rootfs. Everything below serves v12 roots only.
//!
//! The transaction algorithms and journal validation live in
//! `soso-update-core`; the live-disk coordinator owns the certified ESP
//! decision slot, the namespace lease, trial admission and rollback.
//! Keeping this module as an adapter avoids a second, divergent copy of the
//! updater implementation inside the kernel.

use alloc::format;
use alloc::string::String;
use soso_update_core::txn::bootrec::{BootRecError, BootRecord, Decision, BOOTREC_SIZE};
use soso_update_core::txn::journal::Journal;
use soso_update_core::txn::reconcile::{reconcile, EstadoEsp, EstadoJournal, Recuperacion};
use soso_update_core::RecordError;
use crate::drivers::espfat;
pub(super) const DIR_BASE: &str = "/var/lib/soso-update";

/// Recover or admit the early A2 boot transition before userspace starts.
/// A step of an update that ends in a new decision restarts the machine.
pub fn recuperar() -> bool {
    // A live medium is written whole: it has no update to finish or undo.
    if crate::task::v12_io::live_root() { return true; }
    // The mount already refused a volume with update history, and the ESP side
    // of an update is not connected to the encrypted root yet.
    if crate::task::v12_io::encrypted_root() { return true; }
    if cfg!(feature="storage-pool-ota-offline") {
        crate::println!("PRIMARY_OTA_OFFLINE: conventional installed-root recovery refused");
        return false;
    }
    if crate::task::v12_io::root_test() {
        #[cfg(feature = "v12-ota")]
        if crate::task::v12_io::installed_root() {
            let Some(_window) = crate::drivers::live_disk::begin_native_recovery() else {
                crate::println!("V12_OTA_BOOT_REJECTED: early recovery lease unavailable");
                return false;
            };
            return recuperar_v12_readonly();
        }
        return recuperar_v12_readonly();
    }
    if crate::drivers::live_disk::protected_root()
        || crate::drivers::updslot::native_layout_detected() {
        crate::println!("V12_OTA_BOOT_REJECTED: native root not admitted");
        return false;
    }
    super::txnclasica::recuperar()
}

/// Read-only admission is mandatory even without a writer feature.
/// The experimental coordinator is called only on a certified pending decision.
fn recuperar_v12_readonly() -> bool {
    use crate::task::v12_io::{boot_read,boot_list};
    // The first converted-root boot must be admitted before espnativa can
    // migrate a classic ESP. Certifying the native SOSOTXN slot here would
    // make conversion depend on the very migration that runs only after the
    // conversion has been confirmed. The conversion request was accepted on
    // v11 only after checking its transaction state; recheck the classic
    // mailbox/kernel pair, then let PID 1 accredit the v12 trial.
    #[cfg(feature = "v12-installed-root")]
    if crate::task::v12_io::installed_root()
        && crate::task::v12_io::conversion_pending() == Some(true)
    {
        return admitir_prueba_conversion_con_esp_clasica();
    }
    // An already accredited v12 root can still keep the classic ESP layout
    // when espnativa has not managed to migrate it yet (for example because
    // the FAT needs repair). Do not strand the machine in the kernel shell:
    // admit a closed classic decision and settled kernel pair, leaving all
    // writes disabled until the ESP is prepared on a later boot.
    #[cfg(feature = "v12-installed-root")]
    if crate::task::v12_io::installed_root()
        && crate::task::v12_io::conversion_pending() == Some(false)
        && crate::drivers::live_disk::protected_root()
        && crate::drivers::live_disk::esp_available()
        && !crate::drivers::updslot::native_layout_detected()
        && admitir_v12_con_esp_clasica_cerrada()
    {
        return true;
    }
    #[cfg(feature = "v12-installed-root")]
    let esp = if crate::task::v12_io::installed_root() {
        // Missing ESP is not an empty transaction on an installed root.
        if !crate::drivers::live_disk::protected_root()
            || !crate::drivers::live_disk::esp_available() {
            crate::println!("V12_OTA_BOOT_REJECTED: installed ESP absent");
            return false;
        }
        match crate::drivers::live_disk::NativeOtaDecision::certify() {
            Ok(slot) => match slot.read() {
                Ok(bytes) => {
                    crate::println!("V12_OTA_ESP_CERTIFIED");
                    if let Err(e) = slot.verify_native_pair(&bytes) {
                        #[cfg(feature = "v12-ota")]
                        if e == "decision or release floor" {
                            match crate::drivers::live_disk::rehearse_native_terminal(&slot, &bytes) {
                                Ok(false) => {
                                    #[cfg(feature = "v12-ota")]
                                    if let Ok(bound)=soso_update_core::txn::bootrec::BoundBootRecord::pick(&bytes) {
                                        if crate::task::v12_io::a2_trial_permit_active(&bound) {
                                            crate::println!("V12_OTA_A2_TRIAL_BOOT_ADMITTED");
                                            return true;
                                        }
                                    }
                                    crate::println!("V12_OTA_TERMINAL_REHEARSED: no write authorized");
                                },
                                Ok(true) => {
                                    // Keep this boot quarantined even after
                                    // a successful write. Only a new boot
                                    // can admit the durable decision.
                                    #[cfg(not(feature = "v12-test-ota-guest-write"))]
                                    crate::arch::power::solicitar(true);
                                    #[cfg(feature = "v12-test-ota-guest-write")]
                                    return false;
                                }
                                Err(reason) => crate::println!("V12_OTA_TERMINAL_REHEARSAL_REJECTED: {reason}"),
                            }
                        }
                        crate::println!("V12_OTA_BOOT_REJECTED: {e}");
                        return false;
                    }
                    if slot.layout() == soso_update_core::txn::bootrec::BootLayout::Native {
                        if let Ok(bound)=soso_update_core::txn::bootrec::BoundBootRecord::pick(&bytes) {
                            let record=bound.decision();
                            if !matches!(record.decision,Decision::Confirmado|Decision::Revertido) {
                                crate::println!("V12_OTA_BOOT_REJECTED: pending A2 decision");
                                return false;
                            }
                            let release=match crate::task::v12_io::boot_native_release() {
                                Ok(Some(bytes))=>bytes,
                                _=>{
                                    crate::println!("V12_OTA_BOOT_REJECTED: A2 root release unreadable");
                                    return false;
                                }
                            };
                            if soso_update_core::boot_guard::native_root_release(Some(record),&release).is_err() {
                                crate::println!("V12_OTA_BOOT_REJECTED: A2 release mismatch");
                                return false;
                            }
                            let Some(guid)=crate::drivers::live_disk::esp_guid() else {
                                crate::println!("V12_OTA_BOOT_REJECTED: A2 ESP identity absent");
                                return false;
                            };
                            match crate::task::v12_io::boot_history_bound(&bound,
                                &alloc::string::ToString::to_string(&guid)) {
                                Ok(report)=>{
                                    // The shim cannot check it once a successor has
                                    // been staged over the pair record.
                                    #[cfg(feature = "v12-ota")]
                                    if crate::ota_boot_identity::measured().is_some_and(|m|
                                        report.closed_kernel.as_ref()!=Some(&m)) {
                                        crate::println!("V12_OTA_BOOT_REJECTED: A2 running kernel differs from the closed operation");
                                        return false;
                                    }
                                    if let Some(expected)=&report.referenced_kernel {
                                        if let Err(e)=slot.verify_retained_kernel(expected) {
                                            crate::println!("V12_OTA_BOOT_REJECTED: A2 {e}");
                                            return false;
                                        }
                                    }
                                    crate::println!("V12_OTA_FORMAT4_HISTORY_CERTIFIED journals={} points={} bytes={}",
                                        report.journals,report.points,report.backup_bytes);
                                    return true;
                                }
                                Err(e)=>{
                                    crate::println!("V12_OTA_BOOT_REJECTED: A2 history {e:?}");
                                    return false;
                                }
                            }
                        }
                        let record = BootRecord::pick_layout(slot.layout(), &bytes).ok();
                        let release = match crate::task::v12_io::boot_native_release() {
                            Ok(Some(bytes)) => bytes,
                            _ => {
                                crate::println!("V12_OTA_BOOT_REJECTED: native root release unreadable");
                                return false;
                            }
                        };
                        if soso_update_core::boot_guard::native_root_release(record.as_ref(), &release).is_err() {
                            crate::println!("V12_OTA_BOOT_REJECTED: native root release mismatch");
                            return false;
                        }
                        crate::println!("V12_OTA_NATIVE_PAIR_CERTIFIED");
                        let Some(guid) = crate::drivers::live_disk::esp_guid() else {
                            crate::println!("V12_OTA_BOOT_REJECTED: native ESP identity absent");
                            return false;
                        };
                        match crate::task::v12_io::boot_history(record.as_ref(), &alloc::string::ToString::to_string(&guid)) {
                            Ok(report) => {
                                if let Some(expected) = &report.referenced_kernel {
                                    if let Err(e) = slot.verify_retained_kernel(expected) {
                                        crate::println!("V12_OTA_BOOT_REJECTED: {e}");
                                        return false;
                                    }
                                    crate::println!("V12_OTA_KERNEL_BACKUP_CERTIFIED bytes={}", expected.size);
                                }
                                crate::println!("V12_OTA_HISTORY_CERTIFIED journals={} points={} bytes={}",
                                    report.journals, report.points, report.backup_bytes);
                                return true;
                            }
                            Err(e) => {
                                crate::println!("V12_OTA_BOOT_REJECTED: native history {e:?}");
                                return false;
                            }
                        }
                    }
                    interpretar_bootrec_layout(slot.layout(), &bytes)
                }
                Err(_) => EstadoEsp::Roto,
            },
            Err(e) => {
                crate::println!("V12_OTA_ESP_REJECTED: {e}");
                EstadoEsp::Roto
            }
        }
    } else { leer_bootrec() };
    #[cfg(not(feature = "v12-installed-root"))]
    let esp = leer_bootrec();
    let dir=match &esp {
        EstadoEsp::Registro(r)=>{
            // Rescue may refer to a retained point distinct from the
            // operation directory, but directory names are always the
            // canonical 16 lowercase hex digits, never an arbitrary path.
            if r.dir != r.id.dir() {
                crate::println!("V12_OTA_BOOT_REJECTED: invalid operation directory");
                return false;
            }
            r.dir.clone()
        },
        EstadoEsp::Roto=>{
            crate::println!("V12_OTA_BOOT_REJECTED: unreadable decision");
            return false;
        },
        EstadoEsp::Ausente=>match boot_list(DIR_BASE) {
            Ok(None)=>return true,
            Ok(Some(entries)) if entries.is_empty()=>return true,
            _=>return false,
        },
    };
    let (a,b)=copias(&dir);
    let (da,db)=match (boot_read(&a),boot_read(&b)) {
        (Ok(a),Ok(b))=>(a,b),
        _=>return false,
    };
    let diario=match (&da,&db) {
        (None,None)=>EstadoJournal::Ausente,
        _=>match Journal::pick_native([da.as_deref(),db.as_deref()]) {
            Ok(j) if j.id.dir()==dir && j.seq!=u64::MAX => EstadoJournal::Diario(j),
            _=>{
                crate::println!("V12_OTA_BOOT_REJECTED: invalid journal copies");
                return false;
            },
        },
    };
    if let EstadoEsp::Registro(rec)=&esp {
        if let EstadoJournal::Diario(j)=&diario {
            if j.version_nueva!=rec.version_nueva || j.version_anterior!=rec.version_anterior {
                crate::println!("V12_OTA_BOOT_REJECTED: journal versions disagree");
                return false;
            }
        }
        if !decision_admitida(rec) {
            crate::println!("V12_OTA_BOOT_REJECTED: decision or release floor");
            return false;
        }
    }
    if !matches!(reconcile(&esp,&diario),Recuperacion::Normal) {
        crate::println!("V12_OTA_BOOT_REJECTED: journal requires recovery");
        return false;
    }
    true
}

/// A closed decision, and with a floor also the actual root release: not just
/// the two versions declared by the ESP. Never admits a pending decision.
fn decision_admitida(rec: &BootRecord) -> bool {
    let release = if rec.version_minima.is_some() {
        match crate::task::v12_io::boot_read("/etc/soso-release") {
            Ok(Some(bytes)) => Some(bytes),
            _ => return false,
        }
    } else { None };
    let version = release.as_deref().and_then(|bytes| {
        let text = core::str::from_utf8(bytes).ok()?;
        let mut versions = text.lines().filter_map(|line| line.strip_prefix("version="));
        let version = versions.next()?;
        if versions.next().is_some() { return None; }
        Some(version)
    });
    rec.permite_arranque_sin_recuperacion(version)
}

#[cfg(feature = "v12-installed-root")]
fn admitir_prueba_conversion_con_esp_clasica() -> bool {
    let mut mailbox = alloc::vec![0; soso_abi::UPD_MAILBOX_SIZE];
    let mut metadata = alloc::vec![0; soso_abi::UPD_KERNEL_META_SIZE];
    if crate::drivers::updslot::read(soso_abi::UPD_WHICH_MAILBOX, 0, &mut mailbox)
        != Ok(mailbox.len())
        || crate::drivers::updslot::read(soso_abi::UPD_WHICH_META, 0, &mut metadata)
            != Ok(metadata.len())
    {
        crate::println!("V12_OTA_BOOT_REJECTED: conversion trial legacy ESP pair unreadable");
        return false;
    }
    match soso_update_core::boot_guard::settled_legacy_pair(&mailbox, &metadata) {
        Ok(()) => {
            crate::println!("V12_OTA_CONVERSION_TRIAL_LEGACY_ESP_ADMITTED");
            true
        }
        Err(error) => {
            crate::println!("V12_OTA_BOOT_REJECTED: conversion trial legacy ESP pair {error:?}");
            false
        }
    }
}

/// Admit an accredited v12 root whose ESP still uses the classic layout.
/// The kernel pair must be settled, and the legacy decision terminal and
/// consistent with its release floor. Anything else keeps the quarantine.
#[cfg(feature = "v12-installed-root")]
fn admitir_v12_con_esp_clasica_cerrada() -> bool {
    let mut mailbox = alloc::vec![0; soso_abi::UPD_MAILBOX_SIZE];
    let mut metadata = alloc::vec![0; soso_abi::UPD_KERNEL_META_SIZE];
    if crate::drivers::updslot::read(soso_abi::UPD_WHICH_MAILBOX, 0, &mut mailbox)
        != Ok(mailbox.len())
        || crate::drivers::updslot::read(soso_abi::UPD_WHICH_META, 0, &mut metadata)
            != Ok(metadata.len())
    {
        crate::println!("V12_OTA_BOOT_REJECTED: classic ESP pair unreadable");
        return false;
    }
    if let Err(error) = soso_update_core::boot_guard::settled_legacy_pair(&mailbox, &metadata) {
        crate::println!("V12_OTA_BOOT_REJECTED: classic ESP pair {error:?}");
        return false;
    }
    match leer_bootrec() {
        EstadoEsp::Ausente => {}
        EstadoEsp::Registro(r) if decision_admitida(&r) => {}
        EstadoEsp::Registro(_) => {
            crate::println!("V12_OTA_BOOT_REJECTED: classic ESP decision or release floor");
            return false;
        }
        EstadoEsp::Roto => {
            crate::println!("V12_OTA_BOOT_REJECTED: unreadable classic ESP decision");
            return false;
        }
    }
    crate::println!("V12_OTA_V12_CLASSIC_ESP_ADMITTED");
    true
}

pub(super) fn leer_bootrec() -> EstadoEsp {
    let Some(slot) = espfat::locate(b"SOSOTXN ", b"BIN", BOOTREC_SIZE) else {
        // A mounted installed candidate must have the complete pre-created
        // record. Missing, fragmented, wrong-sized and unreadable FAT
        // slots are not evidence of an empty transaction.
        if crate::task::v12_io::installed_root()
            || crate::drivers::updslot::native_layout_detected() {
            return EstadoEsp::Roto;
        }
        // Preserve the legacy and ESP-less standalone test behavior.
        return EstadoEsp::Ausente;
    };
    let mut buf = alloc::vec![0u8; BOOTREC_SIZE];
    for (i, trozo) in buf.chunks_mut(espfat::SECTOR).enumerate() {
        if espfat::read(slot.data_lba + i as u64, trozo).is_err() {
            return EstadoEsp::Roto;
        }
    }
    interpretar_bootrec(&buf)
}

fn interpretar_bootrec(buf: &[u8]) -> EstadoEsp {
    interpretar_bootrec_layout(soso_update_core::txn::bootrec::BootLayout::Legacy, buf)
}

fn interpretar_bootrec_layout(layout: soso_update_core::txn::bootrec::BootLayout, buf: &[u8]) -> EstadoEsp {
    match BootRecord::pick_layout(layout, buf) {
        Ok(r) => EstadoEsp::Registro(r),
        Err(BootRecError::Registro(RecordError::Vacia)) => EstadoEsp::Ausente,
        Err(e) => {
            crate::println!("V12_OTA_BOOT_REJECTED: unreadable decision layout={layout:?} error={e:?}");
            EstadoEsp::Roto
        }
    }
}

pub(super) fn copias(dir: &str) -> (String, String) {
    (
        format!("{DIR_BASE}/{dir}/diario.0"),
        format!("{DIR_BASE}/{dir}/diario.1"),
    )
}

/// PID 1 accredits the pair it just booted. A classic root closes its own
/// transaction; on v12 only an admitted A2 trial may be confirmed, after the
/// kernel health checks have completed.
pub fn confirmar() -> bool {
    if cfg!(feature="storage-pool-ota-offline"){return false;}
    if !crate::task::v12_io::root_test() {
        return super::txnclasica::confirmar();
    }
    #[cfg(feature = "v12-ota")]
    {
        match crate::drivers::live_disk::confirm_a2_trial_after_health() {
            Ok(confirmed)=>confirmed,
            Err(e)=>{
                crate::println!("V12_OTA_A2_CONFIRM_REJECTED: {e}");
                false
            }
        }
    }
    #[cfg(not(feature = "v12-ota"))]
    {
        false
    }
}
