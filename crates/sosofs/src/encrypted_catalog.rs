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
    /// Authenticated negative directory entry; has no inode or extent.
    Whiteout{name:Vec<u8>},
    /// A directory-local authenticated barrier to every lower layer.
    OpaqueDirectory,
    Extent(DataRef),
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Item {pub key:Key,pub value:Value}

/// Reserved catalog-only key. A pre-existing ordinary entry at this
/// offset is a conflict, never overwritten by opacity admission.
pub fn opaque_key(ino:u64)->Key{
    Key{inode:ino,kind:KIND_DIRENT,offset:u64::MAX}
}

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
            Value::OpaqueDirectory=>{
                if self.key!=opaque_key(self.key.inode){return Err(Error::Invalid);}
                // A zero child and a distinct tag are rejected by old
                // readers; do not encode opacity as ignored inode bits.
                payload[9]=2;
            },
            Value::Whiteout{name}=>{
                if self.key.kind!=KIND_DIRENT || !valid_name(name) || name.as_slice()==b".socker-ocultos"{
                    return Err(Error::Invalid);
                }
                // Child zero was invalid in the previous codec. The
                // explicit marker also prevents reinterpretation of a
                // malformed ordinary entry as a negative entry.
                payload[8]=name.len() as u8;
                payload[9]=1;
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
            KIND_DIRENT if p[..8]==[0;8] && p[9]==2=>Value::OpaqueDirectory,
            KIND_DIRENT if p[..8]==[0;8] && p[9]==1=>Value::Whiteout{
                name:p[16..16+p[8] as usize].to_vec()},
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

const BRANCH_MAGIC:&[u8;8]=b"SOSOEI01";
const BRANCH_ENTRY:usize=80;
pub const BRANCH_CAPACITY:usize=(BLOCK_SIZE-HEADER)/BRANCH_ENTRY;

/// Inclusive upper key bound and exact child record reference. Logical
/// node identity is independent from the physical slot chosen by CoW.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct BranchChild {
    pub upper:Key,
    pub logical:u64,
    pub record:DataRef,
}

pub fn encode_branch(level:u8,children:&[BranchChild],geometry:u64,generation:u64)
    ->Result<[u8;BLOCK_SIZE],Error>
{
    if level==0 || level>32 || children.is_empty() || children.len()>BRANCH_CAPACITY
        || geometry<4 || generation==0{return Err(Error::Invalid);}
    let mut out=[0;BLOCK_SIZE];
    out[..8].copy_from_slice(BRANCH_MAGIC);
    out[8..10].copy_from_slice(&(children.len() as u16).to_le_bytes());
    out[10]=level;
    let mut previous=None;
    let mut slots=BTreeSet::new();
    let mut logical=BTreeSet::new();
    for (i,c) in children.iter().enumerate(){
        if c.upper.inode==0 || !matches!(c.upper.kind,KIND_INODE|KIND_DIRENT|KIND_EXTENT)
            || previous.is_some_and(|p|p>=c.upper)
            || c.record.slot<2 || c.record.slot>=geometry || c.record.generation==0
            || c.record.generation>generation || c.record.digest==[0;32]
            || !slots.insert(c.record.slot) || !logical.insert(c.logical)
        {return Err(Error::Invalid);}
        previous=Some(c.upper);
        let start=HEADER+i*BRANCH_ENTRY;
        let b=&mut out[start..start+BRANCH_ENTRY];
        b[..8].copy_from_slice(&c.upper.inode.to_le_bytes());
        b[8..16].copy_from_slice(&c.upper.offset.to_le_bytes());
        b[16]=c.upper.kind;
        b[24..32].copy_from_slice(&c.logical.to_le_bytes());
        b[32..40].copy_from_slice(&c.record.slot.to_le_bytes());
        b[40..48].copy_from_slice(&c.record.generation.to_le_bytes());
        b[48..80].copy_from_slice(&c.record.digest);
    }
    Ok(out)
}

