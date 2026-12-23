//! Registro de arranque en la ESP: `SOSOTXN.BIN`, 4 KiB pre-creados, cuatro
//! ranuras de 1 KiB escritas por turnos.
//!
//! Es el registro de **decisión**, legible por el shim y por el kernel antes
//! de montar sosofs. Sólo un registro válido puede armar la operación, y sólo
//! una decisión durable identificada por ID la confirma o la deshace.
//! `/etc/soso-release` se reconcilia con esta decisión; nunca al revés.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::record::{self, Framed, RecordError, SLOTS, SLOT_SIZE};
use crate::txn::TxnId;

pub const BOOTREC_MAGIC: &str = "SOSOTXN arranque";
/// Formato 2 (U5a): añade el punto retenido y la decisión de rescate. Los
/// registros de formato 1 **siguen leyéndose**; simplemente no traen punto, y
/// quien los lea tiene que saberlo en vez de suponer que hay vuelta atrás.
pub const BOOTREC_FORMATO: u16 = 3;
/// Primer formato que sabe de puntos retenidos. El 3 sólo se escribe cuando hay
/// suelo de versión: un 2 no es un registro atrasado.
pub const BOOTREC_FORMATO_CON_PUNTOS: u16 = 2;
/// Tamaño del fichero completo en la ESP.
pub const BOOTREC_SIZE: usize = SLOT_SIZE * SLOTS;
pub const NATIVE_SLOT_SIZE: usize = 4096;
pub const NATIVE_BOOTREC_SIZE: usize = NATIVE_SLOT_SIZE * SLOTS;

/// Physical layout is independent of the existing logical record format.
/// Do not change the legacy ABI constants. A 16 KiB image contains four
/// separately aligned 4 KiB slots; no mixed or guessed sizes are accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootLayout { Legacy, Native }

impl BootLayout {
    pub fn from_size(size: usize) -> Result<Self, BootRecError> {
        match size {
            BOOTREC_SIZE => Ok(Self::Legacy),
            NATIVE_BOOTREC_SIZE => Ok(Self::Native),
            _ => Err(RecordError::CampoInvalido("tamaño").into()),
        }
    }
    pub const fn slot_size(self) -> usize {
        match self { Self::Legacy => SLOT_SIZE, Self::Native => NATIVE_SLOT_SIZE }
    }
    pub const fn size(self) -> usize { self.slot_size() * SLOTS }

    pub fn independent_slots(self, file_start_bytes: u64, failure_unit: u64) -> bool {
        failure_unit >= 512 && failure_unit.is_power_of_two()
            && self.slot_size() as u64 % failure_unit == 0
            && file_start_bytes % failure_unit == 0
            && file_start_bytes.checked_add(self.size() as u64).is_some()
    }
}

