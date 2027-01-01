//! Native EFI publication contract. No disk capability is granted here.
//! The caller owns an exclusive, certified file and has independently
//! accredited the power-loss failure unit and durable flush.
use alloc::vec::Vec;
use super::{bootrec::{BootLayout, BootPublication, BootRecord, BoundBootRecord,
        BoundBootPublication, Decision, NATIVE_SLOT_SIZE},
    journal::Journal, reconcile::{reconcile, EstadoEsp, EstadoJournal, Recuperacion}};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishError { Geometry, Decision, Journal, Sequence, Changed, Read, Write, Flush, Verify, Uncertain, ActiveRoot, ActiveKernel }

/// An intentionally narrow initial scope: finish a terminal journal whose
/// corresponding EFI decision was not published. No new transaction,
/// rescue request, floor raise, arbitrary replacement or state skip.
pub struct TerminalPublication {
    before: Vec<u8>,
    publication: BootPublication,
    next: BootRecord,
    journal: Journal,
}
impl TerminalPublication {
    pub fn prepare(before: &[u8], journal: &Journal, start_bytes: u64,
                   certified_failure_unit: u64) -> Result<Self, PublishError> {
        Self::prepare_inner(before,journal,start_bytes,certified_failure_unit,false)
    }

    /// Separate trial publication: does not authorize init or confirmation.
    /// Only Armado + a fully applied durable journal may enter Probando.
    pub fn prepare_trial(before:&[u8],journal:&Journal,start_bytes:u64,
                         certified_failure_unit:u64)->Result<Self,PublishError> {
        Self::prepare_inner(before,journal,start_bytes,certified_failure_unit,true)
    }

    fn prepare_inner(before:&[u8],journal:&Journal,start_bytes:u64,
                     certified_failure_unit:u64,trial:bool)->Result<Self,PublishError> {
        if !BootLayout::Native.independent_slots(start_bytes, certified_failure_unit)
            || start_bytes % 4096 != 0 {
            return Err(PublishError::Geometry);
        }
        let current = BootRecord::pick_layout(BootLayout::Native, before)
            .map_err(|_| PublishError::Decision)?;
        journal.validate_native().map_err(|_| PublishError::Journal)?;
        if journal.id != current.id || current.dir != journal.id.dir()
            || journal.version_nueva != current.version_nueva
            || journal.version_anterior != current.version_anterior {
            return Err(PublishError::Journal);
        }
        let decision = match reconcile(&EstadoEsp::Registro(current.clone()), &EstadoJournal::Diario(journal.clone())) {
            Recuperacion::PublicarProbando(_) if trial && current.decision==Decision::Armado
                && current.punto==Some(current.id) && journal.estado==super::TxnState::Probando
                && current.seq.checked_add(3).is_some_and(|n|n<u64::MAX)
                && current.permite_version(&current.version_anterior)
                && current.permite_version(&current.version_nueva) => Decision::Probando,
            Recuperacion::CompletarConfirmacion(_) if !trial && journal.estado == super::TxnState::Confirmado
                && current.decision == Decision::Probando => Decision::Confirmado,
            Recuperacion::CompletarReversion(_) if !trial && journal.estado == super::TxnState::Revertido
                && matches!(current.decision, Decision::Armado | Decision::Probando | Decision::Revertir | Decision::Confirmado)
                => Decision::Revertido,
            _ => return Err(PublishError::Decision),
        };
        let mut next = current;
        next.decision = decision;
        next.seq = next.seq.checked_add(1).filter(|n| *n < u64::MAX).ok_or(PublishError::Sequence)?;
        let bytes = next.format_layout(BootLayout::Native).map_err(|_| PublishError::Decision)?;
        let publication = BootPublication::prepare(before, next.ranura()*NATIVE_SLOT_SIZE, &bytes)
            .map_err(|_| PublishError::Decision)?;
        Ok(Self { before: before.to_vec(), publication, next, journal: journal.clone() })
    }
    /// Reconcile from the actual durable alternating copies, not a journal
    /// assembled in RAM or selected by the legacy permissive parser.
    pub fn from_durable_copies(before: &[u8], copies: [Option<&[u8]>;2], start_bytes: u64,
                               certified_failure_unit: u64) -> Result<Self, PublishError> {
        let journal = Journal::pick_native(copies).map_err(|_| PublishError::Journal)?;
        Self::prepare(before, &journal, start_bytes, certified_failure_unit)
    }

    pub fn trial_from_durable_copies(before:&[u8],copies:[Option<&[u8]>;2],start_bytes:u64,
                                     certified_failure_unit:u64)->Result<Self,PublishError> {
        let journal=Journal::pick_native(copies).map_err(|_|PublishError::Journal)?;
        Self::prepare_trial(before,&journal,start_bytes,certified_failure_unit)
    }

    /// The prospective terminal decision is needed for history admission
    /// before granting any I/O. It is not yet a durable record.
    pub fn prospective_record(&self) -> &BootRecord { &self.next }

    /// Verify the actual active root after the terminal journal is durable.
    /// The caller must compute active_kernel from the actual boot kernel
    /// and maintain exclusive early-boot ownership throughout publication.
    /// The read callback is required to reject aliases/special files, enforce
    /// max and measure in bounded chunks. None means genuinely absent.
    pub fn certify_pair(self, release: &[u8], active_kernel: &super::journal::Contenido,
        read: impl FnMut(&str, u64) -> Result<Option<super::journal::Contenido>, ()>)
        -> Result<CertifiedPublication, PublishError>
    {
        verify_pair(&self.next,&self.journal,release,active_kernel,is_forward(&self.next),read)?;
        Ok(CertifiedPublication(self))
    }

    /// A2 caller must select this path from authenticated durable evidence
    /// and maintain exclusivity. The metadata inventory has already passed
    /// strict history admission; verify the active file images as well.
    pub fn certify_pair_with_metadata(self,release:&[u8],
        active_kernel:&super::journal::Contenido,metadata:&super::metadata::NativeMetadata,
        read:impl FnMut(&str,u64)->Result<Option<super::native_apply::FileImage>,()>)
        ->Result<CertifiedPublication,PublishError> {
        verify_pair_with_metadata(&self.next,&self.journal,release,active_kernel,metadata,read)?;
        Ok(CertifiedPublication(self))
    }
}

/// A2 decision transition. These are deliberately separate from the
/// A1/legacy publisher: format-4 records bind both metadata digests.
pub struct BoundPublication {
    before:Vec<u8>,
    publication:BoundBootPublication,
    next:BoundBootRecord,
    journal:Journal,
    metadata:super::metadata::NativeMetadata,
    verify_record:BootRecord,
}
impl BoundPublication {
    pub fn prospective_record(&self)->&BoundBootRecord {&self.next}
    pub fn journal(&self)->&Journal {&self.journal}
    pub fn metadata(&self)->&super::metadata::NativeMetadata {&self.metadata}

    fn evidence(current:&BoundBootRecord,journal:&Journal,manifest:&[u8],
        release_raw:&[u8],transaction_raw:&[u8])
        ->Result<super::metadata::NativeMetadata,PublishError> {
        if current.decision().id!=journal.id
            || current.decision().version_nueva!=journal.version_nueva
            || current.decision().version_anterior!=journal.version_anterior {
            return Err(PublishError::Journal);
        }
        // The user-space release admission parsed and validated the publisher
        // sidecar before arming. Early boot rechecks the exact durable hashes
        // bound into format 4, then validates the local before/after inventory.
        // This keeps the kernel on the txn-only feature set (no manifest parser).
        if crate::sha256(release_raw)!=current.release_metadata_digest() {
            return Err(PublishError::Journal);
        }
        let metadata=current.verify_inventory(journal,transaction_raw)
            .map_err(|_|PublishError::Journal)?;
        metadata.verify_manifest(manifest).map_err(|_|PublishError::Journal)?;
        Ok(metadata)
    }

    /// Initial A2 arm from either a closed legacy format-3 decision or a
    /// previous closed format-4 decision. The caller supplies the independently
    /// authenticated publisher digest; no filesystem or EFI I/O occurs here.
    pub fn prepare_arm(before:&[u8],copies:[Option<&[u8]>;2],manifest:&[u8],
        release_raw:&[u8],expected_release_digest:crate::Hash256,
        transaction_raw:&[u8],start_bytes:u64,failure_unit:u64)->Result<Self,PublishError> {
        Self::prepare_arm_inner(before,copies,manifest,release_raw,expected_release_digest,
            transaction_raw,start_bytes,failure_unit,None)
    }

