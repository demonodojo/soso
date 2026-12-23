//! Diario de la operación en sosofs: `/var/lib/soso-update/<id>/diario.{0,1}`.
//!
//! Es el registro de **contenido**: qué cambia, con qué hash, qué había antes
//! y hasta dónde se ha llegado. La decisión de quedarse con la versión nueva
//! vive en la ESP (`bootrec`); el diario nunca la toma por su cuenta.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::record::{self, Framed, RecordError};
use crate::txn::{TxnId, TxnState};

pub const JOURNAL_MAGIC: &str = "SOSOTXN diario";
pub const JOURNAL_FORMATO: u16 = 1;

/// Qué hay que hacerle a una ruta administrada por la release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accion {
    /// No existía en la versión anterior.
    Crear,
    /// Existía con otro contenido: hay respaldo.
    Reemplazar,
    /// La versión nueva ya no lo incluye: hay respaldo.
    Borrar,
}

impl Accion {
    fn as_str(self) -> &'static str {
        match self {
            Accion::Crear => "crear",
            Accion::Reemplazar => "reemplazar",
            Accion::Borrar => "borrar",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "crear" => Accion::Crear,
            "reemplazar" => Accion::Reemplazar,
            "borrar" => Accion::Borrar,
            _ => return None,
        })
    }
    /// Sólo `Crear` puede no tener respaldo: no había nada que copiar.
    pub fn exige_respaldo(self) -> bool {
        !matches!(self, Accion::Crear)
    }
}

/// Avance durable de una entrada. Permite continuar sin repetir trabajo y sin
/// depender de haber leído el fichero destino.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progreso {
    Pendiente,
    /// Respaldo escrito y verificado (o innecesario, en `Crear`).
    Respaldado,
    /// La acción ya está hecha sobre el sistema activo.
    Aplicado,
    /// Deshecha desde el respaldo.
    Restaurado,
}

impl Progreso {
    fn as_str(self) -> &'static str {
        match self {
            Progreso::Pendiente => "pendiente",
            Progreso::Respaldado => "respaldado",
            Progreso::Aplicado => "aplicado",
            Progreso::Restaurado => "restaurado",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pendiente" => Progreso::Pendiente,
            "respaldado" => Progreso::Respaldado,
            "aplicado" => Progreso::Aplicado,
            "restaurado" => Progreso::Restaurado,
            _ => return None,
        })
    }
}

/// Tamaño y hash de un contenido. `None` significa «no existía».
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contenido {
    pub size: u64,
    pub hash: String,
}

impl Contenido {
    pub fn de(datos: &[u8]) -> Self {
        Self { size: datos.len() as u64, hash: crate::hex_sha256(datos) }
    }
}

/// Mide un contenido por tramos: un fichero grande nunca entra entero en RAM.
#[derive(Default)]
pub struct Medidor {
    hasher: crate::hash::Hasher,
    size: u64,
}

