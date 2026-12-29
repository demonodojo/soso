//! Experimental primary-index migration profile. SOSPXP01 selects both
//! the extent tree and the volume-policy chain in ONE authenticated
//! record. Their physical pages are the implicit private metadata
//! allocation, reconstructed from authenticated reachability, not from
//! self-referential extents or an auxiliary fixed region.
//! Experimental offline publication only. No installed/VFS caller may
//! select this profile until migration and publication are validated.
use super::*;
use super::super::extent_index::{self,PageRef,PageStore,REF_BYTES};
use alloc::collections::BTreeSet;
use crate::Volume;
mod update;
mod classified;
pub use classified::PrimaryEncryptedDevice;
pub(crate) use classified::PrimarySequence;

const MAGIC:&[u8;8]=b"SOSPXP01";
const POLICY_MAGIC:&[u8;8]=b"SOSPVL01";
const ROLE_POLICY_MAGIC:&[u8;8]=b"SOSPVL02";
fn policy_format(page:&Block)->Result<bool,CommitError>{
    if page.starts_with(POLICY_MAGIC){Ok(false)}
    else if page.starts_with(ROLE_POLICY_MAGIC){Ok(true)}
    else{Err(CommitError::Corrupt)}
}
const POLICY_HEADER:usize=56;
const RECORD_BYTES:usize=88;
const PER_PAGE:usize=(BLOCK_SIZE-POLICY_HEADER)/RECORD_BYTES;
pub const PRIMARY_PIN_BYTES:usize=192+REF_BYTES;

fn n(bytes:&[u8],at:usize)->u64{read_u64(&bytes[at..at+8])}
fn put(bytes:&mut [u8],at:usize,value:u64){bytes[at..at+8].copy_from_slice(&value.to_le_bytes());}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct PrimaryPin{
    pub device:[u8;32],pub pool:[u8;32],pub start:u64,pub blocks:u64,
    pub generation:u64,pub metadata_volume:VolumeId,
    // Commitment to the exact old SOSPDY04 locator, NOT its map digest
    // interpreted as an index digest.
    pub migration:[u8;32],
    pub policy_address:u64,pub policy_digest:[u8;32],pub volumes:u64,
    pub extents:Option<PageRef>,
}
impl PrimaryPin{
    pub fn encode(self)->Result<[u8;PRIMARY_PIN_BYTES],CommitError>{
        if self.device==[0;32] || self.pool==[0;32] || self.device==self.pool ||
            self.blocks==0 || self.start.checked_add(self.blocks).is_none() ||
            self.generation<2 || self.metadata_volume==0 || self.migration==[0;32] ||
            self.policy_address>=self.blocks || self.policy_digest==[0;32] ||
            self.volumes.div_ceil(PER_PAGE as u64).max(1)>self.blocks{
            return Err(CommitError::Corrupt);
        }
        let mut bytes=[0;PRIMARY_PIN_BYTES];bytes[..8].copy_from_slice(MAGIC);
        bytes[8..40].copy_from_slice(&self.device);bytes[40..72].copy_from_slice(&self.pool);
        for (i,value) in [self.start,self.blocks,self.generation,self.metadata_volume].into_iter().enumerate(){
            put(&mut bytes,72+i*8,value);
        }
        bytes[104..136].copy_from_slice(&self.migration);put(&mut bytes,136,self.policy_address);
        bytes[144..176].copy_from_slice(&self.policy_digest);put(&mut bytes,176,self.volumes);
        if let Some(root)=self.extents{
            if root.address>=self.blocks || root.count>self.blocks ||
                u64::from(root.level)>=self.blocks || root.address==self.policy_address{
                return Err(CommitError::Corrupt);
            }
            put(&mut bytes,184,1);
            bytes[192..].copy_from_slice(&root.encode()?);
        }
        Ok(bytes)
    }
    pub fn decode(bytes:&[u8])->Result<Self,CommitError>{
        if bytes.len()!=PRIMARY_PIN_BYTES || !bytes.starts_with(MAGIC){return Err(CommitError::Corrupt);}
        let pin=Self{device:bytes[8..40].try_into().unwrap(),pool:bytes[40..72].try_into().unwrap(),
            start:n(bytes,72),blocks:n(bytes,80),generation:n(bytes,88),metadata_volume:n(bytes,96),
            migration:bytes[104..136].try_into().unwrap(),policy_address:n(bytes,136),
            policy_digest:bytes[144..176].try_into().unwrap(),volumes:n(bytes,176),
            extents:match n(bytes,184){0=>None,1=>Some(PageRef::decode(&bytes[192..])?),
                _=>return Err(CommitError::Corrupt)}};
        if pin.encode()?.as_slice()!=bytes{return Err(CommitError::Corrupt);}Ok(pin)
    }
    pub fn check_migration(self,old:LocationPin,authority:&impl LocationAuthority)->Result<(),CommitError>{
        self.encode()?;
        if self.device!=old.device || self.pool!=old.map.binding || self.start!=old.start ||
            self.blocks!=old.blocks || old.map.generation.checked_add(1)!=Some(self.generation) ||
            self.metadata_volume!=old.bank_volume || self.migration!=authority.sha256(&old.encode()?){
            return Err(CommitError::Conflict);
        }
        Ok(())
    }

