//! Disposable, exclusively leased offline scratch region. No persistent
//! recovery contract: after interruption discard it and prepare again.
//! Never alias source, destination, backup, or a mounted volume.
use super::*;
use zerocopy::FromBytes;

const RECORD_BYTES:usize=8+ITEM_PAYLOAD;
const LOG_TRAILER:usize=16;
const RECORDS_PER_BLOCK:usize=(BLOCK_SIZE-LOG_TRAILER)/RECORD_BYTES;
const BITS_PER_BLOCK:u64=BLOCK_SIZE as u64*8;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ScratchGeometry{
    source_blocks:u64,
    bitmap_blocks:u64,
    log_start:u64,
    records:usize,
    total:u64,
}
impl ScratchGeometry{
    pub fn required_blocks(self)->u64{self.total}
    pub fn inode_count(self)->usize{self.records}
    fn new(source_blocks:u64,records:usize)->Result<Self,FsError>{
        let bitmap_blocks=source_blocks.div_ceil(BITS_PER_BLOCK);
        let log_start=bitmap_blocks.checked_add(source_blocks).ok_or(FsError::NoSpace)?;
        let log_blocks=u64::try_from(records.div_ceil(RECORDS_PER_BLOCK)).map_err(|_|FsError::NoSpace)?;
        let total=log_start.checked_add(log_blocks).ok_or(FsError::NoSpace)?;
        Ok(Self{source_blocks,bitmap_blocks,log_start,records,total})
    }
    fn bitmap_location(self,b:u64)->Result<(u64,usize,u8),BlockError>{
        if b>=self.source_blocks{return Err(BlockError::OutOfRange);}
        Ok((b/BITS_PER_BLOCK,((b%BITS_PER_BLOCK)/8) as usize,1u8<<(b%8)))
    }
    fn record_location(self,index:usize)->Result<(u64,usize),FsError>{
        if index>=self.records{return Err(FsError::Corrupt);}
        Ok((self.log_start+u64::try_from(index/RECORDS_PER_BLOCK).map_err(|_|FsError::NoSpace)?,
            index%RECORDS_PER_BLOCK*RECORD_BYTES))
    }
}

/// Derive workspace size from actual source geometry and validated inode
/// count. A sparse host file may provide this logical capacity; no
/// assumption about sparse allocation is made by the core.
pub fn scratch_geometry<D:BlockDevice>(source:&mut D,limit:usize)->Result<ScratchGeometry,FsError>{
    if limit==0{return Err(FsError::NoSpace);}
    preflight(source)?;
    let blocks=source.block_count();
    let mut fs=Sosofs::mount(ReadOnly(source))?;
    let mut records=0usize;
    walk_inode_payloads(&mut fs,limit,|_,_|{
        records=records.checked_add(1).ok_or(FsError::NoSpace)?;
        Ok(())
    })?;
    ScratchGeometry::new(blocks,records)
}

