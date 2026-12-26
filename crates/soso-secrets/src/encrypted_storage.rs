//! Experimental encrypted volume layout, deliberately incompatible with
//! v11/v12. Never mount or format this through the existing SosoFS driver.
//! One immutable encrypted record owns two exclusive 4 KiB device blocks.
//! No shared tag sectors or read-modify-write of committed neighbours.
extern crate alloc;
use alloc::collections::BTreeMap;
use super::{block::{self, journal::{Journal,RootAuthority,RootStorage}, BlockContext,
    DataKey, RecordRef, RootCommitment, RootPin, SelectedRoot},
    encrypted_graph::{self,Child,VerifiedGraph}, digest, Error};
use block_dev::{Block, BlockDevice, BLOCK_SIZE};

pub const MAGIC: &[u8;8] = b"SOSOFSE1";
pub const BLOCKS_PER_RECORD: u64 = 2;
const ROOT_END: usize = 8 + block::ROOT_BYTES;

/// Geometry is expressed in record-slot identifiers, not device LBAs:
/// 0/1 are the root slots, and slot >= 2 occupies two consecutive blocks.
/// All addresses are relative to an already isolated volume device.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Geometry {
    blocks: u64,
    slots: u64,
}

impl Geometry {
    pub fn new(blocks:u64)->Result<Self,Error> {
        if blocks < 6 || blocks%2!=0 {return Err(Error::InvalidContext);}
        let slots=2+(blocks-2)/BLOCKS_PER_RECORD;
        Ok(Self{blocks,slots})
    }
    pub fn physical_blocks(self)->u64 {self.blocks}
    pub fn slots(self)->u64 {self.slots}
    pub fn record_capacity(self)->u64 {self.slots-2}
    pub fn record_start(self,slot:u64)->Result<u64,Error> {
        if slot<2 || slot>=self.slots {return Err(Error::InvalidContext);}
        2u64.checked_add((slot-2).checked_mul(BLOCKS_PER_RECORD)
            .ok_or(Error::InvalidContext)?).ok_or(Error::InvalidContext)
    }
    pub fn physical_cost(self,records:u64)->Result<u64,Error> {
        if records>self.record_capacity() {return Err(Error::InvalidContext);}
        records.checked_mul(BLOCKS_PER_RECORD).ok_or(Error::InvalidContext)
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

fn root_bytes(bytes:&Block)->Result<[u8;block::ROOT_BYTES],Error> {
    if &bytes[..8]!=MAGIC || bytes[ROOT_END..].iter().any(|&v|v!=0) {
        return Err(Error::InvalidEnvelope);
    }
    Ok(bytes[8..ROOT_END].try_into().unwrap())
}

fn wrap_root(bytes:&[u8;block::ROOT_BYTES])->Block {
    let mut out=[0;BLOCK_SIZE];
    out[..8].copy_from_slice(MAGIC);
    out[8..ROOT_END].copy_from_slice(bytes);
    out
}

/// Storage adapter for a single transaction. Reattach against a newly
/// authenticated pin after publication; cannot overwrite either root again
/// with the same instance. Requires exclusive ownership of an isolated
/// volume; allocation, authenticated graph validation and authority CAS
/// are external. Does not select a root from the disk itself.
pub struct Storage<'a,D> {
    device:&'a mut D,
    geometry:Geometry,
    fenced:bool,
    active:RootCommitment,
    root_staged:bool,
    staged:BTreeMap<u64,Child>,
}

impl<'a,D:BlockDevice> Storage<'a,D> {
    /// Attach only an already provisioned encrypted volume. The selected
    /// root must match the independent pin and exact current geometry.
    /// No legacy fallback and no implicit formatting.
    pub fn attach(device:&'a mut D,pin:RootPin)->Result<Self,Error> {
        let geometry=Geometry::new(device.block_count())?;
        if pin.generation==0 {return Err(Error::InvalidContext);}
        let slot=(pin.generation-1)&1;
        let active=read_fresh(device,slot)?;
        let other=read_fresh(device,1-slot)?;
        // A mixed legacy/encrypted image is never writable.
        if other.starts_with(b"SOSOFS") && !other.starts_with(MAGIC) {
            return Err(Error::InvalidEnvelope);
        }
        let bytes=root_bytes(&active)?;
        let selected=SelectedRoot::recover(pin,&bytes)?;
        if selected.commitment().geometry!=geometry.slots() {
            return Err(Error::InvalidContext);
        }
        Ok(Self{device,geometry,fenced:false,active:selected.commitment(),root_staged:false,staged:BTreeMap::new()})
    }