    /// The original migration commitment and metadata identity are
    /// immutable. Only the generation and authenticated roots advance.
    pub fn successor(self,next:Self)->Result<(),CommitError>{
        self.encode()?;next.encode()?;
        if self.device!=next.device || self.pool!=next.pool || self.start!=next.start ||
            self.blocks!=next.blocks || self.metadata_volume!=next.metadata_volume ||
            self.migration!=next.migration ||
            self.generation.checked_add(1)!=Some(next.generation){
            return Err(CommitError::Conflict);
        }
        Ok(())
    }
}

/// Same physical monotonic selector as the old dynamic locator. A second
/// independent journal is not a migration authority. On ambiguity reopen
/// the selected format explicitly; never fall back to the old locator.
pub trait PrimaryAuthority:LocationAuthority{
    fn current_primary(&mut self)->Result<PrimaryPin,CommitError>;
    fn compare_exchange_primary(&mut self,old:LocationPin,next:PrimaryPin)->Result<(),CommitError>;
    /// Same-format publication, not migration or a second authority.
    /// Old adapters fail closed until explicitly implementing it.
    fn advance_primary(&mut self,_old:PrimaryPin,_next:PrimaryPin)->Result<(),CommitError>{
        Err(CommitError::Conflict)
    }
}

#[derive(Clone,Copy)]
struct Descriptor{id:VolumeId,capacity:u64,policy:crate::Policy,
    registry:Option<crate::RegistryTag>,encrypted:Option<crate::EncryptedTag>}
