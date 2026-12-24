//! Host-only compatibility tests. No production mount or reclaim contract.
use block_dev::{Block, BlockDevice, BlockError, MemBlockDevice, BLOCK_SIZE};
use soso_storage_pool::{Allocator, Policy};
use soso_storage_pool::commit::{DataIo, DataSession};
use soso_storage_pool::device::{Adapter, Geometry, METADATA_BLOCKS};
use sosofs::builder::{build_image, build_v12_image_with_layers};
use sosofs::layout::ROOT_INODE;
use sosomfs::{ImportSession, SingleDev, Sosomfs};
use sosomodel::{index::{TensorIndex, pack_shard}, manifest::Manifest};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const ROOT: u64 = 1;
const MODELS: u64 = 2;
const ROOT_BLOCKS: u64 = 256;
const MODEL_BLOCKS: u64 = 512;
const DATA_BLOCKS: u64 = 160;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "soso-pool-fs-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create fixture: {e}"),
            }
        }
    }
}
impl Drop for Temp {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

struct Borrowed<'a>(&'a mut MemBlockDevice);
impl BlockDevice for Borrowed<'_> {
    fn block_count(&self) -> u64 { self.0.block_count() }
    fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<(), BlockError> {
        self.0.read_block(lba, buf)
    }
    fn write_block(&mut self, lba: u64, buf: &Block) -> Result<(), BlockError> {
        self.0.write_block(lba, buf)
    }
    fn flush(&mut self) -> Result<(), BlockError> { self.0.flush() }
}

fn init(disk: &mut MemBlockDevice, g: Geometry) -> DataSession<Adapter<Borrowed<'_>>> {
    let mut a = Allocator::new(g.data_start(), g.data_blocks()).unwrap();
    a.create_volume(ROOT, ROOT_BLOCKS).unwrap();
    a.create_volume(MODELS, MODEL_BLOCKS).unwrap();
    a.set_policy(ROOT, Policy { limit: 96, guarantee: 48 }).unwrap();
    a.set_policy(MODELS, Policy { limit: 96, guarantee: 0 }).unwrap();
    let mut adapter = Adapter::new(Borrowed(disk), g).unwrap();
    adapter.initialize_empty(&a).unwrap();
    adapter.open_session().unwrap()
}

fn model_files(name: &str, value: u8) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut manifest = Manifest::tiny(name);
    manifest.prefetch.clear();
    let shard = pack_shard(&vec![value; 5000]);
    (manifest.serialize(), TensorIndex::default().serialize(), shard)
}

fn assert_model<D: DataIo>(session: &mut DataSession<D>, name: &str, expected: &[u8]) {
    let mut fs = Sosomfs::mount_checked_single(SingleDev::new(session.volume(MODELS).unwrap()), 8).unwrap();
    assert_eq!(fs.total_blocks(), MODEL_BLOCKS);
    let path = format!("/models/{name}/shards/data.bin");
    let shard = fs.shard_for_path(&path).unwrap();
    let mut actual = vec![0; expected.len()];
    fs.read_range_checked(&shard, 0, &mut actual).unwrap();
    assert_eq!(actual, expected);
    // Exercise a checked read crossing a logical block boundary.
    let mut across = [0; 31];
    fs.read_range_checked(&shard, BLOCK_SIZE - 12, &mut across).unwrap();
    assert_eq!(across.as_slice(), &expected[BLOCK_SIZE - 12..BLOCK_SIZE + 19]);
}

