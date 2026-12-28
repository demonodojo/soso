//! Canonical incremental map record: store only changed volume records
//! and removed IDs. Both endpoint MapPins bind the full canonical map.
//! Replay requires an independently authenticated expected successor,
//! not merely a CRC or the record's embedded pin. This is the codec for
//! an eventual durable delta log; the current two-slot publisher still
//! writes complete snapshots. No log reclamation is implemented here.
use super::*;
pub mod log;

const MAGIC:&[u8;8]=b"SOSPDEL1";
const HEADER:usize=8+2*PIN_BYTES+16;

pub fn encode(authority:&impl MapAuthority,old:MapPin,base:&Allocator,next:&Allocator,
    map_capacity:usize,record_capacity:usize)->Result<(MapPin,Vec<u8>),CommitError>{
    if make_pin(authority,old.binding,old.generation,usize::from(old.slot),base,map_capacity)?!=old{
        return Err(CommitError::Conflict);
    }
    validate_transition(base,next)?;
    let generation=old.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
    let pin=make_pin(authority,old.binding,generation,1-usize::from(old.slot),next,map_capacity)?;
    let previous=base.snapshot();let mut changed=next.snapshot();
    let mut removed=Vec::new();
    removed.try_reserve(previous.volumes.len()).map_err(|_|CommitError::Image(ImageError::TooLarge))?;
    for v in &previous.volumes{
        if !next.volumes.contains_key(&v.id){removed.push(v.id);}
    }
    changed.volumes.retain(|v|previous.volumes.binary_search_by_key(&v.id,|p|p.id)
        .ok().is_none_or(|i|previous.volumes[i]!=*v));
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
    if bytes.len()<HEADER || bytes.len()>record_capacity || &bytes[..8]!=MAGIC{
        return Err(CommitError::Corrupt);
    }
    let old=MapPin::decode(&bytes[8..8+PIN_BYTES])?;
    let next=MapPin::decode(&bytes[8+PIN_BYTES..8+2*PIN_BYTES])?;
    if old!=base_pin || next!=expected || old.binding!=next.binding ||
        old.generation.checked_add(1)!=Some(next.generation) ||
        make_pin(authority,old.binding,old.generation,usize::from(old.slot),base,map_capacity)?!=old{
        return Err(CommitError::Conflict);
    }
    let count=usize::try_from(read_u64(&bytes[HEADER-16..HEADER-8])).map_err(|_|CommitError::Corrupt)?;
    let len=usize::try_from(read_u64(&bytes[HEADER-8..HEADER])).map_err(|_|CommitError::Corrupt)?;
    let end=HEADER.checked_add(count.checked_mul(8).ok_or(CommitError::Corrupt)?).ok_or(CommitError::Corrupt)?;
    if end.checked_add(len)!=Some(bytes.len()){return Err(CommitError::Corrupt);}
    let (generation,subset)=image::decode_with_capacity(&bytes[end..],base.start,base.total,map_capacity)?;
    if generation!=next.generation{return Err(CommitError::Corrupt);}
    let mut snapshot=base.snapshot();
    let mut previous=0;
    for raw in bytes[HEADER..end].chunks_exact(8){
        let id=read_u64(raw);
        if id<=previous || subset.volumes.contains_key(&id){return Err(CommitError::Corrupt);}
        previous=id;
        let i=snapshot.volumes.binary_search_by_key(&id,|v|v.id).map_err(|_|CommitError::Corrupt)?;
        snapshot.volumes.remove(i);
    }
    for v in subset.snapshot().volumes{
        match snapshot.volumes.binary_search_by_key(&v.id,|p|p.id){
            Ok(i)=>{if snapshot.volumes[i]==v{return Err(CommitError::Corrupt);}snapshot.volumes[i]=v;},
            Err(i)=>{snapshot.volumes.try_reserve(1).map_err(|_|ImageError::TooLarge)?;snapshot.volumes.insert(i,v);}
        }
    }
    let candidate=Allocator::restore(snapshot.start,snapshot.blocks,&snapshot).map_err(CommitError::Allocation)?;
    validate_transition(base,&candidate)?;
    if make_pin(authority,next.binding,next.generation,usize::from(next.slot),&candidate,map_capacity)?!=expected{
        return Err(CommitError::Corrupt);
    }
    Ok(candidate)
}