impl Descriptor{
    fn from_volume(id:VolumeId,v:&Volume)->Self{
        Self{id,capacity:v.capacity,policy:v.policy,registry:v.registry,encrypted:v.encrypted}
    }
    fn encode(self,pin:&PrimaryPin)->Result<[u8;RECORD_BYTES],CommitError>{
        if self.id==0 || self.id==pin.metadata_volume || self.capacity==0 ||
            self.policy.limit>self.capacity || self.policy.guarantee>self.policy.limit{
            return Err(CommitError::Corrupt);
        }
        let (kind,owner,birth,floor)=match (self.registry,self.encrypted){
            (None,None)=>(0,[0;32],0,0),
            (Some(t),None) if self.policy.limit==self.capacity && self.policy.guarantee==0=>(1,t.owner,t.birth,0),
            (None,Some(t)) if self.policy.limit==self.capacity && t.floor<=self.policy.guarantee=>
                (match t.role{crate::EncryptedRole::Unclassified=>2,crate::EncryptedRole::Retention=>3},t.owner,t.birth,t.floor),
            _=>return Err(CommitError::Corrupt),
        };
        if kind!=0 && (owner==[0;32] || owner==pin.device || birth<=METADATA_BIRTH || birth>pin.generation){
            return Err(CommitError::Corrupt);
        }
        let mut bytes=[0;RECORD_BYTES];
        for (i,v) in [self.id,self.capacity,self.policy.limit,self.policy.guarantee,kind].into_iter().enumerate(){
            put(&mut bytes,i*8,v);
        }
        bytes[40..72].copy_from_slice(&owner);put(&mut bytes,72,birth);put(&mut bytes,80,floor);
        Ok(bytes)
    }
    fn decode(bytes:&[u8],pin:&PrimaryPin,roles:bool)->Result<Self,CommitError>{
        let owner=bytes[40..72].try_into().unwrap();let birth=n(bytes,72);let floor=n(bytes,80);
        let (registry,encrypted)=match n(bytes,32){
            0=>(None,None),
            1=>(Some(crate::RegistryTag{owner,birth}),None),
            2=>(None,Some(crate::EncryptedTag{owner,birth,floor,role:crate::EncryptedRole::Unclassified})),
            3 if roles=>(None,Some(crate::EncryptedTag{owner,birth,floor,role:crate::EncryptedRole::Retention})),
            _=>return Err(CommitError::Corrupt),
        };
        let d=Self{id:n(bytes,0),capacity:n(bytes,8),policy:crate::Policy{limit:n(bytes,16),guarantee:n(bytes,24)},
            registry,encrypted};
        if d.encode(pin)?.as_slice()!=bytes{return Err(CommitError::Corrupt);}Ok(d)
    }
}

// The preview and replay share one exact physical reservation. Preview
// retains a digest per page plus only the most recently generated page;
// replay validates every generated page against that digest before I/O.
struct PreviewPages<'a,A>{
    authority:&'a A,blocks:u64,addresses:&'a [u64],hashes:Vec<[u8;32]>,
    last:Option<(u64,Block)>,reserved:usize,
}
impl<A:LocationAuthority> PageStore for PreviewPages<'_,A>{
    fn block_count(&self)->u64{self.blocks}
    fn read_fresh(&mut self,address:u64,out:&mut Block)->Result<(),CommitError>{
        let (at,page)=self.last.as_ref().ok_or(CommitError::Corrupt)?;
        if *at!=address{return Err(CommitError::Corrupt);}
        *out=*page;Ok(())
    }
    fn reserve_new(&mut self,pages:u64)->Result<(),CommitError>{
        let n=usize::try_from(pages).map_err(|_|ImageError::TooLarge)?;
        if self.reserved!=0 || n>self.addresses.len().saturating_sub(self.hashes.len()){
            return Err(CommitError::Allocation(crate::Error::NoSpace));
        }
        self.reserved=n;Ok(())
    }
    fn stage_new(&mut self,page:&Block)->Result<u64,CommitError>{
        if self.reserved==0{return Err(CommitError::Conflict);}
        let address=*self.addresses.get(self.hashes.len()).ok_or(CommitError::Corrupt)?;
        self.hashes.push(self.authority.sha256(page));self.last=Some((address,*page));
        self.reserved-=1;Ok(address)
    }
    fn sha256(&self,page:&Block)->[u8;32]{self.authority.sha256(page)}
}