    /// Encrypted Primary independently selects an exact Prepared root
    /// and prospective format-4 decision before any EFI write. Only
    /// this explicit path permits a still Preparado journal; the native
    /// applicator will durably advance it after observing Armado.
    /// The caller must obtain approved_decision from its authenticated
    /// inventory, not from an untrusted release or the EFI image.
    pub fn prepare_arm_from_prepared(before:&[u8],copies:[Option<&[u8]>;2],manifest:&[u8],
        release_raw:&[u8],expected_release_digest:crate::Hash256,
        transaction_raw:&[u8],start_bytes:u64,failure_unit:u64,
        approved_decision:crate::Hash256)->Result<Self,PublishError>{
        if approved_decision==[0;32]{return Err(PublishError::Decision);}
        Self::prepare_arm_inner(before,copies,manifest,release_raw,expected_release_digest,
            transaction_raw,start_bytes,failure_unit,Some(approved_decision))
    }

    fn prepare_arm_inner(before:&[u8],copies:[Option<&[u8]>;2],manifest:&[u8],
        release_raw:&[u8],expected_release_digest:crate::Hash256,
        transaction_raw:&[u8],start_bytes:u64,failure_unit:u64,
        approved_decision:Option<crate::Hash256>)->Result<Self,PublishError>{
        if !BootLayout::Native.independent_slots(start_bytes,failure_unit) || start_bytes%4096!=0 {
            return Err(PublishError::Geometry);
        }
        let journal=Journal::pick_native(copies).map_err(|_|PublishError::Journal)?;
        journal.validate_native().map_err(|_|PublishError::Journal)?;
        let expected_state=if approved_decision.is_some(){super::TxnState::Preparado}else{super::TxnState::Armado};
        if journal.estado!=expected_state ||
            journal.entradas.iter().any(|e|e.progreso!=super::journal::Progreso::Respaldado) ||
            journal.kernel_anterior.is_none()
            || journal.kernel_nuevo.is_none()
            || crate::sha256(release_raw)!=expected_release_digest {
            return Err(PublishError::Journal);
        }
        let metadata=super::metadata::NativeMetadata::parse(transaction_raw,&journal)
            .map_err(|_|PublishError::Journal)?;
        metadata.verify_manifest(manifest).map_err(|_|PublishError::Journal)?;
        let current_bound=BoundBootRecord::pick(before).ok();
        let current=if let Some(bound)=&current_bound {bound.decision().clone()}
            else {super::bootrec::closed_predecessor(before,&journal.version_anterior,journal.id)
                .map_err(|_|PublishError::Decision)?};
        if !matches!(current.decision,Decision::Idle|Decision::Confirmado|Decision::Revertido)
            || current.seq==u64::MAX || current.version_efectiva()!=journal.version_anterior.as_str()
            || journal.version_anterior.is_empty() || !current.permite_version(&journal.version_nueva) {
            return Err(PublishError::Decision);
        }
        let seq=current.seq.checked_add(1).filter(|n|*n<u64::MAX).ok_or(PublishError::Sequence)?;
        let floor=current.version_minima.clone().unwrap_or_else(||current.version_efectiva().into());
        let mut next_record=BootRecord::nuevo(Decision::Armado,journal.id,&journal.version_nueva,
            current.version_efectiva(),seq).con_punto(journal.id);
        next_record.elevar_suelo(&floor).map_err(|_|PublishError::Decision)?;
        let next=BoundBootRecord::new(next_record,expected_release_digest,
            crate::sha256(transaction_raw)).map_err(|_|PublishError::Decision)?;
        let bytes=next.format().map_err(|_|PublishError::Decision)?;
        if approved_decision.is_some_and(|approved|crate::sha256(&bytes)!=approved){
            return Err(PublishError::Decision);
        }
        let publication=if current_bound.is_some() {
            BoundBootPublication::prepare(before,next.decision().ranura()*NATIVE_SLOT_SIZE,&bytes)
        } else {
            BoundBootPublication::prepare_first(before,next.decision().ranura()*NATIVE_SLOT_SIZE,&bytes)
        }.map_err(|_|PublishError::Decision)?;
        Ok(Self{before:before.to_vec(),publication,next,journal,metadata,verify_record:current})
    }

    fn finish(before:&[u8],current:&BoundBootRecord,journal:&Journal,
        metadata:super::metadata::NativeMetadata,next_decision:Decision,
        start_bytes:u64,failure_unit:u64)->Result<Self,PublishError> {
        if !BootLayout::Native.independent_slots(start_bytes,failure_unit)
            || start_bytes%4096!=0 {
            return Err(PublishError::Geometry);
        }
        let mut next=current.decision().clone();
        next.decision=next_decision;
        next.seq=next.seq.checked_add(1).filter(|n|*n<u64::MAX)
            .ok_or(PublishError::Sequence)?;
        let next=BoundBootRecord::new(next,current.release_metadata_digest(),
            current.transaction_metadata_digest()).map_err(|_|PublishError::Decision)?;
        let bytes=next.format().map_err(|_|PublishError::Decision)?;
        let publication=BoundBootPublication::prepare(before,
            next.decision().ranura()*NATIVE_SLOT_SIZE,&bytes)
            .map_err(|_|PublishError::Decision)?;
        let verify_record=next.decision().clone();
        Ok(Self{before:before.to_vec(),publication,next,journal:journal.clone(),metadata,verify_record})
    }

    /// The root apply has completed durably (journal Probando), but the
    /// EFI decision is still Armado. This publishes only the trial state.
    pub fn prepare_trial(before:&[u8],copies:[Option<&[u8]>;2],current:&BoundBootRecord,
        manifest:&[u8],release_raw:&[u8],transaction_raw:&[u8],
        start_bytes:u64,failure_unit:u64)->Result<Self,PublishError> {
        let journal=Journal::pick_native(copies).map_err(|_|PublishError::Journal)?;
        if current.decision().decision!=Decision::Armado || journal.estado!=super::TxnState::Probando
            || !matches!(reconcile(&EstadoEsp::Registro(current.decision().clone()),
                &EstadoJournal::Diario(journal.clone())),Recuperacion::PublicarProbando(_)) {
            return Err(PublishError::Decision);
        }
        let metadata=Self::evidence(current,&journal,manifest,release_raw,transaction_raw)?;
        Self::finish(before,current,&journal,metadata,Decision::Probando,start_bytes,failure_unit)
    }

    /// Publish Confirmado only after userspace health has independently
    /// advanced the durable journal to Confirmado.
    pub fn prepare_confirm(before:&[u8],copies:[Option<&[u8]>;2],current:&BoundBootRecord,
        manifest:&[u8],release_raw:&[u8],transaction_raw:&[u8],
        start_bytes:u64,failure_unit:u64)->Result<Self,PublishError> {
        let journal=Journal::pick_native(copies).map_err(|_|PublishError::Journal)?;
        if current.decision().decision!=Decision::Probando || journal.estado!=super::TxnState::Confirmado
            || !matches!(reconcile(&EstadoEsp::Registro(current.decision().clone()),
                &EstadoJournal::Diario(journal.clone())),Recuperacion::CompletarConfirmacion(_)) {
            return Err(PublishError::Decision);
        }
        let metadata=Self::evidence(current,&journal,manifest,release_raw,transaction_raw)?;
        Self::finish(before,current,&journal,metadata,Decision::Confirmado,start_bytes,failure_unit)
    }

    /// Request rollback from Armado, Probando or Confirmado. The currently
    /// active pair must still match its own metadata before the request is
    /// durably published; no root file is changed by this method.
    pub fn prepare_revert_request(before:&[u8],copies:[Option<&[u8]>;2],current:&BoundBootRecord,
        manifest:&[u8],release_raw:&[u8],transaction_raw:&[u8],active_release:&[u8],
        active_kernel:&super::journal::Contenido,
        read:impl FnMut(&str,u64)->Result<Option<super::native_apply::FileImage>,()>,
        start_bytes:u64,failure_unit:u64)->Result<Self,PublishError> {
        let journal=Journal::pick_native(copies).map_err(|_|PublishError::Journal)?;
        if !matches!(current.decision().decision,Decision::Armado|Decision::Probando|Decision::Confirmado)
            || journal.estado!=match current.decision().decision {
                Decision::Armado=>super::TxnState::Armado,
                Decision::Probando=>super::TxnState::Probando,
                Decision::Confirmado=>super::TxnState::Confirmado,
                _=>return Err(PublishError::Decision),
            } {
            return Err(PublishError::Decision);
        }
        let metadata=Self::evidence(current,&journal,manifest,release_raw,transaction_raw)?;
        verify_pair_with_metadata(current.decision(),&journal,active_release,
            active_kernel,&metadata,read)?;
        let mut plan=Self::finish(before,current,&journal,metadata,Decision::Revertir,start_bytes,failure_unit)?;
        plan.verify_record=current.decision().clone();
        Ok(plan)
    }

