//! Admission of one update before anything of it is staged.
//!
//! It registers the transaction and its attempt, captures the live root and
//! binds that copy to the inventory. Every step is a separate selection and
//! the next one is derived only from what is already selected, so after a cut
//! or a lost TPM response the same request continues where it stopped.
//!
//! The plans are approved here, in the session that previews them: the
//! authority is the caller, which must already hold the update permission, the
//! exclusive transaction lock and a quiet root. This is not a boot permit, and
//! it writes neither the live root nor any firmware decision.
use super::*;
use super::auxiliary::{Auxiliary,Identity};
use crate::encrypted_storage::pooled::primary_mount::ota::selector::SessionConsumer;
use soso_update_core::txn::TxnId;

#[derive(Clone,Copy,Debug)]
pub enum Request<'a>{
    /// The exact signed manifest, already verified by the caller, and the
    /// digest of its release metadata.
    Install{manifest:&'a [u8],release:[u8;32]},
    /// Before an ordinary mount: finish a capture which was interrupted,
    /// while the root is still the captured one. Nothing new is admitted.
    Resume,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Admission{
    /// Registered, with its copy. Staging may begin under this identity.
    Admitted{attempt:u64,transaction:[u8;32]},
    /// An interrupted capture is complete.
    Resumed{transaction:[u8;32]},
    /// No capture was left incomplete.
    Idle,
    /// Another transaction is open, or this one is past its staging.
    Busy{transaction:[u8;32]},
    /// This release is already the last one confirmed.
    Installed{transaction:[u8;32]},
}
pub struct Coordinator<'a>{
    request:Request<'a>,
    copy_memory_bytes:usize,
}
impl<'a> Coordinator<'a>{
    pub fn new(request:Request<'a>,copy_memory_bytes:usize)->Result<Self,Error>{
        if let Request::Install{manifest,release}=request{
            if manifest.is_empty() || release==[0;32]{return Err(Error::InvalidContext);}
        }
        Ok(Self{request,copy_memory_bytes})
    }

    /// Complete the capture of the selected pending transaction.
    fn capture<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots,
        R:NvDigest,U:Slots>(&self,inventory:&mut Inventory<'_,N,S>,
        location:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,
        selector:&mut Auxiliary<'_,R,U>,key:&DataKey,e:&Entry)->Result<(),Error>{
        let anchor=e.transaction.anchor;
        let id=Identity::new(anchor,e.transaction.release)?;
        if let Some(record)=e.retained{
            // Staging may already have advanced the live root.
            if selector.verify_forward(&inventory.context,e,location,pool,root,key)?!=record{
                return Err(Error::Authentication);
            }
            return Ok(());
        }
        if !selector.enrolled(pool,id)?{
            let (plan,approved)=selector.preview_enrollment(pool,inventory,id)?;
            selector.select_enrollment(pool,inventory,id,plan,approved)?;
        }
        let record=selector.stage_retention(inventory,location,pool,root,key,id,
            anchor.commitment()?,self.copy_memory_bytes)?;
        if selector.observe(pool,id,Domain::OtaRetention)?.checkpoint.is_none(){
            let (plan,approved)=selector.preview_retention(inventory,location,pool,root,key,id,record)?;
            selector.select_retention(inventory,location,pool,root,key,id,record,plan,approved)?;
        }
        let (plan,approved)=inventory.preview(pool,Transition::BindRetention(record))?;
        selector.bind_retention(inventory,location,pool,root,key,id,record,plan,approved)?;
        Ok(())
    }
}
fn staging(e:&Entry)->bool{
    e.prepared.is_none() && e.archive.is_none() && e.trial.is_none() && e.terminal.is_none()
}
impl SessionConsumer for Coordinator<'_>{
    type Output=Admission;
    fn consume<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots,
        R:NvDigest,U:Slots>(&mut self,inventory:&mut Inventory<'_,N,S>,
        location:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,
        selector:&mut Auxiliary<'_,R,U>,key:&DataKey)->Result<Admission,Error>{
        let history=inventory.current(pool)?;
        let (manifest,release)=match self.request{
            Request::Resume=>return match history.pending(){
                Some(e) if staging(e)=>{
                    self.capture(inventory,location,pool,root,selector,key,e)?;
                    Ok(Admission::Resumed{transaction:e.transaction.anchor.transaction})
                },
                _=>Ok(Admission::Idle),
            },
            Request::Install{manifest,release}=>(manifest,release),
        };
        if let Some(e)=history.pending(){
            let transaction=e.transaction.anchor.transaction;
            let closed=&history.entries[..history.entries.len()-1];
            let (attempt,id)=preparation::next_attempt(closed,manifest);
            if id.0!=transaction || e.transaction.release!=release || !staging(e){
                return Ok(Admission::Busy{transaction});
            }
            self.capture(inventory,location,pool,root,selector,key,e)?;
            return Ok(Admission::Admitted{attempt,transaction});
        }
        let (attempt,id)=preparation::next_attempt(&history.entries,manifest);
        if let (Some(e),Some(previous))=(history.entries.last(),attempt.checked_sub(1)){
            let transaction=e.transaction.anchor.transaction;
            if transaction==TxnId::for_attempt(manifest,previous).0 &&
                e.terminal.is_some_and(|t|t.outcome==Outcome::Confirmed){
                return Ok(Admission::Installed{transaction});
            }
        }
        let live=root.current()?;
        let anchor=location.ota_anchor(pool,root,key,id.0,live)?;
        let transaction=Transaction{anchor,release,
            authorities:selector.authorities(Identity::new(anchor,release)?)?};
        let (plan,approved)=inventory.preview(pool,Transition::Begin(transaction))?;
        let history=inventory.publish(location,pool,root,key,Transition::Begin(transaction),plan,approved)?;
        let e=history.pending().filter(|e|e.transaction==transaction).ok_or(Error::Authentication)?;
        self.capture(inventory,location,pool,root,selector,key,e)?;
        Ok(Admission::Admitted{attempt,transaction:id.0})
    }
}
