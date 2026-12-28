//! Conversion of the installed root from v11 to v12, at boot.
//!
//! `soso-update convertir` leaves a request on the v11 root. The next boot
//! consumes it, converts before mounting anything and restarts; that boot
//! mounts v12 on trial. PID 1 accredits it with the same evidence as an update.
//! If anything prevents that, the following boot goes back to v11 on its own.
//! What makes going back possible is in `sosofs::convert`.
//!
//! Older installers left the root off a 4 KiB boundary, where v12 does not
//! work. There the request takes one more restart: this boot moves the v11 root
//! to a boundary (`sosofs::realign`) and the next one converts it.
use super::live_disk::{self, conversion_root, LiveRootDev};
use alloc::format;
use alloc::string::String;
use core::sync::atomic::{AtomicBool, Ordering};
use soso_abi as abi;
use sosofs::convert::{self, State};
use sosofs::Sosofs;

/// Inodes, and 4 KiB blocks prepared in memory: 256 MiB of a 512 MiB heap.
const LIMIT: usize = 65_536;

/// This boot is the one attempt that the converted root gets.
static TRIAL: AtomicBool = AtomicBool::new(false);

/// Before the root is mounted: start a trial, or undo one that never finished.
/// Volumes that no conversion is touching are left for the caller to judge.
pub fn resume(root: &mut LiveRootDev) {
    let state = match convert::state(root) {
        Ok(state @ (State::Ready | State::Trying | State::Interrupted)) => state,
        _ => return,
    };
    crate::println!("V12_CONVERSION_FOUND {state:?}");
    let mut disk = match conversion_root(root) {
        Ok(disk) => disk,
        Err(e) => return crate::println!("V12_CONVERSION_BLOCKED: {e}"),
    };
    if state == State::Ready {
        match convert::begin_trial(&mut disk) {
            Ok(()) => TRIAL.store(true, Ordering::Release),
            Err(e) => {
                crate::println!("V12_CONVERSION_TRIAL_FAILED: {e:?}");
                crate::arch::power::solicitar(true);
            }
        }
        return;
    }
    // The rollback discards every write made by the trial root, including its
    // diagnostic marker. Read it while the candidate is still intact.
    let trial_result = if state == State::Trying { read_trial_result(root) } else { None };
    match convert::roll_back(&mut disk) {
        Ok(generation) => {
            crate::println!("V12_CONVERSION_UNDONE generation={generation}");
            let result = if state == State::Trying {
                trial_result.unwrap_or_else(|| String::from_utf8_lossy(abi::CONVERSION_UNDONE_TRIAL).into_owned())
            } else {
                String::from_utf8_lossy(abi::CONVERSION_UNDONE_INTERRUPTED).into_owned()
            };
            if let Err(e) = record(&mut disk, &result) {
                crate::println!("V12_CONVERSION_RESULT_WRITE_FAILED: {e:?}");
            }
            crate::arch::power::solicitar(true);
        }
        // Nothing was written. A complete v12 root whose v11 side is damaged is
        // still the best this disk has; an unfinished one stays unmounted.
        Err(e) => {
            crate::println!("V12_CONVERSION_UNDO_REFUSED: {e:?}");
            if state == State::Trying { TRIAL.store(false, Ordering::Release); }
        }
    }
}

/// With a v11 root about to be mounted: convert it if it was asked to.
/// Returns to let v11 boot when there is no request or it is refused.
pub fn attend_request(root: &mut LiveRootDev) {
    // Only an installed root can take a conversion; anywhere else the request
    // is not even read.
    if !super::modo::instalado_declarado() { return; }
    let Some((request, carries_shim)) = read_request(root) else { return; };
    let moving = request == abi::CONVERSION_REALIGNING;
    if !moving && request != abi::CONVERSION_REQUEST { return; }
    if moving {
        match live_disk::settle_root_entry(root) {
            Ok(false) => {}
            Ok(true) => crate::println!("V12_REALIGN_TABLE_SETTLED"),
            Err(e) => return crate::println!("V12_CONVERSION_BLOCKED: {e}"),
        }
    }
    if let Some(plan) = live_disk::realignment(root) {
        return realign(plan, moving, carries_shim);
    }
    if let Ok(disk) = conversion_root(root) { convert_now(disk, carries_shim); }
}

