//! Aplica o revierte actualizaciones de kernel en la ESP antes del chainload.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use soso_update_core::kernel_apply::{after_interrupt, verify_staged_kernel, AfterInterrupt};
use soso_update_core::kernel_meta::{KernelMeta, KernelPhase, KERNEL_META_SIZE};
use soso_update_core::mailbox::{Mailbox, MailboxCmd};
use soso_update_core::UPD_KERNEL_SLOT_SIZE;
use uefi::boot;
use uefi::proto::media::file::{File, FileAttribute, FileInfo, FileMode, RegularFile};
use uefi::runtime::Time;
use uefi::{cstr16, CStr16};

const BUZON: &CStr16 = cstr16!("SOSOUPD.TXT");
const SLOT: &CStr16 = cstr16!("SOSOKRN.BIN");
const META: &CStr16 = cstr16!("SOSOKRN.MET");
const TXN: &CStr16 = cstr16!("SOSOTXN.BIN");
const NEXT_KERNEL: &CStr16 = cstr16!("SOSONXT.BIN");
const NEXT_META: &CStr16 = cstr16!("SOSONXT.MET");

/// Missing legacy ESP records are allowed only when the file is absent.
/// A present, invalid record cannot authorize changes to the kernel.
pub(crate) fn read_decision_image() -> Result<Option<Vec<u8>>, String> {
    use soso_update_core::txn::bootrec::{BootLayout, NATIVE_BOOTREC_SIZE};
    let mut fs = boot::get_image_file_system(boot::image_handle())
        .map_err(|_| "ESP inaccesible".to_string())?;
    let mut root = fs.open_volume().map_err(|_| "ESP inaccesible".to_string())?;
    let handle = match root.open(TXN, FileMode::Read, FileAttribute::empty()) {
        Ok(h) => h,
        Err(e) if e.status() == uefi::Status::NOT_FOUND => return Ok(None),
        Err(_) => return Err("registro de arranque inaccesible".into()),
    };
    let mut f = handle.into_regular_file().ok_or_else(|| "registro no regular".to_string())?;
    // Read one byte beyond the maximum so a truncated prefix cannot
    // masquerade as an old-format file.
    let mut raw = alloc::vec![0u8; NATIVE_BOOTREC_SIZE + 1];
    let mut off = 0;
    while off < raw.len() {
        let n = f.read(&mut raw[off..]).map_err(|_| "registro ilegible".to_string())?;
        if n == 0 { break; }
        off += n;
    }
    raw.truncate(off);
    BootLayout::from_size(raw.len()).map_err(|_| "tamaño de registro no soportado".to_string())?;
    Ok(Some(raw))
}

fn registro() -> Result<Option<soso_update_core::txn::bootrec::BootRecord>, String> {
    use soso_update_core::txn::bootrec::{BootRecord, BootRecError, BootLayout};
    let Some(raw) = read_decision_image()? else { return Ok(None); };
    let layout = BootLayout::from_size(raw.len()).map_err(|_| "tamaño no soportado".to_string())?;
    match BootRecord::pick_layout(layout, &raw) {
        Ok(r) => Ok(Some(r)),
        Err(BootRecError::Registro(soso_update_core::RecordError::Vacia)) => Ok(None),
        Err(e) => Err(format!("registro inválido: {e:?}")),
    }
}

const KERNEL: &CStr16 = cstr16!("kernel-x86_64");

