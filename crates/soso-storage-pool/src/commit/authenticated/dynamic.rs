//! Experimental dynamic shadow-map profile. A single independent NV
//! selector authenticates both location and canonical MapPin, avoiding
//! a cyclic dependency on disk metadata for bootstrap. NOT an upgrade
//! or fallback for the fixed-bank incremental profile.
//!
//! The metadata bank is an immutable classified allocation in the
//! selected map. Only this module may replace it; no RegistryPool API
//! is exposed. Source/destination share the general free extent map.
//! Each publication writes a full shadow map; extent-level deltas and
//! migration from the fixed-bank selector are future work.
use super::*;
use block_dev::{Block,BlockDevice,BLOCK_SIZE};

// v2 authenticates each fragment before following its next pointer.
// v1 was an experimental contiguous bank and is not implicitly opened.
const MAGIC:&[u8;8]=b"SOSPDY02";
const PAGE_HEADER:usize=40;
const PAGE_PAYLOAD:usize=BLOCK_SIZE-PAGE_HEADER;
pub const PIN_SIZE:usize=208;
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct LocationPin{
    pub device:[u8;32],
    pub start:u64,
    pub blocks:u64,
    pub bank_start:u64,
    pub bank_blocks:u64,
    pub bank_volume:VolumeId,
    pub len:u64,
    pub map:MapPin,
    pub head_digest:[u8;32],
}
impl LocationPin{
    pub fn encode(self)->Result<[u8;PIN_SIZE],CommitError>{
        let end=self.start.checked_add(self.blocks).ok_or(CommitError::Geometry)?;
        if self.device==[0;32] || self.device==self.map.binding || self.blocks==0 ||
            self.bank_volume==0 || self.bank_blocks==0 || self.len==0 ||
            self.len>u32::MAX as u64 || self.len.div_ceil(PAGE_PAYLOAD as u64)!=self.bank_blocks ||
            self.bank_blocks>self.blocks || self.head_digest==[0;32] ||
            self.bank_start<self.start || self.bank_start>=end{
            return Err(CommitError::Geometry);
        }
        let mut bytes=[0;PIN_SIZE];
        bytes[..8].copy_from_slice(MAGIC);bytes[8..40].copy_from_slice(&self.device);
        for (i,n) in [self.start,self.blocks,self.bank_start,self.bank_blocks,self.bank_volume,self.len].into_iter().enumerate(){
            bytes[40+i*8..48+i*8].copy_from_slice(&n.to_le_bytes());
        }
        bytes[88..176].copy_from_slice(&self.map.encode()?);
        bytes[176..].copy_from_slice(&self.head_digest);
        Ok(bytes)
    }
    pub fn decode(bytes:&[u8])->Result<Self,CommitError>{
        if bytes.len()!=PIN_SIZE || &bytes[..8]!=MAGIC{return Err(CommitError::Corrupt);}
        let pin=Self{device:bytes[8..40].try_into().unwrap(),start:read_u64(&bytes[40..48]),
            blocks:read_u64(&bytes[48..56]),bank_start:read_u64(&bytes[56..64]),
            bank_blocks:read_u64(&bytes[64..72]),bank_volume:read_u64(&bytes[72..80]),
            len:read_u64(&bytes[80..88]),map:MapPin::decode(&bytes[88..176])?,
            head_digest:bytes[176..].try_into().unwrap()};
        if pin.encode()?.as_slice()!=bytes{return Err(CommitError::Corrupt);}Ok(pin)
    }
    pub fn successor(self,next:Self)->Result<(),CommitError>{
        self.encode()?;next.encode()?;
        if self.device!=next.device || self.start!=next.start || self.blocks!=next.blocks ||
            self.map.binding!=next.map.binding ||
            self.map.generation.checked_add(1)!=Some(next.map.generation) ||
            self.bank_start==next.bank_start{
            return Err(CommitError::Conflict);
        }
        Ok(())
    }
}
/// Independent monotonic location+map authority. Hash must be SHA-256
/// in real deployments. Any ambiguous CAS requires complete reopen.
pub trait LocationAuthority{
    fn current(&mut self)->Result<LocationPin,CommitError>;
    fn compare_exchange(&mut self,old:LocationPin,next:LocationPin)->Result<(),CommitError>;
    fn sha256(&self,bytes:&[u8])->[u8;32];
}