struct ReplayPages<'a,D,A>{
    dev:&'a mut D,authority:&'a A,addresses:&'a [u64],hashes:&'a [[u8;32]],
    index:usize,reserved:usize,
}
impl<D:BlockDevice,A:LocationAuthority> PageStore for ReplayPages<'_,D,A>{
    fn block_count(&self)->u64{self.dev.block_count()}
    fn read_fresh(&mut self,address:u64,out:&mut Block)->Result<(),CommitError>{
        if self.index==0 || self.addresses.get(self.index-1)!=Some(&address){
            return Err(CommitError::Corrupt);
        }
        fresh(self.dev,address,out)
    }
    fn reserve_new(&mut self,pages:u64)->Result<(),CommitError>{
        let n=usize::try_from(pages).map_err(|_|ImageError::TooLarge)?;
        if self.reserved!=0 || n>self.addresses.len().saturating_sub(self.index){
            return Err(CommitError::Conflict);
        }
        self.reserved=n;Ok(())
    }
    fn stage_new(&mut self,page:&Block)->Result<u64,CommitError>{
        if self.reserved==0{return Err(CommitError::Conflict);}
        let address=*self.addresses.get(self.index).ok_or(CommitError::Corrupt)?;
        if self.hashes.get(self.index)!=Some(&self.authority.sha256(page)){
            return Err(CommitError::Corrupt);
        }
        self.dev.write_block(address,page).map_err(|_|CommitError::Io)?;
        self.dev.invalidate_block(address);
        self.index+=1;self.reserved-=1;Ok(address)
    }
    fn sha256(&self,page:&Block)->[u8;32]{self.authority.sha256(page)}
}

struct DiskPages<'a,D,A>{dev:&'a mut D,authority:&'a A}
impl<D:BlockDevice,A:LocationAuthority> PageStore for DiskPages<'_,D,A>{
    fn block_count(&self)->u64{self.dev.block_count()}
    fn read_fresh(&mut self,address:u64,out:&mut Block)->Result<(),CommitError>{fresh(self.dev,address,out)}
    fn reserve_new(&mut self,_:u64)->Result<(),CommitError>{Err(CommitError::Conflict)}
    fn stage_new(&mut self,_:&Block)->Result<u64,CommitError>{Err(CommitError::Conflict)}
    fn sha256(&self,page:&Block)->[u8;32]{self.authority.sha256(page)}
}

// Physical metadata runs are canonical in ascending physical order.
// The selected roots, rather than a self-referential extent entry,
// determine these allocations.
fn metadata_runs(start:u64,seen:&BTreeSet<u64>)->Result<Vec<crate::Extent>,CommitError>{
    let mut runs:Vec<crate::Extent>=Vec::new();
    for (logical,&address) in seen.iter().enumerate(){
        let physical=start.checked_add(address).ok_or(CommitError::Geometry)?;
        if let Some(last)=runs.last_mut(){
            if last.physical+last.blocks==physical{
                last.blocks+=1;continue;
            }
        }
        runs.try_reserve(1).map_err(|_|ImageError::TooLarge)?;
        runs.push(crate::Extent{logical:logical as u64,physical,blocks:1});
    }
    Ok(runs)
}

