//! Reversal through the single auxiliary selector, after its request.
//!
//! Order: coordinator intent, staged graph, restore receipt, root CAS,
//! RootPublished; UEFI restores the old kernel; KernelMeasured, detached
//! terminal journal, PairVerified, EFI Revertido, inventory close.
//!
//! The physical path writes its receipt from inside the root CAS; here the
//! receipt needs the pool, so the graph is staged first and selected from
//! the receipt, as after a power cut. Each record has its own approval.
//! The only EFI write is the terminal decision, by
//! the shared writer in `archive`. No kernel change, boot permit or reclaim.
use super::*;
use super::super::auxiliary::{Auxiliary,Identity,Observation,Plan};
use super::super::super::retention::{RestoreReceipt,receipt,
    a2::{Binding,Recovery,coordinator::{self,LogicalBindings,Stage}}};

/// Next logical record to select.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Step{
    /// Coordinator intent, before the destination catalog is touched.
    Intent,
    /// Receipt of the exact staged graph, before the root changes.
    Receipt(RestoreReceipt),
    /// Coordinator progress, once the restored root is live.
    RootPublished,
    /// The old kernel is installed and measured; the journal is not done.
    KernelMeasured,
    /// Restored root, old kernel and selected terminal journal agree.
    PairVerified,
}
struct Progress{
    history:History,
    entry:Entry,
    ids:LogicalBindings,
    id:Identity,
    record:RetainedRoot,
    predecessor:RootPin,
    live:RootPin,
    intent:Checkpoint,
    stage:Option<Stage>,
    coordinator:Observation,
    receipt:Option<RestoreReceipt>,
}