/// A2 native kernel-pair coordinator. The production shim is deliberately
/// read-only; only the explicitly selected disposable-test build can mutate
/// the ESP or publish a rollback request.
pub(crate) fn atender_native(raw:&[u8])->Result<(),String> {
    use soso_update_core::txn::{bootrec::BoundBootRecord,kernel_pair};
    let bound=BoundBootRecord::pick(raw).map_err(|e|format!("registro A2 inválido: {e:?}"))?;
    let image=read_pair_image()?;
    let pair=kernel_pair::pick(&image);
    if kernel_pair::superseded(&bound,&pair) {return Ok(());}
    let pair=pair.map_err(|e|format!("SOSONXT.MET inválido: {e:?}"))?;
    pair.validate_for(&bound).map_err(|e|format!("par kernel A2 no ligado al registro: {e:?}"))?;

    #[cfg(feature="a2-test-writer")]
    {
        use kernel_pair::{Phase,ShimAction};
        let action=kernel_pair::shim_action(bound.decision().decision,pair.phase)
            .map_err(|e|format!("estado de pareja kernel A2 imposible: {e:?}"))?;
        match action {
            ShimAction::PrepareBackup=>{
                let _new=read_staged_kernel(&pair.new_kernel)?;
                let old=read_active_kernel(&pair.old_kernel)?;
                escribir_en_hueco(SLOT,&old,UPD_KERNEL_SLOT_SIZE as u64)
                    .map_err(|e|format!("respaldo del kernel anterior: {e}"))?;
                let _=read_backup_kernel(&pair.old_kernel)?;
                let next=pair.advance(Phase::BackupReady)
                    .map_err(|e|format!("transición BackupReady: {e:?}"))?;
                let image=publish_pair_record(&image,next.clone())?;
                install_native_kernel(&image,next)?;
            }
            ShimAction::InstallNew=>{
                install_native_kernel(&image,pair)?;
            }
            ShimAction::RecoverInterruptedInstall=>{
                restore_old_kernel(&pair)?;
                let next=pair.advance(Phase::BackupReady)
                    .map_err(|e|format!("recuperación del staging: {e:?}"))?;
                let image=publish_pair_record(&image,next.clone())?;
                install_native_kernel(&image,next)?;
            }
            ShimAction::KeepNew=>{
                let _=read_active_kernel(&pair.new_kernel)?;
            }
            ShimAction::RequestRollback=>{
                let _=publish_native_revert(raw,&bound)?;
                let current=kernel_pair::pick(&image)
                    .map_err(|e|format!("SOSONXT.MET cambió: {e:?}"))?;
                if current.phase==Phase::Restored {
                    let _=read_active_kernel(&current.old_kernel)?;
                    return Ok(());
                }
                let reverting=if current.phase==Phase::Reverting {current.clone()}
                    else {current.advance(Phase::Reverting)
                        .map_err(|e|format!("transición Reverting: {e:?}"))?};
                let image=if reverting==current {image.clone()}
                    else {publish_pair_record(&image,reverting.clone())?};
                restore_old_or_verify(&reverting)?;
                let restored=reverting.advance(Phase::Restored)
                    .map_err(|e|format!("transición Restored: {e:?}"))?;
                let _=publish_pair_record(&image,restored)?;
            }
            ShimAction::RestoreOld=>{
                restore_native_old_and_mark(&image,pair)?;
            }
            ShimAction::KeepOld=>{
                let _=read_active_kernel(&pair.old_kernel)?;
            }
            ShimAction::MarkConfirmed=>{
                let _=read_active_kernel(&pair.new_kernel)?;
                let next=pair.advance(Phase::Confirmed)
                    .map_err(|e|format!("transición Confirmed: {e:?}"))?;
                let _=publish_pair_record(&image,next)?;
            }
        }
        Ok(())
    }
    #[cfg(not(feature="a2-test-writer"))]
    {
        use soso_update_core::txn::bootrec::Decision;
        match bound.decision().decision {
            Decision::Confirmado if pair.phase==kernel_pair::Phase::Confirmed
                || pair.phase==kernel_pair::Phase::Booted => {
                    let _=read_active_kernel(&pair.new_kernel)?;
                    Ok(())
                }
            Decision::Revertido if pair.phase==kernel_pair::Phase::Restored => {
                let _=read_active_kernel(&pair.old_kernel)?;
                Ok(())
            }
            _=>Err("OTA A2 EFI writer disabled in this build".into()),
        }
    }
}