fn clone_map(a:&Allocator)->Result<Allocator,CommitError>{
    Allocator::restore(a.start,a.total,&a.snapshot()).map_err(CommitError::Allocation)
}
fn free_id(a:&Allocator)->Result<VolumeId,CommitError>{
    let mut id=1u64;
    for &used in a.volumes.keys(){
        if used>id{break;}
        if used==id{id=id.checked_add(1).ok_or(CommitError::Allocation(crate::Error::NoSpace))?;}
    }
    Ok(id)
}
// Ordered prefix of jointly free runs. Both maps' outstanding
// guarantees must remain satisfiable. Do not consume a range freed by
// this transaction, even if it is free in the candidate.
fn joint_runs(old:&Allocator,next:&Allocator,blocks:u64)->Result<Vec<crate::Extent>,CommitError>{
    if blocks==0 || blocks>old.shared_free_blocks().min(next.shared_free_blocks()){
        return Err(CommitError::Allocation(crate::Error::ReservedSpace));
    }
    let mut runs=Vec::new();let mut logical=0;
    let mut l=old.free.iter();let mut r=next.free.iter();
    let mut a=l.next();let mut b=r.next();
    while let (Some((&s,&n)),Some((&t,&m)))=(a,b){
        let start=s.max(t);let end=(s+n).min(t+m);
        let count=end.saturating_sub(start).min(blocks-logical);
        if count!=0{
            runs.try_reserve(1).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
            runs.push(crate::Extent{logical,physical:start,blocks:count});
            logical+=count;
            if logical==blocks{return Ok(runs);}
        }
        if s+n<=t+m{a=l.next();}else{b=r.next();}
    }
    Err(CommitError::Allocation(crate::Error::NoSpace))
}
fn reserve(a:&mut Allocator,id:VolumeId,owner:[u8;32],birth:u64,runs:&[crate::Extent],blocks:u64)
    ->Result<(),CommitError>{
    if blocks>a.shared_free_blocks(){return Err(CommitError::Allocation(crate::Error::ReservedSpace));}
    a.create_volume(id,blocks).map_err(CommitError::Allocation)?;
    for &e in runs{a.restore_extent(id,e).map_err(CommitError::Allocation)?;}
    a.mark_registry(id,crate::RegistryTag{owner,birth}).map_err(CommitError::Allocation)
}
fn physical(a:&Allocator,id:VolumeId,logical:u64)->Result<u64,CommitError>{
    a.translate(id,logical).map_err(CommitError::Allocation)?.ok_or(CommitError::Corrupt)
}
fn page_bytes(bytes:&[u8],index:usize,next:u64,next_digest:[u8;32])->Result<Block,CommitError>{
    let offset=index.checked_mul(PAGE_PAYLOAD).ok_or(CommitError::Geometry)?;
    let used=bytes.get(offset..).ok_or(CommitError::Geometry)?;
    if used.is_empty(){return Err(CommitError::Corrupt);}
    let n=used.len().min(PAGE_PAYLOAD);
    let mut page=[0;BLOCK_SIZE];
    page[..8].copy_from_slice(&next.to_le_bytes());page[8..40].copy_from_slice(&next_digest);
    page[PAGE_HEADER..PAGE_HEADER+n].copy_from_slice(&used[..n]);
    Ok(page)
}
fn chain_digest(a:&Allocator,id:VolumeId,bytes:&[u8],authority:&impl LocationAuthority)
    ->Result<[u8;32],CommitError>{
    let count=bytes.len().div_ceil(PAGE_PAYLOAD);
    let mut next=0;let mut digest=[0;32];
    for i in (0..count).rev(){
        let page=page_bytes(bytes,i,next,digest)?;
        digest=authority.sha256(&page);
        if digest==[0;32]{return Err(CommitError::Corrupt);}
        next=physical(a,id,i as u64)?;
    }
    Ok(digest)
}
fn check_bank(a:&Allocator,pin:LocationPin)->Result<(),CommitError>{
    let v=a.volumes.get(&pin.bank_volume).ok_or(CommitError::Corrupt)?;
    if v.registry!=Some(crate::RegistryTag{owner:pin.device,birth:pin.map.generation}) ||
        v.encrypted.is_some() || v.capacity!=pin.bank_blocks || v.used!=pin.bank_blocks ||
        v.policy!=(crate::Policy{limit:pin.bank_blocks,guarantee:0}) ||
        physical(a,pin.bank_volume,0)?!=pin.bank_start ||
        a.volumes.iter().any(|(&id,v)|id!=pin.bank_volume && (v.registry.is_some() || v.encrypted.is_some())){
        return Err(CommitError::Corrupt);
    }
    Ok(())
}
/// Fixed point: reservation records themselves consume map bytes.
/// Growing the deterministic prefix can only add extent records;
/// repeat until the exact encoded size fits. No arbitrary attempt cap:
/// each iteration grows the requested physical pages or terminates.
fn build(authority:&impl LocationAuthority,device:[u8;32],pool:[u8;32],generation:u64,
    old:&Allocator,mut candidate:Allocator)->Result<(LocationPin,Allocator,Vec<u8>),CommitError>{
    let id=free_id(&candidate)?;
    let mut blocks=1;
    let len=loop{
        let runs=joint_runs(old,&candidate,blocks)?;
        reserve(&mut candidate,id,device,generation,&runs,blocks)?;
        let len=image::encoded_len(&candidate,usize::MAX)?;
        let required=u64::try_from(len.div_ceil(PAGE_PAYLOAD)).map_err(|_|CommitError::Geometry)?;
        if required==blocks{break len;}
        if required<blocks{return Err(CommitError::Corrupt);}
        candidate.remove_registry(id).map_err(CommitError::Allocation)?;
        blocks=required;
    };
    validate_transition(old,&candidate)?;
    let bytes=image::encode_with_capacity(&candidate,generation,usize::MAX)?;
    if bytes.len()!=len{return Err(CommitError::Corrupt);}
    let pin=LocationPin{device,start:candidate.start,blocks:candidate.total,
        bank_start:physical(&candidate,id,0)?,bank_blocks:blocks,bank_volume:id,len:len as u64,
        map:MapPin{binding:pool,generation,
            slot:((generation.checked_sub(1).ok_or(CommitError::GenerationOverflow)?)&1) as u8,
            digest:authority.sha256(&bytes)},head_digest:chain_digest(&candidate,id,&bytes,authority)?};
    pin.encode()?;check_bank(&candidate,pin)?;
    Ok((pin,candidate,bytes))
}
fn fresh<D:BlockDevice>(dev:&mut D,n:u64,out:&mut Block)->Result<(),CommitError>{
    out.fill(0);dev.invalidate_block(n);
    if dev.read_block(n,out).is_err() || dev.last_read_cached(){
        out.fill(0);return Err(CommitError::Io);
    }Ok(())
}
fn read_map<D:BlockDevice,A:LocationAuthority>(dev:&mut D,authority:&A,pin:LocationPin)
    ->Result<(Allocator,Vec<u8>),CommitError>{
    pin.encode()?;
    if dev.block_count()!=pin.blocks{return Err(CommitError::Geometry);}
    let len=usize::try_from(pin.len).map_err(|_|CommitError::Geometry)?;
    let count=usize::try_from(pin.bank_blocks).map_err(|_|CommitError::Geometry)?;
    let mut bytes=Vec::new();bytes.try_reserve_exact(len).map_err(|_|ImageError::TooLarge)?;
    let mut locations=Vec::new();locations.try_reserve_exact(count).map_err(|_|ImageError::TooLarge)?;
    let mut page=[0;BLOCK_SIZE];let mut address=pin.bank_start;let mut digest=pin.head_digest;
    for i in 0..count{
        if address<pin.start || address-pin.start>=pin.blocks || digest==[0;32]{
            return Err(CommitError::Corrupt);
        }
        fresh(dev,address-pin.start,&mut page)?;
        // A pointer from disk is never followed until its containing
        // page has been verified against the authenticated digest.
        if authority.sha256(&page)!=digest{return Err(CommitError::Corrupt);}
        locations.push(address);
        let n=(len-bytes.len()).min(PAGE_PAYLOAD);
        bytes.extend_from_slice(&page[PAGE_HEADER..PAGE_HEADER+n]);
        if page[PAGE_HEADER+n..].iter().any(|b|*b!=0){return Err(CommitError::Corrupt);}
        address=read_u64(&page[..8]);digest=page[8..40].try_into().unwrap();
        if i+1==count && (address!=0 || digest!=[0;32]){return Err(CommitError::Corrupt);}
    }
    if bytes.len()!=len || authority.sha256(&bytes)!=pin.map.digest{return Err(CommitError::Corrupt);}
    let (generation,a)=image::decode_with_capacity(&bytes,pin.start,pin.blocks,len)?;
    if generation!=pin.map.generation || image::encode_with_capacity(&a,generation,len)?!=bytes{
        return Err(CommitError::Corrupt);
    }
    check_bank(&a,pin)?;
    // The independently reconstructed allocator must own EVERY page
    // of the exact chain in logical order, not merely its first page.
    for (i,p) in locations.into_iter().enumerate(){
        if physical(&a,pin.bank_volume,i as u64)?!=p{return Err(CommitError::Corrupt);}
    }
    Ok((a,bytes))
}
fn write_map<D:BlockDevice,A:LocationAuthority>(dev:&mut D,authority:&A,pin:LocationPin,
    a:&Allocator,bytes:&[u8])->Result<(),CommitError>{
    pin.encode()?;check_bank(a,pin)?;
    if dev.block_count()!=pin.blocks || u64::try_from(bytes.len()).ok()!=Some(pin.len) ||
        authority.sha256(bytes)!=pin.map.digest ||
        chain_digest(a,pin.bank_volume,bytes,authority)?!=pin.head_digest{return Err(CommitError::Geometry);}
    let mut next=0;let mut digest=[0;32];
    // Write tail first. No page in this shadow chain belongs to the
    // currently selected map; publication still occurs only after flush.
    for i in (0..bytes.len().div_ceil(PAGE_PAYLOAD)).rev(){
        let page=page_bytes(bytes,i,next,digest)?;
        let address=physical(a,pin.bank_volume,i as u64)?;
        dev.write_block(address-pin.start,&page).map_err(|_|CommitError::Io)?;
        dev.invalidate_block(address-pin.start);
        next=address;digest=authority.sha256(&page);
    }
    dev.flush().map_err(|_|CommitError::Io)?;
    if read_map(dev,authority,pin)?.1!=bytes{return Err(CommitError::Corrupt);}
    Ok(())
}
/// Exact genesis pin for an empty allocator. No implicit formatting or
/// recovery fallback. Provision the independent authority separately.
pub fn initial_pin(authority:&impl LocationAuthority,device:[u8;32],pool:[u8;32],a:&Allocator)
    ->Result<LocationPin,CommitError>{
    if a.free_blocks()!=a.total_blocks() || a.volumes.values().any(|v|v.registry.is_some() || v.encrypted.is_some()){
        return Err(CommitError::RetainedExtent);
    }
    Ok(build(authority,device,pool,1,a,clone_map(a)?)?.0)
}
/// Stage explicit authorized genesis on a disposable device, BEFORE
/// initializing its independently proven unused location NV. Caller
/// must hold both leases and prove unused NV; blank bytes alone are
/// not authorization. Never invoke on recovery or a live pool.
pub fn seed<D:BlockDevice,A:LocationAuthority>(dev:&mut D,authority:&A,authorized:LocationPin,a:&Allocator)
    ->Result<(),CommitError>{
    if initial_pin(authority,authorized.device,authorized.map.binding,a)?!=authorized ||
        dev.block_count()!=authorized.blocks{return Err(CommitError::Conflict);}
    let (_,candidate,bytes)=build(authority,authorized.device,authorized.map.binding,1,a,clone_map(a)?)?;
    let mut page=[0;BLOCK_SIZE];
    for i in 0..authorized.bank_blocks{
        let p=physical(&candidate,authorized.bank_volume,i)?;
        fresh(dev,p-authorized.start,&mut page)?;
        if page.iter().any(|b|*b!=0){return Err(CommitError::NotBlank);}
    }
    write_map(dev,authority,authorized,&candidate,&bytes)
}