    /// Complete rollback publication after every old file and its metadata
    /// has been restored and the journal is durably Revertido.
    pub fn prepare_revert_complete(before:&[u8],copies:[Option<&[u8]>;2],current:&BoundBootRecord,
        manifest:&[u8],release_raw:&[u8],transaction_raw:&[u8],
        active_release:&[u8],active_kernel:&super::journal::Contenido,
        read:impl FnMut(&str,u64)->Result<Option<super::native_apply::FileImage>,()>,
        start_bytes:u64,failure_unit:u64)->Result<Self,PublishError> {
        let journal=Journal::pick_native(copies).map_err(|_|PublishError::Journal)?;
        if current.decision().decision!=Decision::Revertir || journal.estado!=super::TxnState::Revertido
            || !matches!(reconcile(&EstadoEsp::Registro(current.decision().clone()),
                &EstadoJournal::Diario(journal.clone())),Recuperacion::CompletarReversion(_)) {
            return Err(PublishError::Decision);
        }
        let metadata=Self::evidence(current,&journal,manifest,release_raw,transaction_raw)?;
        let mut next=current.decision().clone();
        next.decision=Decision::Revertido;
        next.seq=next.seq.checked_add(1).filter(|n|*n<u64::MAX).ok_or(PublishError::Sequence)?;
        verify_pair_with_metadata(&next,&journal,active_release,active_kernel,&metadata,read)?;
        Self::finish(before,current,&journal,metadata,Decision::Revertido,start_bytes,failure_unit)
    }

    /// Trial/confirmation certification is intentionally separate from
    /// preparation so the caller can verify the actual mounted root under
    /// the same exclusive session immediately before EFI publication.
    pub fn certify_pair(self,active_release:&[u8],active_kernel:&super::journal::Contenido,
        read:impl FnMut(&str,u64)->Result<Option<super::native_apply::FileImage>,()>)
        ->Result<BoundCertifiedPublication,PublishError> {
        // Arming certifies the untouched root of the closed predecessor: it is
        // the state *before* this journal, even if that one was Confirmado.
        let forward=self.next.decision().decision!=Decision::Armado && is_forward(&self.verify_record);
        verify_pair_in_direction(&self.verify_record,&self.journal,active_release,
            active_kernel,&self.metadata,forward,read)?;
        Ok(BoundCertifiedPublication(self))
    }

    pub fn slot_index(&self)->usize {self.publication.offset()/NATIVE_SLOT_SIZE}
}

/// A2 trial observation. This proves that the currently running kernel,
/// release bytes and every managed file image match the bound inventory;
/// it is not itself a health signal. PID 1 may advance the journal only
/// after its shell-readiness policy has succeeded.
pub fn observe_bound_trial(record:&BoundBootRecord,journal:&Journal,manifest:&[u8],
    release_raw:&[u8],transaction_raw:&[u8],active_release:&[u8],
    active_kernel:&super::journal::Contenido,
    read:impl FnMut(&str,u64)->Result<Option<super::native_apply::FileImage>,()>)
    ->Result<(),PublishError> {
    if record.decision().decision!=Decision::Probando || journal.estado!=super::TxnState::Probando
        || record.decision().punto!=Some(record.decision().id) {
        return Err(PublishError::Decision);
    }
    let metadata=BoundPublication::evidence(record,journal,manifest,release_raw,transaction_raw)?;
    verify_pair_with_metadata(record.decision(),journal,active_release,active_kernel,&metadata,read)
}

/// Observe an already-published trial without creating any publication
/// authority. This verifies consistency, NOT successful userspace boot.
pub fn observe_trial(record:&BootRecord,journal:&Journal,release:&[u8],
    active_kernel:&super::journal::Contenido,read:impl FnMut(&str,u64)->Result<Option<super::journal::Contenido>,()>)
    ->Result<(),PublishError>
{
    journal.validate_native().map_err(|_|PublishError::Journal)?;
    if record.decision!=Decision::Probando || journal.estado!=super::TxnState::Probando
        || record.id!=journal.id || record.dir!=journal.id.dir()
        || record.punto!=Some(record.id) || record.version_nueva!=journal.version_nueva
        || record.version_anterior!=journal.version_anterior
        || record.seq.checked_add(2).is_none_or(|n|n==u64::MAX)
        || !record.permite_version(&record.version_anterior) {
        return Err(PublishError::Decision);
    }
    verify_pair(record,journal,release,active_kernel,is_forward(record),read)
}

pub fn observe_trial_with_metadata(record:&BootRecord,journal:&Journal,release:&[u8],
    active_kernel:&super::journal::Contenido,metadata:&super::metadata::NativeMetadata,
    mut read:impl FnMut(&str,u64)->Result<Option<super::native_apply::FileImage>,()>)
    ->Result<(),PublishError> {
    metadata.validate(journal).map_err(|_|PublishError::Journal)?;
    observe_trial(record,journal,release,active_kernel,|path,max|
        checked_metadata_read(metadata,true,path,max,&mut read))
}

fn checked_metadata_read(metadata:&super::metadata::NativeMetadata,forward:bool,
    path:&str,max:u64,read:&mut impl FnMut(&str,u64)->Result<Option<super::native_apply::FileImage>,()>)
    ->Result<Option<super::journal::Contenido>,()> {
    let want=if forward {metadata.after(path)} else {metadata.before(path)};
    match (read(path,max)?,want) {
        (None,None)=>Ok(None),
        (Some(image),Some(m)) if image.metadata==*m && image.content.size<=max=>Ok(Some(image.content)),
        _=>Err(()),
    }
}

/// Whether a decision about this same journal expects its new generation.
fn is_forward(record:&BootRecord)->bool {
    matches!(record.decision,Decision::Confirmado|Decision::Probando)
}

fn verify_pair_with_metadata(record:&BootRecord,journal:&Journal,release:&[u8],
    active_kernel:&super::journal::Contenido,metadata:&super::metadata::NativeMetadata,
    read:impl FnMut(&str,u64)->Result<Option<super::native_apply::FileImage>,()>)
    ->Result<(),PublishError> {
    verify_pair_in_direction(record,journal,release,active_kernel,metadata,is_forward(record),read)
}

fn verify_pair_in_direction(record:&BootRecord,journal:&Journal,release:&[u8],
    active_kernel:&super::journal::Contenido,metadata:&super::metadata::NativeMetadata,forward:bool,
    mut read:impl FnMut(&str,u64)->Result<Option<super::native_apply::FileImage>,()>)
    ->Result<(),PublishError> {
    metadata.validate(journal).map_err(|_|PublishError::Journal)?;
    verify_pair(record,journal,release,active_kernel,forward,|path,max|
        checked_metadata_read(metadata,forward,path,max,&mut read))?;
    verify_release_kernel_identity(release,active_kernel,forward)
}

/// A2's new release identity must describe the exact measured kernel.
/// Rollback may restore a pre-A2 A1 identity that predates the kernel field;
/// the kernel pair and durable journal still bind that predecessor to the
/// measured retained kernel. If a legacy identity contains the field, it
/// must match just as strictly as a new release.
fn verify_release_kernel_identity(release:&[u8],active_kernel:&super::journal::Contenido,
    require_binding:bool)->Result<(),PublishError> {
    let text=core::str::from_utf8(release).map_err(|_|PublishError::ActiveRoot)?;
    let mut fields=text.lines().filter_map(|line|line.strip_prefix("kernel="));
    let kernel=fields.next();
    if fields.next().is_some() {return Err(PublishError::ActiveRoot);}
    match kernel {
        Some(value) if !value.is_empty() && value==active_kernel.hash=>Ok(()),
        None if !require_binding=>Ok(()),
        _=>Err(PublishError::ActiveRoot),
    }
}

