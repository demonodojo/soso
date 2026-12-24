//! Two filesystems sharing a pool, handled by the kernel through its own NVMe
//! driver, with the virtual machine killed in the middle of the work.
use super::*;
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use soso_storage_pool::commit::DataSession;
use soso_storage_pool::device::{Adapter, Geometry};
use soso_storage_pool::{Allocator, Policy};
use sosomfs::{SingleDev, Sosomfs};

const PAGES: u64 = 1024;
const ROOT: u64 = 1;
const MODELS: u64 = 2;

struct Image(Vec<u8>);
impl BlockDevice for &mut Image {
    fn block_count(&self) -> u64 { PAGES }
    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> {
        let at = b as usize * BLOCK_SIZE;
        out.copy_from_slice(self.0.get(at..at + BLOCK_SIZE).ok_or(BlockError::OutOfRange)?);
        Ok(())
    }
    fn write_block(&mut self, b: u64, data: &Block) -> Result<(), BlockError> {
        let at = b as usize * BLOCK_SIZE;
        self.0.get_mut(at..at + BLOCK_SIZE).ok_or(BlockError::OutOfRange)?.copy_from_slice(data);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), BlockError> { Ok(()) }
}
impl Image {
    /// What the guest has to do, and at which of its writes it must stop.
    fn order(&mut self, cut: u32) {
        self.0[..BLOCK_SIZE].fill(0);
        self.0[..20].copy_from_slice(b"SOSO-POOL-QEMU-FS-v1");
        self.0[64..68].copy_from_slice(&cut.to_le_bytes());
    }
    fn session(&mut self) -> DataSession<Adapter<&mut Image>> {
        Adapter::new(self, geometry()).unwrap().open_session().expect("pool after the guest")
    }
}

fn geometry() -> Geometry { Geometry::new(1, PAGES - 2, PAGES).unwrap() }

/// A v12 root and two models, the big one taking most of the pool.
fn seeded(dir: &Path) -> Image {
    let write = |path: PathBuf, data: &[u8]| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    };
    write(dir.join("root/original"), b"root fixture");
    for (name, blocks) in [("small", 2), ("big", 300)] {
        let mut manifest = sosomodel::manifest::Manifest::tiny(name);
        manifest.prefetch.clear();
        let model = dir.join(name);
        write(model.join("manifest.som"), &manifest.serialize());
        write(model.join("index.som"), &sosomodel::index::TensorIndex::default().serialize());
        write(model.join("shards/data.bin"), &sosomodel::index::pack_shard(&vec![0x5a; blocks * BLOCK_SIZE]));
    }
    let mut image = Image(vec![0; PAGES as usize * BLOCK_SIZE]);
    let end = (PAGES as usize - 1) * BLOCK_SIZE;
    image.0[end..end + 21].copy_from_slice(b"SOSO-POOL-QEMU-END-v1");
    let g = geometry();
    let mut a = Allocator::new(g.data_start(), g.data_blocks()).unwrap();
    for id in [ROOT, MODELS] { a.create_volume(id, 480).unwrap(); }
    a.set_policy(ROOT, Policy { limit: 480, guarantee: 32 }).unwrap();
    Adapter::new(&mut image, g).unwrap().initialize_empty(&a).unwrap();
    let mut s = image.session();
    sosofs::builder::build_v12_image_with_layers(&dir.join("root"), &[], &mut s.volume(ROOT).unwrap(),
        &sosofs::policy::ProductionPolicy::default()).expect("v12 root");
    sosomfs::build_from_dirs(&mut s.volume(MODELS).unwrap(), &[&dir.join("small"), &dir.join("big")], 1).expect("models");
    let free = s.space().unwrap().logical_free;
    assert!(free < 200, "the file of the test would fit from the start: {free} free");
    drop(s);
    image
}

