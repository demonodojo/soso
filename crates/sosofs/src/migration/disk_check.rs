//! Read-only fsck with a disposable disk bitmap and ordered cursors.
//! Trades repeated searches for bounded auxiliary RAM. The mount's
//! existing bitmap and B+ traversal stack are still retained in RAM.
use super::*;
use zerocopy::FromBytes;

struct Claims<'a,W>{work:&'a mut W,blocks:u64,pages:u64}
impl<W:BlockDevice> Claims<'_,W>{
    fn mark(&mut self,b:u64)->Result<(),FsError>{
        if b>=self.blocks{return Err(FsError::Corrupt);}
        let page=b/(BLOCK_SIZE as u64*8);
        let offset=((b/8)%BLOCK_SIZE as u64) as usize;
        let mask=1u8<<(b%8);
        let mut bytes=[0;BLOCK_SIZE];
        uncached(self.work,page,&mut bytes)?;
        if bytes[offset]&mask!=0{return Err(FsError::Corrupt);}
        bytes[offset]|=mask;
        self.work.write_block(page,&bytes).map_err(|_|FsError::Io)?;
        self.work.invalidate_block(page);
        Ok(())
    }
}

pub fn integrity_workspace_blocks(blocks:u64)->u64{
    blocks.div_ceil(BLOCK_SIZE as u64*8)
}

fn inode<D:BlockDevice>(fs:&mut Sosofs<D>,ino:u64)->Result<InodeItem,FsError>{
    let key=Key::inode(ino);
    let (_,payload)=fs.find_first_keyed(key,key,&mut |_,_|true)?.ok_or(FsError::Corrupt)?;
    let (value,_)=InodeItem::read_from_prefix(&payload).map_err(|_|FsError::Corrupt)?;
    Ok(value)
}
fn next<D:BlockDevice>(fs:&mut Sosofs<D>,cursor:&mut Option<Key>)
    ->Result<Option<(Key,[u8;ITEM_PAYLOAD])>,FsError>{
    let Some(min)=*cursor else{return Ok(None);};
    let entry=fs.find_first_keyed(min,Key::MAX,&mut |_,_|true)?;
    *cursor=entry.as_ref().and_then(|(key,_)|next_catalog_key(*key));
    Ok(entry)
}
/// Reverse references without retaining a map of all directory entries.
/// Directory hardlinks, root references and reference overflow are
/// rejected. The repeated scan is intentional until a disk index exists.
fn references<D:BlockDevice>(fs:&mut Sosofs<D>,ino:u64)->Result<(u32,Option<u64>),FsError>{
    let mut cursor=Some(Key::MIN);
    let mut count=0u32;
    let mut parent=None;
    while let Some((key,payload))=next(fs,&mut cursor)?{
        if key.kind!=KIND_DIRENT{continue;}
        let (entry,_)=DirentItem::read_from_prefix(&payload).map_err(|_|FsError::Corrupt)?;
        if entry.child.get()==ino{
            count=count.checked_add(1).ok_or(FsError::Corrupt)?;
            parent=Some(key.inode);
        }
    }
    Ok((count,parent))
}

