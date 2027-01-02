//! Dedicated early-boot NVMe pool smoke test. Never a production mount.
//! The host supplies a tagged, exact-size disposable namespace and two
//! independent source region and three guard pages. No root/OTA/user task
//! can run in this kernel's test path.

use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use soso_storage_pool::{Allocator, Policy};
use soso_storage_pool::device::{Geometry, SectorAdapter, SectorDevice, METADATA_BLOCKS};

// Keep the original pool geometry. A separate bounded source follows a
// guard page; neither adapter can write the other's region.
const POOL_END: u64 = 1023;
const SOURCE_START: u64 = POOL_END + 1;
const SOURCE_BLOCKS: u64 = 128;
const PAGES: u64 = SOURCE_START + SOURCE_BLOCKS + 1;
const SOURCE_GUARD: &[u8] = b"SOSO-POOL-QEMU-SOURCE-v1";
const SOURCE_FILE: &[u8] = b"pool workspace conversion fixture";
const SEED: &[u8] = b"SOSO-POOL-QEMU-SEED-v1";
const RECOVER: &[u8] = b"SOSO-POOL-QEMU-RECOVER-v1";
const VERIFY: &[u8] = b"SOSO-POOL-QEMU-VERIFY-v1";
const DYNAMIC: &[u8] = b"SOSO-POOL-QEMU-DYNAMIC-v1";
const END: &[u8] = b"SOSO-POOL-QEMU-END-v1";
const GUARDED: &[u8] = b"SOSO-POOL-QEMU-GUARDED-v1";
mod guarded;

struct TestNvme<'a> {
    lease:&'a super::nvme::PoolNamespaceLease,
    bytes: usize,
    sectors: u64,
}

impl SectorDevice for TestNvme<'_> {
    fn sector_bytes(&self) -> usize { self.bytes }
    fn sector_count(&self) -> u64 { self.sectors }
    // Construction is private and checks the advertised atomic evidence.
    fn atomic_sector_writes(&self) -> bool { true }
    fn read_sector(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
        let per_page = (BLOCK_SIZE / self.bytes) as u64;
        if sector < per_page || sector >= POOL_END * per_page || out.len() != self.bytes {
            return Err(BlockError::OutOfRange);
        }
        self.lease.read(sector,out).map_err(|_| BlockError::Io)
    }
    fn write_sector(&mut self, sector: u64, data: &[u8]) -> Result<(), BlockError> {
        let per_page = (BLOCK_SIZE / self.bytes) as u64;
        // No access to any guard or the independent source filesystem.
        if sector < per_page || sector >= POOL_END * per_page || data.len() != self.bytes {
            return Err(BlockError::OutOfRange);
        }
        self.lease.write(sector,data).map_err(|_| BlockError::Io)
    }
    fn flush(&mut self) -> Result<(), BlockError> {
        self.lease.flush().map_err(|_| BlockError::Io)
    }
}

// Constructed only after controller identity, geometry, guards and atomic
// evidence are checked in probe(). The early-boot fixture is the sole
// owner of the NVMe; source and pool requests are synchronous and disjoint.
struct ConversionSource<'a> {
    lease:&'a super::nvme::PoolNamespaceLease,
    per_page: u64,
    writable: bool,
}
impl ConversionSource<'_> {
    fn lba(&self, block: u64) -> Result<u64, BlockError> {
        if block >= SOURCE_BLOCKS { return Err(BlockError::OutOfRange); }
        Ok((SOURCE_START + block) * self.per_page)
    }
}
impl BlockDevice for ConversionSource<'_> {
    fn block_count(&self) -> u64 { SOURCE_BLOCKS }
    fn read_block(&mut self, block: u64, out: &mut Block) -> Result<(), BlockError> {
        self.lease.read(self.lba(block)?,out).map_err(|_| BlockError::Io)
    }
    fn write_block(&mut self, block: u64, data: &Block) -> Result<(), BlockError> {
        if !self.writable { return Err(BlockError::Io); }
        self.lease.write(self.lba(block)?,data).map_err(|_| BlockError::Io)
    }
    fn flush(&mut self) -> Result<(), BlockError> {
        if !self.writable { return Err(BlockError::Io); }
        self.lease.flush().map_err(|_| BlockError::Io)
    }
}