#[test]
fn legacy_root_and_model_catalog_share_sparse_physical_pool() {
    let root = Temp::new();
    std::fs::write(root.0.join("original"), b"root fixture").unwrap();
    let model = Temp::new();
    std::fs::create_dir(model.0.join("shards")).unwrap();
    let (manifest, index, shard) = model_files("first", 0x37);
    std::fs::write(model.0.join("manifest.som"), manifest).unwrap();
    std::fs::write(model.0.join("index.som"), index).unwrap();
    std::fs::write(model.0.join("shards/data.bin"), &shard).unwrap();

    let mut disk = MemBlockDevice::new(METADATA_BLOCKS + DATA_BLOCKS);
    let g = Geometry::new(0, disk.block_count(), disk.block_count()).unwrap();
    let mut session = init(&mut disk, g);
    {
        let mut dev = session.volume(ROOT).unwrap();
        let stats = build_image(&root.0, &mut dev).unwrap();
        assert_eq!(stats.block_count, ROOT_BLOCKS);
    }
    {
        let mut dev = session.volume(MODELS).unwrap();
        let report = sosomfs::build_from_dir(&mut dev, &model.0, 1).unwrap();
        assert_eq!(report.models, 1);
    }
    assert_model(&mut session, "first", &shard);
    let before = session.snapshot().unwrap();
    assert!(session.space().unwrap().logical_free > 0);
    assert!(ROOT_BLOCKS + MODEL_BLOCKS > DATA_BLOCKS);
    assert!(before.volumes.iter().all(|v| !v.extents.is_empty()));

    {
        let mut fs = sosofs::Sosofs::mount(session.volume(ROOT).unwrap()).unwrap();
        let ino = fs.resolve("/original").unwrap();
        assert_eq!(fs.read_file(ino).unwrap(), b"root fixture");
        fs.create_file(ROOT_INODE, "new", &vec![0x19; 9000], 1).unwrap();
        fs.commit().unwrap();
    }
    assert_model(&mut session, "first", &shard);
    let after_root = session.snapshot().unwrap();
    assert_eq!(before.volumes[1], after_root.volumes[1]);
    drop(session);

    let mut session = Adapter::new(Borrowed(&mut disk), g).unwrap().open_session().unwrap();
    {
        let mut fs = sosofs::Sosofs::mount(session.volume(ROOT).unwrap()).unwrap();
        let ino = fs.resolve("/new").unwrap();
        assert_eq!(fs.read_file(ino).unwrap(), vec![0x19; 9000]);
    }
    assert_model(&mut session, "first", &shard);

    // Successful import only. The existing catalog publication overwrites
    // its logical blocks; per-block pool durability is not a transaction
    // over the entire ImportSession.
    let (sb, catalog) = {
        let fs = Sosomfs::mount_checked_single(SingleDev::new(session.volume(MODELS).unwrap()), 8).unwrap();
        (*fs.superblock(), fs.catalog_ref().clone())
    };
    let (manifest, index, second) = model_files("second", 0x62);
    {
        let mut dev = session.volume(MODELS).unwrap();
        let mut import = ImportSession::begin(sb, catalog, "second").unwrap();
        import.put_file(&mut dev, "manifest.som", &manifest).unwrap();
        import.put_file(&mut dev, "index.som", &index).unwrap();
        import.put_file(&mut dev, "shards/data.bin", &second).unwrap();
        import.commit(&mut dev).unwrap();
    }
    drop(session);
    let mut session = Adapter::new(Borrowed(&mut disk), g).unwrap().open_session().unwrap();
    assert_model(&mut session, "first", &shard);
    assert_model(&mut session, "second", &second);
    {
        let mut fs = sosofs::Sosofs::mount(session.volume(ROOT).unwrap()).unwrap();
        let ino = fs.resolve("/new").unwrap();
        assert_eq!(fs.read_file(ino).unwrap(), vec![0x19; 9000]);
    }
    assert!(session.space().unwrap().logical_free > 0);
}

// Block-addressed crash model for a complete SosoMFS import, with one
// volatile image and one durable image. A failed operation may persist
// a torn prefix or, for flush, all previous writes.
struct ImportCrash {
    working: MemBlockDevice,
    durable: MemBlockDevice,
    step: usize,
    cut: usize,
    persist: bool,
}
impl ImportCrash {
    fn new(disk: &MemBlockDevice, cut: usize, persist: bool) -> Self {
        Self { working: disk.clone(), durable: disk.clone(), step: 0, cut, persist }
    }
    fn fails(&mut self) -> bool {
        self.step += 1;
        self.step == self.cut
    }
}
struct ImportView<'a>(&'a mut ImportCrash);
impl BlockDevice for ImportView<'_> {
    fn block_count(&self) -> u64 { self.0.working.block_count() }
    fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<(), BlockError> {
        self.0.working.read_block(lba, buf)
    }
    fn write_block(&mut self, lba: u64, buf: &Block) -> Result<(), BlockError> {
        if self.0.fails() {
            if self.0.persist {
                let mut old = [0; BLOCK_SIZE];
                self.0.durable.read_block(lba, &mut old)?;
                old[..16].copy_from_slice(&buf[..16]);
                self.0.durable.write_block(lba, &old)?;
            }
            return Err(BlockError::Io);
        }
        self.0.working.write_block(lba, buf)
    }
    fn flush(&mut self) -> Result<(), BlockError> {
        if self.0.fails() {
            if self.0.persist { self.0.durable = self.0.working.clone(); }
            return Err(BlockError::Io);
        }
        self.0.durable = self.0.working.clone();
        Ok(())
    }
}

