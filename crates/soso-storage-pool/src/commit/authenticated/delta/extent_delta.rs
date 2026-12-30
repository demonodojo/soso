//! SOSPDEL2: exact extent edits for the authenticated dynamic backend.
//! Legacy SOSPDEL1 remains readable. No change to MapPin digest: every
//! successor still authenticates the complete canonical SOSPIMG1 image.
//! Plans are private and non-authoritative; finish validates the transition.
use super::*;
use crate::{Extent,Policy,RegistryTag,EncryptedTag};

pub(in crate::commit::authenticated) const MAGIC:&[u8;8]=b"SOSPDEL2";
const PREFIX:usize=8+2*PIN_BYTES;
const REMOVE:u64=0;
const UPSERT:u64=1;

fn push(out:&mut Vec<u8>,bytes:&[u8])->Result<(),CommitError>{
    out.try_reserve(bytes.len()).map_err(|_|ImageError::TooLarge)?;
    out.extend_from_slice(bytes);Ok(())
}
fn put(out:&mut Vec<u8>,n:u64)->Result<(),CommitError>{push(out,&n.to_le_bytes())}
fn count(n:usize)->Result<u64,CommitError>{u64::try_from(n).map_err(|_|ImageError::TooLarge.into())}

pub(in crate::commit::authenticated) struct Patch{body:Vec<u8>}
impl Patch{
    pub(in crate::commit::authenticated) fn record_len(&self)->Result<usize,CommitError>{
        PREFIX.checked_add(self.body.len()).ok_or(ImageError::TooLarge.into())
    }
    pub(in crate::commit::authenticated) fn finish(self,authority:&impl MapAuthority,
        old:MapPin,base:&Allocator,next:&Allocator,map_capacity:usize,record_capacity:usize)
        ->Result<(MapPin,Vec<u8>),CommitError>{
        old.encode()?;validate_transition(base,next)?;
        let generation=old.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
        let len=self.record_len()?;
        if len>record_capacity{return Err(ImageError::TooLarge.into());}
        let pin=make_pin(authority,old.binding,generation,1-usize::from(old.slot),next,map_capacity)?;
        let mut bytes=Vec::new();
        bytes.try_reserve_exact(len).map_err(|_|ImageError::TooLarge)?;
        bytes.extend_from_slice(MAGIC);bytes.extend_from_slice(&old.encode()?);
        bytes.extend_from_slice(&pin.encode()?);bytes.extend_from_slice(&self.body);
        Ok((pin,bytes))
    }
}
fn upsert(out:&mut Vec<u8>,id:u64,old:Option<&Volume>,v:&Volume)->Result<(),CommitError>{
    if v.encrypted.is_some_and(|t|t.role!=crate::EncryptedRole::Unclassified){
        return Err(ImageError::Unsupported.into());
    }
    put(out,id)?;put(out,UPSERT)?;put(out,v.capacity)?;
    put(out,v.policy.limit)?;put(out,v.policy.guarantee)?;
    let (kind,owner,birth,floor)=if let Some(t)=v.registry{(1,t.owner,t.birth,0)}
        else if let Some(t)=v.encrypted{(2,t.owner,t.birth,t.floor)}else{(0,[0;32],0,0)};
    put(out,kind)?;push(out,&owner)?;put(out,birth)?;put(out,floor)?;
    // A replacement at the same logical key appears in both lists.
    // These are exact ordered keys, not ranges that can delete neighbours.
    let removed=old.map_or(0,|p|p.extents.values().filter(|e|v.extents.get(&e.logical)!=Some(*e)).count());
    let added=v.extents.values().filter(|e|old.and_then(|p|p.extents.get(&e.logical))!=Some(*e)).count();
    put(out,count(removed)?)?;put(out,count(added)?)?;
    if let Some(p)=old{
        for e in p.extents.values().filter(|e|v.extents.get(&e.logical)!=Some(*e)){put(out,e.logical)?;}
    }
    for e in v.extents.values().filter(|e|old.and_then(|p|p.extents.get(&e.logical))!=Some(*e)){
        put(out,e.logical)?;put(out,e.physical)?;put(out,e.blocks)?;
    }
    Ok(())
}
pub(in crate::commit::authenticated) fn plan(base:&Allocator,next:&Allocator)->Result<Patch,CommitError>{
    if base.start!=next.start || base.total!=next.total{return Err(CommitError::Geometry);}
    let mut body=Vec::new();put(&mut body,0)?;
    let mut n=0u64;
    let mut left=base.volumes.iter().peekable();let mut right=next.volumes.iter().peekable();
    loop{
        match (left.peek(),right.peek()){
            (Some((a,_)),Some((b,_))) if a==b=>{
                let (&id,old)=left.next().unwrap();let (_,v)=right.next().unwrap();
                if same_volume(old,v){continue;}
                upsert(&mut body,id,Some(old),v)?;
            },
            (Some((a,_)),Some((b,_))) if a<b=>{
                let (&id,_)=left.next().unwrap();put(&mut body,id)?;put(&mut body,REMOVE)?;
            },
            (Some(_),None)=>{
                let (&id,_)=left.next().unwrap();put(&mut body,id)?;put(&mut body,REMOVE)?;
            },
            (_,Some(_))=>{
                let (&id,v)=right.next().unwrap();upsert(&mut body,id,None,v)?;
            },
            (None,None)=>break,
        }
        n=n.checked_add(1).ok_or(ImageError::TooLarge)?;
    }
    body[..8].copy_from_slice(&n.to_le_bytes());
    Ok(Patch{body})
}

