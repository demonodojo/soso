//! Independent, experimental selector for the auxiliary extent index.
//! Domain::ExtentIndex cannot substitute for DynamicPool or PoolMap.
//! Geometry is provisioned out of band and checked by the common device
//! lease; distinct bindings do not alone prove distinct physical NV
//! indices. Provision through the independent TPM definitions validator.
extern crate alloc;
use crate::{digest,nv_checkpoint::{self,Checkpoint,Domain,NvDigest,Slots}};
use block_dev::Block;
use soso_storage_pool::commit::{CommitError,authenticated::{
    dynamic::LocationPin,extent_index::arena::{Geometry,IndexPin,IndexAuthority}
}};

pub struct Authority<'a,N,S>{
    journal:nv_checkpoint::Journal<'a,N,S>,geometry:Geometry,
    device:[u8;32],pool:[u8;32],start:u64,blocks:u64,fenced:bool,
}
impl<'a,N:NvDigest,S:Slots> Authority<'a,N,S>{
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,geometry:Geometry,source:LocationPin)
        ->Result<Self,CommitError>{
        geometry.check(source)?;
        let binding=journal.binding();
        if journal.domain()!=Domain::ExtentIndex || binding==source.device ||
            binding==source.map.binding || binding==[0;32]{return Err(CommitError::Conflict);}
        Ok(Self{journal,geometry,device:source.device,pool:source.map.binding,
            start:source.start,blocks:source.blocks,fenced:false})
    }
    fn checkpoint(&self,pin:IndexPin)->Result<Checkpoint,CommitError>{
        if pin.geometry!=self.geometry || pin.source.device!=self.device ||
            pin.source.map.binding!=self.pool || pin.source.start!=self.start ||
            pin.source.blocks!=self.blocks{return Err(CommitError::Conflict);}
        Ok(Checkpoint{revision:pin.revision,payload:pin.encode()?.to_vec()})
    }
    fn selected(&mut self)->Result<IndexPin,CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let c=self.journal.current().map_err(|_|CommitError::Io)?;
        let pin=IndexPin::decode(&c.payload)?;
        if self.checkpoint(pin)?!=c{return Err(CommitError::Corrupt);}
        Ok(pin)
    }
}
impl<N:NvDigest,S:Slots> IndexAuthority for Authority<'_,N,S>{
    fn binding(&self)->[u8;32]{self.journal.binding()}
    fn current(&mut self)->Result<IndexPin,CommitError>{
        let r=self.selected();if r.is_err(){self.fenced=true;}r
    }
    fn check_unused(&mut self,initial:[u8;32])->Result<(),CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let r=self.journal.check_unused(initial).map_err(|_|CommitError::Io);
        if r.is_err(){self.fenced=true;}r
    }
    fn initialize(&mut self,initial:[u8;32],pin:IndexPin)->Result<(),CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let result=(||{
            let c=self.checkpoint(pin)?;
            if c.revision!=1{return Err(CommitError::Conflict);}
            self.journal.initialize(initial,&c).map_err(|_|CommitError::Io)?;
            if self.selected()?!=pin{return Err(CommitError::Conflict);}
            Ok(())
        })();if result.is_err(){self.fenced=true;}result
    }
    fn compare_exchange(&mut self,old:IndexPin,next:IndexPin)->Result<(),CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let result=(||{
            old.successor(next)?;
            if self.selected()?!=old{return Err(CommitError::Conflict);}
            let a=self.checkpoint(old)?;let b=self.checkpoint(next)?;
            self.journal.compare_exchange(&a,&b).map_err(|_|CommitError::Io)?;
            if self.selected()?!=next{return Err(CommitError::Conflict);}
            Ok(())
        })();if result.is_err(){self.fenced=true;}result
    }
    fn sha256(&self,page:&Block)->[u8;32]{digest(page)}
    fn fence(&mut self){self.fenced=true;}
}