pub(crate) struct DiskScratch<'a,'w,D,W>{
    source:&'a mut D,
    work:&'w mut W,
    geometry:ScratchGeometry,
    staged:usize,
    writes:usize,
}
impl<D:BlockDevice,W:BlockDevice> DiskScratch<'_,'_,D,W>{
    fn expected(&mut self,index:usize)->Result<(Key,[u8;ITEM_PAYLOAD]),FsError>{
        let (block,offset)=self.geometry.record_location(index)?;
        let mut bytes=[0;BLOCK_SIZE];
        uncached(self.work,block,&mut bytes)?;
        let trailer=BLOCK_SIZE-LOG_TRAILER;
        let expected_count=(self.geometry.records-index/RECORDS_PER_BLOCK*RECORDS_PER_BLOCK)
            .min(RECORDS_PER_BLOCK);
        if u64::from_le_bytes(bytes[trailer..trailer+8].try_into().unwrap())!=block
            || u32::from_le_bytes(bytes[trailer+8..trailer+12].try_into().unwrap()) as usize!=expected_count
            || crate::crc32c(&bytes[..BLOCK_SIZE-4])!=u32::from_le_bytes(bytes[BLOCK_SIZE-4..].try_into().unwrap())
            || bytes[expected_count*RECORD_BYTES..trailer].iter().any(|b|*b!=0){
            return Err(FsError::Corrupt);
        }
        let ino=u64::from_le_bytes(bytes[offset..offset+8].try_into().unwrap());
        let mut payload=[0;ITEM_PAYLOAD];
        payload.copy_from_slice(&bytes[offset+8..offset+RECORD_BYTES]);
        Ok((Key::inode(ino),payload))
    }
    /// Visit only staged blocks, scanning presence pages rather than
    /// reading one bitmap page for every block of a large sparse image.
    pub(crate) fn visit_staged(&mut self,mut visit:impl FnMut(u64,&Block)->Result<(),FsError>)
        ->Result<(),FsError>{
        let mut bits=[0;BLOCK_SIZE];
        let mut data=[0;BLOCK_SIZE];
        let mut count=0usize;
        for page in 0..self.geometry.bitmap_blocks{
            uncached(self.work,page,&mut bits)?;
            let base=page.checked_mul(BITS_PER_BLOCK).ok_or(FsError::Corrupt)?;
            for (i,&byte) in bits.iter().enumerate(){
                let mut live=byte;
                while live!=0{
                    let bit=live.trailing_zeros() as u64;
                    live&=live-1;
                    let block=base.checked_add(i as u64*8+bit).ok_or(FsError::Corrupt)?;
                    if block>=self.geometry.source_blocks{return Err(FsError::Corrupt);}
                    count=count.checked_add(1).ok_or(FsError::Corrupt)?;
                    uncached(self.work,self.geometry.bitmap_blocks+block,&mut data)?;
                    visit(block,&data)?;
                }
            }
        }
        if count!=self.staged{return Err(FsError::Corrupt);}
        Ok(())
    }
}
impl<D:BlockDevice,W:BlockDevice> BlockDevice for DiskScratch<'_,'_,D,W>{
    fn block_count(&self)->u64{self.geometry.source_blocks}
    fn read_block(&mut self,b:u64,out:&mut Block)->Result<(),BlockError>{
        let (index,byte,mask)=self.geometry.bitmap_location(b)?;
        let mut bits=[0;BLOCK_SIZE];
        self.work.invalidate_block(index);
        self.work.read_block(index,&mut bits)?;
        if bits[byte]&mask!=0{
            let offset=self.geometry.bitmap_blocks+b;
            self.work.invalidate_block(offset);
            self.work.read_block(offset,out)
        }else{
            self.source.invalidate_block(b);
            self.source.read_block(b,out)
        }
    }
    fn write_block(&mut self,b:u64,data:&Block)->Result<(),BlockError>{
        let (index,byte,mask)=self.geometry.bitmap_location(b)?;
        let mut bits=[0;BLOCK_SIZE];
        self.work.invalidate_block(index);
        self.work.read_block(index,&mut bits)?;
        let staged=if bits[byte]&mask==0{
            self.staged.checked_add(1).ok_or(BlockError::Io)?
        }else{self.staged};
        let writes=self.writes.checked_add(1).ok_or(BlockError::Io)?;
        self.work.write_block(self.geometry.bitmap_blocks+b,data)?;
        self.work.invalidate_block(self.geometry.bitmap_blocks+b);
        if bits[byte]&mask==0{
            bits[byte]|=mask;
            self.work.write_block(index,&bits)?;
            self.work.invalidate_block(index);
        }
        self.staged=staged;
        self.writes=writes;
        Ok(())
    }
    fn flush(&mut self)->Result<(),BlockError>{self.work.flush()}
}

