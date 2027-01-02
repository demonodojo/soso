//! Experimental encrypted volume layout, deliberately incompatible with
//! v11/v12. Never mount or format this through the existing SosoFS driver.
//! E1 uses exclusive pairs; E2 uses immutable 29-record groups with a
//! shared tag block. No writes to any group reachable from a live root.
extern crate alloc;
use alloc::{collections::{BTreeMap,BTreeSet},vec::Vec};
use super::{block::{self, journal::{Journal,RootAuthority,RootStorage}, BlockContext,
    DataKey, Layout, Profile, RecordRef, RootCommitment, RootPin, SelectedRoot},
    encrypted_graph::{self,Child,VerifiedGraph}, digest, Error};
use block_dev::{Block, BlockDevice, BLOCK_SIZE};
use sosofs::{encrypted_catalog::{self,Item,Node,Value},layout::{self,Key}};

mod catalog_write;
mod bitmap_tree;
pub mod pooled;
pub mod read_view;

pub const MAGIC: &[u8;8] = b"SOSOFSE1";
pub const PACKED_MAGIC: &[u8;8] = b"SOSOFSE2";
pub const CATALOG_PAIRS_MAGIC: &[u8;8] = b"SOSOFSE3";
pub const CATALOG_PACKED_MAGIC: &[u8;8] = b"SOSOFSE4";
pub const BLOCKS_PER_RECORD: u64 = 2;
pub const RECORDS_PER_GROUP:u64=29;
pub const GROUP_BLOCKS:u64=30;
const TAG_MAGIC:&[u8;8]=b"SOSOET02";
const TAG_HEADER:usize=16;
const TAG_BYTES:usize=block::RECORD_BYTES-block::PLAINTEXT_BYTES;
const ROOT_END: usize = 8 + block::ROOT_BYTES;

/// Geometry is expressed in record-slot identifiers, not device LBAs:
/// 0/1 are root slots; the authenticated layout maps other slots to pairs
/// or a packed group with one sidecar.
/// All addresses are relative to an already isolated volume device.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Geometry {
    blocks: u64,
    slots: u64,
    layout:Layout,
}

/// Capacity accounting in physical blocks, with roots and stranded group
/// holes reported separately. Logical free slots are not a promise of
/// allocatable space, and committed groups cannot fund a CoW transaction.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Capacity {
    pub root_blocks:u64,
    pub live_records:u64,
    pub occupied_physical_blocks:u64,
    pub stranded_records:u64,
    pub allocatable_records:u64,
    pub allocatable_physical_blocks:u64,
}

/// A transaction-local allocation plan, not a persistent capacity
/// reservation. All counts are physical 4 KiB blocks, including tags.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct AllocationPlan {
    pub slots:Vec<u64>,
    pub new_physical_blocks:u64,
    pub remaining_physical_blocks:u64,
}

impl Geometry {
    pub fn new(blocks:u64)->Result<Self,Error> {Self::with_layout(blocks,Layout::Pairs)}
    pub fn with_layout(blocks:u64,layout:Layout)->Result<Self,Error>{
        let slots=match layout {
            Layout::Pairs=>{
                if blocks<6 || blocks%2!=0{return Err(Error::InvalidContext);}
                2+(blocks-2)/2
            },
            Layout::Packed=>{
                if blocks<2+GROUP_BLOCKS || (blocks-2)%GROUP_BLOCKS!=0 {
                    return Err(Error::InvalidContext);
                }
                2+((blocks-2)/GROUP_BLOCKS)*RECORDS_PER_GROUP
            }
        };
        Ok(Self{blocks,slots,layout})
    }
    pub fn layout(self)->Layout{self.layout}
    pub fn physical_blocks(self)->u64 {self.blocks}
    pub fn slots(self)->u64 {self.slots}
    pub fn record_capacity(self)->u64 {self.slots-2}
    pub fn group(self,slot:u64)->Result<u64,Error>{
        if slot<2 || slot>=self.slots{return Err(Error::InvalidContext);}
        Ok((slot-2)/match self.layout{Layout::Pairs=>1,Layout::Packed=>RECORDS_PER_GROUP})
    }
    pub fn record_start(self,slot:u64)->Result<u64,Error>{
        let group=self.group(slot)?;
        match self.layout{
            Layout::Pairs=>Ok(2+2*group),
            Layout::Packed=>Ok(2+GROUP_BLOCKS*group+(slot-2)%RECORDS_PER_GROUP),
        }
    }
    fn sidecar(self,group:u64)->Result<u64,Error>{
        if self.layout!=Layout::Packed || group>=(self.blocks-2)/GROUP_BLOCKS{
            return Err(Error::InvalidContext);
        }
        Ok(2+GROUP_BLOCKS*group+RECORDS_PER_GROUP)
    }
    pub fn physical_cost(self,records:u64)->Result<u64,Error>{
        if records>self.record_capacity(){return Err(Error::InvalidContext);}
        // Minimum physical cost for densely packed *new* groups. Existing
        // live groups with holes are not available to the allocator.
        match self.layout {
            Layout::Pairs=>Ok(records*2),
            Layout::Packed=>Ok(records.div_ceil(RECORDS_PER_GROUP)*GROUP_BLOCKS),
        }
    }
    pub fn capacity(self,graph:&VerifiedGraph)->Result<Capacity,Error>{
        if graph.root().geometry!=self.slots || graph.root().layout!=self.layout {
            return Err(Error::InvalidContext);
        }
        let mut live=alloc::collections::BTreeSet::new();
        for &slot in graph.references().keys(){live.insert(self.group(slot)?);}
        let groups=live.len() as u64;
        let (per,physical)=match self.layout{Layout::Pairs=>(1,2),Layout::Packed=>(RECORDS_PER_GROUP,GROUP_BLOCKS)};
        let live_records=graph.references().len() as u64;
        let occupied_records=groups*per;
        let occupied_physical_blocks=groups*physical;
        Ok(Capacity {
            root_blocks:2,live_records,occupied_physical_blocks,
            stranded_records:occupied_records-live_records,
            allocatable_records:self.record_capacity()-occupied_records,
            allocatable_physical_blocks:self.blocks-2-occupied_physical_blocks,
        })
    }
    pub fn available_records(self,graph:&VerifiedGraph)->Result<u64,Error>{
        Ok(self.capacity(graph)?.allocatable_records)
    }

}

fn read_fresh(device:&mut impl BlockDevice, block:u64)->Result<Block,Error> {
    device.invalidate_block(block);
    let mut bytes=[0;BLOCK_SIZE];
    device.read_block(block,&mut bytes).map_err(|_|Error::InvalidEnvelope)?;
    // A caching device must actually honour invalidation.
    if device.last_read_cached() {return Err(Error::Authentication);}
    Ok(bytes)
}

fn magic(layout:Layout,profile:Profile)->&'static [u8;8]{
    match (layout,profile){
        (Layout::Pairs,Profile::Graph)=>MAGIC,
        (Layout::Packed,Profile::Graph)=>PACKED_MAGIC,
        (Layout::Pairs,Profile::Catalog)=>CATALOG_PAIRS_MAGIC,
        (Layout::Packed,Profile::Catalog)=>CATALOG_PACKED_MAGIC,
    }
}
fn root_bytes(bytes:&Block)->Result<[u8;block::ROOT_BYTES],Error> {
    let layout=Layout::decode(bytes[18])?;
    let profile=Profile::decode(bytes[19])?;
    if &bytes[..8]!=magic(layout,profile) || bytes[ROOT_END..].iter().any(|&v|v!=0) {
        return Err(Error::InvalidEnvelope);
    }
    Ok(bytes[8..ROOT_END].try_into().unwrap())
}

fn wrap_root(bytes:&[u8;block::ROOT_BYTES])->Block {
    let mut out=[0;BLOCK_SIZE];
    out[..8].copy_from_slice(magic(Layout::decode(bytes[10]).expect("canonical root"),Profile::decode(bytes[11]).expect("canonical root")));
    out[8..ROOT_END].copy_from_slice(bytes);
    out
}

/// Independently provisioned identity and geometry for a brand new
/// encrypted catalog volume. Never derive this request from a disk scan.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct GenesisRequest {
    pub device:[u8;16],
    pub binding:[u8;32],
    pub key_epoch:u64,
    pub layout:Layout,
    pub physical_blocks:u64,
}

/// An independently authenticated authority must distinguish a
/// preauthorized unused identity from a missing/lost/corrupt state.
/// Both methods require the same exclusive maintenance lease as normal
/// CAS. A successful initialize consumes the authorization durably.
/// Errors may be ambiguous: recover the authoritative state, never retry
/// based on disk contents or infer that a missing pin means "new volume".
pub trait GenesisAuthority:RootAuthority {
    fn authorize_empty(&mut self,request:GenesisRequest)->Result<(),Error>;
    /// Explicit genesis recovery requires independently distinguishing
    /// the authorized unused state from a selected root. Old providers
    /// do not gain that capability merely by failing current().
    fn recover_genesis(&mut self,_request:GenesisRequest)->Result<Option<RootPin>,Error>{
        Err(Error::Authentication)
    }
    fn genesis_floor(&mut self,_request:GenesisRequest)->Result<u64,Error>{Err(Error::Authentication)}
    fn initialize(&mut self,request:GenesisRequest,pin:RootPin)->Result<(),Error>;
}

// Seal once: a recovery plan must preserve these exact random ciphertexts,
// not derive deterministic salts or repeat encryption after interruption.
fn prepare_catalog_genesis(key:&DataKey,request:GenesisRequest,max_slots:u64,
    permissions:layout::InodePermissions)
    ->Result<(Geometry,RootCommitment,RootPin,[u8;block::RECORD_BYTES],
        Vec<(u64,[u8;block::RECORD_BYTES])>),Error>{
    let geometry=Geometry::with_layout(request.physical_blocks,request.layout)?;
    let bitmap_count=bitmap_tree::node_count(geometry.slots())?;
    let records=1u64.checked_add(u64::try_from(bitmap_count).map_err(|_|Error::InvalidContext)?)
        .ok_or(Error::InvalidContext)?;
    if geometry.slots()>max_slots
        || geometry.physical_cost(records)?.checked_mul(2).and_then(|n|n.checked_add(2))
            .is_none_or(|n|n>geometry.physical_blocks())
    {return Err(Error::InvalidContext);}
    let root_item=Item{key:Key::inode(layout::ROOT_INODE),value:Value::Inode{
        file_type:layout::FT_DIR,size:0,mtime:0,nlink:1,permissions}};
    let tree_plain=encrypted_catalog::encode_root_leaf(&[root_item],geometry.slots(),1,2)
        .map_err(|_|Error::InvalidContext)?;
    let context=|kind,physical,logical|BlockContext{device:request.device,key_epoch:request.key_epoch,
        generation:1,physical,owner:0,logical,kind};
    let tree_bytes=block::seal_block(key,context(block::Kind::Tree,2,0),&tree_plain)?;
    let bitmap_slots:Vec<u64>=(3..3+bitmap_count as u64).collect();
    let occupied:BTreeSet<u64>=(0..2+records).collect();
    let mut bitmap_records=Vec::new();
    bitmap_records.try_reserve_exact(bitmap_count).map_err(|_|Error::InvalidContext)?;
    let bitmap=bitmap_tree::build(geometry.slots(),1,&occupied,&bitmap_slots,|physical,logical,plain|{
        let bytes=block::seal_block(key,context(block::Kind::Bitmap,physical,logical),plain)?;
        let record=RecordRef{physical,logical,generation:1,digest:digest(&bytes)};
        bitmap_records.push((physical,bytes));
        Ok(record)
    })?;
    let root=RootCommitment{layout:request.layout,profile:Profile::Catalog,
        device:request.device,binding:request.binding,key_epoch:request.key_epoch,
        generation:1,geometry:geometry.slots(),previous:[0;32],
        tree:RecordRef{physical:2,logical:0,generation:1,digest:digest(&tree_bytes)},
        bitmap};
    if !key.matches_root(root){return Err(Error::Authentication);}
    let bytes=root.encode()?;
    let pin=RootPin{device:root.device,binding:root.binding,key_epoch:root.key_epoch,
        generation:1,digest:digest(&bytes)};
    Ok((geometry,root,pin,tree_bytes,bitmap_records))
}

/// Explicit offline genesis on a completely zeroed, exclusively owned
/// volume. The independent provider, not the disk, authorizes creation.
/// The bitmap includes its own complete preplanned multilevel index.
/// No implicit formatting or retry.
/// A partial creation with no committed authority requires separate,
/// explicitly authorized recovery; this function rejects nonzero media.
pub fn provision_empty_catalog<D:BlockDevice,A:GenesisAuthority>(
    device:&mut D,authority:&mut A,key:&DataKey,request:GenesisRequest,
    max_slots:u64,permissions:layout::InodePermissions,
)->Result<RootPin,Error>{
    if device.block_count()!=request.physical_blocks{return Err(Error::InvalidContext);}
    let (geometry,root,pin,tree_bytes,bitmap_records)=prepare_catalog_genesis(key,request,max_slots,permissions)?;
    let records=1u64.checked_add(u64::try_from(bitmap_records.len()).map_err(|_|Error::InvalidContext)?)
        .ok_or(Error::InvalidContext)?;
    let bytes=root.encode()?;
    authority.authorize_empty(request)?;
    let floor=authority.genesis_floor(request)?;
    if floor>geometry.physical_blocks()-2-geometry.physical_cost(records)?{
        return Err(Error::InvalidContext);
    }

    // No writes until every block is known zero; a zero superblock alone
    // is not evidence that the volume is safe to initialize.
    for physical in 0..geometry.physical_blocks(){
        if read_fresh(device,physical)?.iter().any(|&v|v!=0){
            return Err(Error::Authentication);
        }
    }
    authority.authorize_empty(request)?;
    if authority.genesis_floor(request)?!=floor{return Err(Error::Authentication);}
    if device.block_count()!=geometry.physical_blocks(){return Err(Error::Authentication);}
    // First persist an incompatible marker in the inactive root slot.
    // Even an interrupted genesis must not invite legacy auto-format.
    let mut fence=[0;BLOCK_SIZE];
    fence[..8].copy_from_slice(magic(request.layout,Profile::Catalog));
    device.write_block(1,&fence).map_err(|_|Error::Authentication)?;
    device.flush().map_err(|_|Error::Authentication)?;
    if read_fresh(device,1)?!=fence{return Err(Error::Authentication);}

    // A provisional adapter never escapes this function. Stage only the
    // planned records in the verified blank geometry.
    let mut storage=Storage{device,geometry,fenced:false,active:root,active_pin:pin,
        root_staged:false,sequence_admitted:false,staged:BTreeMap::new(),sidecars:BTreeMap::new(),group:Default::default(),
        #[cfg(test)]
        compare_plans:true};
    storage.stage_record(2,&tree_bytes)?;
    for (slot,bytes) in &bitmap_records{storage.stage_record(*slot,bytes)?;}
    storage.flush_records()?;
    encrypted_graph::verify(&mut storage,key,root,max_slots)?;
    let wrapped=wrap_root(&bytes);
    storage.device.write_block(0,&wrapped).map_err(|_|Error::Authentication)?;
    storage.device.flush().map_err(|_|Error::Authentication)?;
    if read_fresh(storage.device,0)?!=wrapped{return Err(Error::Authentication);}
    // The disk candidate is complete before the one-shot external commit.
    // No recovery chooses it solely because it is present on disk.
    authority.initialize(request,pin)?;
    if authority.current()?!=pin{return Err(Error::Authentication);}
    let mut reopened=Storage::attach_current(storage.device,authority)?;
    reopened.verify_current(key,max_slots)?;
    Ok(pin)
}

// Sparse private workspace: only sealed records, sidecars and root
// markers are retained. The plan never contains a plaintext key or seed.
struct GenesisPages{blocks:u64,pages:Vec<(u64,Block)>}
impl BlockDevice for GenesisPages{
    fn block_count(&self)->u64{self.blocks}
    fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),block_dev::BlockError>{
        if n>=self.blocks{return Err(block_dev::BlockError::OutOfRange);}
        match self.pages.binary_search_by_key(&n,|(at,_)|*at){
            Ok(i)=>*out=self.pages[i].1,
            Err(_)=>out.fill(0),
        }
        Ok(())
    }
    fn write_block(&mut self,n:u64,bytes:&Block)->Result<(),block_dev::BlockError>{
        if n>=self.blocks{return Err(block_dev::BlockError::OutOfRange);}
        match self.pages.binary_search_by_key(&n,|(at,_)|*at){
            Ok(i)=>self.pages[i].1=*bytes,
            Err(i)=>{
                self.pages.try_reserve(1).map_err(|_|block_dev::BlockError::Io)?;
                self.pages.insert(i,(n,*bytes));
            },
        }
        Ok(())
    }
    fn flush(&mut self)->Result<(),block_dev::BlockError>{Ok(())}
}

/// Exact, persistible ciphertext candidate for an independently authorized
/// empty catalog. The caller must durably retain the encoded plan and its
/// authenticated commitment BEFORE changing any target block or NV index.
/// No plaintext key material is exported. Recovery does not reseal.
pub struct CatalogGenesisPlan{image:GenesisPages}
impl CatalogGenesisPlan{
    pub fn prepare(key:&DataKey,request:GenesisRequest,max_slots:u64,
        permissions:layout::InodePermissions)->Result<Self,Error>{
        let (geometry,root,pin,tree,bitmap)=prepare_catalog_genesis(key,request,max_slots,permissions)?;
        let mut image=GenesisPages{blocks:request.physical_blocks,pages:Vec::new()};
        let mut fence=[0;BLOCK_SIZE];
        fence[..8].copy_from_slice(magic(request.layout,Profile::Catalog));
        image.write_block(1,&fence).map_err(|_|Error::InvalidContext)?;
        {
            let mut storage=Storage{device:&mut image,geometry,fenced:false,active:root,active_pin:pin,
                root_staged:false,sequence_admitted:false,staged:BTreeMap::new(),sidecars:BTreeMap::new(),group:Default::default(),
                #[cfg(test)]
                compare_plans:true};
            storage.stage_record(2,&tree)?;
            for (slot,bytes) in &bitmap{storage.stage_record(*slot,bytes)?;}
            storage.flush_records()?;
            encrypted_graph::verify(&mut storage,key,root,max_slots)?;
        }
        image.write_block(0,&wrap_root(&root.encode()?)).map_err(|_|Error::InvalidContext)?;
        Ok(Self{image})
    }

    /// Canonical SOSOGP01: geometry and ordered (physical, full-page)
    /// entries. Unlisted pages are zero. No pointer or allocation ID
    /// from this encoding conveys authority.
    pub fn encode(&self)->Result<Vec<u8>,Error>{
        let entry=8+BLOCK_SIZE;
        let size=self.image.pages.len().checked_mul(entry).and_then(|n|n.checked_add(24))
            .ok_or(Error::InvalidContext)?;
        let mut out=Vec::new();
        out.try_reserve_exact(size).map_err(|_|Error::InvalidContext)?;
        out.extend_from_slice(b"SOSOGP01");
        out.extend_from_slice(&self.image.blocks.to_le_bytes());
        out.extend_from_slice(&u64::try_from(self.image.pages.len()).map_err(|_|Error::InvalidContext)?.to_le_bytes());
        for (n,bytes) in &self.image.pages{
            out.extend_from_slice(&n.to_le_bytes());out.extend_from_slice(bytes);
        }
        Ok(out)
    }
    pub fn commitment(&self)->Result<[u8;32],Error>{Ok(digest(&self.encode()?))}

    /// Authenticate all bytes before decoding any entries or trusting
    /// their addresses. The expected digest comes from independent
    /// provisioning, never from the file or device being recovered.
    pub fn decode(bytes:&[u8],authorized:[u8;32])->Result<Self,Error>{
        if authorized==[0;32] || digest(bytes)!=authorized || bytes.len()<24 ||
            &bytes[..8]!=b"SOSOGP01"{return Err(Error::Authentication);}
        let blocks=u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let count=u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let entry=8+BLOCK_SIZE;
        let n=usize::try_from(count).map_err(|_|Error::InvalidContext)?;
        if count>blocks || n.checked_mul(entry).and_then(|v|v.checked_add(24))!=Some(bytes.len()){
            return Err(Error::InvalidEnvelope);
        }
        let mut pages=Vec::new();
        pages.try_reserve_exact(n).map_err(|_|Error::InvalidContext)?;
        let mut previous=None;
        for chunk in bytes[24..].chunks_exact(entry){
            let address=u64::from_le_bytes(chunk[..8].try_into().unwrap());
            if address>=blocks || previous.is_some_and(|p|address<=p){return Err(Error::InvalidEnvelope);}
            pages.push((address,chunk[8..].try_into().unwrap()));
            previous=Some(address);
        }
        Ok(Self{image:GenesisPages{blocks,pages}})
    }

    /// Validate the complete empty graph, exact root permissions and
    /// exact set of physical pages before the first target write.
    fn verify(&mut self,key:&DataKey,request:GenesisRequest,max_slots:u64,
        permissions:layout::InodePermissions)->Result<(RootPin,Geometry,u64),Error>{
        let geometry=Geometry::with_layout(request.physical_blocks,request.layout)?;
        if self.image.blocks!=request.physical_blocks || geometry.slots()>max_slots{
            return Err(Error::InvalidContext);
        }
        let bytes=root_bytes(&read_fresh(&mut self.image,0)?)?;
        let root=RootCommitment::decode(&bytes)?;
        if root.layout!=request.layout || root.profile!=Profile::Catalog ||
            root.device!=request.device || root.binding!=request.binding || root.key_epoch!=request.key_epoch ||
            root.generation!=1 || root.previous!=[0;32] || root.geometry!=geometry.slots() ||
            root.tree.physical!=2 || root.tree.logical!=0 || !key.matches_root(root){
            return Err(Error::Authentication);
        }
        let pin=RootPin{device:root.device,binding:root.binding,key_epoch:root.key_epoch,
            generation:1,digest:digest(&bytes)};
        let mut fence=[0;BLOCK_SIZE];fence[..8].copy_from_slice(magic(request.layout,Profile::Catalog));
        if read_fresh(&mut self.image,1)?!=fence{return Err(Error::Authentication);}
        let mut expected=BTreeSet::new();expected.insert(0);expected.insert(1);
        let records={
            let mut storage=Storage::attach(&mut self.image,pin)?;
            let graph=storage.verify_current(key,max_slots)?;
            let bitmap_count=bitmap_tree::node_count(geometry.slots())?;
            if graph.next_inode()!=Some(2) ||
                graph.references().len()!=bitmap_count.checked_add(1).ok_or(Error::InvalidContext)?{
                return Err(Error::Authentication);
            }
            let root_item=Item{key:Key::inode(layout::ROOT_INODE),value:Value::Inode{
                file_type:layout::FT_DIR,size:0,mtime:0,nlink:1,permissions}};
            let plain=encrypted_catalog::encode_root_leaf(&[root_item],geometry.slots(),1,2)
                .map_err(|_|Error::InvalidContext)?;
            let tree=storage.read_record(2)?;
            let context=BlockContext{device:request.device,key_epoch:request.key_epoch,
                generation:1,physical:2,owner:0,logical:0,kind:block::Kind::Tree};
            if &*block::open_block(key,context,root.tree.digest,&tree)?!=&plain{
                return Err(Error::Authentication);
            }
            for &slot in graph.references().keys(){
                let at=geometry.record_start(slot)?;
                expected.insert(at);
                match request.layout{
                    Layout::Pairs=>{expected.insert(at+1);},
                    Layout::Packed=>{expected.insert(geometry.sidecar(geometry.group(slot)?)?);},
                }
            }
            u64::try_from(graph.references().len()).map_err(|_|Error::InvalidContext)?
        };
        if !self.image.pages.iter().map(|(n,_)|*n).eq(expected.iter().copied()) ||
            geometry.physical_cost(records)?.checked_mul(2).and_then(|n|n.checked_add(2))
                .is_none_or(|n|n>geometry.physical_blocks()){
            return Err(Error::Authentication);
        }
        Ok((pin,geometry,records))
    }

    /// Resume ONLY this authorized genesis under exclusive volume and
    /// authority leases. An unselected target can contain zero or exact
    /// planned pages; divergent/torn bytes fail closed. Once selected,
    /// even a missing page is corruption, never permission to repair.
    pub fn resume<D:BlockDevice,A:GenesisAuthority>(&mut self,device:&mut D,authority:&mut A,
        key:&DataKey,request:GenesisRequest,max_slots:u64,permissions:layout::InodePermissions,
        authorized:[u8;32])->Result<RootPin,Error>{
        if authorized==[0;32] || self.commitment()?!=authorized{return Err(Error::Authentication);}
        let (pin,geometry,records)=self.verify(key,request,max_slots,permissions)?;
        if device.block_count()!=geometry.physical_blocks(){return Err(Error::Authentication);}
        let selected=authority.recover_genesis(request)?;
        if selected.is_some_and(|p|p!=pin){return Err(Error::Authentication);}
        let floor=if selected.is_none(){
            authority.authorize_empty(request)?;
            let floor=authority.genesis_floor(request)?;
            if floor>geometry.physical_blocks()-2-geometry.physical_cost(records)?{
                return Err(Error::InvalidContext);
            }
            Some(floor)
        }else{None};
        // Check the entire geometry before any write, including the
        // unallocated area. A partial write is not accepted as blank.
        let mut planned=[0;BLOCK_SIZE];
        let mut missing=Vec::new();
        missing.try_reserve_exact(self.image.pages.len()).map_err(|_|Error::InvalidContext)?;
        for n in 0..geometry.physical_blocks(){
            let actual=read_fresh(device,n)?;
            self.image.read_block(n,&mut planned).map_err(|_|Error::InvalidContext)?;
            if actual!=planned{
                if selected.is_some() || actual.iter().any(|&b|b!=0){
                    return Err(Error::Authentication);
                }
                missing.push(n);
            }
        }
        if let Some(floor)=floor{
            authority.authorize_empty(request)?;
            if authority.genesis_floor(request)?!=floor{return Err(Error::Authentication);}
            // Admit all still-missing writes before touching the target.
            // Backends that support external CoW admission reserve the
            // exact ordered fence/payload/root batches. False is not a
            // reservation and does not promise that later I/O succeeds.
            let fence=if missing.binary_search(&1).is_ok(){&[1u64][..]}else{&[][..]};
            let root=if missing.binary_search(&0).is_ok(){&[0u64][..]}else{&[][..]};
            let payload=&missing[missing.partition_point(|&n|n<2)..];
            let mut writes=Vec::new();
            writes.try_reserve_exact(payload.len()).map_err(|_|Error::InvalidContext)?;
            for &n in payload{
                let i=self.image.pages.binary_search_by_key(&n,|(at,_)|*at)
                    .map_err(|_|Error::Authentication)?;
                writes.push((n,&self.image.pages[i].1));
            }
            let admitted=device.begin_write_sequence(&[fence,payload,root])
                .map_err(|_|Error::Authentication)?;
            // Fence first, payload records/sidecars second, root last.
            // Matching pages are not rewritten (including on a retry).
            if !fence.is_empty(){
                device.write_block_batch(&[(1,&self.image.pages[1].1)])
                    .map_err(|_|Error::Authentication)?;
            }
            device.flush().map_err(|_|Error::Authentication)?;
            if read_fresh(device,1)?!=self.image.pages[1].1{return Err(Error::Authentication);}
            if !writes.is_empty(){
                device.write_block_batch(&writes).map_err(|_|Error::Authentication)?;
            }
            device.flush().map_err(|_|Error::Authentication)?;
            for (n,bytes) in &self.image.pages[2..]{
                if read_fresh(device,*n)?!=*bytes{return Err(Error::Authentication);}
            }
            if !root.is_empty(){
                device.write_block_batch(&[(0,&self.image.pages[0].1)])
                    .map_err(|_|Error::Authentication)?;
            }
            device.flush().map_err(|_|Error::Authentication)?;
            if read_fresh(device,0)?!=self.image.pages[0].1{return Err(Error::Authentication);}
            if admitted{
                device.finish_write_sequence().map_err(|_|Error::Authentication)?;
            }
            {
                let mut storage=Storage::attach(device,pin)?;
                storage.verify_current(key,max_slots)?;
            }
            authority.initialize(request,pin)?;
        }
        if authority.current()?!=pin{return Err(Error::Authentication);}
        let mut storage=Storage::attach_current(device,authority)?;
        storage.verify_current(key,max_slots)?;
        if authority.current()?!=pin{return Err(Error::Authentication);}
        Ok(pin)
    }
}

/// How much of the volume a publication reads back before selecting it.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Check{
    /// Every record of the old and of the new generation. For offline
    /// work, where nothing else has looked at the volume.
    Whole,
    /// All the metadata and every new record, but no data record that the
    /// previous graph, verified at mount or by this same path, still holds.
    Changes,
}

/// Storage adapter. A bare `publish` ends its use: it cannot overwrite
/// either root again. Catalog writes call `rebind` after publication, which
/// authenticates the new root before another transaction. Requires exclusive ownership of an isolated
/// volume and independently authenticated authority CAS. The adapter
/// verifies allocation and the full reference graph before publication. Does not select a root from the disk itself.
pub struct Storage<'a,D> {
    device:&'a mut D,
    geometry:Geometry,
    fenced:bool,
    active:RootCommitment,
    active_pin:RootPin,
    root_staged:bool,
    sequence_admitted:bool,
    staged:BTreeMap<u64,Child>,
    sidecars:BTreeMap<u64,Block>,
    /// Lent by the mounted root while it serves a read, which sees it.
    group:catalog_write::group::Group,
    /// Check every partial plan against the plan for the whole catalog.
    #[cfg(test)]
    compare_plans:bool,
}