/// The same checks as the guest, with the code of the host.
fn check(image: &mut Image) {
    let mut s = image.session();
    sosofs::migration::check_v12(s.volume(ROOT).unwrap(), 4096).expect("root after the guest");
    let fs = Sosomfs::mount_checked_single(SingleDev::new(s.volume(MODELS).unwrap()), 16).expect("models after the guest");
    let names: Vec<_> = fs.catalog_ref().models.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["small"]);
}

pub(super) fn filesystems(boot: &Path, dir: &Path) {
    let work = dir.join("filesystems");
    let mut original = seeded(&work);
    // Boot on `image`; true if the guest finished, false if it stopped to be cut.
    let launch = |name: &str, bytes: usize, image: &mut Image| -> (bool, u32) {
        let path = work.join(format!("{name}.img"));
        std::fs::write(&path, &image.0).unwrap();
        let serial = work.join(format!("{name}.log"));
        let mut qemu = Command::new("qemu-system-x86_64");
        qemu.args(["-machine", "q35", "-cpu", "max", "-m", "1024", "-smp", "2"]);
        crate::apply_qemu_accel(&mut qemu);
        crate::apply_firmware_named(&mut qemu, boot, &format!("OVMF_VARS-pool-fs-{name}.fd"));
        qemu.args(["-drive", &format!("format=raw,file={},snapshot=on", boot.display())])
            .args(["-drive", &format!("format=raw,if=none,id=pool,file={},cache=writeback", path.display())])
            .args(["-device", "nvme,id=poolctl,serial=soso-pool-test-only"])
            .args(["-device", &format!("nvme-ns,bus=poolctl,drive=pool,nsid=1,shared=off,logical_block_size={bytes},physical_block_size={bytes}")])
            .args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"])
            .args(["-serial", &format!("file:{}", serial.display()), "-display", "none", "-no-reboot"])
            .stdout(Stdio::null()).stderr(Stdio::null());
        let mut guest = QemuVivo(qemu.spawn().expect("launch pool filesystems QEMU"));
        let start = Instant::now();
        let log = loop {
            let gone = guest.0.try_wait().unwrap();
            let log = String::from_utf8_lossy(&std::fs::read(&serial).unwrap_or_default()).into_owned();
            if log.contains("POOL_NVME_FS_CUT") { break log; }
            if let Some(status) = gone {
                assert_eq!(status.code(), Some(33), "{name}: see {}", serial.display());
                break log;
            }
            assert!(start.elapsed() < Duration::from_secs(240), "{name}: see {}", serial.display());
            std::thread::sleep(Duration::from_millis(50));
        };
        drop(guest);
        image.0 = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let writes = log.split("writes=").nth(1)
            .map_or(0, |t| t.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap());
        (log.contains("POOL_NVME_FS_OK"), writes)
    };
    for bytes in [512, 4096] {
        original.order(0);
        let mut image = Image(original.0.clone());
        let (done, writes) = launch(&format!("whole-{bytes}"), bytes, &mut image);
        assert!(done && writes > 100, "{done} {writes}");
        check(&mut image);
        // Nothing left to do: a second boot does not change a single byte.
        let after = image.0.clone();
        assert_eq!(launch(&format!("again-{bytes}"), bytes, &mut image), (true, 0));
        assert!(after == image.0, "the second boot wrote to the disk");
        let cuts: Vec<u32> = (0..12).map(|i| 1 + (writes - 2) * i / 11).collect();
        // Independent machines, with a disk each and no network.
        for group in cuts.chunks(4) {
            std::thread::scope(|scope| for &cut in group {
                let (launch, original) = (&launch, &original);
                scope.spawn(move || {
                    let mut image = Image(original.0.clone());
                    image.order(cut);
                    assert!(!launch(&format!("cut-{bytes}-{cut}"), bytes, &mut image).0, "write {cut} was not cut");
                    image.order(0);
                    assert!(launch(&format!("after-{bytes}-{cut}"), bytes, &mut image).0);
                    check(&mut image);
                });
            });
        }
        println!("Pool filesystems, sector {bytes}: whole, idempotent and {} cuts of {writes} writes OK", cuts.len());
    }
}
