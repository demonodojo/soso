//! Qué hacer cuando alguien pide un rescate desde fuera del sistema instalado.
//!
//! La entrada UEFI de rescate (U5d) no sabe leer sosofs ni consultar nada: lo
//! único que tiene delante es el registro de arranque de la ESP. Esta es la
//! decisión que toma con él, aparte para poder probarla en el host: el shim
//! sólo pone la E/S.

use alloc::string::{String, ToString};

use crate::txn::bootrec::{BootRecord, Decision};

/// Lo que el shim lleva en el OptionalData de su entrada de rescate.
pub const SENAL: &str = "rescatar";

/// ¿Nos han arrancado por la entrada de rescate? Se acepta tanto la forma
/// UTF-16 que escribe el instalador como texto suelto: un firmware que entregue
/// los datos de otra manera no debería dejar sin vuelta atrás a quien la pide.
pub fn es_senal(texto: &str) -> bool {
    texto
        .split(|c: char| c.is_whitespace() || c == '\0')
        .any(|t| t.eq_ignore_ascii_case(SENAL))
}

/// Por qué no se registra el rescate. Todos son «no lo hago y te digo por qué»,
/// nunca un intento a ciegas.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sin {
    /// El registro es de formato 1: no sabe de puntos retenidos. Eso es «no
    /// consta», no «no hay».
    FormatoAntiguo,
    BajoSuelo,
    SecuenciaAgotada,
    /// El registro sabe de puntos y no trae ninguno.
    SinPunto,
    /// Esa vuelta atrás ya se hizo; el punto no lleva a ningún otro sitio.
    YaRestaurado { version: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Publicar este registro y pedir también la vuelta atrás del kernel.
    Pedir {
        registro: BootRecord,
        desde: String,
        hasta: String,
    },
    /// Ya estaba pedido: no se gasta otra secuencia repitiéndolo.
    YaPedido { hasta: String },
    /// No procede.
    No(Sin),
}

/// Decide a partir del registro que hay en la ESP.
pub fn planear(rec: &BootRecord) -> Plan {
    if !rec.conoce_puntos() {
        return Plan::No(Sin::FormatoAntiguo);
    }
    let Some(punto) = rec.punto else {
        return Plan::No(Sin::SinPunto);
    };
    if !rec.permite_version(&rec.version_anterior) {
        return Plan::No(Sin::BajoSuelo);
    }
    if rec.decision == Decision::Rescatar {
        return Plan::YaPedido {
            hasta: rec.version_anterior.clone(),
        };
    }
    if matches!(
        rec.decision,
        Decision::Revertido | Decision::RestauradoAPrueba
    ) {
        return Plan::No(Sin::YaRestaurado {
            version: rec.version_efectiva().to_string(),
        });
    }
    // Request, restored-at-trial and final decision must all fit.
    if rec.seq.checked_add(3).is_none_or(|last| last == u64::MAX) {
        return Plan::No(Sin::SecuenciaAgotada);
    }
    let desde = rec.version_efectiva().to_string();
    let mut registro = BootRecord::nuevo(
        Decision::Rescatar,
        rec.id,
        &desde,
        &rec.version_anterior,
        rec.seq + 1,
    )
    .con_punto(punto);
    if let Some(floor) = &rec.version_minima {
        if registro.elevar_suelo(floor).is_err() {
            return Plan::No(Sin::BajoSuelo);
        }
    }
    Plan::Pedir {
        registro,
        desde,
        hasta: rec.version_anterior.clone(),
    }
}

/// Cierra el diario de la operación que el rescate acaba de deshacer.
///
/// Un rescate restaura el **punto**, no la operación, y por eso no lleva diario
/// de progreso. Pero dejar el diario abierto diciendo «probando» mientras la
/// ESP ya dice «revertido» es justo la pareja incoherente que el contrato
/// prohíbe: el arranque siguiente no puede saber cuál de los dos manda. Así que
/// el rescate lo cierra con los eventos de siempre, sin inventar estados:
/// lo que llegó a aplicarse se deshace, y lo que no, se descarta.
///
/// Devuelve `true` si el diario cambió y hay que volver a escribirlo.
pub fn cerrar_diario(j: &mut crate::txn::journal::Journal) -> bool {
    let before = j.seq;
    let _ = cerrar_diario_durable(j, |_| Ok(()));
    j.seq != before
}

