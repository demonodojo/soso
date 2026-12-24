//! Dedicated early-boot NVMe pool smoke test. Never a production mount.
//! The host supplies a tagged, exact-size disposable namespace and two
//! guard pages. No root/OTA/user task can run in this kernel's test path.

use block_dev::{BlockError, BLOCK_SIZE};
use soso_storage_pool::{Allocator, Policy};
use soso_storage_pool::device::{Geometry, SectorAdapter, SectorDevice, METADATA_BLOCKS};

const PAGES: u64 = 1024;
const SEED: &[u8] = b"SOSO-POOL-QEMU-SEED-v1";
const VERIFY: &[u8] = b"SOSO-POOL-QEMU-VERIFY-v1";
const END: &[u8] = b"SOSO-POOL-QEMU-END-v1";
/// Followed, at byte 64, by the sector write at which to stop (0: none).
const FILESYSTEMS: &[u8] = b"SOSO-POOL-QEMU-FS-v1";

struct TestNvme {
    bytes: usize,
    sectors: u64,
    /// Stop for good at this write, so that the host can pull the plug.
    cut: u32,
}

static WRITES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

impl SectorDevice for TestNvme {
    fn sector_bytes(&self) -> usize { self.bytes }
    fn sector_count(&self) -> u64 { self.sectors }
    // Construction is private and checks the advertised atomic evidence.
    fn atomic_sector_writes(&self) -> bool { true }
    fn read_sector(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if sector >= self.sectors || out.len() != self.bytes {
            return Err(BlockError::OutOfRange);
        }
        super::nvme::read_lba_slot(0, sector, out).map_err(|_| BlockError::Io)
    }
    fn write_sector(&mut self, sector: u64, data: &[u8]) -> Result<(), BlockError> {
        let per_page = (BLOCK_SIZE / self.bytes) as u64;
        // Never allow either guard page to be overwritten.
        if sector < per_page || sector >= self.sectors - per_page || data.len() != self.bytes {
            return Err(BlockError::OutOfRange);
        }
        if WRITES.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1 == self.cut {
            crate::println!("POOL_NVME_FS_CUT write={}", self.cut);
            loop { core::hint::spin_loop(); }
        }
        super::nvme::write_lba_slot(0, sector, data).map_err(|_| BlockError::Io)
    }
    fn flush(&mut self) -> Result<(), BlockError> {
        super::nvme::flush_slot(0).map_err(|_| BlockError::Io)
    }
}

fn tagged(page: &[u8; BLOCK_SIZE], tag: &[u8]) -> bool {
    page.starts_with(tag) && page[tag.len()..].iter().all(|&b| b == 0)
}

fn probe() -> Result<(), &'static str> {
    let evidence = super::nvme::pool_test_evidence().ok_or("not a tagged test NVMe")?;
    let bytes = evidence.lba_bytes as usize;
    if evidence.namespace_lbas.checked_mul(evidence.lba_bytes) != Some(PAGES * BLOCK_SIZE as u64)
        || !evidence.permits_ordered_region(BLOCK_SIZE as u64, (PAGES - 2) * BLOCK_SIZE as u64)
    {
        return Err("unsupported fixture geometry/evidence");
    }
    let per_page = (BLOCK_SIZE / bytes) as u64;
    let mut first = [0; BLOCK_SIZE];
    let mut last = [0; BLOCK_SIZE];
    super::nvme::read_lba_slot(0, 0, &mut first)?;
    super::nvme::read_lba_slot(0, (PAGES - 1) * per_page, &mut last)?;
    if !tagged(&last, END) { return Err("missing end guard"); }
    let seed = tagged(&first, SEED);
    let cut = u32::from_le_bytes([first[64], first[65], first[66], first[67]]);
    first[64..68].fill(0);
    let filesystems = tagged(&first, FILESYSTEMS);
    if !seed && !filesystems && !tagged(&first, VERIFY) || cut != 0 && !filesystems {
        return Err("missing phase guard");
    }
    let g = Geometry::from_native_sectors(per_page, (PAGES - 2) * per_page,
        evidence.namespace_lbas, bytes).map_err(|_| "pool geometry")?;
    if g.data_start() != 1 + METADATA_BLOCKS { return Err("unexpected pool layout"); }
    let transport = TestNvme { bytes, sectors: evidence.namespace_lbas, cut };
    let mut adapter = SectorAdapter::new(transport, g).map_err(|_| "pool adapter")?;
    if seed {
        let mut a = Allocator::new(g.data_start(), g.data_blocks()).map_err(|_| "allocator")?;
        a.create_volume(1, 128).map_err(|_| "root volume")?;
        a.create_volume(2, 128).map_err(|_| "models volume")?;
        a.set_policy(1, Policy { limit: 128, guarantee: 16 }).map_err(|_| "root reserve")?;
        adapter.initialize_empty(&a).map_err(|_| "initialize empty")?;
    }
    let mut s = adapter.open_session().map_err(|_| "open pool")?;
    if filesystems { return fs::run(&mut s, bytes); }
    if seed {
        s.write(1, 0, &[0x73; BLOCK_SIZE]).map_err(|_| "root write")?;
        s.write(1, 1, &[0x29; BLOCK_SIZE]).map_err(|_| "root keep")?;
        s.discard(1, 0, 1).map_err(|_| "discard")?;
        if s.space().map_err(|_| "space")?.quarantined != 1 {
            return Err("missing quarantine");
        }
        use block_dev::BlockDevice;
        let mut v = s.buffered_volume(2, 2).map_err(|_| "batch")?;
        v.write_block(0, &[0x51; BLOCK_SIZE]).map_err(|_| "models write")?;
        v.write_block(1, &[0x52; BLOCK_SIZE]).map_err(|_| "models write")?;
        v.flush().map_err(|_| "publish")?;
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
    crate::println!("POOL_NVME_{}_OK sector={bytes}", if seed { "SEED" } else { "VERIFY" });
    Ok(())
}

