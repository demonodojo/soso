//! Independent NV checkpoint for the explicitly provisioned dynamic
//! shadow-map profile. Not interchangeable with PoolMap or PoolLog.
extern crate alloc;
use crate::{digest,nv_checkpoint::{self,Checkpoint,Domain,NvDigest,Slots}};
use soso_storage_pool::commit::{CommitError,authenticated::dynamic::{LocationAuthority,LocationPin,
    primary::{PrimaryAuthority,PrimaryPin}}};

/// Exact format selected by the single authenticated NV journal.
/// This is not a fallback from a failed disk reconstruction.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum SelectedMap{Dynamic(LocationPin),Primary(PrimaryPin)}

pub struct Authority<'a,N,S>{
    journal:nv_checkpoint::Journal<'a,N,S>,device:[u8;32],pool:[u8;32],
    start:u64,blocks:u64,fenced:bool,
}
impl<'a,N:NvDigest,S:Slots> Authority<'a,N,S>{
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,device:[u8;32],pool:[u8;32],
        start:u64,blocks:u64)->Result<Self,CommitError>{
        if journal.domain()!=Domain::DynamicPool || device==[0;32] || pool==[0;32] ||
            device==pool || journal.binding()==device || journal.binding()==pool ||
            blocks==0 || start.checked_add(blocks).is_none(){
            return Err(CommitError::Geometry);
        }
        Ok(Self{journal,device,pool,start,blocks,fenced:false})
    }
    fn checkpoint(&self,pin:LocationPin)->Result<Checkpoint,CommitError>{
        if pin.device!=self.device || pin.map.binding!=self.pool ||
            pin.start!=self.start || pin.blocks!=self.blocks{return Err(CommitError::Conflict);}
        Ok(Checkpoint{revision:pin.map.generation,payload:pin.encode()?.to_vec()})
    }
    fn selected(&mut self)->Result<LocationPin,CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let c=self.journal.current().map_err(|_|CommitError::Io)?;
        let pin=LocationPin::decode(&c.payload)?;
        if self.checkpoint(pin)?!=c{return Err(CommitError::Corrupt);}Ok(pin)
    }
    fn primary_checkpoint(&self,pin:PrimaryPin)->Result<Checkpoint,CommitError>{
        if pin.device!=self.device || pin.pool!=self.pool || pin.start!=self.start || pin.blocks!=self.blocks{
            return Err(CommitError::Conflict);
        }
        Ok(Checkpoint{revision:pin.generation,payload:pin.encode()?.to_vec()})
    }
    fn selected_primary(&mut self)->Result<PrimaryPin,CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let c=self.journal.current().map_err(|_|CommitError::Io)?;
        let pin=PrimaryPin::decode(&c.payload)?;
        if self.primary_checkpoint(pin)?!=c{return Err(CommitError::Corrupt);}Ok(pin)
    }
    /// Classify the authenticated checkpoint payload, before opening
    /// either format. Reject invalid or ambiguous payloads, and never
    /// infer a format from unselected disk pages or a failed mount.
    pub fn selected_map(&mut self)->Result<SelectedMap,CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let result=(||{
            let c=self.journal.current().map_err(|_|CommitError::Io)?;
            match (LocationPin::decode(&c.payload),PrimaryPin::decode(&c.payload)){
                (Ok(pin),Err(_)) if self.checkpoint(pin)?==c=>Ok(SelectedMap::Dynamic(pin)),
                (Err(_),Ok(pin)) if self.primary_checkpoint(pin)?==c=>Ok(SelectedMap::Primary(pin)),
                _=>Err(CommitError::Corrupt),
            }
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Explicit genesis. The caller first verifies the independent
    /// unused digest and stages the exact authorized map under its lease.
    pub fn check_unused(&mut self,initial:[u8;32])->Result<(),CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let r=self.journal.check_unused(initial).map_err(|_|CommitError::Io);
        if r.is_err(){self.fenced=true;}r
    }
    /// One explicit provisioning operation. Reject unauthorized pin or
    /// already-used NV before the first map write. A failed stage or
    /// ambiguous initialization fences the authority; no automatic retry.
    pub fn initialize_on_device<D:block_dev::BlockDevice>(&mut self,dev:&mut D,
        initial:[u8;32],authorized:[u8;32],pin:LocationPin,
        allocator:&soso_storage_pool::Allocator)->Result<(),CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let result=(||{
            let c=self.checkpoint(pin)?;
            if c.revision!=1 || digest(&c.payload)!=authorized ||
                soso_storage_pool::commit::authenticated::dynamic::initial_pin(
                    self,self.device,self.pool,allocator)?!=pin{
                return Err(CommitError::Conflict);
            }
            self.check_unused(initial)?;
            soso_storage_pool::commit::authenticated::dynamic::seed(dev,self,pin,allocator)?;
            self.initialize(initial,authorized,pin)
        })();if result.is_err(){self.fenced=true;}result
    }
    /// Resume only the independently authorized generation-one map.
    /// An unused selector permits staging blank pages or preserving exact
    /// genesis pages. An already selected genesis is verified read-only;
    /// missing bytes or a different (including Primary) pin are errors.
    /// Never reset NV or infer an authorization from target bytes.
    pub fn resume_initial_on_device<D:block_dev::BlockDevice>(&mut self,dev:&mut D,
        initial:[u8;32],authorized:[u8;32],pin:LocationPin,
        allocator:&soso_storage_pool::Allocator)->Result<(),CommitError>{
        use soso_storage_pool::commit::authenticated::dynamic;
        if self.fenced{return Err(CommitError::Poisoned);}
        let result=(||{
            let expected=self.checkpoint(pin)?;
            if expected.revision!=1 || digest(&expected.payload)!=authorized ||
                dynamic::initial_pin(self,self.device,self.pool,allocator)?!=pin{
                return Err(CommitError::Conflict);
            }
            match self.journal.current_or_unused(initial).map_err(|_|CommitError::Io)?{
                None=>{
                    dynamic::resume_seed(dev,self,pin,allocator)?;
                    self.initialize(initial,authorized,pin)?;
                },
                Some(current)=>{
                    if current!=expected{return Err(CommitError::Conflict);}
                    dynamic::verify_seed(dev,self,pin,allocator)?;
                    if self.selected()?!=pin{return Err(CommitError::Conflict);}
                },
            }
            Ok(())
        })();
        if result.is_err(){self.fenced=true;}result
    }
    pub fn initialize(&mut self,initial:[u8;32],authorized:[u8;32],pin:LocationPin)
        ->Result<(),CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let result=(||{
            let c=self.checkpoint(pin)?;
            if c.revision!=1 || digest(&c.payload)!=authorized{return Err(CommitError::Conflict);}
            self.journal.initialize(initial,&c).map_err(|_|CommitError::Io)?;
            if self.selected()?!=pin{return Err(CommitError::Conflict);}Ok(())
        })();if result.is_err(){self.fenced=true;}result
    }
}
impl<N:NvDigest,S:Slots> LocationAuthority for Authority<'_,N,S>{
    fn checkpoint_binding(&self)->Option<[u8;32]>{Some(self.journal.binding())}
    fn current(&mut self)->Result<LocationPin,CommitError>{
        let r=self.selected();if r.is_err(){self.fenced=true;}r
    }
    fn compare_exchange(&mut self,old:LocationPin,next:LocationPin)->Result<(),CommitError>{
        let r=(||{
            old.successor(next)?;
            if self.selected()?!=old{return Err(CommitError::Conflict);}
            let a=self.checkpoint(old)?;let b=self.checkpoint(next)?;
            self.journal.compare_exchange(&a,&b).map_err(|_|CommitError::Io)?;
            if self.selected()?!=next{return Err(CommitError::Conflict);}Ok(())
        })();if r.is_err(){self.fenced=true;}r
    }
    fn sha256(&self,bytes:&[u8])->[u8;32]{digest(bytes)}
    fn sha256_image(&self,a:&soso_storage_pool::Allocator,generation:u64,capacity:usize)
        ->Result<[u8;32],soso_storage_pool::image::ImageError>{
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        soso_storage_pool::image::encode_to(a,generation,capacity,|part|h.update(part))?;
        Ok(h.finalize().into())
    }
}


