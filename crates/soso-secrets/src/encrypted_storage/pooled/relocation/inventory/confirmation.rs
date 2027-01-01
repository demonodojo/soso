//! Positive A2 confirmation from actual historical/live encrypted roots.
//! Offline read-only verification and inventory CAS only. Not a boot
//! permit, health accreditation, EFI writer or grant to reclaim history.
use super::*;
use super::preparation::{ForwardEvidence,PhysicalForward};
use crate::encrypted_storage::read_view::ReadView;
use soso_update_core::{sha256,txn::{
    TxnState,bootrec::{BoundBootRecord,Decision},kernel_pair::{self,Phase},
    journal::{Journal as A2Journal,Contenido,Medidor},
    history::{BASE,MAX_RECORD},punto::Punto,
    native_apply::{NATIVE_MANIFEST_NAME,NATIVE_RELEASE_METADATA_NAME,NATIVE_TRANSACTION_METADATA_NAME},
    metadata::release::verify_confirmed_inventory,
}};

/// Bytes must be freshly read under the independently authenticated ESP
/// and boot leases. Running identity and exclusion come from the trusted
/// boot/maintenance administrator, not from either disk's self-report.
pub struct Evidence<'a>{
    pub boot:&'a [u8],
    pub pair:&'a [u8],
    pub esp:[u8;32],
    pub esp_guid:&'a str,
    pub running:&'a Contenido,
    pub exclusion:[u8;32],
}

pub(super) fn measure(expected:&Contenido,mut read:impl FnMut(u64,&mut [u8])->Result<(),Error>)
    ->Result<(),Error>{
    if expected.size==0 || expected.size>soso_update_core::UPD_KERNEL_SLOT_SIZE as u64{
        return Err(Error::Authentication);
    }
    let mut meter=Medidor::default();
    let mut scratch=[0;BLOCK_SIZE];let mut offset=0;
    while offset<expected.size{
        let n=(expected.size-offset).min(BLOCK_SIZE as u64) as usize;
        read(offset,&mut scratch[..n])?;
        meter.tramo(&scratch[..n]);offset+=n as u64;
    }
    if meter.fin()!=*expected{return Err(Error::Authentication);}
    Ok(())
}

pub(super) fn unused<Q:NvDigest,V:Slots>(e:&Entry,
    journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],initials:[[u8;32];4])
    ->Result<(),Error>{
    let domains=[Domain::OtaRestore,Domain::OtaCoordinator,Domain::OtaRetire,Domain::OtaReclaim];
    for (i,j) in journals.iter_mut().enumerate(){
        if j.domain()!=domains[i] || j.binding()!=e.transaction.authorities[i+1]{
            return Err(Error::Authentication);
        }
        // The unused values are independently provisioned and pinned,
        // never obtained from a failed read or inferred from empty slots.
        j.check_unused(initials[i])?;
    }
    Ok(())
}

/// A2's only forward decision path is Armado -> Probando ->
/// Confirmado, with a consecutive sequence and identical bindings.
/// Reconstruct the admitted Armado envelope even after its slot ages
/// out. No arbitrary terminal selector can replace that authorization.
fn check_prepared_decision(p:Prepared,bound:&BoundBootRecord,guid:&str,exclusion:[u8;32])
    ->Result<(),Error>{
    let mut armed=bound.decision().clone();
    if armed.decision!=Decision::Confirmado{return Err(Error::Authentication);}
    armed.seq=armed.seq.checked_sub(2).ok_or(Error::Authentication)?;
    armed.decision=Decision::Armado;
    let armed=BoundBootRecord::new(armed,bound.release_metadata_digest(),bound.transaction_metadata_digest())
        .map_err(|_|Error::Authentication)?;
    if sha256(&armed.format().map_err(|_|Error::Authentication)?)!=p.decision ||
        super::preparation::exclusion(&super::preparation::Evidence{bound:&armed,esp_guid:guid,exclusion})?
            !=p.exclusion{return Err(Error::Authentication);}
    Ok(())
}

