//! Persistent admission of the prepared root, before application.
//! No EFI publication or application authority is granted here.
use super::*;
pub mod archive;
pub mod firmware;
pub mod restore;
use crate::encrypted_storage::read_view::ReadView;
use soso_update_core::{sha256,txn::{
    TxnId,TxnState,bootrec::{BoundBootRecord,Decision},journal::{Journal as A2Journal,Progreso,Contenido},
    kernel_pair::{self,Phase},
    history::{BASE,MAX_RECORD},punto::Punto,
    native_apply::{NATIVE_MANIFEST_NAME,NATIVE_RELEASE_METADATA_NAME,NATIVE_TRANSACTION_METADATA_NAME},
    metadata::release::verify_application_inventory,
}};

/// Independent maintenance authority supplies the certified ESP identity
/// and exclusion policy. This is a prospective Armado candidate, not an
/// observation that EFI has already selected it.
pub struct Evidence<'a>{
    pub bound:&'a BoundBootRecord,
    pub esp_guid:&'a str,
    pub exclusion:[u8;32],
}
pub(super) fn exclusion(e:&Evidence<'_>)->Result<[u8;32],Error>{
    if e.esp_guid.is_empty() || e.exclusion==[0;32]{return Err(Error::Authentication);}
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso Primary OTA preparation exclusion v1\0");
    h.update(digest(e.esp_guid.as_bytes()));h.update(e.exclusion);
    Ok(h.finalize().into())
}

/// Fresh selected EFI and kernel-pair bytes plus a trusted boot
/// measurement. Callers must hold the actual ESP, TPM and root leases.
pub struct ApplyEvidence<'a>{
    pub boot:&'a [u8],
    pub pair:&'a [u8],
    pub running:&'a Contenido,
    pub esp_guid:&'a str,
    pub exclusion:[u8;32],
}

/// A root CAS is published once for each durable journal advance and
/// each changed image. Only the first outstanding image can be ahead
/// of its journal. This also excludes unrelated intervening root CAS.
fn verify_progress(p:Prepared,live:RootPin,j:&A2Journal,changed:u64)->Result<(),Error>{
    let applied=u64::try_from(j.entradas.iter().filter(|e|e.progreso==Progreso::Aplicado).count())
        .map_err(|_|Error::InvalidContext)?;
    let delta=match j.estado{
        TxnState::Preparado if applied==0 && changed==0=>0,
        TxnState::Armado if applied==0 && changed==0=>1,
        TxnState::Aplicando if changed==applied || applied.checked_add(1)==Some(changed)=>
            applied.checked_add(2).ok_or(Error::InvalidContext)?,
        TxnState::Probando if changed==applied=>applied.checked_add(3).ok_or(Error::InvalidContext)?,
        _=>return Err(Error::Authentication),
    };
    if p.sequence.checked_add(delta)!=Some(j.seq) ||
        p.root.generation.checked_add(delta).and_then(|n|n.checked_add(changed))!=Some(live.generation) ||
        (delta==0 && live!=p.root){
        return Err(Error::Authentication);
    }
    Ok(())
}

