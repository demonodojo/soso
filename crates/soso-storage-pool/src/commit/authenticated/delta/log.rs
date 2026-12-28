//! Experimental durable incremental metadata log on an exclusively
//! provisioned block region. A full base is followed by immutable deltas.
//! The independent MapPin selects the exact final map; never select a
//! record just because it has the highest generation on disk.
//!
//! The standalone Log publisher permits only metadata-only updates.
//! DataLog owns an additional exclusive bounded data device and adds
//! the CoW staging/flush protocol. Neither is the installed backend;
//! log compaction and kernel device/reader leases remain separate.
pub mod data;
use super::*;
use block_dev::{Block,BlockDevice,BLOCK_SIZE};
const RECORD_MAGIC:&[u8;8]=b"SOSPLOG1";
const BASE:u8=1;
const DELTA:u8=2;
const PIN_START:usize=24;
const PIN_END:usize=PIN_START+PIN_BYTES;
const DIGEST_END:usize=PIN_END+32;

fn read_fresh<D:BlockDevice>(dev:&mut D,n:u64,out:&mut Block)->Result<(),CommitError>{
    out.fill(0);dev.invalidate_block(n);
    if dev.read_block(n,out).is_err() || dev.last_read_cached(){
        out.fill(0);return Err(CommitError::Io);
    }
    Ok(())
}
fn header(authority:&impl MapAuthority,kind:u8,pin:MapPin,bytes:&[u8])->Result<Block,CommitError>{
    if !matches!(kind,BASE|DELTA) || bytes.is_empty(){return Err(CommitError::Corrupt);}
    let mut out=[0;BLOCK_SIZE];
    out[..8].copy_from_slice(RECORD_MAGIC);out[8]=kind;
    out[16..24].copy_from_slice(&u64::try_from(bytes.len()).map_err(|_|CommitError::Geometry)?.to_le_bytes());
    out[PIN_START..PIN_END].copy_from_slice(&pin.encode()?);
    out[PIN_END..DIGEST_END].copy_from_slice(&authority.sha256(bytes));
    Ok(out)
}
fn end_of(start:u64,len:usize,blocks:u64)->Result<u64,CommitError>{
    let payload=u64::try_from(len.div_ceil(BLOCK_SIZE)).map_err(|_|CommitError::Geometry)?;
    let end=start.checked_add(1).and_then(|n|n.checked_add(payload)).ok_or(CommitError::Geometry)?;
    if payload==0 || end>blocks{return Err(CommitError::Geometry);}Ok(end)
}
fn available(start:u64,blocks:u64)->Result<usize,CommitError>{
    let pages=blocks.checked_sub(start).and_then(|n|n.checked_sub(1)).ok_or(CommitError::Geometry)?;
    Ok(usize::try_from(pages).unwrap_or(usize::MAX/BLOCK_SIZE).saturating_mul(BLOCK_SIZE))
}
fn read_record<D:BlockDevice>(dev:&mut D,authority:&impl MapAuthority,start:u64,blocks:u64)
    ->Result<(u8,MapPin,Vec<u8>,u64),CommitError>{
    if dev.block_count()!=blocks || start>=blocks{return Err(CommitError::Geometry);}
    let mut h=[0;BLOCK_SIZE];read_fresh(dev,start,&mut h)?;
    if &h[..8]!=RECORD_MAGIC || !matches!(h[8],BASE|DELTA){return Err(CommitError::Corrupt);}
    let kind=h[8];
    let len=usize::try_from(read_u64(&h[16..24])).map_err(|_|CommitError::Geometry)?;
    let pin=MapPin::decode(&h[PIN_START..PIN_END])?;
    let end=end_of(start,len,blocks)?;
    let mut bytes=Vec::new();bytes.try_reserve_exact(len).map_err(|_|ImageError::TooLarge)?;
    let mut page=[0;BLOCK_SIZE];
    for n in start+1..end{
        read_fresh(dev,n,&mut page)?;
        let used=(len-bytes.len()).min(BLOCK_SIZE);
        bytes.extend_from_slice(&page[..used]);
        if page[used..].iter().any(|b|*b!=0){return Err(CommitError::Corrupt);}
    }
    if header(authority,kind,pin,&bytes)?!=h{return Err(CommitError::Corrupt);}
    Ok((kind,pin,bytes,end))
}
fn write_record<D:BlockDevice>(dev:&mut D,authority:&impl MapAuthority,start:u64,blocks:u64,
    kind:u8,pin:MapPin,bytes:&[u8])->Result<u64,CommitError>{
    if dev.block_count()!=blocks{return Err(CommitError::Geometry);}
    let end=end_of(start,bytes.len(),blocks)?;
    let h=header(authority,kind,pin,bytes)?;
    // An abandoned tail may contain a valid successor. Retire its
    // header before touching the payload; selected prefix is untouched.
    dev.write_block(start,&[0;BLOCK_SIZE]).map_err(|_|CommitError::Io)?;
    dev.flush().map_err(|_|CommitError::Io)?;
    for (i,chunk) in bytes.chunks(BLOCK_SIZE).enumerate(){
        let mut page=[0;BLOCK_SIZE];page[..chunk.len()].copy_from_slice(chunk);
        dev.write_block(start+1+i as u64,&page).map_err(|_|CommitError::Io)?;
    }
    dev.flush().map_err(|_|CommitError::Io)?;
    dev.write_block(start,&h).map_err(|_|CommitError::Io)?;
    dev.flush().map_err(|_|CommitError::Io)?;
    let (actual_kind,actual_pin,actual,actual_end)=read_record(dev,authority,start,blocks)?;
    if actual_kind!=kind || actual_pin!=pin || actual!=bytes || actual_end!=end{
        return Err(CommitError::Corrupt);
    }
    Ok(end)
}