/// Preflight the entire legacy closure before restoring any file.
pub fn reserva_cierre(j: &crate::txn::journal::Journal) -> Result<(), ()> {
    use crate::txn::TxnState::*;
    let steps = match j.estado {
        Revertido | Descartado => 0,
        Descargando | Preparado | Armado | Revirtiendo => 1,
        Aplicando | Probando | Confirmado => 2,
    };
    if j.seq.checked_add(steps).is_some_and(|last| last < u64::MAX) {
        Ok(())
    } else { Err(()) }
}

/// After the retained point has been fully restored, close the old journal
/// one durable state at a time. Never skip a sequence or overwrite the
/// latest alternating copy. The callback must publish exactly one step.
/// If it fails, do not advance the in-memory journal or publish the ESP
/// decision; recovery must reload the actual durable state after reboot.
///
/// This is the legacy retained-point closure: it does not attest individual
/// inventory entries of a possibly different operation. A strict native
/// writer must additionally establish that evidence before closing.
pub fn cerrar_diario_durable(
    j: &mut crate::txn::journal::Journal,
    mut guardar: impl FnMut(&crate::txn::journal::Journal) -> Result<(), ()>,
) -> Result<(), ()> {
    use crate::txn::{TxnEvent, TxnState};
    reserva_cierre(j)?;
    loop {
        let event = match j.estado {
            TxnState::Revertido | TxnState::Descartado => return Ok(()),
            TxnState::Descargando | TxnState::Preparado => TxnEvent::Abortada,
            TxnState::Revirtiendo => TxnEvent::ReversionCompleta,
            _ => TxnEvent::ReversionSolicitada,
        };
        let mut next = j.clone();
        next.avanzar(event).map_err(|_| ())?;
        guardar(&next)?;
        *j = next;
    }
}

#[cfg(test)]
mod durable_closure_tests {
    use super::*;
    use crate::txn::{journal::Journal, TxnId, TxnState};
    use alloc::vec::Vec;

    #[test]
    fn retained_point_closes_one_durable_sequence_at_a_time() {
        let mut j = Journal::nuevo(TxnId::from_manifest(b"rescue"), "0.9.1", "0.9.0");
        j.estado = TxnState::Probando;
        j.seq = 5;
        let mut writes = Vec::new();
        assert_eq!(cerrar_diario_durable(&mut j, |next| {
            writes.push((next.seq, next.estado));
            Ok(())
        }), Ok(()));
        assert_eq!(writes, [(6, TxnState::Revirtiendo), (7, TxnState::Revertido)]);
        assert_eq!(cerrar_diario_durable(&mut j, |_| panic!("already closed")), Ok(()));
    }

    #[test]
    fn exhausted_closure_is_rejected_before_first_publication() {
        let mut j = Journal::nuevo(TxnId::from_manifest(b"rescue"), "0.9.1", "0.9.0");
        j.estado = TxnState::Probando;
        j.seq = u64::MAX - 2;
        let old = j.clone();
        assert_eq!(reserva_cierre(&j), Err(()));
        assert!(cerrar_diario_durable(&mut j, |_| panic!("no write permitted")).is_err());
        assert_eq!(j, old);
    }

    #[test]
    fn failed_second_publication_restarts_from_first_durable_step() {
        let mut j = Journal::nuevo(TxnId::from_manifest(b"rescue"), "0.9.1", "0.9.0");
        j.estado = TxnState::Confirmado;
        j.seq = 10;
        let mut persisted = j.clone();
        assert!(cerrar_diario_durable(&mut j, |next| {
            if next.seq == 12 { return Err(()); }
            persisted = next.clone();
            Ok(())
        }).is_err());
        assert_eq!(j, persisted);
        assert_eq!((j.seq, j.estado), (11, TxnState::Revirtiendo));
        cerrar_diario_durable(&mut persisted, |next| {
            assert_eq!(next.seq, 12);
            Ok(())
        }).unwrap();
        assert_eq!(persisted.estado, TxnState::Revertido);
    }
}

#[cfg(test)]
mod sequence_tests {
    use super::*;
    #[test]
    fn rescue_request_reserves_all_future_decisions() {
        let id=crate::txn::TxnId::from_manifest(b"rescue sequence");
        let mut r=BootRecord::nuevo(Decision::Confirmado,id,"1.1.0","1.0.0",u64::MAX-3).con_punto(id);
        assert_eq!(planear(&r),Plan::No(Sin::SecuenciaAgotada));
        r.seq-=1;
        assert!(matches!(planear(&r),Plan::Pedir{..}));
    }
}