struct Reader<'a>{bytes:&'a [u8]}
impl<'a> Reader<'a>{
    fn take(&mut self,n:usize)->Result<&'a [u8],CommitError>{
        if n>self.bytes.len(){return Err(CommitError::Corrupt);}
        let (a,b)=self.bytes.split_at(n);self.bytes=b;Ok(a)
    }
    fn u64(&mut self)->Result<u64,CommitError>{Ok(read_u64(self.take(8)?))}
    fn array<const N:usize>(&mut self)->Result<[u8;N],CommitError>{Ok(self.take(N)?.try_into().unwrap())}
    fn list(&mut self,n:u64,width:usize)->Result<&'a [u8],CommitError>{
        let n=usize::try_from(n).map_err(|_|CommitError::Corrupt)?;
        self.take(n.checked_mul(width).ok_or(CommitError::Corrupt)?)
    }
}
fn changed(r:&mut Reader<'_>,id:u64,old:Option<&Volume>)->Result<VolumeSnapshot,CommitError>{
    let capacity=r.u64()?;let policy=Policy{limit:r.u64()?,guarantee:r.u64()?};
    let kind=r.u64()?;let owner=r.array::<32>()?;let birth=r.u64()?;let floor=r.u64()?;
    let (registry,encrypted)=match kind{
        0 if owner==[0;32] && birth==0 && floor==0=>(None,None),
        1 if owner!=[0;32] && birth!=0 && floor==0=>(Some(RegistryTag{owner,birth}),None),
        2 if owner!=[0;32] && birth!=0=>(None,Some(EncryptedTag{owner,birth,floor,role:crate::EncryptedRole::Unclassified})),
        _=>return Err(CommitError::Corrupt)
    };
    let nr=r.u64()?;let na=r.u64()?;
    let removed=r.list(nr,8)?;let added=r.list(na,24)?;
    let mut last=None;
    for raw in removed.chunks_exact(8){
        let key=read_u64(raw);
        if last.is_some_and(|p|key<=p) || old.and_then(|v|v.extents.get(&key)).is_none(){
            return Err(CommitError::Corrupt);
        }
        last=Some(key);
    }
    let mut last=None;
    for raw in added.chunks_exact(24){
        let key=read_u64(&raw[..8]);
        if last.is_some_and(|p|key<=p){return Err(CommitError::Corrupt);}
        last=Some(key);
    }
    let old_len=old.map_or(0,|v|v.extents.len());
    let len=old_len.checked_sub(removed.len()/8).and_then(|n|n.checked_add(added.len()/24))
        .ok_or(CommitError::Corrupt)?;
    let mut extents=Vec::new();extents.try_reserve_exact(len).map_err(|_|ImageError::TooLarge)?;
    let mut deletes=removed.chunks_exact(8).map(read_u64).peekable();
    let mut prior=old.into_iter().flat_map(|v|v.extents.values().copied()).filter(|e|{
        if deletes.peek()==Some(&e.logical){deletes.next();false}else{true}
    }).peekable();
    let mut inserts=added.chunks_exact(24).map(|raw|Extent{logical:read_u64(&raw[..8]),
        physical:read_u64(&raw[8..16]),blocks:read_u64(&raw[16..])}).peekable();
    loop{
        let e=match (prior.peek(),inserts.peek()){
            (Some(a),Some(b)) if a.logical==b.logical=>return Err(CommitError::Corrupt),
            (Some(a),Some(b)) if a.logical<b.logical=>prior.next(),
            (_,Some(_))=>inserts.next(),
            (Some(_),None)=>prior.next(),
            (None,None)=>break,
        }.ok_or(CommitError::Corrupt)?;
        if e.blocks==0 || e.logical.checked_add(e.blocks).is_none_or(|end|end>capacity) ||
            extents.last().is_some_and(|p:&Extent|p.logical+p.blocks>e.logical){
            return Err(CommitError::Corrupt);
        }
        extents.push(e);
    }
    if extents.len()!=len{return Err(CommitError::Corrupt);}
    Ok(VolumeSnapshot{id,capacity,policy,extents,registry,encrypted})
}
pub(super) fn replay(authority:&impl MapAuthority,base_pin:MapPin,base:&Allocator,expected:MapPin,
    bytes:&[u8],map_capacity:usize,record_capacity:usize)->Result<Allocator,CommitError>{
    if bytes.len()<PREFIX+8 || bytes.len()>record_capacity || !bytes.starts_with(MAGIC){
        return Err(CommitError::Corrupt);
    }
    let old=MapPin::decode(&bytes[8..8+PIN_BYTES])?;
    let next=MapPin::decode(&bytes[8+PIN_BYTES..PREFIX])?;
    if old!=base_pin || next!=expected || old.binding!=next.binding ||
        old.generation.checked_add(1)!=Some(next.generation) || old.slot==next.slot{
        return Err(CommitError::Conflict);
    }
    let mut r=Reader{bytes:&bytes[PREFIX..]};
    let n=r.u64()?;
    if n>r.bytes.len() as u64/16{return Err(CommitError::Corrupt);}
    let mut snapshot=Snapshot{start:base.start,blocks:base.total,volumes:Vec::new()};
    let mut prior=base.volumes.iter().peekable();
    let mut last=0;
    for _ in 0..n{
        let id=r.u64()?;let op=r.u64()?;
        if id<=last{return Err(CommitError::Corrupt);}last=id;
        while prior.peek().is_some_and(|entry|*entry.0<id){
            let (&key,v)=prior.next().unwrap();
            snapshot.volumes.try_reserve(1).map_err(|_|ImageError::TooLarge)?;
            snapshot.volumes.push(snapshot_volume(key,v)?);
        }
        let existing=if prior.peek().is_some_and(|entry|*entry.0==id){prior.next().map(|(_,v)|v)}else{None};
        match op{
            REMOVE if existing.is_some()=>{},
            UPSERT=>{
                snapshot.volumes.try_reserve(1).map_err(|_|ImageError::TooLarge)?;
                snapshot.volumes.push(changed(&mut r,id,existing)?);
            },
            _=>return Err(CommitError::Corrupt)
        }
    }
    if !r.bytes.is_empty(){return Err(CommitError::Corrupt);}
    for (&id,v) in prior{
        snapshot.volumes.try_reserve(1).map_err(|_|ImageError::TooLarge)?;
        snapshot.volumes.push(snapshot_volume(id,v)?);
    }
    let candidate=Allocator::restore(base.start,base.total,&snapshot).map_err(CommitError::Allocation)?;
    validate_transition(base,&candidate)?;
    // Canonical edit lists: reject no-ops, redundant remove/reinsert,
    // extra volume edits and noncanonical tag fields.
    if plan(base,&candidate)?.body.as_slice()!=&bytes[PREFIX..] ||
        make_pin(authority,next.binding,next.generation,usize::from(next.slot),&candidate,map_capacity)?!=expected{
        return Err(CommitError::Corrupt);
    }
    Ok(candidate)
}