impl<'a,D:BlockDevice> Storage<'a,D> {
    /// Attach only an already provisioned encrypted volume. The selected
    /// root must match the independent pin and exact current geometry.
    /// No legacy fallback and no implicit formatting.
    pub fn attach_current(device:&'a mut D,authority:&mut impl RootAuthority)
        ->Result<Self,Error>
    {
        let storage=Self::attach(device,authority.current()?)?;
        let floor=authority.physical_floor(storage.active,storage.geometry.physical_blocks())?;
        if floor>storage.geometry.physical_blocks()-2{return Err(Error::InvalidContext);}
        Ok(storage)
    }

    /// Internal read-only selection helper. The caller must acquire the
    /// external exclusive volume lease before reading the current pin.
    fn attach(device:&'a mut D,pin:RootPin)->Result<Self,Error> {
        if pin.generation==0 {return Err(Error::InvalidContext);}
        let slot=(pin.generation-1)&1;
        let active=read_fresh(device,slot)?;
        let other=read_fresh(device,1-slot)?;
        let bytes=root_bytes(&active)?;
        let selected=SelectedRoot::recover(pin,&bytes)?;
        let layout=selected.commitment().layout;
        let geometry=Geometry::with_layout(device.block_count(),layout)?;
        // A mixed layout or legacy/encrypted image is never writable.
        if other.starts_with(b"SOSOFS") && !other.starts_with(magic(layout,selected.commitment().profile)) {
            return Err(Error::InvalidEnvelope);
        }
        if selected.commitment().geometry!=geometry.slots() {
            return Err(Error::InvalidContext);
        }
        Ok(Self{device,geometry,fenced:false,active:selected.commitment(),active_pin:pin,root_staged:false,sequence_admitted:false,staged:BTreeMap::new(),sidecars:BTreeMap::new(),group:Default::default(),
            #[cfg(test)]
            compare_plans:true})
    }

    pub fn geometry(&self)->Geometry {self.geometry}

    /// Continue from the root just published, read back from the device and
    /// authenticated against the independent pin as in a fresh attach.
    fn rebind(&mut self,authority:&mut impl RootAuthority,pin:RootPin)->Result<(),Error>{
        let result=(||{
            self.check()?;
            if !self.root_staged || self.sequence_admitted{return Err(Error::Authentication);}
            let (geometry,active,active_pin)={
                let fresh=Storage::attach_current(&mut *self.device,authority)?;
                (fresh.geometry,fresh.active,fresh.active_pin)
            };
            if geometry!=self.geometry || active_pin!=pin{return Err(Error::Authentication);}
            self.active=active;
            self.active_pin=active_pin;
            self.staged.clear();
            self.sidecars.clear();
            self.root_staged=false;
            Ok(())
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    fn check(&self)->Result<(),Error> {
        if self.fenced || self.device.block_count()!=self.geometry.physical_blocks() {
            return Err(Error::Authentication);
        }
        Ok(())
    }

    pub fn read_record(&mut self,slot:u64)->Result<[u8;block::RECORD_BYTES],Error> {
        self.check()?;
        let start=self.geometry.record_start(slot)?;
        let first=read_fresh(self.device,start)?;
        let mut bytes=[0;block::RECORD_BYTES];
        match self.geometry.layout(){
            Layout::Pairs=>{
                let second=read_fresh(self.device,start+1)?;
                let remainder=block::RECORD_BYTES-BLOCK_SIZE;
                if second[remainder..].iter().any(|&v|v!=0){return Err(Error::InvalidEnvelope);}
                bytes[..BLOCK_SIZE].copy_from_slice(&first);
                bytes[BLOCK_SIZE..].copy_from_slice(&second[..remainder]);
            },
            Layout::Packed=>{
                let group=self.geometry.group(slot)?;
                let sidecar=read_fresh(self.device,self.geometry.sidecar(group)?)?;
                if &sidecar[..8]!=TAG_MAGIC || sidecar[8..16]!=group.to_le_bytes()
                    || sidecar[TAG_HEADER+RECORDS_PER_GROUP as usize*TAG_BYTES..].iter().any(|&v|v!=0)
                {return Err(Error::InvalidEnvelope);}
                let offset=TAG_HEADER+((slot-2)%RECORDS_PER_GROUP) as usize*TAG_BYTES;
                bytes[..block::NONCE_END].copy_from_slice(&sidecar[offset..offset+block::NONCE_END]);
                bytes[block::NONCE_END..block::TAG_START].copy_from_slice(&first);
                bytes[block::TAG_START..].copy_from_slice(&sidecar[offset+block::NONCE_END..offset+TAG_BYTES]);
            },
        }
        Ok(bytes)
    }

    /// Private helper called only by stage, after checking the current
    /// authenticated graph and entire group ownership.
    /// Writes only complete encrypted records; partial errors fence it.
    fn stage_record(&mut self,slot:u64,bytes:&[u8;block::RECORD_BYTES])
        ->Result<(),Error>
    {
        self.stage_record_inner(slot,bytes,None)
    }

    fn stage_record_inner(&mut self,slot:u64,bytes:&[u8;block::RECORD_BYTES],
        pending:Option<&mut Vec<(u64,Block)>>)->Result<(),Error>{
        let result=(|| {
            self.check()?;
            if self.root_staged {return Err(Error::Authentication);}
            let start=self.geometry.record_start(slot)?;
            // Reject record copies to another slot before any I/O. The
            // caller must also authenticate it with the expected key.
            if &bytes[..8]!=b"SOSOEB01"
                || u64::from_le_bytes(bytes[48..56].try_into().unwrap())!=slot
            {return Err(Error::InvalidEnvelope);}
            match self.geometry.layout(){
                Layout::Pairs=>{
                    let first:&Block=bytes[..BLOCK_SIZE].try_into().unwrap();
                    let mut second=[0;BLOCK_SIZE];
                    second[..block::RECORD_BYTES-BLOCK_SIZE].copy_from_slice(&bytes[BLOCK_SIZE..]);
                    self.device.write_block_batch(&[(start,first),(start+1,&second)])
                        .map_err(|_|Error::Authentication)?;
                    self.device.invalidate_block(start);
                    self.device.invalidate_block(start+1);
                },
                Layout::Packed=>{
                    let group=self.geometry.group(slot)?;
                    let first:&Block=bytes[block::NONCE_END..block::TAG_START].try_into().unwrap();
                    if let Some(pending)=pending{
                        // The caller streams one physical Packed group at
                        // a time. Only ciphertext is retained between reads.
                        pending.try_reserve(1).map_err(|_|Error::InvalidContext)?;
                        pending.push((start,*first));
                    }else{
                        self.device.write_block(start,first).map_err(|_|Error::Authentication)?;
                        self.device.invalidate_block(start);
                    }
                    let sidecar=self.sidecars.entry(group).or_insert_with(||{
                        let mut b=[0;BLOCK_SIZE];
                        b[..8].copy_from_slice(TAG_MAGIC);
                        b[8..16].copy_from_slice(&group.to_le_bytes());
                        b
                    });
                    let offset=TAG_HEADER+((slot-2)%RECORDS_PER_GROUP) as usize*TAG_BYTES;
                    sidecar[offset..offset+block::NONCE_END].copy_from_slice(&bytes[..block::NONCE_END]);
                    sidecar[offset+block::NONCE_END..offset+TAG_BYTES].copy_from_slice(&bytes[block::TAG_START..]);
                },
            }
            Ok(())
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Stage the entire new Packed group in one device transaction:
    /// ciphertext plus its complete sidecar. Retained groups never enter
    /// this path. Root publication still flushes and verifies all records.
    /// An uncertain batch fences storage; no sidecar or payload retries.
    fn flush_packed_group(&mut self,pending:&mut Vec<(u64,Block)>,group:Option<u64>)->Result<(),Error>{
        let result=(||{
            self.check()?;
            if self.root_staged || self.geometry.layout()!=Layout::Packed{return Err(Error::Authentication);}
            if pending.is_empty(){
                if group.is_some() || !self.sidecars.is_empty(){return Err(Error::Authentication);}
                return Ok(());
            }
            let group=group.ok_or(Error::Authentication)?;
            let sidecar_at=self.geometry.sidecar(group)?;
            let start=sidecar_at-RECORDS_PER_GROUP;
            if self.sidecars.len()!=1 || pending.iter().any(|(n,_)|*n<start || *n>=sidecar_at) ||
                pending.len()>RECORDS_PER_GROUP as usize{
                return Err(Error::Authentication);
            }
            let sidecar=self.sidecars.get(&group).ok_or(Error::Authentication)?;
            let mut writes=Vec::new();
            writes.try_reserve_exact(pending.len()+1).map_err(|_|Error::InvalidContext)?;
            writes.extend(pending.iter().map(|(n,bytes)|(*n,bytes)));
            writes.push((sidecar_at,sidecar));
            self.device.write_block_batch(&writes).map_err(|_|Error::Authentication)?;
            for (n,_) in writes{self.device.invalidate_block(n);}
            self.sidecars.remove(&group);
            pending.clear();Ok(())
        })();if result.is_err(){self.fenced=true;}result
    }

    // One bounded ciphertext group is shared by data, tree and bitmap
    // emission. Immutable retained nodes never enter this queue.
    fn stage_streamed(&mut self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,
        key:&DataKey,context:BlockContext,plain:&[u8;block::PLAINTEXT_BYTES],
        pending:&mut Vec<(u64,Block)>,pending_group:&mut Option<u64>)->Result<RecordRef,Error>{
        if self.geometry.layout()!=Layout::Packed{
            return self.stage(authority,graph,key,context,plain);
        }
        let group=self.geometry.group(context.physical)?;
        if *pending_group!=Some(group){
            // The complete allocation prefix is strictly increasing.
            // Never reopen a drained group with a fresh partial sidecar.
            if pending_group.is_some_and(|previous|previous>=group){
                self.fenced=true;return Err(Error::Authentication);
            }
            self.flush_packed_group(pending,*pending_group)?;
            *pending_group=Some(group);
        }
        self.stage_inner(authority,graph,key,context,plain,Some(pending))
    }

    /// Reconstruct authenticated ownership before using this adapter as
    /// an allocator. This first format has no retained snapshots; only
    /// the independently current root owns records.
    pub fn verify_current(&mut self,key:&DataKey,max_slots:u64)->Result<VerifiedGraph,Error> {
        let active=self.active;
        let result=encrypted_graph::verify(self,key,active,max_slots);
        if result.is_err(){self.fenced=true;}
        result
    }

    fn check_catalog(&self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,
        key:&DataKey)->Result<(),Error>
    {
        self.check()?;
        if self.root_staged || self.active.profile!=Profile::Catalog
            || authority.current()?!=self.active_pin || graph.root()!=self.active
            || graph.next_inode().is_none() || !key.matches_root(self.active)
        {return Err(Error::Authentication);}
        Ok(())
    }

    fn open_verified_record(&mut self,graph:&VerifiedGraph,key:&DataKey,child:Child)
        ->Result<zeroize::Zeroizing<[u8;block::PLAINTEXT_BYTES]>,Error>
    {
        if graph.references().get(&child.record.physical)!=Some(&child){
            return Err(Error::Authentication);
        }
        let r=child.record;
        let root=graph.root();
        let context=BlockContext{device:root.device,key_epoch:root.key_epoch,
            generation:r.generation,physical:r.physical,owner:child.owner,
            logical:r.logical,kind:child.kind};
        let bytes=self.read_record(r.physical)?;
        block::open_block(key,context,r.digest,&bytes)
    }

    fn find_item(&mut self,graph:&VerifiedGraph,key:&DataKey,needle:Key)
        ->Result<Option<Item>,Error>
    {
        if let Some(value)=self.group.value(&needle){
            return Ok(value.map(|value|Item{key:needle,value:value.clone()}));
        }
        let root=graph.root();
        let mut record=root.tree;
        let mut level=None;
        let mut is_root=true;
        // The entire graph/ranges were verified before this lookup. Each
        // access still reauthenticates the exact record to detect a disk
        // change since verification. Never infer a digest from disk.
        for _ in 0..=32{
            let plain=self.open_verified_record(graph,key,Child{kind:block::Kind::Tree,owner:0,record})?;
            let (node,next)=encrypted_catalog::decode_node(&plain,root.geometry,record.generation,is_root)
                .map_err(|_|Error::InvalidEnvelope)?;
            if is_root && next!=graph.next_inode(){return Err(Error::Authentication);}
            match node {
                Node::Leaf(mut items)=>{
                    if level.is_some_and(|l|l!=0){return Err(Error::Authentication);}
                    return Ok(items.binary_search_by_key(&needle,|i|i.key).ok()
                        .map(|index|items.swap_remove(index)));
                },
                Node::Branch{level:actual,children}=>{
                    if level.is_some_and(|l|l!=actual){return Err(Error::Authentication);}
                    let Some(child)=encrypted_catalog::route_branch(&children,needle) else{
                        return Ok(None);
                    };
                    record=RecordRef{physical:child.record.slot,logical:child.logical,
                        generation:child.record.generation,digest:child.record.digest};
                    level=Some(actual-1);
                    is_root=false;
                },
            }
        }
        Err(Error::Authentication)
    }

    /// Privileged offline item lookup, not a user-facing filesystem or
    /// DAC implementation. The caller must own the global volume lease.
    pub fn lookup_catalog_item(&mut self,authority:&mut impl RootAuthority,
        graph:&VerifiedGraph,key:&DataKey,needle:Key)->Result<Option<Item>,Error>
    {
        let result=(||{
            self.check_catalog(authority,graph,key)?;
            let item=self.find_item(graph,key,needle)?;
            self.check_catalog(authority,graph,key)?;
            Ok(item)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Privileged offline read of one regular inode. Sparse holes return
    /// zeros and reads clamp at EOF. The output is cleared on any error
    /// (including an authority change) so partial plaintext is not returned.
    /// No path traversal, permissions, mount or kernel integration here.
    pub fn read_catalog_file(&mut self,authority:&mut impl RootAuthority,
        graph:&VerifiedGraph,key:&DataKey,ino:u64,offset:u64,out:&mut [u8])
        ->Result<usize,Error>
    {
        self.read_contents(authority,graph,key,ino,layout::FT_FILE,offset,out)
    }
    /// What a file holds, or where a symbolic link leads. The caller knows
    /// that the inode is of this kind; anything else is a failure.
    fn read_contents(&mut self,authority:&mut impl RootAuthority,
        graph:&VerifiedGraph,key:&DataKey,ino:u64,kind:u8,offset:u64,out:&mut [u8])
        ->Result<usize,Error>
    {
        out.fill(0);
        let result=(||{
            self.check_catalog(authority,graph,key)?;
            let item=self.find_item(graph,key,Key::inode(ino))?.ok_or(Error::InvalidContext)?;
            let Value::Inode{file_type,size,..}=item.value else{return Err(Error::InvalidEnvelope);};
            if file_type!=kind{return Err(Error::InvalidContext);}
            let count=(out.len() as u64).min(size.saturating_sub(offset)) as usize;
            let mut copied=0usize;
            while copied<count{
                let pos=offset+copied as u64;
                let index=pos/block::PLAINTEXT_BYTES as u64;
                let start=index*block::PLAINTEXT_BYTES as u64;
                let within=(pos-start) as usize;
                let n=(count-copied).min(block::PLAINTEXT_BYTES-within);
                let k=Key{inode:ino,kind:layout::KIND_EXTENT,offset:start};
                if let Some(block)=self.group.block(&k){
                    out[copied..copied+n].copy_from_slice(&block[within..within+n]);
                }else if let Some(item)=self.find_item(graph,key,k)?{
                    let Value::Extent(extent)=item.value else{return Err(Error::InvalidEnvelope);};
                    let child=Child{kind:block::Kind::Data,owner:ino,
                        record:RecordRef{physical:extent.slot,logical:index,
                            generation:extent.generation,digest:extent.digest}};
                    let plain=self.open_verified_record(graph,key,child)?;
                    out[copied..copied+n].copy_from_slice(&plain[within..within+n]);
                }
                copied+=n;
            }
            self.check_catalog(authority,graph,key)?;
            Ok(count)
        })();
        if result.is_err(){
            out.fill(0);
            self.fenced=true;
        }
        result
    }

    fn enforce_floor(&self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,
        extra_group:Option<u64>)->Result<u64,Error>
    {
        if graph.root()!=self.active{return Err(Error::Authentication);}
        let floor=authority.physical_floor(self.active,self.geometry.physical_blocks())?;
        let mut staged=BTreeSet::new();
        for &slot in self.staged.keys(){staged.insert(self.geometry.group(slot)?);}
        if let Some(group)=extra_group{staged.insert(group);}
        let group_cost=match self.geometry.layout(){Layout::Pairs=>2,Layout::Packed=>GROUP_BLOCKS};
        let cost=(staged.len() as u64).checked_mul(group_cost).ok_or(Error::InvalidContext)?;
        let remaining=self.geometry.capacity(graph)?.allocatable_physical_blocks
            .checked_sub(cost).ok_or(Error::Authentication)?;
        if remaining<floor{return Err(Error::InvalidContext);}
        Ok(floor)
    }

    /// Plan free record slots without writing or reserving them.
    /// The caller must retain the exclusive authority lease. Existing
    /// staged groups are charged in full; their remaining slots can be
    /// used without consuming another group. A local floor is not a
    /// durable reservation or a guarantee against fragmentation.
    pub fn plan_free_records(&mut self,authority:&mut impl RootAuthority,
        graph:&VerifiedGraph,count:usize,min_remaining_physical:u64)
        ->Result<AllocationPlan,Error>
    {
        self.check()?;
        if self.root_staged || authority.current()?!=self.active_pin || graph.root()!=self.active{
            self.fenced=true;
            return Err(Error::Authentication);
        }
        let min_remaining_physical=min_remaining_physical.max(self.enforce_floor(authority,graph,None)?);
        let geometry=self.geometry;
        let (per,physical)=match geometry.layout(){
            Layout::Pairs=>(1,2),Layout::Packed=>(RECORDS_PER_GROUP,GROUP_BLOCKS)
        };
        let groups=geometry.record_capacity()/per;
        let mut live=BTreeSet::new();
        let mut staged=BTreeSet::new();
        for &slot in graph.references().keys(){live.insert(geometry.group(slot)?);}
        for &slot in self.staged.keys(){staged.insert(geometry.group(slot)?);}
        if !live.is_disjoint(&staged){self.fenced=true;return Err(Error::Authentication);}
        let mut remaining=(groups-live.len() as u64-staged.len() as u64)*physical;
        if remaining<min_remaining_physical || count as u64>geometry.record_capacity(){
            return Err(Error::InvalidContext);
        }
        let mut slots=Vec::new();
        slots.try_reserve_exact(count).map_err(|_|Error::InvalidContext)?;
        let append=|group:u64,slots:&mut Vec<u64>|{
            let first=2+group*per;
            for slot in first..first+per{
                if slots.len()==count{break;}
                if !self.staged.contains_key(&slot){slots.push(slot);}
            }
        };
        for &group in &staged{
            if slots.len()==count{break;}
            append(group,&mut slots);
        }
        let mut new_physical_blocks=0;
        for group in 0..groups{
            if slots.len()==count{break;}
            if live.contains(&group) || staged.contains(&group){continue;}
            if remaining.checked_sub(physical).is_none_or(|n|n<min_remaining_physical){break;}
            remaining-=physical;
            new_physical_blocks+=physical;
            append(group,&mut slots);
        }
        if slots.len()!=count{return Err(Error::InvalidContext);}
        if authority.current()?!=self.active_pin{self.fenced=true;return Err(Error::Authentication);}
        Ok(AllocationPlan{slots,new_physical_blocks,remaining_physical_blocks:remaining})
    }

    /// Stage a new record in a verified free slot. Keep the current
    /// generation intact even when encryption or either write fails.
    /// No slot may be staged twice in a transaction. The authority must
    /// hold the same exclusive maintenance lease throughout attach,
    /// stage, flush and publication, not just during individual CAS.
    pub fn stage(&mut self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,
        key:&DataKey,context:BlockContext,
        plain:&[u8;block::PLAINTEXT_BYTES])->Result<RecordRef,Error>
    {
        self.stage_inner(authority,graph,key,context,plain,None)
    }

    fn stage_inner(&mut self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,
        key:&DataKey,context:BlockContext,plain:&[u8;block::PLAINTEXT_BYTES],
        pending:Option<&mut Vec<(u64,Block)>>)->Result<RecordRef,Error>{
        let result=(|| {
            self.check()?;
            if pending.is_some() && self.geometry.layout()!=Layout::Packed{return Err(Error::InvalidContext);}
            if authority.current()?!=self.active_pin || self.root_staged || graph.root()!=self.active || !key.matches_root(self.active)
                || graph.is_occupied(context.physical)
                || self.staged.contains_key(&context.physical)
                || context.device!=self.active.device || context.key_epoch!=self.active.key_epoch
                || self.active.generation.checked_add(1)!=Some(context.generation)
            {return Err(Error::Authentication);}
            let group=self.geometry.group(context.physical)?;
            if self.geometry.layout()==Layout::Packed {
                // Even a hole in a live group is unavailable: rewriting
                // its shared sidecar could damage the committed generation.
                for &slot in graph.references().keys(){
                    if self.geometry.group(slot)?==group{return Err(Error::Authentication);}
                }
            }
            self.enforce_floor(authority,graph,Some(group))?;
            let bytes=block::seal_block(key,context,plain)?;
            let record=RecordRef{physical:context.physical,logical:context.logical,
                generation:context.generation,digest:digest(&bytes)};
            self.stage_record_inner(context.physical,&bytes,pending)?;
            self.staged.insert(context.physical,Child{kind:context.kind,owner:context.owner,record});
            Ok(record)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Publish only a fully authenticated successor. Every previously
    /// reachable record must be reused byte-for-byte and every newly
    /// reachable record must have been staged by this transaction.
    /// Reject orphan staged allocations. Use a fresh attach after every
    /// publication or failure, with the current independent authority pin.
    pub fn publish(&mut self,authority:&mut impl RootAuthority,key:&DataKey,
        previous:&VerifiedGraph,expected:RootPin,next:RootCommitment,max_slots:u64)
        ->Result<RootPin,Error>
    {
        self.publish_graph(authority,key,previous,expected,next,max_slots,Check::Whole).map(|(pin,_)|pin)
    }

    /// Also returns the graph that was verified right before selecting the
    /// new root, so that a mounted root does not have to verify it again.
    fn publish_graph(&mut self,authority:&mut impl RootAuthority,key:&DataKey,
        previous:&VerifiedGraph,expected:RootPin,next:RootCommitment,max_slots:u64,check:Check)
        ->Result<(RootPin,VerifiedGraph),Error>
    {
        let result=(|| {
            self.check()?;
            if expected!=self.active_pin || authority.current()?!=self.active_pin
                || previous.root()!=self.active || self.root_staged {
                return Err(Error::Authentication);
            }
            // Reverify current ownership at the publication boundary. A
            // mount that verified this very root keeps its own graph.
            let again=match check{
                Check::Whole=>{
                    let graph=self.verify_current(key,max_slots)?;
                    if graph.references()!=previous.references(){return Err(Error::Authentication);}
                    Some(graph)
                },
                Check::Changes=>None,
            };
            let fresh=again.as_ref().unwrap_or(previous);
            let floor=self.enforce_floor(authority,fresh,None)?;
            let mut io=JournalStorage(&mut *self);
            let mut journal=Journal::new(authority,&mut io,expected.device,expected.binding)?;
            let mut selected=None;
            let pin=journal.publish(expected,next,|io,root|{
                let storage=&mut *io.0;
                let candidate=match check{
                    Check::Whole=>encrypted_graph::verify(storage,key,*root,max_slots)?,
                    Check::Changes=>encrypted_graph::verify_successor(storage,key,*root,max_slots,fresh)?,
                };
                if storage.geometry.capacity(&candidate)?.allocatable_physical_blocks<floor{
                    return Err(Error::InvalidContext);
                }
                // The inode allocator high-water mark cannot move backwards.
                // A deleted inode below it must not be reintroduced by a
                // subsequent generation, even with a valid AEAD tag.
                match (fresh.next_inode(),candidate.next_inode()) {
                    (Some(old),Some(new)) if new>=old=>{
                        if candidate.inodes().difference(fresh.inodes()).any(|&ino|ino<old){
                            return Err(Error::Authentication);
                        }
                    },
                    (None,None)=>{},
                    _=>return Err(Error::Authentication),
                }
                let mut new_count=0usize;
                for (&slot,child) in candidate.references() {
                    if let Some(old)=fresh.references().get(&slot) {
                        if old!=child {return Err(Error::Authentication);}
                    } else {
                        if storage.staged.get(&slot)!=Some(child) {
                            return Err(Error::Authentication);
                        }
                        new_count+=1;
                    }
                }
                if new_count!=storage.staged.len(){return Err(Error::Authentication);}
                selected=Some(candidate);
                Ok(())
            })?;
            Ok((pin,selected.ok_or(Error::Authentication)?))
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    fn flush_records(&mut self)->Result<(),Error>{
        let result=(||{
            self.check()?;
            if self.root_staged{return Err(Error::Authentication);}
            // Packed sidecars are already held in memory. Batch their
            // distinct logical blocks before the root durability barrier.
            let mut writes=Vec::new();
            writes.try_reserve_exact(self.sidecars.len()).map_err(|_|Error::InvalidContext)?;
            for (&group,sidecar) in &self.sidecars{
                writes.push((self.geometry.sidecar(group)?,sidecar));
            }
            if !writes.is_empty(){
                self.device.write_block_batch(&writes).map_err(|_|Error::Authentication)?;
                for (location,_) in writes{self.device.invalidate_block(location);}
            }
            self.device.flush().map_err(|_|Error::Authentication)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    fn flush_root(&mut self)->Result<(),Error>{
        self.check()?;
        let result=self.device.flush().map_err(|_|Error::Authentication);
        if result.is_err(){self.fenced=true;}
        result
    }
}

// Keep raw root publication private: callers use Storage::publish,
// which cannot replace authenticated graph validation with a no-op.
struct JournalStorage<'a,'d,D>(&'a mut Storage<'d,D>);

impl<D:BlockDevice> RootStorage for JournalStorage<'_,'_,D> {
    fn flush_records(&mut self)->Result<(),Error>{self.0.flush_records()}
    fn read_root(&mut self,slot:u8)->Result<[u8;block::ROOT_BYTES],Error>{
        self.0.check()?;
        if slot>1{return Err(Error::InvalidContext);}
        root_bytes(&read_fresh(self.0.device,u64::from(slot))?)
    }
    fn write_root(&mut self,slot:u8,bytes:&[u8;block::ROOT_BYTES])->Result<(),Error>{
        let result=(|| {
            self.0.check()?;
            if slot>1 || self.0.root_staged || u64::from(slot)==((self.0.active.generation-1)&1) {
                return Err(Error::InvalidContext);
            }
            let root=RootCommitment::decode(bytes)?;
            self.0.active.successor(root)?;
            if root.geometry!=self.0.geometry.slots() || ((root.generation-1)&1)!=u64::from(slot) {
                return Err(Error::InvalidContext);
            }
            self.0.device.write_block(u64::from(slot),&wrap_root(bytes))
                .map_err(|_|Error::Authentication)?;
            self.0.device.invalidate_block(u64::from(slot));
            self.0.root_staged=true;
            Ok(())
        })();
        if result.is_err(){self.0.fenced=true;}
        result
    }
    fn flush_roots(&mut self)->Result<(),Error>{
        let result=(||{
            self.0.device.flush().map_err(|_|Error::Authentication)?;
            if self.0.sequence_admitted{
                if !self.0.root_staged{return Err(Error::Authentication);}
                self.0.device.finish_write_sequence().map_err(|_|Error::Authentication)?;
                self.0.sequence_admitted=false;
            }
            Ok(())
        })();
        if result.is_err(){self.0.fenced=true;}
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{block::Kind,encrypted_graph::{encode_node,encode_bitmap_leaf}};
    use block_dev::{BlockError,MemBlockDevice};

    const DEVICE:[u8;16]=[3;16];
    const BINDING:[u8;32]=[4;32];

    fn context(kind:Kind,slot:u64,generation:u64,owner:u64,logical:u64)->BlockContext{
        BlockContext{device:DEVICE,key_epoch:1,generation,physical:slot,owner,logical,kind}
    }

    fn initial_record(device:&mut MemBlockDevice,key:&DataKey,c:BlockContext,
        plain:&[u8;block::PLAINTEXT_BYTES])->RecordRef
    {
        let bytes=block::seal_block(key,c,plain).unwrap();
        let start=Geometry::new(device.block_count()).unwrap().record_start(c.physical).unwrap();
        let mut tail=[0;BLOCK_SIZE];
        tail[..block::RECORD_BYTES-BLOCK_SIZE].copy_from_slice(&bytes[BLOCK_SIZE..]);
        device.write_block(start,bytes[..BLOCK_SIZE].try_into().unwrap()).unwrap();
        device.write_block(start+1,&tail).unwrap();
        RecordRef{physical:c.physical,logical:c.logical,generation:c.generation,digest:digest(&bytes)}
    }

    fn fixture()->(MemBlockDevice,DataKey,RootCommitment,RootPin){
        let mut device=MemBlockDevice::new(18);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let geometry=Geometry::new(device.block_count()).unwrap().slots();
        let data=initial_record(&mut device,&key,context(Kind::Data,4,1,7,0),&[42;4096]);
        let plain=encode_node(Kind::Tree,0,&[Child{kind:Kind::Data,owner:7,record:data}],geometry,1).unwrap();
        let tree=initial_record(&mut device,&key,context(Kind::Tree,2,1,0,0),&plain);
        let plain=encode_bitmap_leaf(0,geometry,&[0b00011111,0]).unwrap();
        let bitmap=initial_record(&mut device,&key,context(Kind::Bitmap,3,1,0,0),&plain);
        let root=RootCommitment{layout:Layout::Pairs,profile:Profile::Graph,device:DEVICE,binding:BINDING,key_epoch:1,generation:1,
            geometry,previous:[0;32],tree,bitmap};
        let bytes=root.encode().unwrap();
        device.write_block(0,&wrap_root(&bytes)).unwrap();
        let pin=RootPin{device:DEVICE,binding:BINDING,key_epoch:1,generation:1,digest:digest(&bytes)};
        (device,key,root,pin)
    }

    struct Authority { pin:RootPin,fail:u8 }
    impl RootAuthority for Authority {
        fn physical_floor(&mut self,_:RootCommitment,_:u64)->Result<u64,Error>{Ok(0)}
        fn current(&mut self)->Result<RootPin,Error>{Ok(self.pin)}
        fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
            if old!=self.pin || self.fail==1{return Err(Error::Authentication);}
            self.pin=next;
            if self.fail==2{return Err(Error::Authentication);}
            Ok(())
        }
    }

    fn stage_next<D:BlockDevice>(storage:&mut Storage<'_,D>,authority:&mut Authority,
        key:&DataKey,old:RootCommitment,
        graph:&VerifiedGraph,pin:RootPin)->RootCommitment
    {
        let data=storage.stage(authority,graph,key,context(Kind::Data,5,2,7,0),&[43;4096]).unwrap();
        let plain=encode_node(Kind::Tree,0,&[Child{kind:Kind::Data,owner:7,record:data}],
            old.geometry,2).unwrap();
        let tree=storage.stage(authority,graph,key,context(Kind::Tree,6,2,0,0),&plain).unwrap();
        // Exactly the new graph, including both reserved root slots.
        let plain=encode_bitmap_leaf(0,old.geometry,&[0b11100011,0]).unwrap();
        let bitmap=storage.stage(authority,graph,key,context(Kind::Bitmap,7,2,0,0),&plain).unwrap();
        RootCommitment{generation:2,previous:pin.digest,tree,bitmap,..old}
    }

    fn packed_fixture()->(MemBlockDevice,DataKey,RootCommitment,RootPin){
        let mut device=MemBlockDevice::new(62);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let geometry=Geometry::with_layout(62,Layout::Packed).unwrap();
        let mut sidecar=[0;BLOCK_SIZE];
        sidecar[..8].copy_from_slice(TAG_MAGIC);
        let mut put=|c:BlockContext,plain:&[u8;block::PLAINTEXT_BYTES]|{
            let bytes=block::seal_block(&key,c,plain).unwrap();
            let start=geometry.record_start(c.physical).unwrap();
            let offset=TAG_HEADER+((c.physical-2)%RECORDS_PER_GROUP) as usize*TAG_BYTES;
            sidecar[offset..offset+block::NONCE_END].copy_from_slice(&bytes[..block::NONCE_END]);
            sidecar[offset+block::NONCE_END..offset+TAG_BYTES].copy_from_slice(&bytes[block::TAG_START..]);
            device.write_block(start,bytes[block::NONCE_END..block::TAG_START].try_into().unwrap()).unwrap();
            RecordRef{physical:c.physical,logical:c.logical,generation:c.generation,digest:digest(&bytes)}
        };
        let data=put(context(Kind::Data,4,1,7,0),&[42;4096]);
        let plain=encode_node(Kind::Tree,0,&[Child{kind:Kind::Data,owner:7,record:data}],geometry.slots(),1).unwrap();
        let tree=put(context(Kind::Tree,2,1,0,0),&plain);
        let plain=encode_bitmap_leaf(0,geometry.slots(),&[31,0,0,0,0,0,0,0]).unwrap();
        let bitmap=put(context(Kind::Bitmap,3,1,0,0),&plain);
        drop(put);
        device.write_block(geometry.sidecar(0).unwrap(),&sidecar).unwrap();
        let root=RootCommitment{layout:Layout::Packed,profile:Profile::Graph,device:DEVICE,binding:BINDING,
            key_epoch:1,generation:1,geometry:geometry.slots(),previous:[0;32],tree,bitmap};
        let bytes=root.encode().unwrap();
        device.write_block(0,&wrap_root(&bytes)).unwrap();
        let pin=RootPin{device:DEVICE,binding:BINDING,key_epoch:1,generation:1,digest:digest(&bytes)};
        (device,key,root,pin)
    }

    fn packed_next<D:BlockDevice>(storage:&mut Storage<'_,D>,authority:&mut Authority,
        key:&DataKey,old:RootCommitment,graph:&VerifiedGraph,pin:RootPin)->RootCommitment
    {
        let data=storage.stage(authority,graph,key,context(Kind::Data,31,2,7,0),&[43;4096]).unwrap();
        let plain=encode_node(Kind::Tree,0,&[Child{kind:Kind::Data,owner:7,record:data}],old.geometry,2).unwrap();
        let tree=storage.stage(authority,graph,key,context(Kind::Tree,32,2,0,0),&plain).unwrap();
        let plain=encode_bitmap_leaf(0,old.geometry,&[3,0,0,128,3,0,0,0]).unwrap();
        let bitmap=storage.stage(authority,graph,key,context(Kind::Bitmap,33,2,0,0),&plain).unwrap();
        RootCommitment{generation:2,previous:pin.digest,tree,bitmap,..old}
    }

    #[test]
    fn packed_geometry_counts_groups_not_free_holes(){
        for n in [0,2,30,31,33,61,u64::MAX]{
            assert!(Geometry::with_layout(n,Layout::Packed).is_err());
        }
        let g=Geometry::with_layout(62,Layout::Packed).unwrap();
        assert_eq!(g.slots(),60);
        assert_eq!(g.record_start(2).unwrap(),2);
        assert_eq!(g.record_start(30).unwrap(),30);
        assert_eq!(g.sidecar(0).unwrap(),31);
        assert_eq!(g.record_start(31).unwrap(),32);
        assert_eq!(g.record_start(59).unwrap(),60);
        assert_eq!(g.sidecar(1).unwrap(),61);
        assert_eq!(g.physical_cost(0).unwrap(),0);
        assert_eq!(g.physical_cost(1).unwrap(),30);
        assert_eq!(g.physical_cost(29).unwrap(),30);
        assert_eq!(g.physical_cost(30).unwrap(),60);
        assert!(g.physical_cost(59).is_err());
        let (mut device,key,_,pin)=packed_fixture();
        let original=device.clone();
        let mut authority=Authority{pin,fail:0};
        {
            let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
            let graph=storage.verify_current(&key,60).unwrap();
            assert_eq!(graph.free_records(),55);
            assert_eq!(g.available_records(&graph).unwrap(),29);
            assert_eq!(g.capacity(&graph).unwrap(),Capacity{root_blocks:2,
                live_records:3,occupied_physical_blocks:30,stranded_records:26,
                allocatable_records:29,allocatable_physical_blocks:30});
            // Hole 5 is logically free but shares a live sidecar.
            assert!(storage.stage(&mut authority,&graph,&key,
                context(Kind::Data,5,2,7,1),&[9;4096]).is_err());
        }
        assert_eq!(device.data(),original.data());
    }

    #[test]
    fn packed_group_cut_and_authority_failure_preserve_live_sidecar(){
        for (fail_at,authority_fail) in [(0,0),(1,0),(4,0),(5,0),(0,1),(0,2)]{
            let (device,key,old,pin)=packed_fixture();
            let original=device.clone();
            let mut cut=CutDevice{device,fail_at,writes:0};
            let mut authority=Authority{pin,fail:authority_fail};
            {
                let mut storage=Storage::attach_current(&mut cut,&mut authority).unwrap();
                let graph=storage.verify_current(&key,60).unwrap();
                if fail_at==1{
                    assert!(storage.stage(&mut authority,&graph,&key,
                        context(Kind::Data,31,2,7,0),&[43;4096]).is_err());
                }else{
                    let next=packed_next(&mut storage,&mut authority,&key,old,&graph,pin);
                    let result=storage.publish(&mut authority,&key,&graph,pin,next,60);
                    assert_eq!(result.is_ok(),fail_at==0 && authority_fail==0);
                }
            }
            // Group 0, including its shared sidecar, was untouched.
            assert_eq!(&cut.device.data()[2*BLOCK_SIZE..32*BLOCK_SIZE],
                &original.data()[2*BLOCK_SIZE..32*BLOCK_SIZE]);
            let current=authority.pin;
            let mut storage=Storage::attach_current(&mut cut,&mut authority).unwrap();
            let graph=storage.verify_current(&key,60).unwrap();
            assert_eq!(current.generation,if fail_at==0 && authority_fail!=1{2}else{1});
            assert_eq!(graph.root().generation,current.generation);
            assert_eq!(storage.geometry().available_records(&graph).unwrap(),29);
        }
    }

    #[test]
    fn packed_marker_layout_and_sidecar_corruption_fail_closed(){
        let (device,key,old,pin)=packed_fixture();
        for offset in [0,18]{
            let mut corrupt=device.clone();
            corrupt.data_mut()[offset]^=1;
            assert!(Storage::attach(&mut corrupt,pin).is_err());
        }
        for offset in [31*BLOCK_SIZE,31*BLOCK_SIZE+TAG_HEADER,32*BLOCK_SIZE-1,2*BLOCK_SIZE]{
            let mut corrupt=device.clone();
            corrupt.data_mut()[offset]^=1;
            let mut storage=Storage::attach(&mut corrupt,pin).unwrap();
            assert!(storage.verify_current(&key,60).is_err());
        }
        let next=RootCommitment{layout:Layout::Pairs,generation:2,previous:pin.digest,..old};
        assert!(old.successor(next).is_err());
        let mut mixed=device.clone();
        mixed.data_mut()[BLOCK_SIZE..BLOCK_SIZE+8].copy_from_slice(MAGIC);
        assert!(Storage::attach(&mut mixed,pin).is_err());
    }

    fn catalog_items(data:RecordRef,ino:u64,file_type:u8,size:u64)
        ->alloc::vec::Vec<sosofs::encrypted_catalog::Item>
    {
        use sosofs::{encrypted_catalog::{Item,Value,DataRef},layout::{self,Key,InodePermissions}};
        let perms=InodePermissions{uid:1000,gid:100,mode:0o640};
        alloc::vec![
            Item{key:Key::inode(1),value:Value::Inode{file_type:layout::FT_DIR,size:0,mtime:1,nlink:1,
                permissions:InodePermissions{mode:0o755,..perms}}},
            Item{key:Key{inode:1,kind:layout::KIND_DIRENT,offset:layout::name_hash(b"file")},
                value:Value::Dirent{child:ino,name:b"file".to_vec()}},
            Item{key:Key::inode(ino),value:Value::Inode{file_type,size,mtime:1,nlink:1,
                permissions:perms}},
            Item{key:Key{inode:ino,kind:layout::KIND_EXTENT,offset:0},
                value:Value::Extent(DataRef{slot:data.physical,generation:data.generation,
                    digest:data.digest})},
        ]
    }

    /// Build encrypted, AEAD-valid fixtures. Semantic failures cannot be
    /// explained by an invalid tag or unauthenticated root pin.
    fn catalog_fixture(variant:u8)->(MemBlockDevice,DataKey,RootCommitment,RootPin){
        use sosofs::{encrypted_catalog as cat,layout::{self,Key}};
        let mut device=MemBlockDevice::new(22);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let geometry=Geometry::new(22).unwrap().slots();
        let mut content=[0;4096];
        content[..4].copy_from_slice(b"file");
        if variant==3{content[4]=1;}
        if variant==4{content[0]=0;}
        let data=initial_record(&mut device,&key,context(Kind::Data,4,1,7,0),&content);
        let mut items=catalog_items(data,7,if variant==4{layout::FT_SYMLINK}else{layout::FT_FILE},4);
        if variant==2 {
            if let cat::Value::Inode{nlink,..}=&mut items[2].value{*nlink=2;}
        }
        let left=initial_record(&mut device,&key,context(Kind::Tree,5,1,0,1),
            &cat::encode_leaf(&items[..2],geometry,1).unwrap());
        let right=initial_record(&mut device,&key,context(Kind::Tree,6,1,0,2),
            &cat::encode_leaf(&items[2..],geometry,1).unwrap());
        let children=[
            cat::BranchChild{upper:if variant==1{Key::inode(2)}else{items[1].key},
                logical:1,record:cat::DataRef{slot:left.physical,generation:1,digest:left.digest}},
            cat::BranchChild{upper:items[3].key,logical:2,
                record:cat::DataRef{slot:right.physical,generation:1,digest:right.digest}},
        ];
        let tree=initial_record(&mut device,&key,context(Kind::Tree,2,1,0,0),
            &cat::encode_root_branch(1,&children,geometry,1,if variant==5{7}else{10}).unwrap());
        let bitmap=initial_record(&mut device,&key,context(Kind::Bitmap,3,1,0,0),
            &encode_bitmap_leaf(0,geometry,&[127,0]).unwrap());
        let root=RootCommitment{layout:Layout::Pairs,profile:if variant==6{Profile::Graph}else{Profile::Catalog},
            device:DEVICE,binding:BINDING,key_epoch:1,generation:1,geometry,
            previous:[0;32],tree,bitmap};
        let bytes=root.encode().unwrap();
        device.write_block(0,&wrap_root(&bytes)).unwrap();
        let pin=RootPin{device:DEVICE,binding:BINDING,key_epoch:1,generation:1,digest:digest(&bytes)};
        (device,key,root,pin)
    }

    #[test]
    fn catalog_verifier_requires_bplus_bounds_namespace_data_padding_and_profile(){
        for variant in 0..=6{
            let (mut device,key,_,pin)=catalog_fixture(variant);
            let mut authority=Authority{pin,fail:0};
            let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
            let result=storage.verify_current(&key,12);
            if variant==0 {
                let graph=result.unwrap();
                assert_eq!(graph.next_inode(),Some(10));
                assert_eq!(graph.occupied_slots(),7);
            }else{
                assert!(result.is_err(),"invalid catalog variant {}",variant);
            }
        }
        let (mut device,_,_,pin)=catalog_fixture(0);
        // Even a valid catalog pin cannot be used with a reference-only
        // physical marker, and vice versa.
        device.data_mut()[..8].copy_from_slice(MAGIC);
        assert!(Storage::attach(&mut device,pin).is_err());
    }

    struct FreshAuthority {
        request:GenesisRequest,
        current:Option<RootPin>,
        authorized:bool,
        fail:u8,
    }
    impl RootAuthority for FreshAuthority{
        fn physical_floor(&mut self,_:RootCommitment,_:u64)->Result<u64,Error>{Ok(0)}
        fn current(&mut self)->Result<RootPin,Error>{self.current.ok_or(Error::Authentication)}
        fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
            if self.current!=Some(old){return Err(Error::Authentication);}
            self.current=Some(next);
            Ok(())
        }
    }
    impl GenesisAuthority for FreshAuthority{
        fn recover_genesis(&mut self,request:GenesisRequest)->Result<Option<RootPin>,Error>{
            if request!=self.request || (self.current.is_none() && !self.authorized){
                return Err(Error::Authentication);
            }
            Ok(self.current)
        }
        fn genesis_floor(&mut self,_:GenesisRequest)->Result<u64,Error>{Ok(0)}
        fn authorize_empty(&mut self,request:GenesisRequest)->Result<(),Error>{
            if self.request!=request || !self.authorized || self.current.is_some(){
                return Err(Error::Authentication);
            }
            Ok(())
        }
        fn initialize(&mut self,request:GenesisRequest,pin:RootPin)->Result<(),Error>{
            self.authorize_empty(request)?;
            if self.fail==1{return Err(Error::Authentication);}
            self.current=Some(pin);
            self.authorized=false;
            if self.fail==2{return Err(Error::Authentication);}
            Ok(())
        }
    }
    fn genesis_fixture(layout:Layout)->(MemBlockDevice,DataKey,FreshAuthority){
        let physical_blocks=match layout{Layout::Pairs=>18,Layout::Packed=>62};
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,layout,physical_blocks};
        (MemBlockDevice::new(physical_blocks),DataKey::generate(DEVICE,BINDING,1).unwrap(),
            FreshAuthority{request,current:None,authorized:true,fail:0})
    }
    fn root_permissions()->layout::InodePermissions{
        layout::InodePermissions{uid:0,gid:0,mode:0o755}
    }

    /// Sparse test device: exercise a large geometry without allocating
    /// hundreds of MiB just to hold the unused zero blocks.
    struct SparseTestDevice{
        blocks:u64,
        written:BTreeMap<u64,Block>,
    }
    impl BlockDevice for SparseTestDevice{
        fn block_count(&self)->u64{self.blocks}
        fn read_block(&mut self,block:u64,buf:&mut Block)->Result<(),BlockError>{
            if block>=self.blocks{return Err(BlockError::OutOfRange);}
            if let Some(b)=self.written.get(&block){*buf=*b;}else{buf.fill(0);}
            Ok(())
        }
        fn write_block(&mut self,block:u64,buf:&Block)->Result<(),BlockError>{
            if block>=self.blocks{return Err(BlockError::OutOfRange);}
            self.written.insert(block,*buf);
            Ok(())
        }
        fn flush(&mut self)->Result<(),BlockError>{Ok(())}
    }

    #[test]
    fn catalog_multileaf_bitmap_genesis_and_write_cross_previous_geometry_limit(){
        for layout in [Layout::Pairs,Layout::Packed]{
            let leaf=encrypted_graph::BITS_PER_LEAF;
            let blocks=match layout{
                Layout::Pairs=>2+2*(leaf-1),
                Layout::Packed=>2+GROUP_BLOCKS*(leaf-1).div_ceil(RECORDS_PER_GROUP),
            };
            let geometry=Geometry::with_layout(blocks,layout).unwrap();
            assert!(geometry.slots()>leaf);
            let mut device=SparseTestDevice{blocks,written:BTreeMap::new()};
            let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
            let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,layout,physical_blocks:blocks};
            let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
            let pin=provision_empty_catalog(&mut device,&mut authority,&key,request,
                geometry.slots(),root_permissions()).unwrap();
            let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
            let graph=storage.verify_current(&key,geometry.slots()).unwrap();
            assert_eq!(graph.occupied_slots(),6); // two root slots, tree, two bitmap leaves, bitmap root
            assert_eq!(graph.references().values().filter(|c|c.kind==block::Kind::Bitmap).count(),3);
            let retained_leaf=graph.references().values().find(|c|
                c.kind==block::Kind::Bitmap && c.record.logical==2).unwrap().record;
            let (ino,next)=storage.create_catalog_file(&mut authority,&key,1,"large-volume",
                root_permissions(),1,b"content",geometry.slots(),0).unwrap();
            assert_eq!(next.generation,pin.generation+1);
            drop(storage);
            let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
            let graph=storage.verify_current(&key,geometry.slots()).unwrap();
            assert_eq!(graph.occupied_slots(),7);
            assert_eq!(graph.next_inode(),Some(3));
            let mut out=[0;7];
            assert_eq!(storage.read_catalog_file(&mut authority,&graph,&key,ino,0,&mut out).unwrap(),7);
            assert_eq!(&out,b"content");
            let second_leaf=graph.references().values().find(|c|
                c.kind==block::Kind::Bitmap && c.record.logical==2).unwrap().record;
            assert_eq!(second_leaf,retained_leaf);
            drop(storage);
            // A corrupt second bitmap leaf must not be silently ignored.
            let physical=geometry.record_start(second_leaf.physical).unwrap();
            device.written.get_mut(&physical).unwrap()[0]^=1;
            let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
            assert!(storage.verify_current(&key,geometry.slots()).is_err());
        }
    }

    #[test]
    fn catalog_genesis_requires_blank_media_and_consumes_independent_authorization(){
        for layout in [Layout::Pairs,Layout::Packed]{
            let (mut device,key,mut authority)=genesis_fixture(layout);
            let request=authority.request;
            let pin=provision_empty_catalog(&mut device,&mut authority,&key,request,60,root_permissions()).unwrap();
            assert_eq!(authority.current().unwrap(),pin);
            assert!(!authority.authorized);
            let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
            let graph=storage.verify_current(&key,60).unwrap();
            assert_eq!(graph.root().profile,Profile::Catalog);
            assert_eq!(graph.root().layout,layout);
            assert_eq!(graph.next_inode(),Some(2));
            assert_eq!(graph.occupied_slots(),4);
            let root=storage.lookup_catalog_item(&mut authority,&graph,&key,Key::inode(1))
                .unwrap().unwrap();
            assert!(matches!(root.value,Value::Inode{file_type:layout::FT_DIR,..}));
            drop(storage);
            let original=device.clone();
            assert!(provision_empty_catalog(&mut device,&mut authority,&key,request,60,root_permissions()).is_err());
            assert_eq!(device.data(),original.data());
        }
    }

    #[test]
    fn catalog_genesis_never_overwrites_nonzero_or_unauthorized_media(){
        for variant in 0..5{
            let (mut device,key,mut authority)=genesis_fixture(Layout::Pairs);
            let mut request=authority.request;
            let mut perms=root_permissions();
            match variant{
                0=>device.data_mut()[17*BLOCK_SIZE+5]=1,
                1=>device.data_mut()[..8].copy_from_slice(b"SOSOFS12"),
                2=>authority.authorized=false,
                3=>request.binding=[9;32],
                _=>perms.uid=u32::MAX,
            }
            let original=device.clone();
            assert!(provision_empty_catalog(&mut device,&mut authority,&key,request,60,perms).is_err());
            assert_eq!(device.data(),original.data());
            assert!(authority.current.is_none());
        }
    }

    #[test]
    fn exact_catalog_genesis_recovers_persisted_ciphertext_and_nv_ambiguity(){
        for layout in [Layout::Pairs,Layout::Packed]{
            let (mut complete,key,mut authority)=genesis_fixture(layout);
            let request=authority.request;
            let slots=Geometry::with_layout(request.physical_blocks,layout).unwrap().slots();
            let mut plan=CatalogGenesisPlan::prepare(&key,request,slots,root_permissions()).unwrap();
            let encoded=plan.encode().unwrap();let authorized=plan.commitment().unwrap();
            let pin=plan.resume(&mut complete,&mut authority,&key,request,slots,root_permissions(),authorized).unwrap();
            let page_order:Vec<_>=core::iter::once(1u64).chain(
                plan.image.pages[2..].iter().map(|(n,_)|*n)).chain(core::iter::once(0)).collect();
            for prefix in 0..=page_order.len(){
                for fail in [0,1,2]{
                    let mut disk=MemBlockDevice::new(request.physical_blocks);
                    let mut root=FreshAuthority{request,current:None,authorized:true,fail};
                    for &n in &page_order[..prefix]{
                        let bytes=read_fresh(&mut complete,n).unwrap();
                        disk.write_block(n,&bytes).unwrap();
                    }
                    // Restore the same externally retained encoded plan,
                    // not fresh random ciphertext from another prepare.
                    let mut restored=CatalogGenesisPlan::decode(&encoded,authorized).unwrap();
                    assert_eq!(restored.resume(&mut disk,&mut root,&key,request,slots,
                        root_permissions(),authorized).is_ok(),fail==0);
                    root.fail=0;
                    assert_eq!(restored.resume(&mut disk,&mut root,&key,request,slots,
                        root_permissions(),authorized).unwrap(),pin);
                    assert_eq!(disk.data(),complete.data());
                    assert_eq!(root.current,Some(pin));
                    assert_eq!(restored.encode().unwrap(),encoded);
                }
            }
            let mut corrupt=encoded.clone();let last=corrupt.len()-1;corrupt[last]^=1;
            assert!(CatalogGenesisPlan::decode(&corrupt,authorized).is_err());
            // A selected root with missing data is never repaired.
            let mut lost=complete.clone();lost.write_block(2,&[0;BLOCK_SIZE]).unwrap();
            let before=lost.clone();
            assert!(plan.resume(&mut lost,&mut authority,&key,request,slots,root_permissions(),authorized).is_err());
            assert_eq!(lost.data(),before.data());
            // Reject nonzero unallocated data before writing the fence.
            let mut dirty=MemBlockDevice::new(request.physical_blocks);
            dirty.write_block(request.physical_blocks-1,&[0xa5;BLOCK_SIZE]).unwrap();
            let before=dirty.clone();
            let mut unused=FreshAuthority{request,current:None,authorized:true,fail:0};
            assert!(plan.resume(&mut dirty,&mut unused,&key,request,slots,root_permissions(),authorized).is_err());
            assert_eq!(dirty.data(),before.data());assert!(unused.current.is_none());
            let mut blank=MemBlockDevice::new(request.physical_blocks);
            let mut wrong_permissions=root_permissions();wrong_permissions.uid=17;
            assert!(plan.resume(&mut blank,&mut unused,&key,request,slots,wrong_permissions,authorized).is_err());
            assert!(blank.data().iter().all(|&b|b==0));assert!(unused.current.is_none());
        }
    }

    #[test]
    fn catalog_genesis_cut_or_ambiguous_authority_never_implicitly_reinitializes(){
        for layout in [Layout::Pairs,Layout::Packed]{
            let root_write=match layout{Layout::Pairs=>6,Layout::Packed=>5};
            for (fail_at,authority_fail) in [(1,0),(2,0),(root_write,0),(0,1),(0,2)]{
                let (device,key,mut authority)=genesis_fixture(layout);
                let mut cut=CutDevice{device,fail_at,writes:0};
                authority.fail=authority_fail;
                let request=authority.request;
                assert!(provision_empty_catalog(&mut cut,&mut authority,&key,request,60,root_permissions()).is_err());
                if authority_fail==2{
                    let mut storage=Storage::attach_current(&mut cut,&mut authority).unwrap();
                    assert_eq!(storage.verify_current(&key,60).unwrap().next_inode(),Some(2));
                }else{
                    assert!(authority.current.is_none());
                    assert!(Storage::attach_current(&mut cut,&mut authority).is_err());
                }
                let original=cut.device.clone();
                assert!(provision_empty_catalog(&mut cut,&mut authority,&key,request,60,root_permissions()).is_err());
                assert_eq!(cut.device.data(),original.data());
            }
        }
    }

    #[test]
    fn catalog_namespace_transactions_move_link_and_unlink_without_reusing_inode(){
        for layout in [Layout::Pairs,Layout::Packed]{
            let blocks=match layout{Layout::Pairs=>98,Layout::Packed=>122};
            let mut device=MemBlockDevice::new(blocks);
            let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
            let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,layout,physical_blocks:blocks};
            let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
            let limit=Geometry::with_layout(blocks,layout).unwrap().slots();
            provision_empty_catalog(&mut device,&mut authority,&key,request,limit,root_permissions()).unwrap();
            let dir={
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                s.create_catalog_directory(&mut authority,&key,1,"dir",root_permissions(),1,limit,0).unwrap().0
            };
            let ino={
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                s.create_catalog_file(&mut authority,&key,dir,"file",root_permissions(),2,b"data",limit,0).unwrap().0
            };
            {
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                s.link_catalog_file(&mut authority,&key,ino,1,"alias",3,limit,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                s.rename_catalog_entry(&mut authority,&key,dir,"file",1,"moved",4,limit,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                s.unlink_catalog_entry(&mut authority,&key,1,"dir",5,limit,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                s.unlink_catalog_entry(&mut authority,&key,1,"moved",6,limit,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                let g=s.verify_current(&key,limit).unwrap();
                let item=s.lookup_catalog_item(&mut authority,&g,&key,Key::inode(ino)).unwrap().unwrap();
                assert!(matches!(item.value,Value::Inode{nlink:1,..}));
                assert!(s.lookup_catalog_item(&mut authority,&g,&key,Key::inode(dir)).unwrap().is_none());
                let mut out=[0;4];
                assert_eq!(s.read_catalog_file(&mut authority,&g,&key,ino,0,&mut out).unwrap(),4);
                assert_eq!(&out,b"data");
                s.unlink_catalog_entry(&mut authority,&key,1,"alias",7,limit,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                let g=s.verify_current(&key,limit).unwrap();
                assert_eq!(g.next_inode(),Some(4));
                assert!(s.lookup_catalog_item(&mut authority,&g,&key,Key::inode(ino)).unwrap().is_none());
                assert_eq!(g.occupied_slots(),4);
                assert_eq!(s.create_catalog_file(&mut authority,&key,1,"new",root_permissions(),
                    8,b"",limit,0).unwrap().0,4);
            }
        }
    }

    #[test]
    fn catalog_restore_advances_root_and_remaps_deleted_inode(){
        for layout in [Layout::Pairs,Layout::Packed]{
            let (mut device,key,mut authority)=large_stream_fixture(51,layout);
            let request=authority.request;
            let limit=Geometry::with_layout(request.physical_blocks,layout).unwrap().slots();
            let old_ino={
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                s.create_catalog_file(&mut authority,&key,1,"original",root_permissions(),1,b"old",limit,0).unwrap().0
            };
            {
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                s.link_catalog_file(&mut authority,&key,old_ino,1,"alias",2,limit,0).unwrap();
            }
            let historical=authority.current().unwrap();
            let mut retained=device.clone();
            let mut source_authority=FreshAuthority{request,current:Some(historical),authorized:false,fail:0};
            for name in ["original","alias"]{
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                s.unlink_catalog_entry(&mut authority,&key,1,name,3,limit,0).unwrap();
            }
            let newer={
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                s.create_catalog_file(&mut authority,&key,1,"newer",root_permissions(),4,b"new",limit,0).unwrap().0
            };
            let expected=authority.current().unwrap();
            let saved=retained.clone();
            let restored={
                let mut src=Storage::attach_current(&mut retained,&mut source_authority).unwrap();
                let mut dst=Storage::attach_current(&mut device,&mut authority).unwrap();
                dst.restore_catalog_from(&mut authority,&key,&mut src,&mut source_authority,
                    historical,expected,limit,0).unwrap()
            };
            assert_eq!(restored.generation,expected.generation+1);
            assert_eq!(source_authority.current().unwrap(),historical);
            assert_eq!(retained.data(),saved.data());
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let g=s.verify_current(&key,limit).unwrap();
            assert_eq!(g.root().previous,expected.digest);
            assert_eq!(g.next_inode(),Some(newer+2));
            assert!(!g.inodes().contains(&old_ino));
            assert!(!g.inodes().contains(&newer));
            let ino=newer+1;
            let item=s.lookup_catalog_item(&mut authority,&g,&key,Key::inode(ino)).unwrap().unwrap();
            assert!(matches!(item.value,Value::Inode{nlink:2,..}));
            let mut out=[0;3];
            assert_eq!(s.read_catalog_file(&mut authority,&g,&key,ino,0,&mut out).unwrap(),3);
            assert_eq!(&out,b"old");
        }
    }

    #[test]
    fn catalog_namespace_rejects_nonempty_directory_cycle_and_destination_overwrite_before_io(){
        let mut device=MemBlockDevice::new(98);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
            layout:Layout::Pairs,physical_blocks:98};
        let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut device,&mut authority,&key,request,50,root_permissions()).unwrap();
        let dir={
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            s.create_catalog_directory(&mut authority,&key,1,"dir",root_permissions(),1,50,0).unwrap().0
        };
        let child={
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            s.create_catalog_directory(&mut authority,&key,dir,"child",root_permissions(),1,50,0).unwrap().0
        };
        for variant in 0..4{
            let original=device.clone();
            let pin=authority.current().unwrap();
            {
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                let result=match variant{
                    0=>s.unlink_catalog_entry(&mut authority,&key,1,"dir",2,50,0),
                    1=>s.rename_catalog_entry(&mut authority,&key,1,"dir",child,"cycle",2,50,0),
                    2=>s.rename_catalog_entry(&mut authority,&key,dir,"child",1,"dir",2,50,0),
                    _=>s.link_catalog_file(&mut authority,&key,dir,1,"alias",2,50,0),
                };
                assert!(result.is_err());
            }
            assert_eq!(authority.current().unwrap(),pin);
            assert_eq!(device.data(),original.data());
        }
    }

    #[test]
    fn catalog_offline_create_reopen_replace_truncate_and_recover(){
        for layout in [Layout::Pairs,Layout::Packed]{
            let (mut device,key,mut authority)=genesis_fixture(layout);
            let request=authority.request;
            let initial=provision_empty_catalog(&mut device,&mut authority,&key,request,60,root_permissions()).unwrap();
            let data=[41u8;5000];
            let ino;
            {
                let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
                let (created,pin)=storage.create_catalog_file(&mut authority,&key,1,"file",
                    root_permissions(),1,&data,60,0).unwrap();
                ino=created;
                assert_eq!(ino,2);
                assert_eq!(pin.generation,initial.generation+1);
            }
            {
                let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
                let graph=storage.verify_current(&key,60).unwrap();
                assert_eq!(graph.next_inode(),Some(3));
                let mut out=[0u8;5001];
                assert_eq!(storage.read_catalog_file(&mut authority,&graph,&key,ino,0,&mut out).unwrap(),5000);
                assert_eq!(&out[..5000],&data);
                assert_eq!(out[5000],0);
                storage.replace_catalog_file(&mut authority,&key,ino,2,b"new",60,0).unwrap();
            }
            {
                let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
                let graph=storage.verify_current(&key,60).unwrap();
                let mut out=[0;8];
                assert_eq!(storage.read_catalog_file(&mut authority,&graph,&key,ino,0,&mut out).unwrap(),3);
                assert_eq!(&out,b"new\0\0\0\0\0");
                storage.replace_catalog_file(&mut authority,&key,ino,3,b"",60,0).unwrap();
            }
            let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
            let graph=storage.verify_current(&key,60).unwrap();
            let mut out=[99;8];
            assert_eq!(storage.read_catalog_file(&mut authority,&graph,&key,ino,0,&mut out).unwrap(),0);
            assert_eq!(out,[0;8]);
            assert_eq!(graph.next_inode(),Some(3));
        }
    }

    #[test]
    fn catalog_offline_file_write_cuts_and_ambiguous_cas_preserve_authoritative_generation(){
        for layout in [Layout::Pairs,Layout::Packed]{
            let last_write=match layout{Layout::Pairs=>7,Layout::Packed=>5};
            for (cut_at,authority_fail) in [(1,0),(2,0),(last_write-1,0),(last_write,0),(0,1),(0,2)]{
                let (mut device,key,mut genesis)=genesis_fixture(layout);
                let request=genesis.request;
                let pin=provision_empty_catalog(&mut device,&mut genesis,&key,request,60,root_permissions()).unwrap();
                let original=device.clone();
                let mut cut=CutDevice{device,fail_at:cut_at,writes:0};
                let mut authority=Authority{pin,fail:authority_fail};
                {
                    let mut storage=Storage::attach_current(&mut cut,&mut authority).unwrap();
                    assert!(storage.create_catalog_file(&mut authority,&key,1,"file",root_permissions(),
                        1,b"data",60,0).is_err());
                }
                let committed=cut_at==0 && authority_fail==2;
                assert_eq!(authority.pin.generation,if committed{2}else{1});
                // Active genesis root and occupied data blocks are untouched.
                let old_end=match layout{Layout::Pairs=>6,Layout::Packed=>32};
                assert_eq!(&cut.device.data()[..BLOCK_SIZE],&original.data()[..BLOCK_SIZE]);
                assert_eq!(&cut.device.data()[2*BLOCK_SIZE..old_end*BLOCK_SIZE],
                    &original.data()[2*BLOCK_SIZE..old_end*BLOCK_SIZE]);
                let mut storage=Storage::attach_current(&mut cut,&mut authority).unwrap();
                let graph=storage.verify_current(&key,60).unwrap();
                assert_eq!(graph.next_inode(),Some(if committed{3}else{2}));
                let item=storage.lookup_catalog_item(&mut authority,&graph,&key,Key::inode(2)).unwrap();
                assert_eq!(item.is_some(),committed);
                if committed{
                    let mut out=[0;4];
                    assert_eq!(storage.read_catalog_file(&mut authority,&graph,&key,2,0,&mut out).unwrap(),4);
                    assert_eq!(&out,b"data");
                }
            }
        }
    }

    #[test]
    fn catalog_offline_writer_rejects_insufficient_physical_space_before_writes(){
        for layout in [Layout::Pairs,Layout::Packed]{
            let (mut device,key,mut authority)=genesis_fixture(layout);
            let request=authority.request;
            let pin=provision_empty_catalog(&mut device,&mut authority,&key,request,60,root_permissions()).unwrap();
            let original=device.clone();
            {
                let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
                assert!(storage.create_catalog_file(&mut authority,&key,1,"file",root_permissions(),
                    0,b"x",60,request.physical_blocks).is_err());
            }
            assert_eq!(authority.current().unwrap(),pin);
            assert_eq!(device.data(),original.data());
        }
    }

    #[test]
    fn packed_catalog_batches_data_tree_and_bitmap_together(){
        struct Trace{device:MemBlockDevice,batches:Vec<Vec<u64>>,single:Vec<u64>,expected:Vec<Vec<u64>>,finished:bool,reject:bool}
        impl BlockDevice for Trace{
            fn block_count(&self)->u64{self.device.block_count()}
            fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),BlockError>{self.device.read_block(n,out)}
            fn write_block(&mut self,n:u64,bytes:&Block)->Result<(),BlockError>{
                if self.expected.pop()!=Some(alloc::vec![n]){return Err(BlockError::Io);}
                self.single.push(n);self.device.write_block(n,bytes)
            }
            fn write_block_batch(&mut self,writes:&[(u64,&Block)])->Result<(),BlockError>{
                let batch:Vec<_>=writes.iter().map(|(n,_)|*n).collect();
                if self.expected.pop().as_ref()!=Some(&batch){return Err(BlockError::Io);}
                self.batches.push(batch);
                for &(n,bytes) in writes{self.device.write_block(n,bytes)?;}
                Ok(())
            }
            fn flush(&mut self)->Result<(),BlockError>{self.device.flush()}
            fn begin_write_sequence(&mut self,batches:&[&[u64]])->Result<bool,BlockError>{
                if self.reject{return Err(BlockError::Io);}
                assert!(self.expected.is_empty());
                self.expected=batches.iter().rev().map(|b|b.to_vec()).collect();
                Ok(true)
            }
            fn finish_write_sequence(&mut self)->Result<(),BlockError>{
                if !self.expected.is_empty(){return Err(BlockError::Io);}
                self.finished=true;Ok(())
            }
        }
        let (mut device,key,mut authority)=genesis_fixture(Layout::Packed);
        let request=authority.request;
        provision_empty_catalog(&mut device,&mut authority,&key,request,60,root_permissions()).unwrap();
        let mut trace=Trace{device,batches:Vec::new(),single:Vec::new(),expected:Vec::new(),finished:false,reject:true};
        let content=[41u8;5000];
        // A lower-device admission failure must precede every data or
        // metadata write, including the inactive root slot.
        let old=authority.current().unwrap();
        let original=trace.device.data().to_vec();
        {
            let mut s=Storage::attach_current(&mut trace,&mut authority).unwrap();
            assert!(s.create_catalog_file(&mut authority,&key,1,"file",root_permissions(),1,&content,60,0).is_err());
        }
        assert_eq!(trace.device.data(),original.as_slice());
        assert_eq!(authority.current().unwrap(),old);
        assert!(trace.batches.is_empty() && trace.single.is_empty());
        trace.reject=false;
        let ino={
            let mut s=Storage::attach_current(&mut trace,&mut authority).unwrap();
            s.create_catalog_file(&mut authority,&key,1,"file",root_permissions(),1,&content,60,0).unwrap().0
        };
        // One free Packed group: two data records, tree, bitmap and
        // its complete sidecar share one pool-map publication.
        assert_eq!(trace.batches,alloc::vec![alloc::vec![32,33,34,35,61]]);
        assert_eq!(trace.single,alloc::vec![1]);
        assert!(trace.finished && trace.expected.is_empty());
        let mut s=Storage::attach_current(&mut trace,&mut authority).unwrap();
        let graph=s.verify_current(&key,60).unwrap();
        let mut out=[0u8;5000];
        assert_eq!(s.read_catalog_file(&mut authority,&graph,&key,ino,0,&mut out).unwrap(),content.len());
        assert_eq!(out,content);
    }

    #[test]
    fn packed_allocator_charges_staged_group_once_and_excludes_live_group_holes(){
        let (mut device,key,mut authority)=genesis_fixture(Layout::Packed);
        let request=authority.request;
        provision_empty_catalog(&mut device,&mut authority,&key,request,60,root_permissions()).unwrap();
        let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
        let graph=storage.verify_current(&key,60).unwrap();
        let plan=storage.plan_free_records(&mut authority,&graph,1,0).unwrap();
        assert_eq!(plan.slots,alloc::vec![31]);
        assert_eq!(plan.new_physical_blocks,30);
        assert!(storage.plan_free_records(&mut authority,&graph,1,1).is_err());
        assert!(storage.plan_free_records(&mut authority,&graph,30,0).is_err());
        storage.stage(&mut authority,&graph,&key,context(Kind::Data,31,2,2,0),&[0;4096]).unwrap();
        let rest=storage.plan_free_records(&mut authority,&graph,28,0).unwrap();
        assert_eq!(rest.slots.first(),Some(&32));
        assert_eq!(rest.slots.last(),Some(&59));
        assert_eq!(rest.new_physical_blocks,0);
        assert_eq!(rest.remaining_physical_blocks,0);
    }

    #[test]
    fn catalog_offline_writer_rebuilds_multilevel_metadata_and_preserves_other_file(){
        let mut device=MemBlockDevice::new(98);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
            layout:Layout::Pairs,physical_blocks:98};
        let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut device,&mut authority,&key,request,50,root_permissions()).unwrap();
        let mut data=alloc::vec![17u8;14*4096];
        data[4096]=42;
        let ino;
        {
            let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
            ino=storage.create_catalog_file(&mut authority,&key,1,"large",root_permissions(),1,&data,50,0).unwrap().0;
        }
        let other;
        {
            let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
            other=storage.create_catalog_file(&mut authority,&key,1,"other",root_permissions(),1,b"keep",50,0).unwrap().0;
        }
        {
            let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
            let graph=storage.verify_current(&key,50).unwrap();
            let mut out=[0;3];
            assert_eq!(storage.read_catalog_file(&mut authority,&graph,&key,ino,4095,&mut out).unwrap(),3);
            assert_eq!(out,[17,42,17]);
            storage.replace_catalog_file(&mut authority,&key,ino,2,b"short",50,0).unwrap();
        }
        let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
        let graph=storage.verify_current(&key,50).unwrap();
        let mut out=[0;4];
        assert_eq!(storage.read_catalog_file(&mut authority,&graph,&key,other,0,&mut out).unwrap(),4);
        assert_eq!(&out,b"keep");
        assert_eq!(graph.next_inode(),Some(4));
    }

    #[cfg(feature="a2-rollback")]
    #[test]
    fn catalog_native_a2_apply_resumes_after_each_root_publication(){
        use soso_update_core::txn::{TxnId,TxnState,bootrec::{BootRecord,Decision},
            native_plan::{self,FileImage},metadata::FileMetadata,
            journal::{Journal as A2Journal,Contenido,Progreso},punto::Punto};
        use super::read_view::ReadView;
        use sosofs::permissions::Identity;
        struct CutRoot{pin:RootPin,cut:Option<usize>,writes:usize}
        impl RootAuthority for CutRoot{
            fn physical_floor(&mut self,_:RootCommitment,_:u64)->Result<u64,Error>{Ok(0)}
            fn current(&mut self)->Result<RootPin,Error>{Ok(self.pin)}
            fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
                if self.pin!=old{return Err(Error::Authentication);}
                self.pin=next;self.writes+=1;
                if self.cut==Some(self.writes){return Err(Error::Authentication);}
                Ok(())
            }
        }
        let old_kernel=Contenido::de(b"old kernel");
        let new_kernel=Contenido::de(b"new kernel");
        let id=TxnId::from_manifest(b"fixture");
        let meta=FileMetadata{uid:0,gid:0,mode:0o644,mtime:2};
        let updated=FileMetadata{uid:1000,gid:1000,mode:0o755,mtime:3};
        let old_release=b"version=1.0.0\n";
        let new_release=b"version=1.1.0\n";
        let image=|b:&[u8],m:FileMetadata|FileImage{content:Contenido::de(b),metadata:m};
        let before=BTreeMap::from([
            ("bin/app".into(),image(b"old",meta)),
            ("bin/remove".into(),image(b"remove",meta)),
            ("etc/soso-release".into(),image(old_release,meta))]);
        let after=BTreeMap::from([
            ("bin/app".into(),image(b"new",updated)),
            ("bin/add".into(),image(b"added",updated)),
            ("etc/soso-release".into(),image(new_release,meta))]);
        let plan=native_plan::build(id,"1.1.0","1.0.0",new_kernel.clone(),old_kernel.clone(),
            &before,&after).unwrap();
        let mut j=plan.journal;j.estado=TxnState::Armado;j.seq=1;
        for e in &mut j.entradas{e.progreso=Progreso::Respaldado;}
        let metadata=plan.metadata;
        let mut point_entries=j.entradas.clone();
        for e in &mut point_entries{e.nuevo=None;}
        let point=Punto::nuevo(id,"1.0.0","fixture","esp",old_kernel.clone(),point_entries);
        let decision=BootRecord::nuevo(Decision::Armado,id,"1.1.0","1.0.0",1).con_punto(id);
        let blocks=1022;
        let slots=Geometry::with_layout(blocks,Layout::Pairs).unwrap().slots();
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
            layout:Layout::Pairs,physical_blocks:blocks};
        let mut original=MemBlockDevice::new(blocks);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let mut initial=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut original,&mut initial,&key,request,slots,root_permissions()).unwrap();
        {
            let mut s=Storage::attach_current(&mut original,&mut initial).unwrap();
            macro_rules! dir{
                ($p:expr,$n:expr)=>{s.create_catalog_directory(&mut initial,&key,$p,$n,
                    root_permissions(),1,slots,0).unwrap().0}
            }
            macro_rules! file{
                ($p:expr,$n:expr,$b:expr)=>{s.create_catalog_file(&mut initial,&key,$p,$n,
                    layout::InodePermissions{uid:0,gid:0,mode:0o644},2,$b,slots,0).unwrap()}
            }
            let bin=dir!(1,"bin");let etc=dir!(1,"etc");
            file!(bin,"app",b"old");file!(bin,"remove",b"remove");
            file!(etc,"soso-release",old_release);
            let var=dir!(1,"var");let lib=dir!(var,"lib");let base=dir!(lib,"soso-update");
            let op=dir!(base,&id.dir());
            file!(op,"diario.1",&j.format());
            file!(op,"punto.rec",&point.format());
            file!(op,"metadata.native.rec",&metadata.format(&j).unwrap());
            let stage=dir!(op,"etapa");let backup=dir!(op,"respaldo");
            let sb=dir!(stage,"bin");let se=dir!(stage,"etc");
            let bb=dir!(backup,"bin");let be=dir!(backup,"etc");
            file!(sb,"app",b"new");file!(sb,"add",b"added");file!(se,"soso-release",new_release);
            file!(bb,"app",b"old");file!(bb,"remove",b"remove");file!(be,"soso-release",old_release);
        }
        let prior=initial.current().unwrap();
        let identity=Identity{uid:0,gid:0,groups:&[]};
        let apply=|disk:&mut MemBlockDevice,root:&mut CutRoot|{
            let mut s=Storage::attach_current(disk,root).unwrap();
            s.ota_apply_fixture(root,&key,slots,0,j.clone(),metadata.clone(),&decision,"esp",
                &new_kernel,&old_kernel)
        };
        let check=|disk:&mut MemBlockDevice,root:&mut CutRoot|{
            let mut s=Storage::attach_current(disk,root).unwrap();
            let mut view=ReadView::open(&mut s,root,&key,identity,1,slots).unwrap();
            for (p,want) in [("/bin/app",b"new".as_slice()),("/bin/add",b"added".as_slice()),
                ("/etc/soso-release",new_release.as_slice())]{
                let mut bytes=[0;32];let n=view.read(p,0,&mut bytes).unwrap();
                assert_eq!(&bytes[..n],want);
            }
            assert!(view.stat("/bin/remove").is_err());
            let stat=view.stat("/bin/app").unwrap();
            assert_eq!(stat.permissions.uid,updated.uid);assert_eq!(stat.permissions.mode,updated.mode);
            assert_eq!(stat.mtime,updated.mtime);
            let base=alloc::format!("/var/lib/soso-update/{}",id.dir());
            let mut copies=[None,None];
            for i in 0..2{
                let path=alloc::format!("{base}/diario.{i}");
                let size=view.stat(&path).unwrap().size as usize;
                let mut bytes=alloc::vec![0;size];
                assert_eq!(view.read(&path,0,&mut bytes).unwrap(),size);
                copies[i]=Some(bytes);
            }
            A2Journal::pick_native([copies[0].as_deref(),copies[1].as_deref()]).unwrap()
        };
        let mut completed=original.clone();let mut root=CutRoot{pin:prior,cut:None,writes:0};
        assert_eq!(apply(&mut completed,&mut root).unwrap().estado,TxnState::Probando);
        let writes=root.writes;
        assert!(writes>4);
        assert_eq!(check(&mut completed,&mut root).estado,TxnState::Probando);
        for cut in 1..=writes{
            let mut disk=original.clone();let mut root=CutRoot{pin:prior,cut:Some(cut),writes:0};
            assert!(apply(&mut disk,&mut root).is_err());
            root.cut=None;
            // Last publication already selects Probando; all earlier
            // cuts are resumed by the native metadata-aware applicator.
            if cut!=writes{
                assert_eq!(apply(&mut disk,&mut root).unwrap().estado,TxnState::Probando);
            }
            assert_eq!(check(&mut disk,&mut root).estado,TxnState::Probando);
        }
    }

    #[cfg(feature="a2-rollback")]
    #[test]
    fn catalog_ota_image_publication_is_atomic_across_root_cas_cuts(){
        use soso_update_core::txn::{native_plan::FileImage,metadata::FileMetadata,journal::Contenido};
        use super::read_view::ReadView;
        use sosofs::permissions::Identity;
        struct CutRoot{pin:RootPin,fail:u8}
        impl RootAuthority for CutRoot{
            fn physical_floor(&mut self,_:RootCommitment,_:u64)->Result<u64,Error>{Ok(0)}
            fn current(&mut self)->Result<RootPin,Error>{Ok(self.pin)}
            fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
                if self.pin!=old || self.fail==1{return Err(Error::Authentication);}
                self.pin=next;
                if self.fail==2{return Err(Error::Authentication);}
                Ok(())
            }
        }
        let image=|data:&[u8],uid:u32,mode:u16,mtime:u64|FileImage{
            content:Contenido::de(data),metadata:FileMetadata{uid,gid:0,mode,mtime}};
        let new_bytes=alloc::vec![0x5a;BLOCK_SIZE+37];
        let old=image(b"old",0,0o644,2);
        let new=image(&new_bytes,1000,0o755,7);
        let id=Identity{uid:0,gid:0,groups:&[]};
        for layout in [Layout::Pairs,Layout::Packed]{
            let blocks=match layout{Layout::Pairs=>510,Layout::Packed=>512};
            let slots=Geometry::with_layout(blocks,layout).unwrap().slots();
            let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,layout,physical_blocks:blocks};
            let mut original=MemBlockDevice::new(blocks);
            let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
            let mut initial=FreshAuthority{request,current:None,authorized:true,fail:0};
            let dir=root_permissions();
            let file=layout::InodePermissions{uid:0,gid:0,mode:0o644};
            provision_empty_catalog(&mut original,&mut initial,&key,request,slots,dir).unwrap();
            {
                let mut s=Storage::attach_current(&mut original,&mut initial).unwrap();
                let bin=s.create_catalog_directory(&mut initial,&key,1,"bin",dir,1,slots,0).unwrap().0;
                s.create_catalog_file(&mut initial,&key,bin,"app",file,2,b"old",slots,0).unwrap();
                s.create_catalog_file(&mut initial,&key,1,"staged",file,3,&new_bytes,slots,0).unwrap();
                s.create_catalog_file(&mut initial,&key,1,"keep",file,4,b"untouched",slots,0).unwrap();
            }
            let prior=initial.current().unwrap();
            for fail in [0,1,2]{
                let mut disk=original.clone();
                let mut root=CutRoot{pin:prior,fail};
                {
                    let mut s=Storage::attach_current(&mut disk,&mut root).unwrap();
                    let result=s.ota_publish_image(&mut root,&key,"/bin/app",Some(&old),
                        Some(("/staged",&new)),slots,0);
                    assert_eq!(result.is_ok(),fail==0);
                }
                root.fail=0;
                let selected=root.current().unwrap();
                assert_eq!(selected.generation,prior.generation+if fail==1{0}else{1});
                let mut s=Storage::attach_current(&mut disk,&mut root).unwrap();
                let mut view=ReadView::open(&mut s,&mut root,&key,id,1,slots).unwrap();
                let stat=view.stat("/bin/app").unwrap();
                let expected=if fail==1{&old}else{&new};
                assert_eq!(stat.permissions.uid,expected.metadata.uid);
                assert_eq!(stat.permissions.mode,expected.metadata.mode);
                assert_eq!(stat.mtime,expected.metadata.mtime);
                let mut bytes=alloc::vec![0;new_bytes.len()];
                let n=view.read("/bin/app",0,&mut bytes).unwrap();
                assert_eq!(Contenido::de(&bytes[..n]),expected.content);
                assert_eq!(view.read("/staged",0,&mut bytes).unwrap(),new_bytes.len());
                assert_eq!(bytes,new_bytes);
                assert_eq!(view.read("/keep",0,&mut bytes).unwrap(),9);
                assert_eq!(&bytes[..9],b"untouched");
                drop(view);
                if fail==1{
                    s.ota_publish_image(&mut root,&key,"/bin/app",Some(&old),
                        Some(("/staged",&new)),slots,0).unwrap();
                }else{
                    assert_eq!(s.ota_publish_image(&mut root,&key,"/bin/app",Some(&new),
                        Some(("/staged",&new)),slots,0).unwrap(),selected);
                }
                s.ota_publish_image(&mut root,&key,"/bin/added",None,
                    Some(("/staged",&new)),slots,0).unwrap();
                s.ota_publish_image(&mut root,&key,"/bin/app",Some(&new),None,slots,0).unwrap();
                let mut view=ReadView::open(&mut s,&mut root,&key,id,1,slots).unwrap();
                assert!(view.stat("/bin/app").is_err());
                assert_eq!(view.read("/bin/added",0,&mut bytes).unwrap(),new_bytes.len());
                assert_eq!(bytes,new_bytes);
            }
            // A stale preimage, wrong staged digest or missing parent
            // must fail before any physical write or root publication.
            for variant in 0..3{
                let mut disk=original.clone();
                let mut root=CutRoot{pin:prior,fail:0};
                let mut wrong=new.clone();wrong.content=Contenido::de(b"forged");
                {
                    let mut s=Storage::attach_current(&mut disk,&mut root).unwrap();
                    let result=match variant{
                        0=>s.ota_publish_image(&mut root,&key,"/bin/app",Some(&new),Some(("/staged",&new)),slots,0),
                        1=>s.ota_publish_image(&mut root,&key,"/bin/app",Some(&old),Some(("/staged",&wrong)),slots,0),
                        _=>s.ota_publish_image(&mut root,&key,"/missing/app",None,Some(("/staged",&new)),slots,0),
                    };
                    assert!(result.is_err());
                }
                assert_eq!(root.pin,prior);assert_eq!(disk.data(),original.data());
            }
        }
    }

    #[cfg(feature="a2-confirmation")]
    #[test]
    fn catalog_ota_staging_scope_preserves_unmanaged_files_and_directory_metadata(){
        use super::catalog_write::ota_write::{verify_staging_scope,verify_application_scope};
        let blocks=510;
        let slots=Geometry::with_layout(blocks,Layout::Pairs).unwrap().slots();
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
            layout:Layout::Pairs,physical_blocks:blocks};
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let mut disk=MemBlockDevice::new(blocks);
        let mut root=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut disk,&mut root,&key,request,slots,root_permissions()).unwrap();
        let mut s=Storage::attach_current(&mut disk,&mut root).unwrap();
        let file=layout::InodePermissions{uid:0,gid:0,mode:0o600};
        let etc=s.create_catalog_directory(&mut root,&key,1,"etc",root_permissions(),1,slots,0).unwrap().0;
        let wifi=s.create_catalog_file(&mut root,&key,etc,"wifi.conf",file,2,b"private",slots,0).unwrap().0;
        // var exists already; lib and soso-update are created by staging.
        let var=s.create_catalog_directory(&mut root,&key,1,"var",root_permissions(),1,slots,0).unwrap().0;
        let bin=s.create_catalog_directory(&mut root,&key,1,"bin",root_permissions(),1,slots,0).unwrap().0;
        let app=s.create_catalog_file(&mut root,&key,bin,"app",file,2,b"old",slots,0).unwrap().0;
        let original=s.ota_scope_items(&mut root,&key,slots).unwrap();
        let lib=s.create_catalog_directory(&mut root,&key,var,"lib",root_permissions(),3,slots,0).unwrap().0;
        let base=s.create_catalog_directory(&mut root,&key,lib,"soso-update",root_permissions(),3,slots,0).unwrap().0;
        let op=s.create_catalog_directory(&mut root,&key,base,"txn",root_permissions(),3,slots,0).unwrap().0;
        s.create_catalog_file(&mut root,&key,op,"diario.1",file,3,b"candidate",slots,0).unwrap();
        let staged=s.ota_scope_items(&mut root,&key,slots).unwrap();
        assert!(verify_staging_scope(&original,&staged,"txn").is_ok());
        assert!(verify_staging_scope(&original,&staged,"other").is_err());
        assert!(verify_staging_scope(&staged,&staged,"txn").is_err());
        // Existing ancestor identity and metadata are retained, except
        // directory insertion mtime. No chmod disguised as staging.
        let mut forged=staged.clone();
        let inode=forged.iter_mut().find(|i|i.key==Key::inode(var)).unwrap();
        let Value::Inode{permissions,..}=&mut inode.value else{panic!("inode");};
        permissions.mode=0o777;
        assert!(verify_staging_scope(&original,&forged,"txn").is_err());
        s.replace_catalog_file(&mut root,&key,app,4,b"new",slots,0).unwrap();
        let replaced=s.ota_scope_items(&mut root,&key,slots).unwrap();
        assert!(verify_staging_scope(&original,&replaced,"txn").is_err());
        assert!(verify_application_scope(&original,&replaced,"txn",["bin/app"]).is_ok());
        assert!(verify_application_scope(&original,&replaced,"txn",["etc/wifi.conf"]).is_err());
        assert!(verify_application_scope(&original,&replaced,"txn",["bin/app","bin/app"]).is_err());
        s.replace_catalog_file(&mut root,&key,wifi,4,b"tampered",slots,0).unwrap();
        let tampered=s.ota_scope_items(&mut root,&key,slots).unwrap();
        assert!(verify_staging_scope(&original,&tampered,"txn").is_err());
        assert!(verify_application_scope(&original,&tampered,"txn",["bin/app"]).is_err());
        assert!(verify_application_scope(&original,&tampered,"txn",["bin/app","etc/wifi.conf"]).is_err());
    }

    #[cfg(feature="a2-confirmation")]
    #[test]
    fn catalog_ota_inventory_reads_full_content_and_rejects_external_alias(){
        use super::read_view::ReadView;
        use sosofs::permissions::Identity;
        let mut device=MemBlockDevice::new(510);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
            layout:Layout::Pairs,physical_blocks:510};
        let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
        let slots=256;
        let directory=layout::InodePermissions{uid:0,gid:0,mode:0o755};
        let file=layout::InodePermissions{uid:0,gid:0,mode:0o644};
        provision_empty_catalog(&mut device,&mut authority,&key,request,slots,directory).unwrap();
        let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
        let bin=s.create_catalog_directory(&mut authority,&key,1,"bin",directory,1,slots,0).unwrap().0;
        s.create_catalog_directory(&mut authority,&key,1,"lib",directory,1,slots,0).unwrap();
        let etc=s.create_catalog_directory(&mut authority,&key,1,"etc",directory,1,slots,0).unwrap().0;
        let contents=alloc::vec![0x5a;BLOCK_SIZE+37];
        let ino=s.create_catalog_file(&mut authority,&key,bin,"app",file,2,&contents,slots,0).unwrap().0;
        s.create_catalog_file(&mut authority,&key,etc,"soso-release",file,3,
            b"version=1.0.0\n",slots,0).unwrap();
        s.create_catalog_file(&mut authority,&key,etc,"wifi.conf",file,4,b"private",slots,0).unwrap();
        let id=Identity{uid:0,gid:0,groups:&[]};
        let selected=authority.current().unwrap();
        {
            let mut view=ReadView::open(&mut s,&mut authority,&key,id,1,slots).unwrap();
            let inventory=view.ota_inventory().unwrap();
            assert_eq!(inventory.len(),2);
            assert_eq!(inventory["bin/app"].content,
                soso_update_core::txn::journal::Contenido::de(&contents));
            assert_eq!(inventory["bin/app"].metadata.mode,0o644);
            assert_eq!(inventory["bin/app"].metadata.mtime,2);
            assert_eq!(view.ota_record("/etc/soso-release",4096).unwrap().unwrap(),b"version=1.0.0\n");
            assert!(view.ota_record("/etc/soso-release",1).is_err());
            assert!(view.ota_record("/etc/missing",4096).unwrap().is_none());
        }
        assert_eq!(authority.current().unwrap(),selected);
        // Even an alias outside the managed roots invalidates the
        // assumption that applying this managed path is independent.
        s.link_catalog_file(&mut authority,&key,ino,1,"alias",5,slots,0).unwrap();
        let mut view=ReadView::open(&mut s,&mut authority,&key,id,1,slots).unwrap();
        assert!(view.ota_inventory().is_err());
    }

    #[test]
    fn mounted_root_serves_each_caller_with_its_own_permissions(){
        use super::read_view::{ViewError,root::{Root,RootView}};
        use sosofs::permissions::Identity;
        let mut device=MemBlockDevice::new(158);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
            layout:Layout::Pairs,physical_blocks:158};
        let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut device,&mut authority,&key,request,80,root_permissions()).unwrap();
        let program:Vec<u8>=(0..9000u32).map(|n|n as u8).collect();
        {
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let bin=s.create_catalog_directory(&mut authority,&key,1,"bin",root_permissions(),1,80,0).unwrap().0;
            s.create_catalog_file(&mut authority,&key,bin,"init",root_permissions(),2,&program,80,0).unwrap();
            let private=layout::InodePermissions{uid:1000,gid:100,mode:0o700};
            let home=s.create_catalog_directory(&mut authority,&key,1,"home",private,3,80,0).unwrap().0;
            s.create_catalog_file(&mut authority,&key,home,"note",private,4,b"mine",80,0).unwrap();
        }
        let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
        let mut root=RootView::open(&mut s,&mut authority,&key,80).unwrap();
        let admin=Identity{uid:0,gid:0,groups:&[]};
        let user=Identity{uid:1000,gid:100,groups:&[]};
        for (path,canonical) in [("/","/"),("/..","/"),("//bin/.//init","/bin/init"),
            ("/bin/../bin/","/bin"),("/../bin/init","/bin/init")]{
            assert_eq!(root.lookup(admin,path).unwrap().path,canonical);
        }
        for (path,error) in [("bin",ViewError::InvalidPath),("/bin/none",ViewError::NotFound),
            ("/bin/init/",ViewError::NotDirectory),("/bin/init/..",ViewError::NotDirectory),
            ("/home/note",ViewError::Denied),("/home/..",ViewError::Denied)]{
            assert_eq!(root.lookup(admin,path).err(),Some(error),"{path}");
        }
        // The same mount, for somebody else.
        let note=root.lookup(user,"/home/note").unwrap();
        assert_eq!(note.stat.size,4);assert_eq!(root.stat(note.ino).unwrap(),note.stat);
        let mut out=[9;8];
        assert_eq!(root.read(user,note.ino,1,&mut out).unwrap(),3);
        assert_eq!(&out,b"ine\0\0\0\0\0");
        assert_eq!(root.read(admin,note.ino,0,&mut out),Err(ViewError::Denied));
        assert_eq!(out,[0;8]);
        let names=root.list(admin,layout::ROOT_INODE).unwrap();
        assert_eq!(names.iter().map(|n|n.0.as_str()).collect::<Vec<_>>(),["bin","home"]);
        assert_eq!(names[0].1,root.lookup(admin,"/bin").unwrap().ino);
        assert_eq!(root.list(admin,names[1].1),Err(ViewError::Denied));
        assert_eq!(root.load(user,"/bin/init",16384).unwrap(),program);
        assert_eq!(root.load(user,"/bin/init",8999),Err(ViewError::Limit));
        assert_eq!(root.load(user,"/bin",16384),Err(ViewError::Denied));
        assert_eq!(root.load(user,"/home/nothing",16384),Err(ViewError::NotFound));
        // Refusals do not close the mount for the others.
        assert_eq!(root.load(admin,"/bin/init",16384).unwrap(),program);
    }

    #[test]
    fn mounted_root_asks_the_authority_on_recheck_and_closes_on_a_newer_root(){
        use super::read_view::{ViewError,root::{Root,RootView}};
        use sosofs::permissions::Identity;
        use core::cell::Cell;
        struct Watched<'a>{inner:FreshAuthority,asked:&'a Cell<u32>,newer:&'a Cell<bool>}
        impl RootAuthority for Watched<'_>{
            fn current(&mut self)->Result<RootPin,Error>{
                self.asked.set(self.asked.get()+1);
                let mut pin=self.inner.current()?;
                if self.newer.get(){pin.generation+=1;}
                Ok(pin)
            }
            fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
                self.inner.compare_exchange(old,next)
            }
            fn physical_floor(&mut self,root:RootCommitment,blocks:u64)->Result<u64,Error>{
                self.inner.physical_floor(root,blocks)
            }
        }
        let mut device=MemBlockDevice::new(158);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
            layout:Layout::Pairs,physical_blocks:158};
        let mut inner=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut device,&mut inner,&key,request,80,root_permissions()).unwrap();
        let (asked,newer)=(Cell::new(0),Cell::new(false));
        let mut authority=Watched{inner,asked:&asked,newer:&newer};
        let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
        let mut root=RootView::open(&mut s,&mut authority,&key,80).unwrap();
        let admin=Identity{uid:0,gid:0,groups:&[]};
        let mounted=asked.get();assert!(mounted>0);
        root.lookup(admin,"/").unwrap();root.list(admin,layout::ROOT_INODE).unwrap();
        assert_eq!(asked.get(),mounted);
        root.recheck().unwrap();assert_eq!(asked.get(),mounted+1);
        newer.set(true);
        root.lookup(admin,"/").unwrap();
        assert_eq!(root.recheck(),Err(ViewError::Storage(Error::Authentication)));
        newer.set(false);
        assert!(root.recheck().is_err() && root.lookup(admin,"/").is_err());
    }

    #[test]
    fn mounted_root_changes_follow_permissions_and_survive_reopening(){
        use super::read_view::{ViewError,root::{Root,RootView}};
        use sosofs::permissions::Identity;
        for layout in [Layout::Pairs,Layout::Packed]{
            let blocks=match layout{Layout::Pairs=>200,Layout::Packed=>242};
            let mut device=MemBlockDevice::new(blocks);
            let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
            let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,layout,physical_blocks:blocks};
            let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
            provision_empty_catalog(&mut device,&mut authority,&key,request,300,root_permissions()).unwrap();
            let admin=Identity{uid:0,gid:0,groups:&[]};
            let user=Identity{uid:1000,gid:100,groups:&[7]};
            let long:Vec<u8>=(0..5000u32).map(|n|(n%251) as u8).collect();
            let (note,moved);
            {
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                let mut root=RootView::open(&mut s,&mut authority,&key,300).unwrap();
                root.create(admin,"/tmp",0o777,true,1).unwrap();
                root.chmod(admin,"/tmp",0o1777).unwrap();
                assert_eq!(root.create(user,"/mine",0o600,false,2),Err(ViewError::Denied));
                assert_eq!(root.create(admin,"/tmp",0o700,true,2),Err(ViewError::Exists));
                assert_eq!(root.create(admin,"/none/x",0o600,false,2),Err(ViewError::NotFound));
                note=root.create(user,"/tmp/note",0o600,false,3).unwrap();
                assert_eq!(root.write(user,note,None,b"hello",4).unwrap(),5);
                assert_eq!(root.write(user,note,None,b" world",5).unwrap(),11);
                assert_eq!(root.write(user,note,Some(1),b"E",6).unwrap(),2);
                assert_eq!(root.write(admin,note,None,b"x",6),Err(ViewError::Denied));
                let mut out=[0;16];
                assert_eq!(root.read(user,note,0,&mut out).unwrap(),11);
                assert_eq!(&out[..11],b"hEllo world");
                // Shrinking and growing never brings the old bytes back.
                root.resize(user,note,3,7).unwrap();root.resize(user,note,8,8).unwrap();
                assert!(root.graph_is_exact());
                assert_eq!(root.read(user,note,0,&mut out).unwrap(),8);
                assert_eq!(&out[..8],b"hEl\0\0\0\0\0");
                assert_eq!(root.write(user,note,Some(u64::MAX),b"x",8),Err(ViewError::NoSpace));
                // Across blocks, leaving a hole.
                assert_eq!(root.write(user,note,Some(4090),&long,9).unwrap(),9090);
                assert!(root.graph_is_exact());
                let mut big=alloc::vec![9;9090];
                assert_eq!(root.read(user,note,0,&mut big).unwrap(),9090);
                assert!(&big[..3]==b"hEl" && big[3..4090].iter().all(|&b|b==0) && big[4090..]==long[..]);
                // The sticky directory and the owner protect it from others.
                for result in [root.remove(admin,"/tmp/missing",None,10).err(),
                    root.chmod(admin,"/tmp/note",0o666).err(),root.utime(admin,"/tmp/note",1).err(),
                    root.link(admin,"/tmp/note","/alias",1).err(),
                    root.chown(admin,"/tmp/note",Some(0),None,false).err(),
                    root.chown(user,"/tmp/note",None,Some(8),false).err()]{
                    assert!(matches!(result,Some(ViewError::Denied|ViewError::NotFound)));
                }
                let other=Identity{uid:2,gid:2,groups:&[]};
                assert_eq!(root.remove(other,"/tmp/note",None,10),Err(ViewError::Denied));
                assert_eq!(root.rename(other,"/tmp/note","/tmp/o",10),Err(ViewError::Denied));
                root.chown(user,"/tmp/note",None,Some(7),false).unwrap();
                root.utime(user,"/tmp/note",77).unwrap();
                let stat=root.stat(note).unwrap();
                assert_eq!((stat.permissions.gid,stat.mtime),(7,77));
                // Names: link, replace, types and a directory below itself.
                root.link(user,"/tmp/note","/tmp/also",11).unwrap();
                assert!(root.graph_is_exact());
                moved=root.create(user,"/tmp/dir",0o700,true,12).unwrap();
                let inside=root.create(user,"/tmp/dir/in",0o700,true,12).unwrap();
                assert_eq!(root.rename(user,"/tmp/dir","/tmp/dir/in/x",13),Err(ViewError::InvalidPath));
                assert_eq!(root.rename(user,"/tmp/dir","/tmp/note",13),Err(ViewError::NotDirectory));
                assert_eq!(root.rename(user,"/tmp/note","/tmp/dir",13),Err(ViewError::NotFile));
                assert_eq!(root.remove(user,"/tmp/dir",None,13),Err(ViewError::NotEmpty));
                assert_eq!(root.remove(user,"/tmp/dir",Some(layout::FT_FILE),13),Err(ViewError::NotFile));
                root.rename(user,"/tmp/dir","/tmp/moved",14).unwrap();
                assert_eq!(root.locate(user,inside,"/tmp/dir/in").unwrap(),"/tmp/moved/in");
                root.remove(user,"/tmp/moved/in",Some(layout::FT_DIR),15).unwrap();
                assert_eq!(root.locate(user,inside,"/tmp/dir/in"),Err(ViewError::NotFound));
                let new=root.create(user,"/tmp/new",0o600,false,16).unwrap();
                root.write(user,new,None,b"second",16).unwrap();
                root.rename(user,"/tmp/new","/tmp/note",17).unwrap();
                assert!(root.graph_is_exact());
                assert_eq!(root.load(user,"/tmp/note",64),Err(ViewError::Denied));
                // The replaced file lives on under its other name, and
                // disappears for whoever holds it once that one is gone.
                assert_eq!(root.stat(note).unwrap().size,9090);
                root.remove(user,"/tmp/also",None,18).unwrap();
                assert!(root.graph_is_exact());
                assert_eq!(root.stat(note),Err(ViewError::NotFound));
                assert_eq!(root.write(user,note,None,b"x",18),Err(ViewError::NotFound));
                root.recheck().unwrap();
            }
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let mut root=RootView::open(&mut s,&mut authority,&key,300).unwrap();
            let tmp=root.lookup(user,"/tmp").unwrap().ino;
            let names=root.list(user,tmp).unwrap();
            assert_eq!(names.iter().map(|n|n.0.as_str()).collect::<Vec<_>>(),["moved","note"]);
            assert_eq!(names[0].1,moved);
            let found=root.lookup(user,"/tmp/note").unwrap();
            let mut out=[0;8];
            assert_eq!(root.read(user,found.ino,0,&mut out).unwrap(),6);
            assert_eq!(&out[..6],b"second");
        }
    }