fn verify_pair(record:&BootRecord,journal:&Journal,release:&[u8],
    active_kernel:&super::journal::Contenido,forward:bool,
    mut read:impl FnMut(&str,u64)->Result<Option<super::journal::Contenido>,()>)
    ->Result<(),PublishError>
{
        use super::journal::Accion;
        // Certify the prospective new release without relaxing the shared
        // normal-boot guard for pending records.
        let mut effective=record.clone();
        if effective.decision==Decision::Probando {effective.decision=Decision::Confirmado;}
        crate::boot_guard::native_root_release(Some(&effective), release)
            .map_err(|_| PublishError::ActiveRoot)?;
        let expected = if forward { &journal.kernel_nuevo } else { &journal.kernel_anterior };
        if expected.as_ref() != Some(active_kernel) || active_kernel.size == 0
            || crate::hash::decode_hex_sha256(&active_kernel.hash).is_none() {
            return Err(PublishError::ActiveKernel);
        }
        for entry in &journal.entradas {
            let content = if forward { &entry.nuevo } else { &entry.respaldo };
            let absent = if forward { entry.accion == Accion::Borrar } else { entry.accion == Accion::Crear };
            if absent {
                if read(&entry.path, 0).map_err(|_| PublishError::ActiveRoot)?.is_some() {
                    return Err(PublishError::ActiveRoot);
                }
            } else {
                let c = content.as_ref().ok_or(PublishError::ActiveRoot)?;
                let actual = read(&entry.path, c.size).map_err(|_| PublishError::ActiveRoot)?
                    .ok_or(PublishError::ActiveRoot)?;
                if actual != *c {
                    return Err(PublishError::ActiveRoot);
                }
            }
        }
        Ok(())
}

/// Test selector shared by the kernel and host fixture. These strings
/// are not authentication or a production device accreditation.
pub mod guest_fixture {
    use crate::txn::TxnId;
    use alloc::string::String;
    pub const SERIAL: &str = "soso-ota-test-only";
    pub const ROOT_MARKER: &str = "var/lib/soso-v12-ota-guest";
    pub fn marker(guid:&str,id:TxnId)->String {
        alloc::format!("SOSO-OTA-QEMU-ONLY\nesp={guid}\nid={}\n",id.to_hex())
    }
    pub fn controller_matches(vendor:u16,device:u16,identify:&[u8;4096])->bool {
        let field=|bytes:&[u8],expected:&str| {
            core::str::from_utf8(bytes).is_ok_and(|s|
                s.trim_end_matches(|c|c==' ' || c=='\0')==expected)
        };
        vendor==0x1b36 && device==0x0010
            && field(&identify[4..24],SERIAL)
            && field(&identify[24..64],"QEMU NVMe Ctrl")
    }
    #[cfg(test)]
    #[test]
    fn selector_requires_exact_controller_and_full_transaction() {
        let mut identify=[0u8;4096];
        identify[4..4+SERIAL.len()].copy_from_slice(SERIAL.as_bytes());
        identify[24..38].copy_from_slice(b"QEMU NVMe Ctrl");
        assert!(controller_matches(0x1b36,0x0010,&identify));
        assert!(!controller_matches(0x8086,0x0010,&identify));
        assert!(!controller_matches(0x1b36,0x0011,&identify));
        identify[4]^=1;
        assert!(!controller_matches(0x1b36,0x0010,&identify));
        let id=TxnId::from_manifest(b"fixture");
        let mut other=id; other.0[31]^=1;
        assert_eq!(id.dir(),other.dir());
        assert_ne!(marker("esp",id),marker("esp",other));
        assert_ne!(marker("esp",id),marker("foreign",id));
    }
}

/// Format-4 publication capability. It cannot be constructed without
/// the bound inventory, release manifest and active root evidence.
pub struct BoundCertifiedPublication(BoundPublication);
impl BoundCertifiedPublication {
    pub fn prospective_record(&self)->&BoundBootRecord {&self.0.next}
    pub fn current_record(&self)->&BootRecord {&self.0.verify_record}
    pub fn journal(&self)->&Journal {&self.0.journal}
    pub fn metadata(&self)->&super::metadata::NativeMetadata {&self.0.metadata}
    pub fn slot_index(&self)->usize {self.0.slot_index()}
}

#[derive(Default)]
pub struct BoundSession { uncertain:bool }
impl BoundSession {
    pub fn uncertain(&self)->bool {self.uncertain}
    pub fn publish(&mut self,plan:&BoundCertifiedPublication,io:&mut impl DecisionIo)
        ->Result<(),PublishError> {
        if self.uncertain {return Err(PublishError::Uncertain);}
        let plan=&plan.0;
        let before=io.read_image().map_err(|_|PublishError::Read)?;
        if before!=plan.before {return Err(PublishError::Changed);}
        let slot:&[u8;NATIVE_SLOT_SIZE]=plan.publication.slot().try_into()
            .map_err(|_|PublishError::Geometry)?;
        self.uncertain=true;
        let result=(||{
            io.write_slot(plan.publication.offset()/NATIVE_SLOT_SIZE,slot)
                .map_err(|_|PublishError::Write)?;
            io.flush().map_err(|_|PublishError::Flush)?;
            let after=io.read_image().map_err(|_|PublishError::Read)?;
            plan.publication.verify(&after).map_err(|_|PublishError::Verify)
        })();
        if result.is_err(){io.fence_uncertain();}else{self.uncertain=false;}
        result
    }
}

/// A plan without active pair evidence cannot reach the I/O session.
pub struct CertifiedPublication(TerminalPublication);
impl CertifiedPublication {
    /// Bind the restricted backend to the exact prospective physical slot.
    pub fn prospective_record(&self) -> &BootRecord { &self.0.next }
    pub fn slot_index(&self) -> usize { self.0.publication.offset()/NATIVE_SLOT_SIZE }
}

/// Only a whole decision image can be read, and only one fixed 4 KiB
/// physical slot can be written. Implementations must not expose arbitrary
/// LBA I/O, and must enforce their own exclusive ownership of the file.
pub trait DecisionIo {
    fn read_image(&mut self) -> Result<Vec<u8>, ()>;
    fn write_slot(&mut self, index: usize, bytes: &[u8; NATIVE_SLOT_SIZE]) -> Result<(), ()>;
    fn flush(&mut self) -> Result<(), ()>;
    /// Fence the underlying device, not only this Session, after any uncertain I/O.
    fn fence_uncertain(&mut self);
}