#[cfg(test)]
mod tests{
    use super::*;
    // Deterministic test oracle only; real authority supplies SHA-256.
    struct Hash;
    impl MapAuthority for Hash{
        fn current(&mut self)->Result<MapPin,CommitError>{Err(CommitError::Conflict)}
        fn compare_exchange(&mut self,_:MapPin,_:MapPin)->Result<(),CommitError>{Err(CommitError::Conflict)}
        fn sha256(&self,bytes:&[u8])->[u8;32]{
            let mut out=[0u8;32];
            for (i,b) in bytes.iter().enumerate(){out[i%32]=out[i%32].wrapping_mul(31u8).wrapping_add(*b);}
            out[0]^=1;out
        }
    }

    #[test]
    fn sparse_edit_does_not_copy_unchanged_extents_and_replays_both_versions(){
        let mut a=Allocator::new(0,2048).unwrap();
        a.create_volume(1,4096).unwrap();
        for n in 0..1000{a.allocate(1,n*3,1,1).unwrap();}
        a.create_volume(2,1).unwrap();
        a.create_volume(3,10).unwrap();
        let old=make_pin(&Hash,[7;32],1,0,&a,usize::MAX).unwrap();
        let mut b=Allocator::restore(0,2048,&a.snapshot()).unwrap();
        // Allocate before release to avoid recycling still-selected blocks.
        b.allocate(1,3500,1,1).unwrap();
        b.release_range(1,3*550,1).unwrap();
        assert!(b.volumes.remove(&2).is_some()); // empty test volume
        b.set_policy(3,Policy{limit:9,guarantee:2}).unwrap();
        let (next,bytes)=plan(&a,&b).unwrap().finish(&Hash,old,&a,&b,usize::MAX,usize::MAX).unwrap();
        let (legacy_pin,legacy)=super::super::encode(&Hash,old,&a,&b,usize::MAX,usize::MAX).unwrap();
        assert_eq!(next,legacy_pin);
        assert!(bytes.len()<legacy.len()/10);
        for record in [&bytes,&legacy]{
            let out=super::super::replay(&Hash,old,&a,next,record,usize::MAX,usize::MAX).unwrap();
            assert_eq!(out.snapshot(),b.snapshot());
        }
        for n in 0..bytes.len(){
            assert!(super::super::replay_verified_base(&Hash,old,&a,next,&bytes[..n],usize::MAX,usize::MAX).is_err());
        }
        let mut extra=bytes.clone();extra.push(0);
        assert!(super::super::replay(&Hash,old,&a,next,&extra,usize::MAX,usize::MAX).is_err());
        let mut bad=bytes.clone();bad[PREFIX..PREFIX+8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(super::super::replay(&Hash,old,&a,next,&bad,usize::MAX,usize::MAX).is_err());
    }
}