pub fn decode_branch(bytes:&[u8;BLOCK_SIZE],geometry:u64,generation:u64)
    ->Result<(u8,Vec<BranchChild>),Error>
{
    if &bytes[..8]!=BRANCH_MAGIC{return Err(Error::Invalid);}
    let count=u16::from_le_bytes(bytes[8..10].try_into().unwrap()) as usize;
    if count>BRANCH_CAPACITY{return Err(Error::Invalid);}
    let level=bytes[10];
    let mut children=Vec::with_capacity(count);
    for i in 0..count {
        let start=HEADER+i*BRANCH_ENTRY;
        let b=&bytes[start..start+BRANCH_ENTRY];
        children.push(BranchChild{
            upper:Key{inode:u64::from_le_bytes(b[..8].try_into().unwrap()),
                offset:u64::from_le_bytes(b[8..16].try_into().unwrap()),kind:b[16]},
            logical:u64::from_le_bytes(b[24..32].try_into().unwrap()),
            record:DataRef{slot:u64::from_le_bytes(b[32..40].try_into().unwrap()),
                generation:u64::from_le_bytes(b[40..48].try_into().unwrap()),
                digest:b[48..80].try_into().unwrap()},
        });
    }
    if &encode_branch(level,&children,geometry,generation)?!=bytes{return Err(Error::NonCanonical);}
    Ok((level,children))
}

/// The root's encrypted payload pins the inode allocation high-water
/// mark. Reserve its last eight bytes for next_inode; non-root nodes
/// retain the ordinary canonical zero padding. A full branch cannot
/// be used as root because its final entry overlaps this field.
pub const ROOT_BRANCH_CAPACITY:usize=(BLOCK_SIZE-HEADER-8)/BRANCH_ENTRY;

#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Node {
    Leaf(Vec<Item>),
    Branch{level:u8,children:Vec<BranchChild>},
}

fn encode_root_tail(mut bytes:[u8;BLOCK_SIZE],next_inode:u64)
    ->Result<[u8;BLOCK_SIZE],Error>
{
    if next_inode<=ROOT_INODE || bytes[BLOCK_SIZE-8..]!=[0;8]{
        return Err(Error::Invalid);
    }
    bytes[BLOCK_SIZE-8..].copy_from_slice(&next_inode.to_le_bytes());
    Ok(bytes)
}

pub fn encode_root_leaf(items:&[Item],geometry:u64,generation:u64,next_inode:u64)
    ->Result<[u8;BLOCK_SIZE],Error>
{
    encode_root_tail(encode_leaf(items,geometry,generation)?,next_inode)
}

pub fn encode_root_branch(level:u8,children:&[BranchChild],geometry:u64,generation:u64,
    next_inode:u64)->Result<[u8;BLOCK_SIZE],Error>
{
    if children.len()>ROOT_BRANCH_CAPACITY{return Err(Error::Invalid);}
    encode_root_tail(encode_branch(level,children,geometry,generation)?,next_inode)
}

/// Decode exactly one profile-selected catalog node. Root/non-root is
/// determined by the authenticated traversal, not by inspecting padding.
pub fn decode_node(bytes:&[u8;BLOCK_SIZE],geometry:u64,generation:u64,is_root:bool)
    ->Result<(Node,Option<u64>),Error>
{
    let mut normalized=*bytes;
    let next_inode=if is_root{
        let n=u64::from_le_bytes(bytes[BLOCK_SIZE-8..].try_into().unwrap());
        if n<=ROOT_INODE{return Err(Error::Invalid);}
        normalized[BLOCK_SIZE-8..].fill(0);
        Some(n)
    }else{None};
    let node=if &bytes[..8]==MAGIC{
        Node::Leaf(decode_leaf(&normalized,geometry,generation)?)
    }else if &bytes[..8]==BRANCH_MAGIC{
        let (level,children)=decode_branch(&normalized,geometry,generation)?;
        if is_root && children.len()>ROOT_BRANCH_CAPACITY{return Err(Error::Invalid);}
        Node::Branch{level,children}
    }else{return Err(Error::Invalid);};
    Ok((node,next_inode))
}