pub(super) struct MultiplexedReversal<'a,'r,R:NvDigest,U:Slots>(pub(super) &'a mut Auxiliary<'r,R,U>);
impl<R:NvDigest,U:Slots> archive::TerminalEvidence for MultiplexedReversal<'_,'_,R,U>{
    fn pair_verified<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots>(
        &mut self,inventory:&mut Inventory<'_,N,S>,reloc:&mut Relocation<'_,M,T>,pool:&mut P,
        root:&mut A,key:&DataKey,binding:&Binding,approval:[u8;32],
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<RootPin,Error>{
        let (p,_)=inventory.measured_pair(reloc,pool,root,key,self.0,binding,approval,read_installed)?;
        if p.entry.restored_journal.is_none() || p.stage!=Some(Stage::PairVerified){
            return Err(Error::Authentication);
        }
        Ok(p.live)
    }
    fn reverted<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots>(
        &mut self,inventory:&mut Inventory<'_,N,S>,reloc:&mut Relocation<'_,M,T>,pool:&mut P,
        root:&mut A,key:&DataKey,_predecessor:RootPin,binding:&Binding,approval:[u8;32],
        exclusion:[u8;32],read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<(),Error>{
        inventory.verified_reversal_multiplexed(reloc,pool,root,key,self.0,binding,approval,
            exclusion,read_installed).map(|_|())
    }
}

impl<N:NvDigest,S:Slots> Inventory<'_,N,S>{
    fn restore_progress<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32],reverting:bool)
        ->Result<Progress,Error>{
        let config=self.context.config;
        let history=self.current(pool)?;
        // Only the reverting phases may read back an already closed entry.
        let selected=if reverting{history.entries.last()}else{history.pending()};
        let e=*selected.ok_or(Error::Authentication)?;
        let completed=e.restored_journal.is_some();
        let t=e.transaction;
        let predecessor=e.archive.ok_or(Error::Authentication)?.predecessor;
        if binding.transaction_id()!=t.anchor.transaction || binding.release_digest()!=t.release{
            return Err(Error::Authentication);
        }
        archive::check_binding(&self.context,pool,key,&e,binding,completed)?;
        let record=auxiliary.verify_restore(&self.context,&e,reloc,pool,root,key,reverting)?;
        let id=Identity::new(t.anchor,t.release)?;
        let recorded=auxiliary.observe(pool,id,Domain::OtaRestore)?;
        let coordinator=auxiliary.observe(pool,id,Domain::OtaCoordinator)?;
        if binding.authorize(record,config,predecessor,recorded.pin.binding)?!=approval{
            return Err(Error::Authentication);
        }
        let ids=LogicalBindings{receipt:recorded.pin.binding,
            coordinator:coordinator.pin.binding,retention:t.authorities[0],
            location:self.context.location_binding};
        let intent=coordinator::logical_intent(config,&ids,predecessor,binding,approval,completed)?;
        let stage=coordinator.checkpoint.as_ref()
            .map(|c|coordinator::logical_stage(config,c,&intent)).transpose()?;
        let receipt=recorded.checkpoint.as_ref()
            .map(|c|RestoreReceipt::decode(config,c,approval)).transpose()?;
        let live=root.current()?;
        // A receipt exists only under an intent, and a later root only
        // under the receipt that names it.
        if (receipt.is_some() && stage.is_none()) ||
            (stage.is_some_and(|s|s>Stage::Intent) && receipt.is_none_or(|r|r.successor!=live)) ||
            (live!=predecessor && receipt.is_none_or(|r|r.successor!=live)){
            return Err(Error::Authentication);
        }
        if let Some(r)=receipt{Self::check_restore_receipt(config,record,predecessor,binding,r)?;}
        Ok(Progress{history,entry:e,ids,id,record,predecessor,live,intent,stage,coordinator,receipt})
    }

    /// Fresh evidence of the restored root under its receipt and of the
    /// installed old kernel, with the terminal journal they justify.
    fn measured_pair<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32],
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<(Progress,RestoredJournal),Error>{
        let p=self.restore_progress(reloc,pool,root,key,auxiliary,binding,approval,true)?;
        // The coordinator must already know the root, and a terminal
        // journal is only ever selected after KernelMeasured.
        let floor=if p.entry.restored_journal.is_some(){Stage::KernelMeasured}else{Stage::RootPublished};
        if p.receipt.is_none_or(|r|r.successor!=p.live) || p.stage.is_none_or(|s|s<floor){
            return Err(Error::Authentication);
        }
        self.verify_live(reloc,pool,root,key)?;
        coordinator::logical_kernel(binding,read_installed)?;
        let journal=RestoredJournal{root:p.live,
            digest:archive::completed_digest(&self.context,pool,key,&p.entry)?};
        if p.entry.restored_journal.is_some_and(|old|old!=journal) ||
            self.current(pool)?!=p.history || root.current()?!=p.live{return Err(Error::Authentication);}
        Ok((p,journal))
    }

    fn check_restore_receipt(config:Config,record:RetainedRoot,predecessor:RootPin,binding:&Binding,
        r:RestoreReceipt)->Result<(),Error>{
        if r.retained!=digest(&record.checkpoint(config,record.anchor.transaction)?.payload) ||
            r.kernel!=binding.commitment() || r.predecessor!=predecessor{return Err(Error::Authentication);}
        Ok(())
    }

    fn restore_change<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32],step:Step,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<auxiliary::Change,Error>{
        let config=self.context.config;
        let p=if matches!(step,Step::KernelMeasured|Step::PairVerified){
            self.measured_pair(reloc,pool,root,key,auxiliary,binding,approval,read_installed)?.0
        }else{
            self.restore_progress(reloc,pool,root,key,auxiliary,binding,approval,false)?
        };
        if p.entry.terminal.is_some(){return Err(Error::Authentication);}
        let (domain,next)=match step{
            Step::Intent=>{
                if p.receipt.is_some() || p.live!=p.predecessor ||
                    p.stage.is_some_and(|s|s!=Stage::Intent){return Err(Error::Authentication);}
                (Domain::OtaCoordinator,p.intent)
            },
            Step::Receipt(r)=>{
                if p.stage!=Some(Stage::Intent) || p.live!=p.predecessor ||
                    p.receipt.is_some_and(|old|old!=r){return Err(Error::Authentication);}
                Self::check_restore_receipt(config,p.record,p.predecessor,binding,r)?;
                receipt::staged_successor(config,reloc,pool,root,key,r,false,||Ok(()))?;
                (Domain::OtaRestore,r.checkpoint(config,approval)?)
            },
            Step::RootPublished=>{
                let r=p.receipt.ok_or(Error::Authentication)?;
                if p.live!=r.successor || p.stage.is_none_or(|s|s>Stage::RootPublished){
                    return Err(Error::Authentication);
                }
                self.verify_live(reloc,pool,root,key)?;
                let selected=p.coordinator.checkpoint.ok_or(Error::Authentication)?;
                (Domain::OtaCoordinator,coordinator::logical_observe(config,&selected,&p.intent,
                    Recovery::RestoreKernel{root:r.successor})?)
            },
            Step::KernelMeasured|Step::PairVerified=>{
                // The stage itself, or its retry after a lost response.
                let paired=step==Step::PairVerified;
                let (from,to)=if paired{(Stage::KernelMeasured,Stage::PairVerified)}
                    else{(Stage::RootPublished,Stage::KernelMeasured)};
                if p.entry.restored_journal.is_some()!=paired ||
                    p.stage.is_none_or(|s|s!=from && s!=to){return Err(Error::Authentication);}
                let observed=if paired{Recovery::OldPairVerified{root:p.live}}
                    else{Recovery::FinishJournal{root:p.live}};
                let selected=p.coordinator.checkpoint.ok_or(Error::Authentication)?;
                (Domain::OtaCoordinator,coordinator::logical_observe(config,&selected,&p.intent,observed)?)
            },
        };
        let change=auxiliary.advance_to(pool,p.id,domain,next)?;
        if self.current(pool)?!=p.history || root.current()?!=p.live{return Err(Error::Authentication);}
        Ok(change)
    }

    fn verify_live<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(&self,
        reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey)->Result<(),Error>{
        let config=self.context.config;
        let (mut device,mut authority)=reloc.attach_pooled(pool,root)?;
        let mut storage=Storage::attach_current(&mut device,&mut authority)?;
        storage.verify_current(key,validate_floor(config.request,config.floor)?.slots())?;
        Ok(())
    }

    /// Read-only plan of one record, for independent approval.
    pub fn preview_restore_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32],step:Step,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<(Plan,[u8;32]),Error>{
        let result=(||{
            let change=self.restore_change(reloc,pool,root,key,auxiliary,binding,approval,step,read_installed)?;
            auxiliary.preview(pool,self,&change)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Select exactly the approved record. After a lost response the
    /// same plan is recognised as selected and nothing is written.
    pub fn select_restore_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32],step:Step,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        plan:Plan,authorized:[u8;32])->Result<(),Error>{
        let result=(||{
            let change=self.restore_change(reloc,pool,root,key,auxiliary,binding,approval,step,read_installed)?;
            auxiliary.publish(pool,self,&change,plan,authorized)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Write the restored catalog without selecting it. A receipt already
    /// selected is returned as is: its graph is never staged again.
    pub fn stage_restore_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32])->Result<RestoreReceipt,Error>{
        let result=(||{
            let p=self.restore_progress(reloc,pool,root,key,auxiliary,binding,approval,false)?;
            if let Some(r)=p.receipt{return Ok(r);}
            if p.stage!=Some(Stage::Intent) || p.live!=p.predecessor{return Err(Error::Authentication);}
            let r=receipt::stage_recorded_restore(self.context.config,p.record,reloc,pool,root,key,
                p.predecessor,binding.commitment())?;
            if self.current(pool)?!=p.history{return Err(Error::Authentication);}
            Ok(r)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Select the staged root named by the selected receipt. Repeating it
    /// after a lost response only verifies the live graph.
    pub fn publish_restored_root_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32])->Result<RestoreReceipt,Error>{
        let result=(||{
            let p=self.restore_progress(reloc,pool,root,key,auxiliary,binding,approval,false)?;
            let r=p.receipt.ok_or(Error::Authentication)?;
            if p.live==r.predecessor{
                receipt::staged_successor(self.context.config,reloc,pool,root,key,r,true,||Ok(()))?;
            }
            self.verify_live(reloc,pool,root,key)?;
            let after=self.restore_progress(reloc,pool,root,key,auxiliary,binding,approval,false)?;
            if after.live!=r.successor || after.receipt!=Some(r) || after.history!=p.history{
                return Err(Error::Authentication);
            }
            Ok(r)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Terminal journal to select outside the restored root. Requires
    /// KernelMeasured; grants neither PairVerified nor an EFI write.
    pub fn verified_restored_journal_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32],
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<RestoredJournal,Error>{
        let result=(||{
            let (p,journal)=self.measured_pair(reloc,pool,root,key,auxiliary,binding,approval,read_installed)?;
            if p.entry.terminal.is_some() || p.stage.is_none_or(|s|s<Stage::KernelMeasured){
                return Err(Error::Authentication);
            }
            Ok(journal)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }
    pub fn publish_restored_journal_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32],
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        let journal=self.verified_restored_journal_multiplexed(reloc,pool,root,key,auxiliary,
            binding,approval,read_installed)?;
        self.publish_inner(reloc,pool,root,key,Transition::RecordRestored(journal),plan,authorized)
    }

    /// Terminal transition from the EFI Revertido decision read back, the
    /// restored root, the measured kernel and the selected records. Also
    /// verifies an already closed entry. Nothing is retired here.
    pub fn verified_reversal_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32],
        exclusion:[u8;32],read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<Transition,Error>{
        let result=(||{
            let (p,_)=self.measured_pair(reloc,pool,root,key,auxiliary,binding,approval,read_installed)?;
            let prepared=p.entry.prepared.ok_or(Error::Authentication)?;
            if p.entry.restored_journal.is_none() || p.stage!=Some(Stage::PairVerified) ||
                exclusion!=prepared.exclusion || p.predecessor.generation<prepared.root.generation ||
                (p.predecessor.generation==prepared.root.generation && p.predecessor!=prepared.root){
                return Err(Error::Authentication);
            }
            binding.prepared_arm(prepared.decision)?;
            let config=self.context.config;
            let transaction=p.entry.transaction.anchor.transaction;
            let receipt=p.receipt.ok_or(Error::Authentication)?.checkpoint(config,approval)?;
            let evidence=coordinator::logical_reverted(config,&p.ids,binding,exclusion,
                p.coordinator.checkpoint.as_ref().ok_or(Error::Authentication)?,&receipt,
                &p.record.checkpoint(config,transaction)?)?;
            let terminal=Terminal{outcome:Outcome::Reverted,root:p.live,evidence};
            if p.entry.terminal.is_some_and(|old|old!=terminal){return Err(Error::Authentication);}
            Ok(Transition::Close{transaction,terminal})
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }
    pub fn close_reverted_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32],
        exclusion:[u8;32],read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        let transition=self.verified_reversal_multiplexed(reloc,pool,root,key,auxiliary,binding,
            approval,exclusion,read_installed)?;
        self.publish_inner(reloc,pool,root,key,transition,plan,authorized)
    }
}