fn buffered_import<D: DataIo>(
    session: &mut DataSession<D>, name: &str, files: &(Vec<u8>, Vec<u8>, Vec<u8>),
) -> Result<(), sosomfs::ImportError> {
    let (sb, catalog) = {
        let fs = Sosomfs::mount_checked_single(SingleDev::new(session.volume(MODELS).unwrap()), 8).unwrap();
        (*fs.superblock(), fs.catalog_ref().clone())
    };
    let mut dev = session.buffered_volume(MODELS, 64).unwrap();
    let mut import = ImportSession::begin(sb, catalog, name)?;
    import.put_file(&mut dev, "manifest.som", &files.0)?;
    import.put_file(&mut dev, "index.som", &files.1)?;
    import.put_file(&mut dev, "shards/data.bin", &files.2)?;
    // write_image stages the catalog and both superblocks before its
    // single flush. This specific import path is the tested boundary.
    import.commit(&mut dev)?;
    assert_eq!(dev.pending_blocks(), 0);
    Ok(())
}

#[test]
fn buffered_model_import_is_one_generation_and_recovers_at_every_cut() {
    let root = Temp::new();
    std::fs::write(root.0.join("original"), b"root fixture").unwrap();
    let model = Temp::new();
    std::fs::create_dir(model.0.join("shards")).unwrap();
    let first = model_files("first", 0x37);
    std::fs::write(model.0.join("manifest.som"), &first.0).unwrap();
    std::fs::write(model.0.join("index.som"), &first.1).unwrap();
    std::fs::write(model.0.join("shards/data.bin"), &first.2).unwrap();
    let second = model_files("second", 0x62);

    let mut disk = MemBlockDevice::new(METADATA_BLOCKS + DATA_BLOCKS);
    let g = Geometry::new(0, disk.block_count(), disk.block_count()).unwrap();
    let mut s = init(&mut disk, g);
    {
        let mut dev = s.volume(ROOT).unwrap();
        build_image(&root.0, &mut dev).unwrap();
    }
    {
        let mut dev = s.volume(MODELS).unwrap();
        sosomfs::build_from_dir(&mut dev, &model.0, 1).unwrap();
    }
    let generation = s.generation().unwrap();
    drop(s);

    // Discover the actual number of block writes and flushes on a
    // successful import, rather than relying on fixture layout sizes.
    let mut baseline = ImportCrash::new(&disk, usize::MAX, false);
    let mut s = Adapter::new(ImportView(&mut baseline), g).unwrap().open_session().unwrap();
    buffered_import(&mut s, "second", &second).unwrap();
    assert_eq!(s.generation(), Ok(generation + 1));
    assert_model(&mut s, "first", &first.2);
    assert_model(&mut s, "second", &second.2);
    drop(s);
    let operations = baseline.step;
    assert!(operations > 8);

    for cut in 1..=operations {
        for persist in [false, true] {
            let mut image = ImportCrash::new(&disk, cut, persist);
            let mut s = Adapter::new(ImportView(&mut image), g).unwrap().open_session().unwrap();
            assert!(buffered_import(&mut s, "second", &second).is_err());
            drop(s);
            let mut s = Adapter::new(Borrowed(&mut image.durable), g).unwrap().open_session().unwrap();
            let published = cut == operations && persist;
            assert_eq!(s.generation(), Ok(generation + u64::from(published)));
            assert_model(&mut s, "first", &first.2);
            if published {
                assert_model(&mut s, "second", &second.2);
            } else {
                let fs = Sosomfs::mount_checked_single(SingleDev::new(s.volume(MODELS).unwrap()), 8).unwrap();
                assert!(fs.catalog_ref().find_model("second").is_none());
            }
            let mut fs = sosofs::Sosofs::mount(s.volume(ROOT).unwrap()).unwrap();
            let ino = fs.resolve("/original").unwrap();
            assert_eq!(fs.read_file(ino).unwrap(), b"root fixture");
        }
    }
}

