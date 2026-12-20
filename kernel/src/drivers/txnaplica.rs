//! Recuperador temprano de actualizaciones (entrega U5).
//!
//! Corre **justo después de montar sosofs y antes de cargar firmware de `/lib`
//! y de arrancar `/bin/init`**. Ese sitio no es casual: si una actualización se
//! quedó a medias, nadie puede consumir un `/lib` mezclado ni ejecutar un
//! `/bin/init` que quizá sea el nuevo con el resto viejo.
//!
//! Aquí sólo está la E/S. La decisión la toma `reconcile` (U0) y la ejecución
//! `aplicador` (U5), los dos en `soso-update-core` y probados en host, cortando
//! en cada paso.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use soso_update_core::txn::aplicador::{self, De, Sistema};
use soso_update_core::txn::bootrec::{BootRecError, BootRecord, Decision, BOOTREC_SIZE};
use soso_update_core::txn::journal::Journal;
use soso_update_core::txn::punto::Punto;
use soso_update_core::txn::reconcile::{reconcile, EstadoEsp, EstadoJournal, Recuperacion};
use soso_update_core::RecordError;

use crate::drivers::espfat;

const DIR_BASE: &str = "/var/lib/soso-update";

/// Ejecuta lo que toque. Devuelve `false` si el arranque **no** debe seguir
/// como normal (pareja incoherente: hace falta diagnóstico desde el live).
pub fn recuperar() -> bool {
    if crate::task::v12_io::root_test() {
        #[cfg(feature = "v12-native-ota-writer-dev")]
        if crate::task::v12_io::installed_root() {
            let Some(_window) = crate::drivers::live_disk::begin_native_recovery() else {
                crate::println!("V12_OTA_BOOT_REJECTED: early recovery lease unavailable");
                return false;
            };
            // Drop seals the lease on every return, including rejection.
            return recuperar_v12_readonly();
        }
        return recuperar_v12_readonly();
    }
    // A protected root that failed native admission, or a native decision
    // selected with a legacy kernel mount, must never enter legacy recovery.
    if crate::drivers::live_disk::protected_root()
        || crate::drivers::updslot::native_layout_detected()
    {
        crate::println!("V12_OTA_BOOT_REJECTED: native root not admitted");
        return false;
    }
    if crate::fs::FS.get().is_none() {
        return true;
    }
    let esp = leer_bootrec();
    // Sin registro en la ESP no hay ninguna operación armada: el camino normal.
    let dir = match &esp {
        EstadoEsp::Registro(r) => r.dir.clone(),
        _ => match buscar_dir_unico() {
            Some(d) => d,
            None => return true,
        },
    };
    let diario = leer_diario(&dir);
    if matches!(esp, EstadoEsp::Ausente) && matches!(diario, EstadoJournal::Ausente) {
        return true;
    }

    if let EstadoEsp::Registro(rec) = &esp {
        if rec.version_minima.is_some() {
            if rec.seq == u64::MAX || !rec.permite_version(rec.version_efectiva())
                || (matches!(rec.decision, Decision::Armado | Decision::Probando)
                    && (!rec.permite_version(&rec.version_nueva) || !rec.permite_version(&rec.version_anterior)))
            {
                crate::println!("txn: versión incompatible con el suelo de arranque");
                return false;
            }
            if let EstadoJournal::Diario(j) = &diario {
                if matches!(rec.decision, Decision::Armado | Decision::Probando | Decision::Revertir)
                    && (j.version_nueva != rec.version_nueva || j.version_anterior != rec.version_anterior)
                {
                    crate::println!("txn: versiones del diario incompatibles con el registro");
                    return false;
                }
            }
        }
    }
    let accion = reconcile(&esp, &diario);
    crate::println!("txn: {accion:?}");
    crate::otalog!("arranque: reconciliación → {accion:?}");

    match accion {
        Recuperacion::Normal => true,
        Recuperacion::Descartar(_) => true,
        Recuperacion::RetrocederAPreparado(_) => true,
        Recuperacion::Aplicar(id) => {
            let ok = ejecutar(&dir, diario, true);
            if ok {
                // Paso 4 del orden de aplicación: la pareja nueva queda a
                // prueba. Si el arranque no llega a confirmarse, el siguiente
                // encontrará esto y la deshará.
                if !publicar(&esp, Decision::Probando, id) { return false; }
                // Y hasta que se acredite, esas rutas no las toca nadie: la
                // reversión saldría de unos respaldos que describen el sistema
                // tal como estaba, no como lo dejara otro programa.
                crate::drivers::txnlock::tomar_por_el_kernel();
            }
            ok
        }
        Recuperacion::Revertir(id) => {
            let ok = ejecutar(&dir, diario, false);
            if ok {
                // Publicar la decisión es parte de deshacer, no un adorno: sin
                // esto la ESP se queda diciendo «probando» con la versión
                // vieja ya puesta, y el primer programa que salde la
                // acreditación la da por buena —confirmando una versión que
                // acabamos de quitar—.
                if !publicar(&esp, Decision::Revertido, id) { return false; }
            }
            ok
        }
        Recuperacion::PublicarProbando(id) => {
            if !publicar(&esp, Decision::Probando, id) { return false; }
            crate::drivers::txnlock::tomar_por_el_kernel();
            true
        }
        Recuperacion::CompletarConfirmacion(id) => {
            publicar(&esp, Decision::Confirmado, id)
        }
        Recuperacion::CompletarReversion(id) => {
            publicar(&esp, Decision::Revertido, id)
        }
        Recuperacion::Rescatar(punto) => rescatar(&esp, punto, diario, &dir),
        Recuperacion::Diagnostico(motivo) => {
            crate::println!(
                "txn: PAREJA INCOHERENTE ({motivo:?}) — no arranco así; \
                 recupera desde el USB live"
            );
            crate::otalog!("arranque: pareja incoherente ({motivo:?})");
            false
        }
    }
}

