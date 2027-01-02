//! Authenticated reference graph for the experimental encrypted layout.
//! Profile::Catalog also validates the SosoFS B+ index and namespace.
//! The walker authenticates all
//! reachable records before a mount/allocator can use their information.
extern crate alloc;
use alloc::{collections::{BTreeMap,BTreeSet}, vec::Vec};
use crate::{block::{self, BlockContext, DataKey, Kind, Profile, RecordRef, RootCommitment},
    encrypted_storage::Storage, Error};
use block_dev::BlockDevice;
use sosofs::{encrypted_catalog::{self,Item,Node,Value},layout::{Key,FT_SYMLINK}};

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
#[derive(PartialEq,Eq)]
pub struct VerifiedGraph {
    root:RootCommitment,
    occupied:BTreeSet<u64>,
    references:BTreeMap<u64,Child>,
    next_inode:Option<u64>,
    inodes:BTreeSet<u64>,
    /// Data records whose contents depend on their inode: file type and
    /// bytes in use for which the rest of the block was checked.
    tails:BTreeMap<u64,(u8,usize)>,
    /// Number of catalog items.
    items:usize,
}

impl VerifiedGraph {
    pub fn root(&self)->RootCommitment{self.root}
    pub fn is_occupied(&self,slot:u64)->bool{self.occupied.contains(&slot)}
    pub fn occupied_slots(&self)->u64{self.occupied.len() as u64}
    pub fn free_records(&self)->u64{self.root.geometry-self.occupied_slots()}
    pub(crate) fn references(&self)->&BTreeMap<u64,Child>{&self.references}
    pub(crate) fn occupied(&self)->&BTreeSet<u64>{&self.occupied}
    pub(crate) fn items(&self)->usize{self.items}
    pub fn next_inode(&self)->Option<u64>{self.next_inode}
    pub(crate) fn inodes(&self)->&BTreeSet<u64>{&self.inodes}
}

struct Pending {
    child:Child, expected_level:Option<u8>, parent_generation:u64,
    lower:Option<Key>,upper:Option<Key>,is_root:bool,
}

fn pending_ref(child:Child,expected_level:Option<u8>,parent_generation:u64)->Pending{
    Pending{child,expected_level,parent_generation,lower:None,upper:None,is_root:false}
}

fn catalog_error(_:encrypted_catalog::Error)->Error{Error::InvalidEnvelope}

/// The caller supplies the independently selected root (or authorized
/// prospective root). Verify every record and reject cycles, aliasing,
/// duplicate logical identity, future children, invalid node levels,
/// missing bitmap ranges and allocations that differ from reachability.
/// The explicit geometry limit bounds memory/work; no silent truncation.
pub fn verify<D:BlockDevice>(storage:&mut Storage<'_,D>,key:&DataKey,
    root:RootCommitment,max_slots:u64)->Result<VerifiedGraph,Error>
{
    verify_graph(storage,key,root,max_slots,None)
}

/// Verify the direct successor of an already verified graph. It makes the
/// same checks on the whole catalog as `verify`, but does not read again the
/// data records that both share: the reference is identical, digest
/// included, and every later read authenticates the record against it.
/// Damage to such a record shows up when it is read, or at the next mount.
pub(crate) fn verify_successor<D:BlockDevice>(storage:&mut Storage<'_,D>,key:&DataKey,
    root:RootCommitment,max_slots:u64,previous:&VerifiedGraph)->Result<VerifiedGraph,Error>
{
    previous.root.successor(root)?;
    verify_graph(storage,key,root,max_slots,Some(previous))
}