#[test]
fn streaming_model_builder_exceeds_ram_batch_limit_and_remounts() {
    // The existing builder already reads source files by segment. This
    // exercises its block-device output without a full-image RAM batch.
    // The synthetic input fixture itself is not a memory benchmark.
    use soso_storage_pool::commit::MAX_BATCH_BLOCKS;
    let model = Temp::new();
    std::fs::create_dir(model.0.join("shards")).unwrap();
    let (manifest, index, _) = model_files("large", 0x37);
    let shard = pack_shard(&vec![0x37; (MAX_BATCH_BLOCKS + 32) * BLOCK_SIZE]);
    std::fs::write(model.0.join("manifest.som"), manifest).unwrap();
    std::fs::write(model.0.join("index.som"), index).unwrap();
    std::fs::write(model.0.join("shards/data.bin"), &shard).unwrap();
    let mut disk = MemBlockDevice::new(METADATA_BLOCKS + 400);
    let g = Geometry::new(0, disk.block_count(), disk.block_count()).unwrap();
    let mut a = Allocator::new(g.data_start(), g.data_blocks()).unwrap();
    a.create_volume(ROOT, ROOT_BLOCKS).unwrap();
    a.create_volume(MODELS, MODEL_BLOCKS).unwrap();
    a.set_policy(ROOT, Policy { limit: 64, guarantee: 48 }).unwrap();
    let mut adapter = Adapter::new(Borrowed(&mut disk), g).unwrap();
    adapter.initialize_empty(&a).unwrap();
    let mut s = adapter.open_session().unwrap();
    {
        let mut dev = s.streaming_volume(MODELS).unwrap();
        let report = sosomfs::build_from_dir(&mut dev, &model.0, 1).unwrap();
        assert_eq!(report.models, 1);
    }
    assert_eq!(s.generation(), Ok(2));
    assert_eq!(s.space().unwrap().reserved_free, 48);
    assert!(s.snapshot().unwrap().volumes[1].extents.len() < 16);
    drop(s);
    let mut s = Adapter::new(Borrowed(&mut disk), g).unwrap().open_session().unwrap();
    assert_model(&mut s, "large", &shard);
    let second = model_files("second", 0x62);
    let (sb, catalog) = {
        let fs = Sosomfs::mount_checked_single(SingleDev::new(s.volume(MODELS).unwrap()), 8).unwrap();
        (*fs.superblock(), fs.catalog_ref().clone())
    };
    {
        let mut dev = s.streaming_volume(MODELS).unwrap();
        let mut import = ImportSession::begin(sb, catalog, "second").unwrap();
        import.put_file(&mut dev, "manifest.som", &second.0).unwrap();
        import.put_file(&mut dev, "index.som", &second.1).unwrap();
        import.put_file(&mut dev, "shards/data.bin", &second.2).unwrap();
        import.commit(&mut dev).unwrap();
    }
    assert_eq!(s.generation(), Ok(3));
    drop(s);
    let mut s = Adapter::new(Borrowed(&mut disk), g).unwrap().open_session().unwrap();
    assert_model(&mut s, "large", &shard);
    assert_model(&mut s, "second", &second.2);
    assert_eq!(s.space().unwrap().reserved_free, 48);
}