/// Must live for the complete exclusive writer session, never reset after
/// an uncertain write. A fresh boot must reconcile the durable image.
#[derive(Default)]
pub struct Session { uncertain: bool }
impl Session {
    pub fn uncertain(&self) -> bool { self.uncertain }
    pub fn publish(&mut self, plan: &CertifiedPublication, io: &mut impl DecisionIo) -> Result<(), PublishError> {
        if self.uncertain { return Err(PublishError::Uncertain); }
        let plan = &plan.0;
        let before = io.read_image().map_err(|_| PublishError::Read)?;
        if before != plan.before { return Err(PublishError::Changed); }
        let slot: &[u8; NATIVE_SLOT_SIZE] = plan.publication.slot().try_into().map_err(|_| PublishError::Geometry)?;
        let index = plan.publication.offset()/NATIVE_SLOT_SIZE;
        // Errors may mean that the medium changed despite the error.
        self.uncertain = true;
        let result = (|| {
            io.write_slot(index, slot).map_err(|_| PublishError::Write)?;
            io.flush().map_err(|_| PublishError::Flush)?;
            let after = io.read_image().map_err(|_| PublishError::Read)?;
            plan.publication.verify(&after).map_err(|_| PublishError::Verify)
        })();
        if result.is_err() { io.fence_uncertain(); }
        else { self.uncertain = false; }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::txn::{TxnId, TxnState, journal::{Contenido,Progreso}};
    struct Disk { image: Vec<u8>, writes: usize, fail: u8, fenced: bool }
    impl DecisionIo for Disk {
        fn read_image(&mut self) -> Result<Vec<u8>, ()> {
            if self.fail == 4 && self.writes != 0 { return Err(()); }
            Ok(self.image.clone())
        }
        fn write_slot(&mut self,index:usize,bytes:&[u8;NATIVE_SLOT_SIZE])->Result<(),()> {
            if self.fenced { return Err(()); }
            self.writes += 1;
            let at=index*NATIVE_SLOT_SIZE;
            self.image[at..at+NATIVE_SLOT_SIZE].copy_from_slice(bytes);
            if self.fail==1 { return Err(()); }
            if self.fail==3 { self.image[0]^=1; }
            Ok(())
        }
        fn flush(&mut self)->Result<(),()> { if self.fail==2 {Err(())} else {Ok(())} }
        fn fence_uncertain(&mut self) { self.fenced = true; }
    }
    fn fixture()->(Disk,Journal) {
        let id=TxnId::from_manifest(b"terminal publication");
        let rec=BootRecord::nuevo(Decision::Probando,id,"1.1.0","1.0.0",1);
        let mut image=alloc::vec![0;BootLayout::Native.size()];
        image[NATIVE_SLOT_SIZE..2*NATIVE_SLOT_SIZE].copy_from_slice(&rec.format_layout(BootLayout::Native).unwrap());
        let mut journal=Journal::nuevo(id,"1.1.0","1.0.0");
        journal.estado=TxnState::Confirmado;
        journal.seq=5;
        journal.kernel_nuevo=Some(Contenido{size:1,hash:"a".repeat(64)});
        (Disk{image,writes:0,fail:0,fenced:false},journal)
    }
    struct A2Fixture {
        image:Vec<u8>, record:BoundBootRecord, journal:Journal,
        manifest:Vec<u8>, release_raw:Vec<u8>, transaction_raw:Vec<u8>,
        metadata:super::super::metadata::NativeMetadata,
        old_kernel:Contenido, new_kernel:Contenido,
        old_release:Vec<u8>, new_release:Vec<u8>,
        old_file:super::super::native_apply::FileImage,
        new_file:super::super::native_apply::FileImage,
    }
    fn a2_fixture()->A2Fixture {
        use alloc::collections::BTreeMap;
        use super::super::{metadata::{FileMetadata,NativeMetadata,release::ReleaseMetadata},
            journal::{Accion,Entrada,Progreso}};
        let old_kernel=Contenido{size:10,hash:crate::hex_sha256(b"old-kernel")};
        let new_kernel=Contenido{size:10,hash:crate::hex_sha256(b"new-kernel")};
        let old_release=alloc::format!("version=1.0.0\nkernel={}\n",old_kernel.hash).into_bytes();
        let new_release=alloc::format!("version=1.1.0\nkernel={}\n",new_kernel.hash).into_bytes();
        let kernel_hash=new_kernel.hash.clone();
        let file_hash=crate::hex_sha256(b"new");
        let manifest=format!("SOSOREL v1\nversion=1.1.0\nbuild=a2-test\nfecha=2026-12-20\nkernel {kernel_hash} 10\npack {file_hash} 3\nf {file_hash} 0 3 bin/app\n").into_bytes();
        let id=TxnId::from_manifest(&manifest);
        let mut journal=Journal::nuevo(id,"1.1.0","1.0.0");
        journal.estado=TxnState::Probando;journal.seq=5;
        journal.kernel_anterior=Some(old_kernel.clone());
        journal.kernel_nuevo=Some(new_kernel.clone());
        let old_meta=FileMetadata{uid:0,gid:0,mode:0o644,mtime:10};
        let new_meta=FileMetadata{uid:0,gid:0,mode:0o755,mtime:20};
        journal.entradas=alloc::vec![
            Entrada{accion:Accion::Reemplazar,progreso:Progreso::Aplicado,
                path:"bin/app".into(),respaldo:Some(Contenido{size:3,hash:crate::hex_sha256(b"old")}),
                nuevo:Some(Contenido{size:3,hash:file_hash.clone()})},
            Entrada{accion:Accion::Reemplazar,progreso:Progreso::Aplicado,
                path:"etc/soso-release".into(),respaldo:Some(Contenido{size:old_release.len() as u64,
                    hash:crate::hex_sha256(&old_release)}),
                nuevo:Some(Contenido{size:new_release.len() as u64,hash:crate::hex_sha256(&new_release)})},
        ];
        let release_new_meta=FileMetadata{uid:0,gid:0,mode:0o644,mtime:20};
        let before=BTreeMap::from([("bin/app".into(),old_meta),("etc/soso-release".into(),old_meta)]);
        let after=BTreeMap::from([("bin/app".into(),new_meta),("etc/soso-release".into(),release_new_meta)]);
        let metadata=NativeMetadata::new(&journal,before,after.clone()).unwrap();
        let transaction_raw=metadata.format(&journal).unwrap();
        let release=ReleaseMetadata::new(&manifest,after).unwrap();
        let release_raw=release.format(&manifest).unwrap();
        let mut old=BootRecord::nuevo(Decision::Idle,id,"1.1.0","1.0.0",1);
        old.elevar_suelo("1.0.0").unwrap();
        let mut armed=BootRecord::nuevo(Decision::Armado,id,"1.1.0","1.0.0",2).con_punto(id);
        armed.elevar_suelo("1.0.0").unwrap();
        let record=BoundBootRecord::new(armed,crate::sha256(&release_raw),
            crate::sha256(&transaction_raw)).unwrap();
        let mut image=alloc::vec![0;BootLayout::Native.size()];
        let at=old.ranura()*NATIVE_SLOT_SIZE;
        image[at..at+NATIVE_SLOT_SIZE].copy_from_slice(&old.format_layout(BootLayout::Native).unwrap());
        let at=record.decision().ranura()*NATIVE_SLOT_SIZE;
        image[at..at+NATIVE_SLOT_SIZE].copy_from_slice(&record.format().unwrap());
        A2Fixture{image,record,journal,manifest,release_raw,transaction_raw,metadata,
            old_kernel,new_kernel,old_release,new_release,
            old_file:super::super::native_apply::FileImage{content:Contenido::de(b"old"),metadata:old_meta},
            new_file:super::super::native_apply::FileImage{content:Contenido::de(b"new"),metadata:new_meta}}
    }
    fn a2_read<'a>(f:&'a A2Fixture,forward:bool,path:&str,_max:u64)
        ->Result<Option<super::super::native_apply::FileImage>,()> {
        if path=="bin/app" {return Ok(Some(if forward {f.new_file.clone()} else {f.old_file.clone()}));}
        if path=="etc/soso-release" {
            return Ok(Some(super::super::native_apply::FileImage{
                content:Contenido::de(if forward {&f.new_release} else {&f.old_release}),
                metadata:if forward {
                    super::super::metadata::FileMetadata{uid:0,gid:0,mode:0o644,mtime:20}
                } else {f.old_file.metadata},
            }));
        }
        Err(())
    }

    #[test]
    fn a2_trial_observation_requires_exact_root_metadata_and_kernel_identity() {
        let f=a2_fixture();
        let mut decision=f.record.decision().clone();
        decision.seq+=1;
        decision.decision=Decision::Probando;
        let bound=BoundBootRecord::new(decision,f.record.release_metadata_digest(),
            f.record.transaction_metadata_digest()).unwrap();
        assert!(observe_bound_trial(&bound,&f.journal,&f.manifest,&f.release_raw,
            &f.transaction_raw,&f.new_release,&f.new_kernel,
            |p,m|a2_read(&f,true,p,m)).is_ok());
        let wrong=|path:&str,max:u64| {
            if path=="bin/app" {
                Ok(Some(super::super::native_apply::FileImage{
                    content:Contenido::de(b"new"),metadata:f.old_file.metadata,
                }))
            } else {a2_read(&f,true,path,max)}
        };
        assert_eq!(observe_bound_trial(&bound,&f.journal,&f.manifest,&f.release_raw,
            &f.transaction_raw,&f.new_release,&f.new_kernel,wrong),Err(PublishError::ActiveRoot));
        assert_eq!(observe_bound_trial(&bound,&f.journal,&f.manifest,&f.release_raw,
            &f.transaction_raw,b"version=1.0.0\n",&f.new_kernel,
            |p,m|a2_read(&f,true,p,m)),Err(PublishError::ActiveRoot));
        let mismatched=alloc::format!("version=1.1.0\nkernel={}\n",f.old_kernel.hash);
        assert_eq!(observe_bound_trial(&bound,&f.journal,&f.manifest,&f.release_raw,
            &f.transaction_raw,mismatched.as_bytes(),&f.new_kernel,
            |p,m|a2_read(&f,true,p,m)),Err(PublishError::ActiveRoot));
        assert_eq!(observe_bound_trial(&bound,&f.journal,&f.manifest,&f.release_raw,
            &f.transaction_raw,b"version=1.1.0\n",&f.new_kernel,
            |p,m|a2_read(&f,true,p,m)),Err(PublishError::ActiveRoot));
    }

