//! Canonical incremental map record: store only changed volume records
//! and removed IDs. Both endpoint MapPins bind the full canonical map.
//! Replay requires an independently authenticated expected successor,
//! not merely a CRC or the record's embedded pin. This is the codec for
//! an eventual durable delta log; the current two-slot publisher still
//! writes complete snapshots. No log reclamation is implemented here.
use super::*;
use crate::{Volume,VolumeSnapshot,Snapshot};
pub mod log;
pub(super) mod extent_delta;

const MAGIC:&[u8;8]=b"SOSPDEL1";
const HEADER:usize=8+2*PIN_BYTES+16;

// Compare authoritative records directly. In particular, do not clone
// extents for every unchanged volume just to decide whether it changed.
fn same_volume(a:&Volume,b:&Volume)->bool{
    a.capacity==b.capacity && a.policy==b.policy &&
        a.registry==b.registry && a.encrypted==b.encrypted && a.extents==b.extents
}
fn snapshot_volume(id:VolumeId,v:&Volume)->Result<VolumeSnapshot,CommitError>{
    let mut extents=Vec::new();
    extents.try_reserve_exact(v.extents.len()).map_err(|_|ImageError::TooLarge)?;
    extents.extend(v.extents.values().copied());
    Ok(VolumeSnapshot{id,capacity:v.capacity,policy:v.policy,extents,
        registry:v.registry,encrypted:v.encrypted})
}
fn changes(base:&Allocator,next:&Allocator)->Result<(Vec<VolumeId>,Snapshot),CommitError>{
    let mut removed=Vec::new();
    let mut changed=Snapshot{start:next.start,blocks:next.total,volumes:Vec::new()};
    // Linear ordered merge over the two indexes. Allocate only for the
    // removed IDs and the changed volumes, never for unchanged extents.
    let mut left=base.volumes.iter().peekable();
    let mut right=next.volumes.iter().peekable();
    loop{
        match (left.peek(),right.peek()){
            (Some((a,_)),Some((b,_))) if a==b=>{
                let (&id,old)=left.next().unwrap();
                let (_,new)=right.next().unwrap();
                if !same_volume(old,new){
                    changed.volumes.try_reserve(1).map_err(|_|ImageError::TooLarge)?;
                    changed.volumes.push(snapshot_volume(id,new)?);
                }
            },
            (Some((a,_)),Some((b,_))) if a<b=>{
                let (&id,_)=left.next().unwrap();
                removed.try_reserve(1).map_err(|_|ImageError::TooLarge)?;removed.push(id);
            },
            (Some(_),None)=>{
                let (&id,_)=left.next().unwrap();
                removed.try_reserve(1).map_err(|_|ImageError::TooLarge)?;removed.push(id);
            },
            (_,Some(_))=>{
                let (&id,v)=right.next().unwrap();
                changed.volumes.try_reserve(1).map_err(|_|ImageError::TooLarge)?;
                changed.volumes.push(snapshot_volume(id,v)?);
            },
            (None,None)=>break,
        }
    }
    Ok((removed,changed))
}

pub fn encode(authority:&impl MapAuthority,old:MapPin,base:&Allocator,next:&Allocator,
    map_capacity:usize,record_capacity:usize)->Result<(MapPin,Vec<u8>),CommitError>{
    if make_pin(authority,old.binding,old.generation,usize::from(old.slot),base,map_capacity)?!=old{
        return Err(CommitError::Conflict);
    }
    encode_verified_base(authority,old,base,next,map_capacity,record_capacity)
}

// Private to the authenticated backends. The caller must own the
// exact verified base map under its exclusive authority lease.
pub(super) fn encode_verified_base(authority:&impl MapAuthority,old:MapPin,base:&Allocator,next:&Allocator,
    map_capacity:usize,record_capacity:usize)->Result<(MapPin,Vec<u8>),CommitError>{
    old.encode()?;
    validate_transition(base,next)?;
    let generation=old.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
    let pin=make_pin(authority,old.binding,generation,1-usize::from(old.slot),next,map_capacity)?;
    let (removed,changed)=changes(base,next)?;
    let subset=Allocator::restore(changed.start,changed.blocks,&changed).map_err(CommitError::Allocation)?;
    let payload=image::encode_with_capacity(&subset,generation,map_capacity)?;
    let len=HEADER.checked_add(removed.len().checked_mul(8).ok_or(ImageError::TooLarge)?)
        .and_then(|n|n.checked_add(payload.len())).ok_or(ImageError::TooLarge)?;
    if len>record_capacity{return Err(ImageError::TooLarge.into());}
    let mut bytes=Vec::new();
    bytes.try_reserve_exact(len).map_err(|_|ImageError::TooLarge)?;
    bytes.extend_from_slice(MAGIC);bytes.extend_from_slice(&old.encode()?);bytes.extend_from_slice(&pin.encode()?);
    bytes.extend_from_slice(&u64::try_from(removed.len()).map_err(|_|ImageError::TooLarge)?.to_le_bytes());
    bytes.extend_from_slice(&u64::try_from(payload.len()).map_err(|_|ImageError::TooLarge)?.to_le_bytes());
    for id in removed{bytes.extend_from_slice(&id.to_le_bytes());}
    bytes.extend_from_slice(&payload);
    Ok((pin,bytes))
}

