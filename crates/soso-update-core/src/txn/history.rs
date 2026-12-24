//! Read-only native history admission. A terminal decision alone cannot
//! prove that another operation directory is not pending.
use alloc::{format, string::String, vec::Vec, collections::BTreeSet};
use super::{TxnState, bootrec::BootRecord, journal::{Contenido, Journal}, punto::Punto,
    metadata::NativeMetadata};
use super::reconcile::{reconcile, EstadoEsp, EstadoJournal, Recuperacion};

pub const BASE: &str = "/var/lib/soso-update";
/// Guarda contra registros corruptos (diario, punto, manifiesto, metadatos),
/// que sí se interpretan en memoria. No limita los ficheros administrados: esos
/// se miden y copian por tramos y su único tope es el espacio del volumen.
pub const MAX_RECORD: usize = 32 * 1024 * 1024;
/// Entradas de una operación; una release completa ronda las 6 000.
pub const MAX_ENTRADAS: usize = 65536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryError { Io, Limit, Directory, Journal, Pending, Decision, Point, Backup, Metadata }

/// Implementations must not follow symlinks, accept special files or
/// allocate more than max bytes. None means a genuinely absent path.
pub trait Reader {
    fn directories(&mut self) -> Result<Vec<String>, HistoryError>;
    fn read(&mut self, path: &str, max: usize) -> Result<Option<Vec<u8>>, HistoryError>;
    /// Exact size and digest of a file of at most max bytes, computed in
    /// bounded chunks. Same path rules as read.
    fn measure(&mut self, path: &str, max: u64) -> Result<Option<Contenido>, HistoryError>;
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub journals: usize,
    pub points: usize,
    pub backup_bytes: u64,
    /// Only the point referenced by the current EFI decision owns the single kernel slot.
    pub referenced_kernel: Option<super::journal::Contenido>,
    /// Kernel that a closed current decision says must be running.
    pub closed_kernel: Option<super::journal::Contenido>,
}

pub fn inspect<R: Reader>(reader: &mut R, record: Option<&BootRecord>, guid: &str)
    -> Result<Report, HistoryError>
{
    inspect_inner(reader,record,guid,false,false,None)
}

/// Only the prospective trial record may have a pending journal. This
/// is publication evidence, not permission to boot that trial.
pub fn inspect_trial<R:Reader>(reader:&mut R,record:&BootRecord,guid:&str)
    ->Result<Report,HistoryError>
{
    if record.decision!=super::bootrec::Decision::Probando || record.punto!=Some(record.id) {
        return Err(HistoryError::Decision);
    }
    inspect_inner(reader,Some(record),guid,true,false,None)
}

/// Metadata-aware history admission. The caller supplies independently
/// authenticated inventories for every retained point, not just the current
/// transaction. Legacy retained points must be explicitly migrated or
/// retired before using this entry point. The policy never auto-downgrades
/// when a sidecar is missing; selecting it from durable boot evidence is a
/// separate A2 integration requirement.
pub fn inspect_with_metadata<R:Reader>(reader:&mut R,record:Option<&BootRecord>,guid:&str,
    expected:&[NativeMetadata])->Result<Report,HistoryError> {
    inspect_inner(reader,record,guid,false,false,Some(expected))
}

pub fn inspect_trial_with_metadata<R:Reader>(reader:&mut R,record:&BootRecord,guid:&str,
    expected:&[NativeMetadata])->Result<Report,HistoryError> {
    if record.decision!=super::bootrec::Decision::Probando || record.punto!=Some(record.id) {
        return Err(HistoryError::Decision);
    }
    inspect_inner(reader,Some(record),guid,true,false,Some(expected))
}

