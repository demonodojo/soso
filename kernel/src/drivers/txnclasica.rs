//! Recuperador temprano de actualizaciones para raíces **clásicas** (v11).
//!
//! Es el que usan las máquinas instaladas: corre justo después de montar sosofs
//! y antes de cargar firmware de `/lib` y de arrancar `/bin/init`, para que
//! nadie consuma un `/lib` mezclado ni ejecute un `/bin/init` que quizá sea el
//! nuevo con el resto viejo.
//!
//! El shim sólo cambia el kernel. **Sin este módulo la actualización se queda a
//! medias**: kernel nuevo con el rootfs viejo y el buzón diciendo que todo fue
//! bien (le pasó a la 0.5.0). Las raíces v12 no entran aquí: las lleva el
//! coordinador A2 de `live_disk`, y `txnaplica` decide cuál toca.
//!
//! Aquí sólo está la E/S. La decisión la toma `reconcile` y la ejecución
//! `aplicador`, los dos en `soso-update-core` y probados en host cortando en
//! cada paso.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use soso_update_core::txn::aplicador::{self, De, Fallo, Sistema};
use soso_update_core::txn::bootrec::Decision;
use soso_update_core::txn::journal::{Contenido, Journal, Medidor};
use soso_update_core::txn::punto::Punto;
use soso_update_core::txn::reconcile::{reconcile, EstadoEsp, EstadoJournal, Recuperacion};

use super::txnaplica::{copias, leer_bootrec, DIR_BASE};

/// Ejecuta lo que toque. Devuelve `false` si el arranque **no** debe seguir
/// como normal (pareja incoherente: hace falta diagnóstico desde el live).
pub fn recuperar() -> bool {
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
    let datos = crate::vfs::resolve(&ruta).ok().and_then(|i| crate::vfs::read_file(i).ok());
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

pub fn confirmar() -> bool {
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
        let ino = crate::vfs::resolve(&ruta).ok()?;
        crate::vfs::read_file(ino).ok()
    }

    fn escribir(&mut self, rel: &str, datos: &[u8]) -> Result<(), ()> {
        let destino = format!("/{rel}");
        crear_arbol(parent_of(&destino));
        let (dir, nombre) = split_padre(&destino).ok_or(())?;
        let padre = crate::vfs::resolve(dir).map_err(|_| ())?;
        let mtime = crate::time::wall_secs();
        let _ = crate::vfs::unlink(padre, nombre);
        crate::vfs::create_file(padre, nombre, datos, mtime)
            .map(|_| ())
            .map_err(|_| ())
    }

    fn medir(&mut self, de: De, rel: &str) -> Option<Contenido> {
        let ino = crate::vfs::resolve(&self.ruta(de, rel)).ok()?;
        por_tramos(ino, |_| Ok(())).ok()
    }

    /// Por tramos: un fichero como `bin/rustc` no tiene por qué caber en el
    /// montón del kernel. Si se corta a medias, el diario aún no ha avanzado y
    /// el arranque siguiente repite este mismo fichero desde el principio.
    fn poner(&mut self, de: De, rel: &str, c: &Contenido) -> Result<(), Fallo> {
        match self.medir(de, rel) {
            None if de == De::Preparado => return Err(Fallo::FaltaPreparado(rel.into())),
            None => return Err(Fallo::FaltaRespaldo(rel.into())),
            Some(m) if m != *c => return Err(Fallo::HashDistinto(rel.into())),
            Some(_) => {}
        }
        self.escribir(rel, &[]).map_err(|_| Fallo::Escritura(rel.into()))?;
        let copiar = || {
            let origen = crate::vfs::resolve(&self.ruta(de, rel)).map_err(|_| ())?;
            let destino = crate::vfs::resolve(&format!("/{rel}")).map_err(|_| ())?;
            let mtime = crate::time::wall_secs();
            por_tramos(origen, |t| crate::vfs::append_file(destino, t, mtime).map_err(|_| ()))
        };
        match copiar() {
            Ok(m) if m == *c => Ok(()),
            _ => Err(Fallo::Escritura(rel.into())),
        }
    }

    fn borrar(&mut self, rel: &str) -> Result<(), ()> {
        let destino = format!("/{rel}");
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

/// Recorre un fichero en tramos de 1 MiB (múltiplo de bloque) y lo mide.
fn por_tramos(ino: u64, mut usar: impl FnMut(&[u8]) -> Result<(), ()>) -> Result<Contenido, ()> {
    const TRAMO: usize = 1024 * 1024;
    let total = usize::try_from(crate::vfs::stat_inode(ino).map_err(|_| ())?.size.get()).map_err(|_| ())?;
    let mut buf = alloc::vec![0u8; total.min(TRAMO)];
    let mut medidor = Medidor::default();
    let mut hecho = 0;
    while hecho < total {
        let n = (total - hecho).min(TRAMO);
        crate::vfs::read_file_range(ino, hecho, n, &mut buf[..n]).map_err(|_| ())?;
        medidor.tramo(&buf[..n]);
        usar(&buf[..n])?;
        hecho += n;
    }
    Ok(medidor.fin())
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