fn read_pair_image()->Result<Vec<u8>,String> {
    let raw=leer_fichero_completo(NEXT_META,soso_update_core::txn::kernel_pair::IMAGE_SIZE+1)
        .ok_or_else(||"no pude leer SOSONXT.MET".to_string())?;
    if raw.len()!=soso_update_core::txn::kernel_pair::IMAGE_SIZE {
        return Err("SOSONXT.MET tiene un tamaño inesperado".into());
    }
    Ok(raw)
}

fn publish_pair_record(before:&[u8],next:soso_update_core::txn::kernel_pair::Record)
    ->Result<Vec<u8>,String> {
    let publication=soso_update_core::txn::kernel_pair::Publication::prepare(before,next)
        .map_err(|e|format!("no se pudo preparar SOSONXT.MET: {e:?}"))?;
    write_slot_file(NEXT_META,publication.offset(),publication.slot())
        .map_err(|e|format!("no se pudo publicar SOSONXT.MET: {e}"))?;
    let after=read_pair_image()?;
    publication.verify(&after).map_err(|e|format!("SOSONXT.MET no se relee: {e:?}"))?;
    Ok(after)
}

fn write_slot_file(path:&CStr16,offset:usize,bytes:&[u8])->Result<(),&'static str> {
    let mut fs=boot::get_image_file_system(boot::image_handle()).map_err(|_|"sin filesystem")?;
    let mut root=fs.open_volume().map_err(|_|"open_volume")?;
    let handle=root.open(path,FileMode::ReadWrite,FileAttribute::empty()).map_err(|_|"open slot")?;
    let mut file:RegularFile=handle.into_regular_file().ok_or("not regular")?;
    // Punto de confirmación de un solo sector: ver `write_slot_ordered`.
    soso_update_core::record::write_slot_ordered(bytes,|at,part| {
        file.set_position((offset+at) as u64).map_err(|_|"set_position")?;
        file.write(part).map_err(|_|"write slot")?;
        file.flush().map_err(|_|"flush slot")
    })
}

fn read_staged_kernel(expected:&soso_update_core::txn::journal::Contenido)->Result<Vec<u8>,String> {
    let mut raw=leer_fichero_bytes(NEXT_KERNEL,UPD_KERNEL_SLOT_SIZE)
        .ok_or_else(||"no pude leer SOSONXT.BIN".to_string())?;
    if raw.len()!=UPD_KERNEL_SLOT_SIZE {
        return Err("SOSONXT.BIN incompleto".into());
    }
    verify_staged_kernel(&raw,expected.size,&expected.hash)
        .map_err(|_|"hash del kernel staged no coincide".to_string())?;
    raw.truncate(expected.size as usize);
    Ok(raw)
}

fn read_active_kernel(expected:&soso_update_core::txn::journal::Contenido)->Result<Vec<u8>,String> {
    let size=usize::try_from(expected.size).map_err(|_|"tamaño kernel inválido".to_string())?;
    let data=leer_fichero_completo(KERNEL,size.saturating_add(1))
        .ok_or_else(||"no pude leer kernel-x86_64".to_string())?;
    if data.len()!=size || soso_update_core::hex_sha256(&data)!=expected.hash {
        return Err("kernel-x86_64 no coincide con la imagen esperada".into());
    }
    Ok(data)
}

fn read_backup_kernel(expected:&soso_update_core::txn::journal::Contenido)->Result<Vec<u8>,String> {
    let slot=leer_fichero_bytes(SLOT,UPD_KERNEL_SLOT_SIZE)
        .ok_or_else(||"no pude leer SOSOKRN.BIN".to_string())?;
    if slot.len()!=UPD_KERNEL_SLOT_SIZE {
        return Err("SOSOKRN.BIN incompleto".into());
    }
    let size=usize::try_from(expected.size).map_err(|_|"tamaño backup inválido".to_string())?;
    let data=slot.get(..size).ok_or_else(||"backup de kernel truncado".to_string())?.to_vec();
    if soso_update_core::hex_sha256(&data)!=expected.hash {
        return Err("hash del kernel retenido no coincide".into());
    }
    Ok(data)
}