fn verify_legacy_source(lease:&super::nvme::PoolNamespaceLease,per_page: u64) -> Result<u64, &'static str> {
    use sosofs::convert::{state, State};
    let mut source = ConversionSource { lease,per_page, writable: false };
    if state(&mut source).map_err(|_| "source state")? != State::Legacy {
        return Err("source is not legacy");
    }
    let mut fs = sosofs::Sosofs::mount(source).map_err(|_| "mount source v11")?;
    let ino = fs.resolve("/original").map_err(|_| "source inode")?;
    if fs.read_file(ino).map_err(|_| "source content")?.as_slice() != SOURCE_FILE {
        return Err("source payload mismatch");
    }
    Ok(fs.generation())
}

fn tagged(page: &[u8; BLOCK_SIZE], tag: &[u8]) -> bool {
    page.starts_with(tag) && page[tag.len()..].iter().all(|&b| b == 0)
}


 // The only physical adapter available to the dynamic fixture. All
 // guard/source pages stay inaccessible even if a map is malformed.
struct DynamicNvme<'a>{lease:&'a super::nvme::PoolNamespaceLease,per_page:u64}
impl BlockDevice for DynamicNvme<'_>{
    fn block_count(&self)->u64{PAGES}
    fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),BlockError>{
        if n==0 || n>=POOL_END{return Err(BlockError::OutOfRange);}
        self.lease.read(n*self.per_page,out).map_err(|_|BlockError::Io)
    }
    fn write_block(&mut self,n:u64,bytes:&Block)->Result<(),BlockError>{
        if n==0 || n>=POOL_END{return Err(BlockError::OutOfRange);}
        self.lease.write(n*self.per_page,bytes).map_err(|_|BlockError::Io)
    }
    fn flush(&mut self)->Result<(),BlockError>{self.lease.flush().map_err(|_|BlockError::Io)}
}