#[test]
fn streaming_import_source_exceeds_ram_batch_and_aborts_short_input() {
    use sosomfs::{Catalog, ImportError, Superblock, VolumeDesc};
    use soso_storage_pool::commit::MAX_BATCH_BLOCKS;
    let mut disk = MemBlockDevice::new(METADATA_BLOCKS + 400);
    let g = Geometry::new(0, disk.block_count(), disk.block_count()).unwrap();
    let mut a = Allocator::new(g.data_start(), g.data_blocks()).unwrap();
    a.create_volume(ROOT, ROOT_BLOCKS).unwrap();
    a.create_volume(MODELS, MODEL_BLOCKS).unwrap();
    a.set_policy(ROOT, Policy { limit: 64, guarantee: 48 }).unwrap();
    let mut adapter = Adapter::new(Borrowed(&mut disk), g).unwrap();
    adapter.initialize_empty(&a).unwrap();
    let mut s = adapter.open_session().unwrap();
    let sb = Superblock {
        generation: 1, block_size: BLOCK_SIZE as u32, total_blocks: MODEL_BLOCKS,
        catalog_bucket_count: 1, catalog_bucket_root: 2, data_start: 66,
        volume_count: 1, catalog_blocks: 1,
        volumes: [VolumeDesc { volume_id: 0, device_slot: 0,
            start_lba: 0, block_count: MODEL_BLOCKS }; 16],
    };
    let catalog = Catalog { models: Vec::new() };
    {
        let mut dev = s.streaming_volume(MODELS).unwrap();
        sosomfs::fs::write_image(&mut dev, &catalog, &sb).unwrap();
    }
    let generation = s.generation().unwrap();
    let snapshot = s.snapshot().unwrap();
    let (manifest, index, _) = model_files("large", 0x37);
    let len = (MAX_BATCH_BLOCKS + 32) * BLOCK_SIZE + 17;
    {
        let mut dev = s.streaming_volume(MODELS).unwrap();
        let mut import = ImportSession::begin(sb, catalog.clone(), "large").unwrap();
        import.put_file(&mut dev, "manifest.som", &manifest).unwrap();
        import.put_file(&mut dev, "index.som", &index).unwrap();
        let mut calls = 0;
        assert_eq!(import.put_file_stream(&mut dev, "shards/data.bin", len, |out| {
            calls += 1;
            if calls == 2 { return Err(ImportError::Io); }
            out.fill(0x99);
            Ok(())
        }), Err(ImportError::Io));
        assert!(matches!(import.commit(&mut dev), Err(ImportError::Io)));
        dev.abort().unwrap();
    }
    assert_eq!(s.generation(), Ok(generation));
    assert_eq!(s.snapshot().unwrap(), snapshot);
    {
        let fs = Sosomfs::mount_checked_single(SingleDev::new(s.volume(MODELS).unwrap()), 8).unwrap();
        assert!(fs.catalog_ref().find_model("large").is_none());
    }
    {
        let mut dev = s.streaming_volume(MODELS).unwrap();
        let mut import = ImportSession::begin(sb, catalog, "large").unwrap();
        import.put_file(&mut dev, "manifest.som", &manifest).unwrap();
        import.put_file(&mut dev, "index.som", &index).unwrap();
        // Generate the source incrementally, no full payload allocation.
        let mut offset = 0usize;
        import.put_file_stream(&mut dev, "shards/data.bin", len, |out| {
            assert!(out.len() <= BLOCK_SIZE);
            for b in out { *b = (offset % 251) as u8; offset += 1; }
            Ok(())
        }).unwrap();
        assert_eq!(offset, len);
        import.commit(&mut dev).unwrap();
    }
    assert_eq!(s.generation(), Ok(generation + 1));
    assert_eq!(s.space().unwrap().reserved_free, 48);
    assert!(s.snapshot().unwrap().volumes[1].extents.len() < 16);
    drop(s);
    let mut s = Adapter::new(Borrowed(&mut disk), g).unwrap().open_session().unwrap();
    let mut fs = Sosomfs::mount_checked_single(SingleDev::new(s.volume(MODELS).unwrap()), 8).unwrap();
    let shard = fs.shard_for_path("/models/large/shards/data.bin").unwrap();
    assert_eq!(shard.byte_len, len.div_ceil(BLOCK_SIZE) as u64 * BLOCK_SIZE as u64);
    let mut buf = [0; BLOCK_SIZE];
    for start in [0, BLOCK_SIZE - 7, len - 17] {
        let size = (shard.byte_len as usize - start).min(buf.len());
        fs.read_range_checked(&shard, start, &mut buf[..size]).unwrap();
        for (i, &b) in buf[..size].iter().enumerate() {
            let at = start + i;
            assert_eq!(b, if at < len { (at % 251) as u8 } else { 0 });
        }
    }
}