pub(crate) fn stage_disk<'a,'w,D:BlockDevice,W:BlockDevice,F>(
    source:&'a mut D,work:&'w mut W,limit:usize,mut policy:F,
)->Result<(PreparationReport,DiskScratch<'a,'w,D,W>),FsError>
where F:FnMut(u64,&InodeItem)->Result<InodePermissions,FsError>{
    let plan=preflight(source)?;
    let geometry=scratch_geometry(source,limit)?;
    if work.block_count()<geometry.total{return Err(FsError::NoSpace);}
    // Reset the entire presence bitmap before any overlay reads; stale
    // work data from a previous attempt is never selected implicitly.
    let zeros=[0;BLOCK_SIZE];
    for b in 0..geometry.bitmap_blocks{
        work.write_block(b,&zeros).map_err(|_|FsError::Io)?;
        work.invalidate_block(b);
    }
    work.flush().map_err(|_|FsError::Io)?;
    // Freeze the policy's exact result in a sequential disk log before
    // modifying the candidate. The callback runs exactly once per inode.
    let mut index=0usize;
    let mut log=[0;BLOCK_SIZE];
    {
        let mut original=Sosofs::mount(ReadOnly(&mut *source))?;
        if original.generation()!=plan.generation{return Err(FsError::Corrupt);}
        walk_inode_payloads(&mut original,limit,|key,original_payload|{
            let (inode,_)=InodeItem::read_from_prefix(original_payload).map_err(|_|FsError::Corrupt)?;
            if !matches!(inode.file_type,FT_FILE|FT_DIR|FT_SYMLINK)
                || original_payload[24..40].iter().any(|b|*b!=0){return Err(FsError::Corrupt);}
            let mut payload=*original_payload;
            if !policy(key.inode,&inode)?.encode(&mut payload){return Err(FsError::Corrupt);}
            let (block,offset)=geometry.record_location(index)?;
            log[offset..offset+8].copy_from_slice(&key.inode.to_le_bytes());
            log[offset+8..offset+RECORD_BYTES].copy_from_slice(&payload);
            index+=1;
            if index%RECORDS_PER_BLOCK==0 || index==geometry.records{
                let trailer=BLOCK_SIZE-LOG_TRAILER;
                let count=index%RECORDS_PER_BLOCK;
                let count=if count==0{RECORDS_PER_BLOCK}else{count};
                log[trailer..trailer+8].copy_from_slice(&block.to_le_bytes());
                log[trailer+8..trailer+12].copy_from_slice(&(count as u32).to_le_bytes());
                let crc=crate::crc32c(&log[..BLOCK_SIZE-4]);
                log[BLOCK_SIZE-4..].copy_from_slice(&crc.to_le_bytes());
                work.write_block(block,&log).map_err(|_|FsError::Io)?;
                work.invalidate_block(block);
                let mut actual=[0;BLOCK_SIZE];
                uncached(work,block,&mut actual)?;
                if actual!=log{return Err(FsError::Corrupt);}
                log.fill(0);
            }
            Ok(())
        })?;
    }
    if index!=geometry.records{return Err(FsError::Corrupt);}
    work.flush().map_err(|_|FsError::Io)?;
    let scratch=DiskScratch{source,work,geometry,staged:0,writes:0};
    let mut fs=Sosofs::mount(scratch)?;
    if fs.generation()!=plan.generation{return Err(FsError::Corrupt);}
    for i in 0..geometry.records{
        if i%64==0{fs.alloc_hint=2;}
        let (key,payload)=fs.dev.expected(i)?;
        fs.tree_insert(key,&payload)?;
    }
    fs.commit()?;
    let mut candidate=Sosofs::mount(fs.into_device())?;
    if candidate.generation()!=plan.generation+1{return Err(FsError::Corrupt);}
    let mut count=0usize;
    walk_inode_payloads(&mut candidate,limit,|_,_|{
        count=count.checked_add(1).ok_or(FsError::NoSpace)?;Ok(())
    })?;
    if count!=geometry.records{return Err(FsError::Corrupt);}
    let mut previous=0u64;
    for i in 0..geometry.records{
        let (key,payload)=candidate.dev.expected(i)?;
        if key.inode<=previous{return Err(FsError::Corrupt);}
        previous=key.inode;
        if candidate.find_first_keyed(key,key,&mut |_,_|true)?!=Some((key,payload)){
            return Err(FsError::Corrupt);
        }
    }
    let report=PreparationReport{source_generation:plan.generation,
        candidate_generation:candidate.generation(),inodes:geometry.records,
        staged_blocks:candidate.dev.staged,write_operations:candidate.dev.writes};
    Ok((report,candidate.into_device()))
}

/// Prepare using temporary disk space, without writing the source.
/// Workspace contents are disposable; callers must retain the original.
pub fn prepare_on_disk<D:BlockDevice,W:BlockDevice,F>(source:&mut D,work:&mut W,limit:usize,policy:F)
    ->Result<PreparationReport,FsError>
where F:FnMut(u64,&InodeItem)->Result<InodePermissions,FsError>{
    stage_disk(source,work,limit,policy).map(|(report,_)|report)
}