    #[test]
    fn prepared_arm_requires_exact_approved_decision_and_preserves_legacy_gate(){
        let f=a2_fixture();
        let mut j=f.journal.clone();
        j.estado=TxnState::Preparado;j.seq=3;
        for e in &mut j.entradas{e.progreso=Progreso::Respaldado;}
        let metadata=f.metadata.format(&j).unwrap();
        let publisher=crate::sha256(&f.release_raw);
        let blank=alloc::vec![0;BootLayout::Native.size()];
        let mut arm=BootRecord::nuevo(Decision::Armado,j.id,&j.version_nueva,&j.version_anterior,1)
            .con_punto(j.id);
        arm.elevar_suelo(&j.version_anterior).unwrap();
        let expected=BoundBootRecord::new(arm,publisher,crate::sha256(&metadata)).unwrap();
        let approval=crate::sha256(&expected.format().unwrap());
        let raw=j.format();
        let copies=[None,Some(raw.as_slice())];
        assert!(BoundPublication::prepare_arm(&blank,copies,&f.manifest,&f.release_raw,publisher,
            &metadata,4096,4096).is_err());
        let prepare=|image:&[u8],approved|BoundPublication::prepare_arm_from_prepared(image,copies,
            &f.manifest,&f.release_raw,publisher,&metadata,4096,4096,approved);
        assert!(prepare(&blank,[0;32]).is_err());
        assert!(prepare(&blank,[99;32]).is_err());
        let plan=prepare(&blank,approval).unwrap();
        assert_eq!(plan.prospective_record(),&expected);
        assert_eq!(plan.journal(),&j);
        assert!(prepare(&blank,approval).unwrap().certify_pair(&f.new_release,&f.old_kernel,
            |p,m|a2_read(&f,false,p,m)).is_err());
        let plan=plan.certify_pair(&f.old_release,&f.old_kernel,|p,m|a2_read(&f,false,p,m)).unwrap();
        let mut disk=Disk{image:blank,writes:0,fail:0,fenced:false};
        BoundSession::default().publish(&plan,&mut disk).unwrap();
        assert_eq!(BoundBootRecord::pick(&disk.image).unwrap(),expected);
        assert!(prepare(&disk.image,approval).is_err());
    }

    #[test]
    fn first_a2_arm_preserves_legacy_decision_and_certifies_the_old_root() {
        use alloc::collections::BTreeMap;
        use super::super::{bootrec::BootRecord,metadata::{NativeMetadata,FileMetadata},
            journal::Progreso};
        let f=a2_fixture();
        let mut journal=f.journal.clone();
        journal.estado=TxnState::Armado;
        journal.seq=3;
        for entry in &mut journal.entradas {entry.progreso=Progreso::Respaldado;}
        let before=BTreeMap::from([
            ("bin/app".into(),*f.metadata.before("bin/app").unwrap()),
            ("etc/soso-release".into(),*f.metadata.before("etc/soso-release").unwrap()),
        ]);
        let after=BTreeMap::from([
            ("bin/app".into(),*f.metadata.after("bin/app").unwrap()),
            ("etc/soso-release".into(),*f.metadata.after("etc/soso-release").unwrap()),
        ]);
        let metadata=NativeMetadata::new(&journal,before,after).unwrap();
        let transaction=metadata.format(&journal).unwrap();
        let old_id=TxnId::from_manifest(b"previous stable release");
        let mut old=BootRecord::nuevo(Decision::Idle,old_id,"1.0.0","1.0.0",1);
        old.elevar_suelo("1.0.0").unwrap();
        let mut image=alloc::vec![0;BootLayout::Native.size()];
        let at=old.ranura()*NATIVE_SLOT_SIZE;
        image[at..at+NATIVE_SLOT_SIZE].copy_from_slice(&old.format_layout(BootLayout::Native).unwrap());
        let raw=journal.format();
        let plan=BoundPublication::prepare_arm(&image,[None,Some(raw.as_slice())],
            &f.manifest,&f.release_raw,crate::sha256(&f.release_raw),&transaction,4096,4096)
            .unwrap().certify_pair(&f.old_release,&f.old_kernel,
                |p,m|a2_read(&f,false,p,m)).unwrap();
        let mut disk=Disk{image,writes:0,fail:0,fenced:false};
        BoundSession::default().publish(&plan,&mut disk).unwrap();
        let armed=BoundBootRecord::pick(&disk.image).unwrap();
        assert_eq!(armed.decision().decision,Decision::Armado);
        assert_eq!(armed.decision().seq,2);
        assert_eq!(armed.decision().version_anterior,"1.0.0");
        assert_eq!(BootRecord::pick_layout(BootLayout::Native,&disk.image),Err(
            super::super::bootrec::BootRecError::Registro(crate::RecordError::FormatoDesconocido(4))));

        // A freshly installed disk has never published a decision.
        let blank=alloc::vec![0;BootLayout::Native.size()];
        let arm=||BoundPublication::prepare_arm(&blank,[None,Some(raw.as_slice())],
            &f.manifest,&f.release_raw,crate::sha256(&f.release_raw),&transaction,4096,4096).unwrap();
        let plan=arm().certify_pair(&f.old_release,&f.old_kernel,|p,m|a2_read(&f,false,p,m)).unwrap();
        let mut disk=Disk{image:blank.clone(),writes:0,fail:0,fenced:false};
        BoundSession::default().publish(&plan,&mut disk).unwrap();
        let armed=BoundBootRecord::pick(&disk.image).unwrap();
        assert_eq!((armed.decision().decision,armed.decision().seq),(Decision::Armado,1));
        assert_eq!(armed.decision().version_minima.as_deref(),Some("1.0.0"));
        // The blank file proves nothing about the root: it must still match.
        assert!(arm().certify_pair(&f.new_release,&f.old_kernel,|p,m|a2_read(&f,false,p,m)).is_err());

        // A second update: the predecessor is a closed A2 operation that left
        // this root running, by confirming it or by rolling back to it.
        for (pending,decision,new,old) in [(Decision::Probando,Decision::Confirmado,"1.0.0","0.9.0"),
            (Decision::Revertir,Decision::Revertido,"1.0.5","1.0.0")] {
            let mut image=alloc::vec![0;BootLayout::Native.size()];
            for (decision,seq) in [(pending,8),(decision,9)] {
                let mut record=BootRecord::nuevo(decision,old_id,new,old,seq).con_punto(old_id);
                record.elevar_suelo("0.9.0").unwrap();
                let record=BoundBootRecord::new(record,[3;32],[4;32]).unwrap();
                let at=record.decision().ranura()*NATIVE_SLOT_SIZE;
                image[at..at+NATIVE_SLOT_SIZE].copy_from_slice(&record.format().unwrap());
            }
            let arm=||BoundPublication::prepare_arm(&image,[None,Some(raw.as_slice())],
                &f.manifest,&f.release_raw,crate::sha256(&f.release_raw),&transaction,4096,4096).unwrap();
            assert!(arm().certify_pair(&f.old_release,&f.new_kernel,|p,m|a2_read(&f,false,p,m)).is_err());
            assert!(arm().certify_pair(&f.old_release,&f.old_kernel,|p,m|a2_read(&f,true,p,m)).is_err());
            let plan=arm().certify_pair(&f.old_release,&f.old_kernel,|p,m|a2_read(&f,false,p,m)).unwrap();
            let mut disk=Disk{image:image.clone(),writes:0,fail:0,fenced:false};
            BoundSession::default().publish(&plan,&mut disk).unwrap();
            let armed=BoundBootRecord::pick(&disk.image).unwrap();
            assert_eq!((armed.decision().decision,armed.decision().seq,armed.decision().id),
                (Decision::Armado,10,journal.id));
        }
    }

