//! Prepares the ESP of an accredited v12 root to take updates, at boot.
//!
//! A machine converted from v11 keeps the ESP of a classic installation: an
//! old shim, no room to stage a kernel and a decision record in the old
//! layout. Its own rootfs carries the shim it needs. Everything is published
//! by switching one directory sector, so power can be lost at any point:
//!
//! 1. the shim, which understands both layouts;
//! 2. the staging slots and an idle kernel pair, which the old layout accepts;
//! 3. last, the decision record in the native layout. That is the commit: the
//!    machine restarts and from then on its updates are native.
//!
//! Until step 3 every boot starts over; after it, none gets here.
use super::live_disk::EspProvisioner;
use crate::drivers::espfat::{self, SECTOR};
use alloc::vec;
use alloc::vec::Vec;
use espfat_core::{FatError, Sectores, Volumen};
use soso_abi as abi;
use soso_update_core::boot_guard;
use soso_update_core::txn::bootrec::{expand_legacy_offline, BootLayout, BootRecord};

/// Where a release carries the shim, relative to the root.
pub const SHIM: &str = "/lib/soso/bootx64.efi";
const SHIM_MAX: usize = 4 << 20;
const DIR: [[u8; 8]; 2] = [*b"EFI     ", *b"BOOT    "];
const KERNEL_SLOT: u32 = abi::UPD_KERNEL_SLOT_SIZE as u32;
/// Left free for the small files and for the active kernel to grow.
const MARGIN: u64 = 16 << 20;

/// Before mounting anything for processes and before update recovery, which
/// certifies the ESP and would not accept what a power cut leaves in the FAT.
pub fn preparar() {
    let esp = match super::live_disk::esp_provisioner() {
        Ok(Some(esp)) => esp,
        Ok(None) => return,
        Err(e) => return crate::println!("V12_ESP_BLOCKED: {e}"),
    };
    let start = crate::arch::tsc::uptime_ms();
    crate::println!("V12_ESP_PREPARING");
    match provision(esp) {
        Ok(()) => {
            crate::println!("V12_ESP_READY ms={}", crate::arch::tsc::uptime_ms() - start);
            crate::arch::power::solicitar(true);
        }
        // The machine goes on as it was, without updates.
        Err(e) => crate::println!("V12_ESP_REFUSED: {e}"),
    }
}

fn provision(esp: EspProvisioner) -> Result<(), &'static str> {
    let first = esp.first_lba();
    let mut vol = Volumen::abrir(esp).map_err(|_| "la partición de arranque no se puede leer")?;
    clean(&mut vol)?;

    // Everything that can refuse, before the first change.
    let shim = crate::task::v12_io::boot_managed_read(SHIM.trim_start_matches('/'), SHIM_MAX)
        .map_err(|_| "no pude leer el cargador de arranque")?
        .ok_or("esta versión no trae el cargador de arranque")?;
    if !is_loader(&shim) { return Err("el cargador de arranque no es válido"); }
    let mailbox = read(&mut vol, b"SOSOUPD ", b"TXT", abi::UPD_MAILBOX_SIZE)?;
    let meta = read(&mut vol, b"SOSOKRN ", b"MET", abi::UPD_KERNEL_META_SIZE)?;
    boot_guard::settled_legacy_pair(&mailbox, &meta).map_err(|_| "hay un cambio de kernel sin terminar")?;
    closed_record(&mut vol)?;
    check_room(&mut vol)?;

    if vol.publicar(&DIR, b"BOOTX64 ", b"EFI", &shim, None).map_err(|_| "no pude renovar el cargador")? {
        crate::println!("V12_ESP_SHIM_RENEWED bytes={}", shim.len());
        clean(&mut vol)?;
    }
    match vol.reservar(b"SOSONXT ", b"BIN", KERNEL_SLOT) {
        Ok(_) => {}
        // Nothing uses this file yet: one of another shape is not worth keeping.
        Err(FatError::TamanoDistinto { .. } | FatError::Fragmentado | FatError::CadenaRota) => {
            vol.borrar(b"SOSONXT ", b"BIN").map_err(|_| "no pude retirar SOSONXT.BIN")?;
            clean(&mut vol)?;
            vol.reservar(b"SOSONXT ", b"BIN", KERNEL_SLOT).map_err(|_| "no pude reservar SOSONXT.BIN")?;
        }
        Err(_) => return Err("no pude reservar SOSONXT.BIN"),
    }
    let blank = |n: usize| vec![b'\n'; n];
    vol.publicar(&[], b"SOSONXT ", b"MET", &blank(abi::UPD_KERNEL_STAGE_META_SIZE), Some(first))
        .map_err(|_| "no pude preparar SOSONXT.MET")?;
    vol.publicar(&[], b"SOSOUPD ", b"TXT", &blank(abi::UPD_MAILBOX_SIZE), None)
        .map_err(|_| "no pude cerrar SOSOUPD.TXT")?;
    vol.publicar(&[], b"SOSOKRN ", b"MET", &blank(abi::UPD_KERNEL_META_SIZE), None)
        .map_err(|_| "no pude cerrar SOSOKRN.MET")?;
    clean(&mut vol)?;
    // Points of classic updates restore v11 kernels and roots: they are of no
    // use here, and native admission would judge them by its own rules. Without
    // them a closed classic record still boots, so a cut here is harmless.
    match crate::task::v12_io::boot_set_history_aside() {
        Ok(true) => crate::println!("V12_ESP_CLASSIC_HISTORY_ASIDE"),
        Ok(false) => {}
        Err(_) => return Err("no pude apartar el historial de actualizaciones de v11"),
    }
    // Nothing may be written after this, not even to free the old record.
    vol.publicar(&[], b"SOSOTXN ", b"BIN", &vec![0; BootLayout::Native.size()], Some(first))
        .map_err(|_| "no pude ampliar SOSOTXN.BIN")?;
    Ok(())
}