/// Publish to a fresh independent destination, using disk-backed CoW
/// staging. The existing fence/flush/readback publication protocol is
/// shared with the memory-backed variant.
pub fn publish_copy_on_disk<S:BlockDevice,W:BlockDevice,T:BlockDevice,F>(
    source:&mut S,work:&mut W,destination:&mut T,limit:usize,policy:F,
)->Result<PreparationReport,FsError>
where F:FnMut(u64,&InodeItem)->Result<InodePermissions,FsError>{
    let (report,scratch)=stage_disk(source,work,limit,policy)?;
    publish_staged_copy(report,scratch,destination)
}


/// Offline in-place protocol with an immutable full backup and independent
/// disposable workspace. The backup/target/workspace must not alias.
/// No changes to the target before staging, validation and frozen-block
/// admission finish. Recovery uses the existing recover_in_place API.
#[cfg(any(feature="std",test))]
pub fn stage_in_place_on_disk<B:BlockDevice,W:BlockDevice,T:BlockDevice,F>(
    backup:&mut B,work:&mut W,target:&mut T,limit:usize,policy:F,
)->Result<PreparationReport,FsError>
where F:FnMut(u64,&InodeItem)->Result<InodePermissions,FsError>{
    let source=preflight(backup)?;
    if backup.block_count()!=target.block_count(){return Err(FsError::Corrupt);}
    let mut a=[0;BLOCK_SIZE];
    let mut b=[0;BLOCK_SIZE];
    // Require a byte-identical independently stored backup before
    // touching the target or staging a conversion.
    for block in 0..backup.block_count(){
        uncached(backup,block,&mut a)?;
        uncached(target,block,&mut b)?;
        if a!=b{return Err(FsError::Corrupt);}
    }
    let mut headers=[[0;BLOCK_SIZE];2];
    for slot in 0..2{uncached(backup,slot,&mut headers[slot as usize])?;}
    let latest=latest_legacy_slot(&headers)?;
    let old=Superblock::parse(&headers[latest]).ok_or(FsError::Corrupt)?;
    if old.generation.get()!=source.generation{return Err(FsError::Corrupt);}
    let original=Sosofs::mount(ReadOnly(&mut *target))?;
    let mut frozen=Vec::new();
    frozen.try_reserve_exact(original.frozen.len()).map_err(|_|FsError::NoSpace)?;
    frozen.extend_from_slice(&original.frozen);
    drop(original);
    let (report,mut scratch)=stage_disk(backup,work,limit,policy)?;
    uncached(&mut scratch,report.candidate_generation%2,&mut a)?;
    let mut candidate=Superblock::parse(&a).ok_or(FsError::Corrupt)?;
    candidate.magic=MAGIC_V12;
    let mut published=[0;BLOCK_SIZE];
    candidate.write_to_block(&mut published);
    for slot in 0..2{scratch.write_block(slot,&published).map_err(|_|FsError::Io)?;}
    scratch.flush().map_err(|_|FsError::Io)?;
    verify_copy(target,&mut scratch,limit)?;
    let bitmap_end=old.bitmap_start.get()+u64::from(old.bitmap_blocks.get());
    scratch.visit_staged(|block,_|{
        if block>=source.blocks || (block>=2 &&
            (frozen[(block/8) as usize] & (1<<(block%8))!=0
             || (block>=old.bitmap_start.get() && block<bitmap_end))){
            return Err(FsError::Corrupt);
        }
        Ok(())
    })?;
    let mut fence=headers[latest];
    fence[..8].copy_from_slice(&MAGIC_MIGRATING);
    durable_write(target,(1-latest) as u64,&fence)?;
    durable_write(target,latest as u64,&fence)?;
    scratch.visit_staged(|block,data|{
        if block>=2{target.write_block(block,data).map_err(|_|FsError::Io)?;}
        Ok(())
    })?;
    target.flush().map_err(|_|FsError::Io)?;
    scratch.visit_staged(|block,data|{
        if block>=2{
            uncached(target,block,&mut a)?;
            if a!=*data{return Err(FsError::Corrupt);}
        }
        Ok(())
    })?;
    durable_write(target,latest as u64,&published)?;
    durable_write(target,(1-latest) as u64,&published)?;
    drop(scratch);
    verify_copy(backup,target,limit)?;
    Ok(report)
}