fn read_request(root: &mut LiveRootDev) -> Option<(alloc::vec::Vec<u8>, bool)> {
    let mut fs = Sosofs::mount(Lent(root)).ok()?;
    let ino = fs.resolve(abi::CONVERSION_PATH).ok()?;
    if fs.stat_inode(ino).ok()?.size.get() > 256 { return None; }
    let request = fs.read_file(ino).ok()?;
    #[cfg(feature = "v12-ota")]
    let carries_shim = fs.resolve(super::espnativa::SHIM).is_ok();
    #[cfg(not(feature = "v12-ota"))]
    let carries_shim = true;
    Some((request, carries_shim))
}

/// Why this machine should not be converted now, whatever its disk is like.
fn obstacle(carries_shim: bool) -> Option<&'static str> {
    let blocked = pending_update();
    #[cfg(feature = "v12-ota")]
    let blocked = blocked.or_else(super::espnativa::obstacle);
    blocked.or((!carries_shim).then_some("esta versión no trae el cargador de arranque"))
}

/// Move the v11 root to a 4 KiB boundary and restart. Until the partition
/// entry changes, the root in use is the one of always.
fn realign(plan: live_disk::Realignment, cut: bool, carries_shim: bool) {
    let (mut old, mut new) = match plan.views() {
        Ok(views) => views,
        Err(e) => return crate::println!("V12_CONVERSION_BLOCKED: {e}"),
    };
    let refuse = |old: &mut _, reason: &str| {
        crate::println!("V12_CONVERSION_REFUSED: {reason}");
        if let Err(e) = record(old, &format!("{}{reason}\n", abi::CONVERSION_REFUSED)) {
            crate::println!("V12_CONVERSION_REFUSED: request not consumed ({e:?})");
        }
    };
    if cut { return refuse(&mut old, "se cortó mientras alineaba el disco; no se ha perdido nada, puedes repetirla"); }
    if let Some(reason) = obstacle(carries_shim) { return refuse(&mut old, reason); }
    // The copy carries this text to the new position, where it is a request.
    if let Err(e) = record(&mut old, &String::from_utf8_lossy(abi::CONVERSION_REALIGNING)) {
        return crate::println!("V12_CONVERSION_REFUSED: request not consumed ({e:?})");
    }
    let start = crate::arch::tsc::uptime_ms();
    crate::println!("V12_REALIGN_STARTED");
    crate::println!("conversión: alineando el disco; no apagues la máquina");
    match sosofs::realign::relocate(&mut old, &mut new, sosofs::migration::KERNEL_STREAM_LIMIT) {
        Ok(r) => crate::println!("V12_REALIGN_COPIED generation={} blocks={} ms={}",
            r.generation, r.blocks, crate::arch::tsc::uptime_ms() - start),
        Err(e) => {
            crate::println!("V12_REALIGN_FAILED: {e:?}");
            return refuse(&mut old, reason_of(e));
        }
    }
    match plan.publish() {
        Ok(()) => crate::println!("V12_REALIGN_DONE"),
        Err(e) => crate::println!("V12_REALIGN_TABLE_UNSETTLED: {e}"),
    }
    crate::arch::power::solicitar(true);
}

fn reason_of(e: sosofs::FsError) -> &'static str {
    match e {
        sosofs::FsError::NoSpace => "no hay sitio en el disco o hay demasiados ficheros",
        sosofs::FsError::BadChecksum { .. } => "hay un fichero dañado en el disco",
        sosofs::FsError::Io => "error de lectura del disco",
        _ => "el sistema de ficheros no está íntegro",
    }
}