    #[test]
    fn mounted_root_tells_its_space_and_its_changes(){
        use super::read_view::root::{Root,RootView};
        use sosofs::permissions::Identity;
        let id=Identity{uid:0,gid:0,groups:&[]};
        for layout in [Layout::Pairs,Layout::Packed]{
            let blocks=match layout{Layout::Pairs=>300,Layout::Packed=>602};
            let mut device=MemBlockDevice::new(blocks);
            let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
            let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,layout,physical_blocks:blocks};
            let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
            provision_empty_catalog(&mut device,&mut authority,&key,request,700,root_permissions()).unwrap();
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let mut root=RootView::open(&mut s,&mut authority,&key,700).unwrap().gather_changes();
            let file=root.create(id,"/f",0o600,false,1).unwrap();
            root.sync().unwrap();
            let (total,before)=root.space().unwrap();
            assert!(before>40 && before<total && total<blocks,"{layout:?} {before} {total}");
            let changes=root.changes();
            assert_eq!(changes,1);
            // Counted from the call, also before it is durable.
            root.write(id,file,None,&[7;40*BLOCK_SIZE],2).unwrap();
            assert_eq!(root.space().unwrap(),(total,before-40));
            root.sync().unwrap();
            let after=root.space().unwrap().1;
            // Whole groups are taken and given back.
            let group=match layout{Layout::Pairs=>1,Layout::Packed=>RECORDS_PER_GROUP};
            assert!(after+40<before+group,"{layout:?} {before} {after}");
            assert!(root.create(id,"/f",0o600,false,3).is_err());
            root.lookup(id,"/f").unwrap();
            assert_eq!(root.changes(),changes+1);
            root.resize(id,file,0,3).unwrap();root.sync().unwrap();
            assert!(root.space().unwrap().1>after);
            assert_eq!(root.stat(file).unwrap().nlink,1);
        }
    }

    #[test]
    fn mounted_root_follows_symbolic_links(){
        use super::read_view::{ViewError,root::{Root,RootView}};
        use sosofs::permissions::Identity;
        let id=Identity{uid:0,gid:0,groups:&[]};
        let other=Identity{uid:5,gid:5,groups:&[]};
        for layout in [Layout::Pairs,Layout::Packed]{for gathers in [false,true]{
            let blocks=match layout{Layout::Pairs=>300,Layout::Packed=>602};
            let mut device=MemBlockDevice::new(blocks);
            let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
            let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,layout,physical_blocks:blocks};
            let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
            provision_empty_catalog(&mut device,&mut authority,&key,request,700,root_permissions()).unwrap();
            let longest="x".repeat(layout::SYMLINK_MAX);
            {
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                let mut root=RootView::open(&mut s,&mut authority,&key,700).unwrap();
                if gathers{root=root.gather_changes();}
                root.create(id,"/d",0o755,true,1).unwrap();
                let file=root.create(id,"/d/file",0o600,false,1).unwrap();
                root.write(id,file,None,b"data",1).unwrap();
                root.create(id,"/closed",0o700,true,1).unwrap();
                for (target,path) in [("file","/d/rel"),("/d","/abs"),("d/../abs/rel","/far"),("two","/one"),
                    ("one","/two"),("nothing","/lost"),("/closed/x","/shut"),("/d/","/slash"),("file/","/d/bad")]{
                    root.symlink(id,target,path,2).unwrap();
                    assert_eq!(root.read_link(id,path).unwrap(),target);
                }
                // Followed wherever it is, and the path says where it ended.
                for (path,canonical) in [("/abs","/d"),("/abs/","/d"),("/abs/..","/"),("/abs/rel","/d/file"),
                    ("/far","/d/file"),("/slash/file","/d/file")]{
                    assert_eq!(root.lookup(id,path).unwrap().path,canonical,"{path}");
                }
                for (who,path,error) in [(id,"/one",ViewError::Symlink),(id,"/one/x",ViewError::Symlink),
                    (id,"/lost",ViewError::NotFound),(id,"/d/bad",ViewError::NotDirectory),
                    (id,"/far/",ViewError::NotDirectory),(other,"/shut",ViewError::Denied)]{
                    assert_eq!(root.lookup(who,path).err(),Some(error),"{path}");
                }
                // The link itself, also when it leads nowhere.
                let link=root.entry(id,"/abs").unwrap();
                assert_eq!((link.path.as_str(),link.stat.file_type,link.stat.size),("/abs",layout::FT_SYMLINK,2));
                assert_eq!(link.stat.permissions.mode,0o777);
                assert_eq!(root.entry(id,"/abs/").unwrap().path,"/d");
                assert_eq!(root.entry(id,"/abs/rel").unwrap().path,"/d/rel");
                assert_eq!(root.entry(id,"/lost").unwrap().stat.file_type,layout::FT_SYMLINK);
                assert_eq!(root.read_link(id,"/d"),Err(ViewError::InvalidPath));
                assert_eq!(root.write(id,link.ino,None,b"x",3),Err(ViewError::NotFile));
                assert_eq!(root.resize(id,link.ino,0,3),Err(ViewError::NotFile));
                let mut out=[0;4];
                assert!(root.read(id,link.ino,0,&mut out).is_err());
                // Refused without closing the mount.
                assert_eq!(root.symlink(id,"",  "/e",3),Err(ViewError::InvalidPath));
                assert_eq!(root.symlink(id,"a\0b","/e",3),Err(ViewError::InvalidPath));
                assert_eq!(root.symlink(id,&alloc::format!("{longest}x"),"/e",3),Err(ViewError::InvalidPath));
                assert_eq!(root.symlink(id,"d","/abs",3),Err(ViewError::Exists));
                assert_eq!(root.symlink(other,"d","/e",3),Err(ViewError::Denied));
                assert_eq!(root.create(id,"/lost",0o600,false,3),Err(ViewError::Exists));
                root.symlink(id,&longest,"/longest",3).unwrap();
                assert_eq!(root.read_link(id,"/longest").unwrap(),longest);
                // Changes through a link reach what it leads to; the names of
                // links come and go by themselves.
                root.chmod(id,"/far",0o640).unwrap();
                assert_eq!(root.stat(file).unwrap().permissions.mode,0o640);
                assert_eq!(root.rename(id,"/d","/abs/inside",4),Err(ViewError::InvalidPath));
                root.rename(id,"/abs/file","/abs/moved",4).unwrap();
                assert_eq!(root.lookup(id,"/abs/rel").err(),Some(ViewError::NotFound));
                root.rename(id,"/abs/moved","/abs/file",4).unwrap();
                assert_eq!(root.remove(id,"/abs",Some(layout::FT_DIR),5),Err(ViewError::NotDirectory));
                root.remove(id,"/abs",Some(layout::FT_FILE),5).unwrap();
                root.remove(id,"/one",None,5).unwrap();
                root.rename(id,"/slash","/two",5).unwrap();
                assert_eq!(root.lookup(id,"/two/rel").unwrap().ino,file);
                assert_eq!(root.lookup(id,"/abs").err(),Some(ViewError::NotFound));
                root.sync().unwrap();
                assert!(root.graph_is_exact());
            }
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let mut root=RootView::open(&mut s,&mut authority,&key,700).unwrap();
            assert_eq!(root.read_link(id,"/two").unwrap(),"/d/");
            assert_eq!(root.read_link(id,"/longest").unwrap(),longest);
            let found=root.lookup(id,"/two/rel").unwrap();
            let mut out=[0;4];
            assert_eq!(root.read(id,found.ino,0,&mut out).unwrap(),4);
            assert_eq!(&out,b"data");
        }}
    }

    /// Shared with the test while a storage holds it. Counts the reads of
    /// each block and can spoil one write without reporting an error.
    struct Probe<'a>{disk:&'a core::cell::RefCell<MemBlockDevice>,
        reads:&'a core::cell::RefCell<BTreeMap<u64,usize>>,spoil:usize,writes:usize}
    impl BlockDevice for Probe<'_>{
        fn block_count(&self)->u64{self.disk.borrow().block_count()}
        fn read_block(&mut self,b:u64,buf:&mut Block)->Result<(),BlockError>{
            *self.reads.borrow_mut().entry(b).or_default()+=1;
            self.disk.borrow_mut().read_block(b,buf)
        }
        fn write_block(&mut self,b:u64,buf:&Block)->Result<(),BlockError>{
            self.writes+=1;
            let mut data=*buf;
            if self.writes==self.spoil{data[0]^=1;}
            self.disk.borrow_mut().write_block(b,&data)
        }
        fn flush(&mut self)->Result<(),BlockError>{Ok(())}
    }

    #[test]
    fn mounted_root_change_reads_back_only_new_data(){
        use core::cell::RefCell;
        use super::read_view::{ViewError,root::{Root,RootView}};
        use sosofs::permissions::Identity;
        let id=Identity{uid:0,gid:0,groups:&[]};
        for layout in [Layout::Pairs,Layout::Packed]{
            let blocks=match layout{Layout::Pairs=>200,Layout::Packed=>242};
            let mut base=MemBlockDevice::new(blocks);
            let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
            let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,layout,physical_blocks:blocks};
            let mut genesis=FreshAuthority{request,current:None,authorized:true,fail:0};
            provision_empty_catalog(&mut base,&mut genesis,&key,request,300,root_permissions()).unwrap();
            let content:Vec<u8>=(0..6*BLOCK_SIZE).map(|n|(n%251) as u8).collect();
            let (big,small);
            {
                let mut s=Storage::attach_current(&mut base,&mut genesis).unwrap();
                let mut root=RootView::open(&mut s,&mut genesis,&key,300).unwrap();
                big=root.create(id,"/big",0o600,false,1).unwrap();
                root.write(id,big,None,&content,1).unwrap();
                small=root.create(id,"/small",0o600,false,1).unwrap();
                root.write(id,small,None,b"old data",1).unwrap();
            }
            let pin=genesis.current().unwrap();
            // Every write spoiled in silence, one at a time, is noticed
            // before the new root is selected.
            let reads=RefCell::new(BTreeMap::new());
            let run=|spoil:usize|->(bool,usize){
                let disk=RefCell::new(base.clone());
                let mut probe=Probe{disk:&disk,reads:&reads,spoil,writes:0};
                let mut authority=Authority{pin,fail:0};
                let ok={
                    let mut s=Storage::attach_current(&mut probe,&mut authority).unwrap();
                    let mut root=RootView::open(&mut s,&mut authority,&key,300).unwrap();
                    root.write(id,small,Some(0),b"new",2).is_ok()
                };
                let writes=probe.writes;
                assert_eq!(authority.pin!=pin,ok,"{layout:?} {spoil}");
                let mut s=Storage::attach_current(&mut probe,&mut authority).unwrap();
                let mut root=RootView::open(&mut s,&mut authority,&key,300).unwrap();
                let mut out=[0;64];
                let n=root.read(id,small,0,&mut out).unwrap();
                assert_eq!(&out[..n],if ok{b"new data"}else{b"old data"});
                (ok,writes)
            };
            let (ok,writes)=run(0);
            assert!(ok && writes>2);
            for spoil in 1..=writes{assert!(!run(spoil).0,"{layout:?} {spoil}");}

            let disk=RefCell::new(base.clone());
            let mut probe=Probe{disk:&disk,reads:&reads,spoil:0,writes:0};
            let mut authority=Authority{pin,fail:0};
            {
                let mut s=Storage::attach_current(&mut probe,&mut authority).unwrap();
                let mut root=RootView::open(&mut s,&mut authority,&key,300).unwrap();
                // Its data blocks are the ones that reading it takes once.
                let mut out=alloc::vec![0;content.len()];
                reads.borrow_mut().clear();
                assert_eq!(root.read(id,big,0,&mut out).unwrap(),content.len());
                assert!(out==content);
                let data:Vec<u64>=reads.borrow().iter().filter(|(_,n)|**n==1).map(|(b,_)|*b).collect();
                assert_eq!(data.len(),match layout{Layout::Pairs=>12,Layout::Packed=>6});
                reads.borrow_mut().clear();
                root.write(id,small,Some(0),b"new",2).unwrap();
                root.create(id,"/other",0o600,false,3).unwrap();
                root.resize(id,small,2,4).unwrap();
                assert!(data.iter().all(|b|!reads.borrow().contains_key(b)),"{layout:?}");
                assert!(root.graph_is_exact());
                // Damage to what a change does not touch does not stop it.
                // Whoever reads that file finds out, and so does a mount.
                let mut block=[0;BLOCK_SIZE];
                disk.borrow_mut().read_block(data[0],&mut block).unwrap();
                block[100]^=1;
                disk.borrow_mut().write_block(data[0],&block).unwrap();
                root.write(id,small,None,b"x",5).unwrap();
                assert!(matches!(root.read(id,big,0,&mut out),Err(ViewError::Storage(_))));
                assert!(out.iter().all(|&b|b==0) && root.stat(small).is_err());
            }
            let mut s=Storage::attach_current(&mut probe,&mut authority).unwrap();
            assert!(RootView::open(&mut s,&mut authority,&key,300).is_err());
        }
    }

    /// A root with many files, so that the catalog has several levels. Each
    /// change also compares its plan with the one for the whole catalog.
    #[test]
    fn mounted_root_partial_plans_match_the_whole_catalog(){
        use super::read_view::root::{Root,RootView};
        use sosofs::permissions::Identity;
        let id=Identity{uid:0,gid:0,groups:&[]};
        for (files,removed) in [(120,26),(400,3)]{
            let mut device=MemBlockDevice::new(600);
            let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
            let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
                layout:Layout::Pairs,physical_blocks:600};
            let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
            provision_empty_catalog(&mut device,&mut authority,&key,request,400,root_permissions()).unwrap();
            {
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                s.seed_empty_files_for_test(&mut authority,&key,1,files,root_permissions(),400).unwrap();
            }
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let mut root=RootView::open(&mut s,&mut authority,&key,400).unwrap();
            // Whole leaves of inodes disappear, and names all over the tree.
            for n in 40..40+removed{root.remove(id,&alloc::format!("/file-{n:05}"),None,2).unwrap();}
            let dir=root.create(id,"/dir",0o700,true,3).unwrap();
            for n in 0..3{root.rename(id,&alloc::format!("/file-{n:05}"),&alloc::format!("/dir/{n}"),4).unwrap();}
            root.rename(id,"/dir/1","/dir/2",5).unwrap();
            root.link(id,"/dir/0","/also",6).unwrap();
            // In the middle of the tree: extents split the leaf in two.
            let ino=root.lookup(id,"/file-00010").unwrap().ino;
            let content:Vec<u8>=(0..15*BLOCK_SIZE).map(|n|(n%249) as u8).collect();
            root.write(id,ino,Some(0),&content,7).unwrap();
            root.write(id,ino,Some(5000),b"patched",8).unwrap();
            root.chmod(id,"/file-00010",0o700).unwrap();
            assert!(root.graph_is_exact());
            root.resize(id,ino,4100,9).unwrap();
            root.remove(id,"/file-00010",None,10).unwrap();
            assert!(root.graph_is_exact());
            let mut names:Vec<_>=root.list(id,dir).unwrap().into_iter().map(|n|n.0).collect();
            names.sort();
            assert_eq!(names,["0","2"]);
            assert_eq!(root.list(id,1).unwrap().len(),files-removed-3-1+2);
        }
    }

    #[test]
    fn mounted_root_change_opens_only_its_part_of_the_tree(){
        use core::cell::RefCell;
        use super::read_view::root::{Root,RootView};
        use sosofs::permissions::Identity;
        let id=Identity{uid:0,gid:0,groups:&[]};
        let mut base=MemBlockDevice::new(600);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
            layout:Layout::Pairs,physical_blocks:600};
        let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut base,&mut authority,&key,request,400,root_permissions()).unwrap();
        {
            let mut s=Storage::attach_current(&mut base,&mut authority).unwrap();
            s.seed_empty_files_for_test(&mut authority,&key,1,400,root_permissions(),400).unwrap();
        }
        let disk=RefCell::new(base);let reads=RefCell::new(BTreeMap::new());
        let mut probe=Probe{disk:&disk,reads:&reads,spoil:0,writes:0};
        let mut s=Storage::attach_current(&mut probe,&mut authority).unwrap();
        let mut root=RootView::open(&mut s,&mut authority,&key,400).unwrap();
        root.plan_once();
        let ino=root.lookup(id,"/file-00200").unwrap().ino;
        reads.borrow_mut().clear();
        root.write(id,ino,Some(0),b"content",2).unwrap();
        // The check before publishing reads each node once. Only the path to
        // the file, the bitmap and what was written are read more often.
        let reads=reads.borrow();
        let again=reads.values().filter(|n|**n>1).count();
        assert!(reads.len()>100 && again<40,"{} {again}",reads.len());
    }

    #[test]
    fn kept_block_is_checked_again_when_its_file_changes_size(){
        use super::read_view::root::{Root,RootView};
        use sosofs::permissions::Identity;
        let id=Identity{uid:0,gid:0,groups:&[]};
        let mut base=MemBlockDevice::new(200);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
            layout:Layout::Pairs,physical_blocks:200};
        let mut genesis=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut base,&mut genesis,&key,request,300,root_permissions()).unwrap();
        let (short,full);
        {
            let mut s=Storage::attach_current(&mut base,&mut genesis).unwrap();
            let mut root=RootView::open(&mut s,&mut genesis,&key,300).unwrap();
            short=root.create(id,"/short",0o600,false,1).unwrap();
            root.write(id,short,None,b"hello world",1).unwrap();
            full=root.create(id,"/full",0o600,false,1).unwrap();
            root.write(id,full,None,&[7;BLOCK_SIZE],1).unwrap();
        }
        let pin=genesis.current().unwrap();
        // Leaving bytes in use beyond the end is refused; zeros are not.
        for (ino,size,accepted) in [(short,20,true),(short,5000,true),(short,10,false),
            (full,BLOCK_SIZE as u64-1,false),(full,2*BLOCK_SIZE as u64,true)]{
            let mut device=base.clone();let mut authority=Authority{pin,fail:0};
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let result=s.set_size_only_for_test(&mut authority,&key,ino,size,300);
            assert_eq!(result.is_ok(),accepted,"{ino} {size}");
            assert_eq!(authority.pin!=pin,accepted);
        }
    }

    #[test]
    fn mounted_root_when_full_still_serves_and_lets_files_go(){
        use super::read_view::{ViewError,root::{Root,RootView}};
        use sosofs::permissions::Identity;
        for layout in [Layout::Pairs,Layout::Packed]{
            let blocks=match layout{Layout::Pairs=>64,Layout::Packed=>182};
            let mut device=MemBlockDevice::new(blocks);
            let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
            let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,layout,physical_blocks:blocks};
            let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
            provision_empty_catalog(&mut device,&mut authority,&key,request,300,root_permissions()).unwrap();
            let id=Identity{uid:0,gid:0,groups:&[]};
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let mut root=RootView::open(&mut s,&mut authority,&key,300).unwrap();
            let ino=root.create(id,"/big",0o600,false,1).unwrap();
            let mut size=0;
            let full=loop{
                match root.write(id,ino,None,&[7;BLOCK_SIZE],2){Ok(end)=>size=end,Err(e)=>break e}
                assert!(size<blocks*BLOCK_SIZE as u64);
            };
            assert_eq!(full,ViewError::NoSpace);
            assert!(size>=2*BLOCK_SIZE as u64);
            let before=root.stat(ino).unwrap();
            assert_eq!(root.write(id,ino,None,&[7;8*BLOCK_SIZE],3),Err(ViewError::NoSpace));
            assert_eq!(root.stat(ino).unwrap(),before);
            let mut out=[0;16];
            assert_eq!(root.read(id,ino,size-16,&mut out).unwrap(),16);
            assert_eq!(out,[7;16]);
            root.recheck().unwrap();
            // What frees space has room of its own.
            root.resize(id,ino,BLOCK_SIZE as u64+5,4).unwrap();
            root.write(id,ino,None,&[8;100],5).unwrap();
            root.remove(id,"/big",None,6).unwrap();
            assert!(root.list(id,layout::ROOT_INODE).unwrap().is_empty());
        }
    }

    #[test]
    fn mounted_root_closes_on_a_cut_and_reopens_before_or_after_the_change(){
        use super::read_view::{ViewError,root::{Root,RootView}};
        use sosofs::permissions::Identity;
        let id=Identity{uid:0,gid:0,groups:&[]};
        for layout in [Layout::Pairs,Layout::Packed]{
            let blocks=match layout{Layout::Pairs=>40,Layout::Packed=>152};
            let mut base=MemBlockDevice::new(blocks);
            let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
            let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,layout,physical_blocks:blocks};
            let mut genesis=FreshAuthority{request,current:None,authorized:true,fail:0};
            provision_empty_catalog(&mut base,&mut genesis,&key,request,300,root_permissions()).unwrap();
            {
                let mut s=Storage::attach_current(&mut base,&mut genesis).unwrap();
                s.create_catalog_file(&mut genesis,&key,1,"file",root_permissions(),1,b"old data",300,0).unwrap();
            }
            let pin=genesis.current().unwrap();
            // Returns whether the call succeeded, the writes and what is there.
            let run=|fail_at:usize,fail:u8|->(bool,usize,Vec<u8>){
                let mut cut=CutDevice{device:base.clone(),fail_at,writes:0};
                let mut authority=Authority{pin,fail};
                let ok={
                    let mut s=Storage::attach_current(&mut cut,&mut authority).unwrap();
                    let mut root=RootView::open(&mut s,&mut authority,&key,300).unwrap();
                    let ino=root.lookup(id,"/file").unwrap().ino;
                    let result=root.write(id,ino,Some(0),b"new",2);
                    if result.is_err(){
                        assert!(matches!(result,Err(ViewError::Storage(_))));
                        // Nobody is served from a root in doubt.
                        assert!(root.lookup(id,"/").is_err() && root.stat(ino).is_err());
                        assert!(root.write(id,ino,Some(0),b"new",3).is_err() && root.recheck().is_err());
                    }
                    result.is_ok()
                };
                let writes=cut.writes;
                authority.fail=0;
                let mut s=Storage::attach_current(&mut cut,&mut authority).unwrap();
                let mut root=RootView::open(&mut s,&mut authority,&key,300).unwrap();
                let data=root.load(id,"/file",64).unwrap();
                // A change that was cut short does not get in the way.
                root.create(id,"/after",0o600,false,4).unwrap();
                (ok,writes,data)
            };
            let (ok,writes,data)=run(0,0);
            assert!(ok && writes>0 && data==b"new data");
            for at in 1..=writes{
                let (ok,_,data)=run(at,0);
                assert!(!ok && data==b"old data","{layout:?} {at}");
            }
            assert_eq!(run(0,1).2,b"old data");
            // Selected, but the answer was lost.
            let (ok,_,data)=run(0,2);
            assert!(!ok && data==b"new data");
        }
    }

    /// The same calls on two volumes: one publishes each of them and the
    /// other groups them. Nobody can tell them apart, also after reopening.
    #[test]
    fn grouped_root_answers_like_one_that_publishes_every_change(){
        use super::read_view::{Stat,ViewError,root::{Root,RootView}};
        use alloc::string::String;
        use sosofs::permissions::Identity;
        let id=Identity{uid:0,gid:0,groups:&[]};
        fn act(root:&mut dyn Root,id:Identity<'_>,dice:[u64;4],now:u64)->Result<u64,ViewError>{
            let path=|n:u64|if n%3==0{alloc::format!("/d/{}",n%4)}else{alloc::format!("/{}",n%7)};
            let (one,two)=(path(dice[1]),path(dice[2]));
            let fill=alloc::vec![(now%250) as u8+1;(dice[3]%6000) as usize+1];
            match dice[0]%12{
                1 if dice[0]%24==13=>root.symlink(id,&two,&one,now).map(|()|0),
                0|1=>root.create(id,&one,0o600,false,now),
                2=>root.create(id,&one,0o700,true,now),
                3=>root.remove(id,&one,None,now).map(|()|0),
                4=>root.rename(id,&one,&two,now).map(|()|0),
                5=>root.link(id,&one,&two,now).map(|()|0),
                6=>root.chmod(id,&one,0o700|(dice[2]%8) as u16).map(|()|0),
                7=>root.utime(id,&one,dice[3]).map(|()|0),
                8=>{let ino=root.lookup(id,&one)?.ino;root.resize(id,ino,dice[3]%15000,now).map(|()|0)},
                9=>{let ino=root.lookup(id,&one)?.ino;root.write(id,ino,None,&fill,now)},
                _=>{let ino=root.lookup(id,&one)?.ino;root.write(id,ino,Some(dice[2]%12000),&fill,now)},
            }
        }
        fn everything(root:&mut dyn Root,id:Identity<'_>)->Vec<(String,u64,Stat,Vec<u8>)>{
            let mut all=Vec::new();
            let mut left=alloc::vec![String::from("/")];
            while let Some(dir)=left.pop(){
                let ino=root.lookup(id,&dir).unwrap().ino;
                assert!(root.locate(id,ino,"/nowhere").unwrap().len()<=dir.len());
                for (name,ino) in root.list(id,ino).unwrap(){
                    let path=alloc::format!("{dir}{name}");
                    let stat=root.stat(ino).unwrap();
                    let mut bytes=Vec::new();
                    if stat.file_type==layout::FT_DIR{left.push(alloc::format!("{path}/"));}
                    else if stat.file_type==layout::FT_SYMLINK{bytes=root.read_link(id,&path).unwrap().into_bytes();}
                    else{
                        bytes.resize(stat.size as usize,9);
                        assert_eq!(root.read(id,ino,0,&mut bytes).unwrap(),bytes.len());
                    }
                    all.push((path,ino,stat,bytes));
                }
            }
            all
        }
        for layout in [Layout::Pairs,Layout::Packed]{
            let blocks=match layout{Layout::Pairs=>700,Layout::Packed=>1802};
            let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
            let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,layout,physical_blocks:blocks};
            let fresh=||{
                let mut device=MemBlockDevice::new(blocks);
                let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
                provision_empty_catalog(&mut device,&mut authority,&key,request,2000,root_permissions()).unwrap();
                (device,authority)
            };
            let ((mut single,mut first),(mut several,mut second))=(fresh(),fresh());
            let (last,syncs)={
                let mut s=Storage::attach_current(&mut single,&mut first).unwrap();
                let mut plain=RootView::open(&mut s,&mut first,&key,2000).unwrap();
                let mut s=Storage::attach_current(&mut several,&mut second).unwrap();
                let mut grouped=RootView::open(&mut s,&mut second,&key,2000).unwrap().gather_changes();
                plain.create(id,"/d",0o700,true,1).unwrap();grouped.create(id,"/d",0o700,true,1).unwrap();
                let mut seed=0x9e37_79b9_7f4a_7c15u64;
                let mut roll=||{seed^=seed<<13;seed^=seed>>7;seed^=seed<<17;seed>>8};
                let (mut syncs,mut done)=(0,0);
                for now in 2..200{
                    let dice=[roll(),roll(),roll(),roll()];
                    let result=act(&mut plain,id,dice,now);
                    assert_eq!(act(&mut grouped,id,dice,now),result,"{layout:?} {now} {dice:?}");
                    assert!(!matches!(result,Err(ViewError::Storage(_)|ViewError::NoSpace)),"{result:?}");
                    done+=usize::from(result.is_ok());
                    if now%9==0{assert_eq!(everything(&mut plain,id),everything(&mut grouped,id),"{now}");}
                    if roll()%16==0{
                        grouped.sync().unwrap();syncs+=1;
                        assert!(!grouped.pending() && grouped.graph_is_exact());
                    }
                }
                assert!(done>60,"{done}");
                grouped.sync().unwrap();
                (everything(&mut plain,id),syncs)
            };
            let (one,two)=(first.current().unwrap().generation,second.current().unwrap().generation);
            assert!(two*2<one && two>1,"{layout:?} {one} {two} {syncs}");
            let mut s=Storage::attach_current(&mut several,&mut second).unwrap();
            let mut root=RootView::open(&mut s,&mut second,&key,2000).unwrap();
            assert_eq!(everything(&mut root,id),last);
        }
    }

    #[test]
    fn group_cut_short_leaves_all_of_it_or_nothing(){
        use super::read_view::{ViewError,root::{Root,RootView}};
        use sosofs::permissions::Identity;
        let id=Identity{uid:0,gid:0,groups:&[]};
        for layout in [Layout::Pairs,Layout::Packed]{
            let blocks=match layout{Layout::Pairs=>120,Layout::Packed=>182};
            let mut base=MemBlockDevice::new(blocks);
            let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
            let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,layout,physical_blocks:blocks};
            let mut genesis=FreshAuthority{request,current:None,authorized:true,fail:0};
            provision_empty_catalog(&mut base,&mut genesis,&key,request,300,root_permissions()).unwrap();
            {
                let mut s=Storage::attach_current(&mut base,&mut genesis).unwrap();
                s.create_catalog_file(&mut genesis,&key,1,"file",root_permissions(),1,b"old data",300,0).unwrap();
            }
            let pin=genesis.current().unwrap();
            let run=|sync:bool,fail_at:usize,fail:u8|->(bool,usize,Vec<u8>){
                let mut cut=CutDevice{device:base.clone(),fail_at,writes:0};
                let mut authority=Authority{pin,fail};
                let ok={
                    let mut s=Storage::attach_current(&mut cut,&mut authority).unwrap();
                    let mut root=RootView::open(&mut s,&mut authority,&key,300).unwrap().gather_changes();
                    // The usual way to replace a file, and one that is gone
                    // before anybody publishes it.
                    let new=root.create(id,"/new",0o600,false,2).unwrap();
                    root.write(id,new,None,b"new ",2).unwrap();root.write(id,new,None,b"data",2).unwrap();
                    root.rename(id,"/new","/file",3).unwrap();
                    let gone=root.create(id,"/gone",0o600,false,3).unwrap();
                    root.write(id,gone,None,&[5;5000],3).unwrap();
                    root.remove(id,"/gone",None,3).unwrap();
                    assert!(root.pending() && root.stat(gone)==Err(ViewError::NotFound));
                    let mut out=[0;16];
                    assert_eq!(root.read(id,new,0,&mut out).unwrap(),8);
                    assert_eq!(&out[..8],b"new data");
                    let result=if sync{root.sync()}else{Ok(())};
                    if result.is_err(){
                        assert!(matches!(result,Err(ViewError::Storage(_))));
                        assert!(root.stat(new).is_err() && root.sync().is_err());
                    }else if sync{
                        // A number that was seen is not given again.
                        assert!(!root.pending() && root.create(id,"/next",0o600,false,4).unwrap()>gone);
                    }
                    result.is_ok()
                };
                let (writes,selected)=(cut.writes,authority.pin.generation-pin.generation);
                assert!(selected<=1);
                authority.fail=0;
                let mut s=Storage::attach_current(&mut cut,&mut authority).unwrap();
                let mut root=RootView::open(&mut s,&mut authority,&key,300).unwrap();
                let mut data=alloc::vec![0;8];
                let ino=root.lookup(id,"/file").unwrap().ino;
                assert_eq!(root.read(id,ino,0,&mut data).unwrap(),8);
                assert_eq!(root.list(id,layout::ROOT_INODE).unwrap().len(),1);
                (ok,writes,data)
            };
            // Without `sync` nothing reaches the disk.
            assert_eq!(run(false,0,0),(true,0,b"old data".to_vec()));
            let (ok,writes,data)=run(true,0,0);
            assert!(ok && writes>0 && data==b"new data");
            for at in 1..=writes{
                let (ok,_,data)=run(true,at,0);
                assert!(!ok && data==b"old data","{layout:?} {at}");
            }
            assert_eq!(run(true,0,1).2,b"old data");
            let (ok,_,data)=run(true,0,2);
            assert!(!ok && data==b"new data");
        }
    }

    /// Whoever writes is told that the volume is full, never `sync`.
    #[test]
    fn group_accepted_always_fits_in_the_volume(){
        use super::read_view::{ViewError,root::{Root,RootView}};
        use sosofs::permissions::Identity;
        let id=Identity{uid:0,gid:0,groups:&[]};
        for layout in [Layout::Pairs,Layout::Packed]{
            let blocks=match layout{Layout::Pairs=>200,Layout::Packed=>602};
            for every in [1,5,1000]{
                let mut device=MemBlockDevice::new(blocks);
                let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
                let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,layout,physical_blocks:blocks};
                let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
                provision_empty_catalog(&mut device,&mut authority,&key,request,700,root_permissions()).unwrap();
                let files;
                {
                    let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                    let mut root=RootView::open(&mut s,&mut authority,&key,700).unwrap().gather_changes();
                    let mut n=0;
                    let full=loop{
                        let made=root.create(id,&alloc::format!("/{n}"),0o600,false,1)
                            .and_then(|ino|root.write(id,ino,None,&[n as u8;BLOCK_SIZE/2],1));
                        if let Err(e)=made{break e;}
                        n+=1;
                        if n%every==0{root.sync().unwrap();}
                        assert!(n<blocks);
                    };
                    assert_eq!(full,ViewError::NoSpace);
                    root.sync().unwrap();
                    assert!(n>10 && root.graph_is_exact(),"{layout:?} {every} {n}");
                    // Everything can go, in one group or in several.
                    for left in 5..n{
                        let gone=root.remove(id,&alloc::format!("/{left}"),None,2);
                        assert_eq!(gone,Ok(()),"{layout:?} {every} {left} of {n}");
                    }
                    root.sync().unwrap();
                    files=root.list(id,layout::ROOT_INODE).unwrap();
                }
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                let mut root=RootView::open(&mut s,&mut authority,&key,700).unwrap();
                assert_eq!(root.list(id,layout::ROOT_INODE).unwrap(),files);
                let mut out=[0;BLOCK_SIZE];
                let ino=root.lookup(id,"/4").unwrap().ino;
                assert_eq!(root.read(id,ino,0,&mut out).unwrap(),BLOCK_SIZE/2);
                assert_eq!(out[..BLOCK_SIZE/2],[4;BLOCK_SIZE/2]);
            }
        }
    }

    #[test]
    fn catalog_read_view_enforces_scope_dac_and_zeroes_failed_reads(){
        use super::read_view::{ReadView,ViewError};
        use sosofs::permissions::Identity;
        let mut device=MemBlockDevice::new(158);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
            layout:Layout::Pairs,physical_blocks:158};
        let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut device,&mut authority,&key,request,80,root_permissions()).unwrap();
        let dir={
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            s.create_catalog_directory(&mut authority,&key,1,"scope",
                layout::InodePermissions{uid:1000,gid:100,mode:0o750},1,80,0).unwrap().0
        };
        {
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            s.create_catalog_file(&mut authority,&key,dir,"visible",
                layout::InodePermissions{uid:1000,gid:100,mode:0o640},2,b"data",80,0).unwrap();
        }
        {
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            s.create_catalog_file(&mut authority,&key,1,"outside",root_permissions(),3,b"secret",80,0).unwrap();
        }
        {
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let id=Identity{uid:1001,gid:200,groups:&[100]};
            let mut view=ReadView::open(&mut s,&mut authority,&key,id,dir,80).unwrap();
            let mut out=[9;8];
            assert_eq!(view.read("/visible",0,&mut out).unwrap(),4);
            assert_eq!(&out,b"data\0\0\0\0");
            assert_eq!(view.list("/",1).unwrap(),alloc::vec![alloc::string::String::from("visible")]);
            assert_eq!(view.list("/",0),Err(ViewError::Limit));
            assert_eq!(view.read("/outside",0,&mut out),Err(ViewError::NotFound));
            assert_eq!(out,[0;8]);
            assert_eq!(view.read("/../outside",0,&mut out),Err(ViewError::InvalidPath));
            assert_eq!(view.stat("//visible"),Err(ViewError::InvalidPath));
        }
        for uid in [0,1002]{
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let id=Identity{uid,gid:200,groups:&[]};
            let mut view=ReadView::open(&mut s,&mut authority,&key,id,dir,80).unwrap();
            let mut out=[9;8];
            assert_eq!(view.read("/visible",0,&mut out),Err(ViewError::Denied));
            assert_eq!(out,[0;8]);
            assert_eq!(view.list("/",4),Err(ViewError::Denied));
        }
    }

    #[test]
    fn catalog_read_mount_routes_nested_scopes_without_falling_back(){
        use super::read_view::{ReadView,ViewError};
        use sosofs::permissions::Identity;
        let mut device=MemBlockDevice::new(258);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
            layout:Layout::Pairs,physical_blocks:258};
        let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut device,&mut authority,&key,request,130,root_permissions()).unwrap();
        let p=layout::InodePermissions{uid:1000,gid:100,mode:0o755};
        let dirs=[
            (1,"container"),(1,"data"),(1,"cache"),(2,"mnt"),(3,"nested"),
        ];
        for (i,(parent,name)) in dirs.into_iter().enumerate(){
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            assert_eq!(s.create_catalog_directory(&mut authority,&key,parent,name,p,1,130,0).unwrap().0,
                i as u64+2);
        }
        for (parent,name,content,mode) in [
            (5,"file",b"hidden".as_slice(),0o644),
            (5,"old-only",b"old".as_slice(),0o644),
            (3,"file",b"mounted".as_slice(),0o644),
            (4,"file",b"nested".as_slice(),0o644),
            (3,"protected",b"secret".as_slice(),0o600),
            (5,"protected",b"fallback".as_slice(),0o644),
        ]{
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            s.create_catalog_file(&mut authority,&key,parent,name,layout::InodePermissions{mode,..p},
                2,content,130,0).unwrap();
        }
        let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
        let id=Identity{uid:1001,gid:200,groups:&[]};
        let mut view=ReadView::open(&mut s,&mut authority,&key,id,2,130).unwrap();
        let mut out=[0;16];
        assert_eq!(view.read("/mnt/file",0,&mut out).unwrap(),6);
        assert_eq!(&out[..6],b"hidden");
        view.mount_directory("/mnt",3).unwrap();
        view.mount_directory("/mnt/nested",4).unwrap();
        assert_eq!(view.mount_directory("/mnt",4),Err(ViewError::InvalidPath));
        assert_eq!(view.mount_directory("/missing",4),Err(ViewError::NotFound));
        assert_eq!(view.read("/mnt/file",0,&mut out).unwrap(),7);
        assert_eq!(&out[..7],b"mounted");
        assert_eq!(view.read("/mnt/nested/file",0,&mut out).unwrap(),6);
        assert_eq!(&out[..6],b"nested");
        assert_eq!(view.read("/mnt/old-only",0,&mut out),Err(ViewError::NotFound));
        assert_eq!(out,[0;16]);
        assert_eq!(view.read("/mnt/protected",0,&mut out),Err(ViewError::Denied));
        assert_eq!(out,[0;16]);
        assert_eq!(view.list("/mnt",4).unwrap(),alloc::vec![
            alloc::string::String::from("file"),alloc::string::String::from("nested"),
            alloc::string::String::from("protected")]);
        assert_eq!(view.read("/mnt/nested/../file",0,&mut out),Err(ViewError::InvalidPath));
    }

    fn namespace_fixture(id:u8,layout:Layout)->(MemBlockDevice,DataKey,FreshAuthority){
        let blocks=match layout{Layout::Pairs=>98,Layout::Packed=>242};
        let request=GenesisRequest{device:[id;16],binding:[id+16;32],key_epoch:1,
            layout,physical_blocks:blocks};
        let mut device=MemBlockDevice::new(blocks);
        let key=DataKey::generate(request.device,request.binding,1).unwrap();
        let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut device,&mut authority,&key,request,256,root_permissions()).unwrap();
        (device,key,authority)
    }

    struct Revocable<'a>{inner:FreshAuthority,revoked:&'a core::cell::Cell<bool>}
    impl RootAuthority for Revocable<'_>{
        fn current(&mut self)->Result<RootPin,Error>{
            if self.revoked.get(){return Err(Error::Authentication);}
            self.inner.current()
        }
        fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
            if self.revoked.get(){return Err(Error::Authentication);}
            self.inner.compare_exchange(old,next)
        }
        fn physical_floor(&mut self,r:RootCommitment,b:u64)->Result<u64,Error>{
            if self.revoked.get(){return Err(Error::Authentication);}
            self.inner.physical_floor(r,b)
        }
    }

    #[test]
    fn catalog_multi_volume_namespace_routes_nested_mounts_and_fences_revocation(){
        use super::read_view::{ReadView,ViewError,namespace::Namespace};
        use sosofs::permissions::Identity;
        let (mut base,base_key,mut base_auth)=namespace_fixture(1,Layout::Pairs);
        let (mut data,data_key,mut data_auth)=namespace_fixture(2,Layout::Packed);
        let (mut cache,cache_key,mut cache_auth)=namespace_fixture(3,Layout::Pairs);
        let (mut denied,denied_key,mut denied_auth)=namespace_fixture(4,Layout::Pairs);
        let p=layout::InodePermissions{uid:1000,gid:100,mode:0o755};
        let mountpoint={
            let mut s=Storage::attach_current(&mut base,&mut base_auth).unwrap();
            s.create_catalog_directory(&mut base_auth,&base_key,1,"data",p,1,256,0).unwrap().0
        };
        {
            let mut s=Storage::attach_current(&mut base,&mut base_auth).unwrap();
            s.create_catalog_file(&mut base_auth,&base_key,mountpoint,"covered",p,1,b"hidden",256,0).unwrap();
        }
        {
            let mut s=Storage::attach_current(&mut base,&mut base_auth).unwrap();
            s.create_catalog_file(&mut base_auth,&base_key,1,"data2",p,1,b"sibling",256,0).unwrap();
        }
        {
            let mut s=Storage::attach_current(&mut base,&mut base_auth).unwrap();
            s.create_catalog_directory(&mut base_auth,&base_key,1,"denied",
                layout::InodePermissions{mode:0o700,..p},1,256,0).unwrap();
        }
        {
            let mut s=Storage::attach_current(&mut data,&mut data_auth).unwrap();
            s.create_catalog_directory(&mut data_auth,&data_key,1,"cache",p,1,256,0).unwrap();
        }
        {
            let mut s=Storage::attach_current(&mut data,&mut data_auth).unwrap();
            s.create_catalog_file(&mut data_auth,&data_key,1,"file",p,1,b"data",256,0).unwrap();
        }
        {
            let mut s=Storage::attach_current(&mut cache,&mut cache_auth).unwrap();
            s.create_catalog_file(&mut cache_auth,&cache_key,1,"file",p,1,b"cache",256,0).unwrap();
        }
        let revoked=core::cell::Cell::new(false);
        let mut cache_auth=Revocable{inner:cache_auth,revoked:&revoked};
        let mut bs=Storage::attach_current(&mut base,&mut base_auth).unwrap();
        let mut ds=Storage::attach_current(&mut data,&mut data_auth).unwrap();
        let mut cs=Storage::attach_current(&mut cache,&mut cache_auth).unwrap();
        let mut xs=Storage::attach_current(&mut denied,&mut denied_auth).unwrap();
        let id=Identity{uid:1001,gid:200,groups:&[]};
        let root=ReadView::open(&mut bs,&mut base_auth,&base_key,id,1,256).unwrap();
        let mut namespace=Namespace::new(root).unwrap();
        let mut out=[9;16];
        assert_eq!(namespace.read("/data2",0,&mut out),Err(ViewError::Denied));
        assert_eq!(out,[0;16]);
        let bad=ReadView::open(&mut xs,&mut denied_auth,&denied_key,id,1,256).unwrap();
        assert_eq!(namespace.mount("/denied",bad),Err(ViewError::Denied));
        let v=ReadView::open(&mut ds,&mut data_auth,&data_key,id,1,256).unwrap();
        namespace.mount("/data",v).unwrap();
        let v=ReadView::open(&mut cs,&mut cache_auth,&cache_key,id,1,256).unwrap();
        namespace.mount("/data/cache",v).unwrap();
        namespace.seal().unwrap();
        assert_eq!(namespace.read("/data/file",0,&mut out).unwrap(),4);
        assert_eq!(&out[..4],b"data");
        assert_eq!(namespace.read("/data/cache/file",0,&mut out).unwrap(),5);
        assert_eq!(&out[..5],b"cache");
        assert_eq!(namespace.read("/data2",0,&mut out).unwrap(),7);
        assert_eq!(&out[..7],b"sibling");
        assert_eq!(namespace.read("/data/covered",0,&mut out),Err(ViewError::NotFound));
        assert_eq!(out,[0;16]);
        assert_eq!(namespace.read("/data/../data2",0,&mut out),Err(ViewError::InvalidPath));
        assert_eq!(namespace.list("/data",2).unwrap(),alloc::vec![
            alloc::string::String::from("cache"),alloc::string::String::from("file")]);
        revoked.set(true);
        assert!(matches!(namespace.read("/data2",0,&mut out),Err(ViewError::Storage(_))));
        assert_eq!(out,[0;16]);
        revoked.set(false);
        assert!(matches!(namespace.stat("/"),Err(ViewError::Storage(_))));
    }

    #[test]
    fn catalog_multi_volume_layers_merge_names_and_never_bypass_shadowing_or_dac(){
        use super::read_view::{ReadView,ViewError,namespace::{Namespace,Layers}};
        use sosofs::permissions::Identity;
        let (mut base,base_key,mut base_auth)=namespace_fixture(5,Layout::Pairs);
        let (mut upper,upper_key,mut upper_auth)=namespace_fixture(6,Layout::Pairs);
        let (mut lower,lower_key,mut lower_auth)=namespace_fixture(7,Layout::Packed);
        let p=layout::InodePermissions{uid:1000,gid:100,mode:0o755};
        {
            let mut s=Storage::attach_current(&mut base,&mut base_auth).unwrap();
            s.create_catalog_directory(&mut base_auth,&base_key,1,"layers",p,1,256,0).unwrap();
        }
        let ud={
            let mut s=Storage::attach_current(&mut upper,&mut upper_auth).unwrap();
            s.create_catalog_directory(&mut upper_auth,&upper_key,1,"dir",p,1,256,0).unwrap().0
        };
        let ld={
            let mut s=Storage::attach_current(&mut lower,&mut lower_auth).unwrap();
            s.create_catalog_directory(&mut lower_auth,&lower_key,1,"dir",p,1,256,0).unwrap().0
        };
        let blocked={
            let mut s=Storage::attach_current(&mut lower,&mut lower_auth).unwrap();
            s.create_catalog_directory(&mut lower_auth,&lower_key,1,"blocked",p,1,256,0).unwrap().0
        };
        for (parent,name,content,mode) in [
            (1,"same",b"upper".as_slice(),0o644),
            (1,"secret",b"private".as_slice(),0o600),
            (1,"blocked",b"file".as_slice(),0o644),
            (ud,"a",b"A".as_slice(),0o644),
        ]{
            let mut s=Storage::attach_current(&mut upper,&mut upper_auth).unwrap();
            s.create_catalog_file(&mut upper_auth,&upper_key,parent,name,
                layout::InodePermissions{mode,..p},1,content,256,0).unwrap();
        }
        for (parent,name,content) in [
            (1,"same",b"lower".as_slice()),(1,"secret",b"public".as_slice()),
            (1,"lower-only",b"only".as_slice()),(ld,"b",b"B".as_slice()),
            (blocked,"child",b"hidden".as_slice()),
        ]{
            let mut s=Storage::attach_current(&mut lower,&mut lower_auth).unwrap();
            s.create_catalog_file(&mut lower_auth,&lower_key,parent,name,
                layout::InodePermissions{mode:0o644,..p},1,content,256,0).unwrap();
        }
        let mut bs=Storage::attach_current(&mut base,&mut base_auth).unwrap();
        let mut us=Storage::attach_current(&mut upper,&mut upper_auth).unwrap();
        let mut ls=Storage::attach_current(&mut lower,&mut lower_auth).unwrap();
        let id=Identity{uid:1001,gid:200,groups:&[]};
        let root=ReadView::open(&mut bs,&mut base_auth,&base_key,id,1,256).unwrap();
        let up=ReadView::open(&mut us,&mut upper_auth,&upper_key,id,1,256).unwrap();
        let low=ReadView::open(&mut ls,&mut lower_auth,&lower_key,id,1,256).unwrap();
        let mut layers=Layers::new(up).unwrap();
        layers.add_lower(low).unwrap();
        let mut ns=Namespace::new(root).unwrap();
        ns.mount_layers("/layers",layers).unwrap();
        ns.seal().unwrap();
        let mut out=[0;16];
        assert_eq!(ns.read("/layers/same",0,&mut out).unwrap(),5);
        assert_eq!(&out[..5],b"upper");
        assert_eq!(ns.read("/layers/lower-only",0,&mut out).unwrap(),4);
        assert_eq!(&out[..4],b"only");
        assert_eq!(ns.read("/layers/secret",0,&mut out),Err(ViewError::Denied));
        assert_eq!(out,[0;16]);
        assert_eq!(ns.read("/layers/blocked/child",0,&mut out),Err(ViewError::NotDirectory));
        assert_eq!(out,[0;16]);
        assert_eq!(ns.list("/layers/dir",2).unwrap(),alloc::vec![
            alloc::string::String::from("a"),alloc::string::String::from("b")]);
        assert_eq!(ns.list("/layers/dir",1),Err(ViewError::Limit));
        assert_eq!(ns.read("/layers/dir/b",0,&mut out).unwrap(),1);
        assert_eq!(out[0],b'B');
        use super::read_view::namespace::handles::{Table,TaskOwner,Kind,HandleError};
        let owner=TaskOwner{pid:1,space:2};
        let mut table=Table::new(ns,owner,8).unwrap();
        let upper=table.open(owner,"/layers/same",Kind::File).unwrap();
        let lower=table.open(owner,"/layers/lower-only",Kind::File).unwrap();
        assert_eq!(table.read(owner,upper,&mut out).unwrap(),5);
        assert_eq!(&out[..5],b"upper");
        assert_eq!(table.read(owner,lower,&mut out).unwrap(),4);
        assert_eq!(&out[..4],b"only");
        assert!(matches!(table.open(owner,"/layers/secret",Kind::File),Err(HandleError::View(ViewError::Denied))));
        let merged=table.open(owner,"/layers/dir",Kind::Directory).unwrap();
        let b=table.open_at(owner,merged,"b",Kind::File).unwrap();
        assert_eq!(table.read(owner,b,&mut out).unwrap(),1);assert_eq!(out[0],b'B');
        assert!(table.open_at(owner,merged,"../same",Kind::File).is_err());
    }

    #[test]
    fn catalog_descriptor_table_enforces_owner_cursor_scope_and_revocation(){
        use super::read_view::{ReadView,ViewError,namespace::{Namespace,handles::{Table,TaskOwner,Kind,HandleError}}};
        use sosofs::permissions::Identity;
        let (mut device,key,mut authority)=namespace_fixture(8,Layout::Pairs);
        let p=layout::InodePermissions{uid:1000,gid:100,mode:0o755};
        let scope={
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            s.create_catalog_directory(&mut authority,&key,1,"scope",p,1,128,0).unwrap().0
        };
        {
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            s.create_catalog_file(&mut authority,&key,scope,"file",p,2,b"abcdef",128,0).unwrap();
        }
        let revoked=core::cell::Cell::new(false);
        let mut authority=Revocable{inner:authority,revoked:&revoked};
        let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
        let id=Identity{uid:1001,gid:200,groups:&[]};
        let owner=TaskOwner{pid:42,space:99};
        let wrong=TaskOwner{pid:43,..owner};
        let old_space=TaskOwner{space:98,..owner};
        let view=ReadView::open(&mut s,&mut authority,&key,id,scope,128).unwrap();
        let mut ns=Namespace::new(view).unwrap();
        ns.seal().unwrap();
        let mut table=Table::new(ns,owner,2).unwrap();
        table.validate_identity(owner,id).unwrap();
        let dir=table.open(owner,"/",Kind::Directory).unwrap();
        let file=table.open_at(owner,dir,"file",Kind::File).unwrap();
        assert_eq!(table.open(owner,"/file",Kind::File),Err(HandleError::Limit));
        let mut out=[9;2];
        assert_eq!(table.read(wrong,file,&mut out),Err(HandleError::Owner));
        assert_eq!(out,[0;2]);
        assert_eq!(table.read(old_space,file,&mut out),Err(HandleError::Owner));
        assert_eq!(table.read(owner,dir,&mut out),Err(HandleError::WrongKind));
        assert_eq!(table.read(owner,file,&mut out).unwrap(),2);
        assert_eq!(&out,b"ab");
        assert_eq!(table.pread(owner,file,4,&mut out).unwrap(),2);
        assert_eq!(&out,b"ef");
        assert_eq!(table.read(owner,file,&mut out).unwrap(),2);
        assert_eq!(&out,b"cd");
        assert_eq!(table.seek(owner,file,u64::MAX).unwrap(),u64::MAX);
        assert_eq!(table.read(owner,file,&mut out).unwrap(),0);
        assert_eq!(out,[0;2]);
        assert_eq!(table.read_dir(owner,dir).unwrap().as_deref(),Some("file"));
        assert_eq!(table.read_dir(owner,dir).unwrap(),None);
        table.rewind_dir(owner,dir).unwrap();
        assert_eq!(table.read_dir(owner,dir).unwrap().as_deref(),Some("file"));
        assert_eq!(table.close(wrong,file),Err(HandleError::Owner));
        table.close(owner,file).unwrap();
        assert_eq!(table.open_at(owner,dir,"../file",Kind::File),
            Err(HandleError::View(ViewError::InvalidPath)));
        let reopened=table.open_at(owner,dir,"file",Kind::File).unwrap();
        assert_ne!(file,reopened);
        assert_eq!(table.read(owner,file,&mut out),Err(HandleError::InvalidHandle));
        let mut forged=reopened;forged.session[0]^=1;
        assert_eq!(table.read(owner,forged,&mut out),Err(HandleError::InvalidHandle));
        revoked.set(true);
        assert!(matches!(table.read(owner,reopened,&mut out),Err(HandleError::View(ViewError::Storage(_)))));
        assert_eq!(out,[0;2]);
        revoked.set(false);
        assert_eq!(table.read_dir(owner,dir),Err(HandleError::Revoked));
    }

    #[test]
    fn catalog_descriptor_credentials_change_invalidates_open_handles(){
        use super::read_view::{ReadView,ViewError,namespace::{Namespace,handles::{Table,TaskOwner,Kind,HandleError}}};
        use sosofs::permissions::Identity;
        let (mut device,key,mut authority)=namespace_fixture(9,Layout::Pairs);
        let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
        let id=Identity{uid:1001,gid:200,groups:&[100]};
        let owner=TaskOwner{pid:1,space:2};
        let view=ReadView::open(&mut s,&mut authority,&key,id,1,128).unwrap();
        let mut ns=Namespace::new(view).unwrap();
        ns.seal().unwrap();
        let mut table=Table::new(ns,owner,4).unwrap();
        let dir=table.open(owner,"/",Kind::Directory).unwrap();
        let reordered=Identity{groups:&[100,100],..id};
        table.validate_identity(owner,reordered).unwrap();
        assert_eq!(table.validate_identity(owner,Identity{groups:&[],..id}),
            Err(HandleError::View(ViewError::Denied)));
        assert_eq!(table.read_dir(owner,dir),Err(HandleError::Revoked));
    }

    #[test]
    fn catalog_overlay_copy_up_whiteouts_and_rename_are_durable_and_lower_is_immutable(){
        use super::read_view::{ReadView,ViewError,namespace::{Namespace,Layers}};
        use sosofs::permissions::Identity;
        let (mut base,bk,mut ba)=namespace_fixture(10,Layout::Pairs);
        let (mut upper,uk,mut ua)=namespace_fixture(11,Layout::Pairs);
        let (mut lower,lk,mut la)=namespace_fixture(12,Layout::Packed);
        let p=layout::InodePermissions{uid:1000,gid:100,mode:0o755};
        let file=layout::InodePermissions{mode:0o640,..p};
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut s=Storage::attach_current(&mut base,&mut ba).unwrap();
            s.create_catalog_directory(&mut ba,&bk,1,"overlay",p,1,128,0).unwrap();
        }
        let scope={
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            s.create_catalog_directory(&mut ua,&uk,1,"upper",p,1,128,0).unwrap().0
        };
        for (name,content) in [("copy",b"old".as_slice()),("delete",b"lower".as_slice()),
            ("rename",b"rename".as_slice()),("visible",b"visible".as_slice())]{
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.create_catalog_file(&mut la,&lk,1,name,file,1,content,256,0).unwrap();
        }
        let lower_original=lower.clone();
        let lower_pin=la.current().unwrap();
        {
            let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
            let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,256).unwrap();
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.overlay_copy_up(&mut ua,&uk,&mut lv,id,scope,"/copy",None,Some(b"new"),2,128,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.overlay_replace_upper(&mut ua,&uk,&mut lv,id,scope,"/copy",b"updated",3,128,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.overlay_rename_upper(&mut ua,&uk,&mut lv,id,scope,"/copy","/moved",4,128,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.overlay_unlink(&mut ua,&uk,&mut lv,id,scope,"/delete",5,128,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.overlay_copy_up(&mut ua,&uk,&mut lv,id,scope,"/rename",Some("/renamed"),None,6,128,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.overlay_unlink(&mut ua,&uk,&mut lv,id,scope,"/moved",7,128,0).unwrap();
            }
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            let uv=ReadView::open(&mut s,&mut ua,&uk,id,scope,128).unwrap();
            let mut layers=Layers::new(uv).unwrap();
            layers.add_lower(lv).unwrap();
            let mut bs=Storage::attach_current(&mut base,&mut ba).unwrap();
            let bv=ReadView::open(&mut bs,&mut ba,&bk,id,1,128).unwrap();
            let mut ns=Namespace::new(bv).unwrap();
            ns.mount_layers("/overlay",layers).unwrap();
            ns.seal().unwrap();
            let mut out=[9;16];
            for name in ["copy","delete","rename","moved"]{
                let path=alloc::format!("/overlay/{name}");
                assert_eq!(ns.read(&path,0,&mut out),Err(ViewError::NotFound));
                assert_eq!(out,[0;16]);
            }
            assert_eq!(ns.read("/overlay/renamed",0,&mut out).unwrap(),6);
            assert_eq!(&out[..6],b"rename");
            assert_eq!(ns.list("/overlay",2).unwrap(),alloc::vec![
                alloc::string::String::from("renamed"),alloc::string::String::from("visible")]);
        }
        assert_eq!(lower.data(),lower_original.data());
        assert_eq!(la.current().unwrap(),lower_pin);
        // Recreate an explicitly hidden name in one transaction.
        {
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            s.create_catalog_file(&mut ua,&uk,scope,"copy",file,8,b"restored",128,0).unwrap();
        }
        let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
        let mut uv=ReadView::open(&mut s,&mut ua,&uk,id,scope,128).unwrap();
        let mut out=[0;8];
        assert_eq!(uv.read("/copy",0,&mut out).unwrap(),8);
        assert_eq!(&out,b"restored");
    }

    #[test]
    fn catalog_overlay_lower_rename_cut_and_ambiguous_cas_never_publish_half_operation(){
        use super::read_view::{ReadView,ViewError};
        use sosofs::permissions::Identity;
        for layout in [Layout::Pairs,Layout::Packed]{
            let (mut upper,uk,mut ua)=namespace_fixture(13,layout);
            let (mut lower,lk,mut la)=namespace_fixture(14,Layout::Pairs);
            let p=layout::InodePermissions{uid:1000,gid:100,mode:0o755};
            let scope={
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.create_catalog_directory(&mut ua,&uk,1,"upper",p,1,256,0).unwrap().0
            };
            {
                let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
                s.create_catalog_file(&mut la,&lk,1,"old",p,1,b"data",256,0).unwrap();
            }
            let pin=ua.current().unwrap();
            let id=Identity{uid:1000,gid:100,groups:&[]};
            for (cut_at,fail) in [(1,0),(2,0),(0,1),(0,2)]{
                let mut cut=CutDevice{device:upper.clone(),fail_at:cut_at,writes:0};
                let mut auth=Authority{pin,fail};
                {
                    let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
                    let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,256).unwrap();
                    let mut s=Storage::attach_current(&mut cut,&mut auth).unwrap();
                    assert!(s.overlay_copy_up(&mut auth,&uk,&mut lv,id,scope,"/old",Some("/new"),
                        None,2,256,0).is_err());
                }
                let committed=fail==2;
                assert_eq!(auth.pin.generation,pin.generation+if committed{1}else{0});
                let mut s=Storage::attach_current(&mut cut,&mut auth).unwrap();
                let mut v=ReadView::open(&mut s,&mut auth,&uk,id,scope,256).unwrap();
                assert_eq!(v.stat("/old"),Err(if committed{ViewError::Whiteout}else{ViewError::NotFound}));
                let mut out=[0;4];
                if committed{
                    assert_eq!(v.read("/new",0,&mut out).unwrap(),4);
                    assert_eq!(&out,b"data");
                }else{assert_eq!(v.read("/new",0,&mut out),Err(ViewError::NotFound));}
            }
        }
    }

    #[test]
    fn catalog_overlay_denied_copy_up_and_hidden_source_do_not_write(){
        use super::read_view::ReadView;
        use sosofs::permissions::Identity;
        let (mut upper,uk,mut ua)=namespace_fixture(15,Layout::Pairs);
        let (mut lower,lk,mut la)=namespace_fixture(16,Layout::Pairs);
        let p=layout::InodePermissions{uid:1000,gid:100,mode:0o755};
        let scope={
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            s.create_catalog_directory(&mut ua,&uk,1,"upper",p,1,256,0).unwrap().0
        };
        {
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.create_catalog_file(&mut la,&lk,1,"denied",
                layout::InodePermissions{uid:2000,gid:200,mode:0o600},1,b"private",256,0).unwrap();
        }
        let id=Identity{uid:1000,gid:100,groups:&[]};
        let original=upper.clone();
        let old=ua.current().unwrap();
        {
            let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
            let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,256).unwrap();
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            assert!(s.overlay_copy_up(&mut ua,&uk,&mut lv,id,scope,"/denied",None,
                None,2,256,0).is_err());
        }
        assert_eq!(upper.data(),original.data());
        assert_eq!(ua.current().unwrap(),old);
        {
            let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
            let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,256).unwrap();
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            s.overlay_unlink(&mut ua,&uk,&mut lv,id,scope,"/denied",3,256,0).unwrap();
        }
        let original=upper.clone();
        let old=ua.current().unwrap();
        {
            let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
            let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,256).unwrap();
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            assert!(s.overlay_copy_up(&mut ua,&uk,&mut lv,id,scope,"/denied",None,
                None,4,256,0).is_err());
        }
        assert_eq!(upper.data(),original.data());
        assert_eq!(ua.current().unwrap(),old);
    }

    fn large_stream_fixture(id:u8,layout:Layout)->(MemBlockDevice,DataKey,FreshAuthority){
        let blocks=match layout{Layout::Pairs=>402,Layout::Packed=>422};
        let request=GenesisRequest{device:[id;16],binding:[id+16;32],key_epoch:1,
            layout,physical_blocks:blocks};
        let mut device=MemBlockDevice::new(blocks);
        let key=DataKey::generate(request.device,request.binding,1).unwrap();
        let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut device,&mut authority,&key,request,512,root_permissions()).unwrap();
        (device,key,authority)
    }

    #[test]
    fn catalog_slot_cursor_matches_full_prefix_and_floor_in_both_layouts(){
        use super::catalog_write::CatalogSlotCursor;
        for layout in [Layout::Pairs,Layout::Packed]{
            let (mut device,key,mut authority)=large_stream_fixture(56,layout);
            // Move the tree/bitmap away from their genesis group; retained
            // data and metadata occupy nontrivial groups in the new graph.
            let file={
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                s.create_catalog_file(&mut authority,&key,1,"large",root_permissions(),1,
                    &alloc::vec![3u8;32*BLOCK_SIZE],512,0).unwrap().0
            };
            {
                let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
                s.replace_catalog_file(&mut authority,&key,file,2,
                    &alloc::vec![4u8;16*BLOCK_SIZE],512,0).unwrap();
            }
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let graph=s.verify_current(&key,512).unwrap();
            let floor=match layout{Layout::Pairs=>4,Layout::Packed=>GROUP_BLOCKS};
            for prefix in [0,1,7,28,29,30]{
                let base=s.plan_free_records(&mut authority,&graph,prefix,floor).unwrap();
                let mut cursor=CatalogSlotCursor::new(s.geometry(),&base,floor).unwrap();
                let mut slots=base.slots.clone();
                while let Ok(slot)=cursor.take(&graph){
                    slots.push(slot);
                    assert_eq!(s.plan_free_records(&mut authority,&graph,slots.len(),floor).unwrap().slots,slots);
                }
                assert!(s.plan_free_records(&mut authority,&graph,slots.len()+1,floor).is_err());
            }
        }
    }

    #[test]
    fn catalog_merged_dirfd_walk_exceeds_absolute_path_budget(){
        use super::read_view::{ReadView,ViewError,namespace::{Namespace,Layers,handles::{Table,TaskOwner,Kind,HandleError}}};
        use sosofs::permissions::Identity;
        let (mut base,bk,mut ba)=namespace_fixture(40,Layout::Pairs);
        let (mut upper,uk,mut ua)=large_stream_fixture(41,Layout::Pairs);
        let (mut lower,lk,mut la)=large_stream_fixture(42,Layout::Pairs);
        let p=root_permissions();
        let name=alloc::string::String::from_utf8(alloc::vec![b'a';240]).unwrap();
        {
            let mut s=Storage::attach_current(&mut base,&mut ba).unwrap();
            s.create_catalog_directory(&mut ba,&bk,1,"merged",p,1,512,0).unwrap();
        }
        for (dev,key,authority,filename,content) in [
            (&mut upper,&uk,&mut ua,"upper",b"UP".as_slice()),
            (&mut lower,&lk,&mut la,"lower",b"LO".as_slice()),
        ]{
            let mut parent=1;
            for _ in 0..18{
                let mut s=Storage::attach_current(dev,authority).unwrap();
                parent=s.create_catalog_directory(authority,key,parent,&name,p,1,512,0).unwrap().0;
            }
            let mut s=Storage::attach_current(dev,authority).unwrap();
            s.create_catalog_file(authority,key,parent,filename,p,1,content,512,0).unwrap();
        }
        let mut bs=Storage::attach_current(&mut base,&mut ba).unwrap();
        let mut us=Storage::attach_current(&mut upper,&mut ua).unwrap();
        let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
        let id=Identity{uid:0,gid:0,groups:&[]};
        let bv=ReadView::open(&mut bs,&mut ba,&bk,id,1,512).unwrap();
        let uv=ReadView::open(&mut us,&mut ua,&uk,id,1,512).unwrap();
        let lv=ReadView::open(&mut ls,&mut la,&lk,id,1,512).unwrap();
        let mut layers=Layers::new(uv).unwrap();layers.add_lower(lv).unwrap();
        let mut ns=Namespace::new(bv).unwrap();ns.mount_layers("/merged",layers).unwrap();ns.seal().unwrap();
        let owner=TaskOwner{pid:42,space:99};
        let mut table=Table::new(ns,owner,4).unwrap();
        let mut dir=table.open(owner,"/merged",Kind::Directory).unwrap();
        for _ in 0..18{
            let next=table.open_at(owner,dir,&name,Kind::Directory).unwrap();
            table.close(owner,dir).unwrap();dir=next;
        }
        assert!(18*(name.len()+1)>4096);
        assert_eq!(table.read_dir(owner,dir).unwrap().as_deref(),Some("lower"));
        assert_eq!(table.read_dir(owner,dir).unwrap().as_deref(),Some("upper"));
        assert_eq!(table.read_dir(owner,dir).unwrap(),None);
        for (name,expected) in [("upper",b"UP"),("lower",b"LO")]{
            let file=table.open_at(owner,dir,name,Kind::File).unwrap();
            let mut out=[0;2];
            assert_eq!(table.read(owner,file,&mut out).unwrap(),2);
            assert_eq!(&out,expected);
            table.close(owner,file).unwrap();
        }
        for bad in ["..","/upper","./upper",".socker-ocultos","upper/.."]{
            assert!(matches!(table.open_at(owner,dir,bad,Kind::File),Err(HandleError::View(ViewError::InvalidPath))));
        }
    }

    #[test]
    fn catalog_direct_dirfd_walk_exceeds_absolute_path_budget_without_raw_inode_admission(){
        use super::read_view::{ReadView,ViewError,namespace::{Namespace,handles::{Table,TaskOwner,Kind,HandleError}}};
        use sosofs::permissions::Identity;
        let (mut device,key,mut authority)=large_stream_fixture(39,Layout::Pairs);
        let p=root_permissions();
        let name=alloc::string::String::from_utf8(alloc::vec![b'a';240]).unwrap();
        let mut parent=1;
        for _ in 0..18{
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            parent=s.create_catalog_directory(&mut authority,&key,parent,&name,p,1,512,0).unwrap().0;
        }
        {
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            s.create_catalog_file(&mut authority,&key,parent,"file",p,1,b"deep",512,0).unwrap();
        }
        let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
        let id=Identity{uid:0,gid:0,groups:&[]};
        let view=ReadView::open(&mut s,&mut authority,&key,id,1,512).unwrap();
        let mut ns=Namespace::new(view).unwrap();
        ns.seal().unwrap();
        let owner=TaskOwner{pid:42,space:99};
        let mut table=Table::new(ns,owner,4).unwrap();
        let mut dir=table.open(owner,"/",Kind::Directory).unwrap();
        for _ in 0..18{
            let next=table.open_at(owner,dir,&name,Kind::Directory).unwrap();
            table.close(owner,dir).unwrap();
            dir=next;
        }
        assert!(18*(name.len()+1)>4096);
        for bad in ["..","/file","./file",".socker-ocultos","file/.."]{
            assert!(matches!(table.open_at(owner,dir,bad,Kind::File),
                Err(HandleError::View(ViewError::InvalidPath))));
        }
        assert_eq!(table.read_dir(owner,dir).unwrap().as_deref(),Some("file"));
        let file=table.open_at(owner,dir,"file",Kind::File).unwrap();
        assert_eq!(table.stat(owner,file).unwrap().size,4);
        let mut out=[9;4];
        assert_eq!(table.read(owner,file,&mut out).unwrap(),4);
        assert_eq!(&out,b"deep");
        let other=TaskOwner{pid:43,..owner};
        assert_eq!(table.pread(other,file,0,&mut out),Err(HandleError::Owner));
        assert_eq!(out,[0;4]);
        table.close(owner,file).unwrap();
        assert_eq!(table.stat(owner,file),Err(HandleError::InvalidHandle));
    }

    #[test]
    fn catalog_large_directory_and_descriptor_quota_are_not_fixed_constants(){
        use super::read_view::{ReadView,namespace::{Namespace,handles::{Table,TaskOwner,Kind,HandleError}}};
        use sosofs::permissions::Identity;
        let blocks=1802;
        let request=GenesisRequest{device:[35;16],binding:[36;32],key_epoch:1,
            layout:Layout::Pairs,physical_blocks:blocks};
        let mut device=MemBlockDevice::new(blocks);
        let key=DataKey::generate(request.device,request.binding,1).unwrap();
        let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
        let p=root_permissions();
        provision_empty_catalog(&mut device,&mut authority,&key,request,1024,p).unwrap();
        let count=4100;
        {
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            s.seed_empty_files_for_test(&mut authority,&key,1,count,p,1024).unwrap();
        }
        let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
        let id=Identity{uid:0,gid:0,groups:&[]};
        let view=ReadView::open(&mut s,&mut authority,&key,id,1,1024).unwrap();
        let mut ns=Namespace::new(view).unwrap();
        ns.seal().unwrap();
        let names=ns.list("/",count).unwrap();
        assert_eq!(names.len(),count);
        assert_eq!(names.last().unwrap(),"file-04099");
        assert_eq!(ns.next_name("/",Some("file-04098")).unwrap().as_deref(),Some("file-04099"));
        assert_eq!(ns.next_name("/",Some("file-04099")).unwrap(),None);
        let owner=TaskOwner{pid:42,space:99};
        let mut table=Table::new(ns,owner,70).unwrap();
        let dir=table.open(owner,"/",Kind::Directory).unwrap();
        assert_eq!(table.read_dir(owner,dir).unwrap().as_deref(),Some("file-00000"));
        assert_eq!(table.read_dir(owner,dir).unwrap().as_deref(),Some("file-00001"));
        table.rewind_dir(owner,dir).unwrap();
        assert_eq!(table.read_dir(owner,dir).unwrap().as_deref(),Some("file-00000"));
        let mut handles=Vec::new();
        for _ in 0..69{
            handles.push(table.open_at(owner,dir,"file-04099",Kind::File).unwrap());
        }
        assert_eq!(table.open_at(owner,dir,"file-04099",Kind::File),Err(HandleError::Limit));
        for h in handles{table.close(owner,h).unwrap();}
        table.close(owner,dir).unwrap();
    }

    #[test]
    fn catalog_overlay_large_io_is_bounded_by_capacity_not_256_kib(){
        use super::read_view::ReadView;
        use sosofs::permissions::Identity;
        let (mut upper,uk,mut ua)=large_stream_fixture(37,Layout::Pairs);
        let (mut lower,lk,mut la)=large_stream_fixture(38,Layout::Packed);
        let id=Identity{uid:0,gid:0,groups:&[]};
        let content=alloc::vec![0x51u8;65*BLOCK_SIZE+1];
        {
            let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
            let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,512).unwrap();
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.overlay_create_file(&mut ua,&uk,&mut lv,id,1,"/large",0o600,0,
                    &content,1,512,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.overlay_write_at(&mut ua,&uk,&mut lv,id,1,"/large",0,
                    &content,2,512,0).unwrap();
            }
        }
        let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
        let mut v=ReadView::open(&mut s,&mut ua,&uk,id,1,512).unwrap();
        let mut out=alloc::vec![0;content.len()];
        assert_eq!(v.read("/large",0,&mut out).unwrap(),content.len());
        assert_eq!(out,content);
    }

    #[test]
    fn catalog_overlay_stream_tree_has_no_fixed_256_node_ceiling(){
        use super::read_view::{ReadView,ViewError};
        use sosofs::permissions::Identity;
        let (mut upper,uk,mut ua)=large_stream_fixture(32,Layout::Pairs);
        let (mut lower,lk,mut la)=large_stream_fixture(33,Layout::Packed);
        let p=root_permissions();
        let id=Identity{uid:0,gid:0,groups:&[]};
        let count=300;
        let tree={
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            let (ino,_)=s.create_catalog_directory(&mut la,&lk,1,"tree",p,1,512,0).unwrap();
            ino
        };
        {
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.seed_empty_files_for_test(&mut la,&lk,tree,count,p,512).unwrap();
        }
        let lower_pin=la.current().unwrap();
        let lower_before=lower.clone();
        let old=ua.current().unwrap();
        let upper_before=upper.clone();
        {
            let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
            let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,512).unwrap();
            // The real destination capacity, not a hard-coded node
            // ceiling, must reject an impossible reservation.
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                assert!(s.overlay_rename_directory(&mut ua,&uk,&mut lv,id,1,"/tree","/moved",
                    2,512,400).is_err());
            }
            assert_eq!(ua.current().unwrap(),old);
            assert_eq!(upper.data(),upper_before.data());
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                let pin=s.overlay_rename_directory(&mut ua,&uk,&mut lv,id,1,"/tree","/moved",
                    2,512,0).unwrap();
                assert_eq!(pin.generation,old.generation+1);
            }
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            let mut uv=ReadView::open(&mut s,&mut ua,&uk,id,1,512).unwrap();
            let expected:Vec<alloc::string::String>=(0..count)
                .map(|i|alloc::format!("file-{i:05}")).collect();
            assert_eq!(uv.list("/moved",count).unwrap(),expected);
            assert_eq!(uv.stat("/tree"),Err(ViewError::Whiteout));
            assert_eq!(uv.stat("/moved/file-00299").unwrap().size,0);
            assert_eq!(lv.list("/tree",count).unwrap(),expected);
        }
        assert_eq!(lower.data(),lower_before.data());
        assert_eq!(la.current().unwrap(),lower_pin);
    }

    #[test]
    fn catalog_overlay_stream_large_file_preserves_sparse_holes_and_atomic_patch(){
        use super::read_view::ReadView;
        use sosofs::permissions::Identity;
        let (mut upper,uk,mut ua)=large_stream_fixture(28,Layout::Pairs);
        let (mut lower,lk,mut la)=large_stream_fixture(29,Layout::Packed);
        let id=Identity{uid:0,gid:0,groups:&[]};
        let data=alloc::vec![0x37u8;70*BLOCK_SIZE+17];
        {
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.create_catalog_file(&mut la,&lk,1,"large",root_permissions(),1,&data,512,0).unwrap();
        }
        let far=(1u64<<30)+3;
        {
            let mut us=Storage::attach_current(&mut upper,&mut ua).unwrap();
            let mut uv=ReadView::open(&mut us,&mut ua,&uk,id,1,512).unwrap();
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.overlay_write_at(&mut la,&lk,&mut uv,id,1,"/large",far,b"L",2,512,0).unwrap();
        }
        let lower_pin=la.current().unwrap();
        let lower_before=lower.clone();
        let old=ua.current().unwrap();
        let before=upper.clone();
        let patch=(1u64<<31)+BLOCK_SIZE as u64-1;
        let ino;
        {
            let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
            let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,512).unwrap();
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                // Exact allocation preflight must reject without writes.
                assert!(s.overlay_copy_up_at(&mut ua,&uk,&mut lv,id,1,"/large",patch,
                    b"XY",3,512,400).is_err());
            }
            assert_eq!(upper.data(),before.data());
            assert_eq!(ua.current().unwrap(),old);
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                let (new,pin)=s.overlay_copy_up_at(&mut ua,&uk,&mut lv,id,1,"/large",patch,
                    b"XY",3,512,0).unwrap();
                assert_eq!(pin.generation,old.generation+1);
                ino=new;
            }
        }
        assert_eq!(lower.data(),lower_before.data());
        assert_eq!(la.current().unwrap(),lower_pin);
        let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
        let g=s.verify_current(&uk,512).unwrap();
        assert_eq!(g.references().values().filter(|c|c.kind==block::Kind::Data && c.owner==ino).count(),74);
        let mut out=[9u8;8];
        for offset in [0,64*BLOCK_SIZE as u64,70*BLOCK_SIZE as u64+9]{
            assert_eq!(s.read_catalog_file(&mut ua,&g,&uk,ino,offset,&mut out).unwrap(),8);
            assert_eq!(out,[0x37;8]);
        }
        assert_eq!(s.read_catalog_file(&mut ua,&g,&uk,ino,70*BLOCK_SIZE as u64+16,&mut out).unwrap(),8);
        assert_eq!(out,[0x37,0,0,0,0,0,0,0]);
        assert_eq!(s.read_catalog_file(&mut ua,&g,&uk,ino,far-3,&mut out).unwrap(),8);
        assert_eq!(out,[0,0,0,b'L',0,0,0,0]);
        assert_eq!(s.read_catalog_file(&mut ua,&g,&uk,ino,patch-2,&mut out).unwrap(),4);
        assert_eq!(out,[0,0,b'X',b'Y',0,0,0,0]);
    }

    struct StreamRevoker<'a>{
        device:MemBlockDevice,
        revoked:&'a core::cell::Cell<bool>,
        writes:usize,
        revoke_at:usize,
    }
    impl BlockDevice for StreamRevoker<'_>{
        fn block_count(&self)->u64{self.device.block_count()}
        fn read_block(&mut self,b:u64,buf:&mut Block)->Result<(),BlockError>{self.device.read_block(b,buf)}
        fn write_block(&mut self,b:u64,buf:&Block)->Result<(),BlockError>{
            self.device.write_block(b,buf)?;
            self.writes+=1;
            if self.writes==self.revoke_at{self.revoked.set(true);}
            Ok(())
        }
        fn flush(&mut self)->Result<(),BlockError>{self.device.flush()}
    }

    #[test]
    fn catalog_overlay_stream_revocation_after_staging_never_publishes_partial_file(){
        use super::read_view::{ReadView,ViewError};
        use sosofs::permissions::Identity;
        for revoke_at in [6,140]{
        let (upper,uk,mut ua)=large_stream_fixture(30,Layout::Pairs);
        let (mut lower,lk,mut la)=large_stream_fixture(31,Layout::Packed);
        let id=Identity{uid:0,gid:0,groups:&[]};
        {
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.create_catalog_file(&mut la,&lk,1,"large",root_permissions(),1,
                &alloc::vec![7u8;70*BLOCK_SIZE],512,0).unwrap();
        }
        let old=ua.current().unwrap();
        let lower_before=lower.clone();
        let lower_pin=la.current().unwrap();
        let revoked=core::cell::Cell::new(false);
        let mut la=Revocable{inner:la,revoked:&revoked};
        let mut upper=StreamRevoker{device:upper,revoked:&revoked,writes:0,revoke_at};
        {
            let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
            let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,512).unwrap();
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            assert!(s.overlay_copy_up(&mut ua,&uk,&mut lv,id,1,"/large",Some("/new"),
                None,2,512,0).is_err());
        }
        assert!(revoked.get());
        assert!(upper.writes>=revoke_at);
        if revoke_at==6{assert_eq!(upper.writes,6);}
        else{assert!(upper.writes>revoke_at);}
        assert_eq!(ua.current().unwrap(),old);
        assert_eq!(lower.data(),lower_before.data());
        revoked.set(false);
        assert_eq!(la.current().unwrap(),lower_pin);
        let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
        let mut view=ReadView::open(&mut s,&mut ua,&uk,id,1,512).unwrap();
        assert_eq!(view.stat("/new"),Err(ViewError::NotFound));
        assert_eq!(view.stat("/large"),Err(ViewError::NotFound));
        assert!(view.list("/",0).unwrap().is_empty());
        }
    }

    #[test]
    fn catalog_overlay_nested_copy_up_and_sparse_partial_writes_keep_unaffected_extents(){
        use super::read_view::{ReadView,ViewError};
        use sosofs::permissions::Identity;
        let (mut upper,uk,mut ua)=namespace_fixture(17,Layout::Pairs);
        let (mut lower,lk,mut la)=namespace_fixture(18,Layout::Pairs);
        let p=layout::InodePermissions{uid:1000,gid:100,mode:0o755};
        let file=layout::InodePermissions{mode:0o640,..p};
        let id=Identity{uid:1000,gid:100,groups:&[]};
        let scope={
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            s.create_catalog_directory(&mut ua,&uk,1,"upper",p,1,128,0).unwrap().0
        };
        let a={
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.create_catalog_directory(&mut la,&lk,1,"a",p,1,128,0).unwrap().0
        };
        let b={
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.create_catalog_directory(&mut la,&lk,a,"b",p,1,128,0).unwrap().0
        };
        {
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.create_catalog_file(&mut la,&lk,b,"file",file,1,
                &alloc::vec![3u8;3*BLOCK_SIZE],128,0).unwrap();
        }
        let lower_original=lower.clone();
        let lower_pin=la.current().unwrap();
        let old=ua.current().unwrap();
        let original=upper.clone();
        {
            let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
            let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,128).unwrap();
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                // No parent or inode may become durable if capacity fails.
                assert!(s.overlay_copy_up_at(&mut ua,&uk,&mut lv,id,scope,"/a/b/file",
                    BLOCK_SIZE as u64-1,b"AB",2,128,96).is_err());
            }
            assert_eq!(upper.data(),original.data());
            assert_eq!(ua.current().unwrap(),old);
            let ino={
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                let (ino,pin)=s.overlay_copy_up_at(&mut ua,&uk,&mut lv,id,scope,"/a/b/file",
                    BLOCK_SIZE as u64-1,b"AB",2,128,0).unwrap();
                assert_eq!(pin.generation,old.generation+1);
                ino
            };
            let retained;
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                let g=s.verify_current(&uk,128).unwrap();
                assert_eq!(g.next_inode(),Some(ino+1));
                retained=g.references().values().find(|c|c.kind==block::Kind::Data &&
                    c.owner==ino && c.record.logical==2).unwrap().record;
                let mut out=[0;4];
                assert_eq!(s.read_catalog_file(&mut ua,&g,&uk,ino,BLOCK_SIZE as u64-2,&mut out).unwrap(),4);
                assert_eq!(out,[3,b'A',b'B',3]);
                s.overlay_write_at(&mut ua,&uk,&mut lv,id,scope,"/a/b/file",
                    BLOCK_SIZE as u64-1,b"XY",3,128,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                let g=s.verify_current(&uk,128).unwrap();
                assert_eq!(g.references().get(&retained.physical).unwrap().record,retained);
                let mut out=[0;4];
                assert_eq!(s.read_catalog_file(&mut ua,&g,&uk,ino,BLOCK_SIZE as u64-2,&mut out).unwrap(),4);
                assert_eq!(out,[3,b'X',b'Y',3]);
                s.overlay_write_at(&mut ua,&uk,&mut lv,id,scope,"/a/b/file",
                    8*BLOCK_SIZE as u64+2,b"Z",4,128,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                let g=s.verify_current(&uk,128).unwrap();
                assert_eq!(g.references().get(&retained.physical).unwrap().record,retained);
                assert_eq!(g.references().values().filter(|c|c.kind==block::Kind::Data && c.owner==ino).count(),4);
                let mut out=[9;4];
                assert_eq!(s.read_catalog_file(&mut ua,&g,&uk,ino,7*BLOCK_SIZE as u64,&mut out).unwrap(),4);
                assert_eq!(out,[0;4]);
                assert_eq!(s.read_catalog_file(&mut ua,&g,&uk,ino,8*BLOCK_SIZE as u64,&mut out).unwrap(),3);
                assert_eq!(out,[0,0,b'Z',0]);
                let pin=ua.current().unwrap();
                assert_eq!(s.overlay_write_at(&mut ua,&uk,&mut lv,id,scope,"/a/b/file",
                    u64::MAX,b"",4,128,0).unwrap(),pin);
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.overlay_create_file(&mut ua,&uk,&mut lv,id,scope,"/a/b/new",0o666,0o027,
                    b"new",5,128,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                let mut uv=ReadView::open(&mut s,&mut ua,&uk,id,scope,128).unwrap();
                let stat=uv.stat("/a/b/new").unwrap();
                assert_eq!(stat.permissions,layout::InodePermissions{uid:1000,gid:100,mode:0o640});
                assert_eq!(uv.stat("/a/b").unwrap().permissions,p);
                assert_eq!(uv.stat("/missing"),Err(ViewError::NotFound));
            }
        }
        assert_eq!(lower.data(),lower_original.data());
        assert_eq!(la.current().unwrap(),lower_pin);
    }

    #[test]
    fn catalog_overlay_truncate_and_reextend_never_resurrect_old_data(){
        use super::read_view::ReadView;
        use sosofs::permissions::Identity;
        let (mut upper,uk,mut ua)=namespace_fixture(21,Layout::Pairs);
        let (mut lower,lk,mut la)=namespace_fixture(22,Layout::Pairs);
        let p=layout::InodePermissions{uid:1000,gid:100,mode:0o755};
        let id=Identity{uid:1000,gid:100,groups:&[]};
        let scope={
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            s.create_catalog_directory(&mut ua,&uk,1,"upper",p,1,128,0).unwrap().0
        };
        let ino={
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            s.create_catalog_file(&mut ua,&uk,scope,"file",p,1,
                &alloc::vec![0x7au8;3*BLOCK_SIZE],128,0).unwrap().0
        };
        let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
        let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,128).unwrap();
        let first;
        {
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            let g=s.verify_current(&uk,128).unwrap();
            first=g.references().values().find(|c|c.kind==block::Kind::Data &&
                c.owner==ino && c.record.logical==0).unwrap().record;
            s.overlay_truncate_upper(&mut ua,&uk,&mut lv,id,scope,"/file",
                BLOCK_SIZE as u64+2,2,128,0).unwrap();
        }
        let tail;
        {
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            let g=s.verify_current(&uk,128).unwrap();
            assert_eq!(g.references().get(&first.physical).unwrap().record,first);
            assert_eq!(g.references().values().filter(|c|c.kind==block::Kind::Data && c.owner==ino).count(),2);
            tail=g.references().values().find(|c|c.kind==block::Kind::Data &&
                c.owner==ino && c.record.logical==1).unwrap().record;
            s.overlay_truncate_upper(&mut ua,&uk,&mut lv,id,scope,"/file",
                5*BLOCK_SIZE as u64,3,128,0).unwrap();
        }
        {
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            let g=s.verify_current(&uk,128).unwrap();
            assert_eq!(g.references().get(&first.physical).unwrap().record,first);
            assert_eq!(g.references().get(&tail.physical).unwrap().record,tail);
            let mut out=[9;8];
            assert_eq!(s.read_catalog_file(&mut ua,&g,&uk,ino,BLOCK_SIZE as u64,&mut out).unwrap(),8);
            assert_eq!(out,[0x7a,0x7a,0,0,0,0,0,0]);
            assert_eq!(s.read_catalog_file(&mut ua,&g,&uk,ino,3*BLOCK_SIZE as u64,&mut out).unwrap(),8);
            assert_eq!(out,[0;8]);
            s.overlay_truncate_upper(&mut ua,&uk,&mut lv,id,scope,"/file",0,4,128,0).unwrap();
        }
        let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
        let g=s.verify_current(&uk,128).unwrap();
        assert_eq!(g.references().values().filter(|c|c.kind==block::Kind::Data && c.owner==ino).count(),0);
        let mut out=[9;8];
        assert_eq!(s.read_catalog_file(&mut ua,&g,&uk,ino,0,&mut out).unwrap(),0);
        assert_eq!(out,[0;8]);
    }

    #[test]
    fn catalog_overlay_rmdir_proves_merged_emptiness_and_prevents_resurrection(){
        use super::read_view::{ReadView,ViewError};
        use sosofs::permissions::Identity;
        let (mut upper,uk,mut ua)=namespace_fixture(23,Layout::Pairs);
        let (mut lower,lk,mut la)=namespace_fixture(24,Layout::Pairs);
        let p=layout::InodePermissions{uid:1000,gid:100,mode:0o755};
        let id=Identity{uid:1000,gid:100,groups:&[]};
        let scope={
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            s.create_catalog_directory(&mut ua,&uk,1,"upper",p,1,128,0).unwrap().0
        };
        let dir={
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.create_catalog_directory(&mut la,&lk,1,"dir",p,1,128,0).unwrap().0
        };
        {
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.create_catalog_file(&mut la,&lk,dir,"child",p,1,b"lower",128,0).unwrap();
        }
        let lower_pin=la.current().unwrap();
        {
            let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
            let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,128).unwrap();
            let before=upper.clone();
            let old=ua.current().unwrap();
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                assert!(s.overlay_rmdir(&mut ua,&uk,&mut lv,id,scope,"/dir",2,128,0).is_err());
            }
            assert_eq!(ua.current().unwrap(),old);
            assert_eq!(upper.data(),before.data());
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.overlay_unlink(&mut ua,&uk,&mut lv,id,scope,"/dir/child",3,128,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.overlay_rmdir(&mut ua,&uk,&mut lv,id,scope,"/dir",4,128,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.overlay_mkdir(&mut ua,&uk,&mut lv,id,scope,"/dir",
                    0o777,0o027,5,128,0).unwrap();
            }
            let old=ua.current().unwrap();
            let before=upper.clone();
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                assert!(s.overlay_copy_up(&mut ua,&uk,&mut lv,id,scope,"/dir/child",
                    None,None,5,128,0).is_err());
            }
            assert_eq!(ua.current().unwrap(),old);
            assert_eq!(upper.data(),before.data());
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.overlay_mkdir(&mut ua,&uk,&mut lv,id,scope,"/new",
                    0o777,0o027,6,128,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                let mut uv=ReadView::open(&mut s,&mut ua,&uk,id,scope,128).unwrap();
                assert_eq!(uv.stat("/dir").unwrap().file_type,layout::FT_DIR);
                assert_eq!(uv.stat("/dir/child"),Err(ViewError::NotFound));
                assert!(uv.list("/dir",0).unwrap().is_empty());
                assert_eq!(uv.stat("/new").unwrap().permissions,
                    layout::InodePermissions{uid:1000,gid:100,mode:0o750});
                assert_eq!(uv.list("/",2).unwrap(),alloc::vec![alloc::string::String::from("dir"),alloc::string::String::from("new")]);
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                s.overlay_rmdir(&mut ua,&uk,&mut lv,id,scope,"/new",7,128,0).unwrap();
            }
            assert_eq!(lv.stat("/dir/child").unwrap().size,5);
        }
        assert_eq!(la.current().unwrap(),lower_pin);
    }

    #[test]
    fn catalog_overlay_opaque_rename_tree_and_recreation_never_expose_lower_children(){
        use super::read_view::{ReadView,ViewError,namespace::{Namespace,Layers}};
        use sosofs::permissions::Identity;
        let (mut base,bk,mut ba)=namespace_fixture(25,Layout::Pairs);
        let (mut upper,uk,mut ua)=namespace_fixture(26,Layout::Pairs);
        let (mut lower,lk,mut la)=namespace_fixture(27,Layout::Pairs);
        let p=layout::InodePermissions{uid:1000,gid:100,mode:0o755};
        let id=Identity{uid:1000,gid:100,groups:&[]};
        {
            let mut s=Storage::attach_current(&mut base,&mut ba).unwrap();
            s.create_catalog_directory(&mut ba,&bk,1,"overlay",p,1,128,0).unwrap();
        }
        let scope={
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            s.create_catalog_directory(&mut ua,&uk,1,"upper",p,1,128,0).unwrap().0
        };
        let dir={
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.create_catalog_directory(&mut la,&lk,1,"old",p,1,128,0).unwrap().0
        };
        let sub={
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.create_catalog_directory(&mut la,&lk,dir,"nested",p,1,128,0).unwrap().0
        };
        {
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.create_catalog_file(&mut la,&lk,sub,"file",p,1,b"tree",128,0).unwrap();
        }
        let old=ua.current().unwrap();
        let lower_pin=la.current().unwrap();
        let lower_before=lower.clone();
        {
            let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
            let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,128).unwrap();
            let before=upper.clone();
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                assert!(s.overlay_rename_directory(&mut ua,&uk,&mut lv,id,scope,
                    "/old","/old/nested/moved",2,128,0).is_err());
            }
            assert_eq!(upper.data(),before.data());
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                assert!(s.overlay_rename_directory(&mut ua,&uk,&mut lv,id,scope,
                    "/old","/moved",2,128,96).is_err());
            }
            assert_eq!(ua.current().unwrap(),old);
            assert_eq!(upper.data(),before.data());
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                let pin=s.overlay_rename_directory(&mut ua,&uk,&mut lv,id,scope,
                    "/old","/moved",2,128,0).unwrap();
                assert_eq!(pin.generation,old.generation+1);
            }
            let original_ref;
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                let g=s.verify_current(&uk,128).unwrap();
                original_ref=g.references().values().find(|c|c.kind==block::Kind::Data).unwrap().record;
                s.overlay_rename_directory(&mut ua,&uk,&mut lv,id,scope,
                    "/moved","/final",3,128,0).unwrap();
            }
            {
                let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
                let g=s.verify_current(&uk,128).unwrap();
                assert_eq!(g.references().get(&original_ref.physical).unwrap().record,original_ref);
                s.overlay_mkdir(&mut ua,&uk,&mut lv,id,scope,"/old",0o755,0,4,128,0).unwrap();
            }
            let mut us=Storage::attach_current(&mut upper,&mut ua).unwrap();
            let uv=ReadView::open(&mut us,&mut ua,&uk,id,scope,128).unwrap();
            let mut layers=Layers::new(uv).unwrap();
            layers.add_lower(lv).unwrap();
            let mut bs=Storage::attach_current(&mut base,&mut ba).unwrap();
            let bv=ReadView::open(&mut bs,&mut ba,&bk,id,1,128).unwrap();
            let mut ns=Namespace::new(bv).unwrap();
            ns.mount_layers("/overlay",layers).unwrap();
            ns.seal().unwrap();
            let mut out=[0;4];
            assert_eq!(ns.read("/overlay/final/nested/file",0,&mut out).unwrap(),4);
            assert_eq!(&out,b"tree");
            assert!(ns.list("/overlay/old",0).unwrap().is_empty());
            assert_eq!(ns.read("/overlay/old/nested/file",0,&mut out),Err(ViewError::NotFound));
            assert_eq!(out,[0;4]);
            assert_eq!(ns.stat("/overlay/moved"),Err(ViewError::NotFound));
        }
        assert_eq!(lower.data(),lower_before.data());
        assert_eq!(la.current().unwrap(),lower_pin);
    }

    #[test]
    fn catalog_overlay_directory_materialization_denial_is_atomic(){
        use super::read_view::{ReadView,ViewError};
        use sosofs::permissions::Identity;
        let (mut upper,uk,mut ua)=namespace_fixture(19,Layout::Pairs);
        let (mut lower,lk,mut la)=namespace_fixture(20,Layout::Pairs);
        let p=layout::InodePermissions{uid:1000,gid:100,mode:0o755};
        let id=Identity{uid:1000,gid:100,groups:&[]};
        let scope={
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            s.create_catalog_directory(&mut ua,&uk,1,"upper",p,1,128,0).unwrap().0
        };
        let a={
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.create_catalog_directory(&mut la,&lk,1,"a",p,1,128,0).unwrap().0
        };
        {
            let mut s=Storage::attach_current(&mut lower,&mut la).unwrap();
            s.create_catalog_directory(&mut la,&lk,a,"denied",
                layout::InodePermissions{uid:2000,gid:200,mode:0o700},1,128,0).unwrap();
        }
        let old=ua.current().unwrap();
        let original=upper.clone();
        let mut ls=Storage::attach_current(&mut lower,&mut la).unwrap();
        let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,128).unwrap();
        {
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            assert!(s.overlay_materialize_directory(&mut ua,&uk,&mut lv,id,scope,
                "/a/denied",2,128,0).is_err());
        }
        assert_eq!(upper.data(),original.data());
        assert_eq!(ua.current().unwrap(),old);
        {
            let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
            let (_,pin)=s.overlay_materialize_directory(&mut ua,&uk,&mut lv,id,scope,
                "/a",2,128,0).unwrap();
            assert_eq!(pin.generation,old.generation+1);
        }
        let mut s=Storage::attach_current(&mut upper,&mut ua).unwrap();
        let mut uv=ReadView::open(&mut s,&mut ua,&uk,id,scope,128).unwrap();
        assert_eq!(uv.stat("/a").unwrap().permissions,p);
        assert_eq!(uv.stat("/a/denied"),Err(ViewError::NotFound));
        assert!(uv.list("/a",0).unwrap().is_empty());
    }

    #[test]
    fn catalog_incremental_reuses_unchanged_leaf_after_same_size_replace(){
        let mut device=MemBlockDevice::new(158);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
            layout:Layout::Pairs,physical_blocks:158};
        let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut device,&mut authority,&key,request,80,root_permissions()).unwrap();
        {
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let data=alloc::vec![3u8;20*BLOCK_SIZE];
            s.create_catalog_file(&mut authority,&key,1,"large",root_permissions(),1,&data,80,0).unwrap();
        }
        let ino={
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            s.create_catalog_file(&mut authority,&key,1,"small",root_permissions(),1,b"old",80,0).unwrap().0
        };
        let old_leaf;
        {
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let g=s.verify_current(&key,80).unwrap();
            old_leaf=g.references().values().find(|c|c.kind==block::Kind::Tree && c.record.logical==1)
                .unwrap().record;
            s.replace_catalog_file(&mut authority,&key,ino,2,b"new",80,0).unwrap();
        }
        let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
        let g=s.verify_current(&key,80).unwrap();
        assert_eq!(g.references().get(&old_leaf.physical).unwrap().record,old_leaf);
        let mut out=[0;3];
        assert_eq!(s.read_catalog_file(&mut authority,&g,&key,ino,0,&mut out).unwrap(),3);
        assert_eq!(&out,b"new");
    }

    #[test]
    fn catalog_incremental_insertion_preserves_unrelated_leaf_boundaries(){
        let mut device=MemBlockDevice::new(258);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
            layout:Layout::Pairs,physical_blocks:258};
        let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut device,&mut authority,&key,request,130,root_permissions()).unwrap();
        let large={
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let data=alloc::vec![3u8;32*BLOCK_SIZE];
            s.create_catalog_file(&mut authority,&key,1,"large",root_permissions(),1,&data,130,0).unwrap().0
        };
        let old_leaf;
        {
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let g=s.verify_current(&key,130).unwrap();
            old_leaf=g.references().values().find(|c|c.kind==block::Kind::Tree && c.record.logical==2)
                .unwrap().record;
            s.create_catalog_file(&mut authority,&key,1,"small",root_permissions(),2,b"new",130,0).unwrap();
        }
        let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
        let g=s.verify_current(&key,130).unwrap();
        assert_eq!(g.references().get(&old_leaf.physical).unwrap().record,old_leaf);
        let mut out=[0;3];
        assert_eq!(s.read_catalog_file(&mut authority,&g,&key,large,16*BLOCK_SIZE as u64,&mut out).unwrap(),3);
        assert_eq!(out,[3;3]);
    }

    #[test]
    fn catalog_compaction_reclaims_groups_without_overwriting_active_records(){
        let blocks=92;
        let mut device=MemBlockDevice::new(blocks);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let request=GenesisRequest{device:DEVICE,binding:BINDING,key_epoch:1,
            layout:Layout::Packed,physical_blocks:blocks};
        let mut authority=FreshAuthority{request,current:None,authorized:true,fail:0};
        provision_empty_catalog(&mut device,&mut authority,&key,request,89,root_permissions()).unwrap();
        let a={
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            s.create_catalog_file(&mut authority,&key,1,"a",root_permissions(),1,b"first",89,0).unwrap().0
        };
        let b={
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            s.create_catalog_file(&mut authority,&key,1,"b",root_permissions(),2,b"second",89,0).unwrap().0
        };
        let original=device.clone();
        let pin=authority.current().unwrap();
        {
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            let g=s.verify_current(&key,89).unwrap();
            assert_eq!(s.geometry().capacity(&g).unwrap().occupied_physical_blocks,60);
            // The one free group is required by compaction; a physical
            // floor of 30 forbids temporarily spending it.
            assert!(s.compact_catalog_groups(&mut authority,&key,&[0,1],89,30).is_err());
        }
        assert_eq!(device.data(),original.data());
        assert_eq!(authority.current().unwrap(),pin);
        {
            let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
            s.compact_catalog_groups(&mut authority,&key,&[0,1],89,0).unwrap();
        }
        assert_eq!(&device.data()[2*BLOCK_SIZE..62*BLOCK_SIZE],
            &original.data()[2*BLOCK_SIZE..62*BLOCK_SIZE]);
        let mut s=Storage::attach_current(&mut device,&mut authority).unwrap();
        let g=s.verify_current(&key,89).unwrap();
        assert_eq!(s.geometry().capacity(&g).unwrap().occupied_physical_blocks,30);
        assert_eq!(s.geometry().capacity(&g).unwrap().allocatable_physical_blocks,60);
        let mut out=[0;6];
        assert_eq!(s.read_catalog_file(&mut authority,&g,&key,a,0,&mut out).unwrap(),5);
        assert_eq!(&out[..5],b"first");
        assert_eq!(s.read_catalog_file(&mut authority,&g,&key,b,0,&mut out).unwrap(),6);
        assert_eq!(&out,b"second");
    }

    #[test]
    fn catalog_read_authenticates_lookup_clamps_eof_and_fences_stale_authority(){
        let (mut device,key,_,pin)=catalog_fixture(0);
        let mut authority=Authority{pin,fail:0};
        let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
        let graph=storage.verify_current(&key,12).unwrap();
        let item=storage.lookup_catalog_item(&mut authority,&graph,&key,Key::inode(7))
            .unwrap().unwrap();
        assert_eq!(item.key,Key::inode(7));
        assert!(storage.lookup_catalog_item(&mut authority,&graph,&key,Key::inode(8))
            .unwrap().is_none());
        let mut out=[99;8];
        assert_eq!(storage.read_catalog_file(&mut authority,&graph,&key,7,1,&mut out).unwrap(),3);
        assert_eq!(&out,b"ile\0\0\0\0\0");
        assert_eq!(storage.read_catalog_file(&mut authority,&graph,&key,7,u64::MAX,&mut out).unwrap(),0);
        assert_eq!(out,[0;8]);
        authority.pin=RootPin{generation:2,digest:[9;32],..pin};
        out.fill(99);
        assert!(storage.read_catalog_file(&mut authority,&graph,&key,7,0,&mut out).is_err());
        assert_eq!(out,[0;8]);
    }

    #[test]
    fn catalog_sparse_read_returns_zero_holes_and_verified_data(){
        let mut device=MemBlockDevice::new(18);
        let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
        let geometry=Geometry::new(18).unwrap().slots();
        let mut content=[0;4096];
        content[..4].copy_from_slice(b"tail");
        let data=initial_record(&mut device,&key,context(Kind::Data,4,1,7,1),&content);
        let mut items=catalog_items(data,7,layout::FT_FILE,4100);
        items[3].key.offset=4096;
        let tree=initial_record(&mut device,&key,context(Kind::Tree,2,1,0,0),
            &encrypted_catalog::encode_root_leaf(&items,geometry,1,8).unwrap());
        let bitmap=initial_record(&mut device,&key,context(Kind::Bitmap,3,1,0,0),
            &encode_bitmap_leaf(0,geometry,&[31,0]).unwrap());
        let root=RootCommitment{layout:Layout::Pairs,profile:Profile::Catalog,
            device:DEVICE,binding:BINDING,key_epoch:1,generation:1,geometry,
            previous:[0;32],tree,bitmap};
        let bytes=root.encode().unwrap();
        device.write_block(0,&wrap_root(&bytes)).unwrap();
        let pin=RootPin{device:DEVICE,binding:BINDING,key_epoch:1,generation:1,digest:digest(&bytes)};
        let mut authority=Authority{pin,fail:0};
        let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
        let graph=storage.verify_current(&key,10).unwrap();
        let mut out=[99;9];
        assert_eq!(storage.read_catalog_file(&mut authority,&graph,&key,7,4094,&mut out).unwrap(),6);
        assert_eq!(&out,b"\0\0tail\0\0\0");
    }

    #[test]
    fn catalog_publication_checks_semantics_and_inode_high_water_before_cas(){
        use sosofs::{encrypted_catalog as cat,layout};
        for variant in 0..=4 {
            let (mut device,key,old,pin)=catalog_fixture(0);
            let mut authority=Authority{pin,fail:0};
            {
                let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
                let graph=storage.verify_current(&key,12).unwrap();
                let ino=if variant==2{8}else{7};
                let mut content=[0;4096];
                content[..4].copy_from_slice(b"next");
                let data=storage.stage(&mut authority,&graph,&key,
                    context(Kind::Data,7,2,ino,0),&content).unwrap();
                let mut items=catalog_items(data,ino,layout::FT_FILE,4);
                if variant==3 {
                    if let cat::Value::Inode{nlink,..}=&mut items[2].value{*nlink=2;}
                }
                let tree=storage.stage(&mut authority,&graph,&key,
                    context(Kind::Tree,8,2,0,0),
                    &cat::encode_root_leaf(&items,old.geometry,2,if variant==1{9}else{11}).unwrap()).unwrap();
                let bitmap=storage.stage(&mut authority,&graph,&key,
                    context(Kind::Bitmap,9,2,0,0),
                    &encode_bitmap_leaf(0,old.geometry,&[131,3]).unwrap()).unwrap();
                let next=RootCommitment{generation:2,previous:pin.digest,tree,bitmap,
                    profile:if variant==4{Profile::Graph}else{old.profile},..old};
                let result=storage.publish(&mut authority,&key,&graph,pin,next,12);
                assert_eq!(result.is_ok(),variant==0);
                assert_eq!(authority.pin.generation,if variant==0{2}else{1});
            }
            let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
            let graph=storage.verify_current(&key,12).unwrap();
            assert_eq!(graph.next_inode(),Some(if variant==0{11}else{10}));
        }
    }

    #[test]
    fn multi_level_graph_rejects_aliasing_wrong_levels_and_duplicate_identity(){
        for variant in 0..4 {
            let mut device=MemBlockDevice::new(18);
            let key=DataKey::generate(DEVICE,BINDING,1).unwrap();
            let geometry=Geometry::new(18).unwrap().slots();
            let a=initial_record(&mut device,&key,context(Kind::Data,4,1,7,0),&[1;4096]);
            let b=initial_record(&mut device,&key,
                context(Kind::Data,5,1,7,if variant==3{0}else{1}),&[2;4096]);
            let plain=encode_node(Kind::Tree,0,&[Child{kind:Kind::Data,owner:7,record:a}],
                geometry,1).unwrap();
            let left=initial_record(&mut device,&key,context(Kind::Tree,6,1,0,1),&plain);
            let plain=encode_node(Kind::Tree,0,&[Child{kind:Kind::Data,owner:7,
                record:if variant==1{a}else{b}}],geometry,1).unwrap();
            let right=initial_record(&mut device,&key,context(Kind::Tree,7,1,0,2),&plain);
            let children=[Child{kind:Kind::Tree,owner:0,record:left},
                Child{kind:Kind::Tree,owner:0,record:right}];
            let plain=encode_node(Kind::Tree,if variant==2{2}else{1},&children,geometry,1).unwrap();
            let tree=initial_record(&mut device,&key,context(Kind::Tree,2,1,0,0),&plain);
            let plain=encode_bitmap_leaf(0,geometry,
                &[if variant==1{0b11011111}else{0xff},0]).unwrap();
            let bitmap=initial_record(&mut device,&key,context(Kind::Bitmap,3,1,0,0),&plain);
            let root=RootCommitment{layout:Layout::Pairs,profile:Profile::Graph,device:DEVICE,binding:BINDING,key_epoch:1,generation:1,
                geometry,previous:[0;32],tree,bitmap};
            let bytes=root.encode().unwrap();
            device.write_block(0,&wrap_root(&bytes)).unwrap();
            let pin=RootPin{device:DEVICE,binding:BINDING,key_epoch:1,generation:1,digest:digest(&bytes)};
            let mut storage=Storage::attach(&mut device,pin).unwrap();
            let result=storage.verify_current(&key,10);
            if variant==0 {
                assert_eq!(result.unwrap().free_records(),2);
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn exact_geometry_excludes_roots_and_prevents_overflow(){
        for n in [0,1,2,4,5,7,u64::MAX]{assert!(Geometry::new(n).is_err());}
        let g=Geometry::new(18).unwrap();
        assert_eq!(g.slots(),10);
        assert_eq!(g.record_capacity(),8);
        assert_eq!(g.record_start(2).unwrap(),2);
        assert_eq!(g.record_start(9).unwrap(),16);
        assert_eq!(g.physical_cost(8).unwrap(),16);
        for n in [0,1,10,u64::MAX]{assert!(g.record_start(n).is_err());}
        assert!(g.physical_cost(9).is_err());
        let g=Geometry::new(u64::MAX-1).unwrap();
        assert_eq!(g.record_start(g.slots()-1).unwrap(),u64::MAX-3);
    }

    #[test]
    fn publish_and_recover_exact_graph_after_ambiguous_authority_result(){
        for fail in [0,1,2]{
            let (mut device,key,old,pin)=fixture();
            let original=device.clone();
            let mut authority=Authority{pin,fail};
            let next;
            {
                let mut storage=Storage::attach(&mut device,pin).unwrap();
                let graph=storage.verify_current(&key,10).unwrap();
                assert_eq!(graph.free_records(),5);
                next=stage_next(&mut storage,&mut authority,&key,old,&graph,pin);
                let result=storage.publish(&mut authority,&key,&graph,pin,next,10);
                assert_eq!(result.is_ok(),fail==0);
                assert!(storage.stage(&mut authority,&graph,&key,context(Kind::Data,8,2,7,1),&[9;4096]).is_err());
            }
            // Root slot A and all old record pairs have not been touched.
            assert_eq!(&device.data()[..BLOCK_SIZE],&original.data()[..BLOCK_SIZE]);
            assert_eq!(&device.data()[2*BLOCK_SIZE..8*BLOCK_SIZE],
                &original.data()[2*BLOCK_SIZE..8*BLOCK_SIZE]);
            let current=authority.pin;
            {
                let mut storage=Storage::attach(&mut device,current).unwrap();
                let graph=storage.verify_current(&key,10).unwrap();
                assert_eq!(graph.root(),if fail==1{old}else{next});
                assert_eq!(graph.is_occupied(4),fail==1);
                assert_eq!(graph.is_occupied(5),fail!=1);
            }
            if fail!=1 {
                let mut rollback=original.clone();
                assert!(Storage::attach(&mut rollback,current).is_err());
            }
        }
    }

    #[test]
    fn stale_pin_cannot_stage_even_if_its_old_root_and_graph_authenticate(){
        let (mut device,key,_,pin)=fixture();
        let original=device.clone();
        let mut authority=Authority{pin,fail:0};
        {
            let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
            let graph=storage.verify_current(&key,10).unwrap();
            // The caller lost freshness: no write is allowed with the
            // still-authentic historical allocation bitmap.
            authority.pin=RootPin{generation:2,digest:[9;32],..pin};
            assert!(storage.stage(&mut authority,&graph,&key,
                context(Kind::Data,5,2,7,0),&[3;4096]).is_err());
        }
        assert_eq!(device.data(),original.data());
    }

    #[test]
    fn corrupted_records_wrong_geometry_and_legacy_are_rejected(){
        let (device,key,_,pin)=fixture();
        for offset in [2*BLOCK_SIZE,3*BLOCK_SIZE+block::RECORD_BYTES-BLOCK_SIZE-1,
            3*BLOCK_SIZE+block::RECORD_BYTES-BLOCK_SIZE] {
            let mut corrupt=device.clone();
            corrupt.data_mut()[offset]^=1;
            let mut storage=Storage::attach(&mut corrupt,pin).unwrap();
            assert!(storage.verify_current(&key,10).is_err());
        }
        let mut mixed=device.clone();
        mixed.data_mut()[BLOCK_SIZE..BLOCK_SIZE+8].copy_from_slice(b"SOSOFS12");
        assert!(Storage::attach(&mut mixed,pin).is_err());
        let mut resized=device.clone();
        resized.grow_to_blocks(20);
        assert!(Storage::attach(&mut resized,pin).is_err());
        let mut limited=device.clone();
        let mut storage=Storage::attach(&mut limited,pin).unwrap();
        assert!(storage.verify_current(&key,9).is_err());
        let mut occupied=device.clone();
        let mut authority=Authority{pin,fail:0};
        let mut storage=Storage::attach_current(&mut occupied,&mut authority).unwrap();
        let graph=storage.verify_current(&key,10).unwrap();
        assert!(storage.stage(&mut authority,&graph,&key,context(Kind::Data,4,2,7,0),&[0;4096]).is_err());
        drop(storage);
        assert_eq!(occupied.data(),device.data());
    }

    struct CutDevice { device:MemBlockDevice,fail_at:usize,writes:usize }
    impl BlockDevice for CutDevice {
        fn block_count(&self)->u64{self.device.block_count()}
        fn read_block(&mut self,b:u64,buf:&mut Block)->Result<(),BlockError>{self.device.read_block(b,buf)}
        fn write_block(&mut self,b:u64,buf:&Block)->Result<(),BlockError>{
            self.writes+=1;
            if self.writes==self.fail_at {
                let mut old=[0;BLOCK_SIZE];
                self.device.read_block(b,&mut old)?;
                old[..BLOCK_SIZE/2].copy_from_slice(&buf[..BLOCK_SIZE/2]);
                self.device.write_block(b,&old)?;
                return Err(BlockError::Io);
            }
            self.device.write_block(b,buf)
        }
        fn flush(&mut self)->Result<(),BlockError>{self.device.flush()}
    }

    #[test]
    fn partial_record_or_root_write_preserves_current_graph(){
        for fail_at in [1,2,7]{
            let (device,key,old,pin)=fixture();
            let mut cut=CutDevice{device,fail_at,writes:0};
            let mut authority=Authority{pin,fail:0};
            {
                let mut storage=Storage::attach(&mut cut,pin).unwrap();
                let graph=storage.verify_current(&key,10).unwrap();
                if fail_at<=2 {
                    assert!(storage.stage(&mut authority,&graph,&key,context(Kind::Data,5,2,7,0),&[43;4096]).is_err());
                    assert!(storage.verify_current(&key,10).is_err());
                }else{
                    let next=stage_next(&mut storage,&mut authority,&key,old,&graph,pin);
                    assert!(storage.publish(&mut authority,&key,&graph,pin,next,10).is_err());
                }
            }
            assert_eq!(authority.pin,pin);
            let mut recovered=Storage::attach(&mut cut,pin).unwrap();
            assert_eq!(recovered.verify_current(&key,10).unwrap().root(),old);
        }
    }

    #[test]
    fn authenticated_but_incorrect_bitmap_or_orphan_stage_cannot_publish(){
        for orphan in [false,true]{
            let (mut device,key,old,pin)=fixture();
            let mut authority=Authority{pin,fail:0};
            let mut storage=Storage::attach(&mut device,pin).unwrap();
            let graph=storage.verify_current(&key,10).unwrap();
            let next=if orphan {
                let next=stage_next(&mut storage,&mut authority,&key,old,&graph,pin);
                storage.stage(&mut authority,&graph,&key,context(Kind::Data,8,2,7,1),&[8;4096]).unwrap();
                next
            } else {
                let incorrect=encode_bitmap_leaf(0,old.geometry,&[0b00111111,0]).unwrap();
                let bitmap=storage.stage(&mut authority,&graph,&key,context(Kind::Bitmap,5,2,0,0),&incorrect).unwrap();
                RootCommitment{generation:2,previous:pin.digest,bitmap,..old}
            };
            assert!(storage.publish(&mut authority,&key,&graph,pin,next,10).is_err());
            assert_eq!(authority.pin,pin);
        }
    }
}
