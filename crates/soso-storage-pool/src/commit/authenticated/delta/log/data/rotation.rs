//! Two independently provisioned disjoint metadata banks. Bank identity
//! is selected by a second monotonic authority, not by scanning for the
//! newest log. The map authority still commits each data transaction.
//! Both bank handles and the data device must be held under one exclusive
//! physical lease, with a binding covering all three actual ranges.
use super::*;
use block_dev::BlockError;
const MAGIC:&[u8;8]=b"SOSPBN01";
pub const BANK_PIN_BYTES:usize=144;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct BankPin{
    pub binding:[u8;32],
    pub revision:u64,
    pub bank:u8,
    pub base:MapPin,
}
impl BankPin{
    pub fn encode(self)->Result<[u8;BANK_PIN_BYTES],CommitError>{
        if self.binding==[0;32] || self.revision==0 || self.bank>1 ||
            self.bank!=((self.revision-1)&1) as u8{return Err(CommitError::Corrupt);}
        let mut bytes=[0;BANK_PIN_BYTES];
        bytes[..8].copy_from_slice(MAGIC);bytes[8..40].copy_from_slice(&self.binding);
        bytes[40..48].copy_from_slice(&self.revision.to_le_bytes());bytes[48]=self.bank;
        bytes[56..].copy_from_slice(&self.base.encode()?);Ok(bytes)
    }
    pub fn decode(bytes:&[u8])->Result<Self,CommitError>{
        if bytes.len()!=BANK_PIN_BYTES || &bytes[..8]!=MAGIC{return Err(CommitError::Corrupt);}
        let pin=Self{binding:bytes[8..40].try_into().unwrap(),revision:read_u64(&bytes[40..48]),
            bank:bytes[48],base:MapPin::decode(&bytes[56..])?};
        if pin.encode()?.as_slice()!=bytes{return Err(CommitError::Corrupt);}Ok(pin)
    }
}
pub trait BankAuthority{
    fn current(&mut self)->Result<BankPin,CommitError>;
    fn compare_exchange(&mut self,old:BankPin,next:BankPin)->Result<(),CommitError>;
}
pub struct Banks<B:BlockDevice,S:BankAuthority>{
    devices:[B;2],selector:S,selected:BankPin,
}
impl<B:BlockDevice,S:BankAuthority> Banks<B,S>{
    fn open(devices:[B;2],mut selector:S,binding:[u8;32])->Result<Self,CommitError>{
        let selected=selector.current()?;selected.encode()?;
        if selected.binding!=binding || devices.iter().any(|d|d.block_count()<2){
            return Err(CommitError::Geometry);
        }
        Ok(Self{devices,selector,selected})
    }
}
impl<B:BlockDevice,S:BankAuthority> BlockDevice for Banks<B,S>{
    fn block_count(&self)->u64{self.devices[self.selected.bank as usize].block_count()}
    fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),BlockError>{
        self.devices[self.selected.bank as usize].read_block(n,out)
    }
    fn write_block(&mut self,n:u64,bytes:&Block)->Result<(),BlockError>{
        self.devices[self.selected.bank as usize].write_block(n,bytes)
    }
    fn flush(&mut self)->Result<(),BlockError>{self.devices[self.selected.bank as usize].flush()}
    fn invalidate_block(&mut self,n:u64){self.devices[self.selected.bank as usize].invalidate_block(n)}
    fn invalidate_all(&mut self){self.devices[self.selected.bank as usize].invalidate_all()}
    fn last_read_cached(&self)->bool{self.devices[self.selected.bank as usize].last_read_cached()}
}

/// Read-only sizing for a future authenticated bank relocation.
/// A candidate range is not reserved, and grants NO permission for I/O.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct GrowthPlan{
    pub expected:MapPin,
    pub next:MapPin,
    pub current_map_bytes:usize,
    pub next_map_bytes:usize,
    pub base_blocks:u64,
    pub delta_blocks:u64,
    pub active_free_blocks:u64,
    pub alternate_blocks:u64,
    pub jointly_free_run:Option<u64>,
}
impl GrowthPlan{
    pub fn required_bank_blocks(self)->u64{self.base_blocks+self.delta_blocks}
}