/// Until the V12 transaction writer is connected, only an unambiguously
/// clean root may boot. Never silently skip an armed or unreadable update.
fn recuperar_v12_readonly() -> bool {
    use crate::task::v12_io::{boot_read,boot_list};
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
                        #[cfg(feature = "v12-native-ota-writer-dev")]
                        if e == "decision or release floor" {
                            match crate::drivers::live_disk::rehearse_native_terminal(&slot, &bytes) {
                                Ok(false) => {
                                    #[cfg(feature = "v12-test-ota-guest-write")]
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
                                    // a successful test write. Only a new
                                    // boot can admit the durable decision.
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
        // With a floor, read the actual root release, not just the two
        // versions declared by the ESP. Never admit a pending decision.
        let release = if rec.version_minima.is_some() {
            match boot_read("/etc/soso-release") {
                Ok(Some(bytes)) => Some(bytes),
                _ => {
                    crate::println!("V12_OTA_BOOT_REJECTED: decision or release floor");
                    return false;
                }
            }
        } else { None };
        let version = release.as_deref().and_then(|bytes| {
            let text = core::str::from_utf8(bytes).ok()?;
            let mut versions = text.lines().filter_map(|line| line.strip_prefix("version="));
            let version = versions.next()?;
            if versions.next().is_some() { return None; }
            Some(version)
        });
        if !rec.permite_arranque_sin_recuperacion(version) {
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

fn ejecutar(dir: &str, diario: EstadoJournal, aplicar: bool) -> bool {
    let EstadoJournal::Diario(mut j) = diario else {
        return false;
    };
    let mut sis = Vfs { dir: String::from(dir) };
    let r = if aplicar {
        aplicador::aplicar(&mut j, &mut sis)
    } else {
        aplicador::revertir(&mut j, &mut sis)
    };
    match r {
        Ok(()) => {
            let verbo = if aplicar { "aplicada" } else { "revertida" };
            crate::println!("txn: actualización {verbo} ({} entradas)", j.entradas.len());
            crate::otalog!("arranque: operación {verbo}, {} entradas", j.entradas.len());
            true
        }
        Err(e) => {
            crate::println!("txn: fallo {e:?} — no arranco con una pareja a medias");
            crate::otalog!("arranque: fallo del aplicador {e:?}");
            false
        }
    }
}

/// Restaura un **punto retenido** (U5d): la vuelta atrás pedida desde fuera del
/// sistema actualizado, que no depende de la operación en curso.
///
/// No lleva diario de progreso y no le hace falta: cada paso es idempotente, así
/// que un corte a mitad se arregla repitiéndolo entero en el arranque siguiente
/// —el registro sigue diciendo `rescatar` hasta que termina—.
fn rescatar(
    esp: &EstadoEsp,
    punto: soso_update_core::txn::TxnId,
    diario: EstadoJournal,
    // Directorio de la **operación** (el del registro de arranque), que no
    // tiene por qué ser el del punto: se rescata un punto retenido, y el
    // diario que hay que cerrar es el de la operación en curso.
    dir_op: &str,
) -> bool {
    let dir = punto.dir();
    let ruta = format!("{DIR_BASE}/{dir}/punto.rec");
    let datos = if crate::task::v12_io::root_test() {
        crate::task::v12_io::boot_read(&ruta).ok().flatten()
    } else {
        crate::vfs::resolve(&ruta).ok().and_then(|i| crate::vfs::read_file(i).ok())
    };
    let Some(datos) = datos else {
        crate::println!("txn: rescate pedido pero no encuentro el punto en {ruta}");
        crate::otalog!("arranque: rescate sin punto en disco");
        return false;
    };
    let p = match Punto::parse(&datos) {
        Ok(p) => p,
        Err(e) => {
            crate::println!("txn: el punto de rescate está ilegible ({e:?})");
            return false;
        }
    };
    if let EstadoEsp::Registro(rec) = esp {
        if rec.version_minima.is_some() && (!rec.permite_version(&p.version) || p.version != rec.version_anterior) {
            crate::println!("txn: punto de rescate incompatible con el suelo");
            return false;
        }
    }
    // Reserve both remaining EFI decisions (restored-at-trial and
    // accreditation) and the legacy journal closure before touching data.
    let EstadoEsp::Registro(rec) = esp else { return false; };
    if !rec.seq.checked_add(2).is_some_and(|last| last < u64::MAX) {
        crate::println!("txn: secuencia de rescate agotada");
        return false;
    }
    if let EstadoJournal::Diario(j) = &diario {
        if soso_update_core::txn::rescate::reserva_cierre(j).is_err() {
            crate::println!("txn: secuencia de diario insuficiente para rescate");
            return false;
        }
    }
    if crate::task::v12_io::root_test() {
        let EstadoJournal::Diario(j) = &diario else { return false; };
        let Some(guid) = crate::drivers::live_disk::esp_guid() else { return false; };
        if let Err(e) = p.validar_rescate_nativo(rec, j, &alloc::string::ToString::to_string(&guid)) {
            crate::println!("txn: punto nativo no acreditado ({e:?})");
            return false;
        }
        // The native retained-point executor still needs per-entry
        // evidence and a dedicated EFI publisher. Do not enter the
        // legacy restoration/closure sequence on this root.
        return false;
    }
    let mut sis = Vfs { dir: String::from(&dir) };
    // Se comprueba **entero antes** de escribir nada: restaurar a medias desde
    // un punto roto deja una pareja mezclada, que es lo que se quiere evitar.
    if let Err(e) = p.verificar(&mut sis) {
        crate::println!("txn: el punto de rescate no está completo ({e:?}); no lo uso");
        crate::otalog!("arranque: punto de rescate incompleto {e:?}");
        return false;
    }
    match aplicador::restaurar(&p.entradas, &mut sis) {
        Ok(()) => {
            crate::println!(
                "txn: restaurada la versión {} desde el punto ({} entradas)",
                p.version,
                p.entradas.len()
            );
            crate::otalog!("arranque: restaurada {} desde punto retenido", p.version);
            // El diario de la operación deshecha se cierra **antes** de publicar
            // la decisión: si se corta en medio, el registro sigue diciendo
            // `rescatar` y el arranque siguiente repite el rescate entero, que
            // es idempotente. Al revés quedaría una pareja incoherente.
            if let EstadoJournal::Diario(mut j) = diario {
                if soso_update_core::txn::rescate::cerrar_diario_durable(
                    &mut j, |next| escribir_diario(dir_op, next),
                ).is_err() {
                    crate::println!("txn: no pude cerrar el diario tras el rescate");
                    crate::otalog!("arranque: diario abierto tras rescatar");
                    return false;
                }
            }
            // A prueba: falta que este arranque llegue a init. Si no llega, el
            // siguiente lo verá y lo dirá en vez de repetir la restauración.
            if !publicar(esp, Decision::RestauradoAPrueba, punto) { return false; }
            crate::drivers::txnlock::tomar_por_el_kernel();
            true
        }
        Err(e) => {
            crate::println!("txn: fallo restaurando el punto ({e:?})");
            crate::otalog!("arranque: fallo restaurando punto {e:?}");
            false
        }
    }
}

/// Confirma la pareja: primero la evidencia en sosofs, después la decisión en
/// la ESP. Si se corta entre las dos, `reconcile` lo completa al arrancar.
/// PID 1's shell-readiness confirmation for the disposable format-4 OTA
/// path. It first verifies the actual running kernel/root pair, advances the
/// durable journal, then publishes Confirmado in a separate EFI slot.
#[cfg(feature = "v12-test-ota-guest-write")]
fn confirmar_a2_guest()->Option<bool> {
    use soso_update_core::txn::bootrec::{BoundBootRecord,BootRecError,Decision,BootLayout,BootRecord};
    use soso_update_core::RecordError;
    let _window=crate::drivers::live_disk::begin_native_confirmation()?;
    let slot=crate::drivers::live_disk::NativeOtaDecision::certify().ok()?;
    let bytes=slot.read().ok()?;
    if slot.layout()!=BootLayout::Native {return Some(false);}
    let bound=match BoundBootRecord::pick(&bytes) {
        Ok(bound)=>bound,
        Err(_)=>match BootRecord::pick_layout(BootLayout::Native,&bytes) {
            Err(BootRecError::Registro(RecordError::Vacia))=>return Some(true),
            Ok(old)=>return Some(matches!(old.decision,Decision::Idle|Decision::Confirmado|Decision::Revertido)),
            _=>return Some(false),
        },
    };
    match bound.decision().decision {
        Decision::Confirmado|Decision::Revertido=>return Some(true),
        Decision::Probando=>{},
        _=>return Some(false),
    }
    let guid=alloc::string::ToString::to_string(&crate::drivers::live_disk::esp_guid()?);
    if !crate::task::v12_io::ota_guest_fixture_matches(&guid,&bound.decision().id)
        || slot.verify_native_idle_pair().is_err() {
        return Some(false);
    }
    let start=slot.decision_start_bytes()?;
    if crate::task::v12_io::boot_confirm_trial_a2(&bound,&guid).is_err() {
        crate::println!("V12_OTA_A2_HEALTH_EVIDENCE_REJECTED");
        return Some(false);
    }
    let (plan,report)=match crate::task::v12_io::boot_terminal_plan_a2(&bytes,start,4096,&guid) {
        Ok(value)=>value,
        Err(e)=>{
            crate::println!("V12_OTA_A2_CONFIRM_PLAN_REJECTED: {e:?}");
            return Some(false);
        },
    };
    let Some(retained)=report.referenced_kernel.as_ref() else {return Some(false);};
    if slot.verify_retained_kernel(retained).is_err() {return Some(false);}
    if crate::drivers::live_disk::publish_a2_confirmation(&plan).is_err() {
        crate::println!("V12_OTA_A2_CONFIRMATION_NOT_PUBLISHED");
        return Some(false);
    }
    crate::drivers::txnlock::liberar_del_kernel();
    crate::println!("V12_OTA_A2_PAIR_CONFIRMED");
    crate::otalog!("arranque: pareja A2 confirmada por PID 1");
    Some(true)
}

pub fn confirmar() -> bool {
    // The disposable format-4 path confirms only through PID 1's health gate.
    if crate::task::v12_io::root_test() {
        #[cfg(feature = "v12-test-ota-guest-write")]
        if crate::task::v12_io::installed_root() {
            // None means no disposable A2 fixture; production remains a no-op.
            return confirmar_a2_guest().unwrap_or(true);
        }
        // V12 production remains read-only until hardware and QEMU
        // acceptance are complete.
        return true;
    }
    let esp = leer_bootrec();
    // Sin registro no hay nada que acreditar. Se calla: en una máquina sin
    // hueco en la ESP esto pasa en cada invocación del cliente.
    let EstadoEsp::Registro(rec) = &esp else {
        return true;
    };
    match rec.decision {
        // La pareja nueva se acredita.
        Decision::Probando => {
            let dir = rec.dir.clone();
            if let EstadoJournal::Diario(mut j) = leer_diario(&dir) {
                if j.avanzar(soso_update_core::txn::TxnEvent::PruebaSuperada).is_ok() {
                    let _ = escribir_diario(&dir, &j);
                }
            }
            if !publicar(&esp, Decision::Confirmado, rec.id) { return false; }
            crate::drivers::txnlock::liberar_del_kernel();
            crate::println!("txn: pareja confirmada ({})", rec.version_nueva);
            crate::otalog!("arranque: pareja confirmada");
        }
        // La versión restaurada sí arranca: la vuelta atrás queda cerrada.
        Decision::RestauradoAPrueba => {
            if !publicar(&esp, Decision::Revertido, rec.id) { return false; }
            crate::drivers::txnlock::liberar_del_kernel();
            crate::println!("txn: versión restaurada acreditada ({})", rec.version_anterior);
            crate::otalog!("arranque: versión restaurada acreditada");
        }
        // Ya cerrado: acreditar es idempotente y el cliente lo salda en cada
        // orden, así que aquí no hay nada que decir.
        _ => {}
    }
    true
}

/// El sistema, visto por el aplicador. Las rutas del diario son relativas a la
/// raíz; el área de preparación y el respaldo cuelgan del directorio de la
/// operación.
struct Vfs {
    dir: String,
}

impl Vfs {
    fn ruta(&self, de: De, rel: &str) -> String {
        match de {
            De::Preparado => format!("{DIR_BASE}/{}/etapa/{rel}", self.dir),
            De::Respaldo => format!("{DIR_BASE}/{}/respaldo/{rel}", self.dir),
        }
    }
}

impl Sistema for Vfs {
    fn leer(&mut self, de: De, rel: &str) -> Option<Vec<u8>> {
        let ruta = self.ruta(de, rel);
        if crate::task::v12_io::root_test() {
            return crate::task::v12_io::boot_read(&ruta).ok().flatten();
        }
        let ino = crate::vfs::resolve(&ruta).ok()?;
        crate::vfs::read_file(ino).ok()
    }

    fn escribir(&mut self, rel: &str, datos: &[u8]) -> Result<(), ()> {
        let destino = format!("/{rel}");
        if crate::task::v12_io::root_test() {
            return crate::task::v12_io::boot_write(&destino,datos,modo_nuevo_v12(&destino,datos)).map_err(|_|());
        }
        crear_arbol(parent_of(&destino));
        let (dir, nombre) = split_padre(&destino).ok_or(())?;
        let padre = crate::vfs::resolve(dir).map_err(|_| ())?;
        let mtime = crate::time::wall_secs();
        let _ = crate::vfs::unlink(padre, nombre);
        crate::vfs::create_file(padre, nombre, datos, mtime)
            .map(|_| ())
            .map_err(|_| ())
    }

    fn borrar(&mut self, rel: &str) -> Result<(), ()> {
        let destino = format!("/{rel}");
        if crate::task::v12_io::root_test() {
            return crate::task::v12_io::boot_remove(&destino).map_err(|_|());
        }
        let Some((dir, nombre)) = split_padre(&destino) else {
            return Ok(());
        };
        let Ok(padre) = crate::vfs::resolve(dir) else {
            return Ok(());
        };
        // Que ya no esté no es un error: la operación es idempotente.
        let _ = crate::vfs::unlink(padre, nombre);
        Ok(())
    }

    fn guardar_diario(&mut self, j: &Journal) -> Result<(), ()> {
        escribir_diario(&self.dir, j)
    }
}

/// Legacy OTA manifests do not encode modes. For newly created system
/// files use the same conservative inference as migration; existing
/// regular files retain their metadata in boot_write.
fn modo_nuevo_v12(path:&str,data:&[u8])->u16 {
    if sosofs::policy::PRIVATE_PATHS.contains(&path) {0o600}
    else if data.starts_with(b"\x7fELF") || data.starts_with(b"#!") {0o755}
    else {0o644}
}

fn parent_of(path: &str) -> &str {
    path.rfind('/').filter(|&i| i > 0).map_or("/", |i| &path[..i])
}

fn split_padre(path: &str) -> Option<(&str, &str)> {
    let i = path.rfind('/')?;
    let nombre = &path[i + 1..];
    if nombre.is_empty() {
        return None;
    }
    Some((if i == 0 { "/" } else { &path[..i] }, nombre))
}

fn crear_arbol(dir: &str) {
    let mtime = crate::time::wall_secs();
    let mut actual = match crate::vfs::resolve("/") {
        Ok(r) => r,
        Err(_) => return,
    };
    for parte in dir.trim_start_matches('/').split('/') {
        if parte.is_empty() {
            continue;
        }
        actual = match crate::vfs::lookup(actual, parte) {
            Ok(i) => i,
            Err(_) => match crate::vfs::mkdir(actual, parte, mtime) {
                Ok(i) => i,
                Err(_) => return,
            },
        };
    }
}

// ── Registros ────────────────────────────────────────────────────────────

fn leer_bootrec() -> EstadoEsp {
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
        Err(_) => EstadoEsp::Roto,
    }
}

/// Publica una decisión en la ESP, por turnos de ranura.
fn publicar(esp: &EstadoEsp, decision: Decision, id: soso_update_core::txn::TxnId) -> bool {
    let EstadoEsp::Registro(actual) = esp else { return false; };
    let mut nuevo = actual.clone();
    nuevo.decision = decision;
    nuevo.id = id;
    let Some(seq) = actual.seq.checked_add(1) else { return false; };
    nuevo.seq = seq;
    let Ok(bytes) = nuevo.format() else { return false; };
    let offset = (nuevo.ranura() * soso_update_core::SLOT_SIZE) as u64;
    if crate::drivers::updslot::write(soso_abi::UPD_WHICH_TXN, offset, &bytes).is_err() {
        crate::println!("txn: no pude publicar {decision:?} en SOSOTXN.BIN");
        return false;
    }
    crate::otalog!("arranque: registro de arranque → {decision:?}");
    true
}

fn copias(dir: &str) -> (String, String) {
    (
        format!("{DIR_BASE}/{dir}/diario.0"),
        format!("{DIR_BASE}/{dir}/diario.1"),
    )
}

fn leer_diario(dir: &str) -> EstadoJournal {
    let (a, b) = copias(dir);
    let leer = |p: &str| {
        crate::vfs::resolve(p)
            .ok()
            .and_then(|i| crate::vfs::read_file(i).ok())
            .unwrap_or_default()
    };
    let (da, db) = (leer(&a), leer(&b));
    if da.is_empty() && db.is_empty() {
        return EstadoJournal::Ausente;
    }
    match Journal::pick(&[&da, &db]) {
        Ok(j) => EstadoJournal::Diario(j),
        Err(_) => EstadoJournal::Roto,
    }
}

/// Escribe el diario en la copia que le toca por secuencia: una escritura
/// cortada no puede llevarse por delante la anterior.
fn escribir_diario(dir: &str, j: &Journal) -> Result<(), ()> {
    let (a, b) = copias(dir);
    if crate::task::v12_io::root_test() {
        use crate::task::v12_io::{boot_read, boot_write};
        // Only early kernel recovery may enter this path; the native
        // boot_read/write helpers enforce PID 0 and the authorized root.
        if dir != j.id.dir() { return Err(()); }
        let paths = [&a, &b];
        let before = [boot_read(&a).map_err(|_|())?, boot_read(&b).map_err(|_|())?];
        let bytes = j.prepare_native_advance([before[0].as_deref(),before[1].as_deref()])
            .map_err(|_|())?;
        let index = (j.seq % 2) as usize;
        boot_write(paths[index], &bytes, 0o600).map_err(|_|())?;
        let after = [boot_read(&a).map_err(|_|())?, boot_read(&b).map_err(|_|())?];
        if after[index].as_deref()!=Some(bytes.as_slice())
            || after[1-index]!=before[1-index]
            || Journal::pick_native([after[0].as_deref(),after[1].as_deref()]).map_err(|_|())? != *j {
            return Err(());
        }
        return Ok(());
    }
    let destino = if j.seq % 2 == 0 { a } else { b };
    let (padre, nombre) = split_padre(&destino).ok_or(())?;
    let ino_padre = crate::vfs::resolve(padre).map_err(|_| ())?;
    let mtime = crate::time::wall_secs();
    let datos = j.format();
    let _ = crate::vfs::unlink(ino_padre, nombre);
    crate::vfs::create_file(ino_padre, nombre, &datos, mtime)
        .map(|_| ())
        .map_err(|_| ())
}

/// Sin registro en la ESP, busca si hay una única operación en sosofs. Sirve
/// para el caso «la ESP se borró con el rootfs a medias», que `reconcile`
/// resuelve deshaciendo.
fn buscar_dir_unico() -> Option<String> {
    let ino = crate::vfs::resolve(DIR_BASE).ok()?;
    let entradas = crate::vfs::read_dir(ino).ok()?;
    let mut it = entradas
        .into_iter()
        .map(|(n, _)| n)
        .filter(|n| n != "." && n != "..");
    let primero = it.next()?;
    if it.next().is_some() {
        return None;
    }
    Some(primero)
}
