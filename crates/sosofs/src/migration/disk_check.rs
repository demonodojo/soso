//! Read-only fsck with a disposable disk bitmap and compact reverse index.
//! The mount's existing bitmap and B+ traversal stack are retained in RAM.
//! Scratch is trusted, exclusive and disposable; CRCs detect accidental
//! damage, not hostile substitution.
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

const INDEX_RECORD:usize=24;
const INDEX_TRAILER:usize=16;
const INDEX_PER_PAGE:usize=(BLOCK_SIZE-INDEX_TRAILER)/INDEX_RECORD;
fn claim_pages(blocks:u64)->u64{blocks.div_ceil(BLOCK_SIZE as u64*8)}

/// Conservative logical capacity from physical geometry, not inode numbers.
/// Only pages for actual validated inodes are touched. Sparse workspaces
/// need not allocate this upper bound physically.
pub fn integrity_workspace_blocks(blocks:u64)->u64{
    claim_pages(blocks).saturating_add(
        blocks.saturating_mul(LEAF_CAP as u64).div_ceil(INDEX_PER_PAGE as u64))
}

#[derive(Clone,Copy)]
struct ReverseRecord{ino:u64,parent:u64,refs:u32,dir:bool,state:u8}
struct ReverseIndex{base:u64,count:usize}
impl ReverseIndex{
    fn pages(&self)->u64{(self.count as u64).div_ceil(INDEX_PER_PAGE as u64)}
    fn page<W:BlockDevice>(&self,work:&mut W,index:usize)
        ->Result<(u64,usize,Block),FsError>{
        if index>=self.count{return Err(FsError::Corrupt);}
        let page=self.base.checked_add((index/INDEX_PER_PAGE) as u64).ok_or(FsError::NoSpace)?;
        let mut bytes=[0;BLOCK_SIZE];
        uncached(work,page,&mut bytes)?;
        let trailer=BLOCK_SIZE-INDEX_TRAILER;
        let expected_count=(self.count-index/INDEX_PER_PAGE*INDEX_PER_PAGE).min(INDEX_PER_PAGE);
        if u64::from_le_bytes(bytes[trailer..trailer+8].try_into().unwrap())!=page
            || u32::from_le_bytes(bytes[trailer+8..trailer+12].try_into().unwrap()) as usize!=expected_count
            || crate::crc32c(&bytes[..BLOCK_SIZE-4])!=u32::from_le_bytes(bytes[BLOCK_SIZE-4..].try_into().unwrap())
            || bytes[expected_count*INDEX_RECORD..trailer].iter().any(|b|*b!=0){
            return Err(FsError::Corrupt);
        }
        Ok((page,index%INDEX_PER_PAGE*INDEX_RECORD,bytes))
    }
    fn seal<W:BlockDevice>(work:&mut W,page:u64,bytes:&mut Block)->Result<(),FsError>{
        let crc=crate::crc32c(&bytes[..BLOCK_SIZE-4]);
        bytes[BLOCK_SIZE-4..].copy_from_slice(&crc.to_le_bytes());
        work.write_block(page,bytes).map_err(|_|FsError::Io)?;
        work.invalidate_block(page);
        Ok(())
    }
    fn check_capacity<W:BlockDevice>(&self,work:&W)->Result<(),FsError>{
        if self.base.checked_add(self.pages()).ok_or(FsError::NoSpace)?>work.block_count(){
            return Err(FsError::NoSpace);
        }
        Ok(())
    }
    fn publish_page<W:BlockDevice>(&self,work:&mut W,i:u64,bytes:&mut Block)->Result<(),FsError>{
        if i>=self.pages(){return Err(FsError::Corrupt);}
        let page=self.base.checked_add(i).ok_or(FsError::NoSpace)?;
        let trailer=BLOCK_SIZE-INDEX_TRAILER;
        let count=(self.count-i as usize*INDEX_PER_PAGE).min(INDEX_PER_PAGE);
        bytes[trailer..trailer+8].copy_from_slice(&page.to_le_bytes());
        bytes[trailer+8..trailer+12].copy_from_slice(&(count as u32).to_le_bytes());
        Self::seal(work,page,bytes)
    }
    #[cfg(test)]
    fn initialize<W:BlockDevice>(&self,work:&mut W)->Result<(),FsError>{
        self.check_capacity(work)?;
        for i in 0..self.pages(){self.publish_page(work,i,&mut [0;BLOCK_SIZE])?;}
        Ok(())
    }
    fn decode(bytes:&Block,off:usize)->Result<ReverseRecord,FsError>{
        let r=&bytes[off..off+INDEX_RECORD];
        let ino=u64::from_le_bytes(r[..8].try_into().unwrap());
        if ino==0 || r[20]>1 || r[21]>2 || r[22..].iter().any(|b|*b!=0){return Err(FsError::Corrupt);}
        Ok(ReverseRecord{ino,parent:u64::from_le_bytes(r[8..16].try_into().unwrap()),
            refs:u32::from_le_bytes(r[16..20].try_into().unwrap()),dir:r[20]!=0,state:r[21]})
    }
    fn read<W:BlockDevice>(&self,work:&mut W,index:usize)->Result<ReverseRecord,FsError>{
        let (_,off,bytes)=self.page(work,index)?;
        Self::decode(&bytes,off)
    }
    fn encode(bytes:&mut Block,off:usize,r:ReverseRecord){
        let dst=&mut bytes[off..off+INDEX_RECORD];
        dst[..8].copy_from_slice(&r.ino.to_le_bytes());
        dst[8..16].copy_from_slice(&r.parent.to_le_bytes());
        dst[16..20].copy_from_slice(&r.refs.to_le_bytes());
        dst[20]=u8::from(r.dir);dst[21]=r.state;
    }
    fn write<W:BlockDevice>(&self,work:&mut W,index:usize,r:ReverseRecord)->Result<(),FsError>{
        let (page,off,mut bytes)=self.page(work,index)?;
        Self::encode(&mut bytes,off,r);
        Self::seal(work,page,&mut bytes)
    }
    fn find<W:BlockDevice>(&self,work:&mut W,ino:u64)->Result<(usize,ReverseRecord),FsError>{
        // Binary-search physical pages, then records within one page in RAM.
        // Never re-read the same page for each midpoint within that page.
        let (mut lo,mut hi)=(0,self.pages() as usize);
        while lo<hi{
            let mid=lo+(hi-lo)/2;
            let start=mid*INDEX_PER_PAGE;
            let count=(self.count-start).min(INDEX_PER_PAGE);
            let (_,_,bytes)=self.page(work,start)?;
            let first=Self::decode(&bytes,0)?;
            let last=Self::decode(&bytes,(count-1)*INDEX_RECORD)?;
            if first.ino>last.ino{return Err(FsError::Corrupt);}
            if ino<first.ino{hi=mid;continue;}
            if ino>last.ino{lo=mid+1;continue;}
            let (mut a,mut b)=(0,count);
            while a<b{
                let m=a+(b-a)/2;
                let r=Self::decode(&bytes,m*INDEX_RECORD)?;
                match r.ino.cmp(&ino){
                    core::cmp::Ordering::Less=>a=m+1,
                    core::cmp::Ordering::Greater=>b=m,
                    core::cmp::Ordering::Equal=>return Ok((start+m,r)),
                }
            }
            return Err(FsError::Corrupt);
        }
        Err(FsError::Corrupt)
    }
    fn reference<W:BlockDevice>(&self,work:&mut W,child:u64,parent:u64)->Result<(),FsError>{
        let (_,p)=self.find(work,parent)?;
        if !p.dir || child==ROOT_INODE{return Err(FsError::Corrupt);}
        let (i,mut r)=self.find(work,child)?;
        r.refs=r.refs.checked_add(1).ok_or(FsError::Corrupt)?;
        if r.dir && r.refs!=1{return Err(FsError::Corrupt);}
        r.parent=parent;
        self.write(work,i,r)
    }
    /// Three-color traversal on disk. A successful chain is marked done
    /// on a second walk, so each directory is followed at most twice
    /// across all chains. No path stack proportional to tree depth.
    fn verify_dirs<W:BlockDevice>(&self,work:&mut W)->Result<(),FsError>{
        let (root,mut r)=self.find(work,ROOT_INODE)?;
        if !r.dir || r.refs!=0 || r.parent!=0{return Err(FsError::Corrupt);}
        r.state=2;self.write(work,root,r)?;
        for i in 0..self.count{
            let r=self.read(work,i)?;
            if !r.dir || r.state==2{continue;}
            let mut next=r.ino;
            loop{
                let (j,mut p)=self.find(work,next)?;
                if !p.dir{return Err(FsError::Corrupt);}
                if p.state==2{break;}
                if p.state!=0 || p.refs!=1 || p.parent==0{return Err(FsError::Corrupt);}
                next=p.parent;p.state=1;self.write(work,j,p)?;
            }
            next=r.ino;
            loop{
                let (j,mut p)=self.find(work,next)?;
                if p.state==2{break;}
                if !p.dir || p.state!=1{return Err(FsError::Corrupt);}
                next=p.parent;p.state=2;self.write(work,j,p)?;
            }
        }
        Ok(())
    }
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
/// Verify an offline v12 volume. Workspace is separate, exclusive and
/// disposable; it must not alias the inspected device. No repairs.
/// Same checks as the RAM verifier, but no retained catalog, inode map,
/// extent list or reverse reference map in RAM. Directory name checks
/// still search the source B+ tree; the reverse index is compact on disk.
pub fn check_v12_on_disk<D:BlockDevice,W:BlockDevice>(
    dev:D,work:&mut W,limit:usize
)->Result<IntegrityReport,FsError>{
    let mut fs=Sosofs::mount_format(dev,MAGIC_V12)?;
    if limit==0 || fs.dirty || fs.write_fenced{return Err(FsError::Corrupt);}
    let blocks=fs.block_count();
    let pages=claim_pages(blocks);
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
    let index=ReverseIndex{base:pages,count:report.inodes};
    index.check_capacity(claims.work)?;
    let mut ordinal=0usize;
    let mut previous=0u64;
    {
        let mut page=[0;BLOCK_SIZE];
        walk_inode_payloads(&mut fs,limit,|key,payload|{
            if ordinal>=index.count || key!=Key::inode(key.inode) || key.inode<=previous{
                return Err(FsError::Corrupt);
            }
            let (i,_)=InodeItem::read_from_prefix(payload).map_err(|_|FsError::Corrupt)?;
            ReverseIndex::encode(&mut page,ordinal%INDEX_PER_PAGE*INDEX_RECORD,
                ReverseRecord{ino:key.inode,parent:0,refs:0,dir:i.file_type==FT_DIR,state:0});
            ordinal=ordinal.checked_add(1).ok_or(FsError::Corrupt)?;
            previous=key.inode;
            if ordinal%INDEX_PER_PAGE==0 || ordinal==index.count{
                index.publish_page(claims.work,((ordinal-1)/INDEX_PER_PAGE) as u64,&mut page)?;
                page.fill(0);
            }
            Ok(())
        })?;
    }
    if ordinal!=index.count{return Err(FsError::Corrupt);}
    // Scan dirents once, incrementing the compact record of each target.
    // Missing children, non-directory parents and directory aliases fail.
    walk_tree(&mut fs,limit,|record|{
        if let TreeRecord::Item(key,payload)=record{
            if key.kind==KIND_DIRENT{
                let (d,_)=DirentItem::read_from_prefix(payload).map_err(|_|FsError::Corrupt)?;
                index.reference(claims.work,d.child.get(),key.inode)?;
            }
        }
        Ok(())
    })?;
    index.verify_dirs(claims.work)?;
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
                let (_,r)=index.find(claims.work,key.inode)?;
                if r.dir!=(owner.file_type==FT_DIR) ||
                    (!r.dir && (r.refs==0 || r.refs!=owner.nlink())) {
                    return Err(FsError::Corrupt);
                }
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


#[cfg(test)]
mod tests{
    use super::*;
    use block_dev::MemBlockDevice;

    #[test]
    fn reverse_index_sparse_inodes_multiple_pages_and_reuse(){
        let count=INDEX_PER_PAGE*2+3;
        let index=ReverseIndex{base:1,count};
        let mut work=MemBlockDevice::new(index.base+index.pages());
        work.data_mut().fill(0xa5);
        // Keep the claims bitmap independent from the reverse index.
        index.initialize(&mut work).unwrap();
        assert_eq!(&work.data()[..BLOCK_SIZE],&[0xa5;BLOCK_SIZE]);
        let id=|i:usize| ROOT_INODE+i as u64*1_000_003;
        for i in 0..count{
            index.write(&mut work,i,ReverseRecord{ino:id(i),parent:0,refs:0,
                dir:i<count-1,state:0}).unwrap();
        }
        // Parents have larger inode numbers than children: this forces
        // a long first traversal, not merely already verified parents.
        for i in 1..count-2{index.reference(&mut work,id(i),id(i+1)).unwrap();}
        index.reference(&mut work,id(count-2),ROOT_INODE).unwrap();
        index.reference(&mut work,id(count-1),id(1)).unwrap();
        index.reference(&mut work,id(count-1),id(count-2)).unwrap();
        assert!(index.find(&mut work,ROOT_INODE+1).is_err());
        index.verify_dirs(&mut work).unwrap();
        for i in 0..count-1{assert_eq!(index.find(&mut work,id(i)).unwrap().1.state,2);}
        assert_eq!(index.find(&mut work,id(count-1)).unwrap().1.refs,2);
        // A second initialization must not inherit previous references,
        // states or CRCs from scratch reused by another verification.
        index.initialize(&mut work).unwrap();
        assert!(index.find(&mut work,id(1)).is_err());
        assert_eq!(&work.data()[..BLOCK_SIZE],&[0xa5;BLOCK_SIZE]);
    }

    #[test]
    fn reverse_index_refuses_cycles_aliases_missing_children_and_corruption(){
        let index=ReverseIndex{base:1,count:4};
        let mut short=MemBlockDevice::new(1);
        assert!(matches!(index.initialize(&mut short),Err(FsError::NoSpace)));
        let mut work=MemBlockDevice::new(2);
        let reset=|work:&mut MemBlockDevice|{
            index.initialize(work).unwrap();
            for i in 0..4{
                index.write(work,i,ReverseRecord{ino:ROOT_INODE+i as u64,parent:0,refs:0,
                    dir:i<3,state:0}).unwrap();
            }
        };
        let a=ROOT_INODE+1;let b=ROOT_INODE+2;let file=ROOT_INODE+3;
        reset(&mut work);
        assert!(index.reference(&mut work,ROOT_INODE,a).is_err());
        assert!(index.reference(&mut work,a,file).is_err());
        assert!(index.reference(&mut work,file+1,a).is_err());
        index.reference(&mut work,a,b).unwrap();
        index.reference(&mut work,b,a).unwrap();
        assert!(index.verify_dirs(&mut work).is_err());
        reset(&mut work);
        index.reference(&mut work,a,ROOT_INODE).unwrap();
        assert!(index.reference(&mut work,a,b).is_err());
        // Unreachable directory is not accepted.
        assert!(index.verify_dirs(&mut work).is_err());
        reset(&mut work);
        work.data_mut()[BLOCK_SIZE+8]^=1;
        assert!(index.read(&mut work,0).is_err());
        // A copied page with a valid CRC but wrong position is invalid.
        let index=ReverseIndex{base:0,count:INDEX_PER_PAGE+1};
        index.initialize(&mut work).unwrap();
        let mut page=[0;BLOCK_SIZE];
        work.read_block(0,&mut page).unwrap();
        work.write_block(1,&page).unwrap();
        assert!(index.page(&mut work,INDEX_PER_PAGE).is_err());
    }
}


#[cfg(all(test,feature="std"))]
mod filesystem_tests{
    use super::*;
    use block_dev::MemBlockDevice;
    use crate::{builder::build_image,convert::convert_on_disk,policy::ProductionPolicy};

    #[test]
    fn indexed_fsck_matches_ram_on_multipage_catalog_with_hardlinks(){
        let dir=std::env::temp_dir().join(format!("soso-indexed-fsck-{}",std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut dev=MemBlockDevice::new(2048);
        build_image(&dir,&mut dev).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        let mut fs=Sosofs::mount(dev).unwrap();
        let root=ROOT_INODE;
        let mut parent=root;
        for i in 0..24{
            parent=fs.mkdir(parent,&format!("d{i}"),0).unwrap();
        }
        let linked=fs.create_file(parent,"linked",b"data",0).unwrap();
        fs.link(linked,root,"alias").unwrap();
        for i in 0..INDEX_PER_PAGE+8{
            fs.create_file(parent,&format!("file{i}"),b"",0).unwrap();
        }
        let mut dev=fs.into_device();
        let limit=geometry_work_limit(&dev);
        let geometry=scratch_geometry(&mut dev,limit).unwrap();
        let mut work=MemBlockDevice::new(geometry.required_blocks());
        convert_on_disk(&mut dev,&mut work,limit,&ProductionPolicy::default()).unwrap();
        let expected=check_v12(dev.clone(),limit).unwrap();
        assert!(expected.inodes>INDEX_PER_PAGE);
        let before=dev.clone();
        let exact=claim_pages(dev.block_count())+
            (expected.inodes as u64).div_ceil(INDEX_PER_PAGE as u64);
        let mut short=MemBlockDevice::new(exact-1);
        assert!(matches!(check_v12_on_disk(ReadOnly(&mut dev),&mut short,limit),
            Err(FsError::NoSpace)));
        let mut work=MemBlockDevice::new(exact);
        work.data_mut().fill(0x5a);
        for _ in 0..2{
            assert_eq!(check_v12_on_disk(ReadOnly(&mut dev),&mut work,limit).unwrap(),expected);
        }
        assert_eq!(dev.data(),before.data());
        assert!(integrity_workspace_blocks(dev.block_count())>=exact);
    }
}
