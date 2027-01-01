//! Experimental bridge from the authenticated Primary inventory to the
//! existing format-4 EFI writer. No production caller, boot permit or
//! raw device access is introduced. Caller holds the certified ESP,
//! kernel, root, inventory and transaction leases throughout.
use super::*;
use soso_update_core::txn::native_publish::{BoundPublication,BoundSession,DecisionIo};

pub(super) fn trial_predecessor(selected:&BoundBootRecord)->Result<BoundBootRecord,Error>{
    let mut arm=selected.decision().clone();
    if arm.decision!=Decision::Probando{return Err(Error::Authentication);}
    arm.seq=arm.seq.checked_sub(1).filter(|n|*n>0).ok_or(Error::Authentication)?;
    arm.decision=Decision::Armado;
    BoundBootRecord::new(arm,selected.release_metadata_digest(),selected.transaction_metadata_digest())
        .map_err(|_|Error::Authentication)
}

/// Observations of the existing EFI decision file and the independently
/// staged kernel pair. The prospective bound decision is the one
/// already selected by Prepared; it is not an arbitrary new approval.
pub struct ArmEvidence<'a>{
    pub boot:&'a [u8],
    pub pair:&'a [u8],
    pub prepared:&'a Evidence<'a>,
    pub running:&'a Contenido,
}

