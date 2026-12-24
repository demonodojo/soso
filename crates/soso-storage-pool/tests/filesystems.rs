//! The real filesystems on volumes of one pool.
use block_dev::{Block, BlockDevice, BlockError, MemBlockDevice, BLOCK_SIZE};
use soso_storage_pool::{Error, Policy, Pool, UNIT_BLOCKS};
use sosofs::builder::{build_image, build_v12_image_with_layers};
use sosofs::layout::ROOT_INODE;
use sosomfs::{ImportSession, SingleDev, Sosomfs};
use sosomodel::{index::{pack_shard, TensorIndex}, manifest::Manifest};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const ROOT: u64 = 1;
const MODELS: u64 = 2;
/// Both volumes believe they have the whole disk.
const CAPACITY: u64 = 2048;
const BIG: usize = 400;
const ID: sosofs::permissions::Identity<'static> = sosofs::permissions::Identity { uid: 0, gid: 0, groups: &[] };

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!("soso-pool-fs-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

/// Two copies of a disk: what the guest sees and what a power cut leaves. The
/// operation number `cut` fails, and may still have reached the disk.
struct Disk { working: MemBlockDevice, durable: MemBlockDevice, step: usize, cut: usize, persist: bool }
impl Disk {
    fn new(disk: &MemBlockDevice, cut: usize, persist: bool) -> Self {
        Self { working: disk.clone(), durable: disk.clone(), step: 0, cut, persist }
    }
    fn fails(&mut self) -> bool { self.step += 1; self.step >= self.cut }
}
impl BlockDevice for Disk {
    fn block_count(&self) -> u64 { self.working.block_count() }
    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> { self.working.read_block(b, out) }
    fn write_block(&mut self, b: u64, data: &Block) -> Result<(), BlockError> {
        if self.fails() {
            if self.persist && self.step == self.cut { self.durable.write_block(b, data)?; }
            return Err(BlockError::Io);
        }
        self.working.write_block(b, data)
    }
    fn flush(&mut self) -> Result<(), BlockError> {
        if self.fails() {
            if self.persist && self.step == self.cut { self.durable = self.working.clone(); }
            return Err(BlockError::Io);
        }
        self.durable = self.working.clone();
        Ok(())
    }
}

fn pool<D: BlockDevice>(disk: D) -> Pool<D> {
    let mut p = Pool::format(disk).unwrap();
    for id in [ROOT, MODELS] { p.create_volume(id, CAPACITY).unwrap(); }
    p.set_policy(ROOT, Policy { limit: CAPACITY, guarantee: 64 }).unwrap();
    p.flush().unwrap();
    p
}

fn model(name: &str, blocks: usize) -> [(&'static str, Vec<u8>); 3] {
    let mut manifest = Manifest::tiny(name);
    manifest.prefetch.clear();
    [("manifest.som", manifest.serialize()), ("index.som", TensorIndex::default().serialize()),
        ("shards/data.bin", pack_shard(&vec![name.as_bytes()[0]; blocks * BLOCK_SIZE - 100]))]
}

/// Names of the models, after reading each one whole.
fn models<D: BlockDevice>(p: &mut Pool<D>) -> Vec<String> {
    let mut fs = Sosomfs::mount_checked_single(SingleDev::new(p.volume(MODELS).unwrap()), 8).unwrap();
    let catalog = fs.catalog_ref().clone();
    for m in &catalog.models {
        for s in &m.shards {
            let mut data = vec![0; s.byte_len as usize];
            fs.read_range_checked(s, 0, &mut data).unwrap();
            if s.rel_path == "shards/data.bin" { assert_eq!(data[data.len() - 200], m.name.as_bytes()[0]); }
        }
    }
    catalog.models.iter().map(|m| m.name.clone()).collect()
}

fn catalog<D: BlockDevice>(p: &mut Pool<D>) -> Result<(sosomfs::Superblock, sosomfs::Catalog), String> {
    let dev = p.volume(MODELS).map_err(|e| format!("{e:?}"))?;
    let fs = Sosomfs::mount_checked_single(SingleDev::new(dev), 8).map_err(|e| format!("{e:?}"))?;
    Ok((*fs.superblock(), fs.catalog_ref().clone()))
}

fn import<D: BlockDevice>(p: &mut Pool<D>, name: &str, blocks: usize) -> Result<(), String> {
    let (sb, catalog) = catalog(p)?;
    let mut dev = p.volume(MODELS).map_err(|e| format!("{e:?}"))?;
    let mut session = ImportSession::begin(sb, catalog, name).map_err(|e| format!("{e:?}"))?;
    for (path, data) in model(name, blocks) { session.put_file(&mut dev, path, &data).map_err(|e| format!("{e:?}"))?; }
    session.commit_atomic(&mut dev).map(|_| ()).map_err(|e| format!("{e:?}"))
}

/// The three steps whose order matters: forget the model, forget it in the
/// older superblock too, take its space back.
fn remove<D: BlockDevice>(p: &mut Pool<D>, name: &str) -> Result<u64, String> {
    let (mut sb, mut list) = catalog(p)?;
    let mut dev = p.volume(MODELS).map_err(|e| format!("{e:?}"))?;
    if list.find_model(name).is_some() {
        (sb, list) = sosomfs::import::remove_model(&mut dev, &sb, &list, name).map_err(|e| format!("{e:?}"))?;
    }
    sosomfs::reclaim::settle(&mut dev, &sb, &list).map_err(|e| format!("{e:?}"))?;
    let keep = sosomfs::reclaim::live_ranges(&mut dev).map_err(|e| format!("{e:?}"))?;
    let freed = p.retain_only(MODELS, &keep).map_err(|e| format!("{e:?}"))?;
    p.flush().map_err(|e| format!("{e:?}"))?;
    Ok(freed)
}

fn trim_root<D: BlockDevice>(p: &mut Pool<D>) -> u64 {
    let keep = sosofs::live::live_ranges(&mut p.volume(ROOT).unwrap()).unwrap();
    let freed = p.retain_only(ROOT, &keep).unwrap();
    p.flush().unwrap();
    freed
}

/// A root of either format with `files`, and a small model.
fn prepared(v12: bool, files: &[(&str, usize)]) -> MemBlockDevice {
    let (root, small) = (Temp::new(), Temp::new());
    std::fs::write(root.0.join("original"), b"root fixture").unwrap();
    for (name, blocks) in files { std::fs::write(root.0.join(name), vec![7; blocks * BLOCK_SIZE]).unwrap(); }
    std::fs::create_dir(small.0.join("shards")).unwrap();
    for (path, data) in model("small", 2) { std::fs::write(small.0.join(path), data).unwrap(); }
    let mut p = pool(MemBlockDevice::new(1024));
    if v12 {
        build_v12_image_with_layers(&root.0, &[], &mut p.volume(ROOT).unwrap(), &sosofs::policy::ProductionPolicy::default()).unwrap();
    } else {
        build_image(&root.0, &mut p.volume(ROOT).unwrap()).unwrap();
    }
    sosomfs::build_from_dir(&mut p.volume(MODELS).unwrap(), &small.0, 1).unwrap();
    p.flush().unwrap();
    p.check().unwrap();
    p.into_device()
}

fn check_root<D: BlockDevice>(p: &mut Pool<D>, v12: bool) {
    if v12 { sosofs::migration::check_v12(p.volume(ROOT).unwrap(), 4096).unwrap(); return; }
    let mut fs = sosofs::Sosofs::mount(p.volume(ROOT).unwrap()).unwrap();
    let ino = fs.resolve("/original").unwrap();
    assert_eq!(fs.read_file(ino).unwrap(), b"root fixture");
}

fn create<D: BlockDevice>(p: &mut Pool<D>, name: &str, blocks: usize) -> bool {
    let mut fs = sosofs::migration::RestrictedV12::open(p.volume(ROOT).unwrap(), 256).unwrap();
    fs.authorized(ID, 0o022).create(name, &vec![3; blocks * BLOCK_SIZE], 1, 0o644, false).is_ok()
}

/// A full pool is not a broken disk: the filesystem says so, loses nothing and
/// goes on without being mounted again, even to delete.
#[test]
fn a_full_pool_is_reported_as_no_space() {
    let mut p = Pool::open(prepared(true, &[("old", 100)])).unwrap();
    import(&mut p, "big", BIG).unwrap();
    {
        let mut fs = sosofs::migration::RestrictedV12::open(p.volume(ROOT).unwrap(), 256).unwrap();
        let mut view = fs.authorized(ID, 0o022);
        let mut full = None;
        for i in 0..200 {
            if let Err(e) = view.create(&format!("/f{i}"), &vec![3; 20 * BLOCK_SIZE], 1, 0o644, false) { full = Some((i, e)); break; }
        }
        let (count, e) = full.expect("the pool never filled up");
        assert!(count > 0);
        assert!(format!("{e:?}").contains("NoSpace"), "{e:?}");
        for i in 0..count { view.unlink_file(&format!("/f{i}")).unwrap(); }
        view.unlink_file("/old").unwrap();
        for i in 0..count { view.create(&format!("/g{i}"), &vec![4; 20 * BLOCK_SIZE], 1, 0o644, false).unwrap(); }
    }
    p.flush().unwrap();
    let mut p = Pool::open(p.into_device()).unwrap();
    p.check().unwrap();
    check_root(&mut p, true);
    assert_eq!(models(&mut p), ["small", "big"]);
    // An import that does not fit says the same.
    remove(&mut p, "big").unwrap();
    assert_eq!(import(&mut p, "huge", 1000).unwrap_err(), "NoSpace");
    assert_eq!(models(&mut p), ["small"]);
}

#[test]
fn space_of_a_removed_model_goes_to_the_root() {
    let mut p = Pool::open(prepared(true, &[])).unwrap();
    import(&mut p, "big", BIG).unwrap();
    assert_eq!(models(&mut p), ["small", "big"]);
    // The filesystem believes there is room; the pool has none.
    assert!(!create(&mut p, "/new", 400));
    check_root(&mut p, true);
    assert_eq!(models(&mut p), ["small", "big"]);
    assert!(remove(&mut p, "big").unwrap() >= BIG as u64);
    // The attempt that did not fit left blocks that the root does not count.
    assert!(trim_root(&mut p) > 0);
    assert!(create(&mut p, "/new", 400));
    let mut p = Pool::open(p.into_device()).unwrap();
    p.check().unwrap();
    check_root(&mut p, true);
    assert_eq!(models(&mut p), ["small"]);
    assert!(import(&mut p, "big", BIG).is_err());
    assert_eq!(p.retain_only(MODELS, &[(0, 2), (1, 3)]), Err(Error::OutOfRange));
}

/// Every write and flush of importing a model and of removing it.
fn every_cut(run: fn(&mut Pool<Disk>) -> Result<(), String>, base: &MemBlockDevice, part: usize, of: usize) -> (u32, u32) {
    let mut whole = Pool::open(Disk::new(base, usize::MAX, false)).unwrap();
    run(&mut whole).unwrap();
    let steps = whole.into_device().step;
    // How many cuts left the model and how many did not.
    let (mut with, mut without) = (0, 0);
    // The data of the model are hundreds of equal steps: a few will do.
    for cut in (1..=steps).filter(|c| c % of == part).filter(|c| *c < 40 || steps - c < 60 || c % 23 < of) {
        for persist in [false, true] {
            let mut p = Pool::open(Disk::new(base, cut, persist)).unwrap();
            let done = run(&mut p).is_ok();
            assert!(!done || cut >= steps, "step {cut} of {steps} did not fail");
            let mut p = Pool::open(p.into_device().durable).unwrap();
            p.check().unwrap();
            check_root(&mut p, true);
            // Listed means whole: `models` reads them.
            match models(&mut p).len() { 1 => without += 1, 2 => with += 1, n => panic!("{n} models") }
            // Whatever the cut left, doing it again gives the space back.
            remove(&mut p, "big").unwrap();
            assert!(p.usage(MODELS).unwrap().used <= 12 * UNIT_BLOCKS, "{:?}", p.usage(MODELS));
        }
    }
    (with, without)
}

#[test]
fn import_survives_every_cut() {
    let base = prepared(true, &[]);
    let found = std::thread::scope(|s| {
        let parts: Vec<_> = (0..4).map(|part| {
            let base = base.clone();
            s.spawn(move || every_cut(|p| import(p, "big", 100), &base, part, 4))
        }).collect();
        parts.into_iter().map(|p| p.join().unwrap()).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    });
    assert!(found.0 > 0 && found.1 > 0, "{found:?}");
}

#[test]
fn removal_survives_every_cut() {
    let mut p = Pool::open(prepared(true, &[])).unwrap();
    import(&mut p, "big", 100).unwrap();
    let found = every_cut(|p| remove(p, "big").map(|_| ()), &p.into_device(), 0, 1);
    assert!(found.0 > 0 && found.1 > 0, "{found:?}");
}

#[test]
fn space_of_a_removed_file_goes_back_to_the_pool() {
    for v12 in [false, true] {
        let mut p = Pool::open(prepared(v12, &[("big", 200)])).unwrap();
        trim_root(&mut p);
        // Two commits: the first forgets the file, the second the generation
        // that still had it.
        for step in 0..2 {
            if v12 {
                let mut fs = sosofs::migration::RestrictedV12::open(p.volume(ROOT).unwrap(), 256).unwrap();
                let mut view = fs.authorized(ID, 0o022);
                if step == 0 { view.unlink_file("/big").unwrap() } else { view.create("/after", b"x", 1, 0o644, false).unwrap(); }
            } else {
                let mut fs = sosofs::Sosofs::mount(p.volume(ROOT).unwrap()).unwrap();
                if step == 0 { fs.unlink(ROOT_INODE, "big").unwrap(); } else { fs.create_file(ROOT_INODE, "after", b"x", 1).unwrap(); }
                fs.commit().unwrap();
            }
            let freed = trim_root(&mut p);
            assert_eq!(freed >= 160, step == 1, "v12={v12} step={step} freed={freed}");
        }
        let mut p = Pool::open(p.into_device()).unwrap();
        p.check().unwrap();
        check_root(&mut p, v12);
        assert_eq!(models(&mut p), ["small"]);
    }
}

#[derive(Clone)]
struct Shared(std::sync::Arc<std::sync::Mutex<Pool<MemBlockDevice>>>);
impl soso_storage_pool::PoolLock for Shared {
    type Device = MemBlockDevice;
    fn with<R>(&self, run: impl FnOnce(&mut Pool<MemBlockDevice>) -> R) -> R { run(&mut self.0.lock().unwrap()) }
}

/// Root and models mounted at once, each busy with its own work.
#[test]
fn two_filesystems_at_once() {
    use soso_storage_pool::SharedVolume;
    let shared = Shared(std::sync::Arc::new(std::sync::Mutex::new(Pool::open(prepared(true, &[])).unwrap())));
    let root = SharedVolume::new(shared.clone(), ROOT).unwrap();
    let open_models = || SharedVolume::new(shared.clone(), MODELS).unwrap();
    assert!(SharedVolume::new(shared.clone(), 9).is_err());
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut fs = sosofs::migration::RestrictedV12::open(root, 256).unwrap();
            let mut view = fs.authorized(ID, 0o022);
            start.wait();
            for i in 0..60 {
                view.create(&format!("/f{i}"), &vec![i as u8; 9 * BLOCK_SIZE], 1, 0o644, false).unwrap();
                if i >= 5 { view.unlink_file(&format!("/f{}", i - 5)).unwrap(); }
            }
        });
        s.spawn(|| {
            let mut dev = open_models();
            start.wait();
            for i in 0..12 {
                let name = format!("m{i}");
                let fs = Sosomfs::mount_checked_single(SingleDev::new(open_models()), 8).unwrap();
                let (sb, list) = (*fs.superblock(), fs.catalog_ref().clone());
                let mut session = ImportSession::begin(sb, list, &name).unwrap();
                for (path, data) in model(&name, 20) { session.put_file(&mut dev, path, &data).unwrap(); }
                let (sb, list) = session.commit_atomic(&mut dev).unwrap();
                if i < 11 { sosomfs::import::remove_model(&mut dev, &sb, &list, &name).unwrap(); }
            }
        });
    });
    let mut p = Pool::open(shared.0.lock().unwrap_or_else(|e| e.into_inner()).device().clone()).unwrap();
    p.check().unwrap();
    check_root(&mut p, true);
    assert_eq!(models(&mut p), ["small", "m11"]);
    let mut fs = sosofs::migration::RestrictedV12::open(p.volume(ROOT).unwrap(), 256).unwrap();
    let mut view = fs.authorized(ID, 0o022);
    for i in 0..60 { assert_eq!(view.unlink_file(&format!("/f{i}")).is_ok(), i >= 55, "/f{i}"); }
}