fn verify_graph<D:BlockDevice>(storage:&mut Storage<'_,D>,key:&DataKey,
    root:RootCommitment,max_slots:u64,previous:Option<&VerifiedGraph>)->Result<VerifiedGraph,Error>
{
    let known=|c:&Child|previous.is_some_and(|p|p.references.get(&c.record.physical)==Some(c));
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
    let mut catalog_items:Vec<Item>=Vec::new();
    let mut next_inode=None;
    for (kind,record) in [(Kind::Tree,root.tree),(Kind::Bitmap,root.bitmap)] {
        pending.push(Pending{child:Child{kind,owner:0,record},
            expected_level:None,parent_generation:root.generation,lower:None,upper:None,is_root:true});
    }
    while let Some(Pending{child:c,expected_level,parent_generation,lower,upper,is_root})=pending.pop() {
        let r=c.record;
        if r.physical<2 || r.physical>=root.geometry || r.generation==0
            || r.generation>parent_generation || r.digest==[0;32]
            || !occupied.insert(r.physical) || !identity.insert(c.identity())
        {return Err(Error::Authentication);}
        references.insert(r.physical,c);
        if c.kind==Kind::Data && known(&c) {
            if expected_level.is_some(){return Err(Error::InvalidEnvelope);}
            continue;
        }
        let context=BlockContext{device:root.device,key_epoch:root.key_epoch,
            generation:r.generation,physical:r.physical,owner:c.owner,logical:r.logical,kind:c.kind};
        let bytes=storage.read_record(r.physical)?;
        let plain=block::open_block(key,context,r.digest,&bytes)?;
        if c.kind==Kind::Data {
            if expected_level.is_some(){return Err(Error::InvalidEnvelope);}
            continue;
        }
        if c.kind==Kind::Tree && root.profile==Profile::Catalog {
            let (node,high_water)=encrypted_catalog::decode_node(&plain,root.geometry,r.generation,is_root)
                .map_err(catalog_error)?;
            if is_root {next_inode=high_water;}
            match node {
                Node::Leaf(items)=>{
                    if expected_level.is_some_and(|l|l!=0){return Err(Error::InvalidEnvelope);}
                    let first=items.first().ok_or(Error::InvalidEnvelope)?.key;
                    let last=items.last().ok_or(Error::InvalidEnvelope)?.key;
                    if lower.is_some_and(|k|first<=k) || upper.is_some_and(|k|last!=k)
                        || catalog_items.last().is_some_and(|i|i.key>=first)
                    {return Err(Error::Authentication);}
                    for item in &items{
                        if let Value::Extent(extent)=&item.value{
                            let child=Child{kind:Kind::Data,owner:item.key.inode,
                                record:RecordRef{physical:extent.slot,generation:extent.generation,
                                    logical:item.key.offset/block::PLAINTEXT_BYTES as u64,digest:extent.digest}};
                            if pending.len() as u64>=root.geometry{return Err(Error::InvalidContext);}
                            pending.push(pending_ref(child,None,r.generation));
                        }
                    }
                    catalog_items.extend(items);
                },
                Node::Branch{level,children}=>{
                    if expected_level.is_some_and(|l|l!=level)
                        || upper.is_some_and(|k|children.last().map(|c|c.upper)!=Some(k))
                        || lower.is_some_and(|k|children.first().is_none_or(|c|c.upper<=k))
                    {return Err(Error::Authentication);}
                    // Stack order is reversed to visit leaves in B+ order.
                    for (i,child) in children.iter().enumerate().rev(){
                        if pending.len() as u64>=root.geometry{return Err(Error::InvalidContext);}
                        let lower=if i==0{lower}else{Some(children[i-1].upper)};
                        pending.push(Pending{child:Child{kind:Kind::Tree,owner:0,
                            record:RecordRef{physical:child.record.slot,generation:child.record.generation,
                                logical:child.logical,digest:child.record.digest}},
                            expected_level:Some(level-1),parent_generation:r.generation,
                            lower,upper:Some(child.upper),is_root:false});
                    }
                },
            }
            continue;
        }
        if c.kind==Kind::Bitmap && &plain[..8]==BITMAP_MAGIC {
            if expected_level.is_some_and(|l|l!=0){return Err(Error::InvalidEnvelope);}
            let (start,count)=decode_bitmap_leaf(&plain,root.geometry)?;
            if !ranges.insert(start){return Err(Error::Authentication);}
            // The canonical codec already rejected trailing out-of-range
            // bits. Scan bytes and visit set bits only: sparse volumes
            // do not need an iteration for every unused record slot.
            let len=count.div_ceil(8) as usize;
            for (index,&byte) in plain[BITMAP_HEADER..BITMAP_HEADER+len].iter().enumerate(){
                let mut bits=byte;
                while bits!=0{
                    let bit=bits.trailing_zeros() as u64;
                    let slot=start+(index as u64)*8+bit;
                    bitmap.insert(slot);
                    bits&=bits-1;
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
                pending.push(pending_ref(child,child_level,r.generation));
            }
        }
    }
    if ranges.len() as u64!=root.geometry.div_ceil(BITS_PER_LEAF)
        || bitmap!=occupied
    {return Err(Error::Authentication);}
    let mut inodes=BTreeSet::new();
    let mut tails=BTreeMap::new();
    if root.profile==Profile::Catalog {
        encrypted_catalog::validate_namespace(&catalog_items,root.geometry,root.generation,
            next_inode.ok_or(Error::Authentication)?).map_err(catalog_error)?;
        let mut metadata=BTreeMap::new();
        for item in &catalog_items {
            if let Value::Inode{file_type,size,..}=&item.value{
                inodes.insert(item.key.inode);
                metadata.insert(item.key.inode,(*file_type,*size));
            }
        }
        // Verify the canonical last-block padding and symlink bytes after
        // the complete inode namespace has been validated. Avoid keeping
        // decrypted file contents in the graph or in long-lived buffers.
        for item in &catalog_items {
            if let Value::Extent(extent)=&item.value{
                let &(kind,size)=metadata.get(&item.key.inode).ok_or(Error::Authentication)?;
                let used=(size-item.key.offset).min(block::PLAINTEXT_BYTES as u64) as usize;
                if kind==FT_SYMLINK || used<block::PLAINTEXT_BYTES{
                    tails.insert(extent.slot,(kind,used));
                    // The same record may belong to a file of another size.
                    let child=references.get(&extent.slot).ok_or(Error::Authentication)?;
                    if known(child) && previous.is_some_and(|p|
                        p.tails.get(&extent.slot)==Some(&(kind,used))){continue;}
                    let bytes=storage.read_record(extent.slot)?;
                    let context=BlockContext{device:root.device,key_epoch:root.key_epoch,
                        generation:extent.generation,physical:extent.slot,owner:item.key.inode,
                        logical:item.key.offset/block::PLAINTEXT_BYTES as u64,kind:Kind::Data};
                    let plain=block::open_block(key,context,extent.digest,&bytes)?;
                    if plain[used..].iter().any(|&v|v!=0)
                        || (kind==FT_SYMLINK && (plain[..used].contains(&0)
                            || core::str::from_utf8(&plain[..used]).is_err()))
                    {return Err(Error::InvalidEnvelope);}
                }
            }
        }
    }
    Ok(VerifiedGraph{root,occupied,references,next_inode,inodes,tails,items:catalog_items.len()})
}
