//! Dedicated early-boot NVMe pool smoke test. Never a production mount.
//! The host supplies a tagged, exact-size disposable namespace and two
//! guard pages. No root/OTA/user task can run in this kernel's test path.

use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use soso_storage_pool::{Policy, Pool, Region, UNIT_BLOCKS};

const PAGES: u64 = 2048;
const SEED: &[u8] = b"SOSO-POOL-QEMU-SEED-v2";
const VERIFY: &[u8] = b"SOSO-POOL-QEMU-VERIFY-v2";
const END: &[u8] = b"SOSO-POOL-QEMU-END-v2";
/// Followed, at byte 64, by the block write at which to stop (0: none).
const FILESYSTEMS: &[u8] = b"SOSO-POOL-QEMU-FS-v2";

struct TestNvme {
    bytes: usize,
    /// Stop for good at this write, so that the host can pull the plug.
    cut: u32,
}

static WRITES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

impl BlockDevice for TestNvme {
    fn block_count(&self) -> u64 { PAGES }
    fn read_block(&mut self, block: u64, out: &mut Block) -> Result<(), BlockError> {
        if block >= PAGES { return Err(BlockError::OutOfRange); }
        super::nvme::read_lba_slot(0, block * (BLOCK_SIZE / self.bytes) as u64, out).map_err(|_| BlockError::Io)
    }
    fn write_block(&mut self, block: u64, data: &Block) -> Result<(), BlockError> {
        // Never allow either guard page to be overwritten.
        if block == 0 || block >= PAGES - 1 { return Err(BlockError::OutOfRange); }
        if WRITES.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1 == self.cut {
            crate::println!("POOL_NVME_FS_CUT write={}", self.cut);
            loop { core::hint::spin_loop(); }
        }
        let per_block = (BLOCK_SIZE / self.bytes) as u64;
        // One sector per command, so that a cut can fall between any two.
        for (i, sector) in data.chunks_exact(self.bytes).enumerate() {
            super::nvme::write_lba_slot(0, block * per_block + i as u64, sector).map_err(|_| BlockError::Io)?;
        }
        Ok(())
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
    // Whole units inside the guards.
    let region = Region::new(TestNvme { bytes, cut }, UNIT_BLOCKS, PAGES - 2 * UNIT_BLOCKS).map_err(|_| "region")?;
    if filesystems {
        let mut pool = Pool::open(region).map_err(|_| "open pool")?;
        return fs::run(&mut pool, bytes);
    }
    let mut pool = if seed {
        let mut p = Pool::format(region).map_err(|_| "format")?;
        for id in [1, 2] { p.create_volume(id, 1024).map_err(|_| "volume")?; }
        p.set_policy(1, Policy { limit: 1024, guarantee: 64 }).map_err(|_| "root reserve")?;
        p.write(1, 0, &[0x73; BLOCK_SIZE]).map_err(|_| "root write")?;
        p.write(1, 100, &[0x29; BLOCK_SIZE]).map_err(|_| "root keep")?;
        p.flush().map_err(|_| "publish")?;
        if p.discard(1, 0, UNIT_BLOCKS) != Ok(UNIT_BLOCKS) { return Err("discard"); }
        p.write(2, 3, &[0x51; BLOCK_SIZE]).map_err(|_| "models write")?;
        p.flush().map_err(|_| "publish")?;
        p
    } else {
        Pool::open(region).map_err(|_| "open pool")?
    };
    let mut buf = [0xff; BLOCK_SIZE];
    for (volume, block, expected) in [(1, 0, 0), (1, 100, 0x29), (1, 101, 0), (2, 2, 0), (2, 3, 0x51)] {
        pool.read(volume, block, &mut buf).map_err(|_| "read volume")?;
        if buf != [expected; BLOCK_SIZE] { return Err("payload mismatch"); }
    }
    let report = pool.check().map_err(|_| "pool check")?;
    if (report.volumes, report.used_units) != (2, 2) { return Err("unexpected contents"); }
    crate::println!("POOL_NVME_{}_OK sector={bytes}", if seed { "SEED" } else { "VERIFY" });
    Ok(())
}

/// A v12 root and a models volume that the host left in the pool. Removing a
/// model must give the root room for a file that did not fit. Whatever the
/// point at which a previous boot was cut, this one finishes the job.
mod fs {
    use super::*;
    use alloc::{vec, vec::Vec};
    use soso_storage_pool::VolumeDevice;
    use sosofs::migration::{RestrictedV12, KERNEL_STREAM_LIMIT};
    use sosofs::permissions::Identity;
    use sosomfs::{Catalog, SingleDev, Sosomfs, Superblock};

    const ROOT: u64 = 1;
    const MODELS: u64 = 2;
    const NEW_BLOCKS: usize = 800;
    const ID: Identity<'static> = Identity { uid: 0, gid: 0, groups: &[] };
    type Result<T> = core::result::Result<T, &'static str>;

    fn models<D: BlockDevice>(s: &mut Pool<D>) -> Result<(Superblock, Catalog)> {
        let dev = s.volume(MODELS).map_err(|_| "models volume")?;
        let mut fs = Sosomfs::mount_checked_single(SingleDev::new(dev), 16).map_err(|_| "mount models")?;
        let catalog = fs.catalog_ref().clone();
        for shard in catalog.models.iter().flat_map(|m| &m.shards) {
            let mut data = vec![0; shard.byte_len as usize];
            fs.read_range_checked(shard, 0, &mut data).map_err(|_| "a listed model is damaged")?;
        }
        Ok((*fs.superblock(), catalog))
    }

    fn root<D: BlockDevice, T>(s: &mut Pool<D>,
        run: impl FnOnce(&mut RestrictedV12<VolumeDevice<'_, D>>) -> Result<T>) -> Result<T> {
        let dev = s.volume(ROOT).map_err(|_| "root volume")?;
        run(&mut RestrictedV12::open_streaming(dev, KERNEL_STREAM_LIMIT).map_err(|_| "mount root")?)
    }

    pub(super) fn run<D: BlockDevice>(s: &mut Pool<D>, bytes: usize) -> Result<()> {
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
            s.flush().map_err(|_| "publish")?;
            root(s, |fs| fs.authorized(ID, 0o022).create("/new", &new, 1, 0o644, false).map_err(|_| "it still does not fit"))?;
        }
        root(s, |fs| {
            fs.verify_integrity(4096).map_err(|_| "root integrity")?;
            let mut view = fs.authorized(ID, 0o022);
            if view.read("/original").map_err(|_| "read original")? != b"root fixture" { return Err("original changed"); }
            if view.read("/new").map_err(|_| "read new")? != new { return Err("new file differs"); }
            Ok(())
        })?;
        s.check().map_err(|_| "pool check")?;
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