fn reconstruct(store:&mut impl PageStore,pin:PrimaryPin)->Result<Allocator,CommitError>{
    pin.encode()?;
    if store.block_count()!=pin.blocks{return Err(CommitError::Geometry);}
    let mut candidate=Allocator::new(pin.start,pin.blocks).map_err(CommitError::Allocation)?;
    let mut descriptors=Vec::new();let mut seen=BTreeSet::new();
    let mut address=pin.policy_address;let mut digest=pin.policy_digest;
    let mut remaining=pin.volumes;let mut previous=0;
    for _ in 0..pin.volumes.div_ceil(PER_PAGE as u64).max(1){
        if address>=pin.blocks || !seen.insert(address){return Err(CommitError::Corrupt);}
        let mut page=[0;BLOCK_SIZE];store.read_fresh(address,&mut page)?;
        if store.sha256(&page)!=digest{return Err(CommitError::Corrupt);}
        let roles=policy_format(&page)?;
        let count=remaining.min(PER_PAGE as u64) as usize;
        if n(&page,48)!=count as u64 ||
            page[POLICY_HEADER+count*RECORD_BYTES..].iter().any(|&b|b!=0){
            return Err(CommitError::Corrupt);
        }
        descriptors.try_reserve(count).map_err(|_|ImageError::TooLarge)?;
        let mut has_role=false;
        for raw in page[POLICY_HEADER..POLICY_HEADER+count*RECORD_BYTES].chunks_exact(RECORD_BYTES){
            let d=Descriptor::decode(raw,&pin,roles)?;
            has_role|=d.encrypted.is_some_and(|t|t.role==crate::EncryptedRole::Retention);
            if d.id<=previous{return Err(CommitError::Corrupt);}previous=d.id;
            candidate.create_volume(d.id,d.capacity).map_err(CommitError::Allocation)?;
            descriptors.push(d);
        }
        if roles!=has_role{return Err(CommitError::Corrupt);}
        remaining-=count as u64;address=n(&page,8);digest=page[16..48].try_into().unwrap();
        if remaining==0{
            if address!=0 || digest!=[0;32]{return Err(CommitError::Corrupt);}
        }else if digest==[0;32]{return Err(CommitError::Corrupt);}
    }
    if remaining!=0{return Err(CommitError::Corrupt);}
    let (_,extent_pages)=extent_index::verify_reachable(store,pin.extents,|e|{
        candidate.restore_extent(e.key.volume,crate::Extent{logical:e.key.logical,physical:e.physical,blocks:e.blocks})
            .map_err(CommitError::Allocation)
    })?;
    for address in extent_pages{
        if !seen.insert(address){return Err(CommitError::Corrupt);}
    }
    // Reserve all reachable metadata BEFORE granting any volume's
    // guarantees. An overlap with payload or another page is corruption.
    let runs=metadata_runs(pin.start,&seen)?;
    reserve(&mut candidate,pin.metadata_volume,pin.device,METADATA_BIRTH,&runs,seen.len() as u64)?;
    for d in descriptors{
        candidate.set_policy(d.id,d.policy).map_err(CommitError::Allocation)?;
        if let Some(tag)=d.registry{candidate.mark_registry(d.id,tag).map_err(CommitError::Allocation)?;}
        if let Some(tag)=d.encrypted{candidate.mark_encrypted(d.id,tag).map_err(CommitError::Allocation)?;}
    }
    Ok(candidate)
}

fn same_map(a:&Allocator,b:&Allocator)->bool{
    a.start==b.start && a.total==b.total && a.free==b.free && a.free_blocks()==b.free_blocks() &&
        a.volumes.len()==b.volumes.len() && a.volumes.iter().zip(b.volumes.iter()).all(|((id,v),(other,w))|
            id==other && v.capacity==w.capacity && v.policy==w.policy && v.used==w.used &&
            v.registry==w.registry && v.encrypted==w.encrypted && v.extents==w.extents)
}

