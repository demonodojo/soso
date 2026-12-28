//! Data-bearing incremental pool session. Metadata and data handles
//! must come from independently authenticated, disjoint physical regions
//! under one exclusive device lease. The data handle is local-coordinate,
//! exactly the size of the allocator's physical data range. No external
//! readers or legacy map writers may coexist with this session.
//!
//! Historical log records reconstruct metadata only; they do not pin
//! historical data. Only the exact NV-selected generation may be read.
//! No classified encrypted/registry mutation yet: their dedicated
//! protocols require porting to this backend before enabling them.
use super::*;
pub mod rotation;

pub struct DataLog<L:BlockDevice,D:BlockDevice,A:MapAuthority>{
    log:Log<L,A>,
    data:D,
}
impl<L:BlockDevice,D:BlockDevice,A:MapAuthority> DataLog<L,D,A>{
    pub fn open(log:L,data:D,authority:A,binding:[u8;32],start:u64,blocks:u64,map_capacity:usize)
        ->Result<Self,CommitError>{
        if data.block_count()!=blocks{return Err(CommitError::Geometry);}
        let log=Log::open(log,authority,binding,start,blocks,map_capacity)?;
        Ok(Self{log,data})
    }
    pub fn pin(&self)->Result<MapPin,CommitError>{self.log.pin()}
    pub fn snapshot(&self)->Result<crate::Snapshot,CommitError>{self.log.snapshot()}
    pub fn used_log_blocks(&self)->Result<u64,CommitError>{self.log.used_blocks()}
    /// Shadow compaction of metadata only, retaining the exact same
    /// exclusive data device. No mapped block is copied or reclaimed.
    pub fn compact_into<T:BlockDevice>(self,target:T)->Result<(DataLog<T,D,A>,L),CommitError>{
        self.check()?;
        let Self{log,data}=self;
        let (log,previous)=log.compact_into(target)?;
        Ok((DataLog{log,data},previous))
    }
    fn check(&self)->Result<(),CommitError>{
        self.log.pin()?;
        if self.data.block_count()!=self.log.active.total{return Err(CommitError::Geometry);}
        Ok(())
    }
    pub fn read(&mut self,id:VolumeId,logical:u64,out:&mut DataBlock)->Result<(),CommitError>{
        out.fill(0);self.check()?;
        let old=&self.log.active;
        let v=old.volumes.get(&id).ok_or(CommitError::Allocation(crate::Error::UnknownVolume))?;
        if v.registry.is_some() || v.encrypted.is_some(){return Err(CommitError::InvalidDataWrite);}
        self.read_inner(id,logical,out)
    }
    // Private classified readers validate their locator before reaching
    // this method. Do not expose it through the ordinary volume API.
    fn read_inner(&mut self,id:VolumeId,logical:u64,out:&mut DataBlock)->Result<(),CommitError>{
        out.fill(0);self.check()?;
        let old=&self.log.active;
        let physical=old.translate(id,logical).map_err(CommitError::Allocation)?;
        if let Some(p)=physical{
            if let Err(e)=read_fresh(&mut self.data,p-old.start,out){
                self.log.fenced=true;return Err(e);
            }
        }
        Ok(())
    }
    pub fn publish(&mut self,expected:MapPin,candidate:Allocator,writes:&[NewBlock<'_>])
        ->Result<MapPin,CommitError>{
        self.check()?;
        if self.log.pin()?!=expected{return Err(CommitError::StaleGeneration);}
        let old=&self.log.active;
        // Preserve classified allocations exactly; ordinary callers
        // cannot create a classification or bypass its own authority.
        for (&id,v) in &old.volumes{
            if v.registry.is_some() || v.encrypted.is_some(){
                let n=candidate.volumes.get(&id).ok_or(CommitError::RetainedExtent)?;
                if n.registry!=v.registry || n.encrypted!=v.encrypted || n.policy!=v.policy ||
                    n.capacity!=v.capacity || n.extents!=v.extents{return Err(CommitError::RetainedExtent);}
            }
        }
        for (&id,v) in &candidate.volumes{
            if (v.registry.is_some() && old.volumes.get(&id).and_then(|v|v.registry)!=v.registry) ||
                (v.encrypted.is_some() && old.volumes.get(&id).and_then(|v|v.encrypted)!=v.encrypted){
                return Err(CommitError::InvalidDataWrite);
            }
        }
        self.publish_inner(expected,candidate,writes)
    }
    fn publish_inner(&mut self,expected:MapPin,candidate:Allocator,writes:&[NewBlock<'_>])
        ->Result<MapPin,CommitError>{
        self.check()?;
        if self.log.pin()?!=expected{return Err(CommitError::StaleGeneration);}
        let old=&self.log.active;
        validate_transition(old,&candidate)?;
        let (next,bytes)=super::super::encode(&self.log.authority,expected,old,&candidate,
            self.log.map_capacity,available(self.log.end,self.log.blocks)?)?;
        let mut write_map=BTreeMap::new();
        for w in writes{
            let p=is_new_block(old,&candidate,w.volume,w.logical)?;
            if write_map.insert(p,w.data).is_some(){return Err(CommitError::InvalidDataWrite);}
        }
        // All validation, including log capacity, precedes any data I/O.
        // Old selected extents cannot be overwritten by validate_transition.
        // All newly mapped but unspecified data blocks are zeroed.
        let start=old.start;
        self.log.fenced=true;
        if self.log.authority.current()?!=expected{return Err(CommitError::Conflict);}
        let zero=[0;DATA_BLOCK_BYTES];
        for (&id,v) in &candidate.volumes{
            for &e in v.extents.values(){
                if unchanged(old,id,e){continue;}
                for p in e.physical..e.physical+e.blocks{
                    let n=p-start;
                    self.data.invalidate_block(n);
                    self.data.write_block(n,write_map.get(&p).copied().unwrap_or(&zero)).map_err(|_|CommitError::Io)?;
                    self.data.invalidate_block(n);
                }
            }
        }
        self.data.flush().map_err(|_|CommitError::Io)?;
        let mut check=[0;DATA_BLOCK_BYTES];
        for (&id,v) in &candidate.volumes{
            for &e in v.extents.values(){
                if unchanged(old,id,e){continue;}
                for p in e.physical..e.physical+e.blocks{
                    read_fresh(&mut self.data,p-start,&mut check)?;
                    if &check!=write_map.get(&p).copied().unwrap_or(&zero){return Err(CommitError::Corrupt);}
                }
            }
        }
        // Publish the delta only after the new data is durable. A failed
        // or ambiguous NV CAS fences the entire session. Reopen after
        // reset/drain using the exact authenticated map, never the tail.
        self.log.append_prepared(expected,next,candidate,&bytes)
    }
    #[cfg(test)]
    pub(crate) fn into_parts(self)->(L,D,A){(self.log.dev,self.data,self.log.authority)}
}