#[test]
fn pressure_from_disposable_volume_cannot_consume_root_guarantee() {
    // The pressure producer is deliberately NOT a mounted filesystem:
    // discard is still unsafe without an upper-layer lifetime contract.
    const SCRATCH: u64 = 3;
    let root = Temp::new();
    std::fs::write(root.0.join("original"), b"protected").unwrap();
    let mut disk = MemBlockDevice::new(METADATA_BLOCKS + DATA_BLOCKS);
    let g = Geometry::new(0, disk.block_count(), disk.block_count()).unwrap();
    let mut session = init(&mut disk, g);
    {
        let mut dev = session.volume(ROOT).unwrap();
        build_image(&root.0, &mut dev).unwrap();
    }
    let snapshot = session.snapshot().unwrap();
    let mut a = Allocator::restore(g.data_start(), g.data_blocks(), &snapshot).unwrap();
    a.create_volume(SCRATCH, DATA_BLOCKS).unwrap();
    // Leave one shared spare block for pool-level CoW of root metadata.
    let fill = a.shared_free_blocks() - 1;
    // Fill each remaining free run without requiring physical contiguity.
    for lba in 0..fill {
        a.allocate(SCRATCH, lba, 1, 1).unwrap();
    }
    assert_eq!(a.shared_free_blocks(), 1);
    let generation = session.generation().unwrap();
    session.apply(generation, a, &[]).unwrap();
    assert_eq!(session.space().unwrap().immediately_shared, 1);
    session.write(SCRATCH, fill, &[1; BLOCK_SIZE]).unwrap();
    assert_eq!(
        session.write(SCRATCH, fill + 1, &[1; BLOCK_SIZE]),
        Err(soso_storage_pool::commit::CommitError::Allocation(
            soso_storage_pool::Error::ReservedSpace
        ))
    );
    // Root can still allocate a new block against its guarantee.
    // Use a candidate mapping in an unused high LBA rather than modifying
    // a live filesystem's bitmap. It remains a disposable test image.
    session.write(ROOT, ROOT_BLOCKS - 1, &[0x21; BLOCK_SIZE]).unwrap();
    let mut buf = [0; BLOCK_SIZE];
    session.read(ROOT, ROOT_BLOCKS - 1, &mut buf).unwrap();
    assert_eq!(buf, [0x21; BLOCK_SIZE]);
    assert_eq!(session.discard(SCRATCH, 0, fill + 1), Ok(fill + 1));
    assert_eq!(session.space().unwrap().quarantined, fill + 1);
    // Next transaction retires the scratch-owning generation; actual
    // reuse is zero-initialized by the session rather than exposing bytes.
    session.write(ROOT, ROOT_BLOCKS - 2, &[0x22; BLOCK_SIZE]).unwrap();
    assert_eq!(session.space().unwrap().quarantined, 0);
    {
        let mut fs = sosofs::Sosofs::mount(session.volume(ROOT).unwrap()).unwrap();
        let ino = fs.resolve("/original").unwrap();
        assert_eq!(fs.read_file(ino).unwrap(), b"protected");
        fs.create_file(ROOT_INODE, "after-pressure", b"new", 1).unwrap();
        fs.commit().unwrap();
    }
}

#[test]
fn native_v12_builder_and_integrity_check_on_pool_volume() {
    let root = Temp::new();
    std::fs::write(root.0.join("file"), b"v12 fixture").unwrap();
    let mut disk = MemBlockDevice::new(METADATA_BLOCKS + DATA_BLOCKS);
    let g = Geometry::new(0, disk.block_count(), disk.block_count()).unwrap();
    let mut session = init(&mut disk, g);
    {
        let mut dev = session.volume(ROOT).unwrap();
        build_v12_image_with_layers(
            &root.0, &[], &mut dev, &sosofs::policy::ProductionPolicy::default()
        ).unwrap();
        assert!(sosofs::migration::check_v12(dev, 256).is_ok());
    }
    drop(session);
    let mut session = Adapter::new(Borrowed(&mut disk), g).unwrap().open_session().unwrap();
    assert!(sosofs::migration::check_v12(session.volume(ROOT).unwrap(), 256).is_ok());
    let mut buf = [0xff; BLOCK_SIZE];
    session.read(MODELS, 0, &mut buf).unwrap();
    assert_eq!(buf, [0; BLOCK_SIZE]);
}

/// Remove a model and hand its space to the pool, in the three steps whose
/// order matters: forget it, forget it in the older superblock, take it back.
fn remove_and_reclaim<D: DataIo>(session: &mut DataSession<D>, name: &str) -> Result<u64, String> {
    let keep = {
        let (sb, catalog) = {
            let dev = session.volume(MODELS).map_err(|e| format!("{e:?}"))?;
            let fs = Sosomfs::mount_checked_single(SingleDev::new(dev), 8).map_err(|e| format!("{e:?}"))?;
            (*fs.superblock(), fs.catalog_ref().clone())
        };
        let mut dev = session.volume(MODELS).map_err(|e| format!("{e:?}"))?;
        let (sb, catalog) = sosomfs::import::remove_model(&mut dev, &sb, &catalog, name).map_err(|e| format!("{e:?}"))?;
        sosomfs::reclaim::settle(&mut dev, &sb, &catalog).map_err(|e| format!("{e:?}"))?;
        sosomfs::reclaim::live_ranges(&mut dev).map_err(|e| format!("{e:?}"))?
    };
    session.retain_only(MODELS, &keep).map_err(|e| format!("{e:?}"))
}