fn restore_old_kernel(pair:&soso_update_core::txn::kernel_pair::Record)->Result<(),String> {
    let old=read_backup_kernel(&pair.old_kernel)?;
    escribir_fichero_exacto(KERNEL,&old).map_err(|e|format!("restaurar kernel anterior: {e}"))?;
    let _=read_active_kernel(&pair.old_kernel)?;
    Ok(())
}

#[cfg(feature="a2-test-writer")]
fn restore_old_or_verify(pair:&soso_update_core::txn::kernel_pair::Record)->Result<(),String> {
    if read_active_kernel(&pair.old_kernel).is_ok() {return Ok(());}
    restore_old_kernel(pair)
}

#[cfg(feature="a2-test-writer")]
fn restore_native_old_and_mark(before:&[u8],pair:soso_update_core::txn::kernel_pair::Record)
    ->Result<(),String> {
    use soso_update_core::txn::kernel_pair::Phase;
    if pair.phase==Phase::Restored {
        let _=read_active_kernel(&pair.old_kernel)?;
        return Ok(());
    }
    let reverting=if pair.phase==Phase::Reverting {pair}
        else {let next=pair.advance(Phase::Reverting)
            .map_err(|e|format!("transición Reverting: {e:?}"))?;
            let _=publish_pair_record(before,next.clone())?;next};
    restore_old_or_verify(&reverting)?;
    let image=read_pair_image()?;
    let restored=reverting.advance(Phase::Restored)
        .map_err(|e|format!("transición Restored: {e:?}"))?;
    let _=publish_pair_record(&image,restored)?;
    Ok(())
}

#[cfg(feature="a2-test-writer")]
fn install_native_kernel(before:&[u8],pair:soso_update_core::txn::kernel_pair::Record)
    ->Result<(),String> {
    use soso_update_core::txn::kernel_pair::Phase;
    if pair.phase!=Phase::BackupReady {return Err("backup kernel no está preparado".into());}
    let _=read_backup_kernel(&pair.old_kernel)?;
    let new=read_staged_kernel(&pair.new_kernel)?;
    let applying=pair.advance(Phase::Applying)
        .map_err(|e|format!("transición Applying: {e:?}"))?;
    let image=publish_pair_record(before,applying.clone())?;
    escribir_fichero_exacto(KERNEL,&new).map_err(|e|format!("instalar kernel nuevo: {e}"))?;
    let _=read_active_kernel(&pair.new_kernel)?;
    let installed=applying.advance(Phase::Installed)
        .map_err(|e|format!("transición Installed: {e:?}"))?;
    let _=publish_pair_record(&image,installed)?;
    Ok(())
}

#[cfg(feature="a2-test-writer")]
fn publish_native_revert(raw:&[u8],bound:&soso_update_core::txn::bootrec::BoundBootRecord)
    ->Result<Vec<u8>,String> {
    use soso_update_core::txn::bootrec::{BoundBootPublication,BoundBootRecord,Decision,NATIVE_SLOT_SIZE};
    if bound.decision().decision==Decision::Revertir {return Ok(raw.to_vec());}
    if !matches!(bound.decision().decision,Decision::Armado|Decision::Probando|Decision::Confirmado) {
        return Err("no se puede solicitar rollback desde esta decisión".into());
    }
    let mut next=bound.decision().clone();
    next.decision=Decision::Revertir;
    next.seq=next.seq.checked_add(1).filter(|n|*n<u64::MAX)
        .ok_or_else(||"secuencia de decisión agotada".to_string())?;
    let next=BoundBootRecord::new(next,bound.release_metadata_digest(),
        bound.transaction_metadata_digest()).map_err(|e|format!("decisión Revertir inválida: {e:?}"))?;
    let bytes=next.format().map_err(|e|format!("no se pudo formar Revertir: {e:?}"))?;
    let offset=next.decision().ranura()*NATIVE_SLOT_SIZE;
    let publication=BoundBootPublication::prepare(raw,offset,&bytes)
        .map_err(|e|format!("no se pudo preparar Revertir: {e:?}"))?;
    write_slot_file(TXN,offset,publication.slot()).map_err(|e|format!("publicar Revertir: {e}"))?;
    let after=read_decision_image()?.ok_or_else(||"registro A2 desapareció".to_string())?;
    publication.verify(&after).map_err(|e|format!("Revertir no se relee: {e:?}"))?;
    Ok(after)
}

