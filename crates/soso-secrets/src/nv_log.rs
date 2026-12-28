//! Independent TPM NV selector of the current incremental metadata bank.
extern crate alloc;
use crate::{digest,nv_checkpoint::{self,Checkpoint,Domain,NvDigest,Slots}};
use soso_storage_pool::commit::{CommitError,authenticated::delta::log::data::rotation::{BankAuthority,BankPin}};

pub struct Authority<'a,N,S>{journal:nv_checkpoint::Journal<'a,N,S>,binding:[u8;32],pool:[u8;32],fenced:bool}
impl<'a,N:NvDigest,S:Slots> Authority<'a,N,S>{
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,binding:[u8;32],pool:[u8;32])->Result<Self,CommitError>{
        if journal.domain()!=Domain::PoolLog || binding==[0;32] || pool==[0;32] ||
            binding==pool || journal.binding()==binding || journal.binding()==pool{return Err(CommitError::Corrupt);}
        Ok(Self{journal,binding,pool,fenced:false})
    }
    fn checkpoint(&self,pin:BankPin)->Result<Checkpoint,CommitError>{
        if pin.binding!=self.binding || pin.base.binding!=self.pool{return Err(CommitError::Conflict);}
        Ok(Checkpoint{revision:pin.revision,payload:pin.encode()?.to_vec()})
    }
    fn selected(&mut self)->Result<BankPin,CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let c=self.journal.current().map_err(|_|CommitError::Io)?;
        let pin=BankPin::decode(&c.payload)?;
        if self.checkpoint(pin)?!=c{return Err(CommitError::Corrupt);}Ok(pin)
    }
    /// Explicit provisioning after verifying the initial bank and map.
    pub fn initialize(&mut self,initial:[u8;32],authorized:[u8;32],pin:BankPin)->Result<(),CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let result=(||{
            let c=self.checkpoint(pin)?;
            if pin.revision!=1 || digest(&c.payload)!=authorized{return Err(CommitError::Conflict);}
            self.journal.initialize(initial,&c).map_err(|_|CommitError::Io)?;
            if self.selected()?!=pin{return Err(CommitError::Conflict);}Ok(())
        })();if result.is_err(){self.fenced=true;}result
    }
}
impl<N:NvDigest,S:Slots> BankAuthority for Authority<'_,N,S>{
    fn current(&mut self)->Result<BankPin,CommitError>{
        let result=self.selected();if result.is_err(){self.fenced=true;}result
    }
    fn compare_exchange(&mut self,old:BankPin,next:BankPin)->Result<(),CommitError>{
        let result=(||{
            if self.selected()?!=old || old.revision.checked_add(1)!=Some(next.revision) ||
                old.bank==next.bank || next.base.generation<old.base.generation ||
                (next.base.generation==old.base.generation && next.base!=old.base){return Err(CommitError::Conflict);}
            let a=self.checkpoint(old)?;let b=self.checkpoint(next)?;
            self.journal.compare_exchange(&a,&b).map_err(|_|CommitError::Io)?;
            if self.selected()?!=next{return Err(CommitError::Conflict);}Ok(())
        })();if result.is_err(){self.fenced=true;}result
    }
}