/// Verify an offline v12 volume. Workspace is separate, exclusive and
/// disposable; it must not alias the inspected device. No repairs.
/// Same checks as the RAM verifier, but no retained catalog, inode map,
/// extent list or reverse reference map. Complexity is not yet linear.
pub fn check_v12_on_disk<D:BlockDevice,W:BlockDevice>(
    dev:D,work:&mut W,limit:usize
)->Result<IntegrityReport,FsError>{
    let mut fs=Sosofs::mount_format(dev,MAGIC_V12)?;
    if limit==0 || fs.dirty || fs.write_fenced{return Err(FsError::Corrupt);}
    let blocks=fs.block_count();
    let pages=integrity_workspace_blocks(blocks);
    if work.block_count()<pages{return Err(FsError::NoSpace);}
    for page in 0..pages{
        work.write_block(page,&[0;BLOCK_SIZE]).map_err(|_|FsError::Io)?;
        work.invalidate_block(page);
    }
    let mut claims=Claims{work,blocks,pages};
    if fs.bitmap.first().is_none_or(|b|b&3!=3){return Err(FsError::Corrupt);}
    claims.mark(0)?;claims.mark(1)?;
    for b in fs.bitmap_start()..fs.bitmap_start()+u64::from(fs.bitmap_blocks()){
        if !fs.bloque_en_uso(b){return Err(FsError::Corrupt);}
        claims.mark(b)?;
    }
    let mut report=IntegrityReport{generation:fs.generation(),inodes:0,dirents:0,
        extents:0,data_blocks:0,unreferenced_blocks:0};
    walk_tree(&mut fs,limit,|record|{
        match record{
            TreeRecord::Node(b)=>claims.mark(b)?,
            TreeRecord::Item(key,payload)=>{
                if key.kind==KIND_INODE{
                    let (i,_)=InodeItem::read_from_prefix(payload).map_err(|_|FsError::Corrupt)?;
                    if InodePermissions::decode(payload).is_none() ||
                        !matches!(i.file_type,FT_DIR|FT_FILE|FT_SYMLINK) ||
                        (i.file_type==FT_DIR && i.size.get()!=0){return Err(FsError::Corrupt);}
                    report.inodes=report.inodes.checked_add(1).ok_or(FsError::Corrupt)?;
                }
            },
        }
        Ok(())
    })?;
    if inode(&mut fs,ROOT_INODE)?.file_type!=FT_DIR{return Err(FsError::Corrupt);}
    let mut cursor=Some(Key::MIN);
    let mut current=0;
    let mut end=0u64;
    let mut bytes=Vec::new();
    bytes.try_reserve_exact(EXTENT_MAX_BLOCKS as usize*BLOCK_SIZE).map_err(|_|FsError::NoSpace)?;
    while let Some((key,payload))=next(&mut fs,&mut cursor)?{
        let owner=inode(&mut fs,key.inode)?;
        if current!=key.inode{
            current=key.inode;
            end=0;
        }
        match key.kind{
            KIND_INODE=>{
                let (count,_)=references(&mut fs,key.inode)?;
                if owner.file_type==FT_DIR{
                    if key.inode==ROOT_INODE{
                        if count!=0{return Err(FsError::Corrupt);}
                    }else{
                        // A chain longer than the number of inodes must
                        // contain a cycle. Every parent must be a directory.
                        let mut parent=key.inode;
                        let mut steps=0usize;
                        while parent!=ROOT_INODE{
                            steps=steps.checked_add(1).ok_or(FsError::Corrupt)?;
                            if steps>report.inodes{return Err(FsError::Corrupt);}
                            let (n,p)=references(&mut fs,parent)?;
                            if n!=1{return Err(FsError::Corrupt);}
                            parent=p.ok_or(FsError::Corrupt)?;
                            if inode(&mut fs,parent)?.file_type!=FT_DIR{return Err(FsError::Corrupt);}
                        }
                    }
                }else if count==0 || count!=owner.nlink(){return Err(FsError::Corrupt);}
            },
            KIND_DIRENT=>{
                if owner.file_type!=FT_DIR{return Err(FsError::Corrupt);}
                let (entry,_)=DirentItem::read_from_prefix(&payload).map_err(|_|FsError::Corrupt)?;
                if entry.name_len as usize>NAME_MAX || entry.child.get()==ROOT_INODE{return Err(FsError::Corrupt);}
                let name=core::str::from_utf8(entry.name_bytes()).map_err(|_|FsError::Corrupt)?;
                if name.is_empty() || name=="." || name==".." || name.contains('/') || name.as_bytes().contains(&0){
                    return Err(FsError::Corrupt);
                }
                inode(&mut fs,entry.child.get())?;
                let (lo,hi)=Key::range(key.inode,KIND_DIRENT);
                let found=fs.find_first_keyed(lo,hi,&mut |_,p|{
                    DirentItem::read_from_prefix(p).ok().is_some_and(|(d,_)|
                        d.name_len as usize<=NAME_MAX && d.name_bytes()==name.as_bytes())
                })?;
                if found.map(|(k,_)|k)!=Some(key){return Err(FsError::Corrupt);}
                report.dirents=report.dirents.checked_add(1).ok_or(FsError::Corrupt)?;
            },
            KIND_EXTENT=>{
                if owner.file_type==FT_DIR{return Err(FsError::Corrupt);}
                let (ext,_)=ExtentItem::read_from_prefix(&payload).map_err(|_|FsError::Corrupt)?;
                let n=u64::from(ext.block_count.get());
                let start=ext.start_block.get();
                if n==0 || n>EXTENT_MAX_BLOCKS || start<2 || key.offset!=end ||
                    key.offset>=owner.size.get(){return Err(FsError::Corrupt);}
                end=end.checked_add(n*BLOCK_SIZE as u64).ok_or(FsError::Corrupt)?;
                bytes.resize(n as usize*BLOCK_SIZE,0);
                for (i,b) in (start..start.checked_add(n).ok_or(FsError::Corrupt)?).enumerate(){
                    if b>=blocks || !fs.bloque_en_uso(b){return Err(FsError::Corrupt);}
                    claims.mark(b)?;
                    uncached(&mut fs.dev,b,(&mut bytes[i*BLOCK_SIZE..(i+1)*BLOCK_SIZE]).try_into()
                        .map_err(|_|FsError::Corrupt)?)?;
                }
                if crate::crc32c(&bytes)!=ext.crc.get(){return Err(FsError::BadChecksum{block:start});}
                report.extents=report.extents.checked_add(1).ok_or(FsError::Corrupt)?;
                report.data_blocks=report.data_blocks.checked_add(n).ok_or(FsError::Corrupt)?;
            },
            _=>return Err(FsError::Corrupt),
        }
        // End of inode range: dense v12 files must cover logical EOF.
        let following=match cursor{
            Some(min)=>fs.find_first_keyed(min,Key::MAX,&mut |_,_|true)?.map(|(k,_)|k.inode),
            None=>None,
        };
        if following!=Some(current) && owner.file_type!=FT_DIR{
            let expected=owner.size.get().div_ceil(BLOCK_SIZE as u64)
                .checked_mul(BLOCK_SIZE as u64).ok_or(FsError::Corrupt)?;
            if end!=expected{return Err(FsError::Corrupt);}
        }
    }
    claims.work.flush().map_err(|_|FsError::Io)?;
    let mut bitmap=[0;BLOCK_SIZE];
    for page in 0..claims.pages{
        uncached(claims.work,page,&mut bitmap)?;
        for (i,&byte) in bitmap.iter().enumerate(){
            let base=page*(BLOCK_SIZE as u64*8)+i as u64*8;
            for bit in 0..8{
                let b=base+bit;
                if b>=blocks{break;}
                if b>=2 && fs.bloque_en_uso(b) && byte&(1u8<<bit)==0{
                    report.unreferenced_blocks=report.unreferenced_blocks.checked_add(1).ok_or(FsError::Corrupt)?;
                }
            }
        }
    }
    Ok(report)
}