/// Create a base in a NEW blank region from an already authenticated
/// snapshot. No NV advance; this is also the primitive needed for future
/// shadow-log compaction. It never resets an existing log.
pub fn seed<D:BlockDevice,A:MapAuthority>(dev:&mut D,authority:&mut A,allocator:&Allocator,
    map_capacity:usize)->Result<(),CommitError>{
    let pin=authority.current()?;
    if make_pin(authority,pin.binding,pin.generation,usize::from(pin.slot),allocator,map_capacity)?!=pin{
        return Err(CommitError::Conflict);
    }
    let bytes=image::encode_with_capacity(allocator,pin.generation,map_capacity)?;
    let blocks=dev.block_count();end_of(0,bytes.len(),blocks)?;
    let mut page=[0;BLOCK_SIZE];
    for n in 0..blocks{read_fresh(dev,n,&mut page)?;if page.iter().any(|b|*b!=0){return Err(CommitError::NotBlank);}}
    if authority.current()?!=pin{return Err(CommitError::Conflict);}
    write_record(dev,authority,0,blocks,BASE,pin,&bytes)?;
    Ok(())
}

pub struct Log<D:BlockDevice,A:MapAuthority>{
    dev:D,authority:A,active:Allocator,pin:MapPin,end:u64,blocks:u64,map_capacity:usize,fenced:bool,
}
impl<D:BlockDevice,A:MapAuthority> Log<D,A>{
    /// Scan only the prefix required by the independently selected pin.
    /// Any valid or torn uncommitted tail is ignored. Authenticating the
    /// final map requires every delta to reconstruct its exact endpoint.
    pub fn open(mut dev:D,mut authority:A,binding:[u8;32],start:u64,data_blocks:u64,map_capacity:usize)
        ->Result<Self,CommitError>{
        let selected=authority.current()?;
        if selected.binding!=binding{return Err(CommitError::Conflict);}
        let blocks=dev.block_count();
        let (kind,mut pin,bytes,mut end)=read_record(&mut dev,&authority,0,blocks)?;
        if kind!=BASE || pin.binding!=binding || pin.generation>selected.generation{
            return Err(CommitError::Corrupt);
        }
        let (generation,mut active)=image::decode_with_capacity(&bytes,start,data_blocks,map_capacity)?;
        if generation!=pin.generation ||
            make_pin(&authority,pin.binding,pin.generation,usize::from(pin.slot),&active,map_capacity)?!=pin{
            return Err(CommitError::Corrupt);
        }
        while pin.generation<selected.generation{
            let record_capacity=available(end,blocks)?;
            let (kind,next,bytes,next_end)=read_record(&mut dev,&authority,end,blocks)?;
            if kind!=DELTA || next.generation>selected.generation{return Err(CommitError::Corrupt);}
            active=super::replay(&authority,pin,&active,next,&bytes,map_capacity,record_capacity)?;
            pin=next;end=next_end;
        }
        if pin!=selected || authority.current()?!=selected{return Err(CommitError::Conflict);}
        Ok(Self{dev,authority,active,pin,end,blocks,map_capacity,fenced:false})
    }
    pub fn pin(&self)->Result<MapPin,CommitError>{
        if self.fenced{return Err(CommitError::Poisoned);}Ok(self.pin)
    }
    pub fn snapshot(&self)->Result<crate::Snapshot,CommitError>{self.pin()?;Ok(self.active.snapshot())}
    pub fn used_blocks(&self)->Result<u64,CommitError>{self.pin()?;Ok(self.end)}
    /// Compact onto a separately provisioned, blank, disjoint region.
    /// Both regions must be covered by the same exclusive maintenance
    /// lease. The old region is never written here. Both logs represent
    /// the identical independently pinned map, so no NV advance occurs.
    /// The caller must durably admit the new region before reclaiming
    /// the old one; this primitive alone is not a location selector.
    /// Consumes the session: an ambiguous failure requires reopening.
    pub fn compact_into<T:BlockDevice>(self,mut target:T)->Result<(Log<T,A>,D),CommitError>{
        let expected=self.pin()?;
        let Self{dev,mut authority,active,map_capacity,..}=self;
        let (start,blocks)=(active.start,active.total);
        if authority.current()?!=expected{return Err(CommitError::Conflict);}
        seed(&mut target,&mut authority,&active,map_capacity)?;
        let replacement=Log::open(target,authority,expected.binding,start,blocks,map_capacity)?;
        if replacement.pin()!=Ok(expected) || replacement.active.snapshot()!=active.snapshot(){
            return Err(CommitError::Corrupt);
        }
        Ok((replacement,dev))
    }
    /// Append the changed volume records only. The physical log space
    /// is the limit; the base is never overwritten. Until compaction is
    /// integrated the caller must provision a fresh log explicitly.
    pub fn publish(&mut self,expected:MapPin,candidate:Allocator)->Result<MapPin,CommitError>{
        if self.pin()?!=expected{return Err(CommitError::StaleGeneration);}
        // This stand-alone publisher has no data staging protocol.
        // Do not allow mapped data to be introduced, moved or released;
        // classified allocations are also immutable here. Only changes
        // to ordinary empty volumes/policies are legal until integration.
        for (&id,old) in &self.active.volumes{
            if let Some(new)=candidate.volumes.get(&id){
                if old.extents!=new.extents || old.registry!=new.registry || old.encrypted!=new.encrypted ||
                    ((old.registry.is_some() || old.encrypted.is_some()) &&
                        (old.policy!=new.policy || old.capacity!=new.capacity)){
                    return Err(CommitError::RetainedExtent);
                }
            }else if old.used!=0 || old.registry.is_some() || old.encrypted.is_some(){
                return Err(CommitError::RetainedExtent);
            }
        }
        for (&id,new) in &candidate.volumes{
            if !self.active.volumes.contains_key(&id) &&
                (new.used!=0 || new.registry.is_some() || new.encrypted.is_some()){
                return Err(CommitError::InvalidDataWrite);
            }
        }
        let (next,bytes)=super::encode(&self.authority,expected,&self.active,&candidate,
            self.map_capacity,available(self.end,self.blocks)?)?;
        self.fenced=true;
        if self.authority.current()?!=expected{return Err(CommitError::Conflict);}
        self.append_prepared(expected,next,candidate,&bytes)
    }

    // Only called after all data has been durably staged (if applicable),
    // while the same exclusive session is fenced.
    fn append_prepared(&mut self,expected:MapPin,next:MapPin,candidate:Allocator,bytes:&[u8])
        ->Result<MapPin,CommitError>{
        if !self.fenced || self.pin!=expected{return Err(CommitError::Conflict);}
        if self.authority.current()?!=expected{return Err(CommitError::Conflict);}
        let end=write_record(&mut self.dev,&self.authority,self.end,self.blocks,DELTA,next,bytes)?;
        self.authority.compare_exchange(expected,next)?;
        if self.authority.current()?!=next{return Err(CommitError::Conflict);}
        let (kind,pin,actual,confirmed_end)=read_record(&mut self.dev,&self.authority,self.end,self.blocks)?;
        if kind!=DELTA || pin!=next || actual!=bytes || confirmed_end!=end{return Err(CommitError::Corrupt);}
        self.active=candidate;self.pin=next;self.end=end;self.fenced=false;
        Ok(next)
    }
    #[cfg(test)]
    pub(crate) fn into_parts(self)->(D,A){(self.dev,self.authority)}
}