/// Recovery admission for a bound format-4 decision. It permits a pending
/// current journal only when the durable EFI decision and journal form a
/// non-diagnostic recovery action. Other operation directories remain
/// terminal-only and must carry their own authenticated metadata inventory.
pub fn inspect_recovery_with_metadata<R:Reader>(reader:&mut R,record:&BootRecord,guid:&str,
    expected:&[NativeMetadata])->Result<Report,HistoryError> {
    if !matches!(record.decision,super::bootrec::Decision::Armado|super::bootrec::Decision::Probando
        |super::bootrec::Decision::Revertir|super::bootrec::Decision::Confirmado
        |super::bootrec::Decision::Revertido) || record.punto!=Some(record.id) {
        return Err(HistoryError::Decision);
    }
    inspect_inner(reader,Some(record),guid,false,true,Some(expected))
}

/// A complete native operation that has not touched the system. Applying makes
/// `Aplicando` durable before the first change, so a journal still saying this
/// proves it even if the decision that armed it was lost.
fn never_armed<R:Reader>(reader:&mut R,dir:&str)->Result<bool,HistoryError> {
    let base=format!("{BASE}/{dir}");
    let a=reader.read(&format!("{base}/diario.0"),MAX_RECORD)?;
    let b=reader.read(&format!("{base}/diario.1"),MAX_RECORD)?;
    let Ok(j)=Journal::pick_native([a.as_deref(),b.as_deref()]) else {return Ok(false)};
    let Some(metadata)=reader.read(&format!("{base}/metadata.native.rec"),MAX_RECORD)? else {return Ok(false)};
    Ok(j.id.dir()==dir && j.estado==TxnState::Armado
        && j.entradas.iter().all(|e|e.progreso==super::journal::Progreso::Respaldado)
        && NativeMetadata::parse(&metadata,&j).is_ok())
}

