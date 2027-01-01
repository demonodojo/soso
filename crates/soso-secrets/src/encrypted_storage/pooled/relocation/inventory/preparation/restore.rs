//! Root-only restore through the single auxiliary selector.
//!
//! Order: coordinator intent, staged graph, restore receipt, root CAS,
//! coordinator progress. The physical path writes its receipt from inside
//! the root CAS; here the receipt needs the pool, so the graph is staged
//! first and selected from the receipt, as after a power cut. Each record
//! has its own approval. No EFI write, kernel change or boot permit.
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
}
struct Progress{
    history:History,
    id:Identity,
    record:RetainedRoot,
    predecessor:RootPin,
    live:RootPin,
    intent:Checkpoint,
    stage:Option<Stage>,
    coordinator:Observation,
    receipt:Option<RestoreReceipt>,
}

impl<N:NvDigest,S:Slots> Inventory<'_,N,S>{
    fn restore_progress<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32])->Result<Progress,Error>{
        let config=self.context.config;
        let history=self.current(pool)?;
        let e=*history.pending().ok_or(Error::Authentication)?;
        let t=e.transaction;
        let predecessor=e.archive.ok_or(Error::Authentication)?.predecessor;
        if binding.transaction_id()!=t.anchor.transaction || binding.release_digest()!=t.release{
            return Err(Error::Authentication);
        }
        archive::check_binding(&self.context,pool,key,&e,binding,false)?;
        let record=auxiliary.verify_restore(&self.context,&e,reloc,pool,root,key)?;
        let id=Identity::new(t.anchor,t.release)?;
        let recorded=auxiliary.observe(pool,id,Domain::OtaRestore)?;
        let coordinator=auxiliary.observe(pool,id,Domain::OtaCoordinator)?;
        if binding.authorize(record,config,predecessor,recorded.pin.binding)?!=approval{
            return Err(Error::Authentication);
        }
        let intent=coordinator::logical_intent(config,&LogicalBindings{receipt:recorded.pin.binding,
            coordinator:coordinator.pin.binding,retention:t.authorities[0],
            location:self.context.location_binding},predecessor,binding,approval)?;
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
        Ok(Progress{history,id,record,predecessor,live,intent,stage,coordinator,receipt})
    }

    fn check_restore_receipt(config:Config,record:RetainedRoot,predecessor:RootPin,binding:&Binding,
        r:RestoreReceipt)->Result<(),Error>{
        if r.retained!=digest(&record.checkpoint(config,record.anchor.transaction)?.payload) ||
            r.kernel!=binding.commitment() || r.predecessor!=predecessor{return Err(Error::Authentication);}
        Ok(())
    }

    fn restore_change<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32],step:Step)
        ->Result<auxiliary::Change,Error>{
        let config=self.context.config;
        let p=self.restore_progress(reloc,pool,root,key,auxiliary,binding,approval)?;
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
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32],step:Step)
        ->Result<(Plan,[u8;32]),Error>{
        let result=(||{
            let change=self.restore_change(reloc,pool,root,key,auxiliary,binding,approval,step)?;
            auxiliary.preview(pool,self,&change)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Select exactly the approved record. After a lost response the
    /// same plan is recognised as selected and nothing is written.
    pub fn select_restore_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,binding:&Binding,approval:[u8;32],step:Step,
        plan:Plan,authorized:[u8;32])->Result<(),Error>{
        let result=(||{
            let change=self.restore_change(reloc,pool,root,key,auxiliary,binding,approval,step)?;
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
            let p=self.restore_progress(reloc,pool,root,key,auxiliary,binding,approval)?;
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
            let p=self.restore_progress(reloc,pool,root,key,auxiliary,binding,approval)?;
            let r=p.receipt.ok_or(Error::Authentication)?;
            if p.live==r.predecessor{
                receipt::staged_successor(self.context.config,reloc,pool,root,key,r,true,||Ok(()))?;
            }
            self.verify_live(reloc,pool,root,key)?;
            let after=self.restore_progress(reloc,pool,root,key,auxiliary,binding,approval)?;
            if after.live!=r.successor || after.receipt!=Some(r) || after.history!=p.history{
                return Err(Error::Authentication);
            }
            Ok(r)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }
}
