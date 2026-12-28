//! Experimental two-slot metadata protocol; no physical block I/O.
//! SlotIo requires exclusive ownership and durable flush semantics. A failed
//! write/flush poisons the session: discard it and reopen after recovery.
//! The caller must not perform data writes using this metadata-only model.

use alloc::{collections::BTreeMap, vec, vec::Vec};
use crate::{Allocator, Extent, VolumeId, image::{self, ImageError}};

pub mod authenticated;

pub const MARKER_BYTES: usize = 32;
const MAGIC: &[u8; 8] = b"SOSPCK01";
pub type Marker = [u8; MARKER_BYTES];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommitError {
    Io,
    NoCommittedImage,
    Corrupt,
    Conflict,
    StaleGeneration,
    GenerationOverflow,
    RetainedExtent,
    Geometry,
    NotBlank,
    Poisoned,
    InvalidDataWrite,
    BatchLimit,
    Allocation(crate::Error),
    Image(ImageError),
}

impl From<ImageError> for CommitError {
    fn from(e: ImageError) -> Self { Self::Image(e) }
}

/// Exactly two independent bounded payload regions and independent markers.
/// Reads must return exact lengths or an error. A successful flush persists
/// all preceding writes; writes and unsuccessful flushes may tear.
/// This is a host model contract, not a production device implementation.
pub trait SlotIo {
    /// Independently provisioned maximum payload length; legacy adapters retain the default.
    fn payload_capacity(&self)->usize{image::MAX_IMAGE_BYTES}
    fn read_marker(&mut self, slot: usize) -> Result<Marker, CommitError>;
    fn write_marker(&mut self, slot: usize, marker: &Marker) -> Result<(), CommitError>;
    fn read_payload(&mut self, slot: usize, bytes: &mut [u8]) -> Result<(), CommitError>;
    fn write_payload(&mut self, slot: usize, bytes: &[u8]) -> Result<(), CommitError>;
    fn flush(&mut self) -> Result<(), CommitError>;
}

fn make_marker(slot: usize, generation: u64, payload: &[u8]) -> Marker {
    let mut m = [0; MARKER_BYTES];
    m[..8].copy_from_slice(MAGIC);
    m[8..16].copy_from_slice(&generation.to_le_bytes());
    m[16..20].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    // Bind the checksum of the image body, not the CRC residue of the
    // complete encoded image (body followed by its CRC).
    m[20..24].copy_from_slice(&payload[payload.len() - 4..]);
    m[24..28].copy_from_slice(&(slot as u32).to_le_bytes());
    let crc = image::crc32c(&m[..28]);
    m[28..].copy_from_slice(&crc.to_le_bytes());
    m
}

fn read_u32(b: &[u8]) -> u32 {
    u32::from_le_bytes(b.try_into().expect("fixed field"))
}

fn read_u64(b: &[u8]) -> u64 {
    u64::from_le_bytes(b.try_into().expect("fixed field"))
}

pub struct Recovered {
    pub generation: u64,
    pub slot: usize,
    pub allocator: Allocator,
}

fn read_slot<S: SlotIo>(
    io: &mut S, slot: usize, start: u64, blocks: u64,
) -> Result<Option<Recovered>, CommitError> {
    let m = io.read_marker(slot)?;
    // A blank or torn marker cannot publish a generation. A valid marker
    // with an invalid payload is different: fail closed rather than
    // silently masking a committed metadata corruption.
    if m == [0; MARKER_BYTES] || image::crc32c(&m[..28]) != read_u32(&m[28..]) {
        return Ok(None);
    }
    if &m[..8] != MAGIC || read_u32(&m[24..28]) != slot as u32 {
        return Err(CommitError::Corrupt);
    }
    let generation = read_u64(&m[8..16]);
    let len = read_u32(&m[16..20]) as usize;
    let capacity=io.payload_capacity();
    if generation == 0 || !(52..=capacity).contains(&len) {
        return Err(CommitError::Corrupt);
    }
    let mut payload=Vec::new();
    payload.try_reserve_exact(len).map_err(|_|CommitError::Image(ImageError::TooLarge))?;
    payload.resize(len,0);
    io.read_payload(slot,&mut payload)?;
    if payload[len - 4..] != m[20..24] {
        return Err(CommitError::Corrupt);
    }
    let (actual, allocator) = image::decode_with_capacity(&payload,start,blocks,capacity)?;
    if actual != generation {
        return Err(CommitError::Corrupt);
    }
    Ok(Some(Recovered { generation, slot, allocator }))
}

/// An overlapping new extent must be wholly contained in a single old
/// extent and preserve its owner and logical-to-physical translation.
/// Splitting is allowed, but merging across old extent boundaries is not.
fn validate_transition(old: &Allocator, new: &Allocator) -> Result<(), CommitError> {
    if old.start != new.start || old.total != new.total {
        return Err(CommitError::Geometry);
    }
    // The old allocator already partitions physical space into allocated
    // extents and disjoint free runs. A successor extent must either
    // preserve a fragment of one old mapping or fit wholly in one free
    // run. No temporary physical index or clone of old extents is needed.
    for (&id, v) in &new.volumes {
        for &e in v.extents.values() {
            if unchanged(old, id, e) {
                continue;
            }
            if old.free.range(..=e.physical).next_back().is_some_and(|(&start, &len)| {
                e.physical + e.blocks <= start + len
            }) {
                continue;
            }
            return Err(CommitError::RetainedExtent);
        }
    }
    Ok(())
}

/// Recover the latest committed metadata. When two slots are valid, they
/// must be adjacent generations and have compatible ownership. Read errors
/// are never interpreted as an absent slot.
pub fn recover<S: SlotIo>(
    io: &mut S, start: u64, blocks: u64,
) -> Result<Recovered, CommitError> {
    let a = read_slot(io, 0, start, blocks)?;
    let b = read_slot(io, 1, start, blocks)?;
    match (a, b) {
        (None, None) => Err(CommitError::NoCommittedImage),
        (Some(a), None) | (None, Some(a)) => Ok(a),
        (Some(a), Some(b)) => {
            if a.generation == b.generation {
                return Err(CommitError::Conflict);
            }
            let (old, new) = if a.generation < b.generation { (a, b) } else { (b, a) };
            if old.generation.checked_add(1) != Some(new.generation) {
                return Err(CommitError::Conflict);
            }
            validate_transition(&old.allocator, &new.allocator)?;
            Ok(new)
        }
    }
}

/// A prepared metadata transaction owns exclusive access to the slot I/O.
/// The inactive marker has been durably cleared. The active generation
/// remains untouched. Dropping this token does not publish the candidate.
/// This token is NOT authorization for actual data I/O.
pub struct Prepared<'a, S: SlotIo> {
    io: &'a mut S,
    slot: usize,
    generation: u64,
    payload: Vec<u8>,
}

impl<S: SlotIo> Prepared<'_, S> {
    pub fn publish(self) -> Result<u64, CommitError> {
        self.io.write_payload(self.slot, &self.payload)?;
        self.io.flush()?;
        let marker = make_marker(self.slot, self.generation, &self.payload);
        self.io.write_marker(self.slot, &marker)?;
        self.io.flush()?;
        Ok(self.generation)
    }
}

/// Initialize only a blank pair of markers with an empty data allocator.
/// Explicit formatting is required; recovery never formats automatically.
pub fn initialize<S: SlotIo>(io: &mut S, a: &Allocator) -> Result<u64, CommitError> {
    if a.free_blocks() != a.total_blocks() {
        return Err(CommitError::RetainedExtent);
    }
    if io.read_marker(0)? != [0; MARKER_BYTES] || io.read_marker(1)? != [0; MARKER_BYTES] {
        return Err(CommitError::NotBlank);
    }
    let payload=image::encode_with_capacity(a,1,io.payload_capacity())?;
    Prepared { io, slot: 0, generation: 1, payload }.publish()
}

/// Stage only metadata, based on the exact expected active generation.
/// Reject a candidate that repurposes any extent in that generation.
/// The older slot is retired before further staging; data referenced
/// only by that older slot may be considered for future allocation after
/// durable retirement, but reader/DMA lifetimes are not modeled here.
pub fn prepare<'a, S: SlotIo>(
    io: &'a mut S, start: u64, blocks: u64, expected: u64, candidate: &Allocator,
) -> Result<Prepared<'a, S>, CommitError> {
    let active = recover(io, start, blocks)?;
    if active.allocator.volumes.values().any(|v|v.registry.is_some() || v.encrypted.is_some()) ||
        candidate.volumes.values().any(|v|v.registry.is_some() || v.encrypted.is_some()){
        return Err(CommitError::RetainedExtent);
    }
    if active.generation != expected {
        return Err(CommitError::StaleGeneration);
    }
    validate_transition(&active.allocator, candidate)?;
    let generation = expected.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
    let payload=image::encode_with_capacity(candidate,generation,io.payload_capacity())?;
    let slot = 1 - active.slot;
    io.write_marker(slot, &[0; MARKER_BYTES])?;
    io.flush()?;
    Ok(Prepared { io, slot, generation, payload })
}

/// Data I/O for the host-only model. Physical addresses use the trusted
/// geometry of the allocator. Data and metadata regions must be disjoint;
/// SlotIo::flush must cover both. Calls are synchronous and exclusive.
pub const DATA_BLOCK_BYTES: usize = 4096;
pub type DataBlock = [u8; DATA_BLOCK_BYTES];

pub trait DataIo: SlotIo {
    fn read_data(&mut self, physical: u64, block: &mut DataBlock) -> Result<(), CommitError>;
    fn write_data(&mut self, physical: u64, block: &DataBlock) -> Result<(), CommitError>;
}

pub struct NewBlock<'a> {
    pub volume: VolumeId,
    pub logical: u64,
    pub data: &'a DataBlock,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Space {
    /// Free according to the active allocator (includes quarantine).
    pub logical_free: u64,
    pub quarantined: u64,
    /// Free without retiring another recoverable generation.
    pub immediately_free: u64,
    pub reserved_free: u64,
    /// Conservative headroom after protecting all outstanding guarantees.
    pub immediately_shared: u64,
}

fn unchanged(old: &Allocator, id: VolumeId, e: Extent) -> bool {
    old.volumes.get(&id)
        .and_then(|v| v.extents.range(..=e.logical).next_back())
        .is_some_and(|(_, p)| {
            e.logical + e.blocks <= p.logical + p.blocks
                && p.physical + (e.logical - p.logical) == e.physical
        })
}

/// Valid only for a pair already checked by validate_transition.
/// Count the retained fragments, not their original extent identities.
fn retired_blocks(old: &Allocator, new: &Allocator) -> u64 {
    let retained: u64 = new.volumes.iter().map(|(&id, v)| {
        v.extents.values().filter(|&&e| unchanged(old, id, e)).map(|e| e.blocks).sum::<u64>()
    }).sum();
    old.total_blocks() - old.free_blocks() - retained
}

fn is_new_block(old: &Allocator, new: &Allocator, id: VolumeId, logical: u64)
    -> Result<u64, CommitError>
{
    let physical = new.translate(id, logical).map_err(CommitError::Allocation)?
        .ok_or(CommitError::InvalidDataWrite)?;
    let v = new.volumes.get(&id).ok_or(CommitError::InvalidDataWrite)?;
    let (_, &e) = v.extents.range(..=logical).next_back().ok_or(CommitError::InvalidDataWrite)?;
    if unchanged(old, id, e) {
        return Err(CommitError::InvalidDataWrite);
    }
    Ok(physical)
}

/// Owns the sole device handle. No mutable allocator or raw device handle is
/// exposed; only complete candidate transactions and synchronous logical
/// reads are supported. Any uncertain I/O outcome permanently poisons this
/// session. Reopening requires a device reset/recovery that discards or
/// resolves volatile I/O; no real kernel/DMA integration is implied.
pub struct DataSession<D: DataIo> {
    io: D,
    active: Recovered,
    quarantined: u64,
    poisoned: bool,
}

impl<D: DataIo> DataSession<D> {
    pub fn open(mut io: D, start: u64, blocks: u64) -> Result<Self, CommitError> {
        let active = recover(&mut io, start, blocks)?;
        if active.allocator.volumes.values().any(|v|v.registry.is_some() || v.encrypted.is_some()){
            return Err(CommitError::RetainedExtent);
        }
        let quarantined = match read_slot(&mut io, 1 - active.slot, start, blocks)? {
            Some(old) => {
                if old.generation.checked_add(1) != Some(active.generation) {
                    return Err(CommitError::Conflict);
                }
                validate_transition(&old.allocator, &active.allocator)?;
                retired_blocks(&old.allocator, &active.allocator)
            }
            None => 0,
        };
        Ok(Self { io, active, quarantined, poisoned: false })
    }

    pub fn generation(&self) -> Result<u64, CommitError> {
        self.check()?;
        Ok(self.active.generation)
    }

    pub fn snapshot(&self) -> Result<crate::Snapshot, CommitError> {
        self.check()?;
        Ok(self.active.allocator.snapshot())
    }

    pub fn space(&self) -> Result<Space, CommitError> {
        self.check()?;
        let logical_free = self.active.allocator.free_blocks();
        let immediately_free = logical_free - self.quarantined;
        let reserved_free = self.active.allocator.reserved_free_blocks();
        Ok(Space {
            logical_free, quarantined: self.quarantined, immediately_free, reserved_free,
            immediately_shared: immediately_free.saturating_sub(reserved_free),
        })
    }

    fn check(&self) -> Result<(), CommitError> {
        if self.poisoned { Err(CommitError::Poisoned) } else { Ok(()) }
    }