/// A sole exclusive local-coordinate device lease. Only ordinary
/// volumes are supported in this profile. No raw handles or metadata
/// bytes are exposed; snapshots include the private reservation so
/// publication can verify ownership and account for actual free space.
pub struct Dynamic<D:BlockDevice,A:LocationAuthority>{dev:D,authority:A,pin:LocationPin,active:Allocator,fenced:bool}
impl<D:BlockDevice,A:LocationAuthority> Dynamic<D,A>{
    pub fn open(mut dev:D,mut authority:A,device:[u8;32],pool:[u8;32],start:u64,blocks:u64)
        ->Result<Self,CommitError>{
        let pin=authority.current()?;
        if pin.device!=device || pin.map.binding!=pool || pin.start!=start || pin.blocks!=blocks{
            return Err(CommitError::Conflict);
        }
        let (active,_)=read_map(&mut dev,&authority,pin)?;
        if authority.current()?!=pin{return Err(CommitError::Conflict);}
        Ok(Self{dev,authority,pin,active,fenced:false})
    }
    pub fn pin(&self)->Result<LocationPin,CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}Ok(self.pin)
    }
    /// Keep the reservation in the returned allocation snapshot, so
    /// callers can plan against the actual remaining physical capacity.
    /// It cannot be changed through the ordinary publication API.
    pub fn snapshot(&self)->Result<crate::Snapshot,CommitError>{self.pin()?;Ok(self.active.snapshot())}
    pub fn read(&mut self,id:VolumeId,n:u64,out:&mut Block)->Result<(),CommitError>{
        out.fill(0);self.pin()?;
        if id==self.pin.bank_volume{return Err(CommitError::InvalidDataWrite);}
        if let Some(p)=self.active.translate(id,n).map_err(CommitError::Allocation)?{
            if let Err(e)=fresh(&mut self.dev,p-self.pin.start,out){self.fenced=true;return Err(e);}
        }Ok(())
    }
    /// Reserve a fresh bank, stage all new data and the exact shadow map,
    /// flush/readback, then atomically commit the location AND digest.
    /// Old bank/data remain untouched until this transition is durable.
    /// Reopen resolves ambiguous CAS using only the selected locator.
    pub fn publish(&mut self,expected:LocationPin,mut candidate:Allocator,writes:&[NewBlock<'_>])
        ->Result<LocationPin,CommitError>{
        if self.pin()?!=expected{return Err(CommitError::StaleGeneration);}
        check_bank(&candidate,expected)?;
        if candidate.volumes[&expected.bank_volume].extents!=self.active.volumes[&expected.bank_volume].extents{
            return Err(CommitError::RetainedExtent);
        }
        validate_transition(&self.active,&candidate)?;
        candidate.remove_registry(expected.bank_volume).map_err(CommitError::Allocation)?;
        let generation=expected.map.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
        let (next,candidate,bytes)=build(&self.authority,expected.device,expected.map.binding,
            generation,&self.active,candidate)?;
        expected.successor(next)?;
        let mut writes_by_physical=BTreeMap::new();
        for w in writes{
            if w.volume==next.bank_volume || w.volume==expected.bank_volume{
                return Err(CommitError::InvalidDataWrite);
            }
            let p=is_new_block(&self.active,&candidate,w.volume,w.logical)?;
            if writes_by_physical.insert(p,w.data).is_some(){return Err(CommitError::InvalidDataWrite);}
        }
        self.fenced=true;
        if self.authority.current()?!=expected{return Err(CommitError::Conflict);}
        let zero=[0;BLOCK_SIZE];
        for (&id,v) in &candidate.volumes{
            if id==next.bank_volume{continue;}
            for &e in v.extents.values(){
                if unchanged(&self.active,id,e){continue;}
                for p in e.physical..e.physical+e.blocks{
                    let n=p-expected.start;
                    self.dev.write_block(n,writes_by_physical.get(&p).copied().unwrap_or(&zero)).map_err(|_|CommitError::Io)?;
                    self.dev.invalidate_block(n);
                }
            }
        }
        self.dev.flush().map_err(|_|CommitError::Io)?;
        let mut page=[0;BLOCK_SIZE];
        for (&id,v) in &candidate.volumes{
            if id==next.bank_volume{continue;}
            for &e in v.extents.values(){
                if unchanged(&self.active,id,e){continue;}
                for p in e.physical..e.physical+e.blocks{
                    fresh(&mut self.dev,p-expected.start,&mut page)?;
                    if &page!=writes_by_physical.get(&p).copied().unwrap_or(&zero){return Err(CommitError::Corrupt);}
                }
            }
        }
        write_map(&mut self.dev,&self.authority,next,&candidate,&bytes)?;
        self.authority.compare_exchange(expected,next)?;
        if self.authority.current()?!=next{return Err(CommitError::Conflict);}
        self.active=candidate;self.pin=next;self.fenced=false;Ok(next)
    }
    #[cfg(test)]
    pub(crate) fn into_parts(self)->(D,A){(self.dev,self.authority)}
}

impl<'a,'d,D:BlockDevice,A:LocationAuthority> Dynamic<crate::device::lease::Region<'a,'d,D>,A>{
    /// Explicit installed-profile entrypoint. Physical identity and
    /// full namespace capacity are supplied by trusted setup; the
    /// concrete local lease must match them and the selected pin.
    pub fn open_leased(dev:crate::device::lease::Region<'a,'d,D>,authority:A,
        device:[u8;32],pool:[u8;32],device_blocks:u64,start:u64,blocks:u64)
        ->Result<Self,CommitError>{
        if !dev.matches_local(device_blocks,start,blocks){return Err(CommitError::Geometry);}
        Self::open(dev,authority,device,pool,start,blocks)
    }
}
