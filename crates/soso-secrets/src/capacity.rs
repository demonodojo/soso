//! Authenticated global physical reservation ledger for isolated encrypted
//! volume regions. This is a conservative exclusive-range allocator, NOT
//! thin provisioning or an integration with soso-storage-pool. A trusted
//! owner must hold the global pool/device lease for ledger and volume I/O.
extern crate alloc;
use alloc::{vec::Vec,collections::BTreeSet};
use crate::{digest,Error,block::{Layout,Profile,RootCommitment,RootPin,journal::RootAuthority},
    encrypted_storage::{GenesisAuthority,GenesisRequest,Geometry,GROUP_BLOCKS},
    encrypted_graph::VerifiedGraph,nv_checkpoint::{self,Checkpoint,Domain,NvDigest,Slots}};
use block_dev::{Block,BlockDevice,BlockError};

const MAGIC:&[u8;8]=b"SOSOCR01";
const HEADER:usize=72;
const ENTRY:usize=88;
/// Compatibility limit of the original inline checkpoint, not a pool limit.
pub const INLINE_MAX_VOLUMES:usize=(nv_checkpoint::MAX_PAYLOAD-HEADER)/ENTRY;
mod external;
mod arena;
mod pooled;
pub use pooled::PoolLedger;
pub use arena::{RegistryArena,RegistryLocation,ArenaLease,ArenaStore};
pub use external::{RegistrySlots,BlockRegistry,registry_blocks_for_entries};