/// Lookup routing is valid only after authenticating the branch and
/// validating that each child's actual maximum key equals its bound.
/// The caller must enforce disjoint, ordered child ranges recursively.
pub fn route_branch(children:&[BranchChild],key:Key)->Option<BranchChild>{
    children.iter().find(|c|key<=c.upper).copied()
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
            Value::OpaqueDirectory=>{
                if kind!=FT_DIR{return Err(Error::Invalid);}
            },
            Value::Whiteout{name}=>{
                if kind!=FT_DIR || !names.insert((item.key.inode,name.as_slice())){
                    return Err(Error::Invalid);
                }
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
    fn encrypted_catalog_opacity_is_canonical_and_directory_local(){
        let mut items=fixture();
        items.push(Item{key:opaque_key(1),value:Value::OpaqueDirectory});
        items.sort_by_key(|i|i.key);
        assert!(validate_namespace(&items,32,2,3).is_ok());
        let bytes=encode_leaf(&items,32,2).unwrap();
        assert_eq!(decode_leaf(&bytes,32,2).unwrap(),items);
        let i=items.iter().position(|i|i.value==Value::OpaqueDirectory).unwrap();
        for offset in [0,8,9,10,16]{
            let mut bad=bytes;
            bad[HEADER+i*ENTRY+DiskKey::SIZE+offset]^=1;
            assert!(decode_leaf(&bad,32,2).is_err());
        }
        let mut wrong=items.clone();
        wrong[i].key=opaque_key(2);
        wrong.sort_by_key(|i|i.key);
        assert!(validate_namespace(&wrong,32,2,3).is_err());
        let mut wrong=items.clone();
        wrong[i].key.offset-=1;
        wrong.sort_by_key(|i|i.key);
        assert!(encode_leaf(&wrong,32,2).is_err());
    }

    #[test]
    fn encrypted_catalog_whiteout_is_canonical_and_has_no_inode(){
        let mut items=fixture();
        items.truncate(2);
        items[1].value=Value::Whiteout{name:b"file".to_vec()};
        assert!(validate_namespace(&items,32,2,3).is_ok());
        let bytes=encode_leaf(&items,32,2).unwrap();
        assert_eq!(decode_leaf(&bytes,32,2).unwrap(),items);
        let mut bad=bytes;
        bad[HEADER+ENTRY+DiskKey::SIZE+9]=0;
        assert!(decode_leaf(&bad,32,2).is_err());
        let mut duplicate=items[1].clone();duplicate.key.offset+=1;
        items.push(duplicate);
        assert!(validate_namespace(&items,32,2,3).is_err());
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
    fn encrypted_catalog_root_binds_inode_high_water_mark(){
        let items=fixture();
        let bytes=encode_root_leaf(&items,32,2,3).unwrap();
        assert_eq!(decode_node(&bytes,32,2,true).unwrap(),(Node::Leaf(items.clone()),Some(3)));
        assert!(decode_node(&bytes,32,2,false).is_err());
        assert!(decode_node(&encode_leaf(&items,32,2).unwrap(),32,2,true).is_err());
        assert!(encode_root_leaf(&items,32,2,1).is_err());
        let child=BranchChild{upper:items.last().unwrap().key,logical:1,
            record:DataRef{slot:4,generation:1,digest:[3;32]}};
        let bytes=encode_root_branch(1,&[child],32,2,3).unwrap();
        assert_eq!(decode_node(&bytes,32,2,true).unwrap(),
            (Node::Branch{level:1,children:vec![child]},Some(3)));
        assert!(decode_node(&bytes,32,2,false).is_err());
    }

    #[test]
    fn encrypted_catalog_branch_binds_ordered_ranges_and_child_records(){
        let children=[
            BranchChild{upper:Key::inode(2),logical:1,
                record:DataRef{slot:4,generation:1,digest:[3;32]}},
            BranchChild{upper:Key{inode:2,kind:KIND_EXTENT,offset:4096},logical:2,
                record:DataRef{slot:5,generation:2,digest:[4;32]}},
        ];
        let bytes=encode_branch(1,&children,32,2).unwrap();
        let (level,decoded)=decode_branch(&bytes,32,2).unwrap();
        assert_eq!(level,1);
        assert_eq!(decoded.as_slice(),&children);
        assert_eq!(route_branch(&decoded,Key::inode(1)),Some(children[0]));
        assert_eq!(route_branch(&decoded,Key{inode:2,kind:KIND_EXTENT,offset:0}),Some(children[1]));
        assert_eq!(route_branch(&decoded,Key::inode(3)),None);
        assert!(encode_branch(0,&children,32,2).is_err());
        assert!(encode_branch(1,&children,32,1).is_err());
        assert!(encode_branch(1,&[children[1],children[0]],32,2).is_err());
        let alias=BranchChild{record:children[0].record,..children[1]};
        assert!(encode_branch(1,&[children[0],alias],32,2).is_err());
        let mut bad=bytes;
        bad[HEADER+17]=1;
        assert!(decode_branch(&bad,32,2).is_err());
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
