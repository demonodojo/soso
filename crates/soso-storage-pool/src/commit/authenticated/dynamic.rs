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

const MAGIC:&[u8;8]=b"SOSPDY01";
pub const PIN_SIZE:usize=176;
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
}
impl LocationPin{
    pub fn encode(self)->Result<[u8;PIN_SIZE],CommitError>{
        let end=self.start.checked_add(self.blocks).ok_or(CommitError::Geometry)?;
        let bank_end=self.bank_start.checked_add(self.bank_blocks).ok_or(CommitError::Geometry)?;
        if self.device==[0;32] || self.device==self.map.binding || self.blocks==0 ||
            self.bank_volume==0 || self.bank_blocks==0 || self.len==0 ||
            self.len>u32::MAX as u64 || self.len.div_ceil(BLOCK_SIZE as u64)!=self.bank_blocks ||
            self.bank_start<self.start || bank_end>end{
            return Err(CommitError::Geometry);
        }
        let mut bytes=[0;PIN_SIZE];
        bytes[..8].copy_from_slice(MAGIC);bytes[8..40].copy_from_slice(&self.device);
        for (i,n) in [self.start,self.blocks,self.bank_start,self.bank_blocks,self.bank_volume,self.len].into_iter().enumerate(){
            bytes[40+i*8..48+i*8].copy_from_slice(&n.to_le_bytes());
        }
        bytes[88..].copy_from_slice(&self.map.encode()?);
        Ok(bytes)
    }
    pub fn decode(bytes:&[u8])->Result<Self,CommitError>{
        if bytes.len()!=PIN_SIZE || &bytes[..8]!=MAGIC{return Err(CommitError::Corrupt);}
        let pin=Self{device:bytes[8..40].try_into().unwrap(),start:read_u64(&bytes[40..48]),
            blocks:read_u64(&bytes[48..56]),bank_start:read_u64(&bytes[56..64]),
            bank_blocks:read_u64(&bytes[64..72]),bank_volume:read_u64(&bytes[72..80]),
            len:read_u64(&bytes[80..88]),map:MapPin::decode(&bytes[88..])?};
        if pin.encode()?.as_slice()!=bytes{return Err(CommitError::Corrupt);}Ok(pin)
    }
    pub fn successor(self,next:Self)->Result<(),CommitError>{
        self.encode()?;next.encode()?;
        if self.device!=next.device || self.start!=next.start || self.blocks!=next.blocks ||
            self.map.binding!=next.map.binding ||
            self.map.generation.checked_add(1)!=Some(next.map.generation) ||
            self.bank_start<next.bank_start+next.bank_blocks &&
                next.bank_start<self.bank_start+self.bank_blocks{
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
fn joint_run(old:&Allocator,next:&Allocator,blocks:u64)->Result<u64,CommitError>{
    if blocks==0 || blocks>old.shared_free_blocks().min(next.shared_free_blocks()){
        return Err(CommitError::Allocation(crate::Error::ReservedSpace));
    }
    let mut l=old.free.iter();let mut r=next.free.iter();
    let mut a=l.next();let mut b=r.next();
    while let (Some((&s,&n)),Some((&t,&m)))=(a,b){
        let start=s.max(t);let end=(s+n).min(t+m);
        if end.saturating_sub(start)>=blocks{return Ok(start);}
        if s+n<=t+m{a=l.next();}else{b=r.next();}
    }
    Err(CommitError::Allocation(crate::Error::NoSpace))
}
fn reserve(a:&mut Allocator,id:VolumeId,owner:[u8;32],birth:u64,start:u64,blocks:u64)
    ->Result<(),CommitError>{
    if blocks>a.shared_free_blocks(){return Err(CommitError::Allocation(crate::Error::ReservedSpace));}
    a.create_volume(id,blocks).map_err(CommitError::Allocation)?;
    a.restore_extent(id,crate::Extent{logical:0,physical:start,blocks}).map_err(CommitError::Allocation)?;
    a.mark_registry(id,crate::RegistryTag{owner,birth}).map_err(CommitError::Allocation)
}
fn check_bank(a:&Allocator,pin:LocationPin)->Result<(),CommitError>{
    let v=a.volumes.get(&pin.bank_volume).ok_or(CommitError::Corrupt)?;
    if v.registry!=Some(crate::RegistryTag{owner:pin.device,birth:pin.map.generation}) ||
        v.encrypted.is_some() || v.capacity!=pin.bank_blocks || v.used!=pin.bank_blocks ||
        v.policy!=(crate::Policy{limit:pin.bank_blocks,guarantee:0}) ||
        v.extents.len()!=1 || v.extents.get(&0)!=Some(&crate::Extent{logical:0,
            physical:pin.bank_start,blocks:pin.bank_blocks}) ||
        a.volumes.iter().any(|(&id,v)|id!=pin.bank_volume && (v.registry.is_some() || v.encrypted.is_some())){
        return Err(CommitError::Corrupt);
    }
    Ok(())
}
/// Compute exact bank size including the reservation's OWN map record.
/// The temporary one-block reservation affects encoded length, not
/// placement. The final destination must be free in BOTH maps, before
/// releasing anything from the selected generation.
fn build(authority:&impl LocationAuthority,device:[u8;32],pool:[u8;32],generation:u64,
    old:&Allocator,mut candidate:Allocator)->Result<(LocationPin,Allocator,Vec<u8>),CommitError>{
    let id=free_id(&candidate)?;
    let temp=joint_run(old,&candidate,1)?;
    reserve(&mut candidate,id,device,generation,temp,1)?;
    let len=image::encoded_len(&candidate,usize::MAX)?;
    candidate.remove_registry(id).map_err(CommitError::Allocation)?;
    let blocks=u64::try_from(len.div_ceil(BLOCK_SIZE)).map_err(|_|CommitError::Geometry)?;
    let bank_start=joint_run(old,&candidate,blocks)?;
    reserve(&mut candidate,id,device,generation,bank_start,blocks)?;
    validate_transition(old,&candidate)?;
    let bytes=image::encode_with_capacity(&candidate,generation,usize::MAX)?;
    if bytes.len()!=len{return Err(CommitError::Corrupt);}
    let pin=LocationPin{device,start:candidate.start,blocks:candidate.total,bank_start,
        bank_blocks:blocks,bank_volume:id,len:len as u64,map:MapPin{binding:pool,generation,
            slot:((generation.checked_sub(1).ok_or(CommitError::GenerationOverflow)?)&1) as u8,
            digest:authority.sha256(&bytes)}};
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
    let mut bytes=Vec::new();bytes.try_reserve_exact(len).map_err(|_|ImageError::TooLarge)?;
    let mut page=[0;BLOCK_SIZE];
    for i in 0..pin.bank_blocks{
        fresh(dev,pin.bank_start-pin.start+i,&mut page)?;
        let n=(len-bytes.len()).min(BLOCK_SIZE);
        bytes.extend_from_slice(&page[..n]);
        if page[n..].iter().any(|b|*b!=0){return Err(CommitError::Corrupt);}
    }
    // Authenticate before decoding any untrusted allocator metadata.
    if authority.sha256(&bytes)!=pin.map.digest{return Err(CommitError::Corrupt);}
    let (generation,a)=image::decode_with_capacity(&bytes,pin.start,pin.blocks,len)?;
    if generation!=pin.map.generation || image::encode_with_capacity(&a,generation,len)?!=bytes{
        return Err(CommitError::Corrupt);
    }
    check_bank(&a,pin)?;Ok((a,bytes))
}
fn write_map<D:BlockDevice,A:LocationAuthority>(dev:&mut D,authority:&A,pin:LocationPin,bytes:&[u8])
    ->Result<(),CommitError>{
    if dev.block_count()!=pin.blocks || u64::try_from(bytes.len()).ok()!=Some(pin.len) ||
        authority.sha256(bytes)!=pin.map.digest{return Err(CommitError::Geometry);}
    for (i,chunk) in bytes.chunks(BLOCK_SIZE).enumerate(){
        let mut page=[0;BLOCK_SIZE];page[..chunk.len()].copy_from_slice(chunk);
        let n=pin.bank_start-pin.start+i as u64;
        dev.write_block(n,&page).map_err(|_|CommitError::Io)?;
        dev.invalidate_block(n);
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
    let (_,_,bytes)=build(authority,authorized.device,authorized.map.binding,1,a,clone_map(a)?)?;
    let mut page=[0;BLOCK_SIZE];
    for i in 0..authorized.bank_blocks{
        fresh(dev,authorized.bank_start-authorized.start+i,&mut page)?;
        if page.iter().any(|b|*b!=0){return Err(CommitError::NotBlank);}
    }
    write_map(dev,authority,authorized,&bytes)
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
        write_map(&mut self.dev,&self.authority,next,&bytes)?;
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