fn encoded_len(count:usize)->Result<usize,Error>{
    u32::try_from(count).map_err(|_|Error::InvalidContext)?;
    count.checked_mul(ENTRY).and_then(|n|n.checked_add(HEADER)).ok_or(Error::InvalidContext)
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Pool{
    pub identity:[u8;32],
    pub device_blocks:u64,
    pub start:u64,
    pub blocks:u64,
}
impl Pool{
    fn end(self)->Result<u64,Error>{
        let end=self.start.checked_add(self.blocks).ok_or(Error::InvalidContext)?;
        if self.identity==[0;32] || self.blocks==0 || end>self.device_blocks{
            return Err(Error::InvalidContext);
        }
        Ok(end)
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Reservation{
    pub device:[u8;16],
    pub binding:[u8;32],
    pub key_epoch:u64,
    pub layout:Layout,
    pub start:u64,
    pub blocks:u64,
    /// Minimum physically reusable 4 KiB blocks kept free throughout CoW.
    /// No promise of contiguous logical extents or future growth.
    pub floor:u64,
}
impl Reservation{
    fn validate(self,pool:Pool)->Result<(),Error>{
        let end=self.start.checked_add(self.blocks).ok_or(Error::InvalidContext)?;
        let geometry=Geometry::with_layout(self.blocks,self.layout)?;
        let unit=match self.layout{Layout::Pairs=>2,Layout::Packed=>GROUP_BLOCKS};
        if self.device==[0;16] || self.binding==[0;32] || self.key_epoch==0
            || self.start<pool.start || end>pool.end()?
            || self.floor%unit!=0 || self.floor>geometry.physical_blocks()-2
        {return Err(Error::InvalidContext);}
        Ok(())
    }
    fn matches_request(self,r:GenesisRequest)->bool{
        self.device==r.device && self.binding==r.binding && self.key_epoch==r.key_epoch
            && self.layout==r.layout && self.blocks==r.physical_blocks
    }
    fn matches_root(self,r:RootCommitment,physical_blocks:u64)->bool{
        self.device==r.device && self.binding==r.binding && self.key_epoch==r.key_epoch
            && self.layout==r.layout && r.profile==Profile::Catalog && self.blocks==physical_blocks
            && Geometry::with_layout(self.blocks,self.layout).is_ok_and(|g|g.slots()==r.geometry)
    }
    fn matches_pin(self,pin:RootPin)->bool{
        pin.device==self.device && pin.binding==self.binding && pin.key_epoch==self.key_epoch
            && pin.generation!=0 && pin.digest!=[0;32]
    }
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Registry{pool:Pool,entries:Vec<Reservation>}
impl Registry{
    pub fn new(pool:Pool,entries:Vec<Reservation>)->Result<Self,Error>{
        pool.end()?;
        encoded_len(entries.len())?;
        let mut previous=None;
        let mut bindings=BTreeSet::new();
        let mut ranges=Vec::new();
        ranges.try_reserve_exact(entries.len()).map_err(|_|Error::InvalidContext)?;
        for &e in &entries{
            e.validate(pool)?;
            if previous.is_some_and(|p|p>=e.device) || !bindings.insert(e.binding){
                return Err(Error::InvalidContext);
            }
            previous=Some(e.device);
            ranges.push((e.start,e.start.checked_add(e.blocks).ok_or(Error::InvalidContext)?));
        }
        ranges.sort_unstable();
        let mut end=pool.start;
        for (start,stop) in ranges{
            if start<end{return Err(Error::InvalidContext);}
            end=stop;
        }
        Ok(Self{pool,entries})
    }
    pub fn entries(&self)->&[Reservation]{&self.entries}
    pub fn free_unassigned(&self)->u64{self.pool.blocks-self.entries.iter().map(|e|e.blocks).sum::<u64>()}
    pub fn encode(&self)->Result<Vec<u8>,Error>{
        let len=encoded_len(self.entries.len())?;
        let mut bytes=Vec::new();
        bytes.try_reserve_exact(len).map_err(|_|Error::InvalidContext)?;
        bytes.resize(len,0);
        bytes[..8].copy_from_slice(MAGIC);
        bytes[8..40].copy_from_slice(&self.pool.identity);
        bytes[40..48].copy_from_slice(&self.pool.device_blocks.to_le_bytes());
        bytes[48..56].copy_from_slice(&self.pool.start.to_le_bytes());
        bytes[56..64].copy_from_slice(&self.pool.blocks.to_le_bytes());
        bytes[64..68].copy_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for (i,e) in self.entries.iter().enumerate(){
            let b=&mut bytes[HEADER+i*ENTRY..HEADER+(i+1)*ENTRY];
            b[..16].copy_from_slice(&e.device);
            b[16..48].copy_from_slice(&e.binding);
            b[48..56].copy_from_slice(&e.key_epoch.to_le_bytes());
            b[56..64].copy_from_slice(&e.start.to_le_bytes());
            b[64..72].copy_from_slice(&e.blocks.to_le_bytes());
            b[72..80].copy_from_slice(&e.floor.to_le_bytes());
            b[80]=e.layout as u8;
        }
        Ok(bytes)
    }
    pub fn decode(pool:Pool,bytes:&[u8])->Result<Self,Error>{
        if bytes.len()<HEADER{return Err(Error::InvalidEnvelope);}
        let count=u32::from_le_bytes(bytes[64..68].try_into().unwrap()) as usize;
        if bytes.len()!=encoded_len(count).map_err(|_|Error::InvalidEnvelope)?{return Err(Error::InvalidEnvelope);}
        let mut entries=Vec::new();
        entries.try_reserve_exact(count).map_err(|_|Error::InvalidContext)?;
        for b in bytes[HEADER..].chunks_exact(ENTRY){
            entries.push(Reservation{
                device:b[..16].try_into().unwrap(),binding:b[16..48].try_into().unwrap(),
                key_epoch:u64::from_le_bytes(b[48..56].try_into().unwrap()),
                start:u64::from_le_bytes(b[56..64].try_into().unwrap()),
                blocks:u64::from_le_bytes(b[64..72].try_into().unwrap()),
                floor:u64::from_le_bytes(b[72..80].try_into().unwrap()),
                layout:Layout::decode(b[80])?,
            });
        }
        let registry=Self::new(pool,entries)?;
        if registry.encode()?.as_slice()!=bytes{return Err(Error::InvalidEnvelope);}
        Ok(registry)
    }
}

/// A verified grant is bound to the exact authenticated ledger revision.
/// It is not by itself a lease: the trusted caller must hold the exclusive
/// global pool lease and prevent concurrent raw access to the regions.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Grant{pool:Pool,revision:u64,reservation:Reservation}
impl Grant{
    pub fn reservation(self)->Reservation{self.reservation}
    pub fn revision(self)->u64{self.revision}
}

pub struct Ledger<'a,N,S>{
    journal:nv_checkpoint::Journal<'a,N,S>,pool:Pool,
    external:Option<&'a mut dyn RegistrySlots>,
}
impl<'a,N:NvDigest,S:Slots> Ledger<'a,N,S>{
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,pool:Pool)->Result<Self,Error>{
        pool.end()?;
        if journal.domain()!=Domain::Capacity{return Err(Error::InvalidContext);}
        Ok(Self{journal,pool,external:None})
    }
    /// New scalable registry profile. The independently provisioned
    /// external region must not overlap any pool volume or checkpoint
    /// slots; setup retains a lease over all of them. Existing inline
    /// ledgers are not implicitly converted by this constructor.
    pub fn new_external(journal:nv_checkpoint::Journal<'a,N,S>,pool:Pool,
        storage:&'a mut dyn RegistrySlots)->Result<Self,Error>{
        pool.end()?;
        if journal.domain()!=Domain::Capacity || storage.binding()==[0;32]
            || storage.binding()==journal.binding() || storage.binding()==pool.identity
            || storage.location().is_some_and(|l|l.pool()!=pool || l.quota_volume().is_some()){
            return Err(Error::InvalidContext);
        }
        external::capacity_bytes(storage)?;
        Ok(Self{journal,pool,external:Some(storage)})
    }

    fn current(&mut self)->Result<(Checkpoint,Registry),Error>{
        let c=self.journal.current()?;
        let r=if let Some(store)=self.external.as_deref_mut(){
            let bytes=external::recover(store,&c)?;
            Registry::decode(self.pool,&bytes)?
        }else{Registry::decode(self.pool,&c.payload)?};
        Ok((c,r))
    }
    /// Explicit initialization with independently authorized exact registry.
    pub fn initialize(&mut self,initial:[u8;32],authorized_digest:[u8;32],registry:&Registry)
        ->Result<(),Error>
    {
        let payload=registry.encode()?;
        if registry.pool!=self.pool || digest(&payload)!=authorized_digest{
            return Err(Error::Authentication);
        }
        // Never stage an external genesis over an active registry.
        self.journal.check_unused(initial)?;
        let payload=if let Some(store)=self.external.as_deref_mut(){
            external::stage(store,1,&payload)?
        }else{payload};
        self.journal.initialize(initial,&Checkpoint{revision:1,payload})?;
        let (confirmed,actual)=self.current()?;
        if confirmed.revision!=1 || actual!=*registry{return Err(Error::Authentication);}
        Ok(())
    }
    fn publish_registry(&mut self,old:&Checkpoint,registry:&Registry)->Result<(),Error>{
        let revision=old.revision.checked_add(1).ok_or(Error::InvalidContext)?;
        let bytes=registry.encode()?;
        // Reconfirm the selected checkpoint before touching the other
        // external slot. No active slot can be overwritten by a stale
        // plan under the required exclusive lease.
        if self.journal.current()?!=*old{return Err(Error::Authentication);}
        let payload=if let Some(store)=self.external.as_deref_mut(){
            external::stage(store,revision,&bytes)?
        }else{bytes};
        let next=Checkpoint{revision,payload};
        self.journal.compare_exchange(old,&next)?;
        let (confirmed,actual)=self.current()?;
        if confirmed!=next || actual!=*registry{return Err(Error::Authentication);}
        Ok(())
    }

    /// Grow or migrate the registry by allocating an independent larger
    /// region under the trusted pool administrator's exclusive lease.
    /// Neither the source slot nor the pool geometry is modified. The
    /// NV CAS authenticates the new region identity, size and digest.
    /// The caller must retain BOTH regions until it recovers the NV
    /// checkpoint after any error; a failed CAS can be ambiguous.
    /// No implicit fallback, freeing, or reuse of the old region.
    pub fn relocate_external(mut self,expected_revision:u64,
        target:&'a mut dyn RegistrySlots)->Result<Self,Error>{
        let (old,registry)=self.current()?;
        self.relocate_registry(expected_revision,old,registry,target)
    }

    /// Register and grow in one NV transition, not a relocation followed
    /// by an independently committed registration. Caller provisions the
    /// disjoint larger target under the same exclusive device lease.
    pub fn register_relocated(mut self,expected_revision:u64,entry:Reservation,
        target:&'a mut dyn RegistrySlots)->Result<Self,Error>{
        let (old,mut registry)=self.current()?;
        if old.revision!=expected_revision{return Err(Error::Authentication);}
        registry.entries.try_reserve(1).map_err(|_|Error::InvalidContext)?;
        registry.entries.push(entry);
        registry.entries.sort_by_key(|e|e.device);
        let registry=Registry::new(self.pool,registry.entries)?;
        self.relocate_registry(expected_revision,old,registry,target)
    }

    fn relocate_registry(mut self,expected_revision:u64,old:Checkpoint,registry:Registry,
        target:&'a mut dyn RegistrySlots)->Result<Self,Error>{
        if old.revision!=expected_revision || target.binding()==[0;32]
            || target.binding()==self.journal.binding() || target.binding()==self.pool.identity
            || target.location().is_some_and(|l|l.pool()!=self.pool || l.quota_volume().is_some()){
            return Err(Error::Authentication);
        }
        let bytes=registry.encode()?;
        let capacity=external::capacity_bytes(target)?;
        if capacity<bytes.len(){return Err(Error::InvalidContext);}
        if let Some(source)=self.external.as_deref(){
            if source.binding()==target.binding() ||
                capacity<=external::capacity_bytes(source)?{return Err(Error::InvalidContext);}
            if let Some(from)=source.location(){
                let to=target.location().ok_or(Error::InvalidContext)?;
                if from.arena_binding()!=to.arena_binding() ||
                    (from.start()<to.start()+to.blocks() && to.start()<from.start()+from.blocks()){
                    return Err(Error::InvalidContext);
                }
            }
        }
        let revision=old.revision.checked_add(1).ok_or(Error::InvalidContext)?;
        if self.journal.current()?!=old{return Err(Error::Authentication);}
        let payload=external::stage(target,revision,&bytes)?;
        let next=Checkpoint{revision,payload};
        self.journal.compare_exchange(&old,&next)?;
        self.external=Some(target);
        let (confirmed,actual)=self.current()?;
        if confirmed!=next || actual!=registry{return Err(Error::Authentication);}
        Ok(self)
    }

    pub fn grant(&mut self,device:[u8;16])->Result<Grant,Error>{
        let (c,r)=self.current()?;
        let reservation=*r.entries.iter().find(|e|e.device==device).ok_or(Error::Authentication)?;
        Ok(Grant{pool:self.pool,revision:c.revision,reservation})
    }
    fn verify_grant(&mut self,grant:Grant)->Result<(),Error>{
        if self.grant(grant.reservation.device)?!=grant{return Err(Error::Authentication);}
        Ok(())
    }
    /// Administrative, serialized registration. Existing regions cannot
    /// be removed, resized, rebound or recycled by this interface.
    pub fn register(&mut self,expected_revision:u64,entry:Reservation)->Result<(),Error>{
        let (old,mut registry)=self.current()?;
        if old.revision!=expected_revision{return Err(Error::Authentication);}
        registry.entries.try_reserve(1).map_err(|_|Error::InvalidContext)?;
        registry.entries.push(entry);
        registry.entries.sort_by_key(|e|e.device);
        let registry=Registry::new(self.pool,registry.entries)?;
        self.publish_registry(&old,&registry)
    }
    /// Only the trusted administrative owner may change a floor.
    /// Read the independent current root and verify actual available
    /// group capacity, not a caller-supplied free-space count.
    pub fn change_floor(&mut self,grant:Grant,authority:&mut impl RootAuthority,
        graph:&VerifiedGraph,floor:u64)->Result<(),Error>
    {
        self.verify_grant(grant)?;
        let pin=authority.current()?;
        let root=graph.root();
        let r=grant.reservation;
        if !r.matches_root(root,r.blocks) || !r.matches_pin(pin)
            || pin.generation!=root.generation || pin.digest!=digest(&root.encode()?)
        {return Err(Error::Authentication);}
        let geometry=Geometry::with_layout(r.blocks,r.layout)?;
        if floor>geometry.capacity(graph)?.allocatable_physical_blocks{return Err(Error::InvalidContext);}
        let (old,mut registry)=self.current()?;
        if old.revision!=grant.revision{return Err(Error::Authentication);}
        let entry=registry.entries.iter_mut().find(|e|e.device==r.device).ok_or(Error::Authentication)?;
        entry.floor=floor;
        let registry=Registry::new(self.pool,registry.entries)?;
        self.publish_registry(&old,&registry)
    }
}

/// Register in the located capacity profile, deriving the required
/// region from the authenticated current registry, not from caller
/// estimates. One NV publication even when growth is needed. The
/// trusted caller owns the NV, arena and volume leases and drains I/O
/// before reopening after an ambiguous error. No legacy fallback.
pub fn register_in_arena<N:NvDigest,S:Slots,D:BlockDevice>(
    mut journal:nv_checkpoint::Journal<'_,N,S>,arena:RegistryArena,
    lease:&mut ArenaLease<'_,D>,expected_revision:u64,entry:Reservation)->Result<Grant,Error>{
    let (revision,source)=arena.current(&mut journal)?;
    if revision!=expected_revision{return Err(Error::Authentication);}
    let checkpoint=journal.current()?;
    if checkpoint.revision!=revision{return Err(Error::Authentication);}
    let pool=source.pool();
    let required={
        let mut store=lease.open(source)?;
        let bytes=external::recover(&mut store,&checkpoint)?;
        let registry=Registry::decode(pool,&bytes)?;
        registry_blocks_for_entries(registry.entries.len().checked_add(1).ok_or(Error::InvalidContext)?)?
    };
    if required<=source.blocks(){
        let mut store=lease.open(source)?;
        let mut ledger=Ledger::new_external(journal,pool,&mut store)?;
        ledger.register(revision,entry)?;
        ledger.grant(entry.device)
    }else{
        let target=arena.growth_target(source,required)?;
        let (mut from,mut to)=lease.relocation(source,target)?;
        let ledger=Ledger::new_external(journal,pool,&mut from)?;
        let mut ledger=ledger.register_relocated(revision,entry,&mut to)?;
        ledger.grant(entry.device)
    }
}

/// Bounded physical slice of the independently identified pool. Never
/// exposes a neighbouring volume; caller owns the physical device lease.
pub struct VolumeDevice<'a,D>{device:&'a mut D,grant:Grant}
impl<'a,D:BlockDevice> VolumeDevice<'a,D>{
    pub fn new(device:&'a mut D,grant:Grant)->Result<Self,Error>{
        grant.reservation.validate(grant.pool)?;
        if device.block_count()!=grant.pool.device_blocks{return Err(Error::InvalidContext);}
        Ok(Self{device,grant})
    }
    fn translate(&self,block:u64)->Result<u64,BlockError>{
        if self.device.block_count()!=self.grant.pool.device_blocks
            || block>=self.grant.reservation.blocks{return Err(BlockError::OutOfRange);}
        self.grant.reservation.start.checked_add(block).ok_or(BlockError::OutOfRange)
    }
}
impl<D:BlockDevice> BlockDevice for VolumeDevice<'_,D>{
    fn block_count(&self)->u64{self.grant.reservation.blocks}
    fn read_block(&mut self,block:u64,out:&mut Block)->Result<(),BlockError>{
        let physical=self.translate(block)?;
        self.device.invalidate_block(physical);
        self.device.read_block(physical,out)
    }
    fn write_block(&mut self,block:u64,bytes:&Block)->Result<(),BlockError>{
        let physical=self.translate(block)?;
        self.device.write_block(physical,bytes)?;
        self.device.invalidate_block(physical);
        Ok(())
    }
    fn flush(&mut self)->Result<(),BlockError>{self.device.flush()}
    fn last_read_cached(&self)->bool{self.device.last_read_cached()}
    fn invalidate_block(&mut self,block:u64){
        if let Ok(physical)=self.translate(block){self.device.invalidate_block(physical);}
    }
    fn invalidate_all(&mut self){self.device.invalidate_all();}
}

