//! External, provisioned two-slot registry for scalable reservations.
//! The NV checkpoint commits only a small descriptor, not registry bytes.
//! Untrusted storage may deny service but cannot choose a different
//! registry. Never recover from a slot not named by the current pin.
use super::*;
use block_dev::BLOCK_SIZE;
const MAGIC:&[u8;8]=b"SOSOCR02";
const DESCRIPTOR_BYTES:usize=96;
const LOCATED_MAGIC:&[u8;8]=b"SOSOCR03";
const LOCATED_BYTES:usize=136;

/// Trusted storage adapter for a physically separate reserved region.
/// Both slots, the index and the pool must share an exclusive lease.
/// Binding and geometry come from independently authenticated setup,
/// not from on-disk records. Read must not serve stale cached data.
pub trait RegistrySlots{
    fn binding(&self)->[u8;32];
    fn slot_blocks(&self)->u64;
    /// Optional physical locator bound by the NV checkpoint. Legacy
    /// independently provisioned adapters keep their original format.
    fn location(&self)->Option<RegistryLocation>{None}
    fn read(&mut self,slot:u8,len:usize)->Result<Vec<u8>,Error>;
    fn write(&mut self,slot:u8,bytes:&[u8])->Result<(),Error>;
    fn flush(&mut self)->Result<(),Error>;
}

pub(super) fn capacity_bytes(store:&dyn RegistrySlots)->Result<usize,Error>{
    if store.slot_blocks()==0 || store.binding()==[0;32]{return Err(Error::InvalidContext);}
    usize::try_from(store.slot_blocks()).ok().and_then(|n|n.checked_mul(BLOCK_SIZE))
        .ok_or(Error::InvalidContext)
}

pub fn registry_blocks_for_entries(count:usize)->Result<u64,Error>{
    u64::try_from(encoded_len(count)?.div_ceil(BLOCK_SIZE))
        .map_err(|_|Error::InvalidContext)?.checked_mul(2).ok_or(Error::InvalidContext)
}

/// Block-device slice outside the pool being allocated and outside the
/// NV checkpoint slots. Geometry is fixed during a provisioned lease;
/// expanding an installed registry needs an authenticated migration.
pub struct BlockRegistry<'a,D>{
    device:&'a mut D,binding:[u8;32],slot_blocks:u64,
}
impl<'a,D:BlockDevice> BlockRegistry<'a,D>{
    pub fn new(device:&'a mut D,binding:[u8;32])->Result<Self,Error>{
        let blocks=device.block_count();
        if blocks<2 || blocks%2!=0 || binding==[0;32]{return Err(Error::InvalidContext);}
        let store=Self{device,binding,slot_blocks:blocks/2};
        capacity_bytes(&store)?;
        Ok(store)
    }
    fn check(&self,slot:u8,len:usize)->Result<(),Error>{
        if slot>1 || self.device.block_count()!=self.slot_blocks*2 ||
            len<HEADER || len>capacity_bytes(self)?{return Err(Error::InvalidContext);}
        Ok(())
    }
}
impl<D:BlockDevice> RegistrySlots for BlockRegistry<'_,D>{
    fn binding(&self)->[u8;32]{self.binding}
    fn slot_blocks(&self)->u64{self.slot_blocks}
    fn read(&mut self,slot:u8,len:usize)->Result<Vec<u8>,Error>{
        self.check(slot,len)?;
        let mut out=Vec::new();
        out.try_reserve_exact(len).map_err(|_|Error::InvalidContext)?;
        let start=u64::from(slot)*self.slot_blocks;
        let mut block=[0;BLOCK_SIZE];
        for i in 0..self.slot_blocks{
            self.device.invalidate_block(start+i);
            self.device.read_block(start+i,&mut block).map_err(|_|Error::Authentication)?;
            if self.device.last_read_cached(){return Err(Error::Authentication);}
            let used=len.saturating_sub(i as usize*BLOCK_SIZE).min(BLOCK_SIZE);
            out.extend_from_slice(&block[..used]);
            if block[used..].iter().any(|&b|b!=0){return Err(Error::Authentication);}
        }
        Ok(out)
    }
    fn write(&mut self,slot:u8,bytes:&[u8])->Result<(),Error>{
        self.check(slot,bytes.len())?;
        let start=u64::from(slot)*self.slot_blocks;
        let mut block=[0;BLOCK_SIZE];
        for i in 0..self.slot_blocks{
            block.fill(0);
            let offset=i as usize*BLOCK_SIZE;
            let used=bytes.len().saturating_sub(offset).min(BLOCK_SIZE);
            if used!=0{block[..used].copy_from_slice(&bytes[offset..offset+used]);}
            self.device.write_block(start+i,&block).map_err(|_|Error::Authentication)?;
            self.device.invalidate_block(start+i);
        }
        Ok(())
    }
    fn flush(&mut self)->Result<(),Error>{self.device.flush().map_err(|_|Error::Authentication)}
}