/// Atiende el buzón de actualización. Devuelve una línea para el log.
pub fn atender() -> Option<String> {
    use soso_update_core::txn::bootrec::{BootLayout, BootRecord, BootRecError};
    // Until the native kernel-pair recovery contract is implemented, never
    // run the legacy mailbox/metadata writer on an expanded decision file.
    // Even an empty expanded record is an explicit layout boundary.
    match read_decision_image() {
        Ok(Some(raw)) if raw.len() == BootLayout::Native.size() => {
            return Some(match BootRecord::pick_layout(BootLayout::Native, &raw) {
                Ok(_) | Err(BootRecError::Registro(soso_update_core::RecordError::Vacia)) =>
                    "actualiza: registro nativo reconocido; OTA EFI en solo lectura".into(),
                Err(e) => format!("actualiza: registro nativo inválido ({e:?}); sin escritura"),
            });
        }
        Err(e) => return Some(format!("actualiza: {e}; sin escritura")),
        _ => {}
    }
    let mb = leer_fichero(BUZON)
        .as_deref()
        .map(Mailbox::parse)
        .unwrap_or_default();
    if let Some(meta) = leer_kernel_meta() {
        match after_interrupt(&meta, &mb) {
            AfterInterrupt::RecoverBackup => {
                if let Some(msg) = recuperar_interrumpido() {
                    return Some(msg);
                }
            }
            AfterInterrupt::CompleteProbandoMailbox { version } => {
                return match escribir_buzon(&Mailbox::format_probando(&version)) {
                    Ok(()) => Some(format!(
                        "actualiza: buzón PROBANDO recuperado (v{version})"
                    )),
                    Err(e) => Some(format!("actualiza: ERROR buzón PROBANDO: {e}")),
                };
            }
            AfterInterrupt::ContinueMailbox => {}
        }
    } else if let Some(msg) = recuperar_interrumpido() {
        return Some(msg);
    }
    let texto = leer_fichero(BUZON)?;
    let mb = Mailbox::parse(&texto);
    match mb.cmd {
        MailboxCmd::Probando { ref version } => {
            let v = version.clone();
            match revertir_kernel(&v) {
                Ok(()) => Some(format!(
                    "actualiza: revertido (arranque anterior falló, v{v})"
                )),
                Err(e) => Some(format!("actualiza: ERROR revertir: {e}")),
            }
        }
        MailboxCmd::Revertir => match revertir_kernel("") {
            Ok(()) => Some("actualiza: kernel restaurado desde copia".into()),
            Err(e) => Some(format!("actualiza: ERROR revertir: {e}")),
        },
        MailboxCmd::Kernel {
            size,
            hash,
            version,
        } => match aplicar_kernel(size, &hash, &version) {
            Ok(()) => Some(format!("actualiza: kernel {version} aplicado; probando")),
            Err(e) => Some(format!("actualiza: ERROR aplicar: {e}")),
        },
        MailboxCmd::Ok { .. } => {
            let _ = escribir_buzon(&soso_update_core::Mailbox::format_idle());
            let meta = leer_kernel_meta().unwrap_or_default().cerrada();
            let _ = escribir_kernel_meta(&meta);
            None
        }
        MailboxCmd::Idle | MailboxCmd::Revertido { .. } => None,
    }
}