// Only the monotonic TPM digest is simulated; checkpoint slots, map,
// data, readback and flush all use the real emulated NVMe namespace.
// No persistence of this simulated NV across guest boots.
struct FixtureNv{
    value:[u8;32],domain:soso_secrets::nv_checkpoint::Domain,binding:[u8;32],
}
impl sosofs::shared_policy::journal::authority::nv_extend::NvDigest for FixtureNv{
    fn read_authenticated(&mut self)->Result<[u8;32],sosofs::FsError>{Ok(self.value)}
    fn extend_once(&mut self,old:[u8;32],c:[u8;32])->Result<[u8;32],sosofs::FsError>{
        use sha2::{Digest,Sha256};
        if old!=self.value{return Err(sosofs::FsError::Io);}
        let mut h=Sha256::new();h.update(old);h.update(c);self.value=h.finalize().into();Ok(self.value)
    }
}
impl soso_secrets::nv_checkpoint::NvDigest for FixtureNv{
    fn domain(&self)->soso_secrets::nv_checkpoint::Domain{self.domain}
    fn binding(&self)->[u8;32]{self.binding}
}
fn probe_dynamic(lease:&super::nvme::PoolNamespaceLease,bytes:usize)->Result<(),&'static str>{
    use sha2::{Digest,Sha256};
    use soso_storage_pool::{device::lease::DeviceLease,
        commit::authenticated::dynamic::{self,Dynamic,LocationAuthority,primary::Primary}};
    use soso_secrets::{nv_checkpoint::{BlockSlots,Domain,Journal},nv_dynamic::Authority,
        nv_extent_index::Authority as IndexAuthority};
    use soso_storage_pool::commit::authenticated::extent_index::arena::Geometry as IndexGeometry;
    let mut h=Sha256::new();
    h.update(b"soso disposable NVMe fixture: soso-pool-test-only");
    h.update((bytes as u64).to_le_bytes());h.update(PAGES.to_le_bytes());
    let device:[u8;32]=h.finalize().into();
    let pool_id=[0x91;32];
    // These are explicit disposable fixture regions, not pool limits or
    // an installed allocation policy. The selector slots never overlap.
    let index_geometry=IndexGeometry{device_blocks:PAGES,start:5,blocks:16};
    let start=index_geometry.start+index_geometry.blocks;let blocks=POOL_END-start;
    let extras=[(1,2),(3,2),(index_geometry.start,index_geometry.blocks)];
    let initial=[0x93;32];
    let index_initial=[0x95;32];let index_binding=[0x96;32];
    let mut nv=FixtureNv{value:initial,domain:Domain::DynamicPool,binding:[0x92;32]};
    let mut index_nv=FixtureNv{value:index_initial,domain:Domain::ExtentIndex,binding:index_binding};
    let mut disk=DynamicNvme{lease,per_page:(BLOCK_SIZE/bytes) as u64};
    let mut physical=DeviceLease::new(&mut disk,PAGES).map_err(|_|"dynamic lease")?;
    let (selected,allocation,index_pin)={
        let (mut region,mut extra)=physical.split_dynamic(start,blocks,&extras).map_err(|_|"dynamic split")?;
        let [map_slots_region,index_slots_region,index_region]=extra.as_mut_slice() else{return Err("dynamic regions");};
        let mut slots=BlockSlots::new(map_slots_region).map_err(|_|"dynamic slots")?;
        let journal=Journal::new(&mut nv,&mut slots,Domain::DynamicPool,[0x92;32]).map_err(|_|"dynamic journal")?;
        let mut auth=Authority::new(journal,device,pool_id,start,blocks).map_err(|_|"dynamic authority")?;
        let a=Allocator::new(start,blocks).map_err(|_|"dynamic allocator")?;
        let pin=dynamic::initial_pin(&auth,device,pool_id,&a).map_err(|_|"dynamic genesis pin")?;
        let authorized=auth.sha256(&pin.encode().map_err(|_|"dynamic pin encoding")?);
        auth.initialize_on_device(&mut region,initial,authorized,pin,&a).map_err(|_|"dynamic genesis")?;
        let mut pool=Dynamic::open_leased(region,auth,device,pool_id,PAGES,start,blocks)
            .map_err(|_|"dynamic open")?;
        let allocation=pool.create_encrypted([0x94;32],32,8,0).map_err(|_|"dynamic encrypted volume")?;
        let mut index_slots=BlockSlots::new(index_slots_region).map_err(|_|"dynamic index slots")?;
        let index_journal=Journal::new(&mut index_nv,&mut index_slots,Domain::ExtentIndex,index_binding)
            .map_err(|_|"dynamic index journal")?;
        let mut index=IndexAuthority::new(index_journal,index_geometry,pool.pin().map_err(|_|"dynamic source pin")?)
            .map_err(|_|"dynamic index authority")?;
        let first_index=pool.refresh_extent_index(index_region,&mut index,index_geometry,Some(index_initial))
            .map_err(|_|"dynamic index genesis")?;
        {
            let mut view=pool.borrow_encrypted(allocation).map_err(|_|"dynamic encrypted loan")?;
            view.write_block_batch(&[(0,&[0x51;BLOCK_SIZE]),(1,&[0x52;BLOCK_SIZE])])
                .map_err(|_|"dynamic batch")?;
            view.write_block(0,&[0x53;BLOCK_SIZE]).map_err(|_|"dynamic CoW")?;
            view.flush().map_err(|_|"dynamic flush")?;
        }
        let mut out=[0;BLOCK_SIZE];
        if pool.read(allocation.volume,0,&mut out).is_ok(){return Err("dynamic classified bypass");}
        let index_pin=pool.refresh_extent_index(index_region,&mut index,index_geometry,None)
            .map_err(|_|"dynamic index refresh")?;
        if index_pin.revision!=first_index.revision+1 || index_pin.source==first_index.source ||
            pool.verify_extent_index(index_region,&mut index,index_geometry).map_err(|_|"dynamic index verify")?!=index_pin{
            return Err("dynamic index publication");
        }
        (pool.pin().map_err(|_|"dynamic selected pin")?,allocation,index_pin)
    };
    let (primary_pin,before_primary)={
        let (region,mut extra)=physical.split_dynamic(start,blocks,&extras).map_err(|_|"dynamic reopen split")?;
        let [map_slots_region,index_slots_region,index_region]=extra.as_mut_slice() else{return Err("dynamic reopen regions");};
        let mut slots=BlockSlots::new(map_slots_region).map_err(|_|"dynamic reopen slots")?;
        let journal=Journal::new(&mut nv,&mut slots,Domain::DynamicPool,[0x92;32]).map_err(|_|"dynamic reopen journal")?;
        let auth=Authority::new(journal,device,pool_id,start,blocks).map_err(|_|"dynamic reopen authority")?;
        let mut pool=Dynamic::open_leased(region,auth,device,pool_id,PAGES,start,blocks)
            .map_err(|_|"dynamic reopen")?;
        if pool.pin().map_err(|_|"dynamic reopened pin")?!=selected ||
            pool.encrypted_allocation(allocation.owner).map_err(|_|"dynamic reopened allocation")?!=allocation{
            return Err("dynamic recovered identity");
        }
        let mut index_slots=BlockSlots::new(index_slots_region).map_err(|_|"dynamic reopened index slots")?;
        let index_journal=Journal::new(&mut index_nv,&mut index_slots,Domain::ExtentIndex,index_binding)
            .map_err(|_|"dynamic reopened index journal")?;
        let mut index=IndexAuthority::new(index_journal,index_geometry,selected)
            .map_err(|_|"dynamic reopened index authority")?;
        if pool.verify_extent_index(index_region,&mut index,index_geometry).map_err(|_|"dynamic reopened index")?!=index_pin{
            return Err("dynamic recovered index pin");
        }
        let mut view=pool.borrow_encrypted(allocation).map_err(|_|"dynamic reopened loan")?;
        let mut out=[0;BLOCK_SIZE];
        for (n,expected) in [(0,0x53),(1,0x52),(2,0)]{
            view.read_block(n,&mut out).map_err(|_|"dynamic reopened read")?;
            if out!=[expected;BLOCK_SIZE]{return Err("dynamic payload mismatch");}
        }
        drop(view);
        let before=pool.snapshot().map_err(|_|"primary source snapshot")?;
        let preview=pool.preview_primary_migration().map_err(|_|"primary preview")?;
        let authorized:[u8;32]=Sha256::digest(preview.encode().map_err(|_|"primary encoding")?).into();
        let migrated=pool.migrate_primary(authorized).map_err(|_|"primary migration")?;
        if migrated!=preview || migrated.generation!=selected.map.generation+1{
            return Err("primary successor identity");
        }
        (migrated,before)
    };
    // Only the original two NV slots and the pool region are required
    // to reopen the new format; the auxiliary arena and its authority
    // are intentionally not borrowed here.
    {
        let (region,mut extra)=physical.split_dynamic(start,blocks,&[(1,2)]).map_err(|_|"primary old split")?;
        let mut slots=BlockSlots::new(&mut extra[0]).map_err(|_|"primary old slots")?;
        let journal=Journal::new(&mut nv,&mut slots,Domain::DynamicPool,[0x92;32]).map_err(|_|"primary old journal")?;
        let auth=Authority::new(journal,device,pool_id,start,blocks).map_err(|_|"primary old authority")?;
        if Dynamic::open_leased(region,auth,device,pool_id,PAGES,start,blocks).is_ok(){
            return Err("primary legacy fallback");
        }
    }
    let (written,registry)={
        let (region,mut extra)=physical.split_dynamic(start,blocks,&[(1,2)]).map_err(|_|"primary reopen split")?;
        let mut slots=BlockSlots::new(&mut extra[0]).map_err(|_|"primary reopen slots")?;
        let journal=Journal::new(&mut nv,&mut slots,Domain::DynamicPool,[0x92;32]).map_err(|_|"primary reopen journal")?;
        let auth=Authority::new(journal,device,pool_id,start,blocks).map_err(|_|"primary reopen authority")?;
        let mut pool=Primary::open_leased(region,auth,device,pool_id,PAGES,start,blocks)
            .map_err(|_|"primary reopen")?;
        if pool.pin().map_err(|_|"primary reopened pin")?!=primary_pin{
            return Err("primary recovered identity");
        }
        pool.audit().map_err(|_|"primary audit")?;
        let after=pool.snapshot().map_err(|_|"primary snapshot")?;
        if !before_primary.volumes.iter().filter(|v|v.id!=selected.bank_volume)
            .eq(after.volumes.iter().filter(|v|v.id!=primary_pin.metadata_volume)){
            return Err("primary changed payload ownership");
        }
        let mut out=[0;BLOCK_SIZE];
        if pool.read(allocation.volume,0,&mut out).is_ok(){return Err("primary classified bypass");}
        {
            let mut view=pool.borrow_encrypted(allocation).map_err(|_|"primary loan")?;
            for (n,expected) in [(0,0x53),(1,0x52),(2,0)]{
                view.read_block(n,&mut out).map_err(|_|"primary migrated payload")?;
                if out!=[expected;BLOCK_SIZE]{return Err("primary migration payload mismatch");}
            }
            if !view.begin_write_sequence(&[&[0],&[2,3]]).map_err(|_|"primary sequence admission")?{
                return Err("primary sequence unsupported");
            }
            view.write_block(0,&[0x61;BLOCK_SIZE]).map_err(|_|"primary CoW")?;
            view.write_block_batch(&[(2,&[0x62;BLOCK_SIZE]),(3,&[0x63;BLOCK_SIZE])])
                .map_err(|_|"primary batch")?;
            view.finish_write_sequence().map_err(|_|"primary sequence finish")?;
        }
        let registry=pool.stage_registry([0x97;32],b"primary NVMe registry").map_err(|_|"primary registry")?;
        pool.audit().map_err(|_|"primary post-write audit")?;
        let written=pool.pin().map_err(|_|"primary written pin")?;
        // One advance for the two batches and one for the registry.
        if written.generation!=primary_pin.generation+2{return Err("primary write generations");}
        (written,registry)
    };
    {
        let (region,mut extra)=physical.split_dynamic(start,blocks,&[(1,2)]).map_err(|_|"primary written split")?;
        let mut slots=BlockSlots::new(&mut extra[0]).map_err(|_|"primary written slots")?;
        let journal=Journal::new(&mut nv,&mut slots,Domain::DynamicPool,[0x92;32]).map_err(|_|"primary written journal")?;
        let auth=Authority::new(journal,device,pool_id,start,blocks).map_err(|_|"primary written authority")?;
        let mut pool=Primary::open_leased(region,auth,device,pool_id,PAGES,start,blocks)
            .map_err(|_|"primary written reopen")?;
        if pool.pin().map_err(|_|"primary written pin")?!=written ||
            pool.encrypted_allocation(allocation.owner).map_err(|_|"primary written allocation")?!=allocation{
            return Err("primary written identity");
        }
        if pool.read_registry(registry,b"primary NVMe registry".len()).map_err(|_|"primary registry read")?.as_slice()!=b"primary NVMe registry"{
            return Err("primary registry mismatch");
        }
        let mut view=pool.borrow_encrypted(allocation).map_err(|_|"primary written loan")?;
        let mut out=[0;BLOCK_SIZE];
        for (n,expected) in [(0,0x61),(1,0x52),(2,0x62),(3,0x63),(4,0)]{
            view.read_block(n,&mut out).map_err(|_|"primary written read")?;
            if out!=[expected;BLOCK_SIZE]{return Err("primary written payload mismatch");}
        }
    }
    crate::println!("POOL_NVME_PRIMARY_WRITE_OK sector={bytes}");
    crate::println!("POOL_NVME_PRIMARY_INDEX_OK sector={bytes}");
    crate::println!("POOL_NVME_AUX_INDEX_OK sector={bytes}");
    crate::println!("POOL_NVME_DYNAMIC_OK sector={bytes}");
    Ok(())
}

