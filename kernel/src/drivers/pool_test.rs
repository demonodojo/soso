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
const END: &[u8] = b"SOSO-POOL-QEMU-END-v1";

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
    super::nvme::read_lba_slot(0, 0, &mut first)?;
    super::nvme::read_lba_slot(0, (PAGES - 1) * per_page, &mut last)?;
    if !tagged(&last, END) { return Err("missing end guard"); }
    // Reuse the buffer to avoid another 4 KiB stack allocation.
    super::nvme::read_lba_slot(0, POOL_END * per_page, &mut last)?;
    if !tagged(&last, SOURCE_GUARD) { return Err("missing source guard"); }
    let seed = tagged(&first, SEED);
    let recover = tagged(&first, RECOVER);
    if !seed && !recover && !tagged(&first, VERIFY) { return Err("missing phase guard"); }
    let lease=super::nvme::acquire_pool_test_namespace()?;
    // The raw path must not race the exclusive fixture.
    if super::nvme::read_lba_slot(0,0,&mut first).is_ok() ||
        super::nvme::flush_slot(0).is_ok(){return Err("missing namespace fence");}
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