    #[test]
    fn bound_ota_publishes_trial_confirmation_and_rollback_as_separate_durable_steps() {
        let f=a2_fixture();
        let jraw=f.journal.format();
        let copies=[None,Some(jraw.as_slice())];
        let plan=BoundPublication::prepare_trial(&f.image,copies,&f.record,&f.manifest,
            &f.release_raw,&f.transaction_raw,4096,4096).unwrap()
            .certify_pair(&f.new_release,&f.new_kernel,|p,m|a2_read(&f,true,p,m)).unwrap();
        let mut disk=Disk{image:f.image.clone(),writes:0,fail:0,fenced:false};
        let mut session=BoundSession::default();
        session.publish(&plan,&mut disk).unwrap();
        let trial=BoundBootRecord::pick(&disk.image).unwrap();
        assert_eq!(trial.decision().decision,Decision::Probando);

        let mut confirmed_j=f.journal.clone();
        confirmed_j.estado=TxnState::Confirmado;confirmed_j.seq+=1;
        let confirmed_raw=confirmed_j.format();
        let confirm_copies=[Some(confirmed_raw.as_slice()),Some(jraw.as_slice())];
        let confirm=BoundPublication::prepare_confirm(&disk.image,confirm_copies,&trial,
            &f.manifest,&f.release_raw,&f.transaction_raw,4096,4096).unwrap()
            .certify_pair(&f.new_release,&f.new_kernel,|p,m|a2_read(&f,true,p,m)).unwrap();
        session.publish(&confirm,&mut disk).unwrap();
        let stable=BoundBootRecord::pick(&disk.image).unwrap();
        assert_eq!(stable.decision().decision,Decision::Confirmado);

        let request=BoundPublication::prepare_revert_request(&disk.image,confirm_copies,&stable,
            &f.manifest,&f.release_raw,&f.transaction_raw,&f.new_release,&f.new_kernel,
            |p,m|a2_read(&f,true,p,m),4096,4096).unwrap()
            .certify_pair(&f.new_release,&f.new_kernel,|p,m|a2_read(&f,true,p,m)).unwrap();
        session.publish(&request,&mut disk).unwrap();
        let reverting=BoundBootRecord::pick(&disk.image).unwrap();
        assert_eq!(reverting.decision().decision,Decision::Revertir);

        let mut reverting_j=confirmed_j.clone();
        reverting_j.estado=TxnState::Revirtiendo;reverting_j.seq+=1;
        let mut restored_one=reverting_j.clone();
        restored_one.seq+=1;restored_one.entradas[0].progreso=Progreso::Restaurado;
        let mut restored_two=restored_one.clone();
        restored_two.seq+=1;restored_two.entradas[1].progreso=Progreso::Restaurado;
        let mut reverted=restored_two.clone();
        reverted.seq+=1;reverted.estado=TxnState::Revertido;
        let raw_reverting=reverting_j.format();
        let raw_one=restored_one.format();
        let raw_two=restored_two.format();
        let raw_reverted=reverted.format();
        let rollback_copies=[Some(raw_reverted.as_slice()),Some(raw_two.as_slice())];
        assert!(Journal::pick_native(rollback_copies).is_ok());
        let finish=BoundPublication::prepare_revert_complete(&disk.image,rollback_copies,&reverting,
            &f.manifest,&f.release_raw,&f.transaction_raw,&f.old_release,&f.old_kernel,
            |p,m|a2_read(&f,false,p,m),4096,4096).unwrap()
            .certify_pair(&f.old_release,&f.old_kernel,|p,m|a2_read(&f,false,p,m)).unwrap();
        session.publish(&finish,&mut disk).unwrap();
        assert_eq!(BoundBootRecord::pick(&disk.image).unwrap().decision().decision,Decision::Revertido);
        assert_eq!(disk.writes,4);
    }

    #[test]
    fn bound_publication_fences_every_uncertain_efi_write_boundary() {
        let f=a2_fixture();
        let raw=f.journal.format();
        let plan=BoundPublication::prepare_trial(&f.image,[None,Some(&raw)],&f.record,
            &f.manifest,&f.release_raw,&f.transaction_raw,4096,4096).unwrap()
            .certify_pair(&f.new_release,&f.new_kernel,|p,m|a2_read(&f,true,p,m)).unwrap();
        for fail in [1,2,3,4] {
            let mut disk=Disk{image:f.image.clone(),writes:0,fail,fenced:false};
            let mut session=BoundSession::default();
            assert!(session.publish(&plan,&mut disk).is_err());
            assert!(disk.fenced);
            assert!(session.uncertain());
        }
    }

    #[test]
    fn only_terminal_evidence_and_native_alignment_authorize_plan() {
        let (mut disk,mut j)=fixture();
        assert!(TerminalPublication::prepare(&disk.image,&j,512,512).is_err());
        assert!(TerminalPublication::prepare(&disk.image,&j,4096,8192).is_err());
        j.estado=TxnState::Probando;
        assert!(TerminalPublication::prepare(&disk.image,&j,4096,4096).is_err());
        j.estado=TxnState::Confirmado;
        let plan=TerminalPublication::prepare(&disk.image,&j,4096,4096).unwrap()
            .certify_pair(b"version=1.1.0\n",j.kernel_nuevo.as_ref().unwrap(),|_,_|Ok(None)).unwrap();
        let mut session=Session::default();
        session.publish(&plan,&mut disk).unwrap();
        assert_eq!(disk.writes,1);
        assert_eq!(BootRecord::pick_layout(BootLayout::Native,&disk.image).unwrap().decision,Decision::Confirmado);
        assert_eq!(session.publish(&plan,&mut disk),Err(PublishError::Changed));
        assert_eq!(disk.writes,1);
    }
    #[test]
    fn trial_publication_is_separate_and_never_confirms() {
        let (mut disk,mut j)=fixture();
        let mut r=BootRecord::pick_layout(BootLayout::Native,&disk.image).unwrap();
        r.decision=Decision::Armado;
        r.punto=Some(r.id);
        disk.image[NATIVE_SLOT_SIZE..2*NATIVE_SLOT_SIZE].copy_from_slice(&r.format_layout(BootLayout::Native).unwrap());
        j.estado=TxnState::Probando;
        let raw=j.format();
        assert!(TerminalPublication::from_durable_copies(&disk.image,[None,Some(&raw)],4096,4096).is_err());
        let plan=TerminalPublication::trial_from_durable_copies(&disk.image,[None,Some(&raw)],4096,4096).unwrap();
        assert_eq!(plan.prospective_record().decision,Decision::Probando);
        let k=j.kernel_nuevo.as_ref().unwrap();
        assert!(plan.certify_pair(b"version=1.0.0\n",k,|_,_|Ok(None)).is_err());
        let plan=TerminalPublication::trial_from_durable_copies(&disk.image,[None,Some(&raw)],4096,4096).unwrap()
            .certify_pair(b"version=1.1.0\n",k,|_,_|Ok(None)).unwrap();
        Session::default().publish(&plan,&mut disk).unwrap();
        let actual=BootRecord::pick_layout(BootLayout::Native,&disk.image).unwrap();
        assert_eq!(actual.decision,Decision::Probando);
        assert_eq!(actual.punto,Some(r.id));
        assert!(TerminalPublication::trial_from_durable_copies(&disk.image,[None,Some(&raw)],4096,4096).is_err());
        assert!(TerminalPublication::from_durable_copies(&disk.image,[None,Some(&raw)],4096,4096).is_err());
        assert!(observe_trial(&actual,&j,b"version=1.1.0\n",k,|_,_|Ok(None)).is_ok());
        assert_eq!(observe_trial(&actual,&j,b"version=1.0.0\n",k,|_,_|Ok(None)),Err(PublishError::ActiveRoot));
        assert_eq!(reconcile(&EstadoEsp::Registro(actual),&EstadoJournal::Diario(j)),Recuperacion::Revertir(r.id));
    }
    #[test]
    fn terminal_plan_rejects_misplaced_or_missing_durable_journal() {
        let (disk,j)=fixture();
        let raw=j.format();
        assert!(TerminalPublication::from_durable_copies(&disk.image,[None,None],4096,4096).is_err());
        assert!(TerminalPublication::from_durable_copies(&disk.image,[Some(&raw),None],4096,4096).is_err());
        let plan=TerminalPublication::from_durable_copies(&disk.image,[None,Some(&raw)],4096,4096).unwrap();
        assert_eq!(plan.prospective_record().decision,Decision::Confirmado);
    }

    #[test]
    fn terminal_publication_requires_actual_root_and_kernel_evidence() {
        use crate::txn::journal::{Accion, Entrada, Progreso};
        let (disk,mut j)=fixture();
        let k=j.kernel_nuevo.clone().unwrap();
        j.entradas.push(Entrada{accion:Accion::Crear,progreso:Progreso::Aplicado,
            path:"bin/app".into(),nuevo:Some(Contenido{size:3,hash:crate::hex_sha256(b"new")}),respaldo:None});
        let plan=||TerminalPublication::prepare(&disk.image,&j,4096,4096).unwrap();
        assert!(matches!(plan().certify_pair(b"version=1.0.0\n",&k,|_,_|Ok(None)),Err(PublishError::ActiveRoot)));
        let mut wrong=k.clone(); wrong.size+=1;
        assert!(matches!(plan().certify_pair(b"version=1.1.0\n",&wrong,|_,_|Ok(None)),Err(PublishError::ActiveKernel)));
        assert!(matches!(plan().certify_pair(b"version=1.1.0\n",&k,|_,_|Ok(Some(Contenido::de(b"bad")))),Err(PublishError::ActiveRoot)));
        assert!(plan().certify_pair(b"version=1.1.0\n",&k,|path,max|{
            assert_eq!(path,"bin/app"); assert_eq!(max,3); Ok(Some(Contenido::de(b"new")))
        }).is_ok());
    }
    #[test]
    fn a2_new_release_binds_kernel_but_rollback_accepts_legacy_a1_identity() {
        let kernel=Contenido{size:7,hash:crate::hex_sha256(b"kernel")};
        let legacy=b"version=1.0.0\nbuild=a1\nfecha=2026-12-20\n";
        let bound=alloc::format!("version=1.1.0\nkernel={}\n",kernel.hash);
        let wrong=alloc::format!("version=1.0.0\nkernel={}\n",crate::hex_sha256(b"other"));
        let duplicate=alloc::format!("kernel={}\nkernel={}\n",kernel.hash,kernel.hash);

        assert!(verify_release_kernel_identity(legacy,&kernel,false).is_ok());
        assert_eq!(verify_release_kernel_identity(legacy,&kernel,true),Err(PublishError::ActiveRoot));
        assert!(verify_release_kernel_identity(bound.as_bytes(),&kernel,true).is_ok());
        assert_eq!(verify_release_kernel_identity(wrong.as_bytes(),&kernel,false),Err(PublishError::ActiveRoot));
        assert_eq!(verify_release_kernel_identity(duplicate.as_bytes(),&kernel,false),Err(PublishError::ActiveRoot));
    }