fn convert_now(mut disk: live_disk::ConversionRootDev, carries_shim: bool) {
    crate::println!("V12_CONVERSION_REQUESTED");
    let blocked = obstacle(carries_shim);
    let outcome = match &blocked {
        Some(reason) => format!("{}{reason}\n", abi::CONVERSION_REFUSED),
        None => String::from_utf8_lossy(abi::CONVERSION_STARTED).into_owned(),
    };
    if let Err(e) = record(&mut disk, &outcome) {
        return crate::println!("V12_CONVERSION_REFUSED: request not consumed ({e:?})");
    }
    if let Some(reason) = blocked { return crate::println!("V12_CONVERSION_REFUSED: {reason}"); }
    let start = crate::arch::tsc::uptime_ms();
    crate::println!("conversion: preparando la raíz v12; no apagues la máquina");
    match convert::convert(&mut disk, LIMIT, &sosofs::policy::ProductionPolicy::default()) {
        Ok(r) => {
            crate::println!("V12_CONVERSION_DONE generation={} inodes={} blocks={} ms={}",
                r.candidate_generation, r.inodes, r.staged_blocks,
                crate::arch::tsc::uptime_ms() - start);
            crate::arch::power::solicitar(true);
        }
        Err(e) => {
            crate::println!("V12_CONVERSION_REFUSED: {e:?}");
            // Refused before the first write: v11 is as it was and says why.
            // Cut in the middle: only a restart can put it back.
            if convert::state(&mut disk) != Ok(State::Legacy) { crate::arch::power::solicitar(true); }
            let reason = reason_of(e);
            let _ = record(&mut disk, &format!("{}{reason}\n", abi::CONVERSION_REFUSED));
        }
    }
}

/// The trial needs a mounted root that update recovery accepts. Restarting now
/// brings v11 back without waiting for anyone.
pub fn check_mounted(coherent: bool) {
    if !TRIAL.load(Ordering::Acquire) { return; }
    if coherent && crate::task::v12_io::conversion_pending() == Some(true) {
        return crate::println!("V12_CONVERSION_TRIAL_MOUNTED");
    }
    if !coherent {
        let detail = boot_rejection_detail().unwrap_or_else(|| "sin detalle del recuperador".into());
        let reason = alloc::format!("{}{}\n", abi::CONVERSION_RESULT_INCOHERENT_PREFIX, detail);
        let _ = crate::task::v12_io::write_conversion_result(&reason);
    } else {
        let _ = crate::task::v12_io::write_conversion_result("rejected:root-not-mounted\n");
    }
    crate::println!("V12_CONVERSION_TRIAL_REJECTED: coherent={coherent}");
    crate::arch::power::solicitar(true);
}

/// PID 1 reached a working shell. False only if the trial could not be closed.
pub fn confirm() -> bool {
    if crate::task::v12_io::conversion_pending() != Some(true) { return true; }
    match crate::task::v12_io::confirm_conversion() {
        Ok(_) => { crate::println!("V12_CONVERSION_CONFIRMED"); true }
        Err(e) => {
            let reason = alloc::format!("rejected:confirmation-{e:?}\n");
            let _ = crate::task::v12_io::write_conversion_result(&reason);
            crate::println!("V12_CONVERSION_CONFIRM_FAILED: {e:?}");
            false
        }
    }
}

fn read_trial_result(root: &LiveRootDev) -> Option<String> {
    let disk = conversion_root(root).ok()?;
    let mut fs = sosofs::migration::RestrictedV12::open_streaming(
        sosofs::CachedBlockDevice::with_capacity(disk, 4),
        sosofs::migration::KERNEL_STREAM_LIMIT).ok()?;
    let id = sosofs::permissions::Identity { uid: 0, gid: 0, groups: &[] };
    let bytes = fs.authorized(id, 0o077).read(abi::CONVERSION_RESULT_PATH).ok()?;
    if let Some(detail) = bytes.strip_prefix(abi::CONVERSION_RESULT_INCOHERENT_PREFIX.as_bytes()) {
        let detail = core::str::from_utf8(detail).ok()?.trim();
        Some(alloc::format!("{}{}\n", abi::CONVERSION_UNDONE_INCOHERENT_PREFIX, detail))
    } else if bytes == b"rejected:transaction-incoherent\n" {
        Some(String::from_utf8_lossy(abi::CONVERSION_UNDONE_INCOHERENT).into_owned())
    } else if bytes == b"rejected:root-not-mounted\n" {
        Some(String::from_utf8_lossy(abi::CONVERSION_UNDONE_NOT_MOUNTED).into_owned())
    } else if bytes.starts_with(b"rejected:confirmation-") {
        Some(String::from_utf8_lossy(abi::CONVERSION_UNDONE_CONFIRMATION).into_owned())
    } else { None }
}