/// Combine independent data-root and capacity authorities. The same
/// exclusive pool lease must cover both journals and all volume I/O.
/// Any ledger revision change invalidates this lease, even for an
/// unrelated volume. Reacquire from the independently current registry.
pub struct ReservedAuthority<'a,'j,A,N,S>{
    root:&'a mut A,ledger:&'a mut Ledger<'j,N,S>,grant:Grant,
}
impl<'a,'j,A:RootAuthority,N:NvDigest,S:Slots> ReservedAuthority<'a,'j,A,N,S>{
    pub fn new(root:&'a mut A,ledger:&'a mut Ledger<'j,N,S>,grant:Grant)->Result<Self,Error>{
        ledger.verify_grant(grant)?;
        Ok(Self{root,ledger,grant})
    }
    fn check(&mut self)->Result<Reservation,Error>{
        self.ledger.verify_grant(self.grant)?;
        Ok(self.grant.reservation)
    }
}
impl<A:RootAuthority,N:NvDigest,S:Slots> RootAuthority for ReservedAuthority<'_,'_,A,N,S>{
    fn current(&mut self)->Result<RootPin,Error>{
        let r=self.check()?;
        let pin=self.root.current()?;
        if !r.matches_pin(pin){return Err(Error::Authentication);}
        Ok(pin)
    }
    fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
        let r=self.check()?;
        if !r.matches_pin(old) || !r.matches_pin(next){return Err(Error::Authentication);}
        self.root.compare_exchange(old,next)
    }
    fn physical_floor(&mut self,root:RootCommitment,physical_blocks:u64)->Result<u64,Error>{
        let r=self.check()?;
        if !r.matches_root(root,physical_blocks){return Err(Error::Authentication);}
        Ok(r.floor)
    }
}
impl<A:GenesisAuthority,N:NvDigest,S:Slots> GenesisAuthority for ReservedAuthority<'_,'_,A,N,S>{
    fn authorize_empty(&mut self,request:GenesisRequest)->Result<(),Error>{
        if !self.check()?.matches_request(request){return Err(Error::Authentication);}
        self.root.authorize_empty(request)
    }
    fn genesis_floor(&mut self,request:GenesisRequest)->Result<u64,Error>{
        let r=self.check()?;
        if !r.matches_request(request){return Err(Error::Authentication);}
        Ok(r.floor)
    }
    fn initialize(&mut self,request:GenesisRequest,pin:RootPin)->Result<(),Error>{
        let r=self.check()?;
        if !r.matches_request(request) || !r.matches_pin(pin){return Err(Error::Authentication);}
        self.root.initialize(request,pin)
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    fn pool()->Pool{Pool{identity:[8;32],device_blocks:128,start:2,blocks:120}}
    fn entry(id:u8,start:u64,blocks:u64,floor:u64)->Reservation{
        Reservation{device:[id;16],binding:[id;32],key_epoch:1,layout:Layout::Pairs,start,blocks,floor}
    }
    #[test]
    fn registry_rejects_overcommit_overlap_duplicates_and_noncanonical_bytes(){
        let pool=pool();
        let a=entry(1,2,60,8);
        let b=entry(2,62,60,12);
        let r=Registry::new(pool,alloc::vec![a,b]).unwrap();
        assert_eq!(r.free_unassigned(),0);
        let bytes=r.encode().unwrap();
        assert_eq!(Registry::decode(pool,&bytes).unwrap(),r);
        assert!(Registry::new(pool,alloc::vec![a,entry(2,60,60,0)]).is_err());
        assert!(Registry::new(pool,alloc::vec![a,entry(2,62,62,0)]).is_err());
        assert!(Registry::new(pool,alloc::vec![a,entry(1,62,60,0)]).is_err());
        assert!(Registry::new(pool,alloc::vec![entry(1,2,60,59)]).is_err());
        let mut bad=bytes.clone();bad[HEADER+81]=1;
        assert!(Registry::decode(pool,&bad).is_err());
        assert!(Registry::decode(Pool{identity:[9;32],..pool},&bytes).is_err());
    }
    struct Nv{domain:Domain,binding:[u8;32],value:[u8;32]}
    impl sosofs::shared_policy::journal::authority::nv_extend::NvDigest for Nv{
        fn read_authenticated(&mut self)->Result<[u8;32],sosofs::FsError>{Ok(self.value)}
        fn extend_once(&mut self,old:[u8;32],commitment:[u8;32])->Result<[u8;32],sosofs::FsError>{
            if old!=self.value{return Err(sosofs::FsError::Io);}
            let mut input=[0;64];
            input[..32].copy_from_slice(&old);
            input[32..].copy_from_slice(&commitment);
            self.value=digest(&input);
            Ok(self.value)
        }
    }
    impl NvDigest for Nv{
        fn domain(&self)->Domain{self.domain}
        fn binding(&self)->[u8;32]{self.binding}
    }
    #[test]
    fn external_registry_exceeds_inline_capacity_and_rejects_replayed_payload(){
        use block_dev::MemBlockDevice;
        use crate::nv_checkpoint::BlockSlots;
        let pool=Pool{identity:[8;32],device_blocks:602,start:2,blocks:600};
        let entries:Vec<_>=(1u8..=80).map(|id|entry(id,2+u64::from(id-1)*6,6,0)).collect();
        let registry=Registry::new(pool,entries).unwrap();
        let bytes=registry.encode().unwrap();
        assert!(bytes.len()>nv_checkpoint::MAX_PAYLOAD);
        assert_eq!(Registry::decode(pool,&bytes).unwrap(),registry);
        let initial=[5;32];
        let binding=[6;32];
        let store_id=[7;32];
        let mut nv=Nv{domain:Domain::Capacity,binding,value:initial};
        let mut checkpoint=MemBlockDevice::new(2);
        let blocks=registry_blocks_for_entries(90).unwrap();
        let mut medium=MemBlockDevice::new(blocks);
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            let mut store=BlockRegistry::new(&mut medium,store_id).unwrap();
            let mut ledger=Ledger::new_external(journal,pool,&mut store).unwrap();
            ledger.initialize(initial,digest(&bytes),&registry).unwrap();
            assert_eq!(ledger.grant([80;16]).unwrap().reservation(),registry.entries()[79]);
        }
        let old_medium=medium.clone();
        let old_checkpoint=checkpoint.clone();
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            let mut store=BlockRegistry::new(&mut medium,store_id).unwrap();
            let mut ledger=Ledger::new_external(journal,pool,&mut store).unwrap();
            let old=ledger.grant([1;16]).unwrap();
            ledger.register(1,entry(81,482,6,0)).unwrap();
            assert_eq!(ledger.grant([81;16]).unwrap().revision(),2);
            assert!(ledger.verify_grant(old).is_err());
            assert!(ledger.register(2,entry(82,482,6,0)).is_err());
        }
        // Losing or replaying the external slots never permits recovery
        // through a prior, otherwise valid registry.
        let mut replay=old_medium;
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            let mut store=BlockRegistry::new(&mut replay,store_id).unwrap();
            let mut ledger=Ledger::new_external(journal,pool,&mut store).unwrap();
            assert!(ledger.grant([1;16]).is_err());
        }
        {
            let mut old=old_checkpoint;
            let mut slots=BlockSlots::new(&mut old).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            let mut store=BlockRegistry::new(&mut medium,store_id).unwrap();
            let mut ledger=Ledger::new_external(journal,pool,&mut store).unwrap();
            assert!(ledger.grant([81;16]).is_err());
        }
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            let mut store=BlockRegistry::new(&mut medium,[9;32]).unwrap();
            let mut ledger=Ledger::new_external(journal,pool,&mut store).unwrap();
            assert!(ledger.grant([81;16]).is_err());
        }
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            let mut store=BlockRegistry::new(&mut medium,store_id).unwrap();
            let mut ledger=Ledger::new_external(journal,pool,&mut store).unwrap();
            assert_eq!(ledger.grant([81;16]).unwrap().reservation(),entry(81,482,6,0));
        }
    }

    #[test]
    fn registry_relocation_migrates_inline_and_grows_without_accepting_old_region(){
        use block_dev::MemBlockDevice;
        use crate::nv_checkpoint::BlockSlots;
        let pool=Pool{identity:[8;32],device_blocks:602,start:2,blocks:600};
        let registry=Registry::new(pool,alloc::vec![entry(1,2,6,0)]).unwrap();
        let initial=[5;32];
        let binding=[6;32];
        let mut nv=Nv{domain:Domain::Capacity,binding,value:initial};
        let mut checkpoint=MemBlockDevice::new(2);
        let mut medium=MemBlockDevice::new(registry_blocks_for_entries(80).unwrap());
        let mut larger=MemBlockDevice::new(registry_blocks_for_entries(160).unwrap());
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            let mut first=BlockRegistry::new(&mut medium,[7;32]).unwrap();
            let mut second=BlockRegistry::new(&mut larger,[9;32]).unwrap();
            let mut ledger=Ledger::new(journal,pool).unwrap();
            ledger.initialize(initial,digest(&registry.encode().unwrap()),&registry).unwrap();
            let grant=ledger.grant([1;16]).unwrap();
            let mut ledger=ledger.relocate_external(1,&mut first).unwrap();
            assert!(ledger.verify_grant(grant).is_err());
            let mut ledger=ledger.relocate_external(2,&mut second).unwrap();
            assert_eq!(ledger.grant([1;16]).unwrap().revision(),3);
            ledger.register(3,entry(2,8,6,0)).unwrap();
            assert_eq!(ledger.grant([2;16]).unwrap().reservation(),entry(2,8,6,0));
        }
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            let mut first=BlockRegistry::new(&mut medium,[7;32]).unwrap();
            let mut ledger=Ledger::new_external(journal,pool,&mut first).unwrap();
            assert!(ledger.grant([1;16]).is_err());
        }
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            let mut second=BlockRegistry::new(&mut larger,[9;32]).unwrap();
            let mut ledger=Ledger::new_external(journal,pool,&mut second).unwrap();
            assert_eq!(ledger.grant([2;16]).unwrap().revision(),4);
        }
    }

    #[test]
    fn located_registry_grows_atomically_and_recovers_ambiguous_nv_commit(){
        use block_dev::MemBlockDevice;
        use crate::nv_checkpoint::BlockSlots;
        use sosofs::shared_policy::journal::authority::nv_extend::NvDigest as WireNvDigest;
        struct Ambiguous{inner:Nv,fail_after:bool}
        impl WireNvDigest for Ambiguous{
            fn read_authenticated(&mut self)->Result<[u8;32],sosofs::FsError>{self.inner.read_authenticated()}
            fn extend_once(&mut self,old:[u8;32],commitment:[u8;32])->Result<[u8;32],sosofs::FsError>{
                let result=self.inner.extend_once(old,commitment)?;
                if self.fail_after{return Err(sosofs::FsError::Io);}
                Ok(result)
            }
        }
        impl NvDigest for Ambiguous{
            fn domain(&self)->Domain{self.inner.domain}
            fn binding(&self)->[u8;32]{self.inner.binding}
        }
        let pool=Pool{identity:[8;32],device_blocks:840,start:2,blocks:800};
        let arena=RegistryArena::new(pool,802,38,0).unwrap();
        assert!(RegistryArena::new(pool,801,38,0).is_err());
        assert!(RegistryArena::new(pool,802,39,0).is_err());
        assert!(RegistryArena::new(pool,802,38,802).is_err());
        let registry=Registry::new(pool,(1u8..=45).map(|id|
            entry(id,2+u64::from(id-1)*6,6,0)).collect()).unwrap();
        let initial=[5;32];let binding=[6;32];
        let mut nv=Ambiguous{inner:Nv{domain:Domain::Capacity,binding,value:initial},fail_after:false};
        let mut checkpoint=MemBlockDevice::new(2);
        let mut disk=MemBlockDevice::new(pool.device_blocks);
        disk.data_mut().fill(0xa5);
        let first=arena.initial_region(45).unwrap();
        assert_eq!(first.blocks(),2);
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            let mut lease=ArenaLease::new(arena,&mut disk).unwrap();
            let mut store=lease.open(first).unwrap();
            let mut ledger=Ledger::new_external(journal,pool,&mut store).unwrap();
            ledger.initialize(initial,digest(&registry.encode().unwrap()),&registry).unwrap();
        }
        let old_checkpoint=checkpoint.clone();
        let old_disk=disk.clone();
        let target;
        nv.fail_after=true;
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let mut journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            assert_eq!(arena.current(&mut journal).unwrap(),(1,first));
            let (revision,source,next)=arena.plan_growth(&mut journal,46).unwrap();
            assert_eq!(source,first);assert_eq!(next.blocks(),4);target=next;
            assert!(arena.plan_growth(&mut journal,45).is_err());
            assert!(arena.plan_growth(&mut journal,10_000).is_err());
            let mut lease=ArenaLease::new(arena,&mut disk).unwrap();
            assert!(lease.relocation(first,first).is_err());
            let (mut from,mut to)=lease.relocation(source,target).unwrap();
            let ledger=Ledger::new_external(journal,pool,&mut from).unwrap();
            assert!(ledger.register_relocated(revision,entry(46,272,6,0),&mut to).is_err());
        }
        // Ambiguous error after extend is resolved by a new journal, not
        // by retrying CAS or by reopening the old region.
        nv.fail_after=false;
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let mut journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            assert_eq!(arena.current(&mut journal).unwrap(),(2,target));
            let other=RegistryArena::new(pool,803,37,0).unwrap();
            assert!(other.current(&mut journal).is_err());
            let mut lease=ArenaLease::new(arena,&mut disk).unwrap();
            let mut store=lease.open(target).unwrap();
            let mut ledger=Ledger::new_external(journal,pool,&mut store).unwrap();
            assert_eq!(ledger.grant([46;16]).unwrap().reservation(),entry(46,272,6,0));
            assert_eq!(ledger.grant([1;16]).unwrap().revision(),2);
        }
        let old_start=first.start() as usize*4096;
        let old_end=old_start+first.blocks() as usize*4096;
        assert_eq!(&disk.data()[old_start..old_end],&old_disk.data()[old_start..old_end]);
        assert_eq!(&disk.data()[..802*4096],&old_disk.data()[..802*4096]);
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            let mut lease=ArenaLease::new(arena,&mut disk).unwrap();
            let mut store=lease.open(first).unwrap();
            let mut ledger=Ledger::new_external(journal,pool,&mut store).unwrap();
            assert!(ledger.grant([1;16]).is_err());
        }
        {
            let mut replay=old_checkpoint;
            let mut slots=BlockSlots::new(&mut replay).unwrap();
            let mut journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            assert!(arena.current(&mut journal).is_err());
        }
    }

    #[test]
    fn automatic_capacity_registration_reuses_or_grows_selected_region(){
        use block_dev::MemBlockDevice;
        use crate::nv_checkpoint::BlockSlots;
        let pool=Pool{identity:[8;32],device_blocks:840,start:2,blocks:800};
        let arena=RegistryArena::new(pool,802,38,0).unwrap();
        let initial=[5;32];let binding=[6;32];
        let mut nv=Nv{domain:Domain::Capacity,binding,value:initial};
        let mut checkpoint=MemBlockDevice::new(2);
        let mut disk=MemBlockDevice::new(pool.device_blocks);
        let registry=Registry::new(pool,(1u8..=44).map(|id|
            entry(id,2+u64::from(id-1)*6,6,0)).collect()).unwrap();
        let location=arena.initial_region(44).unwrap();
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            let mut lease=ArenaLease::new(arena,&mut disk).unwrap();
            let mut store=lease.open(location).unwrap();
            let mut ledger=Ledger::new_external(journal,pool,&mut store).unwrap();
            ledger.initialize(initial,digest(&registry.encode().unwrap()),&registry).unwrap();
        }
        let mut lease=ArenaLease::new(arena,&mut disk).unwrap();
        for (revision,id) in [(1,45u8),(2,46u8),(3,47u8)]{
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            let grant=register_in_arena(journal,arena,&mut lease,revision,
                entry(id,2+u64::from(id-1)*6,6,0)).unwrap();
            assert_eq!(grant.revision(),revision+1);
            let mut journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
            let (now,region)=arena.current(&mut journal).unwrap();
            assert_eq!(now,revision+1);
            if id==45{assert_eq!(region,location);}
            else{assert_eq!(region.blocks(),4);assert_ne!(region,location);}
        }
        let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
        let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
        assert!(register_in_arena(journal,arena,&mut lease,3,entry(48,284,6,0)).is_err());
        let mut journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Capacity,binding).unwrap();
        let (revision,region)=arena.current(&mut journal).unwrap();
        assert_eq!(revision,4);
        let mut store=lease.open(region).unwrap();
        let mut ledger=Ledger::new_external(journal,pool,&mut store).unwrap();
        assert!(ledger.grant([48;16]).is_err());
        assert_eq!(ledger.grant([47;16]).unwrap().revision(),4);
    }

    #[test]
    fn protected_reservation_survives_reopen_and_blocks_raw_staging(){
        use block_dev::MemBlockDevice;
        use crate::{block::{DataKey,BlockContext,Kind},encrypted_storage::{Storage,provision_empty_catalog},
            nv_root,nv_checkpoint::BlockSlots};
        use sosofs::layout::InodePermissions;
        let pool=Pool{identity:[8;32],device_blocks:186,start:2,blocks:184};
        let r=Reservation{device:[1;16],binding:[2;32],key_epoch:1,
            layout:Layout::Packed,start:2,blocks:92,floor:30};
        let other=Reservation{device:[3;16],binding:[4;32],start:94,..r};
        let registry=Registry::new(pool,alloc::vec![r,other]).unwrap();
        let initial=[5;32];
        let mut capacity_nv=Nv{domain:Domain::Capacity,binding:[6;32],value:initial};
        let mut capacity_disk=MemBlockDevice::new(2);
        {
            let mut slots=BlockSlots::new(&mut capacity_disk).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut capacity_nv,&mut slots,Domain::Capacity,[6;32]).unwrap();
            let mut ledger=Ledger::new(journal,pool).unwrap();
            ledger.initialize(initial,digest(&registry.encode().unwrap()),&registry).unwrap();
        }
        let old_capacity=capacity_disk.clone();
        let mut root_nv=Nv{domain:Domain::Root,binding:[7;32],value:[9;32]};
        let mut root_disk=MemBlockDevice::new(2);
        let mut root_slots=BlockSlots::new(&mut root_disk).unwrap();
        let root_journal=nv_checkpoint::Journal::new(&mut root_nv,&mut root_slots,Domain::Root,[7;32]).unwrap();
        let request=GenesisRequest{device:r.device,binding:r.binding,key_epoch:1,layout:r.layout,physical_blocks:r.blocks};
        let mut root=nv_root::Authority::new(root_journal,nv_root::Config{request,initial:[9;32]}).unwrap();
        let key=DataKey::generate(r.device,r.binding,1).unwrap();
        let mut disk=MemBlockDevice::new(pool.device_blocks);
        let pin;
        {
            let mut slots=BlockSlots::new(&mut capacity_disk).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut capacity_nv,&mut slots,Domain::Capacity,[6;32]).unwrap();
            let mut ledger=Ledger::new(journal,pool).unwrap();
            let grant=ledger.grant(r.device).unwrap();
            let mut device=VolumeDevice::new(&mut disk,grant).unwrap();
            let mut authority=ReservedAuthority::new(&mut root,&mut ledger,grant).unwrap();
            provision_empty_catalog(&mut device,&mut authority,&key,request,89,
                InodePermissions{uid:0,gid:0,mode:0o755}).unwrap();
            let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
            pin=storage.create_catalog_file(&mut authority,&key,1,"file",
                InodePermissions{uid:0,gid:0,mode:0o755},1,b"data",89,0).unwrap().1;
        }
        {
            let mut slots=BlockSlots::new(&mut capacity_disk).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut capacity_nv,&mut slots,Domain::Capacity,[6;32]).unwrap();
            let mut ledger=Ledger::new(journal,pool).unwrap();
            let old_grant=ledger.grant(r.device).unwrap();
            let graph={
                let mut device=VolumeDevice::new(&mut disk,old_grant).unwrap();
                let mut authority=ReservedAuthority::new(&mut root,&mut ledger,old_grant).unwrap();
                let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
                let graph=storage.verify_current(&key,89).unwrap();
                assert_eq!(storage.geometry().capacity(&graph).unwrap().allocatable_physical_blocks,60);
                assert!(storage.plan_free_records(&mut authority,&graph,30,0).is_err());
                graph
            };
            ledger.change_floor(old_grant,&mut root,&graph,60).unwrap();
            assert!(ReservedAuthority::new(&mut root,&mut ledger,old_grant).is_err());
            let grant=ledger.grant(r.device).unwrap();
            assert_eq!(grant.reservation().floor,60);
            let before=disk.clone();
            {
                let mut device=VolumeDevice::new(&mut disk,grant).unwrap();
                let mut authority=ReservedAuthority::new(&mut root,&mut ledger,grant).unwrap();
                let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
                let graph=storage.verify_current(&key,89).unwrap();
                assert!(storage.plan_free_records(&mut authority,&graph,1,0).is_err());
                // Group zero is free after the first file commit, but
                // raw stage may not bypass the independently pinned floor.
                let c=BlockContext{device:r.device,key_epoch:1,generation:pin.generation+1,
                    physical:2,owner:3,logical:0,kind:Kind::Data};
                assert!(storage.stage(&mut authority,&graph,&key,c,&[0;4096]).is_err());
            }
            assert_eq!(disk.data(),before.data());
            assert_eq!(root.current().unwrap(),pin);
        }
        // Physical region of the other volume and the pool guard remain untouched.
        assert!(disk.data()[..2*4096].iter().all(|&b|b==0));
        assert!(disk.data()[94*4096..].iter().all(|&b|b==0));
        let mut rollback=old_capacity;
        let mut slots=BlockSlots::new(&mut rollback).unwrap();
        let journal=nv_checkpoint::Journal::new(&mut capacity_nv,&mut slots,Domain::Capacity,[6;32]).unwrap();
        let mut ledger=Ledger::new(journal,pool).unwrap();
        assert!(ledger.grant(r.device).is_err());
    }

}