fn inspect_inner<R:Reader>(reader:&mut R,record:Option<&BootRecord>,guid:&str,trial:bool,
    recovery:bool,expected:Option<&[NativeMetadata]>)->Result<Report,HistoryError>
{
    let mut dirs = reader.directories()?;
    if record.is_none() {
        // Blank until the first native update is armed. The machine may stop
        // between publishing that operation and arming it, and must still boot.
        for dir in &dirs {
            if !never_armed(reader,dir)? { return Err(HistoryError::Decision); }
        }
        dirs.clear();
    }
    if let Some(inventories)=expected {
        // A2: the EFI decision is the only authority. Certify exactly the
        // operation it names; a closed predecessor or a successor that was
        // never armed may coexist with it, in any number, and neither grants
        // nor denies anything. This also keeps the cost of a boot constant.
        dirs.retain(|d| record.is_some_and(|r| r.dir==*d));
        let mut ids=BTreeSet::new();
        // Full ID, not merely the abbreviated directory.
        for m in inventories {
            if !ids.insert(m.id().to_hex()) {return Err(HistoryError::Metadata);}
        }
    }
    let mut matched_metadata=0usize;
    let mut report = Report::default();
    let mut seen = BTreeSet::new();
    let mut found_point = false;
    let mut found_current = false;
    for dir in dirs {
        if dir.len() != 16 || !dir.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !seen.insert(dir.clone()) {
            return Err(HistoryError::Directory);
        }
        let base = format!("{BASE}/{dir}");
        let a = reader.read(&format!("{base}/diario.0"), MAX_RECORD)?;
        let b = reader.read(&format!("{base}/diario.1"), MAX_RECORD)?;
        let j = Journal::pick_native([a.as_deref(), b.as_deref()]).map_err(|_| HistoryError::Journal)?;
        if j.id.dir() != dir { return Err(HistoryError::Journal); }
        let current_trial=trial && j.estado==TxnState::Probando
            && record.is_some_and(|r|r.id==j.id && r.dir==dir);
        let current_recovery=recovery && record.is_some_and(|r|r.id==j.id && r.dir==dir)
            && !matches!(reconcile(&EstadoEsp::Registro(record.unwrap().clone()),
                &EstadoJournal::Diario(j.clone())),
                Recuperacion::Normal|Recuperacion::Descartar(_)|Recuperacion::Diagnostico(_));
        if !current_trial && !current_recovery
            && !matches!(j.estado,TxnState::Confirmado|TxnState::Revertido|TxnState::Descartado) {
            return Err(HistoryError::Pending);
        }
        if j.entradas.len() > MAX_ENTRADAS { return Err(HistoryError::Limit); }
        report.journals += 1;
        if let Some(r) = record.filter(|r| r.dir == dir) {
            if r.id != j.id || r.version_nueva != j.version_nueva || r.version_anterior != j.version_anterior
                || (!current_trial && !current_recovery
                    && reconcile(&EstadoEsp::Registro(r.clone()), &EstadoJournal::Diario(j.clone())) != Recuperacion::Normal) {
                return Err(HistoryError::Decision);
            }
            found_current = true;
            report.closed_kernel = match r.decision {
                super::bootrec::Decision::Confirmado => j.kernel_nuevo.clone(),
                super::bootrec::Decision::Revertido => j.kernel_anterior.clone(),
                _ => None,
            };
        }
        let point = reader.read(&format!("{base}/punto.rec"), MAX_RECORD)?;
        let referenced = record.is_some_and(|r| r.punto == Some(j.id));
        let metadata=reader.read(&format!("{base}/metadata.native.rec"),MAX_RECORD)?;
        match expected {
            None if metadata.is_some()=>return Err(HistoryError::Metadata),
            None=>{},
            Some(inventories)=>{
                let inventory=inventories.iter().find(|m|m.id()==j.id);
                match (point.is_some(),metadata.as_deref(),inventory) {
                    (true,Some(raw),Some(m))=>{
                        let actual=NativeMetadata::parse(raw,&j).map_err(|_|HistoryError::Metadata)?;
                        if actual!=*m {return Err(HistoryError::Metadata);}
                        matched_metadata+=1;
                    }
                    // A discarded operation without a retained point
                    // needs no rollback inventory.
                    (false,None,None) if j.estado==TxnState::Descartado=>{},
                    _=>return Err(HistoryError::Metadata),
                }
            }
        }
        if let Some(bytes) = point {
            let p = Punto::parse(&bytes).map_err(|_| HistoryError::Point)?;
            p.validar_inventario_nativo(&j, guid).map_err(|_| HistoryError::Point)?;
            for e in &p.entradas {
                if let Some(c) = &e.respaldo {
                    report.backup_bytes = report.backup_bytes.checked_add(c.size).ok_or(HistoryError::Limit)?;
                    let copy = reader.measure(&format!("{base}/respaldo/{}", e.path), c.size)?
                        .ok_or(HistoryError::Backup)?;
                    if copy != *c {
                        return Err(HistoryError::Backup);
                    }
                }
            }
            if referenced {
                found_point = true;
                report.referenced_kernel = Some(p.kernel.clone());
            }
            report.points += 1;
        } else if referenced {
            return Err(HistoryError::Point);
        }
    }
    if let Some(r) = record {
        if r.dir != r.id.dir() || (r.punto.is_some() && !found_point) {
            return Err(HistoryError::Point);
        }
        if !found_current && (trial || reconcile(&EstadoEsp::Registro(r.clone()), &EstadoJournal::Ausente) != Recuperacion::Normal) {
            return Err(HistoryError::Decision);
        }
    }
    if expected.is_some_and(|inventories|matched_metadata!=inventories.len()) {
        return Err(HistoryError::Metadata);
    }
    // Kernel backup bytes live in EFI. The expectation is exported to the
    // caller for independent readback; it is not evidence of restoration.
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{TxnId, bootrec::Decision, journal::{Accion, Entrada, Progreso}};
    use alloc::collections::BTreeMap;
    struct Memory { dirs: Vec<String>, files: BTreeMap<String, Vec<u8>> }
    impl Reader for Memory {
        fn directories(&mut self) -> Result<Vec<String>, HistoryError> { Ok(self.dirs.clone()) }
        fn read(&mut self, path: &str, max: usize) -> Result<Option<Vec<u8>>, HistoryError> {
            match self.files.get(path) {
                Some(b) if b.len() > max => Err(HistoryError::Limit),
                b => Ok(b.cloned()),
            }
        }
        fn measure(&mut self, path: &str, max: u64) -> Result<Option<Contenido>, HistoryError> {
            Ok(self.read(path, max as usize)?.map(|b| Contenido::de(&b)))
        }
    }
    fn fixture() -> (Memory, BootRecord, Journal) {
        let id = TxnId::from_manifest(b"history");
        let c = Contenido { size: 3, hash: crate::hex_sha256(b"old") };
        let mut j = Journal::nuevo(id, "1.1.0", "1.0.0");
        j.estado = TxnState::Confirmado;
        j.seq = 5;
        j.kernel_nuevo = Some(c.clone());
        j.kernel_anterior = Some(c.clone());
        j.entradas.push(Entrada { accion: Accion::Reemplazar, progreso: Progreso::Aplicado,
            path: "bin/app".into(), nuevo: Some(c.clone()), respaldo: Some(c.clone()) });
        let mut entries = j.entradas.clone();
        entries[0].nuevo = None;
        entries[0].progreso = Progreso::Respaldado;
        let p = Punto::nuevo(id,"1.0.0","build","esp",c,entries);
        let mut m = Memory { dirs: alloc::vec![id.dir()], files: BTreeMap::new() };
        let base = format!("{BASE}/{}", id.dir());
        m.files.insert(format!("{base}/diario.1"), j.format());
        m.files.insert(format!("{base}/punto.rec"), p.format());
        m.files.insert(format!("{base}/respaldo/bin/app"), b"old".to_vec());
        (m, BootRecord::nuevo(Decision::Confirmado,id,"1.1.0","1.0.0",5).con_punto(id), j)
    }
    fn metadata_fixture()->(Memory,BootRecord,Journal,NativeMetadata) {
        use super::super::metadata::FileMetadata;
        let (mut m,r,j)=fixture();
        let old=FileMetadata{uid:7,gid:9,mode:0o640,mtime:10};
        let new=FileMetadata{uid:0,gid:0,mode:0o755,mtime:20};
        let meta=NativeMetadata::new(&j,BTreeMap::from([("bin/app".into(),old)]),
            BTreeMap::from([("bin/app".into(),new)])).unwrap();
        m.files.insert(format!("{BASE}/{}/metadata.native.rec",r.dir),meta.format(&j).unwrap());
        (m,r,j,meta)
    }

    #[test]
    fn metadata_history_rejects_missing_unexpected_and_corrupt_inventory() {
        let (mut m,r,j,meta)=metadata_fixture();
        let expected=core::slice::from_ref(&meta);
        assert!(inspect_with_metadata(&mut m,Some(&r),"esp",expected).is_ok());
        assert_eq!(inspect(&mut m,Some(&r),"esp"),Err(HistoryError::Metadata));
        assert_eq!(inspect_with_metadata(&mut m,Some(&r),"esp",&[]),Err(HistoryError::Metadata));
        assert_eq!(inspect_with_metadata(&mut m,Some(&r),"esp",&[meta.clone(),meta.clone()]),Err(HistoryError::Metadata));
        let path=format!("{BASE}/{}/metadata.native.rec",r.dir);
        let raw=m.files.remove(&path).unwrap();
        assert_eq!(inspect_with_metadata(&mut m,Some(&r),"esp",expected),Err(HistoryError::Metadata));
        let mut corrupt=raw.clone();corrupt[0]^=1;
        m.files.insert(path.clone(),corrupt);
        assert_eq!(inspect_with_metadata(&mut m,Some(&r),"esp",expected),Err(HistoryError::Metadata));
        // A CRC-valid but different owner/mode is also rejected against
        // the independently supplied inventory.
        let mut changed=*meta.after("bin/app").unwrap();changed.mode=0o600;
        let alternate=NativeMetadata::new(&j,BTreeMap::from([("bin/app".into(),*meta.before("bin/app").unwrap())]),
            BTreeMap::from([("bin/app".into(),changed)])).unwrap();
        m.files.insert(path.clone(),alternate.format(&j).unwrap());
        assert_eq!(inspect_with_metadata(&mut m,Some(&r),"esp",expected),Err(HistoryError::Metadata));
        m.files.insert(path,raw);
        m.files.insert(format!("{BASE}/{}/respaldo/bin/app",r.dir),b"bad".to_vec());
        assert_eq!(inspect_with_metadata(&mut m,Some(&r),"esp",expected),Err(HistoryError::Backup));
    }

    /// Successive updates: the closed operation stays valid while others,
    /// even torn or pending ones, sit next to it; none can stand in for it.
    #[test]
    fn only_the_operation_named_by_the_decision_is_certified() {
        let (mut m,r,j,meta)=metadata_fixture();
        let expected=core::slice::from_ref(&meta);
        for n in 0..200u64 {m.dirs.push(format!("{n:016x}"));}
        let mut pending=j.clone();
        pending.id=TxnId::from_manifest(b"next");
        pending.estado=TxnState::Armado;
        m.dirs.push(pending.id.dir());
        m.files.insert(format!("{BASE}/{}/diario.1",pending.id.dir()),pending.format());
        let report=inspect_with_metadata(&mut m,Some(&r),"esp",expected).unwrap();
        assert_eq!((report.journals,report.points,&report.closed_kernel),(1,1,&j.kernel_nuevo));
        m.dirs.retain(|d|*d!=r.dir);
        assert!(inspect_with_metadata(&mut m,Some(&r),"esp",expected).is_err());
    }

    #[test]
    fn metadata_recovery_admits_only_a_consistent_pending_current_journal() {
        let (mut m,mut r,mut j,meta)=metadata_fixture();
        j.estado=TxnState::Probando;
        j.seq=5;
        let base=format!("{BASE}/{}",r.dir);
        m.files.insert(format!("{base}/diario.1"),j.format());
        r.decision=Decision::Armado;
        r.seq=6;
        let expected=core::slice::from_ref(&meta);
        assert!(inspect_recovery_with_metadata(&mut m,&r,"esp",expected).is_ok());
        assert_eq!(inspect_with_metadata(&mut m,Some(&r),"esp",expected),Err(HistoryError::Pending));
        j.estado=TxnState::Descargando;
        m.files.insert(format!("{base}/diario.1"),j.format());
        assert!(inspect_recovery_with_metadata(&mut m,&r,"esp",expected).is_err());
    }

    #[test]
    fn metadata_trial_keeps_pending_and_point_admission_strict() {
        let (mut m,mut r,mut j,meta)=metadata_fixture();
        r.decision=Decision::Probando;j.estado=TxnState::Probando;
        let base=format!("{BASE}/{}",r.dir);
        m.files.insert(format!("{base}/diario.1"),j.format());
        let expected=core::slice::from_ref(&meta);
        assert!(inspect_trial_with_metadata(&mut m,&r,"esp",expected).is_ok());
        assert_eq!(inspect_with_metadata(&mut m,Some(&r),"esp",expected),Err(HistoryError::Pending));
        assert_eq!(inspect_trial(&mut m,&r,"esp"),Err(HistoryError::Metadata));
        m.files.remove(&format!("{base}/punto.rec"));
        assert!(inspect_trial_with_metadata(&mut m,&r,"esp",expected).is_err());
    }

    #[test]
    fn without_a_decision_only_an_untouched_operation_is_admitted() {
        let (mut m,r,mut j,_)=metadata_fixture();
        let base=format!("{BASE}/{}",r.dir);
        let mut boot=|j:&Journal| {
            m.files.insert(format!("{base}/diario.1"),j.format());
            inspect(&mut m,None,"esp")
        };
        assert_eq!(boot(&j),Err(HistoryError::Decision));
        j.estado=TxnState::Armado;
        assert_eq!(boot(&j),Err(HistoryError::Decision)); // an entry was applied
        j.entradas[0].progreso=Progreso::Respaldado;
        assert_eq!(boot(&j),Ok(Report::default()));
        for estado in [TxnState::Aplicando,TxnState::Probando,TxnState::Revirtiendo] {
            j.estado=estado;
            assert_eq!(boot(&j),Err(HistoryError::Decision),"{estado:?}");
        }
        j.estado=TxnState::Armado;
        assert_eq!(boot(&j),Ok(Report::default()));
        m.files.remove(&format!("{base}/metadata.native.rec")); // not a native operation
        assert_eq!(inspect(&mut m,None,"esp"),Err(HistoryError::Decision));
    }

    #[test]
    fn history_requires_terminal_matching_and_complete_backups() {
        let (mut m,r,mut j)=fixture();
        assert_eq!(inspect(&mut m,Some(&r),"esp"),Ok(Report{journals:1,points:1,backup_bytes:3,referenced_kernel:j.kernel_anterior.clone(),closed_kernel:j.kernel_nuevo.clone()}));
        assert_eq!(inspect(&mut m,None,"esp"),Err(HistoryError::Decision));
        assert_eq!(inspect(&mut m,Some(&r),"foreign"),Err(HistoryError::Point));
        let base=format!("{BASE}/{}",j.id.dir());
        m.files.insert(format!("{base}/respaldo/bin/app"),b"bad".to_vec());
        assert_eq!(inspect(&mut m,Some(&r),"esp"),Err(HistoryError::Backup));
        j.estado=TxnState::Probando;
        m.files.insert(format!("{base}/diario.1"),j.format());
        assert_eq!(inspect(&mut m,Some(&r),"esp"),Err(HistoryError::Pending));
    }
    #[test]
    fn trial_history_admits_only_current_applied_journal_and_complete_point() {
        let (mut m,mut r,mut j)=fixture();
        r.decision=Decision::Probando;
        j.estado=TxnState::Probando;
        let base=format!("{BASE}/{}",r.dir);
        m.files.insert(format!("{base}/diario.1"),j.format());
        assert_eq!(inspect(&mut m,Some(&r),"esp"),Err(HistoryError::Pending));
        assert!(inspect_trial(&mut m,&r,"esp").is_ok());
        let other=TxnId::from_manifest(b"other pending trial");
        let mut foreign=j.clone();foreign.id=other;
        m.dirs.push(other.dir());
        m.files.insert(format!("{BASE}/{}/diario.1",other.dir()),foreign.format());
        assert_eq!(inspect_trial(&mut m,&r,"esp"),Err(HistoryError::Pending));
        m.dirs.pop();
        m.files.remove(&format!("{base}/punto.rec"));
        assert_eq!(inspect_trial(&mut m,&r,"esp"),Err(HistoryError::Point));
        r.decision=Decision::Confirmado;
        assert_eq!(inspect_trial(&mut m,&r,"esp"),Err(HistoryError::Decision));
    }

    #[test]
    fn history_rejects_missing_referenced_point_and_unrelated_pending_directory() {
        let (mut m,r,_)=fixture();
        let other=TxnId::from_manifest(b"another");
        let mut j=Journal::nuevo(other,"1.2.0","1.1.0");
        j.seq=1;
        m.dirs.push(other.dir());
        m.files.insert(format!("{BASE}/{}/diario.1",other.dir()),j.format());
        assert_eq!(inspect(&mut m,Some(&r),"esp"),Err(HistoryError::Pending));
        m.dirs.pop();
        m.files.remove(&format!("{BASE}/{}/punto.rec",r.id.dir()));
        assert_eq!(inspect(&mut m,Some(&r),"esp"),Err(HistoryError::Point));
    }
}
