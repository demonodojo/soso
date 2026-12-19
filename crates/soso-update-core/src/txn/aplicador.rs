//! Ejecución de la transacción: aplicar y deshacer, de forma idempotente.
//!
//! Entrega U5. `reconcile` (U0) decide **qué** hay que hacer al arrancar; esto
//! lo hace. La propiedad que tiene que cumplir, y que el banco comprueba
//! cortando en cada paso, es que **cualquier corte deja una pareja completa**:
//! o la anterior entera, o la nueva entera, nunca media.
//!
//! Aquí no hay E/S: el kernel y el cliente aportan un `Sistema`. Así el banco
//! puede cortar donde quiera, que dentro del kernel no hay forma de hacerlo.

use alloc::string::String;
use alloc::vec::Vec;

use crate::hash::hex_sha256;
use crate::txn::journal::{Accion, Entrada, Journal, Progreso};
use crate::txn::{TxnEvent, TxnState};

/// De dónde sale un contenido.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum De {
    /// Área de preparación: lo que trae la release.
    Preparado,
    /// Respaldo: lo que había antes de aplicar.
    Respaldo,
}

/// Lo que el aplicador necesita del sistema.
pub trait Sistema {
    fn leer(&mut self, de: De, ruta: &str) -> Option<Vec<u8>>;
    fn escribir(&mut self, ruta: &str, datos: &[u8]) -> Result<(), ()>;
    /// Borrar algo que ya no está no es un error.
    fn borrar(&mut self, ruta: &str) -> Result<(), ()>;
    /// Hace durable el diario. Es el único punto de sincronización: hasta que
    /// esto vuelve, el progreso no cuenta.
    fn guardar_diario(&mut self, j: &Journal) -> Result<(), ()>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fallo {
    /// Falta en el área de preparación lo que la release debía traer.
    FaltaPreparado(String),
    /// Falta el respaldo de algo que hay que deshacer. Es lo que convierte una
    /// reversión en un diagnóstico: sin la copia no se puede volver atrás.
    FaltaRespaldo(String),
    /// El contenido no cuadra con el hash que declara el diario.
    HashDistinto(String),
    Escritura(String),
    Borrado(String),
    /// No se pudo hacer durable el progreso: seguir sería avanzar a ciegas.
    Diario,
}

/// Reserve the full remaining journal sequence range before any write.
/// MAX is reserved for exhausted/corrupt state and is never published.
fn reserve(j: &Journal, steps: u64) -> Result<(), Fallo> {
    if j.seq.checked_add(steps).is_some_and(|last| last < u64::MAX) {
        Ok(())
    } else { Err(Fallo::Diario) }
}

fn reserve_apply(j: &Journal) -> Result<(), Fallo> {
    let start: u64 = match j.estado {
        TxnState::Preparado => 2,
        TxnState::Armado => 1,
        TxnState::Aplicando => 0,
        _ => return Err(Fallo::Diario),
    };
    let pending = u64::try_from(j.pendientes_aplicar().count()).map_err(|_| Fallo::Diario)?;
    let total = u64::try_from(j.entradas.len()).map_err(|_| Fallo::Diario)?;
    // Applying, publishing Probando, confirmation, then a possible complete
    // rollback (including both state changes). Confirmed updates may revert.
    let steps = start.checked_add(pending).and_then(|n| n.checked_add(1))
        .and_then(|n| n.checked_add(total)).and_then(|n| n.checked_add(3))
        .ok_or(Fallo::Diario)?;
    reserve(j, steps)
}

fn reserve_revert(j: &Journal) -> Result<(), Fallo> {
    let start: u64 = match j.estado {
        TxnState::Armado => return reserve(j, 1),
        TxnState::Aplicando | TxnState::Probando | TxnState::Confirmado => 1,
        TxnState::Revirtiendo => 0,
        _ => return Err(Fallo::Diario),
    };
    let pending = u64::try_from(j.entradas.iter()
        .filter(|e| e.progreso != Progreso::Restaurado).count()).map_err(|_| Fallo::Diario)?;
    reserve(j, start.checked_add(pending).and_then(|n| n.checked_add(1)).ok_or(Fallo::Diario)?)
}

/// Aplica lo que falte. Repetirlo tras un corte no repite trabajo ni rompe
/// nada: cada entrada se salta si su progreso ya lo dice.
pub fn aplicar<S: Sistema>(j: &mut Journal, s: &mut S) -> Result<(), Fallo> {
    // Ya está hecho. Volver a pedirlo es normal: el recuperador entra en cada
    // arranque y no sabe si el anterior llegó a terminar.
    if matches!(j.estado, TxnState::Probando | TxnState::Confirmado) {
        return Ok(());
    }
    reserve_apply(j)?;
    // Reconcile permits ESP=Armado with a still Preparado journal:
    // power may have failed between the two publications. Make Armado
    // durable before entering Aplicando, never ignore a failed transition.
    if j.estado == TxnState::Preparado {
        j.avanzar(TxnEvent::RegistroArranquePublicado).map_err(|_| Fallo::Diario)?;
        s.guardar_diario(j).map_err(|_| Fallo::Diario)?;
    }
    if j.estado != TxnState::Aplicando {
        j.avanzar(TxnEvent::AplicacionIniciada).map_err(|_| Fallo::Diario)?;
        s.guardar_diario(j).map_err(|_| Fallo::Diario)?;
    }
    for i in 0..j.entradas.len() {
        if j.entradas[i].progreso == Progreso::Aplicado {
            continue;
        }
        let seq = j.seq.checked_add(1).ok_or(Fallo::Diario)?;
        paso_aplicar(j, i, s)?;
        j.seq = seq;
        s.guardar_diario(j).map_err(|_| Fallo::Diario)?;
    }
    if j.estado != TxnState::Probando {
        j.avanzar(TxnEvent::AplicacionCompleta).map_err(|_| Fallo::Diario)?;
        s.guardar_diario(j).map_err(|_| Fallo::Diario)?;
    }
    Ok(())
}

fn paso_aplicar<S: Sistema>(j: &mut Journal, i: usize, s: &mut S) -> Result<(), Fallo> {
    let e = j.entradas[i].clone();
    match e.accion {
        Accion::Crear | Accion::Reemplazar => {
            let nuevo = e.nuevo.as_ref().ok_or_else(|| Fallo::FaltaPreparado(e.path.clone()))?;
            let datos = s
                .leer(De::Preparado, &e.path)
                .ok_or_else(|| Fallo::FaltaPreparado(e.path.clone()))?;
            // Se verifica **antes** de escribir: el área de preparación es un
            // fichero más del disco y puede haberse estropeado desde que se
            // descargó.
            if datos.len() as u64 != nuevo.size || hex_sha256(&datos) != nuevo.hash {
                return Err(Fallo::HashDistinto(e.path.clone()));
            }
            s.escribir(&e.path, &datos)
                .map_err(|_| Fallo::Escritura(e.path.clone()))?;
        }
        Accion::Borrar => {
            s.borrar(&e.path).map_err(|_| Fallo::Borrado(e.path.clone()))?;
        }
    }
    j.entradas[i].progreso = Progreso::Aplicado;
    Ok(())
}

/// Deshace la operación entera, **mire lo que mire el progreso**.
///
/// Es deliberado y costó un fallo encontrarlo: entre escribir un fichero y
/// anotar que se escribió hay una ventana, y un corte ahí deja el diario
/// diciendo «pendiente» sobre un fichero que ya es el nuevo. Deshacer sólo lo
/// marcado dejaba entonces una **pareja mezclada**, que es justo lo que este
/// contrato existe para impedir. Restaurar todo es idempotente —reescribir un
/// fichero intacto con su propio respaldo no lo cambia— y cuesta E/S, no
/// correción.
pub fn revertir<S: Sistema>(j: &mut Journal, s: &mut S) -> Result<(), Fallo> {
    if j.estado == TxnState::Revertido {
        return Ok(());
    }
    reserve_revert(j)?;
    if j.estado != TxnState::Revirtiendo {
        j.avanzar(TxnEvent::ReversionSolicitada).map_err(|_| Fallo::Diario)?;
        s.guardar_diario(j).map_err(|_| Fallo::Diario)?;
        // Armado -> Revertido is a cancellation before any active-root
        // write. Do not start rewriting files after publishing completion.
        if j.estado == TxnState::Revertido { return Ok(()); }
    }
    for i in 0..j.entradas.len() {
        if j.entradas[i].progreso == Progreso::Restaurado {
            continue;
        }
        let seq = j.seq.checked_add(1).ok_or(Fallo::Diario)?;
        paso_revertir(j, i, s)?;
        j.seq = seq;
        s.guardar_diario(j).map_err(|_| Fallo::Diario)?;
    }
    if j.estado != TxnState::Revertido {
        j.avanzar(TxnEvent::ReversionCompleta).map_err(|_| Fallo::Diario)?;
        s.guardar_diario(j).map_err(|_| Fallo::Diario)?;
    }
    Ok(())
}

/// Restaura un conjunto de entradas sin diario de por medio.
///
/// Es lo que usa la vuelta atrás desde un **punto retenido** (U5d): ahí no hay
/// una transacción en curso cuyo progreso anotar, sólo una versión a la que
/// volver. No hace falta llevar la cuenta porque cada paso es idempotente:
/// si el arranque se corta a mitad, el siguiente lo repite entero y llega al
/// mismo sitio.
pub fn restaurar<S: Sistema>(entradas: &[Entrada], s: &mut S) -> Result<(), Fallo> {
    for e in entradas {
        restaurar_una(e, s)?;
    }
    Ok(())
}

fn restaurar_una<S: Sistema>(e: &Entrada, s: &mut S) -> Result<(), Fallo> {
    match e.accion {
        // Lo añadió la versión nueva: volver atrás es quitarlo.
        Accion::Crear => s.borrar(&e.path).map_err(|_| Fallo::Borrado(e.path.clone())),
        Accion::Reemplazar | Accion::Borrar => {
            let resp = e
                .respaldo
                .as_ref()
                .ok_or_else(|| Fallo::FaltaRespaldo(e.path.clone()))?;
            let datos = s
                .leer(De::Respaldo, &e.path)
                .ok_or_else(|| Fallo::FaltaRespaldo(e.path.clone()))?;
            if datos.len() as u64 != resp.size || hex_sha256(&datos) != resp.hash {
                return Err(Fallo::HashDistinto(e.path.clone()));
            }
            s.escribir(&e.path, &datos)
                .map_err(|_| Fallo::Escritura(e.path.clone()))
        }
    }
}

fn paso_revertir<S: Sistema>(j: &mut Journal, i: usize, s: &mut S) -> Result<(), Fallo> {
    let e = j.entradas[i].clone();
    restaurar_una(&e, s)?;
    j.entradas[i].progreso = Progreso::Restaurado;
    Ok(())
}

/// ¿Se puede deshacer esta operación entera con lo que hay guardado?
///
/// Se comprueba **antes** de armar: publicar el registro de arranque sin poder
/// deshacer es exactamente lo que este contrato evita.
pub fn se_puede_deshacer<S: Sistema>(j: &Journal, s: &mut S) -> Result<(), Fallo> {
    for e in &j.entradas {
        if !e.accion.exige_respaldo() {
            continue;
        }
        let resp = e
            .respaldo
            .as_ref()
            .ok_or_else(|| Fallo::FaltaRespaldo(e.path.clone()))?;
        let datos = s
            .leer(De::Respaldo, &e.path)
            .ok_or_else(|| Fallo::FaltaRespaldo(e.path.clone()))?;
        if datos.len() as u64 != resp.size || hex_sha256(&datos) != resp.hash {
            return Err(Fallo::HashDistinto(e.path.clone()));
        }
    }
    Ok(())
}