impl Medidor {
    pub fn tramo(&mut self, datos: &[u8]) {
        self.hasher.update(datos);
        self.size += datos.len() as u64;
    }
    pub fn fin(self) -> Contenido {
        Contenido { size: self.size, hash: self.hasher.finish_hex() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entrada {
    pub accion: Accion,
    pub progreso: Progreso,
    pub path: String,
    /// Contenido que deja la versión nueva (`None` en `Borrar`).
    pub nuevo: Option<Contenido>,
    /// Contenido de la versión anterior, respaldado (`None` en `Crear`).
    pub respaldo: Option<Contenido>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Journal {
    pub id: TxnId,
    pub estado: TxnState,
    pub seq: u64,
    pub version_nueva: String,
    pub version_anterior: String,
    pub kernel_nuevo: Option<Contenido>,
    pub kernel_anterior: Option<Contenido>,
    pub entradas: Vec<Entrada>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalError {
    Registro(RecordError),
    IdInvalido,
    EstadoInvalido,
    Entrada(&'static str),
    RutaInvalida(String),
    RutaDuplicada(String),
    /// Una entrada que debe poder deshacerse no tiene respaldo declarado.
    SinRespaldo(String),
    /// Progreso imposible para la acción (p. ej. `Crear` marcado `restaurado`
    /// sin respaldo, o aplicado sin haber respaldado antes).
    ProgresoInconsistente(String),
    /// El diario dice haber armado sin kernel de la pareja.
    SinKernel,
}

impl From<RecordError> for JournalError {
    fn from(e: RecordError) -> Self {
        JournalError::Registro(e)
    }
}

fn contenido_fmt(c: &Option<Contenido>) -> String {
    match c {
        Some(c) => format!("{} {}", c.size, c.hash),
        None => "- -".to_string(),
    }
}

fn contenido_parse(size: &str, hash: &str) -> Result<Option<Contenido>, JournalError> {
    if size == "-" && hash == "-" {
        return Ok(None);
    }
    let size = size.parse().map_err(|_| JournalError::Entrada("size"))?;
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(JournalError::Entrada("hash"));
    }
    Ok(Some(Contenido { size, hash: hash.into() }))
}

/// Mismas reglas de ruta que el manifiesto: relativa, sin `..` ni absolutas.
pub fn ruta_valida(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.contains('\\')
        && !p.split('/').any(|seg| seg == ".." || seg.is_empty())
}

/// Stricter native path contract; no alias components, reserved update
/// storage or synthetic models mount. Legacy parsing remains compatible.
pub fn ruta_nativa(p: &str) -> bool {
    ruta_valida(p) && p.len() <= 4000
        && !p.split('/').any(|seg| seg == "." || seg.chars().any(char::is_control))
        && p != "var/lib/soso-update" && !p.starts_with("var/lib/soso-update/")
        && p != "models" && !p.starts_with("models/")
}

impl Journal {
    pub fn validate_native(&self) -> Result<(), JournalError> {
        self.validate()?;
        use TxnState::*;
        if self.seq == u64::MAX || crate::semver::parse_floor(&self.version_nueva).is_none()
            || crate::semver::parse_floor(&self.version_anterior).is_none() {
            return Err(RecordError::CampoInvalido("identidad diario").into());
        }
        let all = |p| self.entradas.iter().all(|e| e.progreso == p);
        let valid = match self.estado {
            Descargando | Preparado | Descartado => self.entradas.iter().all(|e|
                matches!(e.progreso, Progreso::Pendiente | Progreso::Respaldado)),
            Armado => all(Progreso::Respaldado),
            Aplicando => self.entradas.iter().all(|e| matches!(e.progreso, Progreso::Respaldado | Progreso::Aplicado)),
            Probando | Confirmado => all(Progreso::Aplicado),
            Revirtiendo => self.entradas.iter().all(|e| e.progreso != Progreso::Pendiente),
            Revertido => all(Progreso::Restaurado) || all(Progreso::Respaldado),
        };
        if !valid { return Err(RecordError::CampoInvalido("estado/progreso diario").into()); }
        for e in &self.entradas {
            if !ruta_nativa(&e.path) { return Err(JournalError::RutaInvalida(e.path.clone())); }
        }
        Ok(())
    }

    pub fn nuevo(id: TxnId, version_nueva: &str, version_anterior: &str) -> Self {
        Self {
            id,
            estado: TxnState::Descargando,
            seq: 0,
            version_nueva: version_nueva.into(),
            version_anterior: version_anterior.into(),
            kernel_nuevo: None,
            kernel_anterior: None,
            entradas: Vec::new(),
        }
    }

    pub fn format(&self) -> Vec<u8> {
        let mut body = String::new();
        body.push_str(&format!("id={}\n", self.id.to_hex()));
        body.push_str(&format!("estado={}\n", self.estado.as_str()));
        body.push_str(&format!("version_nueva={}\n", self.version_nueva));
        body.push_str(&format!("version_anterior={}\n", self.version_anterior));
        body.push_str(&format!("kernel_nuevo={}\n", contenido_fmt(&self.kernel_nuevo)));
        body.push_str(&format!("kernel_anterior={}\n", contenido_fmt(&self.kernel_anterior)));
        for e in &self.entradas {
            body.push_str(&format!(
                "a {} {} {} {} {}\n",
                e.accion.as_str(),
                e.progreso.as_str(),
                contenido_fmt(&e.nuevo),
                contenido_fmt(&e.respaldo),
                e.path
            ));
        }
        record::frame(JOURNAL_MAGIC, JOURNAL_FORMATO, self.seq, &body)
    }

    pub fn parse(raw: &[u8]) -> Result<Self, JournalError> {
        let f = record::parse(JOURNAL_MAGIC, JOURNAL_FORMATO, raw)?;
        Self::from_framed(&f)
    }

    /// Elige la copia válida de mayor secuencia entre `diario.0` y `diario.1`.
    pub fn pick(copias: &[&[u8]]) -> Result<Self, JournalError> {
        let (_, f) = record::pick(JOURNAL_MAGIC, JOURNAL_FORMATO, copias)?;
        Self::from_framed(&f)
    }

    /// Strict native recovery selection. A torn copy can be ignored if the
    /// other is valid, but a CRC-valid unsupported or malformed record cannot
    /// be hidden by an older copy. The sequence must identify its physical
    /// copy, so publishing the successor never overwrites the selected copy.
    pub fn pick_native(copies: [Option<&[u8]>; 2]) -> Result<Self, JournalError> {
        let mut selected: Option<Self> = None;
        for (index, raw) in copies.into_iter().enumerate() {
            let Some(raw) = raw else { continue; };
            let Ok(frame) = record::parse(JOURNAL_MAGIC, u16::MAX, raw) else { continue; };
            if frame.formato != JOURNAL_FORMATO {
                return Err(RecordError::FormatoDesconocido(frame.formato).into());
            }
            let candidate = Self::from_framed(&frame)?;
            candidate.validate_native()?;
            if let Some(other) = &selected {
                let (old,new) = if other.seq < candidate.seq { (other,&candidate) } else { (&candidate,other) };
                if old.id != new.id || old.version_nueva != new.version_nueva
                    || old.version_anterior != new.version_anterior
                    || old.seq.checked_add(1) != Some(new.seq) {
                    return Err(RecordError::CampoInvalido("identidad/secuencia copias diario").into());
                }
                // During preparation the legacy client may still establish
                // the inventory. Once armed, no two valid adjacent copies
                // may contradict the native single-step contract.
                if !matches!(old.estado, TxnState::Descargando | TxnState::Preparado)
                    || new.estado == TxnState::Armado {
                    new.validate_native_step(old)?;
                } else if !matches!(new.estado, TxnState::Descargando | TxnState::Preparado | TxnState::Descartado) {
                    return Err(RecordError::CampoInvalido("transicion copias diario").into());
                }
            }
            if candidate.seq % 2 != index as u64 {
                return Err(RecordError::CampoInvalido("ranura diario").into());
            }
            if selected.as_ref().is_none_or(|old| candidate.seq > old.seq) {
                selected = Some(candidate);
            }
        }
        selected.ok_or_else(|| RecordError::CampoInvalido("diario").into())
    }

    /// Prepare a single native recovery journal advance. The caller must
    /// serialize reads, the CoW replacement and verification. No creation of
    /// a transaction, inventory changes or skipped sequence is permitted.
    pub fn prepare_native_advance(&self, copies: [Option<&[u8]>; 2])
        -> Result<Vec<u8>, JournalError>
    {
        let old = Self::pick_native(copies)?;
        self.validate_native()?;
        self.validate_native_step(&old)?;
        let bytes = self.format();
        if Self::parse(&bytes)? != *self {
            return Err(RecordError::CampoInvalido("serializacion diario").into());
        }
        Ok(bytes)
    }

    fn validate_native_step(&self, old: &Self) -> Result<(), JournalError> {
        if old.seq.checked_add(1) != Some(self.seq)
            || old.id != self.id
            || old.version_nueva != self.version_nueva
            || old.version_anterior != self.version_anterior
            || old.kernel_nuevo != self.kernel_nuevo
            || old.kernel_anterior != self.kernel_anterior
            || old.entradas.len() != self.entradas.len()
            || old.entradas.iter().zip(&self.entradas).any(|(a, b)|
                a.path != b.path || a.accion != b.accion
                    || a.nuevo != b.nuevo || a.respaldo != b.respaldo)
        {
            return Err(RecordError::CampoInvalido("avance diario").into());
        }
        // A state change is one event, with no simultaneous progress
        // changes. A per-file publication changes exactly one entry in
        // the appropriate direction, never invents completed work.
        use crate::txn::TxnEvent as E;
        use TxnState as S;
        let mut changed = 0usize;
        for (a, b) in old.entradas.iter().zip(&self.entradas) {
            if a.progreso == b.progreso { continue; }
            changed += 1;
            let allowed = old.estado == self.estado && match self.estado {
                S::Aplicando => a.progreso == Progreso::Respaldado && b.progreso == Progreso::Aplicado,
                S::Revirtiendo => matches!(a.progreso, Progreso::Respaldado | Progreso::Aplicado)
                    && b.progreso == Progreso::Restaurado,
                _ => false,
            };
            if !allowed { return Err(RecordError::CampoInvalido("progreso diario").into()); }
        }
        let all = |p| self.entradas.iter().all(|e| e.progreso == p);
        let valid = if old.estado == self.estado {
            changed == 1 && matches!(self.estado, S::Aplicando | S::Revirtiendo)
        } else {
            changed == 0 && [
                E::RegistroArranquePublicado, E::AplicacionIniciada,
                E::AplicacionCompleta, E::PruebaSuperada, E::PruebaFallida,
                E::ReversionSolicitada, E::ReversionCompleta, E::Abortada,
            ].iter().any(|&event| old.estado.next(event).ok() == Some(self.estado))
                && match self.estado {
                    S::Armado => all(Progreso::Respaldado),
                    S::Probando | S::Confirmado => all(Progreso::Aplicado),
                    S::Revertido if old.estado == S::Armado => all(Progreso::Respaldado),
                    S::Revertido => all(Progreso::Restaurado),
                    _ => true,
                }
        };
        if !valid { return Err(RecordError::CampoInvalido("transicion diario").into()); }
        Ok(())
    }

    fn from_framed(f: &Framed) -> Result<Self, JournalError> {
        let id = TxnId::from_hex(f.requerido("id")?).ok_or(JournalError::IdInvalido)?;
        let estado = TxnState::parse(f.requerido("estado")?).ok_or(JournalError::EstadoInvalido)?;
        let kernel = |clave: &'static str| -> Result<Option<Contenido>, JournalError> {
            let v = f.requerido(clave)?;
            let (s, h) = v.split_once(' ').ok_or(JournalError::Entrada("kernel"))?;
            contenido_parse(s, h)
        };
        let mut entradas = Vec::new();
        for linea in f.lineas("a ") {
            // `a <accion> <progreso> <nuevo> <respaldo> <ruta>`, con cada
            // contenido en dos campos y la ruta al final (puede llevar espacios).
            let partes: Vec<&str> = linea.splitn(8, ' ').collect();
            if partes.len() != 8 {
                return Err(JournalError::Entrada("campos"));
            }
            entradas.push(Entrada {
                accion: Accion::parse(partes[1]).ok_or(JournalError::Entrada("accion"))?,
                progreso: Progreso::parse(partes[2]).ok_or(JournalError::Entrada("progreso"))?,
                nuevo: contenido_parse(partes[3], partes[4])?,
                respaldo: contenido_parse(partes[5], partes[6])?,
                path: partes[7].into(),
            });
        }
        Ok(Self {
            id,
            estado,
            seq: f.seq,
            version_nueva: f.requerido("version_nueva")?.into(),
            version_anterior: f.requerido("version_anterior")?.into(),
            kernel_nuevo: kernel("kernel_nuevo")?,
            kernel_anterior: kernel("kernel_anterior")?,
            entradas,
        })
    }

    /// Coherencia interna. Se comprueba **antes** de publicar el registro de
    /// arranque: a partir de ahí el diario es lo único que permite deshacer.
    pub fn validate(&self) -> Result<(), JournalError> {
        let mut vistas: alloc::collections::BTreeSet<&str> = Default::default();
        for e in &self.entradas {
            if !ruta_valida(&e.path) {
                return Err(JournalError::RutaInvalida(e.path.clone()));
            }
            if !vistas.insert(e.path.as_str()) {
                return Err(JournalError::RutaDuplicada(e.path.clone()));
            }
            match e.accion {
                Accion::Crear => {
                    if e.respaldo.is_some() || e.nuevo.is_none() {
                        return Err(JournalError::Entrada("crear"));
                    }
                }
                Accion::Reemplazar => {
                    if e.nuevo.is_none() {
                        return Err(JournalError::Entrada("reemplazar"));
                    }
                }
                Accion::Borrar => {
                    if e.nuevo.is_some() {
                        return Err(JournalError::Entrada("borrar"));
                    }
                }
            }
            if self.estado.exige_respaldos() && e.accion.exige_respaldo() && e.respaldo.is_none() {
                return Err(JournalError::SinRespaldo(e.path.clone()));
            }
            if e.progreso == Progreso::Restaurado && e.accion.exige_respaldo() && e.respaldo.is_none()
            {
                return Err(JournalError::ProgresoInconsistente(e.path.clone()));
            }
            if e.progreso == Progreso::Aplicado
                && e.accion.exige_respaldo()
                && e.respaldo.is_none()
            {
                return Err(JournalError::ProgresoInconsistente(e.path.clone()));
            }
        }
        if self.estado.exige_respaldos() {
            // Un hash vacío o mal formado no es «no consta»: al releer, el
            // diario entero deja de parsearse y la operación aparece como
            // «armada sin diario», que es el peor diagnóstico posible porque
            // no dice qué falló. Se rechaza al validar, antes de escribirlo.
            let bien = |c: &Contenido| {
                c.hash.len() == 64 && c.hash.bytes().all(|b| b.is_ascii_hexdigit())
            };
            // El kernel nuevo siempre se conoce: lo declara el manifiesto.
            if !self.kernel_nuevo.as_ref().is_some_and(bien) {
                return Err(JournalError::SinKernel);
            }
            // El anterior puede **no constar**: en una máquina que nunca se ha
            // actualizado, nadie ha anotado su hash, y el cliente no puede
            // leerlo (vive en la ESP y lo respalda el shim al arrancar). Se
            // admite ausente, pero no mal formado: un hash a medias hace
            // ilegible el diario entero y la operación aparece como «armada sin
            // diario», el peor diagnóstico posible porque no dice qué falló.
            // La vuelta atrás del kernel la gobierna `SOSOKRN.MET`, no esto.
            if self.kernel_anterior.as_ref().is_some_and(|c| !bien(c)) {
                return Err(JournalError::SinKernel);
            }
        }
        Ok(())
    }

    /// Entradas que aún hay que aplicar. Es la base de la idempotencia: repetir
    /// la aplicación tras un corte no vuelve a tocar lo ya hecho.
    pub fn pendientes_aplicar(&self) -> impl Iterator<Item = &Entrada> {
        self.entradas.iter().filter(|e| e.progreso != Progreso::Aplicado)
    }

    /// Entradas que aún hay que deshacer: las que llegaron a tocarse.
    pub fn pendientes_restaurar(&self) -> impl Iterator<Item = &Entrada> {
        self.entradas.iter().filter(|e| e.progreso == Progreso::Aplicado)
    }

    /// Avanza el estado y la secuencia: cada escritura del diario es una
    /// secuencia nueva, y la ranura se elige por turnos.
    pub fn avanzar(&mut self, ev: crate::txn::TxnEvent) -> Result<TxnState, crate::txn::TransicionInvalida> {
        let siguiente = self.estado.next(ev)?;
        let seq = self.seq.checked_add(1).ok_or(crate::txn::TransicionInvalida {
            desde: self.estado, evento: ev,
        })?;
        self.estado = siguiente;
        self.seq = seq;
        Ok(siguiente)
    }
}

#[cfg(test)]
mod native_publication_tests {
    use super::*;
    use crate::txn::TxnEvent;

    fn fixture() -> Journal {
        let mut j = Journal::nuevo(TxnId::from_manifest(b"native journal"), "0.9.1", "0.9.0");
        j.kernel_nuevo = Some(Contenido { size: 1, hash: "a".repeat(64) });
        j.avanzar(TxnEvent::DescargaVerificada).unwrap();
        j
    }

    #[test]
    fn native_journal_selects_good_copy_and_rejects_misplaced_or_future() {
        let old = fixture();
        let raw = old.format();
        assert_eq!(Journal::pick_native([Some(b"torn"), Some(&raw)]).unwrap(), old);
        assert!(Journal::pick_native([Some(&raw), None]).is_err());
        let future = record::frame(JOURNAL_MAGIC, JOURNAL_FORMATO + 1, 2, "");
        assert!(Journal::pick_native([Some(&future), Some(&raw)]).is_err());
        assert!(Journal::pick_native([None, None]).is_err());
    }

    #[test]
    fn native_journal_cannot_skip_state_or_claim_unwritten_progress() {
        let mut old = fixture();
        old.entradas.push(Entrada {
            accion: Accion::Crear, progreso: Progreso::Respaldado,
            path: "bin/new".into(),
            nuevo: Some(Contenido { size: 1, hash: "b".repeat(64) }),
            respaldo: None,
        });
        let raw = old.format();
        let mut next = old.clone();
        next.seq += 1;
        next.estado = TxnState::Confirmado;
        assert!(next.prepare_native_advance([None, Some(&raw)]).is_err());
        next.estado = TxnState::Armado;
        next.entradas[0].progreso = Progreso::Aplicado;
        assert!(next.prepare_native_advance([None, Some(&raw)]).is_err());
        next.entradas[0].progreso = Progreso::Respaldado;
        let armed = next.prepare_native_advance([None, Some(&raw)]).unwrap();
        next.avanzar(TxnEvent::AplicacionIniciada).unwrap();
        let applying = next.prepare_native_advance([Some(&armed), Some(&raw)]).unwrap();
        let mut premature = next.clone();
        premature.avanzar(TxnEvent::AplicacionCompleta).unwrap();
        assert!(premature.prepare_native_advance([Some(&armed), Some(&applying)]).is_err());
        next.seq += 1;
        next.entradas[0].progreso = Progreso::Aplicado;
        let applied = next.prepare_native_advance([Some(&armed), Some(&applying)]).unwrap();
        next.avanzar(TxnEvent::AplicacionCompleta).unwrap();
        assert!(next.prepare_native_advance([Some(&applied), Some(&applying)]).is_ok());
    }

    #[test]
    fn native_selection_rejects_mixed_operations_and_impossible_terminal_progress() {
        let old = fixture();
        let raw = old.format();
        let mut other = old.clone();
        other.seq += 1;
        other.id = TxnId::from_manifest(b"foreign");
        let other_raw = other.format();
        assert!(Journal::pick_native([Some(&other_raw), Some(&raw)]).is_err());
        let mut j = old.clone();
        j.estado = TxnState::Confirmado;
        j.entradas.push(Entrada { accion: Accion::Crear, progreso: Progreso::Respaldado,
            path: "bin/new".into(), nuevo: Some(Contenido { size: 1, hash: "b".repeat(64) }), respaldo: None });
        assert!(j.validate_native().is_err());
        j.entradas[0].progreso = Progreso::Aplicado;
        assert!(j.validate_native().is_ok());
        j.entradas[0].path = "var/lib/soso-update/abc".into();
        assert!(j.validate_native().is_err());
    }

    #[test]
    fn native_pair_rejects_individually_valid_but_contradictory_history() {
        let mut old=fixture();
        old.avanzar(TxnEvent::RegistroArranquePublicado).unwrap();
        let a=old.format();
        let mut next=old.clone();
        next.avanzar(TxnEvent::AplicacionIniciada).unwrap();
        assert_eq!(Journal::pick_native([Some(&a),Some(&next.format())]).unwrap(),next);
        next.kernel_nuevo.as_mut().unwrap().hash="c".repeat(64);
        assert!(Journal::pick_native([Some(&a),Some(&next.format())]).is_err());
        next=old.clone();
        next.seq+=3;
        assert!(Journal::pick_native([Some(&a),Some(&next.format())]).is_err());
        next=old.clone();
        next.seq+=1;
        next.estado=TxnState::Confirmado;
        assert!(Journal::pick_native([Some(&a),Some(&next.format())]).is_err());
    }

    #[test]
    fn exhausted_sequence_does_not_change_journal() {
        let mut j = fixture();
        j.seq = u64::MAX;
        let before = j.clone();
        assert!(j.avanzar(TxnEvent::RegistroArranquePublicado).is_err());
        assert_eq!(j, before);
    }

    #[test]
    fn native_journal_publication_preserves_identity_and_alternates() {
        let old = fixture();
        let raw = old.format();
        let mut next = old.clone();
        next.avanzar(TxnEvent::RegistroArranquePublicado).unwrap();
        let bytes = next.prepare_native_advance([None, Some(&raw)]).unwrap();
        assert_eq!(Journal::pick_native([Some(&bytes), Some(&raw)]).unwrap(), next);
        assert!(old.prepare_native_advance([None, Some(&raw)]).is_err());
        let mut jump = next.clone();
        jump.seq += 1;
        assert!(jump.prepare_native_advance([None, Some(&raw)]).is_err());
        next.version_nueva = "0.9.2".into();
        assert!(next.prepare_native_advance([None, Some(&raw)]).is_err());
    }
}
