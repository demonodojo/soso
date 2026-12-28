//! Independent NV selection for authenticated storage-pool allocation maps.
//! The pool binding is provisioned out of band and identifies the actual
//! device/geometry. The NV definition uses its own PoolMap domain. Neither
//! an ordinary pool marker nor a valid historical pin authorizes reuse.
//! Exclusive device and index ownership, including reset/drain after
//! ambiguous I/O, is still required by the trusted caller.
extern crate alloc;
use crate::{digest,nv_checkpoint::{self,Checkpoint,Domain,NvDigest,Slots}};
use soso_storage_pool::commit::{CommitError,authenticated::{MapAuthority,MapPin}};

pub struct Authority<'a,N,S>{
    journal:nv_checkpoint::Journal<'a,N,S>,
    pool_binding:[u8;32],
    fenced:bool,
}
impl<'a,N:NvDigest,S:Slots> Authority<'a,N,S>{
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,pool_binding:[u8;32])->Result<Self,CommitError>{
        if journal.domain()!=Domain::PoolMap || pool_binding==[0;32] ||
            journal.binding()==pool_binding{return Err(CommitError::Corrupt);}
        Ok(Self{journal,pool_binding,fenced:false})
    }
    fn checkpoint(&self,pin:MapPin)->Result<Checkpoint,CommitError>{
        if pin.binding!=self.pool_binding{return Err(CommitError::Corrupt);}
        Ok(Checkpoint{revision:pin.generation,payload:pin.encode()?.to_vec()})
    }
    fn read_current(&mut self)->Result<MapPin,CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let c=self.journal.current().map_err(|_|CommitError::Io)?;
        let pin=MapPin::decode(&c.payload)?;
        if self.checkpoint(pin)?!=c{return Err(CommitError::Corrupt);}
        Ok(pin)
    }
    /// Explicit one-shot provisioning of the exact authorized empty map.
    /// The caller must initialize/verify the pool data and markers before
    /// committing this pin; no fallback to genesis on recovery failure.
    pub fn initialize(&mut self,initial:[u8;32],authorized_digest:[u8;32],pin:MapPin)
        ->Result<(),CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let result=(||{
            let c=self.checkpoint(pin)?;
            if pin.generation!=1 || digest(&c.payload)!=authorized_digest{
                return Err(CommitError::Corrupt);
            }
            self.journal.initialize(initial,&c).map_err(|_|CommitError::Io)?;
            if self.read_current()?!=pin{return Err(CommitError::Conflict);}
            Ok(())
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
}
impl<N:NvDigest,S:Slots> MapAuthority for Authority<'_,N,S>{
    fn current(&mut self)->Result<MapPin,CommitError>{
        let result=self.read_current();
        if result.is_err(){self.fenced=true;}
        result
    }
    fn compare_exchange(&mut self,old:MapPin,new:MapPin)->Result<(),CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        let result=(||{
            let before=self.checkpoint(old)?;let after=self.checkpoint(new)?;
            if old.generation.checked_add(1)!=Some(new.generation) ||
                old.slot==new.slot || self.read_current()?!=old{return Err(CommitError::Conflict);}
            self.journal.compare_exchange(&before,&after).map_err(|_|CommitError::Io)?;
            if self.read_current()?!=new{return Err(CommitError::Conflict);}
            Ok(())
        })();
        if result.is_err(){self.fenced=true;}
        result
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

#[cfg(test)]
mod tests{
    use super::*;
    use crate::nv_checkpoint::BlockSlots;
    use block_dev::MemBlockDevice;
    use sosofs::{FsError,shared_policy::journal::authority::nv_extend::NvDigest as WireNv};
    use soso_storage_pool::{Allocator,commit::{self,authenticated::AuthenticatedSession},
        device::{Adapter,Geometry}};
    const BINDING:[u8;32]=[8;32];
    const POOL:[u8;32]=[9;32];
    const INITIAL:[u8;32]=[5;32];
    struct Nv{value:[u8;32],ambiguous:bool,domain:Domain}
    impl WireNv for Nv{
        fn read_authenticated(&mut self)->Result<[u8;32],FsError>{Ok(self.value)}
        fn extend_once(&mut self,old:[u8;32],commitment:[u8;32])->Result<[u8;32],FsError>{
            if old!=self.value{return Err(FsError::Io);}
            let mut input=[0;64];
            input[..32].copy_from_slice(&old);
            input[32..].copy_from_slice(&commitment);
            self.value=digest(&input);
            if self.ambiguous{return Err(FsError::Io);}
            Ok(self.value)
        }
    }
    impl NvDigest for Nv{
        fn domain(&self)->Domain{self.domain}
        fn binding(&self)->[u8;32]{BINDING}
    }
    #[test]
    fn nv_pool_pin_rejects_replay_and_recovers_ambiguous_extend(){
        let mut nv=Nv{value:INITIAL,ambiguous:false,domain:Domain::PoolMap};
        let mut disk=MemBlockDevice::new(2);
        let mut allocator=Allocator::new(8,100).unwrap();
        allocator.create_volume(1,100).unwrap();
        let initial;
        {
            let mut slots=BlockSlots::new(&mut disk).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::PoolMap,BINDING).unwrap();
            let mut authority=Authority::new(journal,POOL).unwrap();
            initial=commit::authenticated::initial_pin(&authority,POOL,&allocator,4096).unwrap();
            authority.initialize(INITIAL,digest(&initial.encode().unwrap()),initial).unwrap();
            assert_eq!(authority.current().unwrap(),initial);
        }
        let replay=disk.clone();
        let next=MapPin{generation:2,slot:1,digest:[42;32],..initial};
        nv.ambiguous=true;
        {
            let mut slots=BlockSlots::new(&mut disk).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::PoolMap,BINDING).unwrap();
            let mut authority=Authority::new(journal,POOL).unwrap();
            assert!(authority.compare_exchange(initial,next).is_err());
            assert!(authority.current().is_err());
        }
        nv.ambiguous=false;
        {
            let mut slots=BlockSlots::new(&mut disk).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::PoolMap,BINDING).unwrap();
            let mut authority=Authority::new(journal,POOL).unwrap();
            assert_eq!(authority.current().unwrap(),next);
        }
        {
            let mut replay=replay;
            let mut slots=BlockSlots::new(&mut replay).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::PoolMap,BINDING).unwrap();
            let mut authority=Authority::new(journal,POOL).unwrap();
            assert!(authority.current().is_err());
        }
        {
            let mut slots=BlockSlots::new(&mut disk).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::PoolMap,BINDING).unwrap();
            let mut authority=Authority::new(journal,[7;32]).unwrap();
            assert!(authority.current().is_err());
        }
    }
    #[test]
    fn nv_pool_actual_adapter_publishes_allocation_with_real_sha256(){
        let mut nv=Nv{value:INITIAL,ambiguous:false,domain:Domain::PoolMap};
        let mut checkpoint=MemBlockDevice::new(2);
        let geometry=Geometry::with_payload_blocks(0,128,128,1).unwrap();
        let mut adapter=Adapter::new(MemBlockDevice::new(128),geometry).unwrap();
        let mut a=Allocator::new(geometry.data_start(),geometry.data_blocks()).unwrap();
        a.create_volume(1,8).unwrap();
        adapter.initialize_empty(&a).unwrap();
        let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
        let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::PoolMap,BINDING).unwrap();
        let mut authority=Authority::new(journal,POOL).unwrap();
        let pin=commit::authenticated::initial_pin(&authority,POOL,&a,geometry.payload_capacity()).unwrap();
        authority.initialize(INITIAL,digest(&pin.encode().unwrap()),pin).unwrap();
        let mut session=AuthenticatedSession::open(adapter,authority,POOL,
            geometry.data_start(),geometry.data_blocks()).unwrap();
        a.allocate(1,0,1,1).unwrap();
        let next=session.apply(pin,a,&[commit::NewBlock{volume:1,logical:0,data:&[42;4096]}]).unwrap();
        assert_eq!(next.generation,2);
        let mut out=[0;4096];
        session.read(1,0,&mut out).unwrap();
        assert_eq!(out,[42;4096]);
        drop(session);
        let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
        let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::PoolMap,BINDING).unwrap();
        let mut authority=Authority::new(journal,POOL).unwrap();
        assert_eq!(authority.current().unwrap(),next);
    }
}
