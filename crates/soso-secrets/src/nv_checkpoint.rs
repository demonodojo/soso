//! Two-slot durable checkpoint selected only by an authenticated TPM
//! NV_Extend digest. Each instance has a separately provisioned index,
//! binding, domain and exclusive lease. Never share an index between
//! root commits, capacity policy, quota policy and bootstrap custody.
//! The slots themselves need not be trusted for freshness.
extern crate alloc;
use alloc::vec::Vec;
use crate::{digest,Error};
use block_dev::{BlockDevice,BLOCK_SIZE};
use sosofs::shared_policy::journal::authority::nv_extend::NvDigest as WireNvDigest;

const MAGIC:&[u8;8]=b"SOSONJ01";
const HEADER:usize=56;
pub const MAX_PAYLOAD:usize=BLOCK_SIZE-HEADER;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
#[repr(u8)]
pub enum Domain{Root=1,Capacity=2,Custody=3,Quota=4,PoolMap=5,PoolLog=6,VolumeLocation=7,DynamicPool=8,OtaRetention=9,OtaRestore=10,OtaCoordinator=11,ExtentIndex=12,OtaRetire=13,OtaReclaim=14,OtaRetentionRole=15,PrimaryMountPolicy=16,OtaInventory=17,OtaAuxiliary=18}

/// Authenticated NV transport plus the independently provisioned domain
/// and exact definition binding. Journals reject accidental index reuse.
pub trait NvDigest:WireNvDigest{
    fn domain(&self)->Domain;
    fn binding(&self)->[u8;32];
}

pub trait Slots{
    fn read(&mut self,slot:u8)->Result<[u8;BLOCK_SIZE],Error>;
    fn write(&mut self,slot:u8,block:&[u8;BLOCK_SIZE])->Result<(),Error>;
    fn flush(&mut self)->Result<(),Error>;
}

/// A dedicated isolated two-block device. Does not discover, format or
/// claim a region of an existing filesystem.
pub struct BlockSlots<'a,D>{device:&'a mut D}
impl<'a,D:BlockDevice> BlockSlots<'a,D>{
    pub fn new(device:&'a mut D)->Result<Self,Error>{
        if device.block_count()!=2{return Err(Error::InvalidContext);}
        Ok(Self{device})
    }
}
impl<D:BlockDevice> Slots for BlockSlots<'_,D>{
    fn read(&mut self,slot:u8)->Result<[u8;BLOCK_SIZE],Error>{
        if slot>1 || self.device.block_count()!=2{return Err(Error::InvalidContext);}
        let mut bytes=[0;BLOCK_SIZE];
        self.device.invalidate_block(slot as u64);
        self.device.read_block(slot as u64,&mut bytes).map_err(|_|Error::Authentication)?;
        if self.device.last_read_cached(){return Err(Error::Authentication);}
        Ok(bytes)
    }
    fn write(&mut self,slot:u8,bytes:&[u8;BLOCK_SIZE])->Result<(),Error>{
        if slot>1 || self.device.block_count()!=2{return Err(Error::InvalidContext);}
        self.device.write_block(slot as u64,bytes).map_err(|_|Error::Authentication)?;
        self.device.invalidate_block(slot as u64);
        Ok(())
    }
    fn flush(&mut self)->Result<(),Error>{self.device.flush().map_err(|_|Error::Authentication)}
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Checkpoint{pub revision:u64,pub payload:Vec<u8>}

pub(crate) fn encode(domain:Domain,previous:[u8;32],value:&Checkpoint)->Result<[u8;BLOCK_SIZE],Error>{
    if previous==[0;32] || value.revision==0 || value.payload.is_empty()
        || value.payload.len()>MAX_PAYLOAD{return Err(Error::InvalidContext);}
    let mut out=[0;BLOCK_SIZE];
    out[..8].copy_from_slice(MAGIC);
    out[8]=domain as u8;
    out[16..24].copy_from_slice(&value.revision.to_le_bytes());
    out[24..56].copy_from_slice(&previous);
    // Length is in reserved header bytes 12..16.
    out[12..16].copy_from_slice(&(value.payload.len() as u32).to_le_bytes());
    out[HEADER..HEADER+value.payload.len()].copy_from_slice(&value.payload);
    Ok(out)
}