    pub fn read(&mut self, id: VolumeId, logical: u64, buf: &mut DataBlock)
        -> Result<(), CommitError>
    {
        // Never return bytes from a previous read for a hole or failed read.
        buf.fill(0);
        self.check()?;
        let physical = self.active.allocator.translate(id, logical)
            .map_err(CommitError::Allocation)?;
        if let Some(physical) = physical {
            if let Err(e) = self.io.read_data(physical, buf) {
                buf.fill(0);
                self.poisoned = true;
                return Err(e);
            }
        }
        Ok(())
    }

    /// Disposable workspace, not a persistent volume. A trusted caller
    /// holds this exclusive session and the independent source device.
    /// No authoritative mapping is changed: allocation is sparse and
    /// uses only free blocks after honoring all persistent guarantees.
    /// The inactive generation is retired before the first physical
    /// write; after interruption the workspace is simply lost.
    pub fn workspace(&mut self,capacity:u64,guarantee:u64)
        ->Result<Workspace<'_,D>,CommitError>
    {
        self.check()?;
        let old=&self.active.allocator;
        let mut candidate=Allocator::restore(old.start,old.total,&old.snapshot())
            .map_err(CommitError::Allocation)?;
        let mut id=1u64;
        for &used in old.volumes.keys(){
            if used>id{break;}
            if used==id{id=id.checked_add(1).ok_or(CommitError::Allocation(crate::Error::NoSpace))?;}
        }
        candidate.create_volume(id,capacity).map_err(CommitError::Allocation)?;
        candidate.set_policy(id,crate::Policy{limit:capacity,guarantee})
            .map_err(CommitError::Allocation)?;
        Ok(Workspace{session:self,candidate,id,capacity,started:false,dirty:false})
    }

    /// Borrow a single volume as a synchronous experimental BlockDevice.
    /// No other volume can be accessed through this borrowed view.
    pub fn volume(&mut self, id: VolumeId) -> Result<VolumeDevice<'_, D>, CommitError> {
        self.check()?;
        let capacity = self.active.allocator.usage(id)
            .map_err(CommitError::Allocation)?.capacity;
        Ok(VolumeDevice { session: self, id, capacity })
    }

    /// Bounded buffered device. Writes are volatile until a successful
    /// flush, which publishes all dirty blocks in one pool generation.
    /// Dropping an unflushed batch aborts it; it never commits on Drop.
    pub fn buffered_volume(&mut self, id: VolumeId, limit: usize)
        -> Result<BufferedVolume<'_, D>, CommitError>
    {
        self.check()?;
        if limit == 0 || limit > MAX_BATCH_BLOCKS {
            return Err(CommitError::BatchLimit);
        }
        let capacity = self.active.allocator.usage(id)
            .map_err(CommitError::Allocation)?.capacity;
        Ok(BufferedVolume {
            session: self, id, capacity, limit, dirty: BTreeMap::new(), failed: false,
        })
    }

    /// Exclusive streaming device for one transaction at a time. Full blocks
    /// go directly to unreferenced physical storage; only extent metadata
    /// is retained in RAM. Flush publishes the candidate; abort never does.
    pub fn streaming_volume(&mut self, id: VolumeId)
        -> Result<StreamingVolume<'_, D>, CommitError>
    {
        self.check()?;
        let capacity = self.active.allocator.usage(id)
            .map_err(CommitError::Allocation)?.capacity;
        let old = &self.active.allocator;
        let candidate = Allocator::restore(old.start, old.total, &old.snapshot())
            .map_err(CommitError::Allocation)?;
        Ok(StreamingVolume {
            session: self, id, capacity, candidate: Some(candidate),
            started: false, failed: false,
        })
    }

    /// Publish one bounded set of distinct logical writes. Allocate holes
    /// first, then select ALL replacement destinations from the remaining
    /// free map before releasing any active mapping. This preserves the
    /// active generation and all outstanding physical guarantees.
    fn write_batch(&mut self, id: VolumeId, dirty: &BTreeMap<u64, alloc::boxed::Box<DataBlock>>)
        -> Result<u64, CommitError>
    {
        self.check()?;
        if dirty.is_empty() { return Ok(self.active.generation); }
        if dirty.len() > MAX_BATCH_BLOCKS { return Err(CommitError::BatchLimit); }
        let old = &self.active.allocator;
        let mut candidate = Allocator::restore(old.start, old.total, &old.snapshot())
            .map_err(CommitError::Allocation)?;
        let mut replacements = Vec::new();
        for &logical in dirty.keys() {
            if old.translate(id, logical).map_err(CommitError::Allocation)?.is_some() {
                replacements.push(logical);
            } else {
                candidate.allocate(id, logical, 1, 1).map_err(CommitError::Allocation)?;
            }
        }
        if replacements.len() as u64 > candidate.shared_free_blocks() {
            return Err(CommitError::Allocation(crate::Error::NoSpace));
        }
        let destinations: Vec<u64> = candidate.free.iter()
            .flat_map(|(&start, &len)| start..start + len)
            .take(replacements.len()).collect();
        if destinations.len() != replacements.len() {
            return Err(CommitError::Allocation(crate::Error::NoSpace));
        }
        for (logical, physical) in replacements.into_iter().zip(destinations) {
            candidate.release_range(id, logical, 1).map_err(CommitError::Allocation)?;
            candidate.restore_extent(id, Extent { logical, physical, blocks: 1 })
                .map_err(CommitError::Allocation)?;
        }
        let writes: Vec<NewBlock<'_>> = dirty.iter().map(|(&logical, data)| {
            NewBlock { volume: id, logical, data: data.as_ref() }
        }).collect();
        self.apply(self.active.generation, candidate, &writes)
    }

    /// Atomically replace one logical block by copy-on-write. Never write
    /// into a physical block reachable by the active generation. A mapped
    /// overwrite requires one shared spare block, even at the volume quota.
    /// The old block is not made available until a later retirement.
    pub fn write(&mut self, id: VolumeId, logical: u64, data: &DataBlock)
        -> Result<u64, CommitError>
    {
        self.check()?;
        let old = &self.active.allocator;
        let mapped = old.translate(id, logical).map_err(CommitError::Allocation)?;
        let mut candidate = Allocator::restore(old.start, old.total, &old.snapshot())
            .map_err(CommitError::Allocation)?;
        if mapped.is_some() {
            if old.shared_free_blocks() == 0 {
                return Err(CommitError::Allocation(crate::Error::NoSpace));
            }
            // Choose from the active free map BEFORE removing the mapping.
            let physical = *old.free.keys().next()
                .ok_or(CommitError::Allocation(crate::Error::NoSpace))?;
            candidate.release_range(id, logical, 1).map_err(CommitError::Allocation)?;
            candidate.restore_extent(id, Extent { logical, physical, blocks: 1 })
                .map_err(CommitError::Allocation)?;
        } else {
            candidate.allocate(id, logical, 1, 1).map_err(CommitError::Allocation)?;
        }
        self.apply(self.active.generation, candidate, &[NewBlock { volume: id, logical, data }])
    }

    /// Discard a range only after its owning filesystem has committed the
    /// removal and drained outstanding references. This host prototype has
    /// no filesystem/DMA lifetime integration. Holes cause no publication.
    pub fn discard(&mut self, id: VolumeId, logical: u64, blocks: u64)
        -> Result<u64, CommitError>
    {
        self.check()?;
        let old = &self.active.allocator;
        let mut candidate = Allocator::restore(old.start, old.total, &old.snapshot())
            .map_err(CommitError::Allocation)?;
        let count = candidate.release_range(id, logical, blocks)
            .map_err(CommitError::Allocation)?;
        if count == 0 {
            return Ok(0);
        }
        self.apply(self.active.generation, candidate, &[])?;
        Ok(count)
    }

    /// Commit metadata and initialize every new extent before publication.
    /// Optional writes apply only to newly mapped physical blocks; retained
    /// mappings are immutable. Dropped blocks are quarantined
    /// until the old marker is durably retired by a subsequent transaction.
    /// Candidate accounting can include space recoverable by that retirement.
    pub fn apply(&mut self, expected: u64, candidate: Allocator, writes: &[NewBlock<'_>])
        -> Result<u64, CommitError>
    {
        self.check()?;
        if self.active.allocator.volumes.values().any(|v|v.registry.is_some() || v.encrypted.is_some()) ||
            candidate.volumes.values().any(|v|v.registry.is_some() || v.encrypted.is_some()){
            return Err(CommitError::RetainedExtent);
        }
        self.apply_map(expected,candidate,writes)
    }

    // The authenticated child module alone can publish classified
    // allocations after checking protected ownership and incarnation.
    fn apply_map(&mut self, expected:u64,candidate:Allocator,writes:&[NewBlock<'_>])
        ->Result<u64,CommitError>{
        self.check()?;
        if expected != self.active.generation {
            return Err(CommitError::StaleGeneration);
        }
        let old = &self.active.allocator;
        validate_transition(old, &candidate)?;
        let next = expected.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
        let payload=image::encode_with_capacity(&candidate,next,self.io.payload_capacity())?;
        let mut write_map = BTreeMap::new();
        for w in writes {
            let physical = is_new_block(old, &candidate, w.volume, w.logical)?;
            if write_map.insert(physical, w.data).is_some() {
                return Err(CommitError::InvalidDataWrite);
            }
        }
        let quarantined = retired_blocks(old, &candidate);
        let slot = 1 - self.active.slot;

        // From here on any error leaves durability uncertain. No public
        // method can read, mutate or export the session state after failure.
        self.poisoned = true;
        self.io.write_marker(slot, &[0; MARKER_BYTES])?;
        self.io.flush()?;
        // The older generation is now durably retired, before any data
        // blocks referenced only by it can be overwritten.
        let zero = [0; DATA_BLOCK_BYTES];
        for (&id, v) in &candidate.volumes {
            for &e in v.extents.values() {
                if unchanged(old, id, e) { continue; }
                for p in e.physical..e.physical + e.blocks {
                    self.io.write_data(p, write_map.get(&p).copied().unwrap_or(&zero))?;
                }
            }
        }
        self.io.flush()?;
        Prepared { io: &mut self.io, slot, generation: next, payload }.publish()?;
        self.active = Recovered { generation: next, slot, allocator: candidate };
        self.quarantined = quarantined;
        self.poisoned = false;
        Ok(next)
    }
}

/// Ephemeral sparse BlockDevice backed by the pool's free physical
/// extents. Writes never publish mappings. A successful flush drains
/// device I/O; Drop without that flush poisons the parent session.
/// No promise of secure erase: workspace may contain plaintext and
/// must be used only in a trusted, exclusively owned offline pool.
pub struct Workspace<'a,D:DataIo>{
    session:&'a mut DataSession<D>,
    candidate:Allocator,
    id:VolumeId,
    capacity:u64,
    started:bool,
    dirty:bool,
}
impl<D:DataIo> Workspace<'_,D>{
    pub fn allocated_blocks(&self)->u64{
        self.candidate.used_blocks(self.id).expect("workspace volume")
    }
    fn start(&mut self)->Result<(),CommitError>{
        if self.started{return Ok(());}
        // An older committed map may still reference some logically
        // free blocks. Retire that marker durably before any scratch
        // write, without touching the currently selected generation.
        self.session.poisoned=true;
        self.session.io.write_marker(1-self.session.active.slot,&[0;MARKER_BYTES])?;
        self.session.io.flush()?;
        self.session.quarantined=0;
        self.session.poisoned=false;
        self.started=true;
        Ok(())
    }
    fn stage(&mut self,logical:u64,data:&DataBlock)->Result<(),CommitError>{
        self.session.check()?;
        let physical=match self.candidate.translate(self.id,logical).map_err(CommitError::Allocation)?{
            Some(p)=>p,
            None=>{
                let e=self.candidate.allocate(self.id,logical,1,1).map_err(CommitError::Allocation)?;
                // Merge consecutive newly allocated mappings. They are
                // private to this workspace and never present in old.
                let v=self.candidate.volumes.get_mut(&self.id).expect("workspace");
                if let Some((_,&prev))=v.extents.range(..logical).next_back(){
                    if prev.logical+prev.blocks==logical && prev.physical+prev.blocks==e.physical{
                        v.extents.remove(&logical);
                        v.extents.get_mut(&prev.logical).expect("previous").blocks+=1;
                    }
                }
                e.physical
            },
        };
        self.start()?;
        self.dirty=true;
        self.session.poisoned=true;
        self.session.io.write_data(physical,data)?;
        self.session.poisoned=false;
        Ok(())
    }
    fn drain(&mut self)->Result<(),CommitError>{
        self.session.check()?;
        if self.dirty{
            self.session.poisoned=true;
            self.session.io.flush()?;
            self.session.poisoned=false;
            self.dirty=false;
        }
        Ok(())
    }
    /// Explicitly drain pending writes, then release the whole temporary
    /// allocation. This publishes neither workspace nor allocator state.
    pub fn finish(mut self)->Result<(),CommitError>{self.drain()}
}
impl<D:DataIo> Drop for Workspace<'_,D>{
    fn drop(&mut self){
        if self.dirty{self.session.poisoned=true;}
    }
}
impl<D:DataIo> block_dev::BlockDevice for Workspace<'_,D>{
    fn block_count(&self)->u64{self.capacity}
    fn read_block(&mut self,logical:u64,out:&mut block_dev::Block)
        ->Result<(),block_dev::BlockError>{
        out.fill(0);
        self.session.check().map_err(block_error)?;
        let physical=self.candidate.translate(self.id,logical)
            .map_err(|e|block_error(CommitError::Allocation(e)))?;
        if let Some(p)=physical{
            if let Err(e)=self.session.io.read_data(p,out){
                out.fill(0);self.session.poisoned=true;return Err(block_error(e));
            }
        }
        Ok(())
    }
    fn write_block(&mut self,logical:u64,data:&block_dev::Block)
        ->Result<(),block_dev::BlockError>{self.stage(logical,data).map_err(block_error)}
    fn flush(&mut self)->Result<(),block_dev::BlockError>{self.drain().map_err(block_error)}
}