fn probe() -> Result<(), &'static str> {
    let evidence = super::nvme::pool_test_evidence().ok_or("not a tagged test NVMe")?;
    let bytes = evidence.lba_bytes as usize;
    if evidence.namespace_lbas.checked_mul(evidence.lba_bytes) != Some(PAGES * BLOCK_SIZE as u64)
        || !matches!(bytes, 512 | 4096)
        || !evidence.permits_ordered_region(BLOCK_SIZE as u64, (POOL_END - 1) * BLOCK_SIZE as u64)
        || !evidence.permits_ordered_region(SOURCE_START * BLOCK_SIZE as u64,
            SOURCE_BLOCKS * BLOCK_SIZE as u64)
    {
        return Err("unsupported fixture geometry/evidence");
    }
    let per_page = (BLOCK_SIZE / bytes) as u64;
    let mut first = [0; BLOCK_SIZE];
    let mut last = [0; BLOCK_SIZE];
    let lease=super::nvme::acquire_pool_test_namespace()?;
    lease.read(0, &mut first)?;
    lease.read((PAGES - 1) * per_page, &mut last)?;
    if !tagged(&last, END) { return Err("missing end guard"); }
    // Reuse the buffer to avoid another 4 KiB stack allocation.
    lease.read(POOL_END * per_page, &mut last)?;
    if !tagged(&last, SOURCE_GUARD) { return Err("missing source guard"); }
    let seed = tagged(&first, SEED);
    let recover = tagged(&first, RECOVER);
    let dynamic=tagged(&first,DYNAMIC);
    let guarded=tagged(&first,GUARDED);
    if !seed && !recover && !dynamic && !guarded && !tagged(&first, VERIFY) { return Err("missing phase guard"); }
    // The raw path must not race the exclusive fixture.
    if super::nvme::read_lba_slot(0,0,&mut first).is_ok() ||
        super::nvme::flush_slot(0).is_ok(){return Err("missing namespace fence");}
    if dynamic{return probe_dynamic(&lease,bytes);}
    if guarded{return guarded::probe(&lease,bytes);}
    let legacy_generation = if recover { None } else { Some(verify_legacy_source(&lease,per_page)?) };
    let g = Geometry::from_native_sectors(per_page, (POOL_END - 1) * per_page,
        evidence.namespace_lbas, bytes).map_err(|_| "pool geometry")?;
    if g.data_start() != 1 + METADATA_BLOCKS { return Err("unexpected pool layout"); }
    let transport = TestNvme { lease:&lease,bytes, sectors: evidence.namespace_lbas };
    let mut adapter = SectorAdapter::new(transport, g).map_err(|_| "pool adapter")?;
    if seed {
        let mut a = Allocator::new(g.data_start(), g.data_blocks()).map_err(|_| "allocator")?;
        a.create_volume(1, 128).map_err(|_| "root volume")?;
        a.create_volume(2, 128).map_err(|_| "models volume")?;
        a.set_policy(1, Policy { limit: 128, guarantee: 16 }).map_err(|_| "root reserve")?;
        adapter.initialize_empty(&a).map_err(|_| "initialize empty")?;
    }
    let mut s = adapter.open_session().map_err(|_| "open pool")?;
    if seed {
        s.write(1, 0, &[0x73; BLOCK_SIZE]).map_err(|_| "root write")?;
        s.write(1, 1, &[0x29; BLOCK_SIZE]).map_err(|_| "root keep")?;
        s.discard(1, 0, 1).map_err(|_| "discard")?;
        if s.space().map_err(|_| "space")?.quarantined != 1 {
            return Err("missing quarantine");
        }
        {
            let mut v = s.buffered_volume(2, 2).map_err(|_| "batch")?;
            v.write_block(0, &[0x51; BLOCK_SIZE]).map_err(|_| "models write")?;
            v.write_block(1, &[0x52; BLOCK_SIZE]).map_err(|_| "models write")?;
            v.flush().map_err(|_| "publish")?;
        }
        // Exercise the real kernel/NVMe transport, not a RAM mock of either
        // device. Keep the existing pool generation and reservations intact.
        use sosofs::convert::{begin_trial, convert_on_disk, state, State};
        use sosofs::migration::{check_v12, check_v12_on_disk, geometry_work_limit,
            integrity_workspace_blocks, scratch_geometry};
        let before = s.snapshot().map_err(|_| "pre-workspace snapshot")?;
        let mut source = ConversionSource { lease:&lease,per_page, writable: true };
        let limit = geometry_work_limit(&source);
        let logical = scratch_geometry(&mut source, limit)
            .map_err(|_| "scratch geometry")?.required_blocks();
        // A short logical workspace must fail before fencing either
        // source header or retiring the pool's previous generation.
        {
            let mut work = s.workspace(logical.checked_sub(1).ok_or("scratch size")?, 0)
                .map_err(|_| "short workspace")?;
            if !matches!(convert_on_disk(&mut source, &mut work, limit,
                &sosofs::policy::ProductionPolicy::default()), Err(sosofs::FsError::NoSpace))
                || work.allocated_blocks() != 0 {
                return Err("short workspace did not fail before writes");
            }
            work.finish().map_err(|_| "short workspace finish")?;
        }
        // No simultaneous view of the same source, even for this fixture.
        drop(source);
        if Some(verify_legacy_source(&lease,per_page)?) != legacy_generation
            || s.snapshot().map_err(|_| "short workspace snapshot")? != before {
            return Err("short workspace modified source or pool");
        }
        let mut source = ConversionSource { lease:&lease,per_page, writable: true };
        let report = {
            let mut work = s.workspace(logical, 0).map_err(|_| "conversion workspace")?;
            let report = convert_on_disk(&mut source, &mut work, limit,
                &sosofs::policy::ProductionPolicy::default()).map_err(|_| "disk conversion")?;
            if work.allocated_blocks() >= logical { return Err("workspace not sparse"); }
            work.finish().map_err(|_| "conversion workspace finish")?;
            report
        };
        if state(&mut source).map_err(|_| "ready state")? != State::Ready {
            return Err("conversion not ready");
        }
        // Release the writable source view before handing an independent
        // read-only view to the verifier.
        drop(source);
        {
            let mut work = s.workspace(integrity_workspace_blocks(SOURCE_BLOCKS), 0)
                .map_err(|_| "integrity workspace")?;
            let source = ConversionSource { lease:&lease,per_page, writable: false };
            let checked = check_v12_on_disk(source, &mut work, limit)
                .map_err(|_| "integrity check")?;
            // Compare against the independent RAM verifier on this
            // deliberately tiny fixture, including unreferenced blocks.
            let expected = check_v12(ConversionSource { lease:&lease,per_page, writable: false }, limit)
                .map_err(|_| "reference integrity check")?;
            if checked.generation != report.candidate_generation || checked != expected {
                return Err("integrity report mismatch");
            }
            work.finish().map_err(|_| "integrity workspace finish")?;
        }
        if s.snapshot().map_err(|_| "post-workspace snapshot")? != before {
            return Err("workspace modified committed pool");
        }
        let mut source = ConversionSource { lease:&lease,per_page, writable: true };
        begin_trial(&mut source).map_err(|_| "begin conversion trial")?;
        if state(&mut source).map_err(|_| "trial state")? != State::Trying {
            return Err("conversion not trying");
        }
        // Leave the durable Trying record. The next guest boot must
        // recover without any of the previous process's scratch mappings.
        crate::println!("POOL_NVME_WORKSPACE_CONVERSION_OK sector={bytes}");
    } else if recover {
        use sosofs::convert::{roll_back, state, State};
        let mut source = ConversionSource { lease:&lease,per_page, writable: true };
        if state(&mut source).map_err(|_| "reopen trial state")? != State::Trying {
            return Err("trial state not durable");
        }
        let restored = roll_back(&mut source).map_err(|_| "conversion rollback")?;
        drop(source);
        if verify_legacy_source(&lease,per_page)? != restored {
            return Err("rollback changed source generation");
        }
        crate::println!("POOL_NVME_WORKSPACE_ROLLBACK_OK sector={bytes}");
    }
    if s.generation().map_err(|_| "generation")? != 5 { return Err("unexpected generation"); }
    let mut buf = [0xff; BLOCK_SIZE];
    for (volume, lba, expected) in [(1, 0, 0), (1, 1, 0x29), (2, 0, 0x51), (2, 1, 0x52)] {
        s.read(volume, lba, &mut buf).map_err(|_| "read volume")?;
        if buf != [expected; BLOCK_SIZE] { return Err("payload mismatch"); }
    }
    let snapshot = s.snapshot().map_err(|_| "snapshot")?;
    if snapshot.volumes[1].extents[0].physical != g.data_start() {
        return Err("discarded block not reused");
    }
    crate::println!("POOL_NVME_{}_OK sector={bytes}",
        if seed { "SEED" } else if recover { "RECOVER" } else { "VERIFY" });
    Ok(())
}

pub(crate) fn run() -> ! {
    match probe() {
        Ok(()) => crate::qemu::exit(crate::qemu::ExitCode::Success),
        Err(e) => {
            crate::println!("POOL_NVME_REFUSED_OR_FAILED: {e}");
            crate::qemu::exit(crate::qemu::ExitCode::Failed)
        }
    }
}
