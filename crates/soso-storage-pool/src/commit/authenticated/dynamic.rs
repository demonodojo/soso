//! Experimental dynamic shadow-map profile. A single independent NV
//! selector authenticates both location and canonical MapPin, avoiding
//! a cyclic dependency on disk metadata for bootstrap. NOT an upgrade
//! or fallback for the fixed-bank incremental profile.
//!
//! The metadata bank is an immutable classified allocation in the
//! selected map. Only this module may replace it; the classified pool
//! interface cannot address its reserved owner or genesis incarnation.
//! Immutable delta records reuse the selected prefix; compaction writes
//! a fresh base. Migration from the fixed-bank selector is future work.
use super::*;
use block_dev::{Block,BlockDevice,BLOCK_SIZE};
pub mod primary;

// v2 authenticates each fragment before following its next pointer.
// v1 was an experimental contiguous bank and is not implicitly opened.
const MAGIC:&[u8;8]=b"SOSPDY04";
// Metadata owns the genesis incarnation permanently. Its physical
// location and freshness are selected by LocationPin, not this tag.
const METADATA_BIRTH:u64=1;
const DELTA_MAGIC:&[u8;8]=b"SOSPDYD1";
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
            self.len>u32::MAX as u64 || self.len.div_ceil(PAGE_PAYLOAD as u64)>self.bank_blocks ||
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
    fn record_blocks(self)->u64{self.len.div_ceil(PAGE_PAYLOAD as u64)}
    fn record_offset(self)->u64{self.bank_blocks-self.record_blocks()}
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
    /// Optional independently provisioned checkpoint identity. Required
    /// by the explicit auxiliary-index profile; old mock backends need
    /// not invent a binding for their existing uses.
    fn checkpoint_binding(&self)->Option<[u8;32]>{None}
    fn compare_exchange(&mut self,old:LocationPin,next:LocationPin)->Result<(),CommitError>;
    fn sha256(&self,bytes:&[u8])->[u8;32];
    /// Same digest as sha256(canonical SOSPIMG1 bytes). Authorities
    /// with incremental SHA-256 may override this without allocating
    /// a complete encoded image. The default preserves existing backends.
    fn sha256_image(&self,a:&Allocator,generation:u64,capacity:usize)->Result<[u8;32],ImageError>{
        Ok(self.sha256(&image::encode_with_capacity(a,generation,capacity)?))
    }
}

fn clone_map(a:&Allocator)->Result<Allocator,CommitError>{
    // Rebuild derived free-space counters and ownership directly from
    // the authenticated indexes. Avoid a full intermediate Snapshot
    // with an additional Vec of every volume's extents.
    let mut next=Allocator::new(a.start,a.total).map_err(CommitError::Allocation)?;
    for (&id,v) in &a.volumes{
        next.create_volume(id,v.capacity).map_err(CommitError::Allocation)?;
        for &extent in v.extents.values(){
            next.restore_extent(id,extent).map_err(CommitError::Allocation)?;
        }
    }
    // Guarantees are applied only after all mapped payload is charged.
    for (&id,v) in &a.volumes{
        next.set_policy(id,v.policy).map_err(CommitError::Allocation)?;
        if let Some(tag)=v.registry{next.mark_registry(id,tag).map_err(CommitError::Allocation)?;}
        if let Some(tag)=v.encrypted{next.mark_encrypted(id,tag).map_err(CommitError::Allocation)?;}
    }
    Ok(next)
}
fn free_id(a:&Allocator)->Result<VolumeId,CommitError>{
    let mut id=1u64;
    for &used in a.volumes.keys(){
        if used>id{break;}
        if used==id{id=id.checked_add(1).ok_or(CommitError::Allocation(crate::Error::NoSpace))?;}
    }
    Ok(id)
}
// Budget the entire staged transaction against the still-selected map.
// New data blocks may use their own old unused guarantees; the remainder
// consumes shared headroom. Retiring old extents does not make them
// available for staging. Only the authenticated encrypted writer can
// lend its unused guarantee to metadata, and only until publication.
fn metadata_headroom(old:&Allocator,next:&Allocator,lender:Option<VolumeId>)
    ->Result<u64,CommitError>{
    let mut shared=old.shared_free_blocks();
    let mut loan=0;
    for (&id,v) in &next.volumes{
        let newly_allocated=v.extents.values().filter(|&&e|!unchanged(old,id,e))
            .try_fold(0u64,|sum,e|sum.checked_add(e.blocks).ok_or(CommitError::Geometry))?;
        let own=old.volumes.get(&id).map_or(0,|p|p.policy.guarantee.saturating_sub(p.used));
        shared=shared.checked_sub(newly_allocated.saturating_sub(own))
            .ok_or(CommitError::Allocation(crate::Error::ReservedSpace))?;
        if lender==Some(id){
            loan=own.saturating_sub(newly_allocated);
        }
    }
    shared.checked_add(loan).ok_or(CommitError::Geometry)
}