/// A deliberately unbatched, exclusive host-only volume view. Each write
/// is its own durable pool transaction. No filesystem-level atomicity or
/// shared mount handles are provided. The existing BlockError cannot
/// express quota/ENOSPC separately, so only range failures map distinctly.
pub struct VolumeDevice<'a, D: DataIo> {
    session: &'a mut DataSession<D>,
    id: VolumeId,
    capacity: u64,
}

fn block_error(e: CommitError) -> block_dev::BlockError {
    match e {
        CommitError::Allocation(crate::Error::InvalidRange) => block_dev::BlockError::OutOfRange,
        _ => block_dev::BlockError::Io,
    }
}

impl<D: DataIo> block_dev::BlockDevice for VolumeDevice<'_, D> {
    fn block_count(&self) -> u64 { self.capacity }

    fn read_block(&mut self, logical: u64, buf: &mut block_dev::Block)
        -> Result<(), block_dev::BlockError>
    {
        buf.fill(0);
        if logical >= self.capacity {
            return Err(block_dev::BlockError::OutOfRange);
        }
        self.session.read(self.id, logical, buf).map_err(block_error)
    }

    fn write_block(&mut self, logical: u64, buf: &block_dev::Block)
        -> Result<(), block_dev::BlockError>
    {
        if logical >= self.capacity {
            return Err(block_dev::BlockError::OutOfRange);
        }
        self.session.write(self.id, logical, buf).map(|_| ()).map_err(block_error)
    }

    fn flush(&mut self) -> Result<(), block_dev::BlockError> {
        // Every successful write already completed the full durable commit.
        self.session.check().map_err(block_error)
    }

    fn read_blocks(&mut self, start: u64, buf: &mut [u8])
        -> Result<(), block_dev::BlockError>
    {
        buf.fill(0);
        let size = block_dev::BLOCK_SIZE;
        if buf.len() % size != 0
            || start.checked_add((buf.len() / size) as u64).is_none_or(|end| end > self.capacity)
        {
            return Err(block_dev::BlockError::OutOfRange);
        }
        self.session.check().map_err(block_error)?;
        for (i, chunk) in buf.chunks_exact_mut(size).enumerate() {
            let block: &mut block_dev::Block = chunk.try_into()
                .map_err(|_| block_dev::BlockError::OutOfRange)?;
            if let Err(e) = self.read_block(start + i as u64, block) {
                buf.fill(0);
                return Err(e);
            }
        }
        Ok(())
    }
}

/// Prototype memory bound: at most 1 MiB of staged block payloads per
/// exclusive view, plus map overhead. Not suitable for large model import.
pub const MAX_BATCH_BLOCKS: usize = 256;

/// A flush-delimited BlockDevice view. Reads see staged writes; all dirty
/// blocks become durable together on flush. A rejected write or failed
/// flush fences this view so a caller cannot publish a successful prefix
/// by ignoring an error. A durable I/O error also poisons the session.
pub struct BufferedVolume<'a, D: DataIo> {
    session: &'a mut DataSession<D>,
    id: VolumeId,
    capacity: u64,
    limit: usize,
    dirty: BTreeMap<u64, alloc::boxed::Box<DataBlock>>,
    failed: bool,
}

impl<D: DataIo> BufferedVolume<'_, D> {
    pub fn pending_blocks(&self) -> usize { self.dirty.len() }

    fn healthy(&self) -> Result<(), block_dev::BlockError> {
        if self.failed { return Err(block_dev::BlockError::Io); }
        self.session.check().map_err(block_error)
    }
}

impl<D: DataIo> block_dev::BlockDevice for BufferedVolume<'_, D> {
    fn block_count(&self) -> u64 { self.capacity }

    fn read_block(&mut self, logical: u64, buf: &mut block_dev::Block)
        -> Result<(), block_dev::BlockError>
    {
        buf.fill(0);
        self.healthy()?;
        if logical >= self.capacity { return Err(block_dev::BlockError::OutOfRange); }
        if let Some(data) = self.dirty.get(&logical) {
            buf.copy_from_slice(data.as_ref());
            return Ok(());
        }
        self.session.read(self.id, logical, buf).map_err(block_error)
    }

    fn write_block(&mut self, logical: u64, buf: &block_dev::Block)
        -> Result<(), block_dev::BlockError>
    {
        self.healthy()?;
        if logical >= self.capacity {
            self.failed = true;
            return Err(block_dev::BlockError::OutOfRange);
        }
        if !self.dirty.contains_key(&logical) && self.dirty.len() >= self.limit {
            self.failed = true;
            return Err(block_dev::BlockError::Io);
        }
        self.dirty.insert(logical, alloc::boxed::Box::new(*buf));
        Ok(())
    }

    fn flush(&mut self) -> Result<(), block_dev::BlockError> {
        self.healthy()?;
        match self.session.write_batch(self.id, &self.dirty) {
            Ok(_) => { self.dirty.clear(); Ok(()) }
            Err(e) => { self.failed = true; Err(block_error(e)) }
        }
    }

    fn read_blocks(&mut self, start: u64, buf: &mut [u8])
        -> Result<(), block_dev::BlockError>
    {
        buf.fill(0);
        self.healthy()?;
        let size = block_dev::BLOCK_SIZE;
        if buf.len() % size != 0
            || start.checked_add((buf.len() / size) as u64).is_none_or(|end| end > self.capacity)
        {
            return Err(block_dev::BlockError::OutOfRange);
        }
        for (i, chunk) in buf.chunks_exact_mut(size).enumerate() {
            let block: &mut block_dev::Block = chunk.try_into()
                .map_err(|_| block_dev::BlockError::OutOfRange)?;
            if let Err(e) = self.read_block(start + i as u64, block) {
                buf.fill(0);
                return Err(e);
            }
        }
        Ok(())
    }
}

/// Experimental streaming transaction. No data payload is retained in RAM.
/// The active map is immutable until flush. Only newly staged extents can
/// be merged, and only if logical and physical ranges are both contiguous.
/// The provisioned metadata slot bounds the serialized map size.
pub struct StreamingVolume<'a, D: DataIo> {
    session: &'a mut DataSession<D>,
    id: VolumeId,
    capacity: u64,
    candidate: Option<Allocator>,
    started: bool,
    failed: bool,
}

impl<D: DataIo> StreamingVolume<'_, D> {
    fn healthy(&self) -> Result<(), CommitError> {
        self.session.check()?;
        if self.failed { return Err(CommitError::Poisoned); }
        Ok(())
    }

    fn ensure_candidate(&mut self) -> Result<(), CommitError> {
        if self.candidate.is_none() {
            let old = &self.session.active.allocator;
            self.candidate = Some(Allocator::restore(old.start, old.total, &old.snapshot())
                .map_err(CommitError::Allocation)?);
        }
        Ok(())
    }

    /// Find a destination that is free in BOTH maps. The candidate can
    /// contain released active blocks, which must never be overwritten.
    fn stage_mapping(&mut self, logical: u64) -> Result<u64, CommitError> {
        self.ensure_candidate()?;
        let old = &self.session.active.allocator;
        let candidate = self.candidate.as_mut().expect("candidate");
        let before = old.translate(self.id, logical).map_err(CommitError::Allocation)?;
        let current = candidate.translate(self.id, logical).map_err(CommitError::Allocation)?;
        if let Some(p) = current {
            if Some(p) != before { return Ok(p); } // already staged
        }
        let retired = retired_blocks(old, candidate);
        let safe_free = candidate.free_blocks().checked_sub(retired)
            .ok_or(CommitError::Corrupt)?;
        let reserved = candidate.reserved_free_blocks();
        let shared = safe_free.saturating_sub(reserved);
        let usage = candidate.usage(self.id).map_err(CommitError::Allocation)?;
        if safe_free == 0 { return Err(CommitError::Allocation(crate::Error::NoSpace)); }
        if before.is_some() {
            if shared == 0 { return Err(CommitError::Allocation(crate::Error::NoSpace)); }
        } else {
            if usage.used >= usage.policy.limit {
                return Err(CommitError::Allocation(crate::Error::QuotaExceeded));
            }
            let own = usage.policy.guarantee.saturating_sub(usage.used);
            if shared == 0 && own == 0 {
                return Err(CommitError::Allocation(crate::Error::ReservedSpace));
            }
            // Prior CoW staging must not leave less free space than the
            // outstanding guarantees. In particular do not spend another
            // volume's reserve even when this volume has an unmet guarantee.
            if safe_free < reserved {
                return Err(CommitError::Allocation(crate::Error::ReservedSpace));
            }
        }
        let physical = candidate.free.iter().find_map(|(&start, &len)| {
            let end = start + len;
            if let Some((&p, &n)) = old.free.range(..=start).next_back() {
                if p + n > start { return Some(start); }
            }
            old.free.range(start..end).next().map(|(&p, _)| p)
        }).ok_or(CommitError::Allocation(crate::Error::NoSpace))?;

        if before.is_some() {
            candidate.release_range(self.id, logical, 1).map_err(CommitError::Allocation)?;
        }
        candidate.restore_extent(self.id, Extent { logical, physical, blocks: 1 })
            .map_err(CommitError::Allocation)?;

        // Sequential streaming does not create one extent per block.
        // Never merge across an active mapping boundary.
        let v = candidate.volumes.get_mut(&self.id).expect("volume");
        if let Some((_, &prev)) = v.extents.range(..logical).next_back() {
            if prev.logical + prev.blocks == logical
                && prev.physical + prev.blocks == physical
                && !unchanged(old, self.id, prev)
            {
                v.extents.remove(&logical);
                v.extents.get_mut(&prev.logical).expect("previous extent").blocks += 1;
            }
        }
        // Reject metadata exhaustion before issuing this data write.
        image::encoded_len(candidate,self.session.io.payload_capacity())?;
        Ok(physical)
    }

    fn start_io(&mut self) -> Result<(), CommitError> {
        if !self.started {
            self.session.active.generation.checked_add(1)
                .ok_or(CommitError::GenerationOverflow)?;
            let slot = 1 - self.session.active.slot;
            self.session.poisoned = true;
            self.session.io.write_marker(slot, &[0; MARKER_BYTES])?;
            self.session.io.flush()?;
            self.session.quarantined = 0;
            self.session.poisoned = false;
            self.started = true;
        }
        Ok(())
    }

    fn stage_write(&mut self, logical: u64, data: &DataBlock) -> Result<(), CommitError> {
        self.healthy()?;
        let physical = self.stage_mapping(logical)?;
        self.start_io()?;
        self.session.poisoned = true;
        self.session.io.write_data(physical, data)?;
        self.session.poisoned = false;
        Ok(())
    }

    fn publish(&mut self) -> Result<(), CommitError> {
        self.healthy()?;
        if !self.started { return Ok(()); }
        let candidate = self.candidate.take().expect("staged candidate");
        validate_transition(&self.session.active.allocator, &candidate)?;
        let next = self.session.active.generation.checked_add(1)
            .ok_or(CommitError::GenerationOverflow)?;
        let payload=image::encode_with_capacity(&candidate,next,self.session.io.payload_capacity())?;
        let quarantined = retired_blocks(&self.session.active.allocator, &candidate);
        let slot = 1 - self.session.active.slot;
        self.session.poisoned = true;
        self.session.io.flush()?;
        Prepared { io: &mut self.session.io, slot, generation: next, payload }.publish()?;
        self.session.active = Recovered { generation: next, slot, allocator: candidate };
        self.session.quarantined = quarantined;
        self.session.poisoned = false;
        self.started = false;
        Ok(())
    }

    /// Drain successfully staged writes without exposing them. If a
    /// device error made their outcome uncertain, recovery is required.
    /// No implicit flush or commit takes place in Drop.
    pub fn abort(mut self) -> Result<(), CommitError> {
        self.session.check()?;
        if self.started {
            self.session.poisoned = true;
            self.session.io.flush()?;
            self.session.poisoned = false;
            self.started = false;
        }
        Ok(())
    }
}

impl<D: DataIo> Drop for StreamingVolume<'_, D> {
    fn drop(&mut self) {
        // Unflushed I/O may still be pending. Require a recovered device
        // before reusing those blocks unless explicit abort drained it.
        if self.started { self.session.poisoned = true; }
    }
}

