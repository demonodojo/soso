//! Cold-entry routing for the selected Primary OTA inventory.
//! Deliberately not a boot permit, mount authorization, or health
//! accreditation. Each route requires the corresponding full EFI,
//! kernel, root, custody and transaction-authority verification.
//! No volatile trial permit survives this entry point.
use super::*;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Action{
    /// No transaction in history. Verify independently provisioned
    /// baseline and actual closed firmware before normal boot.
    VerifyBaseline,
    /// Begin/retention/staging may be interrupted. Never launch here.
    ResumePreparation,
    /// Prepared exists; reconcile actual EFI and application journal.
    ReconcileForward,
    /// Consumed trial without health. Never launch a second trial,
    /// even if the previous session identity is supplied externally.
    RequestReversal,
    /// Health is selected, but the root journal still needs its CAS.
    CompleteHealthyJournal,
    /// The possible next root must be fully authenticated before
    /// completing EFI/pair confirmation and inventory closure.
    VerifyHealthySuccessor,
    /// A selected archive blocks all forward application.
    ResumeReversal,
    /// A possible restored root; authenticate the independent receipt
    /// and coordinator before advancing the detached journal.
    VerifyRestoredSuccessor,
    /// Detached terminal journal selected; complete old-pair checks.
    CompleteReversal,
    /// Closed is historical evidence, not a normal mount/boot permit.
    VerifyClosed(Outcome),
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Status{
    pub root:RootPin,
    pub revision:u64,
    pub transaction:Option<[u8;32]>,
    pub action:Action,
}

pub(super) fn at_or_after(current:RootPin,floor:RootPin)->bool{
    current.device==floor.device && current.binding==floor.binding &&
        current.key_epoch==floor.key_epoch &&
        (current.generation>floor.generation || current==floor)
}
fn exact_successor(current:RootPin,prior:RootPin)->bool{
    at_or_after(current,prior) && prior.generation.checked_add(1)==Some(current.generation)
}
pub(super) fn route(history:&History,current:RootPin)->Result<Action,Error>{
    let Some(e)=history.entries.last()else{return Ok(Action::VerifyBaseline);};
    if let Some(end)=e.terminal{
        if !at_or_after(current,end.root){return Err(Error::Authentication);}
        return Ok(Action::VerifyClosed(end.outcome));
    }
    if let Some(j)=e.restored_journal{
        if current!=j.root{return Err(Error::Authentication);}
        return Ok(Action::CompleteReversal);
    }
    if let Some(a)=e.archive{
        return if current==a.predecessor{Ok(Action::ResumeReversal)}
            else if exact_successor(current,a.predecessor){Ok(Action::VerifyRestoredSuccessor)}
            else{Err(Error::Authentication)};
    }
    if let Some(t)=e.trial{
        return if e.health.is_some(){
            if current==t.root{Ok(Action::CompleteHealthyJournal)}
            else if exact_successor(current,t.root){Ok(Action::VerifyHealthySuccessor)}
            else{Err(Error::Authentication)}
        }else if current==t.root{Ok(Action::RequestReversal)}
        else{Err(Error::Authentication)};
    }
    let floor=e.prepared.map_or(e.transaction.anchor.root,|p|p.root);
    if !at_or_after(current,floor){return Err(Error::Authentication);}
    // Staging publishes a number of roots before Prepare is selected.
    // Once prepared, file/journal publications also advance the root.
    // Do not infer completion from generation arithmetic alone.
    Ok(if e.prepared.is_some(){Action::ReconcileForward}else{Action::ResumePreparation})
}

impl<N:NvDigest,S:Slots> Inventory<'_,N,S>{
    /// Reopen the independently selected inventory and live root under
    /// the authenticated pool/location leases. Return only a recovery
    /// route. A possible successor is not certified just because its
    /// generation is one higher: the corresponding receipt and full
    /// projection verification remain mandatory.
    pub fn recovery_status<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey)
        ->Result<Status,Error>{
        let result=(||{
            if reloc.config!=self.context.config ||
                reloc.journal.binding()!=self.context.location_binding{
                return Err(Error::Authentication);
            }
            let history=self.current(pool)?;
            let current=root.current()?;
            self.context.config.check_root(current)?;
            let action=route(&history,current)?;
            let transaction=history.entries.last().map(|e|e.transaction.anchor.transaction);
            let id=transaction.unwrap_or(self.context.baseline);
            let anchor=reloc.ota_anchor(pool,root,key,id,current)?;
            if history.entries.last().is_some_and(|e|anchor.location!=e.transaction.anchor.location){
                return Err(Error::Authentication);
            }
            if self.current(pool)?!=history || root.current()?!=current{return Err(Error::Authentication);}
            Ok(Status{root:current,revision:history.revision,transaction,action})
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }
}