// Ordered prefix of jointly free runs. Respect the remaining staging
// budget and the successor's permanent guarantees. Never consume a
// range freed by this transaction.
fn joint_runs(old:&Allocator,next:&Allocator,blocks:u64,headroom:u64)->Result<Vec<crate::Extent>,CommitError>{
    if blocks==0 || blocks>headroom.min(next.shared_free_blocks()){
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
fn chain_digest(a:&Allocator,id:VolumeId,offset:u64,bytes:&[u8],authority:&impl LocationAuthority)
    ->Result<[u8;32],CommitError>{
    let count=bytes.len().div_ceil(PAGE_PAYLOAD);
    let mut next=0;let mut digest=[0;32];
    for i in (0..count).rev(){
        let page=page_bytes(bytes,i,next,digest)?;
        digest=authority.sha256(&page);
        if digest==[0;32]{return Err(CommitError::Corrupt);}
        next=physical(a,id,offset+i as u64)?;
    }
    Ok(digest)
}
fn check_bank(a:&Allocator,pin:LocationPin)->Result<(),CommitError>{
    let v=a.volumes.get(&pin.bank_volume).ok_or(CommitError::Corrupt)?;
    if v.registry!=Some(crate::RegistryTag{owner:pin.device,birth:METADATA_BIRTH}) ||
        v.encrypted.is_some() || v.capacity!=pin.bank_blocks || v.used!=pin.bank_blocks ||
        v.policy!=(crate::Policy{limit:pin.bank_blocks,guarantee:0}) ||
        physical(a,pin.bank_volume,pin.record_offset())?!=pin.bank_start ||
        a.volumes.iter().any(|(&id,v)|id!=pin.bank_volume &&
            (v.registry.is_some_and(|t|t.owner==pin.device || t.birth==METADATA_BIRTH) ||
             v.encrypted.is_some_and(|t|t.owner==pin.device || t.birth==METADATA_BIRTH))){
        return Err(CommitError::Corrupt);
    }
    Ok(())
}
/// Fixed point: reservation records themselves consume map bytes.
/// Growing the deterministic prefix can only add extent records;
/// repeat until the exact encoded size fits. No arbitrary attempt cap:
/// each iteration grows the requested physical pages or terminates.
struct BasePlan{candidate:Allocator,id:VolumeId,blocks:u64,len:usize}
struct DeltaPlan{candidate:Allocator,id:VolumeId,pages:u64,total:u64,len:usize,patch:super::delta::extent_delta::Patch}
enum LayoutPlan{Base(BasePlan),Delta(DeltaPlan)}

// Both layouts must be admitted against the same physical headroom.
// Neither needs to encode or hash its complete map until selected.
fn plan_base(device:[u8;32],old:&Allocator,mut candidate:Allocator,headroom:u64)
    ->Result<BasePlan,CommitError>{
    let id=free_id(&candidate)?;
    let mut blocks=1;
    let len=loop{
        let runs=joint_runs(old,&candidate,blocks,headroom)?;
        reserve(&mut candidate,id,device,METADATA_BIRTH,&runs,blocks)?;
        let len=image::encoded_len(&candidate,usize::MAX)?;
        let required=u64::try_from(len.div_ceil(PAGE_PAYLOAD)).map_err(|_|CommitError::Geometry)?;
        if required==blocks{break len;}
        if required<blocks{return Err(CommitError::Corrupt);}
        candidate.remove_registry(id).map_err(CommitError::Allocation)?;
        blocks=required;
    };
    validate_transition(old,&candidate)?;
    Ok(BasePlan{candidate,id,blocks,len})
}
fn finish_base(authority:&impl LocationAuthority,device:[u8;32],pool:[u8;32],generation:u64,
    plan:BasePlan)->Result<(LocationPin,Allocator,Vec<u8>),CommitError>{
    let BasePlan{candidate,id,blocks,len}=plan;
    let bytes=image::encode_with_capacity(&candidate,generation,usize::MAX)?;
    if bytes.len()!=len{return Err(CommitError::Corrupt);}
    let pin=LocationPin{device,start:candidate.start,blocks:candidate.total,
        bank_start:physical(&candidate,id,0)?,bank_blocks:blocks,bank_volume:id,len:len as u64,
        map:MapPin{binding:pool,generation,
            slot:((generation.checked_sub(1).ok_or(CommitError::GenerationOverflow)?)&1) as u8,
            digest:authority.sha256(&bytes)},head_digest:chain_digest(&candidate,id,0,&bytes,authority)?};
    pin.encode()?;check_bank(&candidate,pin)?;
    Ok((pin,candidate,bytes))
}
fn build(authority:&impl LocationAuthority,device:[u8;32],pool:[u8;32],generation:u64,
    old:&Allocator,candidate:Allocator,headroom:u64)->Result<(LocationPin,Allocator,Vec<u8>),CommitError>{
    finish_base(authority,device,pool,generation,plan_base(device,old,candidate,headroom)?)
}
// Reuse the canonical delta codec and its endpoint validation without
// giving it access to the actual monotonic location authority.
struct HashOnly<'a,A>(&'a A);
impl<A:LocationAuthority> MapAuthority for HashOnly<'_,A>{
    fn current(&mut self)->Result<MapPin,CommitError>{Err(CommitError::Conflict)}
    fn compare_exchange(&mut self,_:MapPin,_:MapPin)->Result<(),CommitError>{Err(CommitError::Conflict)}
    fn sha256(&self,bytes:&[u8])->[u8;32]{self.0.sha256(bytes)}
    fn sha256_image(&self,a:&Allocator,generation:u64,capacity:usize)->Result<[u8;32],ImageError>{
        self.0.sha256_image(a,generation,capacity)
    }
}
fn plan_delta(old_pin:LocationPin,old:&Allocator,
    mut candidate:Allocator,headroom:u64)->Result<DeltaPlan,CommitError>{
    let id=old_pin.bank_volume;
    let previous=old.volumes.get(&id).ok_or(CommitError::Corrupt)?;
    let mut pages=1;
    loop{
        let mut runs=joint_runs(old,&candidate,pages,headroom)?;
        for e in &mut runs{e.logical=e.logical.checked_add(old_pin.bank_blocks).ok_or(CommitError::Geometry)?;}
        let total=old_pin.bank_blocks.checked_add(pages).ok_or(CommitError::Geometry)?;
        let mut all=Vec::new();
        all.try_reserve_exact(previous.extents.len().checked_add(runs.len()).ok_or(CommitError::Geometry)?)
            .map_err(|_|ImageError::TooLarge)?;
        all.extend(previous.extents.values().copied());all.extend(runs);
        reserve(&mut candidate,id,old_pin.device,METADATA_BIRTH,&all,total)?;
        // Compute the exact sparse patch size before hashing the
        // successor. Reservation fixed-point retries do not serialize
        // the complete canonical map.
        let patch=super::delta::extent_delta::plan(old,&candidate)?;
        let record_len=patch.record_len()?;
        let len=8usize.checked_add(PIN_SIZE).and_then(|n|n.checked_add(record_len))
            .ok_or(CommitError::Geometry)?;
        let required=u64::try_from(len.div_ceil(PAGE_PAYLOAD)).map_err(|_|CommitError::Geometry)?;
        if required!=pages{
            if required<pages{return Err(CommitError::Corrupt);}
            candidate.remove_registry(id).map_err(CommitError::Allocation)?;
            pages=required;continue;
        }
        validate_transition(old,&candidate)?;
        // A sparse delta still binds the entire canonical map; refuse an
        // unrepresentable successor even if the delta itself is tiny.
        image::encoded_len(&candidate,usize::MAX)?;
        return Ok(DeltaPlan{candidate,id,pages,total,len,patch});
    }
}
fn finish_delta(authority:&impl LocationAuthority,old_pin:LocationPin,old:&Allocator,
    plan:DeltaPlan)->Result<(LocationPin,Allocator,Vec<u8>),CommitError>{
        let DeltaPlan{candidate,id,total,len,patch,..}=plan;
        let (map,delta)=patch.finish(&HashOnly(authority),old_pin.map,old,&candidate,usize::MAX,usize::MAX)?;
        let mut bytes=Vec::new();bytes.try_reserve_exact(len).map_err(|_|ImageError::TooLarge)?;
        bytes.extend_from_slice(DELTA_MAGIC);bytes.extend_from_slice(&old_pin.encode()?);
        bytes.extend_from_slice(&delta);
        let pin=LocationPin{device:old_pin.device,start:old_pin.start,blocks:old_pin.blocks,
            bank_start:physical(&candidate,id,old_pin.bank_blocks)?,bank_blocks:total,bank_volume:id,
            len:len as u64,map,head_digest:chain_digest(&candidate,id,old_pin.bank_blocks,&bytes,authority)?};
        pin.encode()?;old_pin.successor(pin)?;check_bank(&candidate,pin)?;
        Ok((pin,candidate,bytes))
}
// Pure planning shared by single publication and sequence admission.
// No authority reads/CAS, device writes or fallback on corruption.
fn plan_transaction<A:LocationAuthority>(authority:&A,expected:LocationPin,old:&Allocator,
    mut candidate:Allocator,lender:Option<VolumeId>)->Result<(LocationPin,Allocator,Vec<u8>),CommitError>{
        check_bank(&candidate,expected)?;
        if candidate.volumes[&expected.bank_volume].extents!=old.volumes[&expected.bank_volume].extents{
            return Err(CommitError::RetainedExtent);
        }
        validate_transition(old,&candidate)?;
        if let Some(id)=lender{
            if old.volumes.get(&id).and_then(|v|v.encrypted).is_none(){
                return Err(CommitError::InvalidDataWrite);
            }
        }
        let headroom=metadata_headroom(old,&candidate,lender)?;
        candidate.remove_registry(expected.bank_volume).map_err(CommitError::Allocation)?;
        let generation=expected.map.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
        // Compare both exact layouts BEFORE any I/O. Compact if the
        // delta would not save writes or its retained prefix exceeds
        // twice a fresh base. This is a soft compaction policy, not a
        // capacity limit: if only the delta fits, use it instead.
        let full=plan_base(expected.device,old,clone_map(&candidate)?,headroom);
        let delta=plan_delta(expected,old,candidate,headroom);
        let selected=match (full,delta){
            (Ok(full),Ok(delta))=>{
                if delta.pages<full.blocks && delta.total<=full.blocks.saturating_mul(2){
                    LayoutPlan::Delta(delta)
                }else{LayoutPlan::Base(full)}
            },
            (Ok(full),Err(CommitError::Allocation(crate::Error::NoSpace|crate::Error::ReservedSpace)))=>LayoutPlan::Base(full),
            (Ok(full),Err(CommitError::Image(ImageError::TooLarge)))=>LayoutPlan::Base(full),
            (Err(CommitError::Allocation(crate::Error::NoSpace|crate::Error::ReservedSpace)),Ok(delta))=>LayoutPlan::Delta(delta),
            (Err(CommitError::Image(ImageError::TooLarge)),Ok(delta))=>LayoutPlan::Delta(delta),
            (Err(e),_)|(_,Err(e))=>return Err(e),
        };
        // Drop the losing allocator before encoding/hashing. Any failure
        // finalizing the selected layout still occurs before device I/O.
        let (next,candidate,bytes)=match selected{
            LayoutPlan::Base(plan)=>finish_base(authority,expected.device,expected.map.binding,generation,plan)?,
            LayoutPlan::Delta(plan)=>finish_delta(authority,expected,old,plan)?,
        };
        expected.successor(next)?;
        Ok((next,candidate,bytes))

}
fn fresh<D:BlockDevice>(dev:&mut D,n:u64,out:&mut Block)->Result<(),CommitError>{
    out.fill(0);dev.invalidate_block(n);
    if dev.read_block(n,out).is_err() || dev.last_read_cached(){
        out.fill(0);return Err(CommitError::Io);
    }Ok(())
}
// Read one immutable record. The authenticated predecessor locator
// lives in a delta record, so it is safe to follow only after checking
// all page hashes. Record length determines the exact page count.
fn read_record<D:BlockDevice,A:LocationAuthority>(dev:&mut D,authority:&A,pin:LocationPin)
    ->Result<(Vec<u8>,Vec<u64>),CommitError>{
    pin.encode()?;
    if dev.block_count()!=pin.blocks{return Err(CommitError::Geometry);}
    let len=usize::try_from(pin.len).map_err(|_|CommitError::Geometry)?;
    let count=usize::try_from(pin.record_blocks()).map_err(|_|CommitError::Geometry)?;
    let mut bytes=Vec::new();bytes.try_reserve_exact(len).map_err(|_|ImageError::TooLarge)?;
    let mut locations=Vec::new();locations.try_reserve_exact(count).map_err(|_|ImageError::TooLarge)?;
    let mut page=[0;BLOCK_SIZE];let mut address=pin.bank_start;let mut digest=pin.head_digest;
    for i in 0..count{
        if address<pin.start || address-pin.start>=pin.blocks || digest==[0;32]{
            return Err(CommitError::Corrupt);
        }
        fresh(dev,address-pin.start,&mut page)?;
        if authority.sha256(&page)!=digest{return Err(CommitError::Corrupt);}
        locations.push(address);
        let n=(len-bytes.len()).min(PAGE_PAYLOAD);
        bytes.extend_from_slice(&page[PAGE_HEADER..PAGE_HEADER+n]);
        if page[PAGE_HEADER+n..].iter().any(|b|*b!=0){return Err(CommitError::Corrupt);}
        address=read_u64(&page[..8]);digest=page[8..40].try_into().unwrap();
        if i+1==count && (address!=0 || digest!=[0;32]){return Err(CommitError::Corrupt);}
    }
    if bytes.len()!=len{return Err(CommitError::Corrupt);}
    Ok((bytes,locations))
}
fn verify_locations(a:&Allocator,pin:LocationPin,locations:&[u64])->Result<(),CommitError>{
    check_bank(a,pin)?;
    verify_record_locations(a,pin,locations)
}
fn verify_record_locations(a:&Allocator,pin:LocationPin,locations:&[u64])->Result<(),CommitError>{
    if u64::try_from(locations.len()).ok()!=Some(pin.record_blocks()){return Err(CommitError::Corrupt);}
    for (i,&p) in locations.iter().enumerate(){
        if physical(a,pin.bank_volume,pin.record_offset()+i as u64)?!=p{return Err(CommitError::Corrupt);}
    }
    Ok(())
}
fn read_map<D:BlockDevice,A:LocationAuthority>(dev:&mut D,authority:&A,selected:LocationPin)
    ->Result<(Allocator,Vec<u8>),CommitError>{
    let mut pending=Vec::new();
    let mut pin=selected;
    // Iterative, not recursive: every predecessor has fewer retained
    // pages and exactly one less generation. No scan of unselected data.
    let (mut active,mut bytes)=loop{
        let (bytes,locations)=read_record(dev,authority,pin)?;
        if pin.record_offset()==0{
            if authority.sha256(&bytes)!=pin.map.digest{return Err(CommitError::Corrupt);}
            let (generation,a)=image::decode_with_capacity(&bytes,pin.start,pin.blocks,bytes.len())?;
            if generation!=pin.map.generation || !image::matches_canonical(&a,generation,&bytes)?{
                return Err(CommitError::Corrupt);
            }
            verify_locations(&a,pin,&locations)?;
            break (a,bytes);
        }
        if bytes.get(..8)!=Some(DELTA_MAGIC.as_slice()){return Err(CommitError::Corrupt);}
        let predecessor=LocationPin::decode(bytes.get(8..8+PIN_SIZE).ok_or(CommitError::Corrupt)?)?;
        predecessor.successor(pin)?;
        if predecessor.bank_volume!=pin.bank_volume || predecessor.bank_blocks!=pin.record_offset(){
            return Err(CommitError::Corrupt);
        }
        pending.try_reserve(1).map_err(|_|ImageError::TooLarge)?;
        // Retain only the authenticated locator, not all record payloads
        // and their address lists. This deliberately exchanges a second
        // fresh read of each delta for substantially lower peak RAM.
        pending.push(pin);pin=predecessor;
    };
    let mut previous=pin;
    while let Some(next)=pending.pop(){
        let (record,locations)=read_record(dev,authority,next)?;
        if record.get(..8)!=Some(DELTA_MAGIC.as_slice()) ||
            LocationPin::decode(record.get(8..8+PIN_SIZE).ok_or(CommitError::Corrupt)?)?!=previous{
            return Err(CommitError::Corrupt);
        }
        let a=super::delta::replay_verified_base(&HashOnly(authority),previous.map,&active,next.map,
            &record[8+PIN_SIZE..],usize::MAX,record.len())?;
        verify_locations(&a,next,&locations)?;
        // Every preceding page remains mapped to exactly the same
        // physical address. Recovery cannot reassign any live prefix.
        let v=active.volumes.get(&previous.bank_volume).ok_or(CommitError::Corrupt)?;
        let new=a.volumes.get(&next.bank_volume).ok_or(CommitError::Corrupt)?;
        if v.extents.values().any(|e|new.extents.get(&e.logical)!=Some(e)){
            return Err(CommitError::Corrupt);
        }
        active=a;bytes=record;previous=next;
    }
    if previous!=selected{return Err(CommitError::Corrupt);}
    Ok((active,bytes))
}
// On append the current map was already reconstructed and authenticated
// under this same exclusive lease. Reauthenticate every retained page
// from the device, but do not reconstruct every intermediate allocator
// again. Verify the newest delta against that exact active map.
fn verify_append<D:BlockDevice,A:LocationAuthority>(dev:&mut D,authority:&A,pin:LocationPin,
    a:&Allocator,bytes:&[u8],old_pin:LocationPin,old:&Allocator)->Result<(),CommitError>{
    old_pin.successor(pin)?;
    if old_pin.bank_volume!=pin.bank_volume || old_pin.bank_blocks!=pin.record_offset(){
        return Err(CommitError::Corrupt);
    }
    check_bank(old,old_pin)?;check_bank(a,pin)?;
    let v=&old.volumes[&old_pin.bank_volume];
    let new=&a.volumes[&pin.bank_volume];
    if v.extents.values().any(|e|new.extents.get(&e.logical)!=Some(e)){
        return Err(CommitError::Corrupt);
    }
    {
        let (actual,locations)=read_record(dev,authority,pin)?;
        if actual!=bytes || actual.get(..8)!=Some(DELTA_MAGIC.as_slice()) ||
            LocationPin::decode(actual.get(8..8+PIN_SIZE).ok_or(CommitError::Corrupt)?)?!=old_pin{
            return Err(CommitError::Corrupt);
        }
        verify_record_locations(a,pin,&locations)?;
        let replayed=super::delta::replay_verified_base(&HashOnly(authority),old_pin.map,old,pin.map,
            &actual[8+PIN_SIZE..],usize::MAX,actual.len())?;
        verify_locations(&replayed,pin,&locations)?;
    }
    // Constant number of records in RAM. The exact predecessor locator
    // and all previous page digests were authenticated at open/commit;
    // verify them again, including their physical ownership in the
    // unchanged bank prefix. Corruption still prevents NV publication.
    let mut previous=old_pin;
    loop{
        let (record,locations)=read_record(dev,authority,previous)?;
        verify_record_locations(a,previous,&locations)?;
        if previous.record_offset()==0{
            if authority.sha256(&record)!=previous.map.digest{return Err(CommitError::Corrupt);}
            return Ok(());
        }
        if record.get(..8)!=Some(DELTA_MAGIC.as_slice()){return Err(CommitError::Corrupt);}
        let parent=LocationPin::decode(record.get(8..8+PIN_SIZE).ok_or(CommitError::Corrupt)?)?;
        parent.successor(previous)?;
        if parent.bank_volume!=previous.bank_volume || parent.bank_blocks!=previous.record_offset(){
            return Err(CommitError::Corrupt);
        }
        previous=parent;
    }
}
fn write_map<D:BlockDevice,A:LocationAuthority>(dev:&mut D,authority:&A,pin:LocationPin,
    a:&Allocator,bytes:&[u8],previous:Option<(LocationPin,&Allocator)>)->Result<(),CommitError>{
    pin.encode()?;check_bank(a,pin)?;
    if dev.block_count()!=pin.blocks || u64::try_from(bytes.len()).ok()!=Some(pin.len) ||
        chain_digest(a,pin.bank_volume,pin.record_offset(),bytes,authority)?!=pin.head_digest{return Err(CommitError::Geometry);}
    let mut next=0;let mut digest=[0;32];
    // Write tail first. No page in this shadow chain belongs to the
    // currently selected map; publication still occurs only after flush.
    for i in (0..bytes.len().div_ceil(PAGE_PAYLOAD)).rev(){
        let page=page_bytes(bytes,i,next,digest)?;
        let address=physical(a,pin.bank_volume,pin.record_offset()+i as u64)?;
        dev.write_block(address-pin.start,&page).map_err(|_|CommitError::Io)?;
        dev.invalidate_block(address-pin.start);
        next=address;digest=authority.sha256(&page);
    }
    dev.flush().map_err(|_|CommitError::Io)?;
    if pin.record_offset()!=0{
        let (old_pin,old)=previous.ok_or(CommitError::Corrupt)?;
        verify_append(dev,authority,pin,a,bytes,old_pin,old)?;
    }else if read_map(dev,authority,pin)?.1!=bytes{return Err(CommitError::Corrupt);}
    Ok(())
}
/// Exact genesis pin for an empty allocator. No implicit formatting or
/// recovery fallback. Provision the independent authority separately.
pub fn initial_pin(authority:&impl LocationAuthority,device:[u8;32],pool:[u8;32],a:&Allocator)
    ->Result<LocationPin,CommitError>{
    if a.free_blocks()!=a.total_blocks() || a.volumes.values().any(|v|v.registry.is_some() || v.encrypted.is_some()){
        return Err(CommitError::RetainedExtent);
    }
    Ok(build(authority,device,pool,1,a,clone_map(a)?,a.shared_free_blocks())?.0)
}
/// Stage explicit authorized genesis on a disposable device, BEFORE
/// initializing its independently proven unused location NV. Caller
/// must hold both leases and prove unused NV; blank bytes alone are
/// not authorization. Never invoke on recovery or a live pool.
pub fn seed<D:BlockDevice,A:LocationAuthority>(dev:&mut D,authority:&A,authorized:LocationPin,a:&Allocator)
    ->Result<(),CommitError>{
    if initial_pin(authority,authorized.device,authorized.map.binding,a)?!=authorized ||
        dev.block_count()!=authorized.blocks{return Err(CommitError::Conflict);}
    let (_,candidate,bytes)=build(authority,authorized.device,authorized.map.binding,1,a,clone_map(a)?,a.shared_free_blocks())?;
    let mut page=[0;BLOCK_SIZE];
    for i in 0..authorized.bank_blocks{
        let p=physical(&candidate,authorized.bank_volume,i)?;
        fresh(dev,p-authorized.start,&mut page)?;
        if page.iter().any(|b|*b!=0){return Err(CommitError::NotBlank);}
    }
    write_map(dev,authority,authorized,&candidate,&bytes,None)
}