/// Decisión durable sobre la pareja kernel+rootfs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Decision {
    /// No hay operación en curso.
    #[default]
    Idle,
    /// Preparada y respaldada: aplicar en el próximo arranque.
    Armado,
    /// Aplicada y sin acreditar. Verla **al arrancar** significa que el
    /// arranque anterior no llegó a confirmar: hay que revertir.
    Probando,
    /// La versión nueva es la buena.
    Confirmado,
    /// Reversión pedida a mano.
    Revertir,
    /// Reversión terminada.
    Revertido,
    /// Punto restaurado y **a prueba**: falta que ese arranque se acredite.
    ///
    /// Es la simétrica de `probando`, para la vuelta atrás. Verla al arrancar
    /// significa que la versión restaurada **tampoco** llegó a init, y entonces
    /// lo que toca es decirlo, no repetir la restauración en bucle.
    RestauradoAPrueba,
    /// Rescate pedido desde fuera del sistema actualizado (entrada UEFI o live):
    /// restaurar el **punto retenido**, no la operación en curso. Es la vía para
    /// cuando el fallo aparece después de confirmar, o cuando init/sosh no
    /// arrancan y no hay dónde escribir una petición normal.
    Rescatar,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Idle => "idle",
            Decision::Armado => "armado",
            Decision::Probando => "probando",
            Decision::Confirmado => "confirmado",
            Decision::Revertir => "revertir",
            Decision::Revertido => "revertido",
            Decision::Rescatar => "rescatar",
            Decision::RestauradoAPrueba => "restaurado-a-prueba",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "idle" => Decision::Idle,
            "armado" => Decision::Armado,
            "probando" => Decision::Probando,
            "confirmado" => Decision::Confirmado,
            "revertir" => Decision::Revertir,
            "revertido" => Decision::Revertido,
            "rescatar" => Decision::Rescatar,
            "restaurado-a-prueba" => Decision::RestauradoAPrueba,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootRecord {
    pub decision: Decision,
    pub id: TxnId,
    pub seq: u64,
    /// Versión que se está instalando.
    pub version_nueva: String,
    /// Versión a la que se vuelve si hay que deshacer.
    pub version_anterior: String,
    /// Directorio de la operación dentro de sosofs (`/var/lib/soso-update/`).
    pub dir: String,
    /// Punto retenido al que se vuelve (formato 2). `None` en registros de
    /// formato 1: no es que no haya vuelta atrás, es que ese registro no sabe
    /// de puntos, y confundirlo con «no hay» sería inventarse una garantía.
    pub punto: Option<TxnId>,
    /// Suelo de release explícito; ausente en registros anteriores a v3.
    pub version_minima: Option<String>,
    /// Formato con el que se leyó.
    pub formato: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootRecError {
    Registro(RecordError),
    IdInvalido,
    DecisionInvalida,
    SueloInvalido,
}

impl From<RecordError> for BootRecError {
    fn from(e: RecordError) -> Self {
        BootRecError::Registro(e)
    }
}

/// A checked single-slot publication. The complete expected image permits
/// readback of *all* slots, not just the new decision. Callers must hold
/// their writer lock from preparation through write, durable flush and
/// verification. This value never performs I/O or grants disk authority.
#[derive(Debug)]
pub struct BootPublication {
    offset: usize,
    layout: BootLayout,
    image: Vec<u8>,
    next: BootRecord,
}

impl BootPublication {
    pub fn prepare(before: &[u8], offset: usize, bytes: &[u8])
        -> Result<Self, BootRecError>
    {
        let layout = BootLayout::from_size(before.len())?;
        let next = BootRecord::validar_publicacion_layout(layout, before, offset, bytes)?;
        // Do not overwrite the only valid current record if it is in
        // the wrong physical slot. A CRC-valid but misplaced slot needs
        // explicit offline repair, not another publication.
        for (index, raw) in before.chunks_exact(layout.slot_size()).enumerate() {
            if let Ok(record) = BootRecord::parse(raw) {
                if record.ranura() != index {
                    return Err(RecordError::CampoInvalido("ranura anterior").into());
                }
            }
        }
        let mut image = before.to_vec();
        let end = offset.checked_add(bytes.len()).ok_or(RecordError::Desbordado)?;
        image.get_mut(offset..end).ok_or(RecordError::CampoInvalido("ranura"))?
            .copy_from_slice(bytes);
        // Reject a prospective image that would not select exactly this
        // record (e.g. contradictory retained records) before writing.
        if BootRecord::pick_layout(layout, &image)? != next {
            return Err(RecordError::CampoInvalido("publicacion").into());
        }
        Ok(Self { offset, layout, image, next })
    }

    /// Geometry check for a future native writer: each decision slot must
    /// be composed of whole, independent write-failure units. The caller
    /// must establish the actual power-loss failure unit, not assume the
    /// advertised logical sector size is sufficient. The current 1 KiB
    /// slot format cannot safely publish on 4Kn (or 4 KiB failure units).
    pub fn independent_slots(file_start_bytes: u64, failure_unit: u64) -> bool {
        BootLayout::Legacy.independent_slots(file_start_bytes, failure_unit)
    }

    pub fn offset(&self) -> usize { self.offset }

    pub fn slot(&self) -> &[u8] {
        &self.image[self.offset..self.offset + self.layout.slot_size()]
    }

    /// Check only after a successful durable flush. This is a byte-for-byte
    /// comparison, so collateral changes to old slots cannot pass just
    /// because the new slot still parses.
    pub fn verify(&self, after: &[u8]) -> Result<(), BootRecError> {
        if after != self.image.as_slice() || BootRecord::pick_layout(self.layout, after)? != self.next {
            return Err(RecordError::CampoInvalido("relectura").into());
        }
        Ok(())
    }
}

/// Offline image conversion only. No disk I/O, no authorisation to replace
/// the live FAT file. Preserve every valid historical record byte for byte
/// (including its original logical format and floor), at the same index.
/// The caller must certify the installed release, shim and quiescent journal
/// independently, and must publish only on a disposable/offline copy.
pub fn expand_legacy_offline(before: &[u8], installed_release: &str)
    -> Result<Vec<u8>, BootRecError>
{
    let selected = match BootRecord::pick(before) {
        Ok(r) => Some(r),
        Err(BootRecError::Registro(RecordError::Vacia)) => None,
        Err(e) => return Err(e),
    };
    if let Some(r) = &selected {
        if installed_release.is_empty() || installed_release != r.version_efectiva()
            || !r.permite_arranque_sin_recuperacion(Some(installed_release))
        {
            return Err(RecordError::CampoInvalido("migracion pendiente").into());
        }
    }
    let mut expanded = alloc::vec![0u8; NATIVE_BOOTREC_SIZE];
    for (index, raw) in before.chunks_exact(SLOT_SIZE).enumerate() {
        // Preserve valid records without serializing them again (format 1
        // would otherwise be silently upgraded). Torn slots are discarded.
        if let Ok(r) = BootRecord::parse(raw) {
            if r.ranura() != index {
                return Err(RecordError::CampoInvalido("ranura anterior").into());
            }
            let at = index * NATIVE_SLOT_SIZE;
            expanded[at..at + SLOT_SIZE].copy_from_slice(raw);
        }
    }
    match (selected, BootRecord::pick_layout(BootLayout::Native, &expanded)) {
        (Some(old), Ok(new)) if old == new => Ok(expanded),
        (None, Err(BootRecError::Registro(RecordError::Vacia))) => Ok(expanded),
        _ => Err(RecordError::CampoInvalido("migracion relectura").into()),
    }
}

impl BootRecord {
    pub fn nuevo(decision: Decision, id: TxnId, nueva: &str, anterior: &str, seq: u64) -> Self {
        Self {
            decision,
            id,
            seq,
            version_nueva: nueva.into(),
            version_anterior: anterior.into(),
            dir: id.dir(),
            punto: None,
            version_minima: None,
            formato: 2,
        }
    }

    /// Ata el registro a un punto retenido.
    pub fn con_punto(mut self, punto: TxnId) -> Self {
        self.punto = Some(punto);
        self
    }

    pub fn format(&self) -> Result<Vec<u8>, BootRecError> {
        self.format_layout(BootLayout::Legacy)
    }

    pub fn format_layout(&self, layout: BootLayout) -> Result<Vec<u8>, BootRecError> {
        let mut body = format!(
            "decision={}\nid={}\nversion_nueva={}\nversion_anterior={}\ndir={}\n",
            self.decision.as_str(),
            self.id.to_hex(),
            self.version_nueva,
            self.version_anterior,
            self.dir
        );
        if let Some(p) = self.punto {
            body.push_str(&format!("punto={}\n", p.to_hex()));
        }
        if let Some(floor) = &self.version_minima {
            if crate::semver::parse_floor(floor).is_none() {
                return Err(BootRecError::SueloInvalido);
            }
            body.push_str(&format!("version_minima={}\n", floor));
        }
        record::frame_slot(BOOTREC_MAGIC, if self.version_minima.is_some() { 3 } else { 2 }, self.seq, &body, layout.slot_size())
            .map_err(BootRecError::Registro)
    }

    /// Ranura donde escribir este registro: nunca encima de la última válida.
    pub fn ranura(&self) -> usize {
        record::ranura(self.seq, SLOTS)
    }

    pub fn parse(raw: &[u8]) -> Result<Self, BootRecError> {
        let f = record::parse(BOOTREC_MAGIC, BOOTREC_FORMATO, raw)?;
        Self::from_framed(&f)
    }

    /// Divide los 4 KiB del fichero en ranuras y elige la buena.
    pub fn pick(fichero: &[u8]) -> Result<Self, BootRecError> {
        Self::pick_layout(BootLayout::Legacy, fichero)
    }

    pub fn pick_layout(layout: BootLayout, fichero: &[u8]) -> Result<Self, BootRecError> {
        if fichero.len() != layout.size() {
            return Err(RecordError::CampoInvalido("tamaño").into());
        }
        let slots: Vec<&[u8]> = fichero.chunks_exact(layout.slot_size())
            .map(|raw| if layout == BootLayout::Native { record::committed(raw) } else { raw })
            .collect();
        // Inspect CRC-valid future records too: never silently fall back to
        // an older format after a newer writer has published a decision.
        let (_, f) = record::pick(BOOTREC_MAGIC, u16::MAX, &slots)?;
        if f.formato > BOOTREC_FORMATO {
            return Err(RecordError::FormatoDesconocido(f.formato).into());
        }
        let selected = Self::from_framed(&f)?;
        for (index, raw) in slots.into_iter().enumerate() {
            if let Ok(other) = record::parse(BOOTREC_MAGIC, u16::MAX, raw) {
                if layout == BootLayout::Native && record::ranura(other.seq, SLOTS) != index {
                    return Err(RecordError::CampoInvalido("ranura").into());
                }
                if other.seq == f.seq && other != f {
                    return Err(RecordError::CampoInvalido("seq").into());
                }
                if other.formato > BOOTREC_FORMATO {
                    return Err(RecordError::FormatoDesconocido(other.formato).into());
                }
                let previous = Self::from_framed(&other)?;
                if let Some(floor) = previous.version_minima.as_deref() {
                    if !selected.version_minima.as_deref()
                        .is_some_and(|current| crate::semver::meets_floor(current, floor)) {
                        return Err(BootRecError::SueloInvalido);
                    }
                }
            }
        }
        Ok(selected)
    }

    /// Validate a single-slot publication against the currently durable record.
    /// Must be called under the writer's serialization lock before any I/O.
    pub fn validar_publicacion(fichero: &[u8], offset: usize, bytes: &[u8])
        -> Result<Self, BootRecError>
    {
        Self::validar_publicacion_layout(BootLayout::Legacy, fichero, offset, bytes)
    }

    pub fn validar_publicacion_layout(layout: BootLayout, fichero: &[u8], offset: usize, bytes: &[u8])
        -> Result<Self, BootRecError>
    {
        if bytes.len() != layout.slot_size() || fichero.len() != layout.size() {
            return Err(RecordError::CampoInvalido("tamaño").into());
        }
        let next = Self::parse(bytes)?;
        if offset != next.ranura() * layout.slot_size() {
            return Err(RecordError::CampoInvalido("ranura").into());
        }
        match Self::pick_layout(layout, fichero) {
            Ok(current) => {
                if current.seq.checked_add(1) != Some(next.seq) {
                    return Err(RecordError::CampoInvalido("seq").into());
                }
                // A floor change is a distinct publication on a stable,
                // accredited record, not a side effect of arming an OTA.
                if current.version_minima != next.version_minima {
                    let floor = next.version_minima.as_deref()
                        .ok_or(BootRecError::SueloInvalido)?;
                    let expected = current.preparar_suelo(current.version_efectiva(), floor)?;
                    if expected != next {
                        return Err(BootRecError::SueloInvalido);
                    }
                }
                if let Some(floor) = current.version_minima.as_deref() {
                    if !next.version_minima.as_deref().is_some_and(
                        |v| crate::semver::meets_floor(v, floor))
                    {
                        return Err(BootRecError::SueloInvalido);
                    }
                }
            }
            Err(BootRecError::Registro(RecordError::Vacia)) if next.seq == 1 && next.version_minima.is_none() => {}
            Err(e) => return Err(e),
        }
        if !next.permite_version(next.version_efectiva())
            || (matches!(next.decision, Decision::Armado | Decision::Probando)
                && (!next.permite_version(&next.version_nueva)
                    || !next.permite_version(&next.version_anterior)))
        {
            return Err(BootRecError::SueloInvalido);
        }
        Ok(next)
    }

    fn from_framed(f: &Framed) -> Result<Self, BootRecError> {
        let id = TxnId::from_hex(f.requerido("id")?).ok_or(BootRecError::IdInvalido)?;
        let version_minima = match f.campo("version_minima") {
            Some(v) if f.formato >= 3 && crate::semver::parse_floor(v).is_some() => Some(v.into()),
            Some(_) => return Err(BootRecError::SueloInvalido),
            None if f.formato < 3 => None,
            None => return Err(BootRecError::SueloInvalido),
        };
        Ok(Self {
            version_minima,
            decision: Decision::parse(f.requerido("decision")?)
                .ok_or(BootRecError::DecisionInvalida)?,
            id,
            seq: f.seq,
            version_nueva: f.requerido("version_nueva")?.into(),
            version_anterior: f.requerido("version_anterior")?.into(),
            dir: f.campo("dir").unwrap_or(&id.dir()).into(),
            punto: f.campo("punto").and_then(TxnId::from_hex),
            formato: f.formato,
        })
    }

    /// Comprueba una versión candidata contra el suelo registrado.
    pub fn permite_version(&self, version: &str) -> bool {
        self.version_minima.as_deref().is_none_or(|floor| crate::semver::meets_floor(version, floor))
    }

    /// A native root without a transaction writer may only boot a closed
    /// decision. When a persistent floor exists, the root's actual release
    /// must agree with the effective record and satisfy the floor.
    /// This does not certify the running kernel or authorize OTA writes.
    pub fn permite_arranque_sin_recuperacion(&self, release: Option<&str>) -> bool {
        if self.seq == u64::MAX
            || !matches!(self.decision, Decision::Idle | Decision::Confirmado | Decision::Revertido)
        {
            return false;
        }
        if self.version_minima.is_none() { return true; }
        let Some(version) = release else { return false; };
        self.permite_version(version) && version == self.version_efectiva()
    }

    /// Conserva o eleva el suelo; nunca lo reduce.
    pub fn elevar_suelo(&mut self, floor: &str) -> Result<(), BootRecError> {
        if crate::semver::parse_floor(floor).is_none() || !self.permite_version(floor) {
            return Err(BootRecError::SueloInvalido);
        }
        self.version_minima = Some(floor.into());
        self.formato = BOOTREC_FORMATO;
        Ok(())
    }

    /// Prepare a floor publication on an already accredited release.
    /// No pending transaction may be changed by this operation.
    /// The caller must independently verify the running kernel/shim and
    /// authorize the frontier release; this function does not certify them.
    pub fn preparar_suelo(&self, running: &str, floor: &str) -> Result<Self, BootRecError> {
        if !matches!(self.decision, Decision::Idle | Decision::Confirmado | Decision::Revertido)
            || running != self.version_efectiva()
            || !crate::semver::meets_floor(running, floor)
        {
            return Err(BootRecError::SueloInvalido);
        }
        let mut next = self.clone();
        next.elevar_suelo(floor)?;
        if next.version_minima != self.version_minima {
            next.seq = self.seq.checked_add(1)
                .ok_or(RecordError::Desbordado)?;
        }
        Ok(next)
    }

    /// Versión que debe anunciar `/etc/soso-release` según esta decisión.
    /// La reconciliación es en este sentido: el fichero no decide nada.
    pub fn version_efectiva(&self) -> &str {
        match self.decision {
            Decision::Confirmado | Decision::Probando => &self.version_nueva,
            // Ya se restauró: lo que corre es la anterior, aunque falte
            // acreditar que arranca.
            Decision::RestauradoAPrueba => &self.version_anterior,
            _ => &self.version_anterior,
        }
    }

    /// ¿Este registro sabe de puntos retenidos? Un formato 1 **no**, y hay que
    /// tratarlo como «no consta», no como «no hay».
    pub fn conoce_puntos(&self) -> bool {
        self.formato >= BOOTREC_FORMATO_CON_PUNTOS
    }
}

/// A2-only decision envelope. Keep the ordinary BootRecord reader at
/// format 3: an A1 kernel/shim must fail closed on a format-4 decision,
/// not boot an update whose metadata contract it cannot understand.
/// This is a serialization/admission contract, not an EFI writer.
pub const BOUND_BOOTREC_FORMAT:u16=4;

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct BoundBootRecord {
    decision:BootRecord,
    release_metadata:crate::Hash256,
    transaction_metadata:crate::Hash256,
}

impl BoundBootRecord {
    pub fn new(decision:BootRecord,release_metadata:crate::Hash256,
        transaction_metadata:crate::Hash256)->Result<Self,BootRecError> {
        if decision.formato!=3 || decision.version_minima.is_none()
            || decision.dir!=decision.id.dir() || decision.punto!=Some(decision.id)
            || decision.seq==0 || decision.seq==u64::MAX
            || !matches!(decision.decision,Decision::Armado|Decision::Probando|
                Decision::Confirmado|Decision::Revertir|Decision::Revertido)
            || crate::semver::parse_floor(&decision.version_nueva).is_none()
            || crate::semver::parse_floor(&decision.version_anterior).is_none()
            || !decision.permite_version(&decision.version_nueva)
            || !decision.permite_version(&decision.version_anterior) {
            return Err(RecordError::CampoInvalido("identidad A2").into());
        }
        Ok(Self{decision,release_metadata,transaction_metadata})
    }

    pub fn decision(&self)->&BootRecord {&self.decision}
    pub fn release_metadata_digest(&self)->crate::Hash256 {self.release_metadata}
    pub fn transaction_metadata_digest(&self)->crate::Hash256 {self.transaction_metadata}

    pub fn format(&self)->Result<Vec<u8>,BootRecError> {
        let raw=self.decision.format_layout(BootLayout::Native)?;
        let base=record::parse(BOOTREC_MAGIC,BOOTREC_FORMATO,&raw)?;
        let body=format!("{}native_release_metadata={}\nnative_transaction_metadata={}\n",
            base.body,crate::hex_of(self.release_metadata),crate::hex_of(self.transaction_metadata));
        record::frame_slot(BOOTREC_MAGIC,BOUND_BOOTREC_FORMAT,base.seq,&body,NATIVE_SLOT_SIZE)
            .map_err(BootRecError::Registro)
    }

    pub fn parse(raw:&[u8])->Result<Self,BootRecError> {
        if raw.len()!=NATIVE_SLOT_SIZE {return Err(RecordError::CampoInvalido("ranura A2").into());}
        let f=record::parse(BOOTREC_MAGIC,BOUND_BOOTREC_FORMAT,raw)?;
        if f.formato!=BOUND_BOOTREC_FORMAT {
            return Err(RecordError::FormatoDesconocido(f.formato).into());
        }
        let (base,binding)=f.body.split_once("native_release_metadata=")
            .ok_or(RecordError::CampoAusente("native_release_metadata"))?;
        let (release,transaction)=binding.split_once("\nnative_transaction_metadata=")
            .ok_or(RecordError::CampoAusente("native_transaction_metadata"))?;
        let transaction=transaction.strip_suffix('\n')
            .ok_or(RecordError::CampoInvalido("native_transaction_metadata"))?;
        let release=crate::hash::decode_hex_sha256(release)
            .ok_or(RecordError::CampoInvalido("native_release_metadata"))?;
        let transaction=crate::hash::decode_hex_sha256(transaction)
            .ok_or(RecordError::CampoInvalido("native_transaction_metadata"))?;
        let bytes=record::frame_slot(BOOTREC_MAGIC,3,f.seq,base,NATIVE_SLOT_SIZE)?;
        let value=Self::new(BootRecord::parse(&bytes)?,release,transaction)?;
        // The entire slot must be canonical, not just its CRC-valid prefix.
        if value.format()?.as_slice()!=raw {
            return Err(RecordError::CampoInvalido("registro A2 no canonico").into());
        }
        Ok(value)
    }

    /// Check exact persisted inventory and immutable journal identity.
    /// The release sidecar digest is checked by the separate release
    /// admission path, before generating the transaction inventory.
    pub fn verify_inventory(&self,j:&super::journal::Journal,
        raw:&[u8])->Result<super::metadata::NativeMetadata,BootRecError> {
        if j.id!=self.decision.id || j.version_nueva!=self.decision.version_nueva
            || j.version_anterior!=self.decision.version_anterior
            || raw.len()>super::history::MAX_RECORD
            || crate::sha256(raw)!=self.transaction_metadata {
            return Err(RecordError::CampoInvalido("inventario A2").into());
        }
        super::metadata::NativeMetadata::parse(raw,j)
            .map_err(|_|RecordError::CampoInvalido("inventario A2").into())
    }

    /// Select the newest A2 decision after validating every retained
    /// adjacent transition. A new transaction is admitted only after the
    /// preceding transaction reached a terminal decision and the installed
    /// version exactly matches its declared predecessor.
    pub fn pick(image:&[u8])->Result<Self,BootRecError> {
        let records=native_decisions(image)?;
        let Some(NativeDecision::Bound(selected))=records.last() else {
            return Err(RecordError::CampoInvalido("registro A2 ausente").into());
        };

        // Validate the retained format-1/2/3 history with the legacy reader,
        // but only after removing format-4 slots. A valid A1 history can
        // contain several consecutive legacy decisions before its first
        // bound A2 publication; those are not a downgrade.
        let mut legacy_image=alloc::vec![0u8;NATIVE_BOOTREC_SIZE];
        for (index,raw) in image.chunks_exact(NATIVE_SLOT_SIZE).enumerate() {
            if let Ok(f)=record::parse(BOOTREC_MAGIC,u16::MAX,record::committed(raw)) {
                if f.formato<=BOOTREC_FORMATO {
                    let start=index*NATIVE_SLOT_SIZE;
                    legacy_image[start..start+NATIVE_SLOT_SIZE].copy_from_slice(raw);
                }
            }
        }
        if legacy_image.iter().any(|byte|*byte!=0) {
            BootRecord::pick_layout(BootLayout::Native,&legacy_image)?;
        }

        // Once format 4 has appeared, no later legacy record is admissible,
        // even if another bound record follows it. Before that boundary,
        // preserve the full legacy history and validate its floor above.
        let mut saw_bound=false;
        for record in &records {
            match record {
                NativeDecision::Bound(_)=>saw_bound=true,
                NativeDecision::Legacy(_) if saw_bound=>
                    return Err(RecordError::CampoInvalido("downgrade A2").into()),
                NativeDecision::Legacy(_)=>{},
            }
        }
        if selected.decision.seq>1 {
            let previous=records.iter().find(|r|r.seq().checked_add(1)==Some(selected.decision.seq))
                .ok_or(RecordError::CampoInvalido("predecesor A2 ausente"))?;
            previous.validate_successor(selected)?;
        }
        for pair in records.windows(2) {
            if pair[0].seq().checked_add(1)==Some(pair[1].seq()) {
                if let NativeDecision::Bound(next)=&pair[1] {
                    pair[0].validate_successor(next)?;
                }
            }
        }
        Ok(selected.clone())
    }
}

/// A retained physical decision may be an older A1/v3 record or a bound A2
/// record. The distinction is preserved during transition validation.
#[derive(Clone,Debug,PartialEq,Eq)]
enum NativeDecision { Legacy(BootRecord), Bound(BoundBootRecord) }
impl NativeDecision {
    fn seq(&self)->u64 {
        match self {Self::Legacy(r)=>r.seq,Self::Bound(r)=>r.decision.seq}
    }
    fn validate_successor(&self,next:&BoundBootRecord)->Result<(),BootRecError> {
        let n=&next.decision;
        let (seq,decision,version,floor)=match self {
            Self::Legacy(r)=>(r.seq,r.decision,r.version_efectiva(),r.version_minima.as_deref()),
            Self::Bound(r)=>(r.decision.seq,r.decision.decision,r.decision.version_efectiva(),
                r.decision.version_minima.as_deref()),
        };
        if seq.checked_add(1)!=Some(n.seq) {
            return Err(RecordError::CampoInvalido("transicion A2").into());
        }
        let floor_ok=match (n.version_minima.as_deref(),floor) {
            (Some(_),None)=>true,
            (Some(new),Some(old))=>crate::semver::meets_floor(new,old),
            _=>false,
        };
        if !floor_ok {return Err(BootRecError::SueloInvalido);}
        match self {
            Self::Legacy(r)=>{
                if !matches!(decision,Decision::Idle|Decision::Confirmado|Decision::Revertido)
                    || n.decision!=Decision::Armado || n.version_anterior!=version {
                    return Err(RecordError::CampoInvalido("predecesor A1").into());
                }
            }
            Self::Bound(old)=>{
                let o=&old.decision;
                if o.id==n.id {
                    if o.version_nueva!=n.version_nueva || o.version_anterior!=n.version_anterior
                        || o.punto!=n.punto || old.release_metadata!=next.release_metadata
                        || old.transaction_metadata!=next.transaction_metadata
                        || o.version_minima!=n.version_minima {
                        return Err(RecordError::CampoInvalido("identidad A2").into());
                    }
                    let allowed=matches!((o.decision,n.decision),
                        (Decision::Armado,Decision::Probando)
                        |(Decision::Armado,Decision::Revertir)
                        |(Decision::Probando,Decision::Confirmado)
                        |(Decision::Probando,Decision::Revertir)
                        |(Decision::Confirmado,Decision::Revertir)
                        |(Decision::Revertir,Decision::Revertido));
                    if !allowed {return Err(RecordError::CampoInvalido("estado A2").into());}
                } else if !matches!(o.decision,Decision::Confirmado|Decision::Revertido)
                    || n.decision!=Decision::Armado || n.version_anterior!=version {
                    return Err(RecordError::CampoInvalido("nueva transaccion A2").into());
                }
            }
        }
        Ok(())
    }
}

fn native_decisions(image:&[u8])->Result<Vec<NativeDecision>,BootRecError> {
    if image.len()!=NATIVE_BOOTREC_SIZE {
        return Err(RecordError::CampoInvalido("tamaño A2").into());
    }
    let mut records:Vec<NativeDecision>=Vec::new();
    for (index,raw) in image.chunks_exact(NATIVE_SLOT_SIZE).enumerate() {
        let f=match record::parse(BOOTREC_MAGIC,u16::MAX,record::committed(raw)) {
            Ok(f)=>f,
            Err(RecordError::Vacia)=>continue,
            Err(_)=>continue,
        };
        if f.formato>BOUND_BOOTREC_FORMAT || record::ranura(f.seq,SLOTS)!=index {
            return Err(RecordError::CampoInvalido("ranura/formato A2").into());
        }
        let candidate=if f.formato==BOUND_BOOTREC_FORMAT {
            NativeDecision::Bound(BoundBootRecord::parse(raw)?)
        } else {
            NativeDecision::Legacy(BootRecord::parse(raw)?)
        };
        if records.iter().any(|r|r.seq()==candidate.seq()) {
            return Err(RecordError::CampoInvalido("secuencia duplicada").into());
        }
        records.push(candidate);
    }
    records.sort_by_key(NativeDecision::seq);
    Ok(records)
}

/// The closed decision preceding a first A2 publication. A freshly installed
/// disk has never published one: only an entirely blank file (every slot
/// `Vacia`, never a corrupt one) stands for "idle on `installed`", sequence 0,
/// with the floor at that version. The caller must still certify that the
/// active root really is `installed`.
pub fn closed_predecessor(image:&[u8],installed:&str,id:TxnId)->Result<BootRecord,BootRecError> {
    match BootRecord::pick_layout(BootLayout::Native,image) {
        Err(BootRecError::Registro(RecordError::Vacia))=>{
            let mut idle=BootRecord::nuevo(Decision::Idle,id,installed,installed,0);
            idle.elevar_suelo(installed)?;
            Ok(idle)
        }
        other=>other,
    }
}

/// Checked A2 single-slot image. The writer must hold exclusivity, write
/// only the 4 KiB slot, durably flush, and verify the complete image by readback.
pub struct BoundBootPublication {
    offset:usize,
    image:Vec<u8>,
    next:BoundBootRecord,
}
impl BoundBootPublication {
    pub fn prepare(before:&[u8],offset:usize,bytes:&[u8])->Result<Self,BootRecError> {
        let records=native_decisions(before)?;
        let current=records.last().ok_or(RecordError::CampoInvalido("registro anterior A2"))?;
        let next=BoundBootRecord::parse(bytes)?;
        if offset!=next.decision.ranura()*NATIVE_SLOT_SIZE {
            return Err(RecordError::CampoInvalido("ranura A2").into());
        }
        current.validate_successor(&next)?;
        let mut image=before.to_vec();
        let end=offset.checked_add(bytes.len()).ok_or(RecordError::Desbordado)?;
        image.get_mut(offset..end).ok_or(RecordError::CampoInvalido("ranura A2"))?
            .copy_from_slice(bytes);
        if BoundBootRecord::pick(&image)?!=next {
            return Err(RecordError::CampoInvalido("publicacion A2").into());
        }
        Ok(Self{offset,image,next})
    }
    /// First format-4 publication from a closed legacy/native format-3
    /// decision. Preserve that exact predecessor in its original slot; no
    /// conversion or overwrite of the only valid decision is allowed.
    pub fn prepare_first(before:&[u8],offset:usize,bytes:&[u8])->Result<Self,BootRecError> {
        if before.len()!=NATIVE_BOOTREC_SIZE || bytes.len()!=NATIVE_SLOT_SIZE {
            return Err(RecordError::CampoInvalido("tamaño inicial A2").into());
        }
        let next=BoundBootRecord::parse(bytes)?;
        let r=next.decision();
        let current=closed_predecessor(before,&r.version_anterior,r.id)?;
        if !matches!(current.decision,Decision::Idle|Decision::Confirmado|Decision::Revertido)
            || current.seq.checked_add(1)!=Some(r.seq)
            || r.decision!=Decision::Armado || r.version_anterior!=current.version_efectiva()
            || r.punto!=Some(r.id) || r.dir!=r.id.dir()
            || offset!=r.ranura()*NATIVE_SLOT_SIZE
            || !r.version_minima.as_deref().is_some_and(|floor|
                crate::semver::meets_floor(current.version_efectiva(),floor)
                    && r.permite_version(&r.version_nueva)
                    && r.permite_version(&r.version_anterior))
            || current.version_minima.as_deref().is_some_and(|old|
                !r.version_minima.as_deref().is_some_and(|new|crate::semver::meets_floor(new,old))) {
            return Err(RecordError::CampoInvalido("primera decision A2").into());
        }
        let mut image=before.to_vec();
        let end=offset.checked_add(bytes.len()).ok_or(RecordError::Desbordado)?;
        image.get_mut(offset..end).ok_or(RecordError::CampoInvalido("ranura A2"))?
            .copy_from_slice(bytes);
        if BoundBootRecord::pick(&image)?!=next {
            return Err(RecordError::CampoInvalido("primera publicacion A2").into());
        }
        Ok(Self{offset,image,next})
    }

    pub fn offset(&self)->usize {self.offset}
    pub fn slot(&self)->&[u8] {&self.image[self.offset..self.offset+NATIVE_SLOT_SIZE]}
    pub fn verify(&self,after:&[u8])->Result<(),BootRecError> {
        if after!=self.image.as_slice() || BoundBootRecord::pick(after)?!=self.next {
            return Err(RecordError::CampoInvalido("relectura A2").into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod native_boot_tests {
    use super::*;

    fn bound_fixture()->(BoundBootRecord,super::super::journal::Journal,Vec<u8>) {
        use alloc::collections::BTreeMap;
        use super::super::{TxnState,journal::{Journal,Entrada,Accion,Contenido,Progreso},
            metadata::{FileMetadata,NativeMetadata}};
        let id=TxnId::from_manifest(b"a2 release");
        let mut j=Journal::nuevo(id,"1.1.0","1.0.0");
        j.estado=TxnState::Armado;j.seq=1;
        let old=Contenido{size:3,hash:crate::hex_sha256(b"old")};
        let new=Contenido{size:3,hash:crate::hex_sha256(b"new")};
        j.kernel_anterior=Some(old.clone());j.kernel_nuevo=Some(new.clone());
        j.entradas.push(Entrada{path:"bin/app".into(),accion:Accion::Reemplazar,
            progreso:Progreso::Respaldado,respaldo:Some(old),nuevo:Some(new)});
        let m=FileMetadata{uid:0,gid:0,mode:0o644,mtime:1};
        let meta=NativeMetadata::new(&j,BTreeMap::from([("bin/app".into(),m)]),
            BTreeMap::from([("bin/app".into(),FileMetadata{mode:0o755,..m})])).unwrap();
        let raw=meta.format(&j).unwrap();
        let mut r=BootRecord::nuevo(Decision::Armado,id,"1.1.0","1.0.0",2).con_punto(id);
        r.elevar_suelo("1.0.0").unwrap();
        (BoundBootRecord::new(r,crate::sha256(b"trusted release metadata"),crate::sha256(&raw)).unwrap(),j,raw)
    }

    fn put_bound(image:&mut [u8],r:&BoundBootRecord) {
        let at=r.decision().ranura()*NATIVE_SLOT_SIZE;
        image[at..at+NATIVE_SLOT_SIZE].copy_from_slice(&r.format().unwrap());
    }

    #[test]
    fn bound_record_preserves_inventory_and_old_reader_rejects_it() {
        let (r,mut j,raw)=bound_fixture();
        let slot=r.format().unwrap();
        assert_eq!(BoundBootRecord::parse(&slot).unwrap(),r);
        assert!(BootRecord::parse(&slot).is_err());
        assert!(r.verify_inventory(&j,&raw).is_ok());
        j.estado=super::super::TxnState::Aplicando;
        j.seq+=1;
        assert!(r.verify_inventory(&j,&raw).is_ok());
        let mut corrupt=raw.clone();corrupt[0]^=1;
        assert!(r.verify_inventory(&j,&corrupt).is_err());
        j.entradas[0].nuevo.as_mut().unwrap().hash=crate::hex_sha256(b"other");
        assert!(r.verify_inventory(&j,&raw).is_err());
        let mut image=alloc::vec![0;NATIVE_BOOTREC_SIZE];
        let mut previous=BootRecord::nuevo(Decision::Idle,r.decision.id,"1.1.0","1.0.0",1);
        previous.elevar_suelo("1.0.0").unwrap();
        let at=previous.ranura()*NATIVE_SLOT_SIZE;
        image[at..at+NATIVE_SLOT_SIZE].copy_from_slice(&previous.format_layout(BootLayout::Native).unwrap());
        put_bound(&mut image,&r);
        assert_eq!(BoundBootRecord::pick(&image).unwrap(),r);
        assert!(BootRecord::pick_layout(BootLayout::Native,&image).is_err());
    }

    #[test]
    fn bound_publication_validates_state_machine_and_allows_next_transaction() {
        let (initial,_,_)=bound_fixture();
        let mut image=alloc::vec![0;NATIVE_BOOTREC_SIZE];
        let mut legacy=BootRecord::nuevo(Decision::Idle,initial.decision.id,"1.1.0","1.0.0",1);
        legacy.elevar_suelo("1.0.0").unwrap();
        let at=legacy.ranura()*NATIVE_SLOT_SIZE;
        image[at..at+NATIVE_SLOT_SIZE].copy_from_slice(&legacy.format_layout(BootLayout::Native).unwrap());
        put_bound(&mut image,&initial);

        let mut trial=initial.clone();
        trial.decision.seq+=1;
        trial.decision.decision=Decision::Probando;
        let bytes=trial.format().unwrap();
        let plan=BoundBootPublication::prepare(&image,trial.decision.ranura()*NATIVE_SLOT_SIZE,&bytes).unwrap();
        let mut after=image.clone();
        after[plan.offset()..plan.offset()+NATIVE_SLOT_SIZE].copy_from_slice(plan.slot());
        assert_eq!(plan.verify(&after),Ok(()));
        assert_eq!(BoundBootRecord::pick(&after).unwrap(),trial);

        let mut confirmed=trial.clone();
        confirmed.decision.seq+=1;
        confirmed.decision.decision=Decision::Confirmado;
        let bytes=confirmed.format().unwrap();
        let plan=BoundBootPublication::prepare(&after,confirmed.decision.ranura()*NATIVE_SLOT_SIZE,&bytes).unwrap();
        let mut terminal=after.clone();
        terminal[plan.offset()..plan.offset()+NATIVE_SLOT_SIZE].copy_from_slice(plan.slot());
        plan.verify(&terminal).unwrap();

        let next_id=TxnId::from_manifest(b"next release");
        let mut next=BootRecord::nuevo(Decision::Armado,next_id,"1.2.0","1.1.0",5).con_punto(next_id);
        next.elevar_suelo("1.0.0").unwrap();
        let next=BoundBootRecord::new(next,[7;32],[8;32]).unwrap();
        let bytes=next.format().unwrap();
        let plan=BoundBootPublication::prepare(&terminal,next.decision.ranura()*NATIVE_SLOT_SIZE,&bytes).unwrap();
        let mut second=terminal.clone();
        second[plan.offset()..plan.offset()+NATIVE_SLOT_SIZE].copy_from_slice(plan.slot());
        plan.verify(&second).unwrap();
        assert_eq!(BoundBootRecord::pick(&second).unwrap(),next);

        let mut skipped=next.clone();
        skipped.decision.seq+=1;
        skipped.decision.decision=Decision::Confirmado;
        assert!(BoundBootPublication::prepare(&second,skipped.decision.ranura()*NATIVE_SLOT_SIZE,
            &skipped.format().unwrap()).is_err());
        let mut wrong_previous=BootRecord::nuevo(Decision::Armado,
            TxnId::from_manifest(b"wrong previous"),"1.3.0","1.0.0",5)
            .con_punto(TxnId::from_manifest(b"wrong previous"));
        wrong_previous.elevar_suelo("1.0.0").unwrap();
        let wrong=BoundBootRecord::new(wrong_previous,[9;32],[10;32]).unwrap();
        assert!(BoundBootPublication::prepare(&second,wrong.decision.ranura()*NATIVE_SLOT_SIZE,
            &wrong.format().unwrap()).is_err());
    }

    #[test]
    fn bound_selector_refuses_newer_legacy_and_conflicting_digest() {
        let (r,_,_)=bound_fixture();
        let mut image=alloc::vec![0;NATIVE_BOOTREC_SIZE];
        let mut legacy=r.decision().clone();
        legacy.seq=1;legacy.decision=Decision::Idle;
        let at=legacy.ranura()*NATIVE_SLOT_SIZE;
        image[at..at+NATIVE_SLOT_SIZE].copy_from_slice(&legacy.format_layout(BootLayout::Native).unwrap());
        put_bound(&mut image,&r);
        assert_eq!(BoundBootRecord::pick(&image).unwrap(),r);
        let mut next=r.clone();
        next.decision.seq+=1;next.decision.decision=Decision::Probando;
        put_bound(&mut image,&next);
        assert_eq!(BoundBootRecord::pick(&image).unwrap(),next);
        next.transaction_metadata[0]^=1;
        put_bound(&mut image,&next);
        assert!(BoundBootRecord::pick(&image).is_err());
        legacy.seq=3;
        let at=legacy.ranura()*NATIVE_SLOT_SIZE;
        image[at..at+NATIVE_SLOT_SIZE].copy_from_slice(&legacy.format_layout(BootLayout::Native).unwrap());
        assert!(BoundBootRecord::pick(&image).is_err());
    }

    #[test]
    fn native_boot_rejects_pending_decisions_even_without_floor() {
        for decision in [Decision::Armado, Decision::Probando, Decision::Revertir,
            Decision::Rescatar, Decision::RestauradoAPrueba] {
            let r = BootRecord::nuevo(decision, TxnId::from_manifest(b"native"),
                "0.9.1", "0.9.0", 1);
            assert!(!r.permite_arranque_sin_recuperacion(Some("0.9.0")));
        }
    }

    #[test]
    fn native_boot_checks_the_actual_release_against_the_durable_decision() {
        for decision in [Decision::Idle, Decision::Confirmado, Decision::Revertido] {
            let mut r = BootRecord::nuevo(decision, TxnId::from_manifest(b"native"),
                "0.9.1", "0.9.0", 1);
            assert!(r.permite_arranque_sin_recuperacion(None));
            r.elevar_suelo("0.9.0").unwrap();
            assert!(r.permite_arranque_sin_recuperacion(Some(r.version_efectiva())));
            for wrong in [None, Some("0.8.9"), Some("0.9.2"), Some("0.9.0-rc1")] {
                assert!(!r.permite_arranque_sin_recuperacion(wrong));
            }
            r.seq = u64::MAX;
            assert!(!r.permite_arranque_sin_recuperacion(Some(r.version_efectiva())));
        }
    }
}


#[cfg(test)]
mod bound_first_publication_tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn first_bound_publication_accepts_multiple_closed_legacy_predecessors() {
        let old_id=TxnId::from_manifest(b"legacy A1 history");
        let mut first=BootRecord::nuevo(Decision::Idle,old_id,"1.0.0","1.0.0",1);
        first.elevar_suelo("1.0.0").unwrap();
        let mut previous=BootRecord::nuevo(Decision::Confirmado,old_id,"1.1.0","1.0.0",2)
            .con_punto(old_id);
        previous.elevar_suelo("1.0.0").unwrap();

        let id=TxnId::from_manifest(b"first bound A2 after A1 history");
        let mut decision=BootRecord::nuevo(Decision::Armado,id,"1.2.0","1.1.0",3).con_punto(id);
        decision.elevar_suelo("1.0.0").unwrap();
        let next=BoundBootRecord::new(decision,[7;32],[8;32]).unwrap();

        let mut before=vec![0;NATIVE_BOOTREC_SIZE];
        for record in [&first,&previous] {
            let at=record.ranura()*NATIVE_SLOT_SIZE;
            before[at..at+NATIVE_SLOT_SIZE]
                .copy_from_slice(&record.format_layout(BootLayout::Native).unwrap());
        }
        let slot=next.format().unwrap();
        let offset=next.decision().ranura()*NATIVE_SLOT_SIZE;
        let publication=BoundBootPublication::prepare_first(&before,offset,&slot).unwrap();
        let mut after=before.clone();
        after[publication.offset()..publication.offset()+NATIVE_SLOT_SIZE]
            .copy_from_slice(publication.slot());
        publication.verify(&after).unwrap();
        assert_eq!(BoundBootRecord::pick(&after).unwrap(),next);
    }

    #[test]
    fn first_bound_publication_accepts_a_never_written_file_but_not_a_corrupt_one() {
        let id=TxnId::from_manifest(b"first bound A2 on a fresh install");
        let bound=|seq| {
            let mut d=BootRecord::nuevo(Decision::Armado,id,"1.1.0","1.0.0",seq).con_punto(id);
            d.elevar_suelo("1.0.0").unwrap();
            BoundBootRecord::new(d,[7;32],[8;32]).unwrap()
        };
        let next=bound(1);
        let slot=next.format().unwrap();
        let offset=next.decision().ranura()*NATIVE_SLOT_SIZE;
        let blank=vec![0;NATIVE_BOOTREC_SIZE];
        let publication=BoundBootPublication::prepare_first(&blank,offset,&slot).unwrap();
        let mut after=blank.clone();
        after[offset..offset+NATIVE_SLOT_SIZE].copy_from_slice(publication.slot());
        publication.verify(&after).unwrap();
        assert_eq!(BoundBootRecord::pick(&after).unwrap(),next);

        // The first sequence is 1: a gap would claim a missing predecessor.
        let gap=bound(2);
        assert!(BoundBootPublication::prepare_first(&blank,
            gap.decision().ranura()*NATIVE_SLOT_SIZE,&gap.format().unwrap()).is_err());
        // A damaged slot is a lost decision, not a file never written.
        let mut corrupt=blank;
        corrupt[..16].copy_from_slice(b"not a record....");
        assert!(BoundBootPublication::prepare_first(&corrupt,offset,&slot).is_err());
        assert!(closed_predecessor(&corrupt,"1.0.0",id).is_err());
    }

    #[test]
    fn first_bound_publication_preserves_a_closed_legacy_predecessor() {
        let id=TxnId::from_manifest(b"first bound A2 publication");
        let mut decision=BootRecord::nuevo(Decision::Armado,id,"1.1.0","1.0.0",2).con_punto(id);
        decision.elevar_suelo("1.0.0").unwrap();
        let next=BoundBootRecord::new(decision,[7;32],[8;32]).unwrap();
        let mut previous=BootRecord::nuevo(
            Decision::Revertido,id,"1.1.0","1.0.0",1).con_punto(id);
        previous.elevar_suelo("1.0.0").unwrap();
        let mut before=vec![0;NATIVE_BOOTREC_SIZE];
        let at=previous.ranura()*NATIVE_SLOT_SIZE;
        before[at..at+NATIVE_SLOT_SIZE]
            .copy_from_slice(&previous.format_layout(BootLayout::Native).unwrap());

        let slot=next.format().unwrap();
        let offset=next.decision().ranura()*NATIVE_SLOT_SIZE;
        let publication=BoundBootPublication::prepare_first(&before,offset,&slot).unwrap();
        let mut after=before.clone();
        after[publication.offset()..publication.offset()+NATIVE_SLOT_SIZE]
            .copy_from_slice(publication.slot());
        publication.verify(&after).unwrap();
        assert_eq!(BoundBootRecord::pick(&after).unwrap(),next);
        assert!(BootRecord::pick_layout(BootLayout::Native,&after).is_err());
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;
    use alloc::vec;

    fn fixture() -> (Vec<u8>, BootRecord) {
        let id = TxnId::from_manifest(b"publication");
        let mut old = BootRecord::nuevo(Decision::Idle, id, "0.9.0", "0.9.0", 1);
        old.elevar_suelo("0.9.0").unwrap();
        let mut before = vec![0; BOOTREC_SIZE];
        let at = old.ranura() * SLOT_SIZE;
        before[at..at + SLOT_SIZE].copy_from_slice(&old.format().unwrap());
        (before, old)
    }

    #[test]
    fn native_publication_requires_independent_failure_units() {
        assert!(BootPublication::independent_slots(4096, 512));
        assert!(BootPublication::independent_slots(4096, 1024));
        assert!(!BootPublication::independent_slots(4096, 4096));
        assert!(!BootPublication::independent_slots(4096, 2048));
        assert!(!BootPublication::independent_slots(512, 1024));
        assert!(!BootPublication::independent_slots(4096, 0));
        assert!(!BootPublication::independent_slots(u64::MAX - 511, 512));
    }

    #[test]
    fn exact_publication_and_readback() {
        let (before, mut next) = fixture();
        next.seq += 1;
        let p = BootPublication::prepare(&before, next.ranura() * SLOT_SIZE,
            &next.format().unwrap()).unwrap();
        let mut after = before.clone();
        after[p.offset()..p.offset() + SLOT_SIZE].copy_from_slice(p.slot());
        assert_eq!(p.verify(&after), Ok(()));
        assert_eq!(BootRecord::pick(&after).unwrap(), next);
        // A torn new slot or even a change in unused bytes of an old
        // slot is not a successful publication.
        assert!(p.verify(&before).is_err());
        let mut damaged = after.clone();
        damaged[p.offset() + 8] ^= 1;
        assert!(p.verify(&damaged).is_err());
        after[BOOTREC_SIZE - 1] ^= 1;
        assert!(p.verify(&after).is_err());
        assert!(p.verify(&after[..SLOT_SIZE]).is_err());
    }

    #[test]
    fn publication_cannot_overwrite_misplaced_current_record() {
        let (_, mut next) = fixture();
        let mut before = vec![0; BOOTREC_SIZE];
        next.seq += 1;
        let target = next.ranura() * SLOT_SIZE;
        next.seq -= 1;
        before[target..target + SLOT_SIZE].copy_from_slice(&next.format().unwrap());
        next.seq += 1;
        assert!(BootPublication::prepare(&before, target, &next.format().unwrap()).is_err());
    }

    #[test]
    fn publication_rejects_stale_wrong_slot_and_floor_loss() {
        let (before, mut next) = fixture();
        let raw = next.format().unwrap();
        assert!(BootPublication::prepare(&before, next.ranura() * SLOT_SIZE, &raw).is_err());
        next.seq += 1;
        let raw = next.format().unwrap();
        assert!(BootPublication::prepare(&before, 0, &raw).is_err());
        next.version_minima = None;
        assert!(BootPublication::prepare(&before, next.ranura() * SLOT_SIZE,
            &next.format().unwrap()).is_err());
    }
}

#[cfg(test)]
mod native_layout_tests {
    use super::*;
    use alloc::vec;

    fn fixture() -> BootRecord {
        let id = TxnId::from_manifest(b"native layout");
        let mut r = BootRecord::nuevo(Decision::Confirmado, id, "0.9.1", "0.9.0", 5).con_punto(id);
        r.elevar_suelo("0.9.0").unwrap();
        r
    }

    fn image(r: &BootRecord, layout: BootLayout) -> Vec<u8> {
        let mut out = vec![0; layout.size()];
        let at = r.ranura() * layout.slot_size();
        out[at..at+layout.slot_size()].copy_from_slice(&r.format_layout(layout).unwrap());
        out
    }

    #[test]
    fn native_layout_preserves_legacy_contract_and_isolates_slots() {
        let r = fixture();
        let old = image(&r, BootLayout::Legacy);
        let mut native = expand_legacy_offline(&old, "0.9.1").unwrap();
        assert_eq!(native.len(), 16 * 1024);
        assert!(BootLayout::Native.independent_slots(4096, 4096));
        assert!(!BootLayout::Native.independent_slots(512, 4096));
        assert!(!BootLayout::Legacy.independent_slots(4096, 4096));
        assert_eq!(BootRecord::pick_layout(BootLayout::Native, &native).unwrap(), r);
        assert!(BootRecord::pick(&native).is_err());
        assert_eq!(BootRecord::pick(&old).unwrap(), r);
        let mut next = r.clone();
        next.seq += 1;
        let p = BootPublication::prepare(&native, next.ranura()*NATIVE_SLOT_SIZE,
            &next.format_layout(BootLayout::Native).unwrap()).unwrap();
        let at = p.offset();
        let previous = native.clone();
        native[at..at+NATIVE_SLOT_SIZE].copy_from_slice(p.slot());
        assert_eq!(p.verify(&native), Ok(()));
        // A torn new physical sector cannot invalidate the previous one.
        native[at..at+NATIVE_SLOT_SIZE].fill(0xa5);
        assert_eq!(BootRecord::pick_layout(BootLayout::Native, &native).unwrap(), r);
        assert_eq!(&native[..at], &previous[..at]);
        assert_eq!(&native[at+NATIVE_SLOT_SIZE..], &previous[at+NATIVE_SLOT_SIZE..]);
        assert!(p.verify(&native).is_err());
    }

    #[test]
    fn migration_rejects_pending_mismatched_and_misplaced_records() {
        let mut r = fixture();
        let old = image(&r, BootLayout::Legacy);
        assert!(expand_legacy_offline(&old, "0.9.0").is_err());
        r.decision = Decision::Armado;
        assert!(expand_legacy_offline(&image(&r, BootLayout::Legacy), "0.9.0").is_err());
        let mut wrong = vec![0; BOOTREC_SIZE];
        wrong[..SLOT_SIZE].copy_from_slice(&fixture().format().unwrap());
        assert!(expand_legacy_offline(&wrong, "0.9.1").is_err());
        assert!(expand_legacy_offline(&vec![0xa5; BOOTREC_SIZE], "0.9.1").is_err());
        let empty = expand_legacy_offline(&vec![0; BOOTREC_SIZE], "0.9.1").unwrap();
        assert_eq!(BootRecord::pick_layout(BootLayout::Native, &empty),
            Err(BootRecError::Registro(RecordError::Vacia)));
    }
}