// Private evidence interface: only the real physical Retention or
// the authenticated multiplex registry can satisfy it. Public APIs
// remain concrete; no caller-provided verifier is accepted.
pub(super) trait RetentionEvidence{
    fn verify<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots>(
        &mut self,inventory:&Inventory<'_,N,S>,e:&Entry,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey)->Result<RetainedRoot,Error>;
}
impl<R:NvDigest,U:Slots> RetentionEvidence for Retention<'_,R,U>{
    fn verify<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots>(
        &mut self,inventory:&Inventory<'_,N,S>,e:&Entry,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey)->Result<RetainedRoot,Error>{
        inventory.verify_retention(reloc,pool,root,key,self,e,e.retained.ok_or(Error::Authentication)?)
    }
}
impl<R:NvDigest,U:Slots> RetentionEvidence for auxiliary::Auxiliary<'_,R,U>{
    fn verify<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots>(
        &mut self,inventory:&Inventory<'_,N,S>,e:&Entry,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey)->Result<RetainedRoot,Error>{
        self.verify_forward(&inventory.context,e,reloc,pool,root,key)
    }
}
pub(super) trait ForwardEvidence:RetentionEvidence{
    fn unused(&mut self,_pool:&mut impl RegistryPool,e:&Entry)->Result<(),Error>;
    // Terminal readback has a separate gate; forward application
    // must not use it to reopen a completed transaction.
    fn verify_terminal<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots>(
        &mut self,inventory:&Inventory<'_,N,S>,e:&Entry,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey)->Result<RetainedRoot,Error>{
        self.verify(inventory,e,reloc,pool,root,key)
    }
    fn terminal_initials(&mut self,pool:&mut impl RegistryPool,e:&Entry)
        ->Result<[[u8;32];4],Error>;
}
pub(super) struct PhysicalForward<'a,'r,'b,'q,R,U,Q,V>{
    pub(super) retention:&'a mut Retention<'r,R,U>,
    pub(super) journals:&'a mut [&'b mut nv_checkpoint::Journal<'q,Q,V>;4],
    pub(super) initials:[[u8;32];4],
}
impl<R:NvDigest,U:Slots,Q:NvDigest,V:Slots> RetentionEvidence for PhysicalForward<'_,'_,'_,'_,R,U,Q,V>{
    fn verify<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots>(
        &mut self,inventory:&Inventory<'_,N,S>,e:&Entry,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey)->Result<RetainedRoot,Error>{
        self.retention.verify(inventory,e,reloc,pool,root,key)
    }
}
impl<R:NvDigest,U:Slots,Q:NvDigest,V:Slots> ForwardEvidence for PhysicalForward<'_,'_,'_,'_,R,U,Q,V>{
    fn unused(&mut self,_pool:&mut impl RegistryPool,e:&Entry)->Result<(),Error>{
        super::confirmation::unused(e,self.journals,self.initials)
    }
    fn terminal_initials(&mut self,pool:&mut impl RegistryPool,e:&Entry)->Result<[[u8;32];4],Error>{
        self.unused(pool,e)?;Ok(self.initials)
    }
}
impl<R:NvDigest,U:Slots> ForwardEvidence for auxiliary::Auxiliary<'_,R,U>{
    fn unused(&mut self,pool:&mut impl RegistryPool,e:&Entry)->Result<(),Error>{
        self.verify_unused_forward(pool,e)
    }
    fn verify_terminal<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots>(
        &mut self,inventory:&Inventory<'_,N,S>,e:&Entry,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey)->Result<RetainedRoot,Error>{
        self.verify_confirmation(&inventory.context,e,reloc,pool,root,key)
    }
    fn terminal_initials(&mut self,pool:&mut impl RegistryPool,e:&Entry)->Result<[[u8;32];4],Error>{
        self.confirmation_initials(pool,e)
    }
}

// A reversal request keeps reading after its archive is selected, which
// the forward gate refuses. It is a separate interface so that no
// forward path can obtain that wider admission.
pub(super) trait RequestEvidence:RetentionEvidence{
    fn request_unused(&mut self,pool:&mut impl RegistryPool,e:&Entry)->Result<(),Error>;
}
impl<R:NvDigest,U:Slots,Q:NvDigest,V:Slots> RequestEvidence for PhysicalForward<'_,'_,'_,'_,R,U,Q,V>{
    fn request_unused(&mut self,_pool:&mut impl RegistryPool,e:&Entry)->Result<(),Error>{
        super::confirmation::unused(e,self.journals,self.initials)
    }
}
pub(super) struct MultiplexedRequest<'a,'r,R:NvDigest,U:Slots>(
    pub(super) &'a mut auxiliary::Auxiliary<'r,R,U>);
impl<R:NvDigest,U:Slots> RetentionEvidence for MultiplexedRequest<'_,'_,R,U>{
    fn verify<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots>(
        &mut self,inventory:&Inventory<'_,N,S>,e:&Entry,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey)->Result<RetainedRoot,Error>{
        self.0.verify_reversal_request(&inventory.context,e,reloc,pool,root,key)
    }
}
impl<R:NvDigest,U:Slots> RequestEvidence for MultiplexedRequest<'_,'_,R,U>{
    fn request_unused(&mut self,pool:&mut impl RegistryPool,e:&Entry)->Result<(),Error>{
        self.0.verify_unused_reversal_request(pool,e)
    }
}