/// ¿Hay una copia **identificada** del kernel que sustituyó la actualización a
/// `version`? El rescate sólo pide revertir el kernel si la hay: restaurar los
/// bytes sueltos del hueco, o los de una actualización anterior, es como se
/// acaba con una pareja mezclada.
pub(crate) fn hay_copia_de_kernel(version: &str) -> bool {
    leer_kernel_meta().is_some_and(|m| m.copia_de(version))
}

/// Deja pedida la vuelta atrás del kernel para este mismo arranque.
pub(crate) fn pedir_revertir_kernel() -> Result<(), &'static str> {
    escribir_buzon(&soso_update_core::Mailbox::format_revertir())
}

fn recuperar_interrumpido() -> Option<String> {
    let meta = leer_kernel_meta()?;
    if !meta.needs_recovery() {
        return None;
    }
    match revertir_desde_meta(&meta) {
        Ok(()) => Some(format!(
            "actualiza: recuperado tras corte (fase {:?})",
            meta.phase
        )),
        Err(e) => Some(format!("actualiza: ERROR recuperar: {e}")),
    }
}

fn aplicar_kernel(size: u64, hash_hex: &str, version: &str) -> Result<(), String> {
    let registro_actual = registro()?;
    if let Some(rec) = &registro_actual {
        if rec.version_minima.is_some() && (!rec.permite_version(version)
            || !rec.permite_version(&rec.version_anterior)
            || version != rec.version_nueva
            || rec.decision != soso_update_core::txn::bootrec::Decision::Armado)
        {
            return Err("kernel incompatible con el registro de arranque".into());
        }
    }
    if size == 0 || size as usize > UPD_KERNEL_SLOT_SIZE {
        return Err(format!("tamaño de kernel inválido: {size}"));
    }
    let staged = leer_fichero_bytes(SLOT, UPD_KERNEL_SLOT_SIZE)
        .ok_or_else(|| "no pude leer SOSOKRN.BIN".to_string())?;
    verify_staged_kernel(&staged, size, hash_hex)
        .map_err(|_| "hash del kernel en el hueco no coincide".to_string())?;
    let nuevo = staged[..size as usize].to_vec();

    // Un byte de más para distinguir «cabe justo» de «no cabe»: una copia
    // recortada pasa su propio hash y al restaurarla la máquina no arranca. Se
    // comprueba antes de tocar el hueco.
    let viejo = leer_fichero_completo(KERNEL, UPD_KERNEL_SLOT_SIZE + 1)
        .ok_or_else(|| "no pude leer kernel-x86_64".to_string())?;
    if viejo.len() > UPD_KERNEL_SLOT_SIZE {
        return Err("el kernel actual no cabe en SOSOKRN.BIN; sin copia no se actualiza".into());
    }
    let (backup_size, backup_hash) = soso_update_core::backup_digest(&viejo);

    let mut meta = KernelMeta::staged(version, size, hash_hex);
    meta.backup_size = backup_size;
    meta.backup_hash = backup_hash.clone();
    if let Some(rec) = &registro_actual {
        if rec.version_minima.is_some() {
            meta.backup_version = rec.version_anterior.clone();
        }
    }
    // El hueco pasa de kernel nuevo a backup. No marcar Applying hasta que
    // la copia esté en disco: un corte a medias dejaría el slot ilegible y
    // `needs_recovery` intentaría restaurar basura.
    // El hueco tiene que seguir midiendo 64 MiB. Recortarlo al ELF hacía que
    // el kernel dejara de verlo y la siguiente actualización pidiera el live.
    escribir_en_hueco(SLOT, &viejo, UPD_KERNEL_SLOT_SIZE as u64)
        .map_err(|e| format!("copia backup en hueco: {e}"))?;

    meta.phase = KernelPhase::BackupReady;
    escribir_kernel_meta(&meta).map_err(|e| format!("meta backup: {e}"))?;

    meta.phase = KernelPhase::Applying;
    escribir_kernel_meta(&meta).map_err(|e| format!("meta applying: {e}"))?;

    escribir_fichero_exacto(KERNEL, &nuevo).map_err(|e| format!("escribir kernel nuevo: {e}"))?;

    meta.phase = KernelPhase::Probando;
    escribir_kernel_meta(&meta).map_err(|e| format!("meta probando: {e}"))?;

    let payload = soso_update_core::Mailbox::format_probando(version);
    escribir_buzon(&payload).map_err(|e| format!("escribir PROBANDO: {e}"))
}