/// First-fit over the intersection of both free maps, bounded by the
/// remaining unreserved space in BOTH. A block released or allocated
/// by the planned transaction is not available for metadata staging.
/// No on-disk write or allocation occurs here.
fn joint_free_run(old:&Allocator,next:&Allocator,blocks:u64)->Option<u64>{
    if blocks==0 || blocks>old.shared_free_blocks().min(next.shared_free_blocks()){return None;}
    let mut left=old.free.iter();let mut right=next.free.iter();
    let mut a=left.next();let mut b=right.next();
    while let (Some((&s,&n)),Some((&t,&m)))=(a,b){
        let end=(s+n).min(t+m);let start=s.max(t);
        if end.saturating_sub(start)>=blocks{return Some(start);}
        if s+n<=t+m{a=left.next();}else{b=right.next();}
    }
    None
}

pub struct Rotating<B:BlockDevice,D:BlockDevice,A:MapAuthority,S:BankAuthority>{
    session:DataLog<Banks<B,S>,D,A>,
}
impl<B:BlockDevice,D:BlockDevice,A:MapAuthority,S:BankAuthority> Rotating<B,D,A,S>{
    pub fn open(devices:[B;2],data:D,mut authority:A,selector:S,bank_binding:[u8;32],
        pool_binding:[u8;32],start:u64,blocks:u64,map_capacity:usize)->Result<Self,CommitError>{
        let mut banks=Banks::open(devices,selector,bank_binding)?;
        let selected=banks.selected;
        let pin=authority.current()?;
        if selected.base.binding!=pool_binding || selected.base.generation>pin.generation{
            return Err(CommitError::Conflict);
        }
        let count=banks.block_count();
        let (kind,base,_,_)=read_record(&mut banks,&authority,0,count)?;
        if kind!=BASE || base!=selected.base{return Err(CommitError::Corrupt);}
        let mut session=DataLog::open(banks,data,authority,pool_binding,start,blocks,map_capacity)?;
        if session.log.dev.selector.current()?!=selected{return Err(CommitError::Conflict);}
        Ok(Self{session})
    }
    pub fn pin(&self)->Result<MapPin,CommitError>{self.session.pin()}
    pub fn snapshot(&self)->Result<crate::Snapshot,CommitError>{self.session.snapshot()}
    pub fn bank(&self)->Result<BankPin,CommitError>{self.pin()?;Ok(self.session.log.dev.selected)}
    /// Size a base plus the exact next delta without the currently
    /// provisioned bank/codec budget. The format's checked lengths
    /// still apply. The plan is tied to both complete map pins and is
    /// only advisory until a separate location/ownership commit exists.
    pub fn plan_growth(&self,expected:MapPin,candidate:&Allocator)->Result<GrowthPlan,CommitError>{
        if self.pin()?!=expected{return Err(CommitError::StaleGeneration);}
        let log=&self.session.log;
        let old=&log.active;
        let current_map_bytes=image::encoded_len(old,usize::MAX)?;
        let next_map_bytes=image::encoded_len(candidate,usize::MAX)?;
        let (next,delta)=super::super::super::encode(&log.authority,expected,old,candidate,
            usize::MAX,usize::MAX)?;
        let base_blocks=end_of(0,current_map_bytes,u64::MAX)?;
        let combined=end_of(base_blocks,delta.len(),u64::MAX)?;
        Ok(GrowthPlan{expected,next,current_map_bytes,next_map_bytes,base_blocks,
            delta_blocks:combined-base_blocks,
            active_free_blocks:log.blocks.checked_sub(log.end).ok_or(CommitError::Corrupt)?,
            alternate_blocks:log.dev.devices[1-log.dev.selected.bank as usize].block_count(),
            jointly_free_run:joint_free_run(old,candidate,combined)})
    }
    pub fn read(&mut self,id:VolumeId,logical:u64,out:&mut DataBlock)->Result<(),CommitError>{
        self.session.read(id,logical,out)
    }
    /// Rotate only to the independently known inactive region. Verify
    /// the new base, commit the selector, then switch the in-memory
    /// bank. The previous bank remains untouched until a later rotation.
    /// No map revision change and no data I/O. Any uncertain result
    /// requires recovery of both authorities and reset/drain of devices.
    pub fn rotate(&mut self)->Result<BankPin,CommitError>{
        self.session.check()?;
        let log=&mut self.session.log;
        let old=log.dev.selected;let pin=log.pin;
        let next=BankPin{binding:old.binding,revision:old.revision.checked_add(1)
            .ok_or(CommitError::GenerationOverflow)?,bank:1-old.bank,base:pin};
        next.encode()?;
        let bytes=image::encode_with_capacity(&log.active,pin.generation,log.map_capacity)?;
        let target=&mut log.dev.devices[next.bank as usize];
        let count=target.block_count();end_of(0,bytes.len(),count)?;
        log.fenced=true;
        if log.authority.current()?!=pin || log.dev.selector.current()?!=old{
            return Err(CommitError::Conflict);
        }
        // Retire only the inactive bank's header, then stage the base.
        // Old tail is irrelevant: recovery stops at the selected pin.
        let end=write_record(target,&log.authority,0,count,BASE,pin,&bytes)?;
        log.dev.selector.compare_exchange(old,next)?;
        if log.dev.selector.current()?!=next || log.authority.current()?!=pin{
            return Err(CommitError::Conflict);
        }
        log.dev.selected=next;log.end=end;log.blocks=count;log.fenced=false;
        Ok(next)
    }
    /// When the next delta does not fit, compact automatically if both
    /// the base and delta fit in the alternate physical bank. No retry
    /// following I/O or NV errors. Exhaustion is a geometry constraint.
    pub fn publish(&mut self,expected:MapPin,candidate:Allocator,writes:&[NewBlock<'_>])
        ->Result<MapPin,CommitError>{
        self.ensure_room(expected,&candidate)?;
        self.session.publish(expected,candidate,writes)
    }
    fn ensure_room(&mut self,expected:MapPin,candidate:&Allocator)->Result<(),CommitError>{
        if self.pin()?!=expected{return Err(CommitError::StaleGeneration);}
        let log=&self.session.log;
        let (_,delta)=super::super::super::encode(&log.authority,expected,&log.active,candidate,
            log.map_capacity,usize::MAX)?;
        if end_of(log.end,delta.len(),log.blocks).is_err(){
            let base=image::encode_with_capacity(&log.active,expected.generation,log.map_capacity)?;
            let target=log.dev.devices[1-log.dev.selected.bank as usize].block_count();
            let end=end_of(0,base.len(),target)?;
            end_of(end,delta.len(),target)?;
            self.rotate()?;
        }
        Ok(())
    }
    // Classified operations can only enter through the locator-checked
    // helpers below. Keep the underlying DataLog private.
    fn apply_inner(&mut self,expected:MapPin,candidate:Allocator,writes:&[NewBlock<'_>])
        ->Result<MapPin,CommitError>{
        self.ensure_room(expected,&candidate)?;
        self.session.publish_inner(expected,candidate,writes)
    }
    fn candidate(&self)->Result<Allocator,CommitError>{
        self.session.check()?;
        let old=&self.session.log.active;
        Allocator::restore(old.start,old.total,&old.snapshot()).map_err(CommitError::Allocation)
    }
    fn check_registry(&self,loc:RegistryAllocation)->Result<(),CommitError>{
        self.session.check()?;
        if loc.pool!=self.pin()?.binding || loc.birth>self.pin()?.generation{
            return Err(CommitError::Conflict);
        }
        let v=self.session.log.active.volumes.get(&loc.volume).ok_or(CommitError::Corrupt)?;
        if v.registry!=Some(crate::RegistryTag{owner:loc.owner,birth:loc.birth}) ||
            v.capacity!=loc.blocks || v.used!=loc.blocks{
            return Err(CommitError::Corrupt);
        }
        Ok(())
    }

    /// Allocate a new immutable blob from the general free extent map.
    /// No fixed reserve or physical contiguity requirement. Preserve all
    /// persistent guarantees; do not free any predecessor here. Each
    /// allocation has a fresh monotonic birth even if its ID was reused.
    /// The caller must commit its own independently authenticated locator
    /// after verifying this blob, and fence all consumers on ambiguity.
    pub fn stage_registry(&mut self,owner:[u8;32],bytes:&[u8])
        ->Result<RegistryAllocation,CommitError>{
        if owner==[0;32] || bytes.is_empty(){return Err(CommitError::InvalidDataWrite);}
        let expected=self.pin()?;
        let birth=expected.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
        let blocks=u64::try_from(bytes.len().div_ceil(DATA_BLOCK_BYTES))
            .map_err(|_|CommitError::InvalidDataWrite)?;
        let mut a=self.candidate()?;
        if blocks>a.shared_free_blocks(){return Err(CommitError::Allocation(crate::Error::ReservedSpace));}
        let mut id=1u64;
        for &used in a.volumes.keys(){
            if used>id{break;}
            if used==id{id=id.checked_add(1).ok_or(CommitError::Allocation(crate::Error::NoSpace))?;}
        }
        a.create_volume(id,blocks).map_err(CommitError::Allocation)?;
        let mut logical=0;
        while logical<blocks{
            let run=*a.free.values().next().ok_or(CommitError::Allocation(crate::Error::NoSpace))?;
            let n=run.min(blocks-logical);
            a.allocate(id,logical,n,1).map_err(CommitError::Allocation)?;
            logical+=n;
        }
        a.mark_registry(id,crate::RegistryTag{owner,birth}).map_err(CommitError::Allocation)?;
        let mut pages=Vec::new();
        pages.try_reserve_exact(bytes.len().div_ceil(DATA_BLOCK_BYTES))
            .map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        for chunk in bytes.chunks(DATA_BLOCK_BYTES){
            let mut page=[0;DATA_BLOCK_BYTES];page[..chunk.len()].copy_from_slice(chunk);pages.push(page);
        }
        let mut writes=Vec::new();
        writes.try_reserve_exact(pages.len()).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        for (i,page) in pages.iter().enumerate(){
            writes.push(NewBlock{volume:id,logical:i as u64,data:page});
        }
        self.apply_inner(expected,a,&writes)?;
        let loc=RegistryAllocation{pool:expected.binding,owner,birth,volume:id,blocks};
        self.check_registry(loc)?;
        if self.read_registry(loc,bytes.len())?!=bytes{
            self.session.log.fenced=true;return Err(CommitError::Corrupt);
        }
        Ok(loc)
    }

    /// Read only the exact allocated registry incarnation. The caller
    /// must verify its content against the independent registry pin.
    pub fn read_registry(&mut self,loc:RegistryAllocation,len:usize)->Result<Vec<u8>,CommitError>{
        self.check_registry(loc)?;
        if len==0 || u64::try_from(len.div_ceil(DATA_BLOCK_BYTES)).ok()!=Some(loc.blocks){
            return Err(CommitError::Corrupt);
        }
        let mut out=Vec::new();
        out.try_reserve_exact(len).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        let mut page=[0;DATA_BLOCK_BYTES];
        for i in 0..loc.blocks{
            self.session.read_inner(loc.volume,i,&mut page)?;
            let used=(len-out.len()).min(DATA_BLOCK_BYTES);
            out.extend_from_slice(&page[..used]);
            if page[used..].iter().any(|b|*b!=0){return Err(CommitError::Corrupt);}
        }
        Ok(out)
    }

    /// Trusted offline reclamation. The owner is the independently
    /// provisioned registry NV binding. The caller MUST authenticate the
    /// current registry selection and its contents while holding both
    /// exclusive leases, or prove explicit unused genesis when keep=None.
    /// Do not call on an ambiguous or unavailable registry authority.
    /// No other owner, normal volume or selected incarnation is freed.
    pub fn reclaim_registries(&mut self,owner:[u8;32],keep:Option<RegistryAllocation>)
        ->Result<u64,CommitError>{
        if owner==[0;32]{return Err(CommitError::Corrupt);}
        if let Some(loc)=keep{
            if loc.owner!=owner{return Err(CommitError::Corrupt);}
            self.check_registry(loc)?;
        }
        let expected=self.pin()?;
        let mut a=self.candidate()?;
        let mut dead=Vec::new();
        for (&id,v) in &a.volumes{
            if v.registry.is_some_and(|t|t.owner==owner) &&
                !keep.is_some_and(|k|k.volume==id){
                dead.try_reserve(1).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
                dead.push(id);
            }
        }
        if dead.is_empty(){return Ok(0);}
        let mut blocks=0;
        for id in dead{
            blocks+=a.used_blocks(id).map_err(CommitError::Allocation)?;
            a.remove_registry(id).map_err(CommitError::Allocation)?;
        }
        self.apply_inner(expected,a,&[])?;
        Ok(blocks)
    }

    #[cfg(test)]
    pub(crate) fn into_parts(self)->([B;2],D,A,S){
        let (banks,data,authority)=self.session.into_parts();
        (banks.devices,data,authority,banks.selector)
    }
}

use crate::device::lease::{IncrementalGeometry,Region};
impl<'a,'d,D:BlockDevice,A:MapAuthority,S:BankAuthority>
    Rotating<Region<'a,'d,D>,Region<'a,'d,D>,A,S>{
    /// Installed-profile entrypoint for explicitly leased ranges. The
    /// selector binding is derived from the exact physical geometry,
    /// ordered banks, independent device identity, pool and codec budget.
    /// It must have been provisioned in the independent NV selector.
    /// This does not discover or authenticate hardware by itself.
    pub fn open_leased(banks:[Region<'a,'d,D>;2],data:Region<'a,'d,D>,
        authority:A,selector:S,geometry:IncrementalGeometry,device:[u8;32],
        pool_binding:[u8;32],map_capacity:usize)->Result<Self,CommitError>{
        geometry.check_regions(&banks,&data)?;
        let binding=authority.sha256(&geometry.binding_material(device,pool_binding,map_capacity)?);
        Self::open(banks,data,authority,selector,binding,pool_binding,
            geometry.data_start(),geometry.data_blocks(),map_capacity)
    }
}

use crate::commit::authenticated::encrypted::EncryptedAllocation;
impl<B:BlockDevice,D:BlockDevice,A:MapAuthority,S:BankAuthority> Rotating<B,D,A,S>{
    pub fn create_encrypted(&mut self,owner:[u8;32],blocks:u64,guarantee:u64,floor:u64)->Result<EncryptedAllocation,CommitError>{
        let pin=self.pin()?;let birth=pin.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
        let mut a=self.candidate()?;
        let mut id=1u64;for &used in a.volumes.keys(){if used>id{break;}if used==id{id=id.checked_add(1).ok_or(CommitError::Allocation(crate::Error::NoSpace))?;}}
        a.create_volume(id,blocks).map_err(CommitError::Allocation)?;
        a.set_policy(id,crate::Policy{limit:blocks,guarantee}).map_err(CommitError::Allocation)?;
        a.mark_encrypted(id,crate::EncryptedTag{owner,birth,floor,role:crate::EncryptedRole::Unclassified}).map_err(CommitError::Allocation)?;
        self.apply_inner(pin,a,&[])?;
        Ok(EncryptedAllocation{pool:pin.binding,owner,birth,volume:id,blocks,floor,guarantee})
    }
    pub fn encrypted_allocation(&self,owner:[u8;32])->Result<EncryptedAllocation,CommitError>{
        let pin=self.pin()?;
        let (&id,v)=self.session.log.active.volumes.iter().find(|(_,v)|v.encrypted.is_some_and(|t|t.owner==owner)).ok_or(CommitError::Corrupt)?;
        Ok(EncryptedAllocation{pool:pin.binding,owner,birth:v.encrypted.ok_or(CommitError::Corrupt)?.birth,volume:id,blocks:v.capacity,floor:v.encrypted.ok_or(CommitError::Corrupt)?.floor,guarantee:v.policy.guarantee})
    }
    pub fn borrow_encrypted(&mut self,loc:EncryptedAllocation)->Result<RotatingEncryptedDevice<'_,B,D,A,S>,CommitError>{
        if self.encrypted_allocation(loc.owner)?!=loc{return Err(CommitError::Conflict);}
        Ok(RotatingEncryptedDevice{pool:self,loc,failed:false})
    }
}

pub struct RotatingEncryptedDevice<'a,B:BlockDevice,D:BlockDevice,A:MapAuthority,S:BankAuthority>{pool:&'a mut Rotating<B,D,A,S>,loc:EncryptedAllocation,failed:bool}
impl<B:BlockDevice,D:BlockDevice,A:MapAuthority,S:BankAuthority> RotatingEncryptedDevice<'_,B,D,A,S>{
    fn ready(&self)->Result<(),CommitError>{
        if self.failed || self.pool.encrypted_allocation(self.loc.owner)?!=self.loc{return Err(CommitError::Poisoned);}Ok(())
    }
    fn write_batch(&mut self,writes:&[(u64,&Block)])->Result<(),CommitError>{
        self.ready()?;
        if writes.is_empty(){return Ok(());}
        let pin=self.pool.pin()?;let mut a=self.pool.candidate()?;
        crate::commit::authenticated::encrypted::prepare_batch(&mut a,self.loc.volume,writes)?;
        let mut blocks=Vec::new();
        blocks.try_reserve_exact(writes.len()).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        for &(n,data) in writes{blocks.push(NewBlock{volume:self.loc.volume,logical:n,data});}
        self.pool.apply_inner(pin,a,&blocks)?;Ok(())
    }
}
impl<B:BlockDevice,D:BlockDevice,A:MapAuthority,S:BankAuthority> BlockDevice for RotatingEncryptedDevice<'_,B,D,A,S>{
    fn block_count(&self)->u64{self.loc.blocks}
    fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),BlockError>{
        out.fill(0);if n>=self.loc.blocks{return Err(BlockError::OutOfRange);}
        let result=self.ready().and_then(|_|self.pool.session.read_inner(self.loc.volume,n,out));
        if result.is_err(){out.fill(0);self.failed=true;}result.map_err(|_|BlockError::Io)
    }
    fn write_block(&mut self,n:u64,bytes:&Block)->Result<(),BlockError>{
        if n>=self.loc.blocks{return Err(BlockError::OutOfRange);}
        self.write_block_batch(&[(n,bytes)])
    }
    fn write_block_batch(&mut self,writes:&[(u64,&Block)])->Result<(),BlockError>{
        if writes.iter().any(|(n,_)|*n>=self.loc.blocks){return Err(BlockError::OutOfRange);}
        let result=self.write_batch(writes);if result.is_err(){self.failed=true;}result.map_err(|_|BlockError::Io)
    }
    fn flush(&mut self)->Result<(),BlockError>{self.ready().map_err(|_|BlockError::Io)}
}