/// Keep the concrete boot-recorder rejection across the rollback. The log
/// ring is the only copy at this point; root v12 is quarantined and logfs has
/// not been admitted yet.
fn boot_rejection_detail() -> Option<String> {
    let mut log = alloc::vec![0; 64 * 1024];
    let (_, written) = crate::drivers::logbuf::copy_log_into(&mut log);
    let prefixes: [&[u8]; 2] = [b"V12_OTA_BOOT_REJECTED:", b"V12_OTA_ESP_REJECTED:"];
    let detail = log[..written].split(|b| *b == b'\n').rev().find_map(|line| {
        prefixes.iter().find_map(|prefix| {
            let at = line.windows(prefix.len()).position(|window| window == *prefix)?;
            let detail = core::str::from_utf8(&line[at + prefix.len()..]).ok()?.trim();
            (!detail.is_empty() && detail != "unreadable decision").then_some(detail)
        })
    })?;
    Some(detail.chars().take(180).collect())
}

pub fn describe() -> &'static [u8] {
    match crate::task::v12_io::conversion_pending() {
        Some(true) => abi::UPD_CONVERSION_TRIAL,
        Some(false) => abi::UPD_CONVERSION_NATIVE,
        None => {
            let installed = super::modo::instalado_declarado()
                && super::live_disk::nvme_root_slot().is_some()
                && !super::live_disk::protected_root()
                // The same partition checks that the boot will make: accepting
                // a request that no boot can attend would be silent.
                && super::live_disk::root_dev()
                    .is_some_and(|root| super::live_disk::installed_v12_root(&root).is_ok()
                        || super::live_disk::realignment(&root).is_some());
            if installed && crate::fs_resize::v12_installed_resize_idle() {
                abi::UPD_CONVERSION_AVAILABLE
            } else { abi::UPD_CONVERSION_UNAVAILABLE }
        }
    }
}

/// An update that is armed, on trial or being undone owns the root and the ESP.
fn pending_update() -> Option<&'static str> {
    use soso_update_core::txn::bootrec::Decision;
    use soso_update_core::txn::reconcile::EstadoEsp;
    match super::txnaplica::leer_bootrec() {
        EstadoEsp::Ausente => {}
        EstadoEsp::Registro(r) if matches!(r.decision,
            Decision::Idle | Decision::Confirmado | Decision::Revertido) => {}
        EstadoEsp::Registro(_) => return Some("hay una actualización sin terminar"),
        EstadoEsp::Roto => return Some("el registro de actualizaciones no se puede leer"),
    }
    let mut mailbox = alloc::vec![0; abi::UPD_MAILBOX_SIZE];
    let mut meta = alloc::vec![0; abi::UPD_KERNEL_META_SIZE];
    if super::updslot::read(abi::UPD_WHICH_MAILBOX, 0, &mut mailbox) != Ok(mailbox.len())
        || super::updslot::read(abi::UPD_WHICH_META, 0, &mut meta) != Ok(meta.len()) {
        return Some("no puedo leer el estado del kernel en la partición de arranque");
    }
    soso_update_core::boot_guard::settled_legacy_pair(&mailbox, &meta).err()
        .map(|_| "hay un cambio de kernel sin terminar")
}

fn record<D: block_dev::BlockDevice>(disk: &mut D, text: &str) -> Result<(), sosofs::FsError> {
    let mut fs = Sosofs::mount(Lent(disk))?;
    let ino = fs.resolve(abi::CONVERSION_PATH)?;
    fs.replace_contents(ino, text.as_bytes(), crate::time::wall_secs())
}

/// Lends the device to a short-lived mount.
struct Lent<'a, D>(&'a mut D);
impl<D: block_dev::BlockDevice> block_dev::BlockDevice for Lent<'_, D> {
    fn block_count(&self) -> u64 { self.0.block_count() }
    fn read_block(&mut self, b: u64, out: &mut block_dev::Block) -> Result<(), block_dev::BlockError> {
        self.0.read_block(b, out)
    }
    fn write_block(&mut self, b: u64, data: &block_dev::Block) -> Result<(), block_dev::BlockError> {
        self.0.write_block(b, data)
    }
    fn flush(&mut self) -> Result<(), block_dev::BlockError> { self.0.flush() }
}