pub(crate) fn decode(domain:Domain,bytes:&[u8;BLOCK_SIZE])->Result<([u8;32],Checkpoint),Error>{
    let n=u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    if n==0 || n>MAX_PAYLOAD{return Err(Error::InvalidEnvelope);}
    let previous=bytes[24..56].try_into().unwrap();
    let value=Checkpoint{revision:u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        payload:bytes[HEADER..HEADER+n].to_vec()};
    if encode(domain,previous,&value)?!=*bytes{return Err(Error::InvalidEnvelope);}
    Ok((previous,value))
}

pub(crate) fn commitment(domain:Domain,binding:[u8;32],bytes:&[u8;BLOCK_SIZE])->[u8;32]{
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso: independent nv checkpoint v1\0");
    h.update([domain as u8]);
    h.update(binding);
    h.update(bytes);
    h.finalize().into()
}
pub(crate) fn extended(previous:[u8;32],commitment:[u8;32])->[u8;32]{
    let mut bytes=[0;64];
    bytes[..32].copy_from_slice(&previous);
    bytes[32..].copy_from_slice(&commitment);
    digest(&bytes)
}
fn slot(revision:u64)->Result<u8,Error>{
    Ok(((revision.checked_sub(1).ok_or(Error::InvalidContext)?)&1) as u8)
}

pub struct Journal<'a,N,S>{
    nv:&'a mut N,slots:&'a mut S,domain:Domain,binding:[u8;32],fenced:bool,
}
impl<'a,N:NvDigest,S:Slots> Journal<'a,N,S>{
    pub fn new(nv:&'a mut N,slots:&'a mut S,domain:Domain,binding:[u8;32])->Result<Self,Error>{
        if binding==[0;32] || nv.domain()!=domain || nv.binding()!=binding{
            return Err(Error::InvalidContext);
        }
        Ok(Self{nv,slots,domain,binding,fenced:false})
    }

    pub fn domain(&self)->Domain{self.domain}
    pub fn binding(&self)->[u8;32]{self.binding}

    fn nv_current(&mut self)->Result<[u8;32],Error>{
        if self.fenced{return Err(Error::Authentication);}
        let current=self.nv.read_authenticated().map_err(|_|Error::Authentication)?;
        if current==[0;32]{return Err(Error::Authentication);}
        Ok(current)
    }

    fn recover(&mut self)->Result<([u8;32],Checkpoint),Error>{
        let current=self.nv_current()?;
        let mut selected=None;
        for i in 0..=1{
            let bytes=self.slots.read(i)?;
            let Ok((previous,value))=decode(self.domain,&bytes) else{continue;};
            if extended(previous,commitment(self.domain,self.binding,&bytes))!=current{continue;}
            if slot(value.revision)?!=i || selected.is_some(){return Err(Error::Authentication);}
            selected=Some(value);
        }
        Ok((current,selected.ok_or(Error::Authentication)?))
    }

