//! Authenticated reference graph for the experimental encrypted layout.
//! Not the SosoFS B+ tree item encoding yet. The walker authenticates all
//! reachable records before a mount/allocator can use their information.
extern crate alloc;
use alloc::{collections::{BTreeMap,BTreeSet}, vec::Vec};
use crate::{block::{self, BlockContext, DataKey, Kind, RecordRef, RootCommitment},
    encrypted_storage::Storage, Error};
use block_dev::BlockDevice;

const NODE_MAGIC:&[u8;8]=b"SOSOEN01";
const BITMAP_MAGIC:&[u8;8]=b"SOSOEA01";
const HEADER:usize=16;
const ENTRY:usize=72;
pub const MAX_CHILDREN:usize=(block::PLAINTEXT_BYTES-HEADER)/ENTRY;
const BITMAP_HEADER:usize=32;
pub const BITS_PER_LEAF:u64=((block::PLAINTEXT_BYTES-BITMAP_HEADER)*8) as u64;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Child {
    pub kind:Kind,
    pub owner:u64,
    pub record:RecordRef,
}

impl Child {
    fn identity(self)->(u8,u64,u64) {(self.kind as u8,self.owner,self.record.logical)}
    fn validate(self,parent:Kind,geometry:u64,generation:u64)->Result<(),Error>{
        if self.record.physical<2 || self.record.physical>=geometry
            || self.record.generation==0 || self.record.generation>generation
            || self.record.digest==[0;32]
            || (self.kind==Kind::Data)!=(self.owner!=0)
            || (parent==Kind::Tree && self.kind==Kind::Bitmap)
            || (parent==Kind::Bitmap && self.kind!=Kind::Bitmap)
            || parent==Kind::Data
        {return Err(Error::InvalidContext);}
        Ok(())
    }
}

/// Encode a node of authenticated references. Level zero is permitted only
/// for tree nodes containing data references; higher levels contain tree
/// (or bitmap) child nodes, never direct data references.
pub fn encode_node(kind:Kind,level:u8,children:&[Child],geometry:u64,generation:u64)
    ->Result<[u8;block::PLAINTEXT_BYTES],Error>
{
    if children.len()>MAX_CHILDREN || kind==Kind::Data || (kind==Kind::Bitmap && level==0)
        || (level>0 && children.is_empty()) || level>32
    {return Err(Error::InvalidContext);}
    let mut out=[0;block::PLAINTEXT_BYTES];
    out[..8].copy_from_slice(NODE_MAGIC);
    out[8..10].copy_from_slice(&(children.len() as u16).to_le_bytes());
    out[10]=level;
    let mut previous=None;
    for (i,c) in children.iter().copied().enumerate(){
        c.validate(kind,geometry,generation)?;
        if (level==0 && c.kind!=Kind::Data) || (level>0 && c.kind!=kind)
            || previous.is_some_and(|p|p>=c.identity())
        {return Err(Error::InvalidContext);}
        previous=Some(c.identity());
        let start=HEADER+i*ENTRY;
        let b=&mut out[start..start+ENTRY];
        b[0]=c.kind as u8;
        b[8..16].copy_from_slice(&c.owner.to_le_bytes());
        b[16..24].copy_from_slice(&c.record.physical.to_le_bytes());
        b[24..32].copy_from_slice(&c.record.logical.to_le_bytes());
        b[32..40].copy_from_slice(&c.record.generation.to_le_bytes());
        b[40..72].copy_from_slice(&c.record.digest);
    }
    Ok(out)
}

fn decode_node(bytes:&[u8;block::PLAINTEXT_BYTES],kind:Kind,geometry:u64,generation:u64)
    ->Result<(u8,Vec<Child>),Error>
{
    if &bytes[..8]!=NODE_MAGIC {return Err(Error::InvalidEnvelope);}
    let count=u16::from_le_bytes(bytes[8..10].try_into().unwrap()) as usize;
    if count>MAX_CHILDREN {return Err(Error::InvalidEnvelope);}
    let level=bytes[10];
    let mut children=Vec::with_capacity(count);
    for i in 0..count {
        let start=HEADER+i*ENTRY;
        let b=&bytes[start..start+ENTRY];
        let k=match b[0]{1=>Kind::Data,2=>Kind::Tree,3=>Kind::Bitmap,
            _=>return Err(Error::InvalidEnvelope)};
        children.push(Child{kind:k,owner:u64::from_le_bytes(b[8..16].try_into().unwrap()),
            record:RecordRef{physical:u64::from_le_bytes(b[16..24].try_into().unwrap()),
                logical:u64::from_le_bytes(b[24..32].try_into().unwrap()),
                generation:u64::from_le_bytes(b[32..40].try_into().unwrap()),
                digest:b[40..72].try_into().unwrap()}});
    }
    if &encode_node(kind,level,&children,geometry,generation)?!=bytes {
        return Err(Error::InvalidEnvelope);
    }
    Ok((level,children))
}

/// Bitmap leaf covers one fixed range of record slots. All bits beyond
/// geometry and all reserved bytes are zero. Allocation is exact for this
/// initial format: roots 0/1 and every reachable record, no orphan space.
pub fn encode_bitmap_leaf(start:u64,geometry:u64,bits:&[u8])
    ->Result<[u8;block::PLAINTEXT_BYTES],Error>
{
    if start>=geometry || start%BITS_PER_LEAF!=0 {return Err(Error::InvalidContext);}
    let count=(geometry-start).min(BITS_PER_LEAF);
    let len=count.div_ceil(8) as usize;
    if bits.len()!=len {return Err(Error::InvalidContext);}
    if count%8!=0 && bits[len-1]>>(count%8)!=0 {return Err(Error::InvalidContext);}
    let mut out=[0;block::PLAINTEXT_BYTES];
    out[..8].copy_from_slice(BITMAP_MAGIC);
    out[8..16].copy_from_slice(&start.to_le_bytes());
    out[16..24].copy_from_slice(&count.to_le_bytes());
    out[BITMAP_HEADER..BITMAP_HEADER+len].copy_from_slice(bits);
    Ok(out)
}