struct Plan{pin:PrimaryPin,pages:Vec<(u64,Block)>,candidate:Allocator}
struct MigrationPlan{
    pin:PrimaryPin,candidate:Allocator,runs:Vec<crate::Extent>,
    addresses:Vec<u64>,hashes:Vec<[u8;32]>,
}
fn generate_migration(store:&mut impl PageStore,mut pin:PrimaryPin,payload:&Allocator)
    ->Result<PrimaryPin,CommitError>{
    // Every stage verifies its own page; the complete graph is verified
    // after replay + flush, before the sole monotonic selector advances.
    pin.extents=extent_index::build_dense_staged(store,payload)?;
    let policy_pages=payload.volumes.len().div_ceil(PER_PAGE).max(1);
    store.reserve_new(policy_pages as u64)?;
    let mut records=payload.volumes.iter().rev();let mut next=0;let mut digest=[0;32];
    for i in (0..policy_pages).rev(){
        let len=(payload.volumes.len()-i*PER_PAGE).min(PER_PAGE);
        let mut page=[0;BLOCK_SIZE];page[..8].copy_from_slice(POLICY_MAGIC);
        put(&mut page,8,next);page[16..48].copy_from_slice(&digest);put(&mut page,48,len as u64);
        for j in (0..len).rev(){
            let (&id,v)=records.next().ok_or(CommitError::Corrupt)?;
            let at=POLICY_HEADER+j*RECORD_BYTES;
            page[at..at+RECORD_BYTES].copy_from_slice(&Descriptor::from_volume(id,v).encode(&pin)?);
        }
        next=store.stage_new(&page)?;digest=store.sha256(&page);
        if digest==[0;32]{return Err(CommitError::Corrupt);}
    }
    if records.next().is_some(){return Err(CommitError::Corrupt);}
    pin.policy_address=next;pin.policy_digest=digest;pin.encode()?;Ok(pin)
}
fn plan(authority:&impl LocationAuthority,old_pin:LocationPin,old:&Allocator)->Result<MigrationPlan,CommitError>{
    check_bank(old,old_pin)?;
    if old.volumes.values().any(|v|v.encrypted.is_some_and(|t|t.role!=crate::EncryptedRole::Unclassified)){
        return Err(CommitError::Corrupt);
    }
    let mut candidate=clone_map(old)?;
    candidate.remove_registry(old_pin.bank_volume).map_err(CommitError::Allocation)?;
    let (_,tree_pages)=extent_index::dense_layout(&candidate)?;
    let policy_pages=candidate.volumes.len().div_ceil(PER_PAGE).max(1) as u64;
    let total=tree_pages.checked_add(policy_pages).ok_or(CommitError::Geometry)?;
    let runs=joint_runs(old,&candidate,total,old.shared_free_blocks())?;
    let count=usize::try_from(total).map_err(|_|ImageError::TooLarge)?;
    let mut addresses=Vec::new();addresses.try_reserve_exact(count).map_err(|_|ImageError::TooLarge)?;
    for run in &runs{
        for p in run.physical..run.physical+run.blocks{addresses.push(p-old_pin.start);}
    }
    if addresses.len()!=count{return Err(CommitError::Corrupt);}
    let mut hashes=Vec::new();hashes.try_reserve_exact(count).map_err(|_|ImageError::TooLarge)?;
    let initial=PrimaryPin{device:old_pin.device,pool:old_pin.map.binding,start:old_pin.start,
        blocks:old_pin.blocks,generation:old_pin.map.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?,
        metadata_volume:old_pin.bank_volume,migration:authority.sha256(&old_pin.encode()?),
        policy_address:0,policy_digest:[0;32],volumes:candidate.volumes.len() as u64,extents:None};
    let (pin,hashes)={
        let mut preview=PreviewPages{authority,blocks:old_pin.blocks,addresses:&addresses,hashes,last:None,reserved:0};
        let pin=generate_migration(&mut preview,initial,&candidate)?;
        if preview.reserved!=0 || preview.hashes.len()!=count{return Err(CommitError::Corrupt);}
        (pin,preview.hashes)
    };
    pin.check_migration(old_pin,authority)?;
    // Preflight the complete durable allocation and all existing
    // guarantees before permitting any writes. No dense page Vec.
    reserve(&mut candidate,pin.metadata_volume,pin.device,METADATA_BIRTH,&runs,total)?;
    validate_transition(old,&candidate)?;
    Ok(MigrationPlan{pin,candidate,runs,addresses,hashes})
}

impl<'a,'d,D:BlockDevice,A:PrimaryAuthority> Dynamic<crate::device::lease::Region<'a,'d,D>,A>{
    fn primary_plan(&mut self)->Result<MigrationPlan,CommitError>{
        let old=self.pin()?;
        if self.authority.current()!=Ok(old){self.fenced=true;return Err(CommitError::Conflict);}
        let fresh=read_map(&mut self.dev,&self.authority,old);
        let (actual,_)=match fresh{Ok(v)=>v,Err(e)=>{self.fenced=true;return Err(e);}};
        if !same_map(&actual,&self.active){self.fenced=true;return Err(CommitError::Corrupt);}
        let planned=plan(&self.authority,old,&actual)?;
        if self.authority.current()!=Ok(old){self.fenced=true;return Err(CommitError::Conflict);}
        Ok(planned)
    }