    #[test]
    fn metadata_terminal_and_trial_require_complete_file_images() {
        use alloc::collections::BTreeMap;
        use crate::txn::{journal::{Accion,Entrada,Progreso},
            metadata::{FileMetadata,NativeMetadata},native_apply::FileImage};
        let (disk,mut j)=fixture();
        let k=j.kernel_nuevo.clone().unwrap();
        j.kernel_anterior=Some(k.clone());
        let new_release=alloc::format!("version=1.1.0\nkernel={}\n",k.hash);
        let old_release=alloc::format!("version=1.0.0\nkernel={}\n",k.hash);
        let content=Contenido{size:3,hash:crate::hex_sha256(b"sam")};
        j.entradas.push(Entrada{accion:Accion::Reemplazar,progreso:Progreso::Aplicado,
            path:"bin/app".into(),nuevo:Some(content.clone()),respaldo:Some(content)});
        let old=FileMetadata{uid:7,gid:9,mode:0o640,mtime:10};
        let new=FileMetadata{uid:0,gid:0,mode:0o755,mtime:20};
        let meta=NativeMetadata::new(&j,BTreeMap::from([("bin/app".into(),old)]),
            BTreeMap::from([("bin/app".into(),new)])).unwrap();
        let plan=||TerminalPublication::prepare(&disk.image,&j,4096,4096).unwrap();
        let image=|metadata|Ok(Some(FileImage{content:Contenido::de(b"sam"),metadata}));
        for wrong in [old,FileMetadata{uid:7,..new},FileMetadata{gid:9,..new},
            FileMetadata{mode:0o700,..new},FileMetadata{mtime:21,..new}] {
            assert!(matches!(plan().certify_pair_with_metadata(new_release.as_bytes(),&k,&meta,
                |_,_|image(wrong)),Err(PublishError::ActiveRoot)));
        }
        assert!(plan().certify_pair_with_metadata(new_release.as_bytes(),&k,&meta,
            |_,_|image(new)).is_ok());
        let mut r=BootRecord::pick_layout(BootLayout::Native,&disk.image).unwrap();
        r.punto=Some(r.id);
        j.estado=TxnState::Probando;
        assert!(observe_trial_with_metadata(&r,&j,new_release.as_bytes(),&k,&meta,
            |_,_|image(new)).is_ok());
        assert_eq!(observe_trial_with_metadata(&r,&j,new_release.as_bytes(),&k,&meta,
            |_,_|image(old)),Err(PublishError::ActiveRoot));
        j.estado=TxnState::Revertido;
        j.entradas[0].progreso=Progreso::Restaurado;
        let reverse=||TerminalPublication::prepare(&disk.image,&j,4096,4096).unwrap();
        assert!(reverse().certify_pair_with_metadata(old_release.as_bytes(),&k,&meta,
            |_,_|image(old)).is_ok());
        assert!(matches!(reverse().certify_pair_with_metadata(old_release.as_bytes(),&k,&meta,
            |_,_|image(new)),Err(PublishError::ActiveRoot)));
    }

    #[test]
    fn reversal_requires_restored_bytes_and_absence_of_created_files() {
        use crate::txn::journal::{Accion, Entrada, Progreso};
        let (mut disk,mut j)=fixture();
        j.estado=TxnState::Revertido;
        let old=Contenido{size:3,hash:crate::hex_sha256(b"old")};
        let new=Contenido{size:3,hash:crate::hex_sha256(b"new")};
        j.kernel_anterior=Some(old.clone());
        j.entradas.push(Entrada{accion:Accion::Crear,progreso:Progreso::Restaurado,
            path:"bin/created".into(),nuevo:Some(new.clone()),respaldo:None});
        j.entradas.push(Entrada{accion:Accion::Reemplazar,progreso:Progreso::Restaurado,
            path:"bin/restored".into(),nuevo:Some(new),respaldo:Some(old.clone())});
        let prepare=||TerminalPublication::prepare(&disk.image,&j,4096,4096).unwrap();
        assert!(matches!(prepare().certify_pair(b"version=1.0.0\n",&old,|_,_|Ok(Some(Contenido::de(b"old")))),
            Err(PublishError::ActiveRoot)));
        let plan=prepare().certify_pair(b"version=1.0.0\n",&old,|path,max|match path {
            "bin/created" => {assert_eq!(max,0);Ok(None)},
            "bin/restored" => {assert_eq!(max,3);Ok(Some(Contenido::de(b"old")))},
            _ => Err(()),
        }).unwrap();
        Session::default().publish(&plan,&mut disk).unwrap();
        assert_eq!(BootRecord::pick_layout(BootLayout::Native,&disk.image).unwrap().decision,Decision::Revertido);
    }
    /// Persist only a prefix of the attempted new slot. Simulate restart
    /// with all volatile state lost, including the writer session.
    #[test]
    fn restart_after_each_sector_cut_reconciles_old_or_complete_terminal_record() {
        let (disk,j)=fixture();
        let original=disk.image;
        let raw=j.format();
        let previous=BootRecord::pick_layout(BootLayout::Native,&original).unwrap();
        let prepared=TerminalPublication::from_durable_copies(&original,[None,Some(&raw)],4096,4096).unwrap();
        let next=prepared.prospective_record().clone();
        let offset=prepared.publication.offset();
        let page=prepared.publication.slot().to_vec();
        for sectors in 0..=8 {
            let mut persistent=original.clone();
            let prefix=sectors*512;
            persistent[offset..offset+prefix].copy_from_slice(&page[..prefix]);
            // The previous physical slot and other neighbors are untouched.
            assert_eq!(&persistent[..offset],&original[..offset]);
            assert_eq!(&persistent[offset+NATIVE_SLOT_SIZE..],&original[offset+NATIVE_SLOT_SIZE..]);
            let selected=BootRecord::pick_layout(BootLayout::Native,&persistent).unwrap();
            let action=reconcile(&EstadoEsp::Registro(selected.clone()),&EstadoJournal::Diario(j.clone()));
            if selected==previous {
                assert_eq!(action,Recuperacion::CompletarConfirmacion(j.id));
                let plan=TerminalPublication::from_durable_copies(&persistent,[None,Some(&raw)],4096,4096).unwrap()
                    .certify_pair(b"version=1.1.0\n",j.kernel_nuevo.as_ref().unwrap(),|_,_|Ok(None)).unwrap();
                let mut restarted=Disk{image:persistent,writes:0,fail:0,fenced:false};
                Session::default().publish(&plan,&mut restarted).unwrap();
                assert_eq!(restarted.writes,1);
                assert_eq!(BootRecord::pick_layout(BootLayout::Native,&restarted.image).unwrap(),next);
            } else {
                assert_eq!(selected,next);
                assert_eq!(action,Recuperacion::Normal);
                assert!(TerminalPublication::from_durable_copies(&persistent,[None,Some(&raw)],4096,4096).is_err());
            }
        }
    }

    #[test]
    fn any_uncertain_write_flush_or_collateral_change_fences_retry() {
        for fail in 1..=4 {
            let (mut disk,j)=fixture();
            let plan=TerminalPublication::prepare(&disk.image,&j,4096,4096).unwrap()
            .certify_pair(b"version=1.1.0\n",j.kernel_nuevo.as_ref().unwrap(),|_,_|Ok(None)).unwrap();
            disk.fail=fail;
            let mut session=Session::default();
            assert!(session.publish(&plan,&mut disk).is_err());
            assert!(session.uncertain());
            assert!(disk.fenced, "uncertainty must reach the underlying device");
            disk.fail=0;
            assert_eq!(session.publish(&plan,&mut disk),Err(PublishError::Uncertain));
            assert!(disk.write_slot(0,&[0;NATIVE_SLOT_SIZE]).is_err());
            assert_eq!(disk.writes,1);
        }
    }
}