pub(super) fn next_attempt(entries:&[Entry],manifest:&[u8])->(u64,TxnId){
    TxnId::next_attempt(manifest,|id|entries.iter().any(|e|e.transaction.anchor.transaction==id.0))
}

impl<N:NvDigest,S:Slots> Inventory<'_,N,S>{
    /// Number and identity for the next attempt to install this exact
    /// manifest. A release which was reverted is installed again as a new
    /// transaction, with its own copy, records and firmware decision.
    pub fn next_attempt(&mut self,pool:&mut impl RegistryPool,manifest:&[u8])->Result<(u64,TxnId),Error>{
        let history=self.current(pool)?;
        if history.pending().is_some(){return Err(Error::Authentication);}
        Ok(next_attempt(&history.entries,manifest))
    }

    /// Reconstruct the historical inventory from the selected retained
    /// allocation, and inspect the actual staged root. Before admitting
    /// it, every managed image must still be the historical image.
    /// No caller-supplied inventory map is trusted.
    pub fn verified_preparation<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,evidence:&Evidence<'_>)
        ->Result<Prepared,Error>{
        self.observe_application(reloc,pool,root,key,retention,evidence,false).map(|(p,_)|p)
    }

    /// Pre-staging admission requires the captured root still to be
    /// live, the exact logical retention receipt selected and all
    /// remaining auxiliary domains unused. No root/EFI write.
    pub fn verify_ready_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut auxiliary::Auxiliary<'_,R,U>,transaction:[u8;32],release:[u8;32])
        ->Result<RetainedRoot,Error>{
        let result=(||{
            let history=self.current(pool)?;
            let e=history.pending().ok_or(Error::Authentication)?;
            let t=e.transaction;
            if t.anchor.transaction!=transaction || t.release!=release ||
                e.prepared.is_some() || e.trial.is_some(){return Err(Error::Authentication);}
            let record=auxiliary.verify_forward(&self.context,e,reloc,pool,root,key)?;
            reloc.verify_ota_anchor(pool,root,key,t.anchor,t.anchor.commitment()?)?;
            if self.current(pool)?!=history{return Err(Error::Authentication);}
            Ok(record)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Multiplex-aware preparation. Checks the same historical/live
    /// inventory, with an authenticated logical retention receipt and
    /// four unused auxiliary domains.
    pub fn verified_preparation_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut auxiliary::Auxiliary<'_,R,U>,evidence:&Evidence<'_>)->Result<Prepared,Error>{
        self.observe_application(reloc,pool,root,key,auxiliary,evidence,false).map(|(p,_)|p)
    }
    pub fn publish_preparation_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut auxiliary::Auxiliary<'_,R,U>,evidence:&Evidence<'_>,
        plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        let p=self.verified_preparation_multiplexed(reloc,pool,root,key,auxiliary,evidence)?;
        self.publish_inner(reloc,pool,root,key,Transition::Prepare(p),plan,authorized)
    }

    fn observe_application<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl RetentionEvidence,evidence:&Evidence<'_>,resume:bool)
        ->Result<(Prepared,A2Journal),Error>{
        let result=(||{
            let history=self.current(pool)?;
            let e=history.pending().ok_or(Error::Authentication)?;
            let transaction=e.transaction;
            let bound=evidence.bound;let decision=bound.decision();
            if decision.decision!=Decision::Armado || decision.id.0!=transaction.anchor.transaction ||
                bound.release_metadata_digest()!=transaction.release{
                return Err(Error::Authentication);
            }
            let retained=e.retained.ok_or(Error::Authentication)?;
            if retention.verify(self,e,reloc,pool,root,key)?!=retained{return Err(Error::Authentication);}
            let live=root.current()?;
            if live.generation<=retained.anchor.root.generation{return Err(Error::Authentication);}
            let anchor=OtaAnchor{root:live,..transaction.anchor};
            reloc.verify_ota_anchor(pool,root,key,anchor,anchor.commitment()?)?;
            let slots=validate_floor(self.context.config.request,self.context.config.floor)?.slots();
            let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
            let (before,historical_items)={
                let (mut device,mut historical)=super::super::retention::open_verified_retained(self.context.config,pool,retained)?;
                let mut storage=Storage::attach_current(&mut device,&mut historical)?;
                let items=storage.ota_scope_items(&mut historical,key,slots)?;
                let mut view=ReadView::open(&mut storage,&mut historical,key,identity,1,slots)
                    .map_err(|_|Error::Authentication)?;
                let bytes=view.ota_record("/etc/soso-release",4096).map_err(|_|Error::Authentication)?
                    .ok_or(Error::Authentication)?;
                let mut old=decision.clone();old.decision=Decision::Revertido;
                soso_update_core::boot_guard::native_root_release(Some(&old),&bytes)
                    .map_err(|_|Error::Authentication)?;
                (view.ota_inventory().map_err(|_|Error::Authentication)?,items)
            };
            let (j,point,changed)={
                let (mut device,mut authority)=reloc.attach_pooled(pool,root)?;
                let mut storage=Storage::attach_current(&mut device,&mut authority)?;
                let current_items=storage.ota_scope_items(&mut authority,key,slots)?;
                let mut view=ReadView::open(&mut storage,&mut authority,key,identity,1,slots)
                    .map_err(|_|Error::Authentication)?;
                let base=alloc::format!("{BASE}/{}",decision.dir);
                let mut read=|name:&str|view.ota_record(&alloc::format!("{base}/{name}"),MAX_RECORD)
                    .map_err(|_|Error::Authentication);
                let a=read("diario.0")?;let b=read("diario.1")?;
                let j=A2Journal::pick_native([a.as_deref(),b.as_deref()]).map_err(|_|Error::Authentication)?;
                // Admit preparation before publishing the prospective
                // Armado record. Resume is a different verification.
                if !resume && (j.estado!=TxnState::Preparado ||
                    j.entradas.iter().any(|e|e.progreso!=Progreso::Respaldado)){
                    return Err(Error::Authentication);
                }
                let manifest=read(NATIVE_MANIFEST_NAME)?.ok_or(Error::Authentication)?;
                let release=read(NATIVE_RELEASE_METADATA_NAME)?.ok_or(Error::Authentication)?;
                let metadata=read(NATIVE_TRANSACTION_METADATA_NAME)?.ok_or(Error::Authentication)?;
                // Attempts of one manifest are consecutive in this
                // inventory: none is skipped and none is repeated.
                let attempt=bound.verify_inventory(&j,&metadata).map_err(|_|Error::Authentication)?.attempt();
                if next_attempt(&history.entries[..history.entries.len()-1],&manifest)!=(attempt,decision.id){
                    return Err(Error::Authentication);
                }
                let point=read("punto.rec")?.ok_or(Error::Authentication)?;
                Punto::parse(&point).map_err(|_|Error::Authentication)?
                    .validar_inventario_nativo(&j,evidence.esp_guid).map_err(|_|Error::Authentication)?;
                let actual=view.ota_inventory().map_err(|_|Error::Authentication)?;
                verify_application_inventory(bound,&j,&manifest,&release,&metadata,&before,&actual)
                    .map_err(|_|Error::Authentication)?;
                crate::encrypted_storage::catalog_write::ota_write::verify_application_scope(
                    &historical_items,&current_items,&decision.dir,j.entradas.iter().filter(|entry|
                        before.get(&entry.path)!=actual.get(&entry.path)).map(|entry|entry.path.as_str()))?;
                // All expected bytes are checked against the journal;
                // do not treat arbitrary stage filenames as authorization.
                for entry in &j.entradas{
                    for (dir,want) in [("etapa",entry.nuevo.as_ref()),("respaldo",entry.respaldo.as_ref())]{
                        if let Some(want)=want{
                            if view.ota_measure_file(&alloc::format!("{base}/{dir}/{}",entry.path),want.size)
                                .map_err(|_|Error::Authentication)?.as_ref()!=Some(want){
                                return Err(Error::Authentication);
                            }
                        }
                    }
                    // The current applicator does not create missing
                    // directories. Reject such a release before arming.
                    let parent=entry.path.rsplit_once('/').ok_or(Error::Authentication)?.0;
                    if view.stat(&alloc::format!("/{parent}")).map_err(|_|Error::Authentication)?.file_type
                        !=layout::FT_DIR{return Err(Error::Authentication);}
                }
                let changed=u64::try_from(j.entradas.iter().filter(|entry|
                    before.get(&entry.path)!=actual.get(&entry.path)).count())
                    .map_err(|_|Error::InvalidContext)?;
                (j,sha256(&point),changed)
            };
            let candidate=Prepared{root:live,sequence:j.seq,decision:sha256(&bound.format().map_err(|_|Error::Authentication)?),
                point,exclusion:exclusion(evidence)?};
            let p=if resume{
                let selected=e.prepared.ok_or(Error::Authentication)?;
                if selected.decision!=candidate.decision || selected.point!=candidate.point ||
                    selected.exclusion!=candidate.exclusion{return Err(Error::Authentication);}
                verify_progress(selected,live,&j,changed)?;
                selected
            }else{
                if e.prepared.is_some_and(|old|old!=candidate){return Err(Error::Authentication);}
                candidate
            };
            if retention.verify(self,e,reloc,pool,root,key)?!=retained{return Err(Error::Authentication);}
            reloc.verify_ota_anchor(pool,root,key,anchor,anchor.commitment()?)?;
            if self.current(pool)?!=history{return Err(Error::Authentication);}
            Ok((p,j))
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Recover application admission from durable inventory and fresh
    /// selected firmware evidence. This verifies, but does not publish
    /// root or EFI, and cannot issue a boot permit.
    pub fn verify_resumable_application<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,
        journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],initials:[[u8;32];4],
        evidence:&ApplyEvidence<'_>,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<(RootPin,A2Journal),Error>{
        self.verify_forward_observation(reloc,pool,root,key,retention,journals,initials,evidence,
            read_installed,read_retained,false)
    }

    /// Read-only admission of a resumed forward application using
    /// the authenticated auxiliary registry rather than raw NV clients.
    pub fn verify_resumable_application_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut auxiliary::Auxiliary<'_,R,U>,evidence:&ApplyEvidence<'_>,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<(RootPin,A2Journal),Error>{
        self.observe_forward(reloc,pool,root,key,auxiliary,evidence,read_installed,read_retained,false)
    }

    // Only the EFI trial publisher may re-observe an already selected
    // Probando decision. The forward applicator remains Armado-only.
    pub(super) fn verify_forward_observation<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,
        journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],initials:[[u8;32];4],
        evidence:&ApplyEvidence<'_>,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,trial:bool)
        ->Result<(RootPin,A2Journal),Error>{
        let mut gate=PhysicalForward{retention,journals,initials};
        self.observe_forward(reloc,pool,root,key,&mut gate,evidence,read_installed,read_retained,trial)
    }

    pub(super) fn observe_forward<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl ForwardEvidence,
        evidence:&ApplyEvidence<'_>,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,trial:bool)
        ->Result<(RootPin,A2Journal),Error>{
        let result=(||{
            let history=self.current(pool)?;
            let e=history.pending().ok_or(Error::Authentication)?;
            if e.archive.is_some() || (!trial && e.trial.is_some()){return Err(Error::Authentication);}
            let selected=BoundBootRecord::pick(evidence.boot).map_err(|_|Error::Authentication)?;
            let bound=if trial && selected.decision().decision==Decision::Probando{
                firmware::trial_predecessor(&selected)?
            }else{selected.clone()};
            let pair=kernel_pair::pick(evidence.pair).map_err(|_|Error::Authentication)?;
            pair.validate_for(&selected).map_err(|_|Error::Authentication)?;
            if bound.decision().decision!=Decision::Armado ||
                (trial && pair.phase!=Phase::Booted) ||
                !matches!(pair.phase,Phase::Installed|Phase::Booted) ||
                evidence.running!=&pair.new_kernel{return Err(Error::Authentication);}
            retention.unused(pool,e)?;
            let prepared=Evidence{bound:&bound,esp_guid:evidence.esp_guid,exclusion:evidence.exclusion};
            let live=root.current()?;
            let (_,j)=self.observe_application(reloc,pool,root,key,retention,&prepared,true)?;
            if trial && j.estado!=TxnState::Probando{return Err(Error::Authentication);}
            if j.kernel_nuevo.as_ref()!=Some(&pair.new_kernel) ||
                j.kernel_anterior.as_ref()!=Some(&pair.old_kernel){return Err(Error::Authentication);}
            super::confirmation::measure(&pair.new_kernel,read_installed)?;
            super::confirmation::measure(&pair.old_kernel,read_retained)?;
            retention.unused(pool,e)?;
            if self.current(pool)?!=history || root.current()?!=live{return Err(Error::Authentication);}
            Ok((live,j))
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Offline forward application only. Revalidate exact selected
    /// preparation before entering the private CoW applicator, and
    /// re-measure the resulting root before returning. The firmware
    /// stays Armado; Probando here describes the root journal ONLY.
    /// The caller must fence its entire physical lease on any failure.
    pub fn apply_prepared<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,
        journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],initials:[[u8;32];4],
        evidence:&ApplyEvidence<'_>,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<(RootPin,A2Journal),Error>{
        let mut gate=PhysicalForward{retention,journals,initials};
        self.apply_with_evidence(reloc,pool,root,key,&mut gate,evidence,read_installed,read_retained)
    }

    /// Same checked CoW applicator, with logical auxiliary evidence.
    pub fn apply_prepared_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut auxiliary::Auxiliary<'_,R,U>,
        evidence:&ApplyEvidence<'_>,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<(RootPin,A2Journal),Error>{
        self.apply_with_evidence(reloc,pool,root,key,retention,evidence,read_installed,read_retained)
    }

    fn apply_with_evidence<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl ForwardEvidence,
        evidence:&ApplyEvidence<'_>,
        mut read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        mut read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<(RootPin,A2Journal),Error>{
        let result=(||{
            let (initial,j)=self.observe_forward(reloc,pool,root,key,retention,
                evidence,&mut read_installed,&mut read_retained,false)?;
            if j.estado==TxnState::Probando{return Ok((initial,j));}
            let bound=BoundBootRecord::pick(evidence.boot).map_err(|_|Error::Authentication)?;
            let pair=kernel_pair::pick(evidence.pair).map_err(|_|Error::Authentication)?;
            let slots=validate_floor(self.context.config.request,self.context.config.floor)?.slots();
            let floor=self.context.config.floor;
            let expected={
                let (mut device,mut authority)=reloc.attach_pooled(pool,root)?;
                if authority.current()?!=initial{return Err(Error::Authentication);}
                let mut storage=Storage::attach_current(&mut device,&mut authority)?;
                storage.ota_apply_bound(&mut authority,key,slots,floor,j,&bound,evidence.esp_guid,
                    &pair.new_kernel,&pair.old_kernel)?
            };
            let (live,actual)=self.observe_forward(reloc,pool,root,key,retention,
                evidence,&mut read_installed,&mut read_retained,false)?;
            if expected!=actual || actual.estado!=TxnState::Probando || live.generation<=initial.generation{
                return Err(Error::Authentication);
            }
            Ok((live,actual))
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Admit rollback of an authenticated partially applied or trial
    /// root before restoring it. The caller must durably retain the
    /// independent Revirtiendo journal, publisher and kernel evidence
    /// OUTSIDE this catalog, since restore removes the staging subtree.
    /// No evidence is written to EFI by this function.
    pub fn begin_prepared_reversal<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots,C:NvDigest,W:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,receipt:&mut nv_checkpoint::Journal<'_,Q,V>,
        receipt_initial:[u8;32],coordinator:&mut nv_checkpoint::Journal<'_,C,W>,
        coordinator_initial:[u8;32],binding:&super::super::retention::a2::Binding,
        esp_guid:&str,exclusion_policy:[u8;32],restore_approval:[u8;32])
        ->Result<RootPin,Error>{
        let result=(||{
            let history=self.current(pool)?;
            let e=history.pending().ok_or(Error::Authentication)?;
            let prepared=e.prepared.ok_or(Error::Authentication)?;
            self.check_retention(reloc,retention,e,binding.transaction_id())?;
            if binding.release_digest()!=e.transaction.release ||
                receipt.binding()!=e.transaction.authorities[1] ||
                coordinator.binding()!=e.transaction.authorities[2]{
                return Err(Error::Authentication);
            }
            let arm=binding.prepared_arm(prepared.decision)?;
            let evidence=Evidence{bound:&arm,esp_guid,exclusion:exclusion_policy};
            if exclusion(&evidence)?!=prepared.exclusion{return Err(Error::Authentication);}
            let predecessor=root.current()?;
            let saved=e.archive.ok_or(Error::Authentication)?;
            if saved.predecessor!=predecessor{return Err(Error::Authentication);}
            archive::check_binding(&self.context,pool,key,e,binding,false)?;
            let (_,mut journal)=self.observe_application(reloc,pool,root,key,retention,&evidence,true)?;
            if !matches!(journal.estado,TxnState::Aplicando|TxnState::Probando){
                return Err(Error::Authentication);
            }
            journal.avanzar(soso_update_core::txn::TxnEvent::ReversionSolicitada)
                .map_err(|_|Error::Authentication)?;
            if &journal!=binding.reversal_journal() ||
                root.current()?!=predecessor || self.current(pool)?!=history{
                return Err(Error::Authentication);
            }
            retention.begin_a2_coordinated(reloc,pool,root,key,receipt,receipt_initial,
                coordinator,coordinator_initial,predecessor,binding,restore_approval)?;
            Ok(predecessor)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Re-run the observation at publication, under the same exclusive
    /// leases. Requires separate authorization of the exact inventory
    /// successor. An already selected identical record is read-only.
    pub fn publish_preparation<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,evidence:&Evidence<'_>,
        plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        let p=self.verified_preparation(reloc,pool,root,key,retention,evidence)?;
        self.publish_inner(reloc,pool,root,key,Transition::Prepare(p),plan,authorized)
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use soso_update_core::txn::{TxnId,journal::{Entrada,Accion}};
    #[test]
    fn preparation_progress_accounts_for_exact_file_and_journal_publications(){
        let initial=RootPin{device:[1;16],binding:[2;32],key_epoch:1,generation:10,digest:[3;32]};
        let p=Prepared{root:initial,sequence:7,decision:[4;32],point:[5;32],exclusion:[6;32]};
        let mut j=A2Journal::nuevo(TxnId::from_manifest(b"fixture"),"1.1.0","1.0.0");
        for path in ["bin/one","bin/two"]{
            j.entradas.push(Entrada{accion:Accion::Crear,progreso:Progreso::Respaldado,
                path:path.into(),nuevo:Some(Contenido::de(b"new")),respaldo:None});
        }
        let pin=|g|RootPin{generation:g,digest:[g as u8;32],..initial};
        j.estado=TxnState::Preparado;j.seq=7;
        assert!(verify_progress(p,initial,&j,0).is_ok());
        assert!(verify_progress(p,pin(10),&j,0).is_err());
        j.estado=TxnState::Armado;j.seq=8;
        assert!(verify_progress(p,pin(11),&j,0).is_ok());
        j.estado=TxnState::Aplicando;j.seq=9;
        assert!(verify_progress(p,pin(12),&j,0).is_ok());
        assert!(verify_progress(p,pin(13),&j,1).is_ok());
        assert!(verify_progress(p,pin(14),&j,2).is_err());
        assert!(verify_progress(p,pin(13),&j,0).is_err());
        j.entradas[0].progreso=Progreso::Aplicado;j.seq=10;
        assert!(verify_progress(p,pin(14),&j,1).is_ok());
        assert!(verify_progress(p,pin(15),&j,2).is_ok());
        j.entradas[1].progreso=Progreso::Aplicado;j.seq=11;
        assert!(verify_progress(p,pin(16),&j,2).is_ok());
        j.estado=TxnState::Probando;j.seq=12;
        assert!(verify_progress(p,pin(17),&j,2).is_ok());
        assert!(verify_progress(p,pin(18),&j,2).is_err());
        j.seq=13;
        assert!(verify_progress(p,pin(18),&j,2).is_err());
    }
}