fn check_confirmed_progress(p:Prepared,live:RootPin,j:&A2Journal)->Result<(),Error>{
    let count=u64::try_from(j.entradas.len()).map_err(|_|Error::InvalidContext)?;
    // From Preparado: arm, start, one journal publication per file,
    // enter Probando, confirm. Each file also publishes one root.
    if j.estado!=TxnState::Confirmado ||
        p.sequence.checked_add(count).and_then(|n|n.checked_add(4))!=Some(j.seq) ||
        p.root.generation.checked_add(count).and_then(|n|n.checked_add(count))
            .and_then(|n|n.checked_add(4))!=Some(live.generation){
        return Err(Error::Authentication);
    }
    Ok(())
}

impl<N:NvDigest,S:Slots> Inventory<'_,N,S>{
    /// Reconstruct the terminal confirmed pair; never accept an
    /// arbitrary digest as a substitute for reading both catalogs.
    /// All leases remain exclusive. This is post-health evidence:
    /// the authenticated boot administrator must already have confirmed.
    pub fn verified_confirmation<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,
        journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],initials:[[u8;32];4],
        evidence:&Evidence<'_>,read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<Transition,Error>{
        let mut gate=PhysicalForward{retention,journals,initials};
        self.observe_confirmed_root(reloc,pool,root,key,&mut gate,evidence,read_installed,read_retained,true)
    }

    pub fn verified_confirmation_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut auxiliary::Auxiliary<'_,R,U>,
        evidence:&Evidence<'_>,read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<Transition,Error>{
        self.observe_confirmed_root(reloc,pool,root,key,retention,evidence,read_installed,read_retained,true)
    }

    // In the intermediate phase the root journal is already confirmed,
    // but firmware may still select Probando and the pair Booted.
    // Prospective terminal records are used only to verify the exact
    // successor; a Close transition is never returned to the caller
    // unless actual terminal firmware/pair evidence has been observed.
    fn observe_confirmed_root<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl ForwardEvidence,
        evidence:&Evidence<'_>,read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,terminal_only:bool)
        ->Result<Transition,Error>{
        let result=(||{
            let history=self.current(pool)?;
            let e=history.entries.last().ok_or(Error::Authentication)?;
            if e.archive.is_some(){return Err(Error::Authentication);}
            let trial=e.trial.ok_or(Error::Authentication)?;
            let health=e.health.ok_or(Error::Authentication)?;
            let observed=BoundBootRecord::pick(evidence.boot).map_err(|_|Error::Authentication)?;
            let actual_pair=kernel_pair::pick(evidence.pair).map_err(|_|Error::Authentication)?;
            actual_pair.validate_for(&observed).map_err(|_|Error::Authentication)?;
            if terminal_only && (observed.decision().decision!=Decision::Confirmado ||
                actual_pair.phase!=Phase::Confirmed){return Err(Error::Authentication);}
            let bound=match observed.decision().decision{
                Decision::Confirmado=>observed,
                Decision::Probando if actual_pair.phase==Phase::Booted=>{
                    let mut next=observed.decision().clone();
                    next.seq=next.seq.checked_add(1).ok_or(Error::Authentication)?;
                    next.decision=Decision::Confirmado;
                    BoundBootRecord::new(next,observed.release_metadata_digest(),observed.transaction_metadata_digest())
                        .map_err(|_|Error::Authentication)?
                },
                _=>return Err(Error::Authentication),
            };
            let pair=match actual_pair.phase{
                Phase::Confirmed=>actual_pair,
                Phase::Booted=>actual_pair.advance(Phase::Confirmed).map_err(|_|Error::Authentication)?,
                _=>return Err(Error::Authentication),
            };
            let decision=bound.decision();
            let transaction=e.transaction;
            if decision.decision!=Decision::Confirmado || pair.phase!=Phase::Confirmed ||
                decision.id.0!=transaction.anchor.transaction ||
                bound.release_metadata_digest()!=transaction.release ||
                evidence.esp==[0;32] || evidence.exclusion==[0;32] ||
                evidence.running!=&pair.new_kernel{
                return Err(Error::Authentication);
            }
            let prepared=e.prepared.ok_or(Error::Authentication)?;
            check_prepared_decision(prepared,&bound,evidence.esp_guid,evidence.exclusion)?;
            let mut trial_record=decision.clone();
            trial_record.seq=trial_record.seq.checked_sub(1).ok_or(Error::Authentication)?;
            trial_record.decision=Decision::Probando;
            let trial_record=BoundBootRecord::new(trial_record,bound.release_metadata_digest(),
                bound.transaction_metadata_digest()).map_err(|_|Error::Authentication)?;
            let mut trial_pair=pair.clone();
            trial_pair.seq=trial_pair.seq.checked_sub(1).ok_or(Error::Authentication)?;
            trial_pair.phase=Phase::Booted;
            if trial_pair.advance(Phase::Confirmed).map_err(|_|Error::Authentication)?!=pair ||
                sha256(&trial_pair.format_slot().map_err(|_|Error::Authentication)?)!=trial.pair ||
                sha256(&trial_record.format().map_err(|_|Error::Authentication)?)!=trial.decision ||
                trial.esp!=evidence.esp{return Err(Error::Authentication);}
            let retained=e.retained.ok_or(Error::Authentication)?;
            if retention.verify_terminal(self,e,reloc,pool,root,key)?!=retained{return Err(Error::Authentication);}
            let initials=retention.terminal_initials(pool,e)?;
            let live=root.current()?;
            if live.generation<=retained.anchor.root.generation ||
                trial.root.generation.checked_add(1)!=Some(live.generation){return Err(Error::Authentication);}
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
            let journal_digest={
                let (mut device,mut authority)=reloc.attach_pooled(pool,root)?;
                let mut storage=Storage::attach_current(&mut device,&mut authority)?;
                let current_items=storage.ota_scope_items(&mut authority,key,slots)?;
                let mut view=ReadView::open(&mut storage,&mut authority,key,identity,1,slots)
                    .map_err(|_|Error::Authentication)?;
                let base=alloc::format!("{BASE}/{}",decision.dir);
                let mut read=|name:&str|view.ota_record(&alloc::format!("{base}/{name}"),MAX_RECORD)
                    .map_err(|_|Error::Authentication);
                let a=read("diario.0")?;let b=read("diario.1")?;
                let j=A2Journal::pick_native([a.as_deref(),b.as_deref()])
                    .map_err(|_|Error::Authentication)?;
                if j.estado!=TxnState::Confirmado ||
                    j.kernel_nuevo.as_ref()!=Some(&pair.new_kernel) ||
                    j.kernel_anterior.as_ref()!=Some(&pair.old_kernel){
                    return Err(Error::Authentication);
                }
                let manifest=read(NATIVE_MANIFEST_NAME)?.ok_or(Error::Authentication)?;
                let release=read(NATIVE_RELEASE_METADATA_NAME)?.ok_or(Error::Authentication)?;
                let metadata=read(NATIVE_TRANSACTION_METADATA_NAME)?.ok_or(Error::Authentication)?;
                let point=read("punto.rec")?.ok_or(Error::Authentication)?;
                if sha256(&point)!=prepared.point{return Err(Error::Authentication);}
                Punto::parse(&point).map_err(|_|Error::Authentication)?
                    .validar_inventario_nativo(&j,evidence.esp_guid).map_err(|_|Error::Authentication)?;
                check_confirmed_progress(prepared,live,&j)?;
                let prior=if j.seq%2==0{b.as_deref()}else{a.as_deref()}
                    .ok_or(Error::Authentication)?;
                let prior=A2Journal::parse(prior).map_err(|_|Error::Authentication)?;
                if prior.estado!=TxnState::Probando || sha256(&prior.format())!=trial.journal{
                    return Err(Error::Authentication);
                }
                let mut expected=prior.clone();
                expected.avanzar(soso_update_core::txn::TxnEvent::PruebaSuperada)
                    .map_err(|_|Error::Authentication)?;
                if expected!=j{return Err(Error::Authentication);}
                let actual=view.ota_inventory().map_err(|_|Error::Authentication)?;
                verify_confirmed_inventory(&bound,&j,&manifest,&release,&metadata,&before,&actual)
                    .map_err(|_|Error::Authentication)?;
                crate::encrypted_storage::catalog_write::ota_write::verify_application_scope(
                    &historical_items,&current_items,&decision.dir,j.entradas.iter().filter(|entry|
                        before.get(&entry.path)!=actual.get(&entry.path)).map(|entry|entry.path.as_str()))?;
                sha256(&j.format())
            };
            measure(&pair.new_kernel,read_installed)?;
            measure(&pair.old_kernel,read_retained)?;
            if retention.verify_terminal(self,e,reloc,pool,root,key)?!=retained{return Err(Error::Authentication);}
            if retention.terminal_initials(pool,e)?!=initials{return Err(Error::Authentication);}
            reloc.verify_ota_anchor(pool,root,key,anchor,anchor.commitment()?)?;
            if self.current(pool)?!=history{return Err(Error::Authentication);}
            use sha2::{Digest,Sha256};
            let mut h=Sha256::new();
            h.update(b"soso OTA inventory verified confirmed pair v1\0");
            h.update(evidence.esp);h.update(evidence.exclusion);
            h.update(prepared.decision);h.update(prepared.point);h.update(prepared.exclusion);
            h.update(trial.root.generation.to_le_bytes());h.update(trial.root.digest);
            h.update(trial.journal);h.update(trial.decision);h.update(trial.pair);
            h.update(trial.session);h.update(trial.esp);
            h.update(health.report);h.update(health.policy);
            h.update(sha256(&bound.format().map_err(|_|Error::Authentication)?));
            h.update(sha256(&pair.format_slot().map_err(|_|Error::Authentication)?));
            h.update(journal_digest);h.update(anchor.commitment()?);
            h.update(digest(&retained.checkpoint(self.context.config,transaction.anchor.transaction)?.payload));
            for id in transaction.authorities{h.update(id);}
            for initial in initials{h.update(initial);}
            let terminal=Terminal{outcome:Outcome::Confirmed,root:live,evidence:h.finalize().into()};
            if e.terminal.is_some_and(|old|old!=terminal){return Err(Error::Authentication);}
            Ok(Transition::Close{transaction:transaction.anchor.transaction,terminal})
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Publish the single root journal confirmation authorized by the
    /// independently selected health record. After response loss, verify
    /// the exact successor without another root CAS. No EFI write.
    pub fn publish_healthy_journal<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,
        journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],initials:[[u8;32];4],
        evidence:&Evidence<'_>,read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<RootPin,Error>{
        let mut gate=PhysicalForward{retention,journals,initials};
        self.publish_healthy_journal_with_evidence(reloc,pool,root,key,&mut gate,evidence,read_installed,read_retained)
    }

    pub fn publish_healthy_journal_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut auxiliary::Auxiliary<'_,R,U>,
        evidence:&Evidence<'_>,read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<RootPin,Error>{
        self.publish_healthy_journal_with_evidence(reloc,pool,root,key,retention,evidence,read_installed,read_retained)
    }

    fn publish_healthy_journal_with_evidence<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl ForwardEvidence,
        evidence:&Evidence<'_>,mut read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        mut read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<RootPin,Error>{
        let result=(||{
            let history=self.current(pool)?;
            let e=history.pending().ok_or(Error::Authentication)?;
            let t=e.trial.ok_or(Error::Authentication)?;
            if e.health.is_none() || e.archive.is_some() || t.esp!=evidence.esp{
                return Err(Error::Authentication);
            }
            let current=root.current()?;
            if current==t.root{
                let bound=BoundBootRecord::pick(evidence.boot).map_err(|_|Error::Authentication)?;
                let pair=kernel_pair::pick(evidence.pair).map_err(|_|Error::Authentication)?;
                if bound.decision().decision!=Decision::Probando || pair.phase!=Phase::Booted ||
                    sha256(&bound.format().map_err(|_|Error::Authentication)?)!=t.decision ||
                    sha256(&pair.format_slot().map_err(|_|Error::Authentication)?)!=t.pair{
                    return Err(Error::Authentication);
                }
                let apply=super::preparation::ApplyEvidence{boot:evidence.boot,pair:evidence.pair,
                    running:evidence.running,esp_guid:evidence.esp_guid,exclusion:evidence.exclusion};
                let (live,j)=self.observe_forward(reloc,pool,root,key,retention,
                    &apply,&mut read_installed,&mut read_retained,true)?;
                if live!=t.root || sha256(&j.format())!=t.journal || self.current(pool)?!=history{
                    return Err(Error::Authentication);
                }
                let slots=validate_floor(self.context.config.request,self.context.config.floor)?.slots();
                let (mut device,mut authority)=reloc.attach_pooled(pool,root)?;
                if authority.current()?!=t.root{return Err(Error::Authentication);}
                let mut storage=Storage::attach_current(&mut device,&mut authority)?;
                storage.ota_confirm_health(&mut authority,key,slots,self.context.config.floor,j,&bound,t.journal)?;
            }
            self.observe_confirmed_root(reloc,pool,root,key,retention,
                evidence,&mut read_installed,&mut read_retained,false)?;
            if self.current(pool)?!=history{return Err(Error::Authentication);}
            root.current()
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Publish Confirmado in EFI only after the healthy trial's root
    /// journal is durably selected. The boot-shim still owns the
    /// subsequent physical kernel-pair confirmation. No close or
    /// retirement grant follows from the prospective record alone.
    pub fn publish_healthy_confirmed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,
        journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],initials:[[u8;32];4],
        evidence:&Evidence<'_>,start_bytes:u64,failure_unit:u64,
        io:&mut impl soso_update_core::txn::native_publish::DecisionIo,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<BoundBootRecord,Error>{
        let mut gate=PhysicalForward{retention,journals,initials};
        self.publish_healthy_confirmed_with_evidence(reloc,pool,root,key,&mut gate,evidence,start_bytes,failure_unit,io,read_installed,read_retained)
    }

    pub fn publish_healthy_confirmed_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut auxiliary::Auxiliary<'_,R,U>,
        evidence:&Evidence<'_>,start_bytes:u64,failure_unit:u64,
        io:&mut impl soso_update_core::txn::native_publish::DecisionIo,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<BoundBootRecord,Error>{
        self.publish_healthy_confirmed_with_evidence(reloc,pool,root,key,retention,evidence,start_bytes,failure_unit,io,read_installed,read_retained)
    }

    fn publish_healthy_confirmed_with_evidence<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl ForwardEvidence,
        evidence:&Evidence<'_>,start_bytes:u64,failure_unit:u64,
        io:&mut impl soso_update_core::txn::native_publish::DecisionIo,
        mut read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        mut read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<BoundBootRecord,Error>{
        use soso_update_core::txn::{bootrec::BootLayout,native_publish::{BoundPublication,BoundSession}};
        let result=(||{
            if start_bytes%4096!=0 || !BootLayout::Native.independent_slots(start_bytes,failure_unit){
                return Err(Error::Authentication);
            }
            let before=io.read_image().map_err(|_|Error::Authentication)?;
            if before!=evidence.boot{return Err(Error::Authentication);}
            let history=self.current(pool)?;
            let e=history.entries.last().ok_or(Error::Authentication)?;
            let live=root.current()?;
            self.observe_confirmed_root(reloc,pool,root,key,retention,
                evidence,&mut read_installed,&mut read_retained,false)?;
            let current=BoundBootRecord::pick(&before).map_err(|_|Error::Authentication)?;
            if current.decision().decision==Decision::Confirmado{
                if io.read_image().map_err(|_|Error::Authentication)?!=before ||
                    root.current()?!=live || self.current(pool)?!=history{return Err(Error::Authentication);}
                return Ok(current);
            }
            if e.terminal.is_some() || current.decision().decision!=Decision::Probando{
                return Err(Error::Authentication);
            }
            let slots=validate_floor(self.context.config.request,self.context.config.floor)?.slots();
            let certified={
                let (mut device,mut authority)=reloc.attach_pooled(pool,root)?;
                let mut storage=Storage::attach_current(&mut device,&mut authority)?;
                let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
                let mut view=ReadView::open(&mut storage,&mut authority,key,identity,1,slots)
                    .map_err(|_|Error::Authentication)?;
                let base=alloc::format!("{BASE}/{}",current.decision().dir);
                let mut read=|name:&str|view.ota_record(&alloc::format!("{base}/{name}"),MAX_RECORD)
                    .map_err(|_|Error::Authentication);
                let a=read("diario.0")?;let b=read("diario.1")?;
                let manifest=read(NATIVE_MANIFEST_NAME)?.ok_or(Error::Authentication)?;
                let publisher=read(NATIVE_RELEASE_METADATA_NAME)?.ok_or(Error::Authentication)?;
                let metadata=read(NATIVE_TRANSACTION_METADATA_NAME)?.ok_or(Error::Authentication)?;
                let plan=BoundPublication::prepare_confirm(&before,[a.as_deref(),b.as_deref()],&current,
                    &manifest,&publisher,&metadata,start_bytes,failure_unit).map_err(|_|Error::Authentication)?;
                let release=view.ota_record("/etc/soso-release",MAX_RECORD)
                    .map_err(|_|Error::Authentication)?.ok_or(Error::Authentication)?;
                let images=view.ota_inventory().map_err(|_|Error::Authentication)?;
                plan.certify_pair(&release,evidence.running,|path,max|match images.get(path){
                    None=>Ok(None),
                    Some(image) if image.content.size<=max=>Ok(Some(image.clone())),
                    _=>Err(()),
                }).map_err(|_|Error::Authentication)?
            };
            let next=certified.prospective_record().clone();
            if root.current()?!=live || self.current(pool)?!=history{return Err(Error::Authentication);}
            BoundSession::default().publish(&certified,io).map_err(|_|Error::Authentication)?;
            let after=io.read_image().map_err(|_|Error::Authentication)?;
            if BoundBootRecord::pick(&after).map_err(|_|Error::Authentication)?!=next{
                return Err(Error::Authentication);
            }
            let fresh=Evidence{boot:&after,pair:evidence.pair,esp:evidence.esp,
                esp_guid:evidence.esp_guid,running:evidence.running,exclusion:evidence.exclusion};
            self.observe_confirmed_root(reloc,pool,root,key,retention,
                &fresh,&mut read_installed,&mut read_retained,false)?;
            if root.current()?!=live || self.current(pool)?!=history{return Err(Error::Authentication);}
            Ok(next)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;io.fence_uncertain();}result
    }

    /// Re-measure immediately before the exact independently approved
    /// inventory CAS, including the lost-response retry path. No root,
    /// firmware, retention or rollback-authority mutation.
    pub fn close_confirmed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,
        journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],initials:[[u8;32];4],
        evidence:&Evidence<'_>,read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        let transition=self.verified_confirmation(reloc,pool,root,key,retention,journals,
            initials,evidence,read_installed,read_retained)?;
        self.publish_inner(reloc,pool,root,key,transition,plan,authorized)
    }

    pub fn close_confirmed_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut auxiliary::Auxiliary<'_,R,U>,
        evidence:&Evidence<'_>,read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        let transition=self.verified_confirmation_multiplexed(reloc,pool,root,key,retention,
            evidence,read_installed,read_retained)?;
        self.publish_inner(reloc,pool,root,key,transition,plan,authorized)
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn confirmed_pair_cannot_substitute_prepared_decision_or_exclusion(){
        use soso_update_core::txn::{TxnId,bootrec::BootRecord,journal::{Entrada,Accion,Progreso}};
        let id=TxnId::from_manifest(b"fixture");
        let mut decision=BootRecord::nuevo(Decision::Armado,id,"1.1.0","1.0.0",7).con_punto(id);
        decision.elevar_suelo("1.0.0").unwrap();
        let armed=BoundBootRecord::new(decision.clone(),[1;32],[2;32]).unwrap();
        let root=RootPin{device:[1;16],binding:[2;32],key_epoch:1,generation:10,digest:[3;32]};
        let p=Prepared{root,sequence:11,decision:sha256(&armed.format().unwrap()),point:[4;32],
            exclusion:super::super::preparation::exclusion(&super::super::preparation::Evidence{
                bound:&armed,esp_guid:"esp",exclusion:[5;32]}).unwrap()};
        decision.decision=Decision::Confirmado;decision.seq+=2;
        let confirmed=BoundBootRecord::new(decision.clone(),[1;32],[2;32]).unwrap();
        assert!(check_prepared_decision(p,&confirmed,"esp",[5;32]).is_ok());
        assert!(check_prepared_decision(p,&confirmed,"other esp",[5;32]).is_err());
        assert!(check_prepared_decision(p,&confirmed,"esp",[6;32]).is_err());
        let wrong=BoundBootRecord::new(decision.clone(),[1;32],[9;32]).unwrap();
        assert!(check_prepared_decision(p,&wrong,"esp",[5;32]).is_err());
        decision.seq+=1;
        let wrong=BoundBootRecord::new(decision,[1;32],[2;32]).unwrap();
        assert!(check_prepared_decision(p,&wrong,"esp",[5;32]).is_err());
        let mut j=A2Journal::nuevo(id,"1.1.0","1.0.0");
        j.estado=TxnState::Confirmado;j.seq=16;
        j.entradas.push(Entrada{accion:Accion::Crear,progreso:Progreso::Aplicado,
            path:"bin/app".into(),nuevo:Some(Contenido::de(b"new")),respaldo:None});
        let live=RootPin{generation:16,digest:[7;32],..root};
        assert!(check_confirmed_progress(p,live,&j).is_ok());
        assert!(check_confirmed_progress(p,RootPin{generation:17,..live},&j).is_err());
        j.seq+=1;
        assert!(check_confirmed_progress(p,live,&j).is_err());
    }

    #[test]
    fn confirmed_kernel_measurement_hashes_exact_payload_and_rejects_substitution(){
        let mut bytes=alloc::vec![0x4b;BLOCK_SIZE+37];
        let expected=Contenido::de(&bytes);
        let check=|bytes:&[u8]|measure(&expected,|offset,out|{
            let at=usize::try_from(offset).map_err(|_|Error::Authentication)?;
            let end=at.checked_add(out.len()).ok_or(Error::Authentication)?;
            out.copy_from_slice(bytes.get(at..end).ok_or(Error::Authentication)?);
            Ok(())
        });
        assert!(check(&bytes).is_ok());
        bytes[BLOCK_SIZE]^=1;
        assert!(check(&bytes).is_err());
        assert!(measure(&expected,|_,_|Err(Error::Authentication)).is_err());
        assert!(measure(&Contenido::de(b""),|_,_|panic!("empty kernel read")).is_err());
        let mut large=expected.clone();
        large.size=soso_update_core::UPD_KERNEL_SLOT_SIZE as u64+1;
        assert!(measure(&large,|_,_|panic!("oversized kernel read")).is_err());
    }
}