impl<D: DataIo> block_dev::BlockDevice for StreamingVolume<'_, D> {
    fn block_count(&self) -> u64 { self.capacity }

    fn read_block(&mut self, logical: u64, buf: &mut block_dev::Block)
        -> Result<(), block_dev::BlockError>
    {
        buf.fill(0);
        self.healthy().map_err(block_error)?;
        let map = self.candidate.as_ref().unwrap_or(&self.session.active.allocator);
        let physical = map.translate(self.id, logical)
            .map_err(|e| block_error(CommitError::Allocation(e)))?;
        if let Some(p) = physical {
            if let Err(e) = self.session.io.read_data(p, buf) {
                buf.fill(0);
                self.session.poisoned = true;
                return Err(block_error(e));
            }
        }
        Ok(())
    }

    fn write_block(&mut self, logical: u64, buf: &block_dev::Block)
        -> Result<(), block_dev::BlockError>
    {
        match self.stage_write(logical, buf) {
            Ok(()) => Ok(()),
            Err(e) => { self.failed = true; Err(block_error(e)) }
        }
    }

    fn flush(&mut self) -> Result<(), block_dev::BlockError> {
        match self.publish() {
            Ok(()) => Ok(()),
            Err(e) => { self.failed = true; Err(block_error(e)) }
        }
    }

    fn read_blocks(&mut self, start: u64, buf: &mut [u8])
        -> Result<(), block_dev::BlockError>
    {
        buf.fill(0);
        self.healthy().map_err(block_error)?;
        let size = block_dev::BLOCK_SIZE;
        if buf.len() % size != 0
            || start.checked_add((buf.len() / size) as u64).is_none_or(|end| end > self.capacity)
        {
            return Err(block_dev::BlockError::OutOfRange);
        }
        for (i, chunk) in buf.chunks_exact_mut(size).enumerate() {
            let block: &mut block_dev::Block = chunk.try_into()
                .map_err(|_| block_dev::BlockError::OutOfRange)?;
            if let Err(e) = self.read_block(start + i as u64, block) {
                buf.fill(0);
                return Err(e);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn transition_checks_existing_free_runs_without_reindexing() {
        let mut old = Allocator::new(0, 32).unwrap();
        old.create_volume(1, 32).unwrap();
        old.create_volume(2, 32).unwrap();
        old.allocate(1, 0, 4, 1).unwrap();
        old.allocate(1, 4, 4, 1).unwrap();
        let mut next = Allocator::restore(0, 32, &old.snapshot()).unwrap();
        next.release_range(1, 1, 2).unwrap();
        next.allocate(2, 0, 3, 8).unwrap();
        assert_eq!(validate_transition(&old, &next), Ok(()));

        // Allocator accepts these maps in isolation, but neither may be
        // published while the predecessor is still selected.
        let mut reused = Allocator::new(0, 32).unwrap();
        reused.create_volume(2, 32).unwrap();
        reused.allocate(2, 0, 1, 1).unwrap();
        assert_eq!(validate_transition(&old, &reused), Err(CommitError::RetainedExtent));

        let mut merged = Allocator::new(0, 32).unwrap();
        merged.create_volume(1, 32).unwrap();
        merged.allocate(1, 0, 8, 1).unwrap();
        assert_eq!(validate_transition(&old, &merged), Err(CommitError::RetainedExtent));

        let mut shifted = Allocator::new(0, 32).unwrap();
        shifted.create_volume(1, 32).unwrap();
        shifted.allocate(1, 1, 4, 1).unwrap();
        assert_eq!(validate_transition(&old, &shifted), Err(CommitError::RetainedExtent));
    }

    use super::*;

    #[derive(Clone, Default)]
    struct Slot {
        marker: Marker,
        payload: Vec<u8>,
    }

    /// Simulates volatile writes, durable writes, torn write prefixes and
    /// either outcome of a failed flush. A crash drops the volatile state.
    #[derive(Clone, Default)]
    struct MemSlots {
        working: [Slot; 2],
        durable: [Slot; 2],
        working_data: BTreeMap<u64, DataBlock>,
        durable_data: BTreeMap<u64, DataBlock>,
        step: usize,
        cut: Option<usize>,
        persist_on_error: bool,
        read_error: bool,
    }

    impl MemSlots {
        fn cuts_here(&mut self) -> bool {
            self.step += 1;
            self.cut == Some(self.step)
        }
        fn crash(&mut self) {
            self.working = self.durable.clone();
            self.working_data = self.durable_data.clone();
            self.cut = None;
            self.step = 0;
            self.read_error = false;
        }
    }

    impl SlotIo for MemSlots {
        fn read_marker(&mut self, slot: usize) -> Result<Marker, CommitError> {
            if self.read_error { return Err(CommitError::Io); }
            Ok(self.working[slot].marker)
        }
        fn write_marker(&mut self, slot: usize, marker: &Marker) -> Result<(), CommitError> {
            if self.cuts_here() {
                if self.persist_on_error {
                    self.durable[slot].marker[..16].copy_from_slice(&marker[..16]);
                }
                return Err(CommitError::Io);
            }
            self.working[slot].marker = *marker;
            Ok(())
        }
        fn read_payload(&mut self, slot: usize, bytes: &mut [u8]) -> Result<(), CommitError> {
            let src = self.working[slot].payload.get(..bytes.len()).ok_or(CommitError::Io)?;
            bytes.copy_from_slice(src);
            Ok(())
        }
        fn write_payload(&mut self, slot: usize, bytes: &[u8]) -> Result<(), CommitError> {
            if self.cuts_here() {
                if self.persist_on_error {
                    let n = bytes.len() / 2;
                    self.durable[slot].payload.resize(bytes.len(), 0);
                    self.durable[slot].payload[..n].copy_from_slice(&bytes[..n]);
                }
                return Err(CommitError::Io);
            }
            self.working[slot].payload = bytes.to_vec();
            Ok(())
        }
        fn flush(&mut self) -> Result<(), CommitError> {
            if self.cuts_here() {
                if self.persist_on_error {
                    self.durable = self.working.clone();
                    self.durable_data = self.working_data.clone();
                }
                return Err(CommitError::Io);
            }
            self.durable = self.working.clone();
            self.durable_data = self.working_data.clone();
            Ok(())
        }
    }

    impl DataIo for MemSlots {
        fn read_data(&mut self, physical: u64, block: &mut DataBlock) -> Result<(), CommitError> {
            if self.read_error { return Err(CommitError::Io); }
            // Unwritten media contains a nonzero pattern.
            *block = self.working_data.get(&physical).copied().unwrap_or([0xa5; DATA_BLOCK_BYTES]);
            Ok(())
        }
        fn write_data(&mut self, physical: u64, block: &DataBlock) -> Result<(), CommitError> {
            if self.cuts_here() {
                if self.persist_on_error {
                    let old = self.durable_data.entry(physical).or_insert([0xa5; DATA_BLOCK_BYTES]);
                    old[..DATA_BLOCK_BYTES / 2].copy_from_slice(&block[..DATA_BLOCK_BYTES / 2]);
                }
                return Err(CommitError::Io);
            }
            self.working_data.insert(physical, *block);
            Ok(())
        }
    }

    fn candidate(s: &DataSession<MemSlots>) -> Allocator {
        Allocator::restore(8, 100, &s.snapshot().unwrap()).unwrap()
    }

    fn data_initial() -> DataSession<MemSlots> {
        let mut io = MemSlots::default();
        let mut a = Allocator::new(8, 100).unwrap();
        a.create_volume(1, 200).unwrap();
        a.create_volume(2, 200).unwrap();
        a.create_volume(3, 200).unwrap();
        initialize(&mut io, &a).unwrap();
        let mut s = DataSession::open(io, 8, 100).unwrap();
        let mut a = candidate(&s);
        a.allocate(1, 0, 2, 1).unwrap();
        a.allocate(3, 0, 1, 1).unwrap();
        let secret = [0x73; DATA_BLOCK_BYTES];
        let keep = [0x29; DATA_BLOCK_BYTES];
        s.apply(1, a, &[
            NewBlock { volume: 1, logical: 0, data: &secret },
            NewBlock { volume: 1, logical: 1, data: &secret },
            NewBlock { volume: 3, logical: 0, data: &keep },
        ]).unwrap();
        s
    }

    // Test-only authority. The mock hash detects deliberate corruption in
    // these protocol tests; it is NOT SHA-256 or usable in production.
    #[derive(Clone,Copy)]
    struct MapNv{pin:Option<authenticated::MapPin>,cut:u8}
    impl authenticated::MapAuthority for MapNv{
        fn current(&mut self)->Result<authenticated::MapPin,CommitError>{
            self.pin.ok_or(CommitError::Corrupt)
        }
        fn compare_exchange(&mut self,old:authenticated::MapPin,new:authenticated::MapPin)
            ->Result<(),CommitError>{
            if self.pin!=Some(old) || old.binding!=new.binding ||
                old.generation.checked_add(1)!=Some(new.generation) || old.slot==new.slot{
                return Err(CommitError::Conflict);
            }
            if self.cut==1{return Err(CommitError::Io);}
            self.pin=Some(new);
            if self.cut==2{return Err(CommitError::Io);}
            Ok(())
        }
        fn sha256(&self,bytes:&[u8])->[u8;32]{
            let mut out=[0u8;32];
            for (i,b) in bytes.iter().enumerate(){
                out[i%32]=out[i%32].wrapping_mul(31).wrapping_add(*b);
            }
            out
        }
    }

    const MAP_BINDING:[u8;32]=[0x38;32];
    fn authenticated_initial()->authenticated::AuthenticatedSession<MemSlots,MapNv>{
        let mut io=MemSlots::default();
        let mut a=Allocator::new(8,100).unwrap();
        a.create_volume(1,100).unwrap();
        a.create_volume(2,100).unwrap();
        let mut nv=MapNv{pin:None,cut:0};
        nv.pin=Some(authenticated::initial_pin(&nv,MAP_BINDING,&a,io.payload_capacity()).unwrap());
        initialize(&mut io,&a).unwrap();
        let mut s=authenticated::AuthenticatedSession::open(io,nv,MAP_BINDING,8,100).unwrap();
        a.allocate(1,0,1,1).unwrap();
        let old=s.pin().unwrap();
        s.apply(old,a,&[NewBlock{volume:1,logical:0,data:&[0x73;DATA_BLOCK_BYTES]}]).unwrap();
        s
    }
    fn authenticated_replacement(s:&authenticated::AuthenticatedSession<MemSlots,MapNv>)->Allocator{
        let mut a=Allocator::restore(8,100,&s.snapshot().unwrap()).unwrap();
        // Allocate first from a genuinely free run, and then discard
        // the prior mapping. The old physical block remains immutable.
        a.allocate(1,1,1,1).unwrap();
        a.release_range(1,0,1).unwrap();
        a
    }

    #[test]
    fn authenticated_encrypted_volume_is_sparse_and_not_registry_collectable(){
        use block_dev::BlockDevice;
        let mut s=authenticated_initial();
        let loc=s.create_encrypted([7;32],32,20,2).unwrap();
        assert_eq!(s.encrypted_allocation([7;32]).unwrap(),loc);
        assert!(s.create_encrypted([7;32],32,20,2).is_err());
        let registry=s.stage_registry([7;32],&[6;DATA_BLOCK_BYTES]).unwrap();
        let mut out=[0xff;DATA_BLOCK_BYTES];
        assert_eq!(s.read(loc.volume,0,&mut out),Err(CommitError::InvalidDataWrite));
        let mut bad=loc;bad.birth+=1;
        assert!(s.borrow_encrypted(bad).is_err());
        {
            let mut view=s.borrow_encrypted(loc).unwrap();
            assert_eq!(view.block_count(),32);
            view.read_block(0,&mut out).unwrap();assert_eq!(out,[0;DATA_BLOCK_BYTES]);
            view.write_block(0,&[0x43;DATA_BLOCK_BYTES]).unwrap();
            view.write_block(0,&[0x51;DATA_BLOCK_BYTES]).unwrap();
            view.write_block(31,&[0x93;DATA_BLOCK_BYTES]).unwrap();
            view.flush().unwrap();
        }
        let snapshot=s.snapshot().unwrap();
        let volume=snapshot.volumes.iter().find(|v|v.id==loc.volume).unwrap();
        assert_eq!(volume.extents.iter().map(|e|e.blocks).sum::<u64>(),2);
        let pin=s.pin().unwrap();
        let mut a=Allocator::restore(8,100,&snapshot).unwrap();
        a.release_range(loc.volume,0,1).unwrap();
        assert_eq!(s.apply(pin,a,&[]),Err(CommitError::RetainedExtent));
        assert_eq!(s.reclaim_registries([7;32],None).unwrap(),1);
        assert!(s.read_registry(registry,DATA_BLOCK_BYTES).is_err());
        let (mut io,nv)=s.into_parts();io.crash();
        let mut s=authenticated::AuthenticatedSession::open(io,nv,MAP_BINDING,8,100).unwrap();
        assert_eq!(s.encrypted_allocation([7;32]).unwrap(),loc);
        let mut view=s.borrow_encrypted(loc).unwrap();
        view.read_block(0,&mut out).unwrap();assert_eq!(out,[0x51;DATA_BLOCK_BYTES]);
        view.read_block(31,&mut out).unwrap();assert_eq!(out,[0x93;DATA_BLOCK_BYTES]);
    }


    #[test]
    fn authenticated_encrypted_batch_is_one_generation_and_preserves_old_map_on_cut(){
        use block_dev::BlockDevice;
        for cut in [0,1,2]{
            let mut s=authenticated_initial();
            let loc=s.create_encrypted([7;32],32,20,2).unwrap();
            let before=s.pin().unwrap();
            {let mut d=s.borrow_encrypted(loc).unwrap();
                d.write_block_batch(&[(0,&[0x41;DATA_BLOCK_BYTES]),(1,&[0x42;DATA_BLOCK_BYTES])]).unwrap();}
            let old=s.pin().unwrap();
            assert_eq!(old.generation,before.generation+1);
            let (io,mut nv)=s.into_parts();nv.cut=cut;
            let mut s=authenticated::AuthenticatedSession::open(io,nv,MAP_BINDING,8,100).unwrap();
            {
                let mut d=s.borrow_encrypted(loc).unwrap();
                assert_eq!(d.write_block_batch(&[(0,&[0x51;DATA_BLOCK_BYTES]),
                    (1,&[0x52;DATA_BLOCK_BYTES]),(2,&[0x53;DATA_BLOCK_BYTES])]).is_ok(),cut==0);
                if cut!=0{assert!(d.flush().is_err());}
            }
            let (mut io,mut nv)=s.into_parts();io.crash();nv.cut=0;
            let mut s=authenticated::AuthenticatedSession::open(io,nv,MAP_BINDING,8,100).unwrap();
            assert_eq!(s.pin().unwrap().generation,old.generation+u64::from(cut!=1));
            let mut d=s.borrow_encrypted(loc).unwrap();
            for (n,old,new) in [(0,0x41,0x51),(1,0x42,0x52),(2,0,0x53)]{
                let mut out=[0;DATA_BLOCK_BYTES];d.read_block(n,&mut out).unwrap();
                assert_eq!(out,[if cut==1{old}else{new};DATA_BLOCK_BYTES]);
            }
        }
        let mut s=authenticated_initial();
        let loc=s.create_encrypted([7;32],32,20,2).unwrap();
        let before=s.pin().unwrap();
        {let mut d=s.borrow_encrypted(loc).unwrap();
            assert!(d.write_block_batch(&[(0,&[1;DATA_BLOCK_BYTES]),(0,&[2;DATA_BLOCK_BYTES])]).is_err());}
        assert_eq!(s.pin().unwrap(),before);
    }

    #[test]
    fn incremental_data_log_preserves_old_data_until_nv_commit(){
        use authenticated::delta::log::{self,data::DataLog};
        use block_dev::MemBlockDevice;
        for cut in [0,1,2]{
            let cap=image::MAX_IMAGE_BYTES;
            let mut a=Allocator::new(8,100).unwrap();
            a.create_volume(1,100).unwrap();
            let mut nv=MapNv{pin:None,cut:0};
            let pin=authenticated::initial_pin(&nv,MAP_BINDING,&a,cap).unwrap();
            nv.pin=Some(pin);
            let mut metadata=MemBlockDevice::new(16);
            log::seed(&mut metadata,&mut nv,&a,cap).unwrap();
            let mut data=MemBlockDevice::new(100);
            data.data_mut().fill(0xa5);
            let mut s=DataLog::open(metadata,data,nv,MAP_BINDING,8,100,cap).unwrap();
            a.allocate(1,0,1,1).unwrap();
            a.allocate(1,2,1,1).unwrap();
            let old=s.publish(pin,a,&[NewBlock{volume:1,logical:0,data:&[0x41;DATA_BLOCK_BYTES]}]).unwrap();
            let mut out=[0xff;DATA_BLOCK_BYTES];
            s.read(1,2,&mut out).unwrap();assert_eq!(out,[0;DATA_BLOCK_BYTES]);
            let (metadata,data,mut nv)=s.into_parts();nv.cut=cut;
            let mut s=DataLog::open(metadata,data,nv,MAP_BINDING,8,100,cap).unwrap();
            let mut next=Allocator::restore(8,100,&s.snapshot().unwrap()).unwrap();
            next.allocate(1,1,1,1).unwrap();
            next.release_range(1,0,1).unwrap();
            assert_eq!(s.publish(old,next,&[NewBlock{volume:1,logical:1,data:&[0x42;DATA_BLOCK_BYTES]}]).is_ok(),cut==0);
            if cut!=0{
                assert_eq!(s.pin(),Err(CommitError::Poisoned));
                assert_eq!(s.read(1,0,&mut out),Err(CommitError::Poisoned));
                assert_eq!(out,[0;DATA_BLOCK_BYTES]);
            }
            let (metadata,data,mut nv)=s.into_parts();nv.cut=0;
            // Physical source remains untouched, even after commit; its
            // reclamation is allowed only by a later selected map.
            assert_eq!(&data.data()[..DATA_BLOCK_BYTES],&[0x41;DATA_BLOCK_BYTES]);
            let mut s=DataLog::open(metadata,data,nv,MAP_BINDING,8,100,cap).unwrap();
            assert_eq!(s.pin().unwrap().generation,if cut==1{2}else{3});
            s.read(1,0,&mut out).unwrap();assert_eq!(out,if cut==1{[0x41;DATA_BLOCK_BYTES]}else{[0;DATA_BLOCK_BYTES]});
            s.read(1,1,&mut out).unwrap();assert_eq!(out,if cut==1{[0;DATA_BLOCK_BYTES]}else{[0x42;DATA_BLOCK_BYTES]});
            if cut==1{
                let mut a=Allocator::restore(8,100,&s.snapshot().unwrap()).unwrap();
                a.allocate(1,1,1,1).unwrap();a.release_range(1,0,1).unwrap();
                s.publish(old,a,&[NewBlock{volume:1,logical:1,data:&[0x43;DATA_BLOCK_BYTES]}]).unwrap();
                s.read(1,1,&mut out).unwrap();assert_eq!(out,[0x43;DATA_BLOCK_BYTES]);
            }
        }
    }

    #[test]
    fn rotating_incremental_banks_recover_selector_and_reuse_inactive_region(){
        use authenticated::delta::log::{self,data::rotation::{BankAuthority,BankPin,Rotating}};
        use block_dev::{BlockDevice,MemBlockDevice};
        #[derive(Clone,Copy)]
        struct Selector{pin:BankPin,cut:u8}
        impl BankAuthority for Selector{
            fn current(&mut self)->Result<BankPin,CommitError>{Ok(self.pin)}
            fn compare_exchange(&mut self,old:BankPin,next:BankPin)->Result<(),CommitError>{
                if old!=self.pin || old.revision.checked_add(1)!=Some(next.revision){return Err(CommitError::Conflict);}
                if self.cut==1{return Err(CommitError::Io);}
                self.pin=next;
                if self.cut==2{return Err(CommitError::Io);}Ok(())
            }
        }
        let binding=[0x71;32];
        let cap=image::MAX_IMAGE_BYTES;
        for cut in [0,1,2]{
            let mut a=Allocator::new(8,100).unwrap();
            a.create_volume(1,100).unwrap();
            let mut nv=MapNv{pin:None,cut:0};
            let pin=authenticated::initial_pin(&nv,MAP_BINDING,&a,cap).unwrap();
            nv.pin=Some(pin);
            let mut banks=[MemBlockDevice::new(4),MemBlockDevice::new(4)];
            log::seed(&mut banks[0],&mut nv,&a,cap).unwrap();
            let selector=Selector{pin:BankPin{binding,revision:1,bank:0,base:pin},cut:0};
            let mut s=Rotating::open(banks,MemBlockDevice::new(100),nv,selector,binding,MAP_BINDING,8,100,cap).unwrap();
            a.allocate(1,0,1,1).unwrap();
            let first=s.publish(pin,a,&[NewBlock{volume:1,logical:0,data:&[0x41;DATA_BLOCK_BYTES]}]).unwrap();
            let (banks,data,nv,mut selector)=s.into_parts();selector.cut=cut;
            let source=banks[0].data().to_vec();
            let mut s=Rotating::open(banks,data,nv,selector,binding,MAP_BINDING,8,100,cap).unwrap();
            let mut a=Allocator::restore(8,100,&s.snapshot().unwrap()).unwrap();
            a.allocate(1,1,1,1).unwrap();
            let plan=s.plan_growth(first,&a).unwrap();
            assert_eq!(plan.expected,first);
            assert_eq!(plan.next.generation,first.generation+1);
            assert_eq!(plan.required_bank_blocks(),4);
            assert_eq!(plan.active_free_blocks,0);
            assert_eq!(plan.alternate_blocks,4);
            assert_eq!(plan.jointly_free_run,Some(10));
            assert_eq!(s.pin().unwrap(),first);
            let result=s.publish(first,a,&[NewBlock{volume:1,logical:1,data:&[0x42;DATA_BLOCK_BYTES]}]);
            assert_eq!(result.is_ok(),cut==0);
            if cut!=0{assert_eq!(s.pin(),Err(CommitError::Poisoned));}
            let (banks,data,nv,mut selector)=s.into_parts();selector.cut=0;
            assert_eq!(banks[0].data(),source.as_slice());
            let mut s=Rotating::open(banks,data,nv,selector,binding,MAP_BINDING,8,100,cap).unwrap();
            assert_eq!(s.bank().unwrap().bank,if cut==1{0}else{1});
            assert_eq!(s.pin().unwrap().generation,if cut==0{3}else{2});
            let mut out=[0;DATA_BLOCK_BYTES];s.read(1,0,&mut out).unwrap();assert_eq!(out,[0x41;DATA_BLOCK_BYTES]);
            if cut!=0{
                let mut a=Allocator::restore(8,100,&s.snapshot().unwrap()).unwrap();
                a.allocate(1,1,1,1).unwrap();
                s.publish(first,a,&[NewBlock{volume:1,logical:1,data:&[0x42;DATA_BLOCK_BYTES]}]).unwrap();
            }
            s.read(1,1,&mut out).unwrap();assert_eq!(out,[0x42;DATA_BLOCK_BYTES]);
            // Repeated rotations must preserve classified identities and
            // reject reading an encrypted allocation via the ordinary API.
            let r=s.stage_registry([9;32],b"record").unwrap();
            assert_eq!(s.read_registry(r,6).unwrap(),b"record");
            let e=s.create_encrypted([8;32],16,8,0).unwrap();
            let before_batch=s.pin().unwrap();
            {let mut d=s.borrow_encrypted(e).unwrap();
                d.write_block_batch(&[(0,&[0x55;DATA_BLOCK_BYTES]),(1,&[0x56;DATA_BLOCK_BYTES])]).unwrap();}
            assert_eq!(s.pin().unwrap().generation,before_batch.generation+1);
            assert!(s.read(e.volume,0,&mut out).is_err());
            assert_eq!(s.read_registry(r,6).unwrap(),b"record");
            assert_eq!(s.reclaim_registries([9;32],None).unwrap(),1);
            let (banks,data,nv,selector)=s.into_parts();
            let mut s=Rotating::open(banks,data,nv,selector,binding,MAP_BINDING,8,100,cap).unwrap();
            let mut d=s.borrow_encrypted(e).unwrap();d.read_block(0,&mut out).unwrap();
            assert_eq!(out,[0x55;DATA_BLOCK_BYTES]);
            d.read_block(1,&mut out).unwrap();assert_eq!(out,[0x56;DATA_BLOCK_BYTES]);
        }
    }

    #[test]
    fn incremental_data_log_shadow_compaction_keeps_exact_nv_and_data(){
        use authenticated::delta::log::{self,data::DataLog};
        use block_dev::MemBlockDevice;
        let cap=image::MAX_IMAGE_BYTES;
        let mut a=Allocator::new(8,100).unwrap();
        a.create_volume(1,100).unwrap();
        let mut nv=MapNv{pin:None,cut:0};
        let pin=authenticated::initial_pin(&nv,MAP_BINDING,&a,cap).unwrap();
        nv.pin=Some(pin);
        let mut metadata=MemBlockDevice::new(8);
        log::seed(&mut metadata,&mut nv,&a,cap).unwrap();
        let data=MemBlockDevice::new(100);
        let mut s=DataLog::open(metadata,data,nv,MAP_BINDING,8,100,cap).unwrap();
        let mut pin=pin;
        for i in 0..3{
            let mut a=Allocator::restore(8,100,&s.snapshot().unwrap()).unwrap();
            a.allocate(1,i,1,1).unwrap();
            pin=s.publish(pin,a,&[NewBlock{volume:1,logical:i,data:&[i as u8+1;DATA_BLOCK_BYTES]}]).unwrap();
        }
        assert_eq!(s.used_log_blocks().unwrap(),8);
        let (metadata,data,nv)=s.into_parts();
        let old_bytes=metadata.data().to_vec();
        let s=DataLog::open(metadata,data,nv,MAP_BINDING,8,100,cap).unwrap();
        let (mut s,old)=s.compact_into(MemBlockDevice::new(8)).unwrap();
        assert_eq!(old.data(),old_bytes.as_slice());
        assert_eq!(s.pin().unwrap(),pin);
        assert_eq!(s.used_log_blocks().unwrap(),2);
        let mut out=[0;DATA_BLOCK_BYTES];
        for i in 0..3{
            s.read(1,i,&mut out).unwrap();assert_eq!(out,[i as u8+1;DATA_BLOCK_BYTES]);
        }
        let mut a=Allocator::restore(8,100,&s.snapshot().unwrap()).unwrap();
        a.allocate(1,3,1,1).unwrap();
        let next=s.publish(pin,a,&[NewBlock{volume:1,logical:3,data:&[4;DATA_BLOCK_BYTES]}]).unwrap();
        let (metadata,data,nv)=s.into_parts();
        // An old bank is not a fallback for a newer independently
        // selected generation, even though its previous prefix is valid.
        assert!(log::Log::open(old,nv,MAP_BINDING,8,100,cap).is_err());
        let mut s=DataLog::open(metadata,data,nv,MAP_BINDING,8,100,cap).unwrap();
        assert_eq!(s.pin().unwrap(),next);
        s.read(1,3,&mut out).unwrap();assert_eq!(out,[4;DATA_BLOCK_BYTES]);
    }

    #[test]
    fn incremental_data_log_rejects_full_log_before_writing_data(){
        use authenticated::delta::log::{self,data::DataLog};
        use block_dev::MemBlockDevice;
        let cap=image::MAX_IMAGE_BYTES;
        let mut a=Allocator::new(8,100).unwrap();
        a.create_volume(1,100).unwrap();
        let mut nv=MapNv{pin:None,cut:0};
        let pin=authenticated::initial_pin(&nv,MAP_BINDING,&a,cap).unwrap();
        nv.pin=Some(pin);
        let mut metadata=MemBlockDevice::new(2);
        log::seed(&mut metadata,&mut nv,&a,cap).unwrap();
        let mut data=MemBlockDevice::new(100);data.data_mut().fill(0xa5);
        let mut s=DataLog::open(metadata,data,nv,MAP_BINDING,8,100,cap).unwrap();
        a.allocate(1,0,1,1).unwrap();
        assert!(s.publish(pin,a,&[NewBlock{volume:1,logical:0,data:&[0x42;DATA_BLOCK_BYTES]}]).is_err());
        assert_eq!(s.pin().unwrap(),pin);
        let (_,data,_)=s.into_parts();
        assert!(data.data().iter().all(|b|*b==0xa5));
    }

    #[test]
    fn incremental_map_log_reopens_authoritative_prefix_and_reuses_abandoned_tail(){
        use authenticated::delta::log::{self,Log};
        use block_dev::MemBlockDevice;
        for cut in [0,1,2]{
            let cap=image::MAX_IMAGE_BYTES;
            let mut a=Allocator::new(8,1000).unwrap();
            for id in 1..=128{a.create_volume(id,100).unwrap();}
            let mut nv=MapNv{pin:None,cut:0};
            let pin=authenticated::initial_pin(&nv,MAP_BINDING,&a,cap).unwrap();
            nv.pin=Some(pin);
            let mut disk=MemBlockDevice::new(32);
            log::seed(&mut disk,&mut nv,&a,cap).unwrap();
            assert!(log::seed(&mut disk,&mut nv,&a,cap).is_err());
            let mut session=Log::open(disk,nv,MAP_BINDING,8,1000,cap).unwrap();
            let base_blocks=session.used_blocks().unwrap();
            let mut candidate=Allocator::restore(8,1000,&session.snapshot().unwrap()).unwrap();
            candidate.allocate(1,0,1,1).unwrap();
            assert_eq!(session.publish(pin,candidate),Err(CommitError::RetainedExtent));
            a.set_policy(128,crate::Policy{limit:50,guarantee:10}).unwrap();
            let next=session.publish(pin,a).unwrap();
            assert_eq!(session.used_blocks().unwrap(),base_blocks+2);
            let (disk,mut nv)=session.into_parts();nv.cut=cut;
            let mut session=Log::open(disk,nv,MAP_BINDING,8,1000,cap).unwrap();
            let mut a=Allocator::restore(8,1000,&session.snapshot().unwrap()).unwrap();
            a.create_volume(129,100).unwrap();
            assert_eq!(session.publish(next,a).is_ok(),cut==0);
            if cut!=0{assert_eq!(session.pin(),Err(CommitError::Poisoned));}
            let (disk,mut nv)=session.into_parts();nv.cut=0;
            let mut session=Log::open(disk,nv,MAP_BINDING,8,1000,cap).unwrap();
            assert_eq!(session.pin().unwrap().generation,if cut==1{2}else{3});
            assert_eq!(session.snapshot().unwrap().volumes.len(),if cut==1{128}else{129});
            if cut==1{
                let mut a=Allocator::restore(8,1000,&session.snapshot().unwrap()).unwrap();
                a.create_volume(130,100).unwrap();
                session.publish(next,a).unwrap();
                let (disk,nv)=session.into_parts();
                let session=Log::open(disk,nv,MAP_BINDING,8,1000,cap).unwrap();
                assert_eq!(session.used_blocks().unwrap(),base_blocks+4);
                assert_eq!(session.snapshot().unwrap().volumes.last().unwrap().id,130);
            }
        }
    }

    #[test]
    fn authenticated_delta_replays_only_changed_volumes_and_rejects_wrong_pins(){
        let mut base=Allocator::new(8,1000).unwrap();
        for id in 1..=128{base.create_volume(id,100).unwrap();}
        base.allocate(1,0,2,1).unwrap();
        let nv=MapNv{pin:None,cut:0};
        // Initial pin helper only permits empty maps. Construct the
        // equivalent committed map pin with the test-only hash oracle.
        use authenticated::MapAuthority;
        let old=authenticated::MapPin{binding:MAP_BINDING,generation:2,slot:1,
            digest:nv.sha256(&image::encode(&base,2).unwrap())};
        let mut next=Allocator::restore(8,1000,&base.snapshot()).unwrap();
        next.allocate(128,0,1,1).unwrap();
        let cap=image::MAX_IMAGE_BYTES;
        let (pin,bytes)=authenticated::delta::encode(&nv,old,&base,&next,cap,cap).unwrap();
        assert!(bytes.len()<image::encode(&next,3).unwrap().len()/4);
        assert_eq!(authenticated::delta::replay(&nv,old,&base,pin,&bytes,cap,cap).unwrap().snapshot(),
            next.snapshot());
        assert!(authenticated::delta::replay(&nv,old,&base,old,&bytes,cap,cap).is_err());
        assert!(authenticated::delta::replay(&nv,old,&base,pin,&bytes,cap,bytes.len()-1).is_err());
        let mut corrupt=bytes.clone();let last=corrupt.len()-1;corrupt[last]^=1;
        assert!(authenticated::delta::replay(&nv,old,&base,pin,&corrupt,cap,cap).is_err());
        assert!(authenticated::delta::replay(&nv,old,&base,pin,&bytes[..bytes.len()-1],cap,cap).is_err());
    }

    #[test]
    fn authenticated_registry_allocations_are_immutable_and_incarnation_checked(){
        let mut s=authenticated_initial();
        let loc=s.stage_registry([9;32],&[7;DATA_BLOCK_BYTES+1]).unwrap();
        assert_eq!(loc.blocks,2);
        let mut out=[0;DATA_BLOCK_BYTES];
        assert_eq!(s.read(loc.volume,0,&mut out),Err(CommitError::InvalidDataWrite));
        let pin=s.pin().unwrap();
        let mut a=Allocator::restore(8,100,&s.snapshot().unwrap()).unwrap();
        a.release_range(loc.volume,0,1).unwrap();
        assert_eq!(s.apply(pin,a,&[]),Err(CommitError::RetainedExtent));
        let a=Allocator::restore(8,100,&s.snapshot().unwrap()).unwrap();
        assert_eq!(s.apply(pin,a,&[NewBlock{volume:loc.volume,logical:0,data:&out}]),
            Err(CommitError::InvalidDataWrite));
        assert!(s.reclaim_registries([8;32],Some(loc)).is_err());
        assert_eq!(s.reclaim_registries([8;32],None).unwrap(),0);
        let next=s.stage_registry([9;32],&[8;DATA_BLOCK_BYTES]).unwrap();
        assert_eq!(s.reclaim_registries([9;32],Some(next)).unwrap(),2);
        let reused=s.stage_registry([9;32],&[9;DATA_BLOCK_BYTES+1]).unwrap();
        assert_eq!(reused.volume,loc.volume);
        assert_ne!(reused.birth,loc.birth);
        assert!(s.read_registry(loc,DATA_BLOCK_BYTES+1).is_err());
        assert_eq!(s.read_registry(reused,DATA_BLOCK_BYTES+1).unwrap(),vec![9;DATA_BLOCK_BYTES+1]);
        let (io,_)=s.into_parts();
        assert!(matches!(DataSession::open(io,8,100),Err(CommitError::RetainedExtent)));
    }

    #[test]
    fn authenticated_pool_keeps_old_map_until_independent_cas(){
        for cut in [0,1,2]{
            let s=authenticated_initial();
            let old=s.pin().unwrap();
            let (io,mut nv)=s.into_parts();
            nv.cut=cut;
            let mut s=authenticated::AuthenticatedSession::open(io,nv,MAP_BINDING,8,100).unwrap();
            let candidate=authenticated_replacement(&s);
            let result=s.apply(old,candidate,&[NewBlock{volume:1,logical:1,data:&[0x49;DATA_BLOCK_BYTES]}]);
            assert_eq!(result.is_ok(),cut==0);
            if cut!=0{
                assert_eq!(s.pin(),Err(CommitError::Poisoned));
                assert_eq!(s.snapshot(),Err(CommitError::Poisoned));
                let mut out=[0xff;DATA_BLOCK_BYTES];
                assert_eq!(s.read(1,0,&mut out),Err(CommitError::Poisoned));
                assert_eq!(out,[0;DATA_BLOCK_BYTES]);
            }
            let (mut io,mut nv)=s.into_parts();
            io.crash();nv.cut=0;
            // The newer disk map is valid even when the NV CAS never
            // committed. Recovery must select the exact authenticated map.
            assert_eq!(recover(&mut io,8,100).unwrap().generation,old.generation+1);
            let mut s=authenticated::AuthenticatedSession::open(io,nv,MAP_BINDING,8,100).unwrap();
            assert_eq!(s.pin().unwrap().generation,old.generation+u64::from(cut!=1));
            let mut out=[0;DATA_BLOCK_BYTES];
            s.read(1,0,&mut out).unwrap();
            assert_eq!(out,if cut==1{[0x73;DATA_BLOCK_BYTES]}else{[0;DATA_BLOCK_BYTES]});
            s.read(1,1,&mut out).unwrap();
            assert_eq!(out,if cut==1{[0;DATA_BLOCK_BYTES]}else{[0x49;DATA_BLOCK_BYTES]});
            // Retry only from the recovered authoritative map; the old
            // abandoned successor slot is retired before reusing data.
            if cut==1{
                let candidate=authenticated_replacement(&s);
                s.apply(old,candidate,&[NewBlock{volume:1,logical:1,data:&[0x52;DATA_BLOCK_BYTES]}]).unwrap();
                s.read(1,1,&mut out).unwrap();
                assert_eq!(out,[0x52;DATA_BLOCK_BYTES]);
            }
        }
    }

    #[test]
    fn authenticated_pool_preserves_pinned_data_at_every_disk_cut(){
        for step in 1..=8{
            for persist in [false,true]{
                let s=authenticated_initial();
                let old=s.pin().unwrap();
                let (mut io,nv)=s.into_parts();
                io.step=0;io.cut=Some(step);io.persist_on_error=persist;
                let mut s=authenticated::AuthenticatedSession::open(io,nv,MAP_BINDING,8,100).unwrap();
                let a=authenticated_replacement(&s);
                assert!(s.apply(old,a,&[NewBlock{volume:1,logical:1,data:&[0x49;DATA_BLOCK_BYTES]}]).is_err(),
                    "step={step} persist={persist}");
                let (mut io,nv)=s.into_parts();
                io.crash();
                let mut s=authenticated::AuthenticatedSession::open(io,nv,MAP_BINDING,8,100).unwrap();
                assert_eq!(s.pin().unwrap(),old);
                let mut out=[0;DATA_BLOCK_BYTES];
                s.read(1,0,&mut out).unwrap();
                assert_eq!(out,[0x73;DATA_BLOCK_BYTES]);
                s.read(1,1,&mut out).unwrap();
                assert_eq!(out,[0;DATA_BLOCK_BYTES]);
            }
        }
    }

    #[test]
    fn authenticated_pool_rejects_replayed_or_forged_map_even_with_valid_crc(){
        let mut s=authenticated_initial();
        let old=s.pin().unwrap();
        let (io,nv)=s.into_parts();
        let old_disk=io.clone();
        s=authenticated::AuthenticatedSession::open(io,nv,MAP_BINDING,8,100).unwrap();
        let a=authenticated_replacement(&s);
        let pin=s.apply(old,a,&[NewBlock{volume:1,logical:1,data:&[0x49;DATA_BLOCK_BYTES]}]).unwrap();
        let (mut io,nv)=s.into_parts();
        assert!(authenticated::AuthenticatedSession::open(old_disk,nv,MAP_BINDING,8,100).is_err());
        assert!(authenticated::AuthenticatedSession::open(io.clone(),nv,[9;32],8,100).is_err());
        assert!(authenticated::AuthenticatedSession::open(io.clone(),nv,MAP_BINDING,9,99).is_err());
        let mut forged=Allocator::new(8,100).unwrap();
        forged.create_volume(2,100).unwrap();
        forged.allocate(2,0,1,1).unwrap();
        let payload=image::encode(&forged,pin.generation).unwrap();
        let slot=usize::from(pin.slot);
        io.working[slot].marker=make_marker(slot,pin.generation,&payload);
        io.working[slot].payload=payload;
        assert!(recover(&mut io,8,100).is_err() || read_slot(&mut io,slot,8,100).unwrap().is_some());
        assert!(authenticated::AuthenticatedSession::open(io,nv,MAP_BINDING,8,100).is_err());
        let mut record=pin.encode().unwrap();
        assert_eq!(authenticated::MapPin::decode(&record).unwrap(),pin);
        record[49]=1;
        assert!(authenticated::MapPin::decode(&record).is_err());
    }

    #[test]
    fn data_holes_zero_and_retained_blocks_are_not_writable() {
        let mut s = data_initial();
        let mut buf = [0xff; DATA_BLOCK_BYTES];
        s.read(1, 0, &mut buf).unwrap();
        assert_eq!(buf, [0x73; DATA_BLOCK_BYTES]);
        s.read(2, 0, &mut buf).unwrap();
        assert_eq!(buf, [0; DATA_BLOCK_BYTES]);
        let a = candidate(&s);
        assert_eq!(s.apply(2, a, &[NewBlock { volume: 1, logical: 0, data: &buf }]),
            Err(CommitError::InvalidDataWrite));
        assert_eq!(s.generation(), Ok(2));
        let mut a = candidate(&s);
        a.allocate(2, 0, 1, 1).unwrap();
        assert_eq!(s.apply(2, a, &[
            NewBlock { volume: 2, logical: 0, data: &buf },
            NewBlock { volume: 2, logical: 0, data: &buf },
        ]), Err(CommitError::InvalidDataWrite));
        assert_eq!(s.generation(), Ok(2));
    }

    #[test]
    fn quarantine_accounted_on_remount_and_reuse_is_zeroed() {
        let mut s = data_initial();
        let mut a = candidate(&s);
        let old = a.release(1, 0).unwrap();
        a.set_policy(1, crate::Policy { limit: 100, guarantee: 99 }).unwrap();
        s.apply(2, a, &[]).unwrap();
        let expected = Space { logical_free: 99, quarantined: 2, immediately_free: 97,
            reserved_free: 99, immediately_shared: 0 };
        assert_eq!(s.space(), Ok(expected));
        let mut io = s.io;
        io.crash();
        let mut s = DataSession::open(io, 8, 100).unwrap();
        assert_eq!(s.space(), Ok(expected));
        let mut a = candidate(&s);
        a.set_policy(1, crate::Policy { limit: 100, guarantee: 0 }).unwrap();
        assert_eq!(a.allocate(2, 0, 2, 1).unwrap().physical, old.physical);
        let fresh = [0x44; DATA_BLOCK_BYTES];
        s.apply(3, a, &[NewBlock { volume: 2, logical: 0, data: &fresh }]).unwrap();
        assert_eq!(s.space().unwrap().quarantined, 0);
        let mut buf = [0xff; DATA_BLOCK_BYTES];
        s.read(2, 0, &mut buf).unwrap();
        assert_eq!(buf, fresh);
        s.read(2, 1, &mut buf).unwrap();
        assert_eq!(buf, [0; DATA_BLOCK_BYTES]);
        s.read(1, 0, &mut buf).unwrap();
        assert_eq!(buf, [0; DATA_BLOCK_BYTES]);
        s.read(3, 0, &mut buf).unwrap();
        assert_eq!(buf, [0x29; DATA_BLOCK_BYTES]);
    }

    #[test]
    fn streaming_sequential_writes_exceed_buffer_limit_in_one_extent() {
        use block_dev::BlockDevice;
        let mut io = MemSlots::default();
        let mut a = Allocator::new(8, 400).unwrap();
        a.create_volume(1, 400).unwrap();
        a.create_volume(2, 400).unwrap();
        a.set_policy(2, crate::Policy { limit: 64, guarantee: 64 }).unwrap();
        initialize(&mut io, &a).unwrap();
        let mut s = DataSession::open(io, 8, 400).unwrap();
        let count = MAX_BATCH_BLOCKS as u64 + 32;
        {
            let mut dev = s.streaming_volume(1).unwrap();
            for logical in 0..count {
                dev.write_block(logical, &[(logical % 251) as u8; DATA_BLOCK_BYTES]).unwrap();
            }
            // Repeated write goes to the same unpublished destination.
            dev.write_block(100, &[0x77; DATA_BLOCK_BYTES]).unwrap();
            let mut buf = [0; DATA_BLOCK_BYTES];
            dev.read_block(100, &mut buf).unwrap();
            assert_eq!(buf, [0x77; DATA_BLOCK_BYTES]);
            dev.flush().unwrap();
            dev.flush().unwrap();
        }
        assert_eq!(s.generation(), Ok(2));
        let snapshot = s.snapshot().unwrap();
        assert_eq!(snapshot.volumes[0].extents.len(), 1);
        assert_eq!(snapshot.volumes[0].extents[0].blocks, count);
        assert_eq!(s.space().unwrap().reserved_free, 64);
        let mut io = s.io;
        io.crash();
        let mut s = DataSession::open(io, 8, 400).unwrap();
        let mut buf = [0; DATA_BLOCK_BYTES];
        for logical in 0..count {
            s.read(1, logical, &mut buf).unwrap();
            let value = if logical == 100 { 0x77 } else { (logical % 251) as u8 };
            assert_eq!(buf, [value; DATA_BLOCK_BYTES]);
        }
    }

    #[test]
    fn streaming_abort_and_drop_never_publish_staged_data() {
        use block_dev::{BlockDevice, BlockError};
        let mut s = data_initial();
        let before = s.snapshot().unwrap();
        {
            let mut dev = s.streaming_volume(1).unwrap();
            dev.write_block(0, &[0x41; DATA_BLOCK_BYTES]).unwrap();
            dev.write_block(2, &[0x42; DATA_BLOCK_BYTES]).unwrap();
            assert_eq!(dev.write_block(200, &[0; DATA_BLOCK_BYTES]), Err(BlockError::OutOfRange));
            assert!(dev.flush().is_err());
            dev.abort().unwrap();
        }
        assert_eq!(s.snapshot().unwrap(), before);
        assert_eq!(s.generation(), Ok(2));
        assert_eq!(s.space().unwrap().quarantined, 0);
        let mut buf = [0; DATA_BLOCK_BYTES];
        s.read(1, 0, &mut buf).unwrap();
        assert_eq!(buf, [0x73; DATA_BLOCK_BYTES]);
        s.read(1, 2, &mut buf).unwrap();
        assert_eq!(buf, [0; DATA_BLOCK_BYTES]);
        {
            let mut dev = s.streaming_volume(1).unwrap();
            dev.write_block(0, &[0x61; DATA_BLOCK_BYTES]).unwrap();
        }
        assert_eq!(s.generation(), Err(CommitError::Poisoned));
        let mut io = s.io;
        io.crash();
        let mut recovered = DataSession::open(io, 8, 100).unwrap();
        assert_eq!(recovered.snapshot().unwrap(), before);
        recovered.read(1, 0, &mut buf).unwrap();
        assert_eq!(buf, [0x73; DATA_BLOCK_BYTES]);
    }

    #[test]
    fn streaming_replacements_cannot_reuse_active_blocks_or_reserves() {
        use block_dev::BlockDevice;
        let mut io = MemSlots::default();
        let mut a = Allocator::new(8, 5).unwrap();
        a.create_volume(1, 8).unwrap();
        a.create_volume(2, 8).unwrap();
        a.set_policy(2, crate::Policy { limit: 2, guarantee: 2 }).unwrap();
        initialize(&mut io, &a).unwrap();
        let mut s = DataSession::open(io, 8, 5).unwrap();
        s.write(1, 0, &[0x11; DATA_BLOCK_BYTES]).unwrap();
        s.write(1, 1, &[0x12; DATA_BLOCK_BYTES]).unwrap();
        let before = s.snapshot().unwrap();
        {
            let mut dev = s.streaming_volume(1).unwrap();
            // Exactly one shared spare physical block is available.
            dev.write_block(0, &[0x21; DATA_BLOCK_BYTES]).unwrap();
            assert!(dev.write_block(1, &[0x22; DATA_BLOCK_BYTES]).is_err());
            assert!(dev.flush().is_err());
            dev.abort().unwrap();
        }
        assert_eq!(s.snapshot().unwrap(), before);
        let mut buf = [0; DATA_BLOCK_BYTES];
        s.read(1, 0, &mut buf).unwrap();
        assert_eq!(buf, [0x11; DATA_BLOCK_BYTES]);
        s.read(1, 1, &mut buf).unwrap();
        assert_eq!(buf, [0x12; DATA_BLOCK_BYTES]);
        assert_eq!(s.space().unwrap().reserved_free, 2);
    }

    #[test]
    fn streaming_recovers_all_old_or_all_new_after_each_io_cut() {
        use block_dev::BlockDevice;
        let s = data_initial();
        // Retirement marker/flush, three data writes, flush, payload/flush,
        // new marker/flush: ten operations, two persistence outcomes each.
        for cut in 1..=10 {
            for persist in [false, true] {
                let mut io = s.io.clone();
                io.step = 0;
                io.cut = Some(cut);
                io.persist_on_error = persist;
                let mut session = DataSession::open(io, 8, 100).unwrap();
                {
                    let mut dev = session.streaming_volume(1).unwrap();
                    let result = (|| {
                        for logical in 0..3 {
                            dev.write_block(logical, &[0x40 + logical as u8; DATA_BLOCK_BYTES])?;
                        }
                        dev.flush()
                    })();
                    assert!(result.is_err());
                }
                assert_eq!(session.generation(), Err(CommitError::Poisoned));
                let mut io = session.io;
                io.crash();
                let mut recovered = DataSession::open(io, 8, 100).unwrap();
                let published = cut == 10 && persist;
                assert_eq!(recovered.generation(), Ok(if published { 3 } else { 2 }));
                let mut buf = [0; DATA_BLOCK_BYTES];
                for logical in 0..3 {
                    recovered.read(1, logical, &mut buf).unwrap();
                    let value = if published { 0x40 + logical as u8 }
                        else if logical < 2 { 0x73 } else { 0 };
                    assert_eq!(buf, [value; DATA_BLOCK_BYTES]);
                }
                recovered.read(3, 0, &mut buf).unwrap();
                assert_eq!(buf, [0x29; DATA_BLOCK_BYTES]);
            }
        }
    }

    #[test]
    fn buffered_writes_read_own_data_and_publish_once() {
        use block_dev::BlockDevice;
        let mut s = data_initial();
        let initial = s.generation().unwrap();
        let mut buf = [0; DATA_BLOCK_BYTES];
        {
            let mut dev = s.buffered_volume(1, 3).unwrap();
            dev.write_block(0, &[0x41; DATA_BLOCK_BYTES]).unwrap();
            dev.write_block(0, &[0x42; DATA_BLOCK_BYTES]).unwrap();
            dev.write_block(2, &[0x43; DATA_BLOCK_BYTES]).unwrap();
            assert_eq!(dev.pending_blocks(), 2);
            dev.read_block(0, &mut buf).unwrap();
            assert_eq!(buf, [0x42; DATA_BLOCK_BYTES]);
            dev.read_block(1, &mut buf).unwrap();
            assert_eq!(buf, [0x73; DATA_BLOCK_BYTES]);
            dev.flush().unwrap();
            assert_eq!(dev.pending_blocks(), 0);
            dev.flush().unwrap();
            dev.write_block(0, &[0x99; DATA_BLOCK_BYTES]).unwrap();
            // The last unflushed write is deliberately abandoned.
        }
        assert_eq!(s.generation(), Ok(initial + 1));
        s.read(1, 0, &mut buf).unwrap();
        assert_eq!(buf, [0x42; DATA_BLOCK_BYTES]);
        s.read(1, 2, &mut buf).unwrap();
        assert_eq!(buf, [0x43; DATA_BLOCK_BYTES]);
        s.read(1, 1, &mut buf).unwrap();
        assert_eq!(buf, [0x73; DATA_BLOCK_BYTES]);
        assert_eq!(s.space().unwrap().quarantined, 1);
    }

    #[test]
    fn buffered_limit_and_admission_fail_without_publishing_prefix() {
        use block_dev::{BlockDevice, BlockError};
        let mut s = data_initial();
        let before = s.snapshot().unwrap();
        {
            let mut dev = s.buffered_volume(1, 1).unwrap();
            dev.write_block(0, &[0x41; DATA_BLOCK_BYTES]).unwrap();
            assert_eq!(dev.write_block(1, &[0x42; DATA_BLOCK_BYTES]), Err(BlockError::Io));
            assert_eq!(dev.flush(), Err(BlockError::Io));
        }
        assert_eq!(s.snapshot().unwrap(), before);
        assert!(matches!(s.buffered_volume(1, MAX_BATCH_BLOCKS + 1), Err(CommitError::BatchLimit)));
        let mut a = candidate(&s);
        a.set_policy(1, crate::Policy { limit: 2, guarantee: 0 }).unwrap();
        s.apply(2, a, &[]).unwrap();
        let before = s.snapshot().unwrap();
        {
            let mut dev = s.buffered_volume(1, 2).unwrap();
            dev.write_block(0, &[0x41; DATA_BLOCK_BYTES]).unwrap();
            dev.write_block(2, &[0x42; DATA_BLOCK_BYTES]).unwrap();
            assert_eq!(dev.flush(), Err(BlockError::Io));
            assert_eq!(dev.flush(), Err(BlockError::Io));
        }
        assert_eq!(s.generation(), Ok(3));
        assert_eq!(s.snapshot().unwrap(), before);
        let mut buf = [0; DATA_BLOCK_BYTES];
        s.read(1, 0, &mut buf).unwrap();
        assert_eq!(buf, [0x73; DATA_BLOCK_BYTES]);
    }

    #[test]
    fn buffered_publication_recovers_all_old_or_all_new_blocks() {
        use block_dev::BlockDevice;
        let s = data_initial();
        // Two replacements and one new block: ten I/O boundaries.
        for cut in 1..=10 {
            for persist in [false, true] {
                let mut io = s.io.clone();
                io.step = 0;
                io.cut = Some(cut);
                io.persist_on_error = persist;
                let mut session = DataSession::open(io, 8, 100).unwrap();
                {
                    let mut dev = session.buffered_volume(1, 3).unwrap();
                    for logical in 0..3 {
                        dev.write_block(logical, &[0x40 + logical as u8; DATA_BLOCK_BYTES]).unwrap();
                    }
                    assert!(dev.flush().is_err());
                }
                assert_eq!(session.generation(), Err(CommitError::Poisoned));
                let mut io = session.io;
                io.crash();
                let mut recovered = DataSession::open(io, 8, 100).unwrap();
                let published = cut == 10 && persist;
                assert_eq!(recovered.generation(), Ok(if published { 3 } else { 2 }));
                let mut buf = [0; DATA_BLOCK_BYTES];
                for logical in 0..3 {
                    recovered.read(1, logical, &mut buf).unwrap();
                    let expected = if published { 0x40 + logical as u8 }
                        else if logical < 2 { 0x73 } else { 0 };
                    assert_eq!(buf, [expected; DATA_BLOCK_BYTES]);
                }
                recovered.read(3, 0, &mut buf).unwrap();
                assert_eq!(buf, [0x29; DATA_BLOCK_BYTES]);
            }
        }
    }

    #[test]
    fn virtual_block_devices_are_isolated_and_bound_checked() {
        use block_dev::{BlockDevice, BlockError};
        let mut s = data_initial();
        let data = [0x68; DATA_BLOCK_BYTES];
        let mut buf = [0; DATA_BLOCK_BYTES];
        {
            let mut root = s.volume(1).unwrap();
            assert_eq!(root.block_count(), 200);
            root.write_block(0, &data).unwrap();
            root.flush().unwrap();
            root.read_block(0, &mut buf).unwrap();
            assert_eq!(buf, data);
            assert_eq!(root.write_block(200, &data), Err(BlockError::OutOfRange));
            assert_eq!(root.read_block(200, &mut buf), Err(BlockError::OutOfRange));
            assert_eq!(buf, [0; DATA_BLOCK_BYTES]);
            let mut range = [0xff; DATA_BLOCK_BYTES * 2];
            assert_eq!(root.read_blocks(u64::MAX, &mut range), Err(BlockError::OutOfRange));
            assert_eq!(range, [0; DATA_BLOCK_BYTES * 2]);
            root.read_blocks(0, &mut range).unwrap();
            assert_eq!(&range[..DATA_BLOCK_BYTES], &data);
            assert_eq!(&range[DATA_BLOCK_BYTES..], &[0x73; DATA_BLOCK_BYTES]);
        }
        {
            let mut models = s.volume(2).unwrap();
            models.read_block(0, &mut buf).unwrap();
            assert_eq!(buf, [0; DATA_BLOCK_BYTES]);
            models.write_block(0, &[0x34; DATA_BLOCK_BYTES]).unwrap();
        }
        s.read(1, 0, &mut buf).unwrap();
        assert_eq!(buf, data);
        s.read(2, 0, &mut buf).unwrap();
        assert_eq!(buf, [0x34; DATA_BLOCK_BYTES]);
    }

    #[test]
    fn cow_write_splits_extent_and_preserves_neighbors_at_quota() {
        let mut s = data_initial();
        let mut a = candidate(&s);
        a.set_policy(1, crate::Policy { limit: 2, guarantee: 0 }).unwrap();
        s.apply(2, a, &[]).unwrap();
        let fresh = [0x61; DATA_BLOCK_BYTES];
        let before = candidate(&s).translate(1, 0).unwrap();
        assert_eq!(s.write(1, 0, &fresh), Ok(4));
        assert_ne!(candidate(&s).translate(1, 0).unwrap(), before);
        assert_eq!(s.space().unwrap().quarantined, 1);
        let mut buf = [0; DATA_BLOCK_BYTES];
        s.read(1, 0, &mut buf).unwrap();
        assert_eq!(buf, fresh);
        s.read(1, 1, &mut buf).unwrap();
        assert_eq!(buf, [0x73; DATA_BLOCK_BYTES]);
        assert_eq!(s.write(1, 2, &fresh), Err(CommitError::Allocation(crate::Error::QuotaExceeded)));
        assert_eq!(s.discard(1, 1, 1), Ok(1));
        assert_eq!(s.space().unwrap().quarantined, 1);
        s.read(1, 1, &mut buf).unwrap();
        assert_eq!(buf, [0; DATA_BLOCK_BYTES]);
        assert_eq!(s.discard(1, 1, 1), Ok(0));
        assert_eq!(s.generation(), Ok(5));
        s.read(1, 0, &mut buf).unwrap();
        assert_eq!(buf, fresh);
    }

    #[test]
    fn cow_overwrite_recovers_old_or_new_data_at_each_cut() {
        let s = data_initial();
        let fresh = [0x64; DATA_BLOCK_BYTES];
        for cut in 1..=8 {
            for persist in [false, true] {
                let mut io = s.io.clone();
                io.step = 0;
                io.cut = Some(cut);
                io.persist_on_error = persist;
                let mut session = DataSession::open(io, 8, 100).unwrap();
                assert_eq!(session.write(1, 0, &fresh), Err(CommitError::Io));
                assert_eq!(session.generation(), Err(CommitError::Poisoned));
                let mut io = session.io;
                io.crash();
                let mut recovered = DataSession::open(io, 8, 100).unwrap();
                let published = cut == 8 && persist;
                assert_eq!(recovered.generation(), Ok(if published { 3 } else { 2 }));
                let mut buf = [0; DATA_BLOCK_BYTES];
                recovered.read(1, 0, &mut buf).unwrap();
                assert_eq!(buf, if published { fresh } else { [0x73; DATA_BLOCK_BYTES] });
                recovered.read(1, 1, &mut buf).unwrap();
                assert_eq!(buf, [0x73; DATA_BLOCK_BYTES]);
                recovered.read(3, 0, &mut buf).unwrap();
                assert_eq!(buf, [0x29; DATA_BLOCK_BYTES]);
            }
        }
    }

    #[test]
    fn crash_at_each_data_and_metadata_boundary_preserves_contents() {
        let mut s = data_initial();
        let mut a = candidate(&s);
        let old = a.release(1, 0).unwrap();
        s.apply(2, a, &[]).unwrap();
        let mut a = candidate(&s);
        assert_eq!(a.allocate(2, 0, 2, 1).unwrap().physical, old.physical);
        let image = a.snapshot();
        let fresh = [0x44; DATA_BLOCK_BYTES];
        // retire marker/flush, two data writes/flush, payload/flush,
        // new marker/flush: nine fault boundaries, two outcomes each.
        for cut in 1..=9 {
            for persist in [false, true] {
                let mut io = s.io.clone();
                io.step = 0;
                io.cut = Some(cut);
                io.persist_on_error = persist;
                let mut session = DataSession::open(io, 8, 100).unwrap();
                let a = Allocator::restore(8, 100, &image).unwrap();
                assert_eq!(session.apply(3, a, &[NewBlock { volume: 2, logical: 0, data: &fresh }]),
                    Err(CommitError::Io));
                assert_eq!(session.generation(), Err(CommitError::Poisoned));
                assert_eq!(session.space(), Err(CommitError::Poisoned));
                let mut buf = [0xff; DATA_BLOCK_BYTES];
                assert_eq!(session.read(3, 0, &mut buf), Err(CommitError::Poisoned));
                assert_eq!(buf, [0; DATA_BLOCK_BYTES]);
                let mut io = session.io;
                io.crash();
                let mut recovered = DataSession::open(io, 8, 100).unwrap();
                let new = cut == 9 && persist;
                assert_eq!(recovered.generation(), Ok(if new { 4 } else { 3 }));
                recovered.read(2, 0, &mut buf).unwrap();
                assert_eq!(buf, if new { fresh } else { [0; DATA_BLOCK_BYTES] });
                recovered.read(2, 1, &mut buf).unwrap();
                assert_eq!(buf, [0; DATA_BLOCK_BYTES]);
                recovered.read(1, 0, &mut buf).unwrap();
                assert_eq!(buf, [0; DATA_BLOCK_BYTES]);
                recovered.read(3, 0, &mut buf).unwrap();
                assert_eq!(buf, [0x29; DATA_BLOCK_BYTES]);
                // If generation 2 is still recoverable, its old data must
                // still be intact: retirement had not yet become durable.
                if recovered.io.durable[1].marker != [0; MARKER_BYTES]
                    && read_u64(&recovered.io.durable[1].marker[8..16]) == 2
                {
                    assert_eq!(recovered.io.durable_data.get(&old.physical),
                        Some(&[0x73; DATA_BLOCK_BYTES]));
                }
            }
        }
    }

    fn initial() -> (MemSlots, Allocator) {
        let mut io = MemSlots::default();
        let mut a = Allocator::new(8, 100).unwrap();
        a.create_volume(1, 200).unwrap();
        a.create_volume(2, 200).unwrap();
        initialize(&mut io, &a).unwrap();
        a.allocate(1, 0, 20, 1).unwrap();
        prepare(&mut io, 8, 100, 1, &a).unwrap().publish().unwrap();
        (io, a)
    }

    #[test]
    fn every_metadata_publication_boundary_recovers_old_or_new() {
        let (io, mut candidate) = initial();
        let old = candidate.snapshot();
        candidate.allocate(2, 40, 30, 1).unwrap();
        let new = candidate.snapshot();
        for cut in 1..=6 {
            for persist in [false, true] {
                let mut disk = io.clone();
                disk.step = 0;
                disk.cut = Some(cut);
                disk.persist_on_error = persist;
                let result = prepare(&mut disk, 8, 100, 2, &candidate)
                    .and_then(|txn| txn.publish());
                assert_eq!(result, Err(CommitError::Io));
                disk.crash();
                let mounted = recover(&mut disk, 8, 100).unwrap();
                match mounted.generation {
                    2 => assert_eq!(mounted.allocator.snapshot(), old),
                    3 => assert_eq!(mounted.allocator.snapshot(), new),
                    _ => panic!("unexpected generation"),
                }
                assert_eq!(mounted.generation, if cut == 6 && persist { 3 } else { 2 });
            }
        }
    }

    #[test]
    fn retained_extent_cannot_be_reassigned_in_same_generation() {
        let (mut io, mut a) = initial();
        let original = a.release(1, 0).unwrap();
        assert_eq!(a.allocate(2, 0, 20, 1).unwrap().physical, original.physical);
        assert!(matches!(prepare(&mut io, 8, 100, 2, &a), Err(CommitError::RetainedExtent)));
        assert_eq!(recover(&mut io, 8, 100).unwrap().generation, 2);
    }

    #[test]
    fn release_then_retire_allows_later_reuse() {
        let (mut io, mut a) = initial();
        let old = a.release(1, 0).unwrap();
        prepare(&mut io, 8, 100, 2, &a).unwrap().publish().unwrap();
        assert_ne!(io.durable[1].marker, [0; MARKER_BYTES]);
        assert_eq!(a.allocate(2, 0, 20, 1).unwrap().physical, old.physical);
        let pending = prepare(&mut io, 8, 100, 3, &a).unwrap();
        drop(pending);
        assert_eq!(io.durable[1].marker, [0; MARKER_BYTES]);
        io.crash();
        assert_eq!(recover(&mut io, 8, 100).unwrap().generation, 3);
        prepare(&mut io, 8, 100, 3, &a).unwrap().publish().unwrap();
        assert_eq!(recover(&mut io, 8, 100).unwrap().allocator.snapshot(), a.snapshot());
    }

    #[test]
    fn retired_slot_is_never_recovered_after_reuse_publication() {
        let (mut io, mut a) = initial();
        a.release(1, 0).unwrap();
        prepare(&mut io, 8, 100, 2, &a).unwrap().publish().unwrap();
        a.allocate(2, 0, 20, 1).unwrap();
        prepare(&mut io, 8, 100, 3, &a).unwrap().publish().unwrap();
        // Corrupt the newest marker; the only recoverable older image is
        // generation 3, which no longer references the reassigned blocks.
        io.durable[1].marker[0] ^= 1;
        io.crash();
        let recovered = recover(&mut io, 8, 100).unwrap();
        assert_eq!(recovered.generation, 3);
        assert_eq!(recovered.allocator.translate(1, 0), Ok(None));
        assert_eq!(recovered.allocator.translate(2, 0), Ok(None));
    }

    #[test]
    fn generation_overflow_and_nonadjacent_images_are_rejected() {
        let (mut io, a) = initial();
        let payload = image::encode(&a, 4).unwrap();
        io.working[0].marker = make_marker(0, 4, &payload);
        io.working[0].payload = payload;
        assert!(matches!(recover(&mut io, 8, 100), Err(CommitError::Conflict)));
        let payload = image::encode(&a, u64::MAX).unwrap();
        io.working[0].marker = make_marker(0, u64::MAX, &payload);
        io.working[0].payload = payload;
        io.working[1].marker = [0; MARKER_BYTES];
        assert!(matches!(
            prepare(&mut io, 8, 100, u64::MAX, &a),
            Err(CommitError::GenerationOverflow)
        ));
    }

    #[test]
    fn reject_stale_conflicting_corrupt_and_unreadable_state() {
        let (mut io, a) = initial();
        assert!(matches!(prepare(&mut io, 8, 100, 1, &a), Err(CommitError::StaleGeneration)));
        assert_eq!(initialize(&mut io, &Allocator::new(8, 100).unwrap()), Err(CommitError::NotBlank));
        io.read_error = true;
        assert!(matches!(recover(&mut io, 8, 100), Err(CommitError::Io)));
        io.read_error = false;
        let mut conflict = io.clone();
        let payload = image::encode(&a, 2).unwrap();
        conflict.working[0].marker = make_marker(0, 2, &payload);
        conflict.working[0].payload = payload;
        assert!(matches!(recover(&mut conflict, 8, 100), Err(CommitError::Conflict)));
        io.working[1].payload[20] ^= 1;
        assert!(recover(&mut io, 8, 100).is_err());
    }
}