/// The native record starts blank, which means "closed, on the installed
/// version, and never below it". That is only true if the classic record says
/// the same, so it is judged before being replaced.
fn closed_record<S: Sectores>(vol: &mut Volumen<S>) -> Result<(), &'static str> {
    let before = read(vol, b"SOSOTXN ", b"BIN", BootLayout::Legacy.size())?;
    let release = crate::task::v12_io::boot_native_release().ok().flatten()
        .ok_or("no puedo leer /etc/soso-release")?;
    let version = core::str::from_utf8(&release).ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("version=")))
        .ok_or("/etc/soso-release no dice la versión")?;
    let expanded = expand_legacy_offline(&before, version)
        .map_err(|_| "el registro de actualizaciones no corresponde a esta versión")?;
    let record = BootRecord::pick_layout(BootLayout::Native, &expanded).ok();
    boot_guard::native_root_release(record.as_ref(), &release)
        .map_err(|_| "la versión instalada no es la que consta como confirmada")
}

fn read<S: Sectores>(vol: &mut Volumen<S>, name: &[u8; 8], ext: &[u8; 3], size: usize) -> Result<Vec<u8>, &'static str> {
    let slot = vol.localizar(name, ext, size).map_err(|_| "falta un fichero de actualización en la partición de arranque")?;
    let mut out = vec![0; size];
    for (i, sec) in out.chunks_mut(SECTOR).enumerate() {
        vol.dispositivo().leer(slot.data_lba + i as u64, sec)
            .map_err(|_| "la partición de arranque no se puede leer")?;
    }
    Ok(out)
}

fn clean<S: Sectores>(vol: &mut Volumen<S>) -> Result<(), &'static str> {
    let mut map = vec![0; vol.bytes_mapa()];
    let changed = vol.sanear(&mut map).map_err(|e| {
        let name_ptr = core::ptr::addr_of!(espfat_core::SANEAR_LAST_NAME);
        let name = unsafe { core::str::from_utf8_unchecked(&*name_ptr) };
        crate::println!("V12_ESP_FAT_ERROR: {e:?} cluster={} dir={} name={:?}",
            espfat_core::SANEAR_LAST_CLUSTER.load(core::sync::atomic::Ordering::Relaxed),
            espfat_core::SANEAR_LAST_DIR.load(core::sync::atomic::Ordering::Relaxed),
            name);
        "la partición de arranque está dañada"
    })?;
    if changed > 0 { crate::println!("V12_ESP_FAT_REPAIRED sectors={changed}"); }
    Ok(())
}

fn check_room<S: Sectores>(vol: &mut Volumen<S>) -> Result<(), &'static str> {
    const SMALL: &str = "la partición de arranque no tiene sitio para actualizar v12";
    let (free, run) = vol.espacio_libre().map_err(|_| "la partición de arranque no se puede leer")?;
    // The file under the shim: without it the shim has nothing to start.
    if !vol.existe_en(&DIR, b"BOOTSOSO", b"EFI") { return Err("falta bootsoso.efi en la partición de arranque"); }
    let reserved = vol.localizar(b"SOSONXT ", b"BIN", KERNEL_SLOT as usize).is_ok();
    let slot = if reserved { 0 } else { KERNEL_SLOT as u64 };
    if run < slot || free < slot + MARGIN { return Err(SMALL); }
    Ok(())
}

fn is_loader(data: &[u8]) -> bool {
    let word = |at: usize, n: usize| data.get(at..at + n);
    let Some(pe) = word(0x3c, 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize) else { return false; };
    data.starts_with(b"MZ") && pe < data.len()
        && word(pe, 6) == Some(&[b'P', b'E', 0, 0, 0x64, 0x86])
}

/// Asked before converting, because an accredited v12 does not go back: would
/// this machine be able to update afterwards?
pub fn obstacle() -> Option<&'static str> {
    let Some(mut vol) = espfat::volumen() else { return Some("la partición de arranque no se puede leer"); };
    check_room(&mut vol).err()
}