// One irreversible, explicit format transition under the SAME journal.
// LocationAuthority::current continues to reject SOSPXP01; no fallback
// to the retained old disk pages after the new NV revision is selected.
impl<N:NvDigest,S:Slots> PrimaryAuthority for Authority<'_,N,S>{
    fn current_primary(&mut self)->Result<PrimaryPin,CommitError>{
        let r=self.selected_primary();if r.is_err(){self.fenced=true;}r
    }
    fn compare_exchange_primary(&mut self,old:LocationPin,next:PrimaryPin)->Result<(),CommitError>{
        let r=(||{
            next.check_migration(old,self)?;
            if self.selected()?!=old{return Err(CommitError::Conflict);}
            let a=self.checkpoint(old)?;let b=self.primary_checkpoint(next)?;
            self.journal.compare_exchange(&a,&b).map_err(|_|CommitError::Io)?;
            if self.selected_primary()?!=next{return Err(CommitError::Conflict);}Ok(())
        })();if r.is_err(){self.fenced=true;}r
    }
    fn advance_primary(&mut self,old:PrimaryPin,next:PrimaryPin)->Result<(),CommitError>{
        let r=(||{
            old.successor(next)?;
            if self.selected_primary()?!=old{return Err(CommitError::Conflict);}
            let a=self.primary_checkpoint(old)?;let b=self.primary_checkpoint(next)?;
            self.journal.compare_exchange(&a,&b).map_err(|_|CommitError::Io)?;
            if self.selected_primary()?!=next{return Err(CommitError::Conflict);}Ok(())
        })();if r.is_err(){self.fenced=true;}r
    }
}