fn slot(revision:u64)->Result<u8,Error>{
    Ok(((revision.checked_sub(1).ok_or(Error::InvalidContext)?)&1) as u8)
}
fn descriptor(store:&dyn RegistrySlots,revision:u64,bytes:&[u8])->Result<Vec<u8>,Error>{
    slot(revision)?;
    if bytes.len()<HEADER || bytes.len()>capacity_bytes(store)?{
        return Err(Error::InvalidContext);
    }
    let location=store.location();
    if let Some(loc)=location{
        if loc.binding()!=store.binding() || loc.blocks()/2!=store.slot_blocks(){
            return Err(Error::InvalidContext);
        }
    }
    let mut out=Vec::new();
    out.try_reserve_exact(if location.is_some(){LOCATED_BYTES}else{DESCRIPTOR_BYTES})
        .map_err(|_|Error::InvalidContext)?;
    out.extend_from_slice(if location.is_some(){LOCATED_MAGIC}else{MAGIC});
    out.extend_from_slice(&revision.to_le_bytes());
    out.extend_from_slice(&u64::try_from(bytes.len()).map_err(|_|Error::InvalidContext)?.to_le_bytes());
    out.extend_from_slice(&store.slot_blocks().to_le_bytes());
    out.extend_from_slice(&store.binding());
    out.extend_from_slice(&digest(bytes));
    if let Some(loc)=location{
        out.extend_from_slice(&loc.arena_binding());
        out.extend_from_slice(&loc.start().to_le_bytes());
    }
    Ok(out)
}

/// Called only on a checkpoint recovered from the independent journal,
/// never on a locator read from the registry medium.
pub(super) fn located_region(arena:RegistryArena,checkpoint:&Checkpoint)->Result<RegistryLocation,Error>{
    let p=&checkpoint.payload;
    if p.len()!=LOCATED_BYTES || &p[..8]!=LOCATED_MAGIC ||
        u64::from_le_bytes(p[8..16].try_into().unwrap())!=checkpoint.revision ||
        p[96..128]!=arena.binding(){return Err(Error::Authentication);}
    let blocks=u64::from_le_bytes(p[24..32].try_into().unwrap())
        .checked_mul(2).ok_or(Error::Authentication)?;
    let loc=arena.region(u64::from_le_bytes(p[128..136].try_into().unwrap()),blocks)?;
    let len=u64::from_le_bytes(p[16..24].try_into().unwrap());
    if p[32..64]!=loc.binding() || len<HEADER as u64 ||
        len.div_ceil(BLOCK_SIZE as u64)>blocks/2{return Err(Error::Authentication);}
    Ok(loc)
}

pub(super) fn stage(store:&mut dyn RegistrySlots,revision:u64,bytes:&[u8])->Result<Vec<u8>,Error>{
    let payload=descriptor(store,revision,bytes)?;
    let target=slot(revision)?;
    store.write(target,bytes)?;
    store.flush()?;
    let actual=store.read(target,bytes.len())?;
    if actual!=bytes || descriptor(store,revision,&actual)?!=payload{
        return Err(Error::Authentication);
    }
    Ok(payload)
}

pub(super) fn recover(store:&mut dyn RegistrySlots,checkpoint:&Checkpoint)->Result<Vec<u8>,Error>{
    let p=&checkpoint.payload;
    let location=store.location();
    let (size,magic)=if location.is_some(){(LOCATED_BYTES,LOCATED_MAGIC)}else{(DESCRIPTOR_BYTES,MAGIC)};
    if p.len()!=size || &p[..8]!=magic ||
        u64::from_le_bytes(p[8..16].try_into().unwrap())!=checkpoint.revision ||
        u64::from_le_bytes(p[24..32].try_into().unwrap())!=store.slot_blocks() ||
        p[32..64]!=store.binding(){return Err(Error::Authentication);}
    if let Some(loc)=location{
        if p[96..128]!=loc.arena_binding() ||
            u64::from_le_bytes(p[128..136].try_into().unwrap())!=loc.start(){
            return Err(Error::Authentication);
        }
    }
    let len=usize::try_from(u64::from_le_bytes(p[16..24].try_into().unwrap()))
        .map_err(|_|Error::InvalidEnvelope)?;
    if len<HEADER || len>capacity_bytes(store)?{return Err(Error::InvalidEnvelope);}
    let bytes=store.read(slot(checkpoint.revision)?,len)?;
    if bytes.len()!=len || digest(&bytes)!=p[64..96] ||
        descriptor(store,checkpoint.revision,&bytes)?!=*p{
        return Err(Error::Authentication);
    }
    Ok(bytes)
}
