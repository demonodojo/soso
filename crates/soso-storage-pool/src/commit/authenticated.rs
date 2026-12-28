//! Independently authenticated pool map, experimental offline profile.
//! CRC and the numerically newest slot do not establish freshness.
//! The caller owns an exclusive device/index lease, authenticates the
//! device and geometry independently and drains/resets I/O on recovery.
//! The authority is the commit point; never open this pool through the
//! legacy DataSession::open after provisioning an authenticated map.
use super::*;

pub const PIN_BYTES:usize=88;
const PIN_MAGIC:&[u8;8]=b"SOSPAP01";

/// The authority pins this entire canonical record, not just its revision.
/// Binding identifies the real provisioned pool/device and NV definition.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct MapPin{
    pub binding:[u8;32],
    pub generation:u64,
    pub slot:u8,
    pub digest:[u8;32],
}
impl MapPin{
    pub fn encode(self)->Result<[u8;PIN_BYTES],CommitError>{
        if self.binding==[0;32] || self.digest==[0;32] || self.generation==0 ||
            self.slot!=((self.generation-1)&1) as u8{
            return Err(CommitError::Corrupt);
        }
        let mut out=[0;PIN_BYTES];
        out[..8].copy_from_slice(PIN_MAGIC);
        out[8..40].copy_from_slice(&self.binding);
        out[40..48].copy_from_slice(&self.generation.to_le_bytes());
        out[48]=self.slot;
        out[56..88].copy_from_slice(&self.digest);
        Ok(out)
    }
    pub fn decode(bytes:&[u8])->Result<Self,CommitError>{
        if bytes.len()!=PIN_BYTES || &bytes[..8]!=PIN_MAGIC{return Err(CommitError::Corrupt);}
        let pin=Self{binding:bytes[8..40].try_into().unwrap(),
            generation:read_u64(&bytes[40..48]),slot:bytes[48],
            digest:bytes[56..88].try_into().unwrap()};
        if pin.encode()?.as_slice()!=bytes{return Err(CommitError::Corrupt);}
        Ok(pin)
    }
}

/// Independently authenticated monotonic authority, e.g. a dedicated TPM
/// NV_Extend checkpoint. A disk-only file or a mock is not production
/// authority. CAS may fail after committing; never retry implicitly.
/// SHA-256 must come from the trusted implementation.
pub trait MapAuthority{
    fn current(&mut self)->Result<MapPin,CommitError>;
    fn compare_exchange(&mut self,old:MapPin,new:MapPin)->Result<(),CommitError>;
    fn sha256(&self,bytes:&[u8])->[u8;32];
}

fn make_pin(authority:&impl MapAuthority,binding:[u8;32],generation:u64,slot:usize,
    allocator:&Allocator,capacity:usize)->Result<MapPin,CommitError>{
    let payload=image::encode_with_capacity(allocator,generation,capacity)?;
    let pin=MapPin{binding,generation,slot:u8::try_from(slot).map_err(|_|CommitError::Corrupt)?,
        digest:authority.sha256(&payload)};
    pin.encode()?;
    Ok(pin)
}

/// Compute the exact authorized genesis for an empty, explicitly
/// provisioned pool. No disk reads/writes or automatic NV provisioning.
pub fn initial_pin(authority:&impl MapAuthority,binding:[u8;32],allocator:&Allocator,
    capacity:usize)->Result<MapPin,CommitError>{
    if allocator.free_blocks()!=allocator.total_blocks(){return Err(CommitError::RetainedExtent);}
    make_pin(authority,binding,1,0,allocator,capacity)
}