#[test]
fn space_of_a_removed_model_goes_to_the_root_and_survives_every_cut() {
    let root = Temp::new();
    std::fs::write(root.0.join("original"), b"root fixture").unwrap();
    let model = Temp::new();
    std::fs::create_dir(model.0.join("shards")).unwrap();
    let first = model_files("first", 0x37);
    std::fs::write(model.0.join("manifest.som"), &first.0).unwrap();
    std::fs::write(model.0.join("index.som"), &first.1).unwrap();
    std::fs::write(model.0.join("shards/data.bin"), &first.2).unwrap();
    // Big enough to matter: 40 of the 160 blocks that both volumes share.
    let named = model_files("second", 0x62);
    let second = (named.0, named.1, pack_shard(&vec![0x62; 40 * BLOCK_SIZE]));

    let mut disk = MemBlockDevice::new(METADATA_BLOCKS + DATA_BLOCKS);
    let g = Geometry::new(0, disk.block_count(), disk.block_count()).unwrap();
    let mut s = init(&mut disk, g);
    build_image(&root.0, &mut s.volume(ROOT).unwrap()).unwrap();
    sosomfs::build_from_dir(&mut s.volume(MODELS).unwrap(), &model.0, 1).unwrap();
    buffered_import(&mut s, "second", &second).unwrap();
    // The root may take whatever is free, and leaves less than the model holds.
    let snapshot = s.snapshot().unwrap();
    let mut a = Allocator::restore(g.data_start(), g.data_blocks(), &snapshot).unwrap();
    a.set_policy(ROOT, Policy { limit: ROOT_BLOCKS, guarantee: 0 }).unwrap();
    let mut filled = 0;
    while a.shared_free_blocks() > 20 {
        a.allocate(ROOT, ROOT_BLOCKS - 1 - filled, 1, 1).unwrap();
        filled += 1;
    }
    let generation = s.generation().unwrap();
    s.apply(generation, a, &[]).unwrap();
    let before = s.space().unwrap().logical_free;
    drop(s);

    let mut baseline = ImportCrash::new(&disk, usize::MAX, false);
    let mut s = Adapter::new(ImportView(&mut baseline), g).unwrap().open_session().unwrap();
    let freed = remove_and_reclaim(&mut s, "second").unwrap();
    assert!(freed >= 40, "{freed}");
    assert!(s.space().unwrap().logical_free >= before + 40);
    assert_model(&mut s, "first", &first.2);
    // Root blocks that did not fit before, zeroed: none of the model shows.
    for i in 0..30 {
        let at = ROOT_BLOCKS - 1 - filled - i;
        s.write(ROOT, at, &[0x44; BLOCK_SIZE]).unwrap();
    }
    assert_eq!(s.retain_only(MODELS, &[(0, 2), (1, 3)]),
        Err(soso_storage_pool::commit::CommitError::Allocation(soso_storage_pool::Error::InvalidRange)));
    assert_model(&mut s, "first", &first.2);
    drop(s);

    let mut whole = ImportCrash::new(&disk, usize::MAX, false);
    let mut s = Adapter::new(ImportView(&mut whole), g).unwrap().open_session().unwrap();
    remove_and_reclaim(&mut s, "second").unwrap();
    drop(s);
    let mut kept = 0;
    for cut in 1..=whole.step {
        for persist in [false, true] {
            let mut image = ImportCrash::new(&disk, cut, persist);
            let mut s = Adapter::new(ImportView(&mut image), g).unwrap().open_session().unwrap();
            assert!(remove_and_reclaim(&mut s, "second").is_err());
            drop(s);
            let mut s = Adapter::new(Borrowed(&mut image.durable), g).unwrap().open_session().unwrap();
            assert_model(&mut s, "first", &first.2);
            let still = {
                let fs = Sosomfs::mount_checked_single(SingleDev::new(s.volume(MODELS).unwrap()), 8).unwrap();
                fs.catalog_ref().find_model("second").is_some()
            };
            if still {
                // Listed means whole, however late the cut.
                assert_model(&mut s, "second", &second.2);
                assert!(remove_and_reclaim(&mut s, "second").unwrap() >= 40);
                kept += 1;
            } else {
                // Forgotten but not taken back yet: doing it again is enough.
                let (sb, catalog) = {
                    let fs = Sosomfs::mount_checked_single(SingleDev::new(s.volume(MODELS).unwrap()), 8).unwrap();
                    (*fs.superblock(), fs.catalog_ref().clone())
                };
                let mut dev = s.volume(MODELS).unwrap();
                sosomfs::reclaim::settle(&mut dev, &sb, &catalog).unwrap();
                let keep = sosomfs::reclaim::live_ranges(&mut dev).unwrap();
                s.retain_only(MODELS, &keep).unwrap();
            }
            assert!(s.space().unwrap().logical_free >= before + 40);
            assert_model(&mut s, "first", &first.2);
            let mut fs = sosofs::Sosofs::mount(s.volume(ROOT).unwrap()).unwrap();
            let ino = fs.resolve("/original").unwrap();
            assert_eq!(fs.read_file(ino).unwrap(), b"root fixture");
        }
    }
    assert!(kept > 0);
}