/// Explicit recovery of the deterministic initial map while its independent
/// selector is still proven unused. All target pages must be either blank
/// or exactly the authorized genesis bytes; reject any other content
/// before writing any page. The caller must hold the exclusive physical
/// and authority leases, and independently authorize the exact pin.
/// This is not a repair operation for a selected or corrupt map.
pub fn resume_seed<D:BlockDevice,A:LocationAuthority>(dev:&mut D,authority:&A,
    authorized:LocationPin,a:&Allocator)->Result<(),CommitError>{
    if initial_pin(authority,authorized.device,authorized.map.binding,a)?!=authorized ||
        dev.block_count()!=authorized.blocks{return Err(CommitError::Conflict);}
    let (_,candidate,bytes)=build(authority,authorized.device,authorized.map.binding,1,
        a,clone_map(a)?,a.shared_free_blocks())?;
    let count=bytes.len().div_ceil(PAGE_PAYLOAD);
    let mut next=0;let mut digest=[0;32];let mut actual=[0;BLOCK_SIZE];
    // Validate the entire target before any write, even if a later
    // page is corrupt. Compute each expected page tail-first.
    for i in (0..count).rev(){
        let expected=page_bytes(&bytes,i,next,digest)?;
        let address=physical(&candidate,authorized.bank_volume,i as u64)?;
        fresh(dev,address-authorized.start,&mut actual)?;
        if actual!=expected && actual.iter().any(|&b|b!=0){
            return Err(CommitError::NotBlank);
        }
        next=address;digest=authority.sha256(&expected);
    }
    next=0;digest=[0;32];
    for i in (0..count).rev(){
        let expected=page_bytes(&bytes,i,next,digest)?;
        let address=physical(&candidate,authorized.bank_volume,i as u64)?;
        let local=address-authorized.start;
        fresh(dev,local,&mut actual)?;
        if actual!=expected{
            if actual.iter().any(|&b|b!=0){return Err(CommitError::NotBlank);}
            dev.write_block(local,&expected).map_err(|_|CommitError::Io)?;
            dev.invalidate_block(local);
        }
        next=address;digest=authority.sha256(&expected);
    }
    dev.flush().map_err(|_|CommitError::Io)?;
    if read_map(dev,authority,authorized)?.1!=bytes{return Err(CommitError::Corrupt);}
    Ok(())
}