fn revertir_kernel(version: &str) -> Result<(), String> {
    let meta = leer_kernel_meta().unwrap_or_default();
    revertir_desde_meta(&meta).map_err(|e| e.to_string())?;
    let ver = if version.is_empty() {
        meta.version.as_str()
    } else {
        version
    };
    let ver = if ver.is_empty() { "?" } else { ver };
    let payload = soso_update_core::Mailbox::format_revertido(ver);
    escribir_buzon(&payload).map_err(|e| format!("escribir REVERTIDO: {e}"))
}

fn revertir_desde_meta(meta: &KernelMeta) -> Result<(), String> {
    if let Some(rec) = registro()? {
        if !meta.backup_permitido(&rec) {
            return Err("copia de kernel incompatible o sin versión de origen; rescate manual necesario".into());
        }
    }
    if meta.backup_size > 0 && meta.backup_hash.len() == 64 {
        let slot = leer_fichero_bytes(SLOT, UPD_KERNEL_SLOT_SIZE)
            .ok_or_else(|| "no pude leer SOSOKRN.BIN".to_string())?;
        let backup = meta
            .verify_backup(&slot)
            .map_err(|e| format!("backup inválido: {e:?}"))?;
        escribir_fichero_exacto(KERNEL, backup)
            .map_err(|e| format!("restaurar kernel-x86_64: {e}"))?;
        let _ = escribir_kernel_meta(&KernelMeta::idle());
        return Ok(());
    }
    revertir_kernel_legacy()
}

fn revertir_kernel_legacy() -> Result<(), String> {
    let backup = leer_fichero_bytes(SLOT, UPD_KERNEL_SLOT_SIZE)
        .ok_or_else(|| "no pude leer copia en SOSOKRN.BIN".to_string())?;
    // Sin identidad, el tamaño lo dice el propio ELF. Quitar los ceros del final
    // no vale: un ELF acaba en ceros y quedaba corto, sin arrancar.
    let len = soso_update_core::kernel_apply::elf_len(&backup, backup.len() as u64)
        .ok_or_else(|| "el hueco no contiene un kernel; nada que restaurar".to_string())?;
    escribir_fichero_exacto(KERNEL, &backup[..len as usize])
        .map_err(|e| format!("restaurar kernel-x86_64 (legacy): {e}"))
}

fn leer_kernel_meta() -> Option<KernelMeta> {
    let raw = leer_fichero_bytes(META, KERNEL_META_SIZE)?;
    let text = core::str::from_utf8(&raw).ok()?;
    KernelMeta::parse(text).ok()
}

fn escribir_kernel_meta(meta: &KernelMeta) -> Result<(), &'static str> {
    escribir_fichero_exacto(META, &meta.format())
}

fn escribir_buzon(payload: &[u8]) -> Result<(), &'static str> {
    escribir_fichero_exacto(BUZON, payload)
}

fn leer_fichero(path: &CStr16) -> Option<String> {
    let data = leer_fichero_bytes(path, 4096)?;
    Some(String::from_utf8_lossy(&data).into_owned())
}

fn leer_fichero_completo(path: &CStr16, max: usize) -> Option<Vec<u8>> {
    let mut fs = boot::get_image_file_system(boot::image_handle()).ok()?;
    let mut root = fs.open_volume().ok()?;
    let handle = root.open(path, FileMode::Read, FileAttribute::empty()).ok()?;
    let mut f = handle.into_regular_file()?;
    let mut data = Vec::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        if data.len() + n > max {
            data.extend_from_slice(&buf[..max.saturating_sub(data.len())]);
            break;
        }
        data.extend_from_slice(&buf[..n]);
    }
    Some(data)
}