/// Authenticate exact bytes BEFORE decoding untrusted allocation metadata.
/// Do not inspect or trust the nonselected slot; it may contain an
/// uncommitted successor, damaged bytes or an older published map.
fn read_pinned<D:DataIo>(io:&mut D,authority:&impl MapAuthority,pin:MapPin,
    start:u64,blocks:u64)->Result<Recovered,CommitError>{
    pin.encode()?;
    let slot=usize::from(pin.slot);
    let marker=io.read_marker(slot)?;
    let len=read_u32(&marker[16..20]) as usize;
    let capacity=io.payload_capacity();
    if &marker[..8]!=MAGIC || read_u64(&marker[8..16])!=pin.generation ||
        read_u32(&marker[24..28])!=slot as u32 || !(52..=capacity).contains(&len) ||
        image::crc32c(&marker[..28])!=read_u32(&marker[28..]){
        return Err(CommitError::Corrupt);
    }
    let mut bytes=Vec::new();
    bytes.try_reserve_exact(len).map_err(|_|CommitError::Image(ImageError::TooLarge))?;
    bytes.resize(len,0);
    io.read_payload(slot,&mut bytes)?;
    if authority.sha256(&bytes)!=pin.digest ||
        make_marker(slot,pin.generation,&bytes)!=marker{
        return Err(CommitError::Corrupt);
    }
    let (generation,allocator)=image::decode_with_capacity(&bytes,start,blocks,capacity)?;
    if generation!=pin.generation{return Err(CommitError::Corrupt);}
    Ok(Recovered{generation,slot,allocator})
}

/// Sole authenticated I/O session. Never export the underlying legacy
/// session, raw device or mutable active map. Caller must hold the
/// exclusive lease over device, NV authority and all consumers.
pub struct AuthenticatedSession<D:DataIo,A:MapAuthority>{
    session:DataSession<D>,
    authority:A,
    pin:MapPin,
    fenced:bool,
}
impl<D:DataIo,A:MapAuthority> AuthenticatedSession<D,A>{
    pub fn open(mut io:D,mut authority:A,binding:[u8;32],start:u64,blocks:u64)
        ->Result<Self,CommitError>{
        let pin=authority.current()?;
        if pin.binding!=binding{return Err(CommitError::Corrupt);}
        let active=read_pinned(&mut io,&authority,pin,start,blocks)?;
        if authority.current()?!=pin{return Err(CommitError::Conflict);}
        // We intentionally do not advertise immediately reusable space:
        // the other slot may still name retired blocks. DataSession::apply
        // clears its marker durably before any new physical write.
        let session=DataSession{io,active,quarantined:0,poisoned:false};
        Ok(Self{session,authority,pin,fenced:false})
    }
    fn check(&self)->Result<(),CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}
        self.session.check()
    }
    #[cfg(test)]
    pub(super) fn into_parts(self)->(D,A){(self.session.io,self.authority)}
    pub fn pin(&self)->Result<MapPin,CommitError>{self.check()?;Ok(self.pin)}
    pub fn snapshot(&self)->Result<crate::Snapshot,CommitError>{
        self.check()?;self.session.snapshot()
    }
    pub fn read(&mut self,id:VolumeId,logical:u64,out:&mut DataBlock)->Result<(),CommitError>{
        out.fill(0);self.check()?;self.session.read(id,logical,out)
    }
    /// Publish data and the candidate map durably, authenticate the
    /// readback, then commit the exact mapping to the independent NV
    /// authority. The old map and its data survive until CAS resolves.
    /// No fallible publication error allows this session to continue.
    pub fn apply(&mut self,expected:MapPin,candidate:Allocator,writes:&[NewBlock<'_>])
        ->Result<MapPin,CommitError>{
        self.check()?;
        if expected!=self.pin{return Err(CommitError::StaleGeneration);}
        let old=&self.session.active.allocator;
        validate_transition(old,&candidate)?;
        let generation=expected.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
        let slot=1-self.session.active.slot;
        let next=make_pin(&self.authority,expected.binding,generation,slot,&candidate,
            self.session.io.payload_capacity())?;
        let (start,blocks)=(old.start,old.total);
        self.fenced=true;
        if self.authority.current()?!=expected{return Err(CommitError::Conflict);}
        let actual=self.session.apply(expected.generation,candidate,writes)?;
        if actual!=generation{return Err(CommitError::Conflict);}
        read_pinned(&mut self.session.io,&self.authority,next,start,blocks)?;
        self.authority.compare_exchange(expected,next)?;
        if self.authority.current()?!=next{return Err(CommitError::Conflict);}
        read_pinned(&mut self.session.io,&self.authority,next,start,blocks)?;
        self.pin=next;
        self.fenced=false;
        Ok(next)
    }
}