pub fn replay(authority:&impl MapAuthority,base_pin:MapPin,base:&Allocator,expected:MapPin,
    bytes:&[u8],map_capacity:usize,record_capacity:usize)->Result<Allocator,CommitError>{
    if make_pin(authority,base_pin.binding,base_pin.generation,usize::from(base_pin.slot),base,map_capacity)?!=base_pin{
        return Err(CommitError::Conflict);
    }
    replay_verified_base(authority,base_pin,base,expected,bytes,map_capacity,record_capacity)
}

// Internal chain replay only. Every predecessor must have been
// authenticated by a base decode or the previous successful replay.
// Still authenticate the complete successor and validate ownership.
pub(super) fn replay_verified_base(authority:&impl MapAuthority,base_pin:MapPin,base:&Allocator,expected:MapPin,
    bytes:&[u8],map_capacity:usize,record_capacity:usize)->Result<Allocator,CommitError>{
    if bytes.starts_with(extent_delta::MAGIC){
        return extent_delta::replay(authority,base_pin,base,expected,bytes,map_capacity,record_capacity);
    }
    if bytes.len()<HEADER || bytes.len()>record_capacity || &bytes[..8]!=MAGIC{
        return Err(CommitError::Corrupt);
    }
    let old=MapPin::decode(&bytes[8..8+PIN_BYTES])?;
    let next=MapPin::decode(&bytes[8+PIN_BYTES..8+2*PIN_BYTES])?;
    if old!=base_pin || next!=expected || old.binding!=next.binding ||
        old.generation.checked_add(1)!=Some(next.generation){
        return Err(CommitError::Conflict);
    }
    let count=usize::try_from(read_u64(&bytes[HEADER-16..HEADER-8])).map_err(|_|CommitError::Corrupt)?;
    let len=usize::try_from(read_u64(&bytes[HEADER-8..HEADER])).map_err(|_|CommitError::Corrupt)?;
    let end=HEADER.checked_add(count.checked_mul(8).ok_or(CommitError::Corrupt)?).ok_or(CommitError::Corrupt)?;
    if end.checked_add(len)!=Some(bytes.len()){return Err(CommitError::Corrupt);}
    let (generation,subset)=image::decode_with_capacity(&bytes[end..],base.start,base.total,map_capacity)?;
    if generation!=next.generation{return Err(CommitError::Corrupt);}
    let mut previous=0;
    for raw in bytes[HEADER..end].chunks_exact(8){
        let id=read_u64(raw);
        if id<=previous || subset.volumes.contains_key(&id) || !base.volumes.contains_key(&id){
            return Err(CommitError::Corrupt);
        }
        previous=id;
    }
    // Merge sorted indexes and the sorted removal list, avoiding the
    // quadratic shifting cost of repeated Vec::remove/insert.
    let mut snapshot=Snapshot{start:base.start,blocks:base.total,volumes:Vec::new()};
    let mut removed=bytes[HEADER..end].chunks_exact(8).map(read_u64).peekable();
    let mut left=base.volumes.iter().peekable();
    let mut right=subset.volumes.iter().peekable();
    loop{
        let record=match (left.peek(),right.peek()){
            (Some((a,_)),Some((b,_))) if a==b=>{
                let (&id,old)=left.next().unwrap();
                let (_,new)=right.next().unwrap();
                if same_volume(old,new){return Err(CommitError::Corrupt);}
                Some((id,new))
            },
            (Some((a,_)),Some((b,_))) if a<b=>left.next().map(|(&id,v)|(id,v)),
            (Some(_),None)=>left.next().map(|(&id,v)|(id,v)),
            (_,Some(_))=>right.next().map(|(&id,v)|(id,v)),
            (None,None)=>break,
        };
        let (id,v)=record.ok_or(CommitError::Corrupt)?;
        if removed.peek()==Some(&id){removed.next();continue;}
        snapshot.volumes.try_reserve(1).map_err(|_|ImageError::TooLarge)?;
        snapshot.volumes.push(snapshot_volume(id,v)?);
    }
    if removed.next().is_some(){return Err(CommitError::Corrupt);}
    let candidate=Allocator::restore(snapshot.start,snapshot.blocks,&snapshot).map_err(CommitError::Allocation)?;
    validate_transition(base,&candidate)?;
    if make_pin(authority,next.binding,next.generation,usize::from(next.slot),&candidate,map_capacity)?!=expected{
        return Err(CommitError::Corrupt);
    }
    Ok(candidate)
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn delta_diff_only_copies_changed_volume_extents(){
        let mut a=Allocator::new(0,128).unwrap();
        for id in 1..=64{a.create_volume(id,128).unwrap();a.allocate(id,0,1,1).unwrap();}
        let mut b=Allocator::restore(0,128,&a.snapshot()).unwrap();
        b.release_range(2,0,1).unwrap();
        b.allocate(4,4,1,1).unwrap();
        b.create_volume(100,128).unwrap();
        let (removed,changed)=changes(&a,&b).unwrap();
        assert!(removed.is_empty());
        assert_eq!(changed.volumes.iter().map(|v|v.id).collect::<Vec<_>>(),vec![2,4,100]);
        assert_eq!(changed.volumes[0].extents.len(),0);
        assert_eq!(changed.volumes[1].extents.len(),2);
        // Unchanged volumes with extents are not copied into the subset.
        let (removed,changed)=changes(&b,&a).unwrap();
        assert_eq!(removed,vec![100]);
        assert_eq!(changed.volumes.iter().map(|v|v.id).collect::<Vec<_>>(),vec![2,4]);
    }
}
