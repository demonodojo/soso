//! Experimental encrypted-catalog leaf codec. Shares SosoFS logical keys
//! and permission semantics, not the legacy on-disk node/extent encoding.
//! A containing authenticated tree must verify each referenced record
//! before interpreting this payload. No mount, allocator or I/O here.

use alloc::{collections::{BTreeMap,BTreeSet},vec::Vec};
use crate::layout::{Key,InodePermissions,ITEM_PAYLOAD,DiskKey,FT_DIR,FT_FILE,FT_SYMLINK,
    KIND_INODE,KIND_DIRENT,KIND_EXTENT,NAME_MAX,SYMLINK_MAX,ROOT_INODE};
use block_dev::BLOCK_SIZE;

const MAGIC:&[u8;8]=b"SOSOEL01";
const HEADER:usize=16;
const ENTRY:usize=DiskKey::SIZE+ITEM_PAYLOAD;
pub const CAPACITY:usize=(BLOCK_SIZE-HEADER)/ENTRY;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Error { Invalid, NonCanonical }

/// One immutable encrypted record per logical 4 KiB extent item.
/// Slot numbering belongs to the independently pinned encrypted geometry.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct DataRef {
    pub slot:u64,
    pub generation:u64,
    pub digest:[u8;32],
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Value {
    Inode{file_type:u8,size:u64,mtime:u64,nlink:u32,permissions:InodePermissions},
    Dirent{child:u64,name:Vec<u8>},
    Extent(DataRef),
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Item {pub key:Key,pub value:Value}

fn valid_name(name:&[u8])->bool{
    !name.is_empty() && name.len()<=NAME_MAX
        && name!=b"." && name!=b".." && !name.contains(&0) && !name.contains(&b'/')
        && core::str::from_utf8(name).is_ok()
}

impl Item {
    fn encode(&self,geometry:u64,generation:u64)->Result<[u8;ENTRY],Error>{
        if self.key.inode==0 || generation==0 || geometry<4{return Err(Error::Invalid);}
        let mut out=[0;ENTRY];
        out[..8].copy_from_slice(&self.key.inode.to_le_bytes());
        out[8..16].copy_from_slice(&self.key.offset.to_le_bytes());
        out[16]=self.key.kind;
        let payload:&mut [u8;ITEM_PAYLOAD]=(&mut out[DiskKey::SIZE..]).try_into().unwrap();
        match &self.value {
            Value::Inode{file_type,size,mtime,nlink,permissions}=>{
                if self.key.kind!=KIND_INODE || self.key.offset!=0
                    || !matches!(*file_type,FT_DIR|FT_FILE|FT_SYMLINK) || *nlink==0
                    || (*file_type!=FT_FILE && *nlink!=1)
                    || (*file_type==FT_SYMLINK && (*size==0 || *size>SYMLINK_MAX as u64))
                    || (self.key.inode==ROOT_INODE && *file_type!=FT_DIR)
                {return Err(Error::Invalid);}
                payload[0]=*file_type;
                payload[1..5].copy_from_slice(&nlink.to_le_bytes());
                payload[8..16].copy_from_slice(&size.to_le_bytes());
                payload[16..24].copy_from_slice(&mtime.to_le_bytes());
                if !permissions.encode(payload){return Err(Error::Invalid);}
            },
            Value::Dirent{child,name}=>{
                if self.key.kind!=KIND_DIRENT || *child<=ROOT_INODE || !valid_name(name){
                    return Err(Error::Invalid);
                }
                // SosoFS uses linear probing of name_hash; the offset may
                // differ from the raw hash. The full namespace verifier
                // must check duplicate names and parent/child topology.
                payload[..8].copy_from_slice(&child.to_le_bytes());
                payload[8]=name.len() as u8;
                payload[16..16+name.len()].copy_from_slice(name);
            },
            Value::Extent(r)=>{
                if self.key.kind!=KIND_EXTENT || self.key.offset%BLOCK_SIZE as u64!=0
                    || self.key.offset.checked_add(BLOCK_SIZE as u64).is_none()
                    || r.slot<2 || r.slot>=geometry || r.generation==0
                    || r.generation>generation || r.digest==[0;32]
                {return Err(Error::Invalid);}
                payload[..8].copy_from_slice(&r.slot.to_le_bytes());
                payload[8..16].copy_from_slice(&r.generation.to_le_bytes());
                payload[16..48].copy_from_slice(&r.digest);
            },
        }
        Ok(out)
    }

    fn decode(bytes:&[u8],geometry:u64,generation:u64)->Result<Self,Error>{
        if bytes.len()!=ENTRY{return Err(Error::Invalid);}
        let key=Key{inode:u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            offset:u64::from_le_bytes(bytes[8..16].try_into().unwrap()),kind:bytes[16]};
        let p:&[u8;ITEM_PAYLOAD]=bytes[DiskKey::SIZE..].try_into().unwrap();
        let value=match key.kind {
            KIND_INODE=>Value::Inode{file_type:p[0],nlink:u32::from_le_bytes(p[1..5].try_into().unwrap()),
                size:u64::from_le_bytes(p[8..16].try_into().unwrap()),
                mtime:u64::from_le_bytes(p[16..24].try_into().unwrap()),
                permissions:InodePermissions::decode(p).ok_or(Error::Invalid)?},
            KIND_DIRENT=>Value::Dirent{child:u64::from_le_bytes(p[..8].try_into().unwrap()),
                name:p[16..16+p[8] as usize].to_vec()},
            KIND_EXTENT=>Value::Extent(DataRef{slot:u64::from_le_bytes(p[..8].try_into().unwrap()),
                generation:u64::from_le_bytes(p[8..16].try_into().unwrap()),
                digest:p[16..48].try_into().unwrap()}),
            _=>return Err(Error::Invalid),
        };
        let item=Self{key,value};
        if item.encode(geometry,generation)?.as_slice()!=bytes{return Err(Error::NonCanonical);}
        Ok(item)
    }
}

/// Encode one B+ leaf with the existing (inode, kind, offset) ordering.
/// The encrypted extent format replaces the legacy physical run and CRC
/// with an exact cryptographic reference; there is no legacy fallback.
pub fn encode_leaf(items:&[Item],geometry:u64,generation:u64)->Result<[u8;BLOCK_SIZE],Error>{
    if items.len()>CAPACITY || generation==0 || geometry<4{return Err(Error::Invalid);}
    let mut out=[0;BLOCK_SIZE];
    out[..8].copy_from_slice(MAGIC);
    out[8..10].copy_from_slice(&(items.len() as u16).to_le_bytes());
    let mut previous=None;
    for (i,item) in items.iter().enumerate(){
        if previous.is_some_and(|p|p>=item.key){return Err(Error::Invalid);}
        previous=Some(item.key);
        let start=HEADER+i*ENTRY;
        out[start..start+ENTRY].copy_from_slice(&item.encode(geometry,generation)?);
    }
    Ok(out)
}

pub fn decode_leaf(bytes:&[u8;BLOCK_SIZE],geometry:u64,generation:u64)->Result<Vec<Item>,Error>{
    if &bytes[..8]!=MAGIC{return Err(Error::Invalid);}
    let count=u16::from_le_bytes(bytes[8..10].try_into().unwrap()) as usize;
    if count>CAPACITY{return Err(Error::Invalid);}
    let mut out=Vec::with_capacity(count);
    for i in 0..count {
        let start=HEADER+i*ENTRY;
        out.push(Item::decode(&bytes[start..start+ENTRY],geometry,generation)?);
    }
    if &encode_leaf(&out,geometry,generation)?!=bytes{return Err(Error::NonCanonical);}
    Ok(out)
}

/// Audit the namespace represented by leaves supplied in authenticated
/// B+ order. Local leaf validation alone cannot detect missing inodes,
/// directory cycles, duplicate names or incorrect hard-link counts.
/// This does not read the extents or prove the B+ index itself.
pub fn validate_namespace(items:&[Item],geometry:u64,generation:u64,
    next_inode:u64)->Result<(),Error>
{
    if next_inode<=ROOT_INODE || generation==0 || geometry<4{return Err(Error::Invalid);}
    let mut inodes=BTreeMap::new();
    let mut names=BTreeSet::new();
    let mut children:BTreeMap<u64,Vec<u64>>=BTreeMap::new();
    let mut incoming:BTreeMap<u64,u32>=BTreeMap::new();
    let mut extents=BTreeSet::new();
    let mut slots=BTreeSet::new();
    let mut previous=None;
    for item in items{
        item.encode(geometry,generation)?;
        if previous.is_some_and(|p|p>=item.key) || item.key.inode>=next_inode{
            return Err(Error::Invalid);
        }
        previous=Some(item.key);
        if let Value::Inode{file_type,size,nlink,..}=&item.value{
            if inodes.insert(item.key.inode,(*file_type,*size,*nlink)).is_some(){
                return Err(Error::Invalid);
            }
        }
    }
    if !matches!(inodes.get(&ROOT_INODE),Some((FT_DIR,_,1))){
        return Err(Error::Invalid);
    }
    for item in items{
        let &(kind,size,_)=inodes.get(&item.key.inode).ok_or(Error::Invalid)?;
        match &item.value{
            Value::Inode{..}=>{},
            Value::Dirent{child,name}=>{
                if kind!=FT_DIR || !inodes.contains_key(child)
                    || !names.insert((item.key.inode,name.as_slice()))
                {return Err(Error::Invalid);}
                children.entry(item.key.inode).or_default().push(*child);
                let n=incoming.entry(*child).or_default();
                *n=n.checked_add(1).ok_or(Error::Invalid)?;
            },
            Value::Extent(r)=>{
                if !matches!(kind,FT_FILE|FT_SYMLINK) || item.key.offset>=size
                    || !slots.insert(r.slot) || !extents.insert((item.key.inode,item.key.offset))
                {return Err(Error::Invalid);}
            },
        }
    }
    for (&ino,&(kind,_,nlink)) in &inodes{
        let count=incoming.get(&ino).copied().unwrap_or(0);
        if ino==ROOT_INODE{
            if count!=0{return Err(Error::Invalid);}
        }else if count!=nlink{
            return Err(Error::Invalid);
        }
        if kind==FT_SYMLINK && !extents.contains(&(ino,0)){
            return Err(Error::Invalid);
        }
    }

    // Only directories can have children. Each non-root directory has
    // exactly one parent, so reachability also rules out disconnected
    // cycles. Regular files may have multiple links; sparse file holes
    // are valid and no contiguous physical allocation is assumed.
    let mut reached=BTreeSet::new();
    let mut pending=Vec::new();
    pending.push(ROOT_INODE);
    while let Some(ino)=pending.pop(){
        if !reached.insert(ino){continue;}
        if let Some(list)=children.get(&ino){pending.extend(list.iter().copied());}
    }
    if reached.len()!=inodes.len(){return Err(Error::Invalid);}
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn fixture()->Vec<Item>{
        let permissions=InodePermissions{uid:1000,gid:100,mode:0o640};
        vec![
            Item{key:Key::inode(1),value:Value::Inode{file_type:FT_DIR,size:0,mtime:7,nlink:1,
                permissions:InodePermissions{mode:0o755,..permissions}}},
            Item{key:Key{inode:1,kind:KIND_DIRENT,offset:crate::layout::name_hash(b"file")},
                value:Value::Dirent{child:2,name:b"file".to_vec()}},
            Item{key:Key::inode(2),value:Value::Inode{file_type:FT_FILE,size:17,mtime:9,nlink:1,permissions}},
            Item{key:Key{inode:2,kind:KIND_EXTENT,offset:0},
                value:Value::Extent(DataRef{slot:4,generation:1,digest:[8;32]})},
        ]
    }

    #[test]
    fn encrypted_catalog_leaf_preserves_permissions_names_and_exact_extent_digest(){
        let items=fixture();
        let bytes=encode_leaf(&items,32,2).unwrap();
        assert_eq!(decode_leaf(&bytes,32,2).unwrap(),items);
        for at in [0,10,HEADER+17,HEADER+DiskKey::SIZE+39,BLOCK_SIZE-1]{
            let mut changed=bytes;
            changed[at]^=1;
            assert!(decode_leaf(&changed,32,2).is_err());
        }
        assert!(decode_leaf(&bytes,32,0).is_err());
        assert!(decode_leaf(&bytes,4,2).is_err());
        let mut changed=items.clone();
        changed.swap(0,1);
        assert!(encode_leaf(&changed,32,2).is_err());
        let mut changed=items.clone();
        changed.insert(1,items[0].clone());
        assert!(encode_leaf(&changed,32,2).is_err());
        let mut changed=items.clone();
        changed[3].value=Value::Extent(DataRef{slot:4,generation:3,digest:[8;32]});
        assert!(encode_leaf(&changed,32,2).is_err());
        let mut changed=items.clone();
        changed[3].key.offset=1;
        assert!(encode_leaf(&changed,32,2).is_err());
    }

    #[test]
    fn encrypted_catalog_checks_cross_leaf_namespace_and_allocation_identity(){
        let items=fixture();
        assert!(validate_namespace(&items,32,2,3).is_ok());
        assert!(validate_namespace(&items,32,2,2).is_err());
        let mut missing=items.clone();
        missing.remove(2);
        assert!(validate_namespace(&missing,32,2,3).is_err());
        let mut wrong=items.clone();
        if let Value::Inode{nlink,..}=&mut wrong[2].value{*nlink=2;}
        assert!(validate_namespace(&wrong,32,2,3).is_err());
        let mut duplicate=items.clone();
        let mut alias=duplicate[1].clone();
        alias.key.offset+=1;
        duplicate.insert(2,alias);
        assert!(validate_namespace(&duplicate,32,2,3).is_err());
        let mut unreachable=items.clone();
        unreachable.remove(1);
        assert!(validate_namespace(&unreachable,32,2,3).is_err());
        let mut out_of_file=items.clone();
        out_of_file[3].key.offset=4096;
        assert!(validate_namespace(&out_of_file,32,2,3).is_err());

        // Valid hard link to a regular file, using the same inode and
        // extent, rather than a second alias of its physical block.
        let mut hardlink=items.clone();
        let mut alias=hardlink[1].clone();
        alias.key.offset=crate::layout::name_hash(b"other");
        alias.value=Value::Dirent{child:2,name:b"other".to_vec()};
        hardlink.push(alias);
        if let Value::Inode{nlink,..}=&mut hardlink[2].value{*nlink=2;}
        hardlink.sort_by_key(|i|i.key);
        assert!(validate_namespace(&hardlink,32,2,3).is_ok());
    }

    #[test]
    fn encrypted_catalog_rejects_ambiguous_names_and_permission_downgrade(){
        for name in [b"".as_slice(),b".",b"..",b"a/b",b"a\0b",&[255]]{
            let mut items=fixture();
            items[1].value=Value::Dirent{child:2,name:name.to_vec()};
            assert!(encode_leaf(&items,32,2).is_err());
        }
        let mut items=fixture();
        if let Value::Inode{permissions,..}=&mut items[2].value{permissions.mode=0x8000;}
        assert!(encode_leaf(&items,32,2).is_err());
        let mut items=fixture();
        if let Value::Inode{nlink,..}=&mut items[2].value{*nlink=0;}
        assert!(encode_leaf(&items,32,2).is_err());
    }
}
