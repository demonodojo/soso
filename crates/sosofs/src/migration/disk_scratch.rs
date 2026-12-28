//! Disposable, exclusively leased offline scratch region. No persistent
//! recovery contract: after interruption discard it and prepare again.
//! Never alias source, destination, backup, or a mounted volume.
use super::*;
use zerocopy::FromBytes;

const RECORD_BYTES:usize=8+ITEM_PAYLOAD;
const RECORDS_PER_BLOCK:usize=BLOCK_SIZE/RECORD_BYTES;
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

pub(super) struct DiskScratch<'a,'w,D,W>{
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
        let ino=u64::from_le_bytes(bytes[offset..offset+8].try_into().unwrap());
        let mut payload=[0;ITEM_PAYLOAD];
        payload.copy_from_slice(&bytes[offset+8..offset+RECORD_BYTES]);
        Ok((Key::inode(ino),payload))
    }
    pub(super) fn contains(&mut self,b:u64)->Result<bool,FsError>{
        let (index,byte,mask)=self.geometry.bitmap_location(b).map_err(|_|FsError::Corrupt)?;
        let mut bits=[0;BLOCK_SIZE];
        uncached(self.work,index,&mut bits)?;
        Ok(bits[byte]&mask!=0)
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

pub(super) fn stage_disk<'a,'w,D:BlockDevice,W:BlockDevice,F>(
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