    pub fn geometry(&self)->Geometry {self.geometry}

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
        let second=read_fresh(self.device,start+1)?;
        let remainder=block::RECORD_BYTES-BLOCK_SIZE;
        if second[remainder..].iter().any(|&v|v!=0) {
            return Err(Error::InvalidEnvelope);
        }
        let mut bytes=[0;block::RECORD_BYTES];
        bytes[..BLOCK_SIZE].copy_from_slice(&first);
        bytes[BLOCK_SIZE..].copy_from_slice(&second[..remainder]);
        Ok(bytes)
    }

    /// The caller must prove this slot is unreachable from the currently
    /// committed root and all retained snapshots, and exclusively reserve
    /// it before calling. This adapter does not prove that condition.
    /// Writes only complete encrypted records; partial errors fence it.
    fn stage_record(&mut self,slot:u64,bytes:&[u8;block::RECORD_BYTES])
        ->Result<(),Error>
    {
        let result=(|| {
            self.check()?;
            if self.root_staged {return Err(Error::Authentication);}
            let start=self.geometry.record_start(slot)?;
            // Reject record copies to another slot before any I/O. The
            // caller must also authenticate it with the expected key.
            if &bytes[..8]!=b"SOSOEB01"
                || u64::from_le_bytes(bytes[48..56].try_into().unwrap())!=slot
            {return Err(Error::InvalidEnvelope);}
            let first:&Block=bytes[..BLOCK_SIZE].try_into().unwrap();
            let mut second=[0;BLOCK_SIZE];
            second[..block::RECORD_BYTES-BLOCK_SIZE].copy_from_slice(&bytes[BLOCK_SIZE..]);
            self.device.write_block(start,first).map_err(|_|Error::Authentication)?;
            self.device.write_block(start+1,&second).map_err(|_|Error::Authentication)?;
            self.device.invalidate_block(start);
            self.device.invalidate_block(start+1);
            Ok(())
        })();
        if result.is_err(){self.fenced=true;}
        result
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

    /// Stage a new record in a verified free slot. Keep the current
    /// generation intact even when encryption or either write fails.
    /// No slot may be staged twice in a transaction.
    pub fn stage(&mut self,graph:&VerifiedGraph,key:&DataKey,context:BlockContext,
        plain:&[u8;block::PLAINTEXT_BYTES])->Result<RecordRef,Error>
    {
        let result=(|| {
            self.check()?;
            if self.root_staged || graph.root()!=self.active
                || graph.is_occupied(context.physical)
                || self.staged.contains_key(&context.physical)
                || context.device!=self.active.device || context.key_epoch!=self.active.key_epoch
                || self.active.generation.checked_add(1)!=Some(context.generation)
            {return Err(Error::Authentication);}
            self.geometry.record_start(context.physical)?;
            let bytes=block::seal_block(key,context,plain)?;
            let record=RecordRef{physical:context.physical,logical:context.logical,
                generation:context.generation,digest:digest(&bytes)};
            self.stage_record(context.physical,&bytes)?;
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
        let result=(|| {
            self.check()?;
            if previous.root()!=self.active || self.root_staged {
                return Err(Error::Authentication);
            }
            // Reverify current ownership at the publication boundary.
            let fresh=self.verify_current(key,max_slots)?;
            if fresh.references()!=previous.references(){return Err(Error::Authentication);}
            let mut io=JournalStorage(self);
            let mut journal=Journal::new(authority,&mut io,expected.device,expected.binding)?;
            journal.publish(expected,next,|io,root|{
                let storage=&mut *io.0;
                let candidate=encrypted_graph::verify(storage,key,*root,max_slots)?;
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
                Ok(())
            })
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    pub fn flush(&mut self)->Result<(),Error> {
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
    fn flush_records(&mut self)->Result<(),Error>{self.0.flush()}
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
    fn flush_roots(&mut self)->Result<(),Error>{self.flush()}
}
