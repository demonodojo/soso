//! Dedicated, independently provisioned arena for a capacity registry.
//! The NV checkpoint names the active physical region. The ordinary pool
//! map is not an authority for these blocks; no user volume may overlap
//! the arena. All I/O is serialized by a trusted administrator's lease.
//! After an ambiguous error, drain/reset the device and recover the NV
//! checkpoint before planning reuse. No secure erasure is implied.
use super::*;
use block_dev::BLOCK_SIZE;
use core::cell::RefCell;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct RegistryArena{pool:Pool,start:u64,blocks:u64,checkpoint_start:u64,binding:[u8;32],quota:Option<[u8;16]>}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct RegistryLocation{pool:Pool,arena:[u8;32],binding:[u8;32],start:u64,blocks:u64,quota:Option<[u8;16]>}
impl RegistryLocation{
    pub fn pool(self)->Pool{self.pool}
    pub fn quota_volume(self)->Option<[u8;16]>{self.quota}
    pub fn arena_binding(self)->[u8;32]{self.arena}
    pub fn binding(self)->[u8;32]{self.binding}
    pub fn start(self)->u64{self.start}
    pub fn blocks(self)->u64{self.blocks}
    fn end(self)->u64{self.start+self.blocks}
}

fn overlap(a:u64,b:u64,c:u64,d:u64)->bool{a<d && c<b}
impl RegistryArena{
    /// All coordinates come from trusted device setup, not a GPT or
    /// pool record accepted without authentication. checkpoint_start
    /// reserves two additional blocks on this same device; setup must
    /// exclude all other independently reserved regions as well.
    pub fn new(pool:Pool,start:u64,blocks:u64,checkpoint_start:u64)->Result<Self,Error>{
        let end=start.checked_add(blocks).ok_or(Error::InvalidContext)?;
        let checkpoint_end=checkpoint_start.checked_add(2).ok_or(Error::InvalidContext)?;
        let pool_end=pool.end()?;
        if blocks<2 || end>pool.device_blocks || checkpoint_end>pool.device_blocks ||
            overlap(start,end,pool.start,pool_end) ||
            overlap(start,end,checkpoint_start,checkpoint_end) ||
            overlap(pool.start,pool_end,checkpoint_start,checkpoint_end){
            return Err(Error::InvalidContext);
        }
        let mut bytes=[0u8;80];
        bytes[..32].copy_from_slice(&pool.identity);
        for (i,n) in [pool.device_blocks,pool.start,pool.blocks,start,blocks,checkpoint_start].into_iter().enumerate(){
            bytes[32+i*8..40+i*8].copy_from_slice(&n.to_le_bytes());
        }
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso capacity registry arena v1\0");h.update(bytes);
        Ok(Self{pool,start,blocks,checkpoint_start,binding:h.finalize().into(),quota:None})
    }
    /// Separate domain and volume identity for a quota arena. Trusted
    /// setup must reserve it disjointly from capacity and other arenas.
    pub fn new_quota(pool:Pool,start:u64,blocks:u64,checkpoint_start:u64,
        volume:[u8;16])->Result<Self,Error>{
        if volume==[0;16]{return Err(Error::InvalidContext);}
        let mut arena=Self::new(pool,start,blocks,checkpoint_start)?;
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso quota registry arena v1\0");h.update(arena.binding);h.update(volume);
        arena.binding=h.finalize().into();arena.quota=Some(volume);
        Ok(arena)
    }
    /// Independently provisioned source arena and its two NV slots
    /// must remain outside every destination metadata/data region.
    pub(crate) fn check_migration_regions(self,device_blocks:u64,ranges:&[(u64,u64)])->Result<(),Error>{
        if device_blocks!=self.pool.device_blocks{return Err(Error::InvalidContext);}
        let pool_end=self.pool.end()?;
        for &(start,blocks) in ranges{
            let end=start.checked_add(blocks).ok_or(Error::InvalidContext)?;
            if blocks==0 || end>device_blocks ||
                overlap(start,end,self.start,self.start+self.blocks) ||
                overlap(start,end,self.checkpoint_start,self.checkpoint_start+2) ||
                overlap(start,end,self.pool.start,pool_end){
                return Err(Error::InvalidContext);
            }
        }
        Ok(())
    }
    pub fn binding(self)->[u8;32]{self.binding}
    pub fn quota_volume(self)->Option<[u8;16]>{self.quota}
    pub(crate) fn region(self,start:u64,blocks:u64)->Result<RegistryLocation,Error>{
        if blocks<2 || blocks%2!=0 || start<self.start ||
            start.checked_add(blocks).ok_or(Error::InvalidContext)?>self.start+self.blocks{
            return Err(Error::InvalidContext);
        }
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso capacity registry physical region v1\0");
        h.update(self.binding);h.update(start.to_le_bytes());h.update(blocks.to_le_bytes());
        Ok(RegistryLocation{pool:self.pool,arena:self.binding,binding:h.finalize().into(),start,blocks,quota:self.quota})
    }
    fn check(self,loc:RegistryLocation)->Result<(),Error>{
        if self.region(loc.start,loc.blocks)?!=loc{return Err(Error::Authentication);}
        Ok(())
    }
    /// For explicit genesis or an authorized migration from inline;
    /// not an alternate recovery path for an existing located registry.
    pub fn initial_region(self,entries:usize)->Result<RegistryLocation,Error>{
        if self.quota.is_some(){return Err(Error::InvalidContext);}
        self.initial_blocks(registry_blocks_for_entries(entries)?)
    }
    pub(crate) fn initial_blocks(self,blocks:u64)->Result<RegistryLocation,Error>{
        self.region(self.start,blocks)
    }
    pub(crate) fn growth_target(self,source:RegistryLocation,required:u64)
        ->Result<RegistryLocation,Error>{
        self.check(source)?;
        if required<=source.blocks{return Err(Error::InvalidContext);}
        if required<=source.start-self.start{self.region(self.start,required)}
        else{self.region(source.end(),required)}
    }
    /// Locate the one current registry using authenticated NV state.
    /// No scans of disk or guesses based on pool generations.
    pub fn current<N:NvDigest,S:Slots>(self,journal:&mut nv_checkpoint::Journal<'_,N,S>)
        ->Result<(u64,RegistryLocation),Error>{
        if journal.domain()!=Domain::Capacity || self.quota.is_some(){return Err(Error::InvalidContext);}
        let checkpoint=journal.current()?;
        Ok((checkpoint.revision,external::located_region(self,&checkpoint)?))
    }
    /// First-fit growth from the dedicated arena, excluding the current
    /// authenticated region. Exactly the needed number of blocks; no
    /// arbitrary maximum or fixed reserve per registry. Fragmentation
    /// or insufficient simultaneous capacity returns an error.
    pub fn plan_growth<N:NvDigest,S:Slots>(self,journal:&mut nv_checkpoint::Journal<'_,N,S>,entries:usize)
        ->Result<(u64,RegistryLocation,RegistryLocation),Error>{
        let (revision,source)=self.current(journal)?;
        let required=registry_blocks_for_entries(entries)?;
        let target=self.growth_target(source,required)?;
        Ok((revision,source,target))
    }
}

/// Exclusive physical lease. Borrowing it for a single store or a pair
/// prevents other store handles from being created concurrently. Shared
/// interior mutability serializes the pair without aliased &mut D.
pub struct ArenaLease<'d,D>{arena:RegistryArena,device:RefCell<&'d mut D>}
impl<'d,D:BlockDevice> ArenaLease<'d,D>{
    pub fn new(arena:RegistryArena,device:&'d mut D)->Result<Self,Error>{
        if device.block_count()!=arena.pool.device_blocks{return Err(Error::InvalidContext);}
        Ok(Self{arena,device:RefCell::new(device)})
    }
    pub fn open(&mut self,location:RegistryLocation)->Result<ArenaStore<'_,'d,D>,Error>{
        self.arena.check(location)?;
        Ok(ArenaStore{device:&self.device,location,device_blocks:self.arena.pool.device_blocks})
    }
    pub fn relocation(&mut self,source:RegistryLocation,target:RegistryLocation)
        ->Result<(ArenaStore<'_,'d,D>,ArenaStore<'_,'d,D>),Error>{
        self.arena.check(source)?;self.arena.check(target)?;
        if overlap(source.start,source.end(),target.start,target.end()) || target.blocks<=source.blocks{
            return Err(Error::InvalidContext);
        }
        let device=&self.device;
        let device_blocks=self.arena.pool.device_blocks;
        Ok((ArenaStore{device,location:source,device_blocks},
            ArenaStore{device,location:target,device_blocks}))
    }
}

pub struct ArenaStore<'a,'d,D>{device:&'a RefCell<&'d mut D>,location:RegistryLocation,device_blocks:u64}
impl<D:BlockDevice> ArenaStore<'_,'_,D>{
    fn range(&self,slot:u8,len:usize)->Result<u64,Error>{
        if slot>1 || len==0 || len.div_ceil(BLOCK_SIZE) as u64>self.location.blocks/2{
            return Err(Error::InvalidContext);
        }
        Ok(self.location.start+u64::from(slot)*(self.location.blocks/2))
    }
}
impl<D:BlockDevice> RegistrySlots for ArenaStore<'_,'_,D>{
    fn binding(&self)->[u8;32]{self.location.binding}
    fn slot_blocks(&self)->u64{self.location.blocks/2}
    fn location(&self)->Option<RegistryLocation>{Some(self.location)}
    fn read(&mut self,slot:u8,len:usize)->Result<Vec<u8>,Error>{
        let start=self.range(slot,len)?;
        let mut dev=self.device.try_borrow_mut().map_err(|_|Error::Authentication)?;
        if dev.block_count()!=self.device_blocks{return Err(Error::Authentication);}
        let mut out=Vec::new();out.try_reserve_exact(len).map_err(|_|Error::InvalidContext)?;
        let mut block=[0;BLOCK_SIZE];
        for i in 0..self.slot_blocks(){
            dev.invalidate_block(start+i);
            dev.read_block(start+i,&mut block).map_err(|_|Error::Authentication)?;
            if dev.last_read_cached(){return Err(Error::Authentication);}
            let used=(len-out.len()).min(BLOCK_SIZE);
            out.extend_from_slice(&block[..used]);
            if block[used..].iter().any(|b|*b!=0){return Err(Error::Authentication);}
        }
        Ok(out)
    }
    fn write(&mut self,slot:u8,bytes:&[u8])->Result<(),Error>{
        let start=self.range(slot,bytes.len())?;
        let mut dev=self.device.try_borrow_mut().map_err(|_|Error::Authentication)?;
        if dev.block_count()!=self.device_blocks{return Err(Error::Authentication);}
        let mut offset=0usize;let mut block=[0;BLOCK_SIZE];
        for i in 0..self.slot_blocks(){
            block.fill(0);
            let used=(bytes.len()-offset).min(BLOCK_SIZE);
            block[..used].copy_from_slice(&bytes[offset..offset+used]);offset+=used;
            dev.write_block(start+i,&block).map_err(|_|Error::Authentication)?;
            dev.invalidate_block(start+i);
        }
        Ok(())
    }
    fn flush(&mut self)->Result<(),Error>{
        let mut dev=self.device.try_borrow_mut().map_err(|_|Error::Authentication)?;
        if dev.block_count()!=self.device_blocks{return Err(Error::Authentication);}
        dev.flush().map_err(|_|Error::Authentication)
    }
}