/// Verify an already staged exact genesis without modifying any bytes.
/// A missing page is corruption, not permission to repair a selected map.
pub fn verify_seed<D:BlockDevice,A:LocationAuthority>(dev:&mut D,authority:&A,
    authorized:LocationPin,a:&Allocator)->Result<(),CommitError>{
    if initial_pin(authority,authorized.device,authorized.map.binding,a)?!=authorized ||
        dev.block_count()!=authorized.blocks{return Err(CommitError::Conflict);}
    let (_,_,bytes)=build(authority,authorized.device,authorized.map.binding,1,
        a,clone_map(a)?,a.shared_free_blocks())?;
    if read_map(dev,authority,authorized)?.1!=bytes{return Err(CommitError::Corrupt);}
    Ok(())
}

/// A sole exclusive local-coordinate device lease. Ordinary and typed
/// classified volumes are supported. No raw handles or metadata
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
        let v=self.active.volumes.get(&id).ok_or(CommitError::InvalidDataWrite)?;
        if v.registry.is_some() || v.encrypted.is_some(){return Err(CommitError::InvalidDataWrite);}
        self.read_inner(id,n,out)
    }
    fn read_inner(&mut self,id:VolumeId,n:u64,out:&mut Block)->Result<(),CommitError>{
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
    pub fn publish(&mut self,expected:LocationPin,candidate:Allocator,writes:&[NewBlock<'_>])
        ->Result<LocationPin,CommitError>{
        if self.pin()?!=expected{return Err(CommitError::StaleGeneration);}
        for (&id,v) in &self.active.volumes{
            if v.registry.is_some() || v.encrypted.is_some(){
                let n=candidate.volumes.get(&id).ok_or(CommitError::RetainedExtent)?;
                if n.registry!=v.registry || n.encrypted!=v.encrypted || n.policy!=v.policy ||
                    n.capacity!=v.capacity || n.extents!=v.extents{return Err(CommitError::RetainedExtent);}
            }
        }
        for (&id,v) in &candidate.volumes{
            if (v.registry.is_some() && self.active.volumes.get(&id).and_then(|v|v.registry)!=v.registry) ||
                (v.encrypted.is_some() && self.active.volumes.get(&id).and_then(|v|v.encrypted)!=v.encrypted){
                return Err(CommitError::InvalidDataWrite);
            }
        }
        self.apply_inner(expected,candidate,writes,None)
    }
    fn apply_inner(&mut self,expected:LocationPin,candidate:Allocator,writes:&[NewBlock<'_>],lender:Option<VolumeId>)
        ->Result<LocationPin,CommitError>{
        if self.pin()?!=expected{return Err(CommitError::StaleGeneration);}
        let planned=plan_transaction(&self.authority,expected,&self.active,candidate,lender)?;
        self.commit_planned(expected,planned,writes)
    }
    // Private plans are produced exclusively by plan_transaction.
    fn commit_planned(&mut self,expected:LocationPin,planned:(LocationPin,Allocator,Vec<u8>),
        writes:&[NewBlock<'_>])->Result<LocationPin,CommitError>{
        if self.pin()?!=expected{return Err(CommitError::StaleGeneration);}
        let (next,candidate,bytes)=planned;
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
        write_map(&mut self.dev,&self.authority,next,&candidate,&bytes,Some((expected,&self.active)))?;
        self.authority.compare_exchange(expected,next)?;
        if self.authority.current()?!=next{return Err(CommitError::Conflict);}
        self.active=candidate;self.pin=next;self.fenced=false;Ok(next)
    }
    fn check_registry(&self,loc:RegistryAllocation)->Result<(),CommitError>{
        self.pin()?;
        if loc.owner==self.pin()?.device || loc.volume==self.pin()?.bank_volume ||
            loc.pool!=self.pin()?.map.binding || loc.birth>self.pin()?.map.generation{
            return Err(CommitError::Conflict);
        }
        let v=self.active.volumes.get(&loc.volume).ok_or(CommitError::Corrupt)?;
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
        if owner==[0;32] || owner==self.pin()?.device || bytes.is_empty(){return Err(CommitError::InvalidDataWrite);}
        let expected=self.pin()?;
        let birth=expected.map.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
        let blocks=u64::try_from(bytes.len().div_ceil(DATA_BLOCK_BYTES))
            .map_err(|_|CommitError::InvalidDataWrite)?;
        let mut a=clone_map(&self.active)?;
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
        self.apply_inner(expected,a,&writes,None)?;
        let loc=RegistryAllocation{pool:expected.map.binding,owner,birth,volume:id,blocks};
        self.check_registry(loc)?;
        if self.read_registry(loc,bytes.len())?!=bytes{
            self.fenced=true;return Err(CommitError::Corrupt);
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
            self.read_inner(loc.volume,i,&mut page)?;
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
        if owner==[0;32] || owner==self.pin()?.device{return Err(CommitError::Corrupt);}
        if let Some(loc)=keep{
            if loc.owner!=owner{return Err(CommitError::Corrupt);}
            self.check_registry(loc)?;
        }
        let expected=self.pin()?;
        let mut a=clone_map(&self.active)?;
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
        self.apply_inner(expected,a,&[],None)?;
        Ok(blocks)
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

    /// Explicit auxiliary extent-index provisioning/refresh. The arena
    /// must be a nonoverlapping sibling of THIS installed pool's device
    /// lease. Its separately selected root never authorizes allocator
    /// access. A cut between map and index publication leaves a stale
    /// index that cannot be opened for the new map.
    pub fn refresh_extent_index<I:super::extent_index::arena::IndexAuthority>(
        &mut self,index:&mut crate::device::lease::Region<'_,'_,D>,authority:&mut I,
        geometry:super::extent_index::arena::Geometry,initial:Option<[u8;32]>)
        ->Result<super::extent_index::arena::IndexPin,CommitError>{
        let source=self.pin()?;
        geometry.check(source)?;
        let binding=self.authority.checkpoint_binding().ok_or(CommitError::Conflict)?;
        let aux=authority.binding();
        if binding==[0;32] || aux==[0;32] || aux==binding ||
            aux==source.device || aux==source.map.binding{return Err(CommitError::Conflict);}
        if !self.dev.matches_local(geometry.device_blocks,source.start,source.blocks) ||
            !index.matches_local(geometry.device_blocks,geometry.start,geometry.blocks) ||
            !self.dev.shares_local_lease(index){return Err(CommitError::Geometry);}
        if self.authority.current()!=Ok(source){
            self.fenced=true;authority.fence();return Err(CommitError::Conflict);
        }
        let result=super::extent_index::arena::refresh(index,authority,geometry,source,&self.active,initial);
        if self.authority.current()!=Ok(source){
            self.fenced=true;authority.fence();return Err(CommitError::Conflict);
        }
        result
    }

    /// Audit only the selected index for the exact live map. An older
    /// index is a conflict, not a candidate for opening or rollback.
    pub fn verify_extent_index<I:super::extent_index::arena::IndexAuthority>(
        &mut self,index:&mut crate::device::lease::Region<'_,'_,D>,authority:&mut I,
        geometry:super::extent_index::arena::Geometry)
        ->Result<super::extent_index::arena::IndexPin,CommitError>{
        let source=self.pin()?;
        geometry.check(source)?;
        let binding=self.authority.checkpoint_binding().ok_or(CommitError::Conflict)?;
        let aux=authority.binding();
        if binding==[0;32] || aux==[0;32] || aux==binding ||
            aux==source.device || aux==source.map.binding{return Err(CommitError::Conflict);}
        if !self.dev.matches_local(geometry.device_blocks,source.start,source.blocks) ||
            !index.matches_local(geometry.device_blocks,geometry.start,geometry.blocks) ||
            !self.dev.shares_local_lease(index){return Err(CommitError::Geometry);}
        if self.authority.current()!=Ok(source){
            self.fenced=true;authority.fence();return Err(CommitError::Conflict);
        }
        let result=super::extent_index::arena::verify_selected(index,authority,geometry,source,&self.active);
        if self.authority.current()!=Ok(source){
            self.fenced=true;authority.fence();return Err(CommitError::Conflict);
        }
        result
    }
}

use super::encrypted::EncryptedAllocation;
use block_dev::BlockError;
impl<D:BlockDevice,A:LocationAuthority> Dynamic<D,A>{
    pub fn create_encrypted(&mut self,owner:[u8;32],blocks:u64,guarantee:u64,floor:u64)->Result<EncryptedAllocation,CommitError>{
        let pin=self.pin()?;if owner==pin.device{return Err(CommitError::InvalidDataWrite);}
        let birth=pin.map.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
        let mut a=clone_map(&self.active)?;
        let mut id=1u64;for &used in a.volumes.keys(){if used>id{break;}if used==id{id=id.checked_add(1).ok_or(CommitError::Allocation(crate::Error::NoSpace))?;}}
        a.create_volume(id,blocks).map_err(CommitError::Allocation)?;
        a.set_policy(id,crate::Policy{limit:blocks,guarantee}).map_err(CommitError::Allocation)?;
        a.mark_encrypted(id,crate::EncryptedTag{owner,birth,floor,role:crate::EncryptedRole::Unclassified}).map_err(CommitError::Allocation)?;
        self.apply_inner(pin,a,&[],None)?;
        Ok(EncryptedAllocation{pool:pin.map.binding,owner,birth,volume:id,blocks,floor,guarantee})
    }
    pub fn encrypted_allocation(&self,owner:[u8;32])->Result<EncryptedAllocation,CommitError>{
        let pin=self.pin()?;if owner==pin.device{return Err(CommitError::InvalidDataWrite);}
        let (&id,v)=self.active.volumes.iter().find(|(_,v)|v.encrypted.is_some_and(|t|t.owner==owner)).ok_or(CommitError::Corrupt)?;
        Ok(EncryptedAllocation{pool:pin.map.binding,owner,birth:v.encrypted.ok_or(CommitError::Corrupt)?.birth,volume:id,blocks:v.capacity,floor:v.encrypted.ok_or(CommitError::Corrupt)?.floor,guarantee:v.policy.guarantee})
    }
    pub fn borrow_encrypted(&mut self,loc:EncryptedAllocation)->Result<DynamicEncryptedDevice<'_,D,A>,CommitError>{
        if self.encrypted_allocation(loc.owner)?!=loc{return Err(CommitError::Conflict);}
        Ok(DynamicEncryptedDevice{pool:self,loc,failed:false,sequence:None})
    }
}

struct ExpectedBatch{addresses:Vec<u64>,prior:LocationPin,next:LocationPin}
struct Sequence{pending:Vec<ExpectedBatch>,final_pin:LocationPin}

/// Opaque, non-cloneable address-only admission. A trusted coordinator
/// keeps the entire pool exclusively borrowed across short classified
/// loans. Each write rechecks the exact location/map pin and incarnation.
/// Dropping this token abandons the uncommitted suffix, not a rollback.
pub struct EncryptedSequence{allocation:EncryptedAllocation,state:Option<Sequence>}

impl<D:BlockDevice,A:LocationAuthority> Dynamic<D,A>{
    pub(super) fn plan_encrypted_sequence(&mut self,loc:EncryptedAllocation,batches:&[&[u64]])
        ->Result<EncryptedSequence,CommitError>{
        let mut dev=self.borrow_encrypted(loc)?;
        dev.admit_addresses(batches)?;
        Ok(EncryptedSequence{allocation:loc,state:dev.sequence.take()})
    }

    pub(super) fn write_encrypted_sequence(&mut self,loc:EncryptedAllocation,
        sequence:&mut EncryptedSequence,writes:&[(u64,&Block)])->Result<(),CommitError>{
        // Consume the state before any possible error. An interrupted or
        // mismatched batch can never be retried through the same token.
        let state=sequence.state.take().ok_or(CommitError::Conflict)?;
        if loc!=sequence.allocation{return Err(CommitError::Conflict);}
        let mut dev=self.borrow_encrypted(loc)?;
        dev.sequence=Some(state);
        dev.write_batch(writes)?;
        sequence.state=dev.sequence.take();
        Ok(())
    }

    pub(super) fn finish_encrypted_sequence(&mut self,loc:EncryptedAllocation,
        mut sequence:EncryptedSequence)->Result<(),CommitError>{
        let state=sequence.state.take().ok_or(CommitError::Conflict)?;
        if loc!=sequence.allocation{return Err(CommitError::Conflict);}
        let mut dev=self.borrow_encrypted(loc)?;
        dev.sequence=Some(state);
        dev.close_sequence()
    }
}

pub struct DynamicEncryptedDevice<'a,D:BlockDevice,A:LocationAuthority>{
    pool:&'a mut Dynamic<D,A>,loc:EncryptedAllocation,failed:bool,sequence:Option<Sequence>,
}
impl<D:BlockDevice,A:LocationAuthority> DynamicEncryptedDevice<'_,D,A>{
    fn ready(&self)->Result<(),CommitError>{
        if self.failed || self.pool.encrypted_allocation(self.loc.owner)?!=self.loc{return Err(CommitError::Poisoned);}Ok(())
    }
    /// Admit every batch under the same exclusive pool loan before the
    /// first device write. Each batch is still an independent durable map
    /// publication; a power cut can leave a committed prefix. The caller
    /// must keep the outer root unpublished until all batches succeed.
    /// No persistent reservation or guarantee against hardware failure.
    pub fn write_sequence(&mut self,batches:&[&[(u64,&Block)]])->Result<(),CommitError>{
        self.ready()?;
        if self.sequence.is_some(){return Err(CommitError::Conflict);}
        let initial=self.pool.pin()?;
        let mut prior=initial;
        let mut active=clone_map(&self.pool.active)?;
        let mut pins=Vec::new();
        pins.try_reserve_exact(batches.len()).map_err(|_|ImageError::TooLarge)?;
        for &batch in batches{
            if batch.is_empty(){pins.push(prior);continue;}
            if batch.iter().any(|(n,_)|*n>=self.loc.blocks){return Err(CommitError::InvalidDataWrite);}
            let mut candidate=clone_map(&active)?;
            crate::commit::authenticated::encrypted::prepare_batch(&mut candidate,self.loc.volume,batch)?;
            let (next,map,_)=plan_transaction(&self.pool.authority,prior,&active,candidate,Some(self.loc.volume))?;
            pins.push(next);prior=next;active=map;
        }
        drop(active);
        // Keep only expected pins, not one full allocator per batch.
        // Replan deterministically against each committed predecessor
        // and reject any mismatch BEFORE writing that batch.
        let result=(||{
            if self.pool.authority.current()?!=initial{return Err(CommitError::Conflict);}
            for (&batch,expected_next) in batches.iter().zip(pins){
                if batch.is_empty(){continue;}
                let prior=self.pool.pin()?;
                let mut candidate=clone_map(&self.pool.active)?;
                crate::commit::authenticated::encrypted::prepare_batch(&mut candidate,self.loc.volume,batch)?;
                let planned=plan_transaction(&self.pool.authority,prior,&self.pool.active,candidate,Some(self.loc.volume))?;
                if planned.0!=expected_next{return Err(CommitError::Conflict);}
                let mut blocks=Vec::new();
                blocks.try_reserve_exact(batch.len()).map_err(|_|ImageError::TooLarge)?;
                for &(n,data) in batch{blocks.push(NewBlock{volume:self.loc.volume,logical:n,data});}
                self.pool.commit_planned(prior,planned,&blocks)?;
            }
            Ok(())
        })();
        if result.is_err(){self.failed=true;self.pool.fenced=true;}
        result
    }
    fn admit_addresses(&mut self,batches:&[&[u64]])->Result<(),CommitError>{
        self.ready()?;
        if self.sequence.is_some(){return Err(CommitError::Conflict);}
        let initial=self.pool.pin()?;
        if self.pool.authority.current()?!=initial{
            self.failed=true;self.pool.fenced=true;return Err(CommitError::Conflict);
        }
        let mut active=clone_map(&self.pool.active)?;
        let mut prior=initial;
        let mut pending=Vec::new();
        pending.try_reserve_exact(batches.len()).map_err(|_|ImageError::TooLarge)?;
        for &batch in batches{
            if batch.is_empty(){continue;}
            if batch.iter().any(|&n|n>=self.loc.blocks){return Err(CommitError::InvalidDataWrite);}
            let mut addresses=Vec::new();
            addresses.try_reserve_exact(batch.len()).map_err(|_|ImageError::TooLarge)?;
            addresses.extend_from_slice(batch);
            let mut logical=Vec::new();
            logical.try_reserve_exact(batch.len()).map_err(|_|ImageError::TooLarge)?;
            logical.extend_from_slice(batch);
            let mut candidate=clone_map(&active)?;
            super::encrypted::prepare_addresses(&mut candidate,self.loc.volume,logical)?;
            let (next,map,_)=plan_transaction(&self.pool.authority,prior,&active,candidate,Some(self.loc.volume))?;
            pending.push(ExpectedBatch{addresses,prior,next});
            prior=next;active=map;
        }
        pending.reverse();
        self.sequence=Some(Sequence{pending,final_pin:prior});
        Ok(())
    }
    fn close_sequence(&mut self)->Result<(),CommitError>{
        self.ready()?;
        if let Some(seq)=&self.sequence{
            if !seq.pending.is_empty() || self.pool.pin()?!=seq.final_pin ||
                self.pool.authority.current()?!=seq.final_pin{return Err(CommitError::Conflict);}
        }
        self.sequence=None;
        Ok(())
    }
    fn write_batch(&mut self,writes:&[(u64,&Block)])->Result<(),CommitError>{
        self.ready()?;
        if writes.is_empty(){return Ok(());}
        let pin=self.pool.pin()?;
        let expected=if let Some(seq)=&self.sequence{
            let batch=seq.pending.last().ok_or(CommitError::Conflict)?;
            if batch.prior!=pin || !batch.addresses.iter().copied().eq(writes.iter().map(|(n,_)|*n)){
                return Err(CommitError::Conflict);
            }
            Some(batch.next)
        }else{None};
        let mut a=clone_map(&self.pool.active)?;
        crate::commit::authenticated::encrypted::prepare_batch(&mut a,self.loc.volume,writes)?;
        let mut blocks=Vec::new();
        blocks.try_reserve_exact(writes.len()).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        for &(n,data) in writes{blocks.push(NewBlock{volume:self.loc.volume,logical:n,data});}
        let planned=plan_transaction(&self.pool.authority,pin,&self.pool.active,a,Some(self.loc.volume))?;
        if expected.is_some_and(|next|planned.0!=next){return Err(CommitError::Conflict);}
        self.pool.commit_planned(pin,planned,&blocks)?;
        if let Some(seq)=&mut self.sequence{seq.pending.pop();}
        Ok(())
    }
}
impl<D:BlockDevice,A:LocationAuthority> BlockDevice for DynamicEncryptedDevice<'_,D,A>{
    fn block_count(&self)->u64{self.loc.blocks}
    fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),BlockError>{
        out.fill(0);if n>=self.loc.blocks{return Err(BlockError::OutOfRange);}
        let result=self.ready().and_then(|_|self.pool.read_inner(self.loc.volume,n,out));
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
    fn begin_write_sequence(&mut self,batches:&[&[u64]])->Result<bool,BlockError>{
        self.admit_addresses(batches).map(|_|true).map_err(|_|BlockError::Io)
    }
    fn finish_write_sequence(&mut self)->Result<(),BlockError>{
        let result=self.close_sequence();
        if result.is_err(){self.failed=true;}
        result.map_err(|_|BlockError::Io)
    }
}


#[cfg(test)]
mod headroom_tests {
    use super::*;
    struct CountingHash{images:core::cell::Cell<usize>}
    impl LocationAuthority for CountingHash{
        fn current(&mut self)->Result<LocationPin,CommitError>{Err(CommitError::Conflict)}
        fn compare_exchange(&mut self,_:LocationPin,_:LocationPin)->Result<(),CommitError>{Err(CommitError::Conflict)}
        fn sha256(&self,bytes:&[u8])->[u8;32]{
            if bytes.starts_with(b"SOSPIMG1"){self.images.set(self.images.get()+1);}
            // Deterministic nonzero planning oracle, not cryptography.
            let mut out=[1u8;32];
            for (i,&b) in bytes.iter().enumerate(){out[i%32]=out[i%32].wrapping_mul(17).wrapping_add(b);}
            out[0]|=1;out
        }
    }
    #[test]
    fn exact_dynamic_genesis_can_resume_but_never_overwrite_divergent_pages(){
        let hash=CountingHash{images:core::cell::Cell::new(0)};
        let mut a=Allocator::new(0,512).unwrap();
        for id in 1..=240{a.create_volume(id,4).unwrap();}
        let pin=initial_pin(&hash,[3;32],[4;32],&a).unwrap();
        assert!(pin.bank_blocks>1);
        let mut complete=block_dev::MemBlockDevice::new(512);
        seed(&mut complete,&hash,pin,&a).unwrap();
        verify_seed(&mut complete,&hash,pin,&a).unwrap();
        let (_,candidate,_)=build(&hash,[3;32],[4;32],1,&a,clone_map(&a).unwrap(),
            a.shared_free_blocks()).unwrap();
        for missing in 0..pin.bank_blocks{
            let mut disk=block_dev::MemBlockDevice::new(512);
            disk.data_mut().copy_from_slice(complete.data());
            let addr=physical(&candidate,pin.bank_volume,missing).unwrap();
            disk.write_block(addr,&[0;BLOCK_SIZE]).unwrap();
            assert!(verify_seed(&mut disk,&hash,pin,&a).is_err());
            resume_seed(&mut disk,&hash,pin,&a).unwrap();
            assert_eq!(disk.data(),complete.data());
        }
        let mut disk=block_dev::MemBlockDevice::new(512);
        let addr=physical(&candidate,pin.bank_volume,0).unwrap();
        disk.write_block(addr,&[0xa5;BLOCK_SIZE]).unwrap();
        let before=disk.data().to_vec();
        assert_eq!(resume_seed(&mut disk,&hash,pin,&a),Err(CommitError::NotBlank));
        assert_eq!(disk.data(),before.as_slice());
    }
    #[test]
    fn dynamic_layout_hashes_only_the_selected_canonical_map(){
        for volumes in [1u64,240]{
            let hash=CountingHash{images:core::cell::Cell::new(0)};
            let mut empty=Allocator::new(0,512).unwrap();
            for id in 1..=volumes{empty.create_volume(id,4).unwrap();}
            let (pin,old,_)=build(&hash,[3;32],[4;32],1,&empty,clone_map(&empty).unwrap(),
                empty.shared_free_blocks()).unwrap();
            let mut candidate=clone_map(&old).unwrap();
            candidate.allocate(1,0,1,1).unwrap();
            hash.images.set(0);
            let (next,map,record)=plan_transaction(&hash,pin,&old,candidate,None).unwrap();
            assert_eq!(hash.images.get(),1);
            assert_eq!(next.record_offset()!=0,volumes>1);
            assert_eq!(record.starts_with(DELTA_MAGIC),volumes>1);
            assert_eq!(next.map.digest,hash.sha256(&image::encode_with_capacity(&map,2,usize::MAX).unwrap()));
        }
    }
    #[test]
    fn dynamic_clone_rebuilds_free_space_and_classified_ownership(){
        let mut a=Allocator::new(8,128).unwrap();
        a.create_volume(1,16).unwrap();
        a.allocate(1,2,4,1).unwrap();
        a.set_policy(1,crate::Policy{limit:12,guarantee:8}).unwrap();
        a.create_volume(2,2).unwrap();
        a.allocate(2,0,2,1).unwrap();
        a.mark_registry(2,crate::RegistryTag{owner:[6;32],birth:2}).unwrap();
        a.create_volume(3,32).unwrap();
        a.set_policy(3,crate::Policy{limit:32,guarantee:12}).unwrap();
        a.allocate(3,9,3,1).unwrap();
        a.mark_encrypted(3,crate::EncryptedTag{owner:[7;32],birth:3,floor:2,role:crate::EncryptedRole::Unclassified}).unwrap();
        let copy=clone_map(&a).unwrap();
        assert_eq!(copy.snapshot(),a.snapshot());
        assert_eq!(copy.free,a.free);
        assert_eq!(copy.free_blocks(),a.free_blocks());
        assert_eq!(copy.reserved_free_blocks(),a.reserved_free_blocks());
    }
    #[test]
    fn dynamic_metadata_headroom_accounts_for_data_and_own_loan() {
        let mut old=Allocator::new(0,12).unwrap();
        old.create_volume(1,8).unwrap();
        old.create_volume(2,4).unwrap();
        old.set_policy(1,crate::Policy{limit:8,guarantee:6}).unwrap();
        old.set_policy(2,crate::Policy{limit:4,guarantee:4}).unwrap();
        old.allocate(1,0,2,1).unwrap();
        let mut next=clone_map(&old).unwrap();
        // One replacement and one new hole are staged using volume 1's
        // four remaining guaranteed blocks. Only two may be lent again.
        super::super::encrypted::prepare_batch(&mut next,1,&[(0,&[1;DATA_BLOCK_BYTES]),(2,&[2;DATA_BLOCK_BYTES])]).unwrap();
        validate_transition(&old,&next).unwrap();
        assert_eq!(metadata_headroom(&old,&next,None).unwrap(),2);
        assert_eq!(metadata_headroom(&old,&next,Some(1)).unwrap(),4);
        // A new volume cannot consume shared space twice by retiring
        // another old extent. Even if the candidate is valid alone,
        // staging must preserve the predecessor's guarantees.
        let mut next=clone_map(&old).unwrap();
        next.create_volume(3,12).unwrap();
        next.set_policy(2,crate::Policy{limit:4,guarantee:0}).unwrap();
        next.allocate(3,0,3,1).unwrap();
        validate_transition(&old,&next).unwrap();
        assert_eq!(metadata_headroom(&old,&next,None),
            Err(CommitError::Allocation(crate::Error::ReservedSpace)));
    }
}