impl<N:NvDigest,S:Slots> Inventory<'_,N,S>{
    /// Stage only the exact kernel named by the selected Prepared
    /// inventory, while the actual EFI decision is still closed.
    /// The pair of the immediately preceding transaction is replaced only
    /// when this inventory records it as closed with the outcome that the
    /// EFI decision still selects. Any other foreign pair is refused.
    ///
    /// The caller certifies source length, immutable source/ESP leases,
    /// physical placement and independent failure units for both EFI
    /// files. The read_boot callback observes the real decision file,
    /// not a copy supplied by the release publisher.
    pub fn stage_prepared_kernel<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,
        journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],initials:[[u8;32];4],
        evidence:&Evidence<'_>,running:&Contenido,
        decision_start:u64,pair_start:u64,failure_unit:u64,
        read_boot:impl FnMut()->Result<Vec<u8>,Error>,
        io:&mut impl kernel_pair::StageIo,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        source:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<kernel_pair::Record,Error>{
        let mut gate=PhysicalForward{retention,journals,initials};
        self.stage_prepared_kernel_with_evidence(reloc,pool,root,key,&mut gate,evidence,running,decision_start,pair_start,failure_unit,read_boot,io,read_installed,source)
    }

    pub fn stage_prepared_kernel_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut auxiliary::Auxiliary<'_,R,U>,
        evidence:&Evidence<'_>,running:&Contenido,
        decision_start:u64,pair_start:u64,failure_unit:u64,
        read_boot:impl FnMut()->Result<Vec<u8>,Error>,
        io:&mut impl kernel_pair::StageIo,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        source:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<kernel_pair::Record,Error>{
        self.stage_prepared_kernel_with_evidence(reloc,pool,root,key,retention,evidence,running,decision_start,pair_start,failure_unit,read_boot,io,read_installed,source)
    }

    fn stage_prepared_kernel_with_evidence<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl ForwardEvidence,
        evidence:&Evidence<'_>,running:&Contenido,
        decision_start:u64,pair_start:u64,failure_unit:u64,
        mut read_boot:impl FnMut()->Result<Vec<u8>,Error>,
        io:&mut impl kernel_pair::StageIo,
        mut read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        mut source:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<kernel_pair::Record,Error>{
        let result=(||{
            use soso_update_core::txn::bootrec::BootLayout;
            if decision_start%4096!=0 || pair_start%4096!=0 ||
                !BootLayout::Native.independent_slots(decision_start,failure_unit) ||
                !BootLayout::Native.independent_slots(pair_start,failure_unit){
                return Err(Error::Authentication);
            }
            let decision_end=decision_start.checked_add(BootLayout::Native.size() as u64)
                .ok_or(Error::InvalidContext)?;
            let pair_end=pair_start.checked_add(kernel_pair::IMAGE_SIZE as u64)
                .ok_or(Error::InvalidContext)?;
            if decision_start<pair_end && pair_start<decision_end{return Err(Error::Authentication);}
            let before=read_boot()?;
            let history=self.current(pool)?;
            let e=history.pending().ok_or(Error::Authentication)?;
            let selected=e.prepared.ok_or(Error::Authentication)?;
            if e.archive.is_some(){return Err(Error::Authentication);}
            retention.unused(pool,e)?;
            let (p,j)=self.observe_application(reloc,pool,root,key,retention,evidence,false)?;
            if p!=selected || root.current()?!=p.root{return Err(Error::Authentication);}
            let next=kernel_pair::Record::new(j.id,&j.version_nueva,&j.version_anterior,
                j.kernel_nuevo.clone().ok_or(Error::Authentication)?,
                j.kernel_anterior.clone().ok_or(Error::Authentication)?)
                .map_err(|_|Error::Authentication)?;
            next.validate_for(evidence.bound).map_err(|_|Error::Authentication)?;
            if running!=&next.old_kernel{return Err(Error::Authentication);}
            super::super::confirmation::measure(&next.old_kernel,&mut read_installed)?;
            // Reconstruct the exact authorized successor from the
            // closed decision. This is certification only, not a write.
            let slots=validate_floor(self.context.config.request,self.context.config.floor)?.slots();
            {
                let (mut device,mut authority)=reloc.attach_pooled(pool,root)?;
                let mut storage=Storage::attach_current(&mut device,&mut authority)?;
                let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
                let mut view=ReadView::open(&mut storage,&mut authority,key,identity,1,slots)
                    .map_err(|_|Error::Authentication)?;
                let base=alloc::format!("{BASE}/{}",evidence.bound.decision().dir);
                let mut read=|name:&str|view.ota_record(&alloc::format!("{base}/{name}"),MAX_RECORD)
                    .map_err(|_|Error::Authentication);
                let a=read("diario.0")?;let b=read("diario.1")?;
                let manifest=read(NATIVE_MANIFEST_NAME)?.ok_or(Error::Authentication)?;
                let publisher=read(NATIVE_RELEASE_METADATA_NAME)?.ok_or(Error::Authentication)?;
                let metadata=read(NATIVE_TRANSACTION_METADATA_NAME)?.ok_or(Error::Authentication)?;
                let plan=BoundPublication::prepare_arm_from_prepared(&before,[a.as_deref(),b.as_deref()],
                    &manifest,&publisher,evidence.bound.release_metadata_digest(),&metadata,
                    decision_start,failure_unit,p.decision).map_err(|_|Error::Authentication)?;
                if plan.prospective_record()!=evidence.bound || plan.journal()!=&j{
                    return Err(Error::Authentication);
                }
                let release=view.ota_record("/etc/soso-release",MAX_RECORD)
                    .map_err(|_|Error::Authentication)?.ok_or(Error::Authentication)?;
                let images=view.ota_inventory().map_err(|_|Error::Authentication)?;
                plan.certify_pair(&release,running,|path,max|match images.get(path){
                    None=>Ok(None),
                    Some(image) if image.content.size<=max=>Ok(Some(image.clone())),
                    _=>Err(()),
                }).map_err(|_|Error::Authentication)?;
            }
            if read_boot()?!=before || root.current()?!=p.root ||
                self.current(pool)?!=history{return Err(Error::Authentication);}
            let closed=match BoundBootRecord::pick(&before){
                Ok(b) if history.entries.iter().rev().nth(1).is_some_and(|old|
                    old.transaction.anchor.transaction==b.decision().id.0 &&
                    old.transaction.release==b.release_metadata_digest() &&
                    old.terminal.is_some_and(|t|matches!((t.outcome,b.decision().decision),
                        (Outcome::Confirmed,Decision::Confirmado)|(Outcome::Reverted,Decision::Revertido))))
                    =>Some(b),
                _=>None,
            };
            let read=|offset:u64,out:&mut [u8]|source(offset,out).map_err(|_|());
            match &closed{
                Some(b)=>kernel_pair::stage_successor(&next,b,io,read),
                None=>kernel_pair::stage_first(&next,io,read),
            }.map_err(|_|Error::Authentication)?;
            if kernel_pair::pick(&io.read_pair().map_err(|_|Error::Authentication)?)
                .map_err(|_|Error::Authentication)?!=next ||
                read_boot()?!=before{return Err(Error::Authentication);}
            super::super::confirmation::measure(&next.old_kernel,&mut read_installed)?;
            retention.unused(pool,e)?;
            if self.observe_application(reloc,pool,root,key,retention,evidence,false)?!=(p,j) ||
                self.current(pool)?!=history || root.current()?!=p.root{
                return Err(Error::Authentication);
            }
            Ok(next)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;io.fence_uncertain();}result
    }

    /// Initial arm under the exact selected preparation. No writes to
    /// the catalog, pair file or kernel payload: the current kernel
    /// must still be the old one and the staged pair must be Staged.
    /// Caller certifies exact file lengths/padding, ESP and slot
    /// geometry and holds exclusive leases throughout.
    pub fn publish_prepared_arm<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,
        journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],initials:[[u8;32];4],
        evidence:&ArmEvidence<'_>,start_bytes:u64,failure_unit:u64,io:&mut impl DecisionIo,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_staged:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<BoundBootRecord,Error>{
        let mut gate=PhysicalForward{retention,journals,initials};
        self.publish_prepared_arm_with_evidence(reloc,pool,root,key,&mut gate,evidence,start_bytes,failure_unit,io,read_installed,read_staged)
    }

    pub fn publish_prepared_arm_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut auxiliary::Auxiliary<'_,R,U>,
        evidence:&ArmEvidence<'_>,start_bytes:u64,failure_unit:u64,io:&mut impl DecisionIo,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_staged:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<BoundBootRecord,Error>{
        self.publish_prepared_arm_with_evidence(reloc,pool,root,key,retention,evidence,start_bytes,failure_unit,io,read_installed,read_staged)
    }

    fn publish_prepared_arm_with_evidence<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl ForwardEvidence,
        evidence:&ArmEvidence<'_>,start_bytes:u64,failure_unit:u64,io:&mut impl DecisionIo,
        mut read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        mut read_staged:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<BoundBootRecord,Error>{
        let result=(||{
            use soso_update_core::txn::bootrec::BootLayout;
            if start_bytes%4096!=0 || !BootLayout::Native.independent_slots(start_bytes,failure_unit){
                return Err(Error::Authentication);
            }
            let before=io.read_image().map_err(|_|Error::Authentication)?;
            if before!=evidence.boot{return Err(Error::Authentication);}
            let history=self.current(pool)?;
            let e=history.pending().ok_or(Error::Authentication)?;
            let selected=e.prepared.ok_or(Error::Authentication)?;
            if e.archive.is_some(){return Err(Error::Authentication);}
            retention.unused(pool,e)?;
            let (p,j)=self.observe_application(reloc,pool,root,key,retention,evidence.prepared,false)?;
            if p!=selected || root.current()?!=p.root{return Err(Error::Authentication);}
            let bound=evidence.prepared.bound;
            let pair=kernel_pair::pick(evidence.pair).map_err(|_|Error::Authentication)?;
            pair.validate_for(bound).map_err(|_|Error::Authentication)?;
            if pair.phase!=Phase::Staged || pair.seq!=1 ||
                j.kernel_anterior.as_ref()!=Some(&pair.old_kernel) ||
                j.kernel_nuevo.as_ref()!=Some(&pair.new_kernel) || evidence.running!=&pair.old_kernel{
                return Err(Error::Authentication);
            }
            super::super::confirmation::measure(&pair.old_kernel,&mut read_installed)?;
            super::super::confirmation::measure(&pair.new_kernel,&mut read_staged)?;
            let already=BoundBootRecord::pick(&before).is_ok_and(|r|&r==bound);
            if !already{
                let slots=validate_floor(self.context.config.request,self.context.config.floor)?.slots();
                let certified={
                    let (mut device,mut authority)=reloc.attach_pooled(pool,root)?;
                    let mut storage=Storage::attach_current(&mut device,&mut authority)?;
                    let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
                    let mut view=ReadView::open(&mut storage,&mut authority,key,identity,1,slots)
                        .map_err(|_|Error::Authentication)?;
                    let base=alloc::format!("{BASE}/{}",bound.decision().dir);
                    let mut read=|name:&str|view.ota_record(&alloc::format!("{base}/{name}"),MAX_RECORD)
                        .map_err(|_|Error::Authentication);
                    let a=read("diario.0")?;let b=read("diario.1")?;
                    let manifest=read(NATIVE_MANIFEST_NAME)?.ok_or(Error::Authentication)?;
                    let publisher=read(NATIVE_RELEASE_METADATA_NAME)?.ok_or(Error::Authentication)?;
                    let metadata=read(NATIVE_TRANSACTION_METADATA_NAME)?.ok_or(Error::Authentication)?;
                    let plan=BoundPublication::prepare_arm_from_prepared(&before,[a.as_deref(),b.as_deref()],
                        &manifest,&publisher,bound.release_metadata_digest(),&metadata,start_bytes,
                        failure_unit,p.decision).map_err(|_|Error::Authentication)?;
                    if plan.prospective_record()!=bound || plan.journal()!=&j{return Err(Error::Authentication);}
                    let release=view.ota_record("/etc/soso-release",MAX_RECORD)
                        .map_err(|_|Error::Authentication)?.ok_or(Error::Authentication)?;
                    let images=view.ota_inventory().map_err(|_|Error::Authentication)?;
                    plan.certify_pair(&release,evidence.running,|path,max|match images.get(path){
                        None=>Ok(None),
                        Some(image) if image.content.size<=max=>Ok(Some(image.clone())),
                        _=>Err(()),
                    }).map_err(|_|Error::Authentication)?
                };
                if root.current()?!=p.root || self.current(pool)?!=history{return Err(Error::Authentication);}
                BoundSession::default().publish(&certified,io).map_err(|_|Error::Authentication)?;
            }
            let after=io.read_image().map_err(|_|Error::Authentication)?;
            if BoundBootRecord::pick(&after).map_err(|_|Error::Authentication)?!=*bound ||
                (already && after!=before){return Err(Error::Authentication);}
            if self.observe_application(reloc,pool,root,key,retention,evidence.prepared,false)?!=(p,j){
                return Err(Error::Authentication);
            }
            super::super::confirmation::measure(&pair.old_kernel,&mut read_installed)?;
            super::super::confirmation::measure(&pair.new_kernel,&mut read_staged)?;
            retention.unused(pool,e)?;
            if self.current(pool)?!=history || root.current()?!=p.root{return Err(Error::Authentication);}
            Ok(bound.clone())
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;io.fence_uncertain();}result
    }


    /// Publish Probando only for the exact prepared inventory whose
    /// entire forward application has completed. After response loss,
    /// read the actual selected EFI image, reconstruct its Armado
    /// predecessor and reverify the same root; never rewrite a selected
    /// trial record or issue a launch token here.
    ///
    /// The caller must independently certify the file placement and
    /// failure unit and use a restricted, exclusive DecisionIo. The
    /// two read callbacks must refer to the current installed and
    /// retained kernel files of that same authenticated ESP. On any
    /// error the physical lease is fenced by the caller and DecisionIo.
    pub fn publish_prepared_trial<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,
        journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],initials:[[u8;32];4],
        evidence:&ApplyEvidence<'_>,start_bytes:u64,failure_unit:u64,
        io:&mut impl DecisionIo,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<BoundBootRecord,Error>{
        let mut gate=PhysicalForward{retention,journals,initials};
        self.publish_prepared_trial_with_evidence(reloc,pool,root,key,&mut gate,evidence,start_bytes,failure_unit,io,read_installed,read_retained)
    }

    pub fn publish_prepared_trial_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut auxiliary::Auxiliary<'_,R,U>,
        evidence:&ApplyEvidence<'_>,start_bytes:u64,failure_unit:u64,
        io:&mut impl DecisionIo,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<BoundBootRecord,Error>{
        self.publish_prepared_trial_with_evidence(reloc,pool,root,key,retention,evidence,start_bytes,failure_unit,io,read_installed,read_retained)
    }

    fn publish_prepared_trial_with_evidence<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl ForwardEvidence,
        evidence:&ApplyEvidence<'_>,start_bytes:u64,failure_unit:u64,
        io:&mut impl DecisionIo,
        mut read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        mut read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<BoundBootRecord,Error>{
        let result=(||{
            use soso_update_core::txn::bootrec::BootLayout;
            if start_bytes%4096!=0 || !BootLayout::Native.independent_slots(start_bytes,failure_unit){
                return Err(Error::Authentication);
            }
            let before=io.read_image().map_err(|_|Error::Authentication)?;
            if before!=evidence.boot{return Err(Error::Authentication);}
            let history=self.current(pool)?;
            let (live,j)=self.observe_forward(reloc,pool,root,key,retention,
                evidence,&mut read_installed,&mut read_retained,true)?;
            let current=BoundBootRecord::pick(&before).map_err(|_|Error::Authentication)?;
            if current.decision().decision==Decision::Probando{
                if io.read_image().map_err(|_|Error::Authentication)?!=before ||
                    root.current()?!=live || self.current(pool)?!=history{return Err(Error::Authentication);}
                return Ok(current);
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
                let plan=BoundPublication::prepare_trial(&before,[a.as_deref(),b.as_deref()],&current,
                    &manifest,&publisher,&metadata,start_bytes,failure_unit).map_err(|_|Error::Authentication)?;
                if plan.journal()!=&j{return Err(Error::Authentication);}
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
            let selected=ApplyEvidence{boot:&after,pair:evidence.pair,running:evidence.running,
                esp_guid:evidence.esp_guid,exclusion:evidence.exclusion};
            if self.observe_forward(reloc,pool,root,key,retention,
                &selected,&mut read_installed,&mut read_retained,true)?!=(live,j) ||
                self.current(pool)?!=history{return Err(Error::Authentication);}
            Ok(next)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;io.fence_uncertain();}result
    }
}