    /// Offline/disposable migration preview. No writes or NV changes.
    /// The caller must explicitly authorize the exact preview digest.
    pub fn preview_primary_migration(&mut self)->Result<PrimaryPin,CommitError>{
        Ok(self.primary_plan()?.pin)
    }

    /// Experimental irreversible migration to the offline primary backend.
    /// No installed callers. An independently authorized digest of the
    /// exact new pin is required. Do not invoke on a production pool.
    /// Both formats use the same NV journal; errors after staging fence
    /// the old session, even if the CAS may have committed.
    pub fn migrate_primary(&mut self,authorized:[u8;32])->Result<PrimaryPin,CommitError>{
        let old=self.pin()?;
        let MigrationPlan{pin,mut candidate,runs,addresses,hashes}=self.primary_plan()?;
        if self.authority.sha256(&pin.encode()?)!=authorized{return Err(CommitError::Conflict);}
        candidate.remove_registry(pin.metadata_volume).map_err(CommitError::Allocation)?;
        self.fenced=true;
        if self.authority.current()?!=old{return Err(CommitError::Conflict);}
        {
            let mut replay=ReplayPages{dev:&mut self.dev,authority:&self.authority,
                addresses:&addresses,hashes:&hashes,index:0,reserved:0};
            if generate_migration(&mut replay,pin,&candidate)?!=pin ||
                replay.reserved!=0 || replay.index!=addresses.len(){return Err(CommitError::Corrupt);}
        }
        reserve(&mut candidate,pin.metadata_volume,pin.device,METADATA_BIRTH,&runs,addresses.len() as u64)?;
        self.dev.flush().map_err(|_|CommitError::Io)?;
        let read=reconstruct(&mut DiskPages{dev:&mut self.dev,authority:&self.authority},pin)?;
        if !same_map(&read,&candidate) || self.authority.current()?!=old{return Err(CommitError::Corrupt);}
        self.authority.compare_exchange_primary(old,pin)?;
        if self.authority.current_primary()?!=pin{return Err(CommitError::Conflict);}
        Ok(pin)
    }
}

/// Exclusive offline primary session. No legacy fallback, generic
/// classified writes, or raw metadata exposure.
pub struct Primary<D:BlockDevice,A:PrimaryAuthority>{dev:D,authority:A,pin:PrimaryPin,active:Allocator,fenced:bool}
impl<'a,'d,D:BlockDevice,A:PrimaryAuthority> Primary<crate::device::lease::Region<'a,'d,D>,A>{
    pub fn open_leased(mut dev:crate::device::lease::Region<'a,'d,D>,mut authority:A,
        device:[u8;32],pool:[u8;32],device_blocks:u64,start:u64,blocks:u64)->Result<Self,CommitError>{
        let pin=authority.current_primary()?;
        if pin.device!=device || pin.pool!=pool || pin.start!=start || pin.blocks!=blocks ||
            !dev.matches_local(device_blocks,start,blocks){return Err(CommitError::Conflict);}
        let active=reconstruct(&mut DiskPages{dev:&mut dev,authority:&authority},pin)?;
        if authority.current_primary()?!=pin{return Err(CommitError::Conflict);}
        Ok(Self{dev,authority,pin,active,fenced:false})
    }
}
impl<D:BlockDevice,A:PrimaryAuthority> Primary<D,A>{
    pub fn pin(&self)->Result<PrimaryPin,CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}Ok(self.pin)
    }
    pub fn snapshot(&self)->Result<crate::Snapshot,CommitError>{self.pin()?;Ok(self.active.snapshot())}
    pub fn audit(&mut self)->Result<(),CommitError>{
        let pin=self.pin()?;
        let result=(||{
            if self.authority.current_primary()?!=pin{return Err(CommitError::Conflict);}
            let actual=reconstruct(&mut DiskPages{dev:&mut self.dev,authority:&self.authority},pin)?;
            if !same_map(&actual,&self.active) || self.authority.current_primary()?!=pin{
                return Err(CommitError::Corrupt);
            }
            Ok(())
        })();if result.is_err(){self.fenced=true;}result
    }
}