fn decode_bitmap_leaf(bytes:&[u8;block::PLAINTEXT_BYTES],geometry:u64)
    ->Result<(u64,u64),Error>
{
    if &bytes[..8]!=BITMAP_MAGIC {return Err(Error::InvalidEnvelope);}
    let start=u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    let count=u64::from_le_bytes(bytes[16..24].try_into().unwrap());
    if start>=geometry || count!=(geometry-start).min(BITS_PER_LEAF) {
        return Err(Error::InvalidEnvelope);
    }
    let len=count.div_ceil(8) as usize;
    if &encode_bitmap_leaf(start,geometry,&bytes[BITMAP_HEADER..BITMAP_HEADER+len])?!=bytes {
        return Err(Error::InvalidEnvelope);
    }
    Ok((start,count))
}

/// Verified ownership for one exact generation. Does not expose plaintext
/// metadata. Until the allocator is connected, this is a read-only audit.
pub struct VerifiedGraph {
    root:RootCommitment,
    occupied:BTreeSet<u64>,
    references:BTreeMap<u64,Child>,
}

impl VerifiedGraph {
    pub fn root(&self)->RootCommitment{self.root}
    pub fn is_occupied(&self,slot:u64)->bool{self.occupied.contains(&slot)}
    pub fn occupied_slots(&self)->u64{self.occupied.len() as u64}
    pub fn free_records(&self)->u64{self.root.geometry-self.occupied_slots()}
    pub(crate) fn references(&self)->&BTreeMap<u64,Child>{&self.references}
}

struct Pending { child:Child, expected_level:Option<u8>, parent_generation:u64 }

/// The caller supplies the independently selected root (or authorized
/// prospective root). Verify every record and reject cycles, aliasing,
/// duplicate logical identity, future children, invalid node levels,
/// missing bitmap ranges and allocations that differ from reachability.
/// The explicit geometry limit bounds memory/work; no silent truncation.
pub fn verify<D:BlockDevice>(storage:&mut Storage<'_,D>,key:&DataKey,
    root:RootCommitment,max_slots:u64)->Result<VerifiedGraph,Error>
{
    root.encode()?;
    if !key.matches_root(root) || root.geometry!=storage.geometry().slots() || root.layout!=storage.geometry().layout()
        || root.geometry>max_slots {
        return Err(Error::InvalidContext);
    }
    let mut occupied=BTreeSet::new();
    occupied.insert(0);
    occupied.insert(1);
    let mut identity=BTreeSet::new();
    let mut references=BTreeMap::new();
    let mut bitmap=BTreeSet::new();
    let mut ranges=BTreeSet::new();
    let mut pending=Vec::new();
    for (kind,record) in [(Kind::Tree,root.tree),(Kind::Bitmap,root.bitmap)] {
        pending.push(Pending{child:Child{kind,owner:0,record},
            expected_level:None,parent_generation:root.generation});
    }
    while let Some(Pending{child:c,expected_level,parent_generation})=pending.pop() {
        let r=c.record;
        if r.physical<2 || r.physical>=root.geometry || r.generation==0
            || r.generation>parent_generation || r.digest==[0;32]
            || !occupied.insert(r.physical) || !identity.insert(c.identity())
        {return Err(Error::Authentication);}
        references.insert(r.physical,c);
        let context=BlockContext{device:root.device,key_epoch:root.key_epoch,
            generation:r.generation,physical:r.physical,owner:c.owner,logical:r.logical,kind:c.kind};
        let bytes=storage.read_record(r.physical)?;
        let plain=block::open_block(key,context,r.digest,&bytes)?;
        if c.kind==Kind::Data {
            if expected_level.is_some(){return Err(Error::InvalidEnvelope);}
            continue;
        }
        if c.kind==Kind::Bitmap && &plain[..8]==BITMAP_MAGIC {
            if expected_level.is_some_and(|l|l!=0){return Err(Error::InvalidEnvelope);}
            let (start,count)=decode_bitmap_leaf(&plain,root.geometry)?;
            if !ranges.insert(start){return Err(Error::Authentication);}
            for i in 0..count {
                if plain[BITMAP_HEADER+(i/8) as usize] & (1u8<<(i%8))!=0 {
                    bitmap.insert(start+i);
                }
            }
        } else {
            let (level,children)=decode_node(&plain,c.kind,root.geometry,r.generation)?;
            if expected_level.is_some_and(|l|l!=level){return Err(Error::InvalidEnvelope);}
            for child in children {
                let child_level=if child.kind==Kind::Data {None}
                    else {Some(level.checked_sub(1).ok_or(Error::InvalidContext)?)};
                // Bound pending references even for a graph of malicious
                // repeated children before they are visited.
                if pending.len() as u64>=root.geometry{return Err(Error::InvalidContext);}
                pending.push(Pending{child,expected_level:child_level,parent_generation:r.generation});
            }
        }
    }
    if ranges.len() as u64!=root.geometry.div_ceil(BITS_PER_LEAF)
        || bitmap!=occupied
    {return Err(Error::Authentication);}
    Ok(VerifiedGraph{root,occupied,references})
}