/// A v12 root and a models volume that the host left in the pool. Removing a
/// model must give the root room for a file that did not fit. Whatever the
/// point at which a previous boot was cut, this one finishes the job.
mod fs {
    use super::*;
    use alloc::{vec, vec::Vec};
    use soso_storage_pool::commit::{DataIo, DataSession};
    use sosofs::migration::{RestrictedV12, KERNEL_STREAM_LIMIT};
    use sosofs::permissions::Identity;
    use sosomfs::{Catalog, SingleDev, Sosomfs, Superblock};

    const ROOT: u64 = 1;
    const MODELS: u64 = 2;
    const NEW_BLOCKS: usize = 200;
    const ID: Identity<'static> = Identity { uid: 0, gid: 0, groups: &[] };
    type Result<T> = core::result::Result<T, &'static str>;

    fn models<D: DataIo>(s: &mut DataSession<D>) -> Result<(Superblock, Catalog)> {
        let dev = s.volume(MODELS).map_err(|_| "models volume")?;
        let mut fs = Sosomfs::mount_checked_single(SingleDev::new(dev), 16).map_err(|_| "mount models")?;
        let catalog = fs.catalog_ref().clone();
        for shard in catalog.models.iter().flat_map(|m| &m.shards) {
            let mut data = vec![0; shard.byte_len as usize];
            fs.read_range_checked(shard, 0, &mut data).map_err(|_| "a listed model is damaged")?;
        }
        Ok((*fs.superblock(), catalog))
    }

    fn root<D: DataIo, T>(s: &mut DataSession<D>,
        run: impl FnOnce(&mut RestrictedV12<soso_storage_pool::commit::VolumeDevice<'_, D>>) -> Result<T>) -> Result<T> {
        let dev = s.volume(ROOT).map_err(|_| "root volume")?;
        run(&mut RestrictedV12::open_streaming(dev, KERNEL_STREAM_LIMIT).map_err(|_| "mount root")?)
    }

    pub(super) fn run<D: DataIo>(s: &mut DataSession<D>, bytes: usize) -> Result<()> {
        let new: Vec<u8> = (0..NEW_BLOCKS * BLOCK_SIZE).map(|i| (i / BLOCK_SIZE % 251) as u8).collect();
        let done = root(s, |fs| Ok(fs.authorized(ID, 0o022).read("/new").is_ok()))?;
        let (mut sb, mut catalog) = models(s)?;
        if !done {
            if catalog.find_model("big").is_some() {
                // The filesystem believes there is room; the pool has none.
                if root(s, |fs| Ok(fs.authorized(ID, 0o022).create("/new", &new, 1, 0o644, false).is_ok()))? {
                    return Err("the file fitted before removing anything");
                }
                let mut dev = s.volume(MODELS).map_err(|_| "models volume")?;
                (sb, catalog) = sosomfs::import::remove_model(&mut dev, &sb, &catalog, "big").map_err(|_| "remove")?;
            }
            let mut dev = s.volume(MODELS).map_err(|_| "models volume")?;
            sosomfs::reclaim::settle(&mut dev, &sb, &catalog).map_err(|_| "settle")?;
            let keep = sosomfs::reclaim::live_ranges(&mut dev).map_err(|_| "live models")?;
            let freed = s.retain_only(MODELS, &keep).map_err(|_| "reclaim models")?;
            // What the attempt that did not fit left behind.
            let keep = sosofs::live::live_ranges(&mut s.volume(ROOT).map_err(|_| "root volume")?).map_err(|_| "live root")?;
            let leftovers = s.retain_only(ROOT, &keep).map_err(|_| "reclaim root")?;
            crate::println!("POOL_NVME_FS_RECLAIMED models={freed} root={leftovers}");
            root(s, |fs| fs.authorized(ID, 0o022).create("/new", &new, 1, 0o644, false).map_err(|_| "it still does not fit"))?;
        }
        root(s, |fs| {
            fs.verify_integrity(4096).map_err(|_| "root integrity")?;
            let mut view = fs.authorized(ID, 0o022);
            if view.read("/original").map_err(|_| "read original")? != b"root fixture" { return Err("original changed"); }
            if view.read("/new").map_err(|_| "read new")? != new { return Err("new file differs"); }
            Ok(())
        })?;
        let (_, catalog) = models(s)?;
        if catalog.models.len() != 1 || catalog.find_model("small").is_none() { return Err("unexpected models"); }
        crate::println!("POOL_NVME_FS_OK sector={bytes} writes={}", WRITES.load(core::sync::atomic::Ordering::Relaxed));
        Ok(())
    }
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