/// Both formats of the root, with a file whose removal must free pool space.
#[test]
fn space_of_a_removed_file_goes_back_to_the_pool() {
    for v12 in [false, true] {
        let root = Temp::new();
        std::fs::write(root.0.join("original"), b"root fixture").unwrap();
        std::fs::write(root.0.join("big"), vec![0x55; 40 * BLOCK_SIZE]).unwrap();
        let mut disk = MemBlockDevice::new(METADATA_BLOCKS + DATA_BLOCKS);
        let g = Geometry::new(0, disk.block_count(), disk.block_count()).unwrap();
        let mut s = init(&mut disk, g);
        if v12 {
            build_v12_image_with_layers(&root.0, &[], &mut s.volume(ROOT).unwrap(),
                &sosofs::policy::ProductionPolicy::default()).unwrap();
        } else {
            build_image(&root.0, &mut s.volume(ROOT).unwrap()).unwrap();
        }
        let trim = |s: &mut DataSession<Adapter<Borrowed<'_>>>| {
            let keep = sosofs::live::live_ranges(&mut s.volume(ROOT).unwrap()).unwrap();
            s.retain_only(ROOT, &keep).unwrap()
        };
        trim(&mut s);
        let before = s.space().unwrap().logical_free;
        // Two commits: the first forgets the file, the second the generation
        // that still had it.
        for (step, name) in ["big", "after"].into_iter().enumerate() {
            if v12 {
                let id = sosofs::permissions::Identity { uid: 0, gid: 0, groups: &[] };
                let mut fs = sosofs::migration::RestrictedV12::open(s.volume(ROOT).unwrap(), 256).unwrap();
                let mut view = fs.authorized(id, 0o022);
                if step == 0 { view.unlink_file("/big").unwrap(); }
                else { view.create("/after", b"x", 1, 0o644, false).unwrap(); }
            } else {
                let mut fs = sosofs::Sosofs::mount(s.volume(ROOT).unwrap()).unwrap();
                if step == 0 { fs.unlink(ROOT_INODE, name).unwrap(); }
                else { fs.create_file(ROOT_INODE, name, b"x", 1).unwrap(); }
                fs.commit().unwrap();
            }
            let freed = trim(&mut s);
            // The second commit may already have used some of them.
            assert_eq!(freed >= 30, step == 1, "v12={v12} step={step} freed={freed}");
        }
        assert!(s.space().unwrap().logical_free >= before + 30);
        drop(s);
        let mut s = Adapter::new(Borrowed(&mut disk), g).unwrap().open_session().unwrap();
        if v12 {
            assert!(sosofs::migration::check_v12(s.volume(ROOT).unwrap(), 256).is_ok());
        } else {
            let mut fs = sosofs::Sosofs::mount(s.volume(ROOT).unwrap()).unwrap();
            let ino = fs.resolve("/original").unwrap();
            assert_eq!(fs.read_file(ino).unwrap(), b"root fixture");
        }
    }
}