fn leer_fichero_bytes(path: &CStr16, max: usize) -> Option<Vec<u8>> {
    leer_fichero_completo(path, max)
}

/// Escribe `data` al principio del hueco y deja el fichero en `tamano` bytes.
/// No lo encoge: el kernel lo localiza por ese tamaño exacto.
fn escribir_en_hueco(path: &CStr16, data: &[u8], tamano: u64) -> Result<(), &'static str> {
    if data.len() as u64 > tamano {
        return Err("no cabe en el hueco");
    }
    let mut fs = boot::get_image_file_system(boot::image_handle()).map_err(|_| "sin filesystem")?;
    let mut root = fs.open_volume().map_err(|_| "open_volume")?;
    let handle = root
        .open(path, FileMode::CreateReadWrite, FileAttribute::empty())
        .map_err(|_| "open")?;
    let mut f: RegularFile = handle.into_regular_file().ok_or("not regular")?;
    let size = f.get_boxed_info::<FileInfo>().map_err(|_| "get_info")?.file_size();
    if size < tamano {
        fijar_tamano(&mut f, tamano)?;
    }
    let _ = f.set_position(0);
    f.write(data).map_err(|_| "write")?;
    let cero = alloc::vec![0u8; 64 * 1024];
    let mut off = data.len() as u64;
    while off < tamano {
        let n = ((tamano - off) as usize).min(cero.len());
        f.write(&cero[..n]).map_err(|_| "write")?;
        off += n as u64;
    }
    f.flush().map_err(|_| "flush")
}

fn fijar_tamano(f: &mut RegularFile, size: u64) -> Result<(), &'static str> {
    let info = f.get_boxed_info::<FileInfo>().map_err(|_| "get_info")?;
    if info.file_size() >= size {
        return Ok(());
    }
    cambiar_tamano(f, &info, size).map_err(|_| "set_info")
}

fn escribir_fichero_exacto(path: &CStr16, data: &[u8]) -> Result<(), &'static str> {
    let mut fs = boot::get_image_file_system(boot::image_handle())
        .map_err(|_| "sin filesystem")?;
    let mut root = fs.open_volume().map_err(|_| "open_volume")?;
    let handle = root
        .open(path, FileMode::CreateReadWrite, FileAttribute::empty())
        .map_err(|_| "open")?;
    let mut f: RegularFile = handle.into_regular_file().ok_or("not regular")?;
    let _ = f.set_position(0);
    f.write(data).map_err(|_| "write")?;
    f.flush().map_err(|_| "flush")?;
    truncar_fichero(&mut f, data.len() as u64)
}

fn truncar_fichero(f: &mut RegularFile, size: u64) -> Result<(), &'static str> {
    let info = f.get_boxed_info::<FileInfo>().map_err(|_| "get_info")?;
    if info.file_size() == size {
        return Ok(());
    }
    cambiar_tamano(f, &info, size).map_err(|_| "set_info")
}

/// Cambia el tamaño del fichero y nada más. Las fechas van a cero, que en
/// `SetInfo` significa «no tocar»: devolver las leídas no vale, porque las
/// entradas que crean nuestras imágenes traen 1980-0-0 y EDK2 rechaza entonces
/// la petición entera. El síntoma era que el kernel nuevo sólo se instalaba si
/// no era más pequeño que el anterior.
pub(crate) fn cambiar_tamano(f: &mut RegularFile, info: &FileInfo, size: u64) -> uefi::Result {
    let mut buf = alloc::vec![0u8; 1024];
    let nuevo = FileInfo::new(
        &mut buf,
        size,
        info.physical_size(),
        Time::invalid(),
        Time::invalid(),
        Time::invalid(),
        info.attribute(),
        info.file_name(),
    )
    .map_err(|_| uefi::Status::BUFFER_TOO_SMALL)?;
    f.set_info(nuevo)?;
    f.flush()
}