    pub fn current(&mut self)->Result<Checkpoint,Error>{
        let result=self.recover().map(|(_,value)|value);
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Only the exact independently provisioned initial digest denotes
    /// an unused provider. A missing, corrupt or lost active slot never
    /// produces None. Caller still holds the exclusive index lease.
    pub fn current_or_unused(&mut self,initial:[u8;32])->Result<Option<Checkpoint>,Error>{
        let result=(||{
            if initial==[0;32]{return Err(Error::InvalidContext);}
            if self.nv_current()?==initial{return Ok(None);}
            self.recover().map(|(_,value)|Some(value))
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Check only a separately pinned, nonzero, initialized digest.
    /// Missing disk records never authorize a new identity.
    pub fn check_unused(&mut self,initial:[u8;32])->Result<(),Error>{
        let result=(||{
            if initial==[0;32] || self.nv_current()?!=initial{return Err(Error::Authentication);}
            // Initial is independently provisioned, not learned from disk.
            // It is never a previously committed checkpoint digest.
            Ok(())
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    fn publish(&mut self,previous:[u8;32],value:&Checkpoint)->Result<(),Error>{
        let bytes=encode(self.domain,previous,value)?;
        let target=slot(value.revision)?;
        self.slots.write(target,&bytes)?;
        self.slots.flush()?;
        if self.slots.read(target)?!=bytes{return Err(Error::Authentication);}
        let c=commitment(self.domain,self.binding,&bytes);
        let expected=extended(previous,c);
        if self.nv.extend_once(previous,c).map_err(|_|Error::Authentication)?!=expected{
            return Err(Error::Authentication);
        }
        let (actual,confirmed)=self.recover()?;
        if actual!=expected || confirmed!=*value{return Err(Error::Authentication);}
        Ok(())
    }

    /// Explicit one-shot initialization of an independently authorized
    /// identity. A caller must authorize the exact payload or a tightly
    /// scoped genesis request before invoking. No recovery fallback.
    pub fn initialize(&mut self,initial:[u8;32],value:&Checkpoint)->Result<(),Error>{
        let result=(||{
            if value.revision!=1{return Err(Error::InvalidContext);}
            self.check_unused(initial)?;
            self.publish(initial,value)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    pub fn compare_exchange(&mut self,old:&Checkpoint,next:&Checkpoint)->Result<(),Error>{
        let result=(||{
            let (previous,current)=self.recover()?;
            if current!=*old || old.revision.checked_add(1)!=Some(next.revision){
                return Err(Error::Authentication);
            }
            self.publish(previous,next)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use block_dev::MemBlockDevice;
    struct Nv{value:[u8;32],fail:u8,writes:usize}
    impl NvDigest for Nv{
        fn domain(&self)->Domain{Domain::Root}
        fn binding(&self)->[u8;32]{[8;32]}
    }
    impl WireNvDigest for Nv{
        fn read_authenticated(&mut self)->Result<[u8;32],sosofs::FsError>{Ok(self.value)}
        fn extend_once(&mut self,old:[u8;32],c:[u8;32])->Result<[u8;32],sosofs::FsError>{
            if old!=self.value || self.fail==1{return Err(sosofs::FsError::Io);}
            self.value=extended(old,c);
            self.writes+=1;
            if self.fail==2{return Err(sosofs::FsError::Io);}
            Ok(self.value)
        }
    }
    #[test]
    fn nv_checkpoint_rejects_replay_domain_swap_and_ambiguous_retry(){
        for fail in [0,1,2]{
            let initial=[3;32];
            let mut nv=Nv{value:initial,fail:0,writes:0};
            let mut dev=MemBlockDevice::new(2);
            let old=Checkpoint{revision:1,payload:alloc::vec![4]};
            let next=Checkpoint{revision:2,payload:alloc::vec![5]};
            {
                let mut slots=BlockSlots::new(&mut dev).unwrap();
                let mut j=Journal::new(&mut nv,&mut slots,Domain::Root,[8;32]).unwrap();
                j.initialize(initial,&old).unwrap();
            }
            let backup=dev.clone();
            nv.fail=fail;
            {
                let mut slots=BlockSlots::new(&mut dev).unwrap();
                let mut j=Journal::new(&mut nv,&mut slots,Domain::Root,[8;32]).unwrap();
                assert_eq!(j.compare_exchange(&old,&next).is_ok(),fail==0);
                assert!(j.compare_exchange(&old,&next).is_err());
            }
            nv.fail=0;
            let mut slots=BlockSlots::new(&mut dev).unwrap();
            let mut j=Journal::new(&mut nv,&mut slots,Domain::Root,[8;32]).unwrap();
            assert_eq!(j.current().unwrap(),if fail==1{old.clone()}else{next.clone()});
            drop(j);drop(slots);
            if fail!=1{
                let mut rollback=backup;
                let mut slots=BlockSlots::new(&mut rollback).unwrap();
                assert!(Journal::new(&mut nv,&mut slots,Domain::Root,[8;32]).unwrap().current().is_err());
            }
            let mut slots=BlockSlots::new(&mut dev).unwrap();
            assert!(Journal::new(&mut nv,&mut slots,Domain::Capacity,[8;32]).is_err());
        }
    }
}
