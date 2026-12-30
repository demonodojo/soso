//! The whole installation on disks in memory, with the power going out.

use block_dev::{BLOCK_SIZE, Block, BlockDevice, BlockError};
use espfat_core::{FatError, Sectores, Volumen};
use gptdisk::{Guid, NewPart};
use soso_install_core::*;
use sosofs::layout::{InodePermissions, MAGIC_V10};
use sosofs::migration::{OfflineV12, check_v12};
use sosofs::policy::ProductionPolicy;
use std::collections::HashMap;

const GIB: u64 = 2 * 1024 * 1024;
const PAGE: u64 = 8;
const LIMIT: usize = 1 << 20;
const SLOW_WIFI: &str = "ssid=casa\npsk=clave-de-casa\n";

/// Sparse disk with a volatile cache. When the power goes, any subset of the
/// sectors written since the last flush survives.
#[derive(Clone, Default)]
struct Mem {
    sectors: u64,
    now: HashMap<u64, Box<[u8; BLOCK_SIZE]>>,
    durable: HashMap<u64, Box<[u8; BLOCK_SIZE]>>,
    pending: Vec<(u64, Vec<u8>)>,
    cut_at: Option<usize>,
    writes: usize,
    untouchable: Option<Range>,
    rng: u64,
}

fn put(map: &mut HashMap<u64, Box<[u8; BLOCK_SIZE]>>, lba: u64, data: &[u8]) {
    for (i, sec) in data.chunks_exact(SECTOR).enumerate() {
        let at = lba + i as u64;
        let off = (at % PAGE) as usize * SECTOR;
        if sec.iter().all(|&b| b == 0) {
            if let Some(p) = map.get_mut(&(at / PAGE)) {
                p[off..off + SECTOR].fill(0);
            }
        } else {
            map.entry(at / PAGE).or_insert_with(|| Box::new([0; BLOCK_SIZE]))[off..off + SECTOR].copy_from_slice(sec);
        }
    }
}

impl Mem {
    fn new(sectors: u64) -> Self {
        Mem { sectors, rng: 0x9E37_79B9_7F4A_7C15, ..Default::default() }
    }
    fn settle(&mut self) {
        self.durable = self.now.clone();
        self.pending.clear();
        self.writes = 0;
    }
    fn power_on(&mut self) {
        for (lba, data) in std::mem::take(&mut self.pending) {
            for (i, sec) in data.chunks_exact(SECTOR).enumerate() {
                self.rng ^= self.rng << 13;
                self.rng ^= self.rng >> 7;
                self.rng ^= self.rng << 17;
                if self.rng & 1 == 0 {
                    put(&mut self.durable, lba + i as u64, sec);
                }
            }
        }
        self.now = self.durable.clone();
        self.cut_at = None;
        self.writes = 0;
    }
    fn bytes(&mut self, r: Range) -> Vec<u8> {
        let mut out = vec![0; r.sectors() as usize * SECTOR];
        for (i, part) in out.chunks_mut(CHUNK).enumerate() {
            self.read(r.first + (i * CHUNK / SECTOR) as u64, part).unwrap();
        }
        out
    }
}

impl Disk for Mem {
    fn sectors(&self) -> u64 {
        self.sectors
    }
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), IoError> {
        assert!(buf.len() <= CHUNK && buf.len() % SECTOR == 0 && !buf.is_empty());
        if self.cut_at.is_some_and(|n| self.writes >= n) || lba + (buf.len() / SECTOR) as u64 > self.sectors {
            return Err(IoError);
        }
        for (i, sec) in buf.chunks_exact_mut(SECTOR).enumerate() {
            let at = lba + i as u64;
            let off = (at % PAGE) as usize * SECTOR;
            match self.now.get(&(at / PAGE)) {
                Some(p) => sec.copy_from_slice(&p[off..off + SECTOR]),
                None => sec.fill(0),
            }
        }
        Ok(())
    }
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), IoError> {
        assert!(buf.len() <= CHUNK && buf.len() % SECTOR == 0 && !buf.is_empty());
        let end = lba + (buf.len() / SECTOR) as u64;
        assert!(end <= self.sectors, "write past the end");
        if let Some(r) = self.untouchable {
            assert!(end <= r.first || lba > r.last, "write to the kept models at {lba}");
        }
        if self.cut_at.is_some_and(|n| self.writes >= n) {
            return Err(IoError);
        }
        self.writes += 1;
        put(&mut self.now, lba, buf);
        self.pending.push((lba, buf.to_vec()));
        Ok(())
    }
    fn flush(&mut self) -> Result<(), IoError> {
        if self.cut_at.is_some_and(|n| self.writes >= n) {
            return Err(IoError);
        }
        for (lba, data) in std::mem::take(&mut self.pending) {
            put(&mut self.durable, lba, &data);
        }
        Ok(())
    }
}

struct Part<'a>(&'a mut Mem, Range);

impl BlockDevice for Part<'_> {
    fn block_count(&self) -> u64 {
        self.1.sectors() / PAGE
    }
    fn read_block(&mut self, b: u64, buf: &mut Block) -> Result<(), BlockError> {
        self.0.read(self.1.first + b * PAGE, buf).map_err(|_| BlockError::Io)
    }
    fn write_block(&mut self, b: u64, buf: &Block) -> Result<(), BlockError> {
        self.0.write(self.1.first + b * PAGE, buf).map_err(|_| BlockError::Io)
    }
    fn flush(&mut self) -> Result<(), BlockError> {
        self.0.flush().map_err(|_| BlockError::Io)
    }
}

impl Sectores for Part<'_> {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FatError> {
        self.0.read(self.1.first + lba, buf).map_err(|_| FatError::Io)
    }
    fn escribir(&mut self, lba: u64, buf: &[u8]) -> Result<(), FatError> {
        self.0.write(self.1.first + lba, buf).map_err(|_| FatError::Io)
    }
}

fn guid(n: u8) -> Guid {
    Guid([n; 16])
}

fn table(disk: &mut Mem, parts: [Range; 3]) {
    let esp = Guid::parse(gptdisk::T_ESP).unwrap();
    let linux = Guid::parse(gptdisk::T_LINUX).unwrap();
    let kinds = [esp, linux, linux];
    let new: Vec<_> = (0..3)
        .map(|i| {
            let r = parts[i];
            Some(NewPart { kind: kinds[i], unique: guid(i as u8 + 1), first: r.first, last: r.last, name: "x" })
        })
        .collect();
    let mut entries = vec![0; gptdisk::NEW_ENTRIES_BYTES];
    let (hdr, plan) = gptdisk::new_table(disk.sectors, guid(9), &new, &mut entries).unwrap();
    disk.write(plan.primary_entries_lba, &entries).unwrap();
    disk.write(1, &gptdisk::render_primary(&hdr, &entries, &plan)).unwrap();
    disk.write(plan.backup_entries_lba, &entries).unwrap();
    disk.write(plan.backup_header_lba, &gptdisk::render_backup(&hdr, &entries, &plan)).unwrap();
}

fn file(vol: &mut Volumen<Part>, dir: u32, name: &[u8; 11], long: Option<&str>, data: &[u8]) {
    let slot = vol.crear(dir, name, long, data.len() as u32).unwrap();
    let mut padded = data.to_vec();
    padded.resize(data.len().next_multiple_of(SECTOR), 0);
    for (i, part) in padded.chunks(CHUNK).enumerate() {
        vol.dispositivo().escribir(slot.data_lba + (i * CHUNK / SECTOR) as u64, part).unwrap();
    }
}

fn pattern(len: usize, seed: u32) -> Vec<u8> {
    (0..len as u32).map(|i| (i.wrapping_mul(2_654_435_761).wrapping_add(seed) >> 13) as u8).collect()
}

/// A models partition with one shard; `fill` tells one from another.
fn models(disk: &mut Mem, part: Range, fill: u8) {
    use sosomfs::*;
    let mut dev = Part(disk, part);
    let volume = VolumeDesc { volume_id: 0, device_slot: 0, start_lba: 0, block_count: 128 };
    let sb = Superblock {
        generation: 1, block_size: 4096, total_blocks: 128, catalog_bucket_count: 1, catalog_bucket_root: 2,
        data_start: 66, volume_count: 1, catalog_blocks: 1, volumes: [volume; 16],
    };
    let extent = Extent { volume_id: 0, start_lba: 66, block_count: 2, segment_crc32c: 0, stripe_width: 0, stripe_index: 0 };
    let shard = ShardEntry {
        rel_path: "shards/test".into(), byte_len: 8192, extents: vec![extent], prefetch_next_lba: 0, prefetch_bytes: 0,
        cache_policy: CACHE_NORMAL, align_requirement: ALIGN_PAGE_4K, flags: 0, shard_crc32c: 0,
    };
    let model = ModelEntry {
        name: "test".into(), manifest_lba: 0, manifest_blocks: 0, index_lba: 0, index_blocks: 0, shards: vec![shard],
    };
    sosomfs::fs::write_image(&mut dev, &Catalog { models: vec![model] }, &sb).unwrap();
    for b in [66, 67] {
        dev.write_block(b, &[fill; BLOCK_SIZE]).unwrap();
    }
}

struct Files {
    kernel: Vec<u8>,
    big: Vec<u8>,
}

/// What package-usb-live makes, in small.
fn live() -> (Mem, Files) {
    live_with_root(true)
}

fn live_with_root(v12: bool) -> (Mem, Files) {
    let mut disk = Mem::new(4 * GIB);
    let esp = Range { first: 2048, last: 2048 + GIB / 2 - 1 };
    let root = Range { first: esp.last + 1, last: esp.last + GIB / 4 };
    let extra = Range { first: root.last + 1, last: root.last + GIB / 4 };
    table(&mut disk, [esp, root, extra]);
    let files = Files { kernel: pattern(3 * CHUNK + 777, 1), big: pattern(5 * 1024 * 1024 + 13, 2) };

    let mut vol = Volumen::formatear(Part(&mut disk, esp), esp.sectors() as u32, 2048, 7).unwrap();
    let top = vol.raiz();
    file(&mut vol, top, KERNEL_SHORT, Some(KERNEL_LONG), &files.kernel);
    file(&mut vol, top, b"SOSOHASHTXT", None, &[b'h'; 4096]);
    file(&mut vol, top, b"SOSOWIFITXT", None, &{
        let mut w = b"ssid=live\npsk=clave-del-live\n".to_vec();
        w.resize(4096, b'\n');
        w
    });
    let efi = vol.crear_directorio(top, b"EFI        ").unwrap();
    let boot = vol.crear_directorio(efi, b"BOOT       ").unwrap();
    file(&mut vol, boot, b"BOOTX64 EFI", None, b"MZ shim");
    file(&mut vol, boot, b"BOOTSOSOEFI", None, &pattern(70_000, 3));

    let dir = tree("live");
    let w = |p: &str, d: &[u8]| std::fs::write(dir.join(p), d).unwrap();
    for d in ["bin", "etc", "lib/soso", "home", "var/log", "var/lib/soso-update/x", "tmp"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    w("bin/init", b"\x7fELF init");
    w("bin/empty", b"");
    w("lib/soso/big", &files.big);
    w("etc/soso-release", b"version=0.5.2\n");
    w("etc/authorized_key", &[5; 32]);
    w("etc/ssh_host_key", &[6; 32]);
    w("etc/ssh_id", b"private");
    w("etc/soso-live.bytes", b"123");
    w("etc/wifi.conf", b"ssid=ajena\n");
    w("var/log/kernel.log", b"ruido");
    w("var/lib/soso-update/x/y", b"historial");
    std::os::unix::fs::symlink("init", dir.join("bin/enlace")).unwrap();
    if v12 {
        sosofs::builder::build_v12_image_with_layers(&dir, &[], &mut Part(&mut disk, root), &ProductionPolicy::default()).unwrap();
    } else {
        sosofs::builder::build_image(&dir, &mut Part(&mut disk, root)).unwrap();
    }
    std::fs::remove_dir_all(&dir).unwrap();
    models(&mut disk, extra, 0x11);
    disk.settle();
    (disk, files)
}

fn tree(tag: &str) -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("soso-install-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The ROG: v12 with models, and a boot partition whose root directory holds
/// garbage. The networks can only come from the root.
fn damaged_v12() -> (Mem, Range) {
    let mut disk = Mem::new(8 * GIB);
    let esp = Range { first: 34, last: 34 + 600_000 - 1 };
    let root = Range { first: 600_040, last: 600_040 + GIB / 8 - 1 };
    let kept = Range { first: 3 * GIB + 40, last: 4 * GIB };
    table(&mut disk, [esp, root, kept]);
    let vol = Volumen::formatear(Part(&mut disk, esp), esp.sectors() as u32, 34, 7).unwrap();
    let dir_lba = vol.params().cluster_to_lba(vol.raiz()).unwrap();
    drop(vol);
    disk.write(esp.first + dir_lba, &[0xA5; BLOCK_SIZE]).unwrap();
    let dir = tree("rog");
    std::fs::create_dir_all(dir.join("etc")).unwrap();
    std::fs::write(dir.join("etc/wifi.conf"), SLOW_WIFI).unwrap();
    std::fs::write(dir.join("etc/soso-release"), "version=0.5.1\n").unwrap();
    sosofs::builder::build_v12_image_with_layers(&dir, &[], &mut Part(&mut disk, root), &ProductionPolicy::default()).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    models(&mut disk, kept, 0x77);
    disk.settle();
    (disk, kept)
}

/// What `SYS_DISK_RETIRE` does.
fn retire(disk: &mut Mem, note: &str) {
    let mut sec = [0; SECTOR];
    disk.read(2, &mut sec).unwrap();
    let first = u64::from_le_bytes(sec[160..168].try_into().unwrap());
    let mut both = vec![0; 2 * BLOCK_SIZE];
    for sb in both.chunks_exact_mut(BLOCK_SIZE) {
        sb[..8].copy_from_slice(&MAGIC_V10);
    }
    both[FENCE_NOTE..][..note.len()].copy_from_slice(note.as_bytes());
    disk.write(first, &both).unwrap();
    disk.flush().unwrap();
}

fn personal(wifi: String) -> Personal {
    Personal { seed: 42, host_key: [0xA1; 32], host_mldsa: [0xB2; 32], wifi, date: "2026-12-28T00:00:00Z".into(), now: 1_798_000_000 }
}

struct Run {
    layout: Layout,
    result: Result<Installed, Failure>,
}

/// As soso-install does it, permission aside.
fn run(live: &mut Mem, disk: &mut Mem) -> Run {
    let before = inspect(disk);
    let from = source(live).unwrap();
    let layout = plan(disk.sectors, from.root_used_sectors, before.models, from.models.unwrap().sectors()).unwrap();
    let nets = wifi(&wifi_in_esp(live, from.esp), &before.wifi);
    if matches!(before.state, State::V12 | State::Converting) {
        retire(disk, &nets);
    }
    disk.untouchable = layout.models.filter(|_| layout.keep_models);
    let result = install(live, &from, disk, &layout, &personal(nets), &mut |_, _, _| {});
    Run { layout, result }
}

fn check(disk: &mut Mem, run: &Run, files: &Files, networks: &str) {
    let layout = &run.layout;
    let done = run.result.as_ref().unwrap();
    assert_eq!(inspect(disk).state, State::V12);
    assert_eq!(check_v12(Part(disk, layout.root), LIMIT).unwrap().unreferenced_blocks, 0);
    {
        let mut v12 = OfflineV12::open(Part(disk, layout.root), LIMIT).unwrap();
        let fs = v12.fs();
        let mut read = |p: &str| {
            let ino = fs.resolve(p).unwrap();
            fs.read_file(ino).unwrap()
        };
        assert_eq!(read("/lib/soso/big"), files.big);
        assert_eq!(read("/bin/init"), b"\x7fELF init");
        assert_eq!(read("/bin/empty"), b"");
        assert_eq!(read("/etc/ssh_host_key"), [0xA1; 32]);
        assert_eq!(read("/etc/ssh_host_mldsa"), [0xB2; 32]);
        assert_eq!(read("/etc/authorized_key"), [5; 32]);
        let link = fs.resolve("/bin/enlace").unwrap();
        assert_eq!(fs.readlink(link).unwrap(), "init");
        for gone in ["/etc/soso-live.bytes", "/etc/wifi.conf", "/etc/ssh_id", "/var/log/kernel.log", "/var/lib/soso-update"] {
            assert!(fs.resolve(gone).is_err(), "{gone}");
        }
        for (path, mode) in [("/bin/init", 0o755), ("/etc/ssh_host_key", 0o600), ("/etc/ssh_host_mldsa", 0o600), ("/var/log", 0o755)] {
            let ino = fs.resolve(path).unwrap();
            assert_eq!(fs.inode_permissions(ino).unwrap(), InodePermissions { uid: 0, gid: 0, mode }, "{path}");
        }
    }
    let mut vol = Volumen::abrir(Part(disk, layout.esp)).unwrap();
    let mut buf = vec![0; CHUNK];
    let mut read = |dir: &[[u8; 8]], n: &[u8; 8], e: &[u8; 3]| {
        let mut out = Vec::new();
        vol.leer_en(dir, n, e, &mut buf, &mut |_, d| Ok(out.extend_from_slice(d))).unwrap();
        out
    };
    assert_eq!(read(&[], b"KERNEL~1", b"   "), files.kernel);
    let boot = [*b"EFI     ", *b"BOOT    "];
    assert_eq!(read(&boot, b"BOOTX64 ", b"EFI"), b"MZ shim");
    assert_eq!(read(&boot, b"BOOTSOSO", b"EFI"), pattern(70_000, 3));
    let saved = String::from_utf8(read(&[], b"SOSOWIFI", b"TXT")).unwrap();
    assert_eq!(saved.trim_end(), networks.trim_end());
    let mode = read(&[], b"SOSOMODE", b"TXT");
    let id = soso_update_core::identity::resolver(Some(&mode), &format!("{}", done.esp_guid));
    assert!(id.puede_retirar_fatlog());
    // The long name, as the firmware sees it: one entry before the short one.
    let mut dir = [0; SECTOR];
    let lba = vol.params().cluster_to_lba(vol.raiz()).unwrap();
    let kernel = (0..PAGE)
        .find_map(|s| {
            vol.dispositivo().leer(lba + s, &mut dir).unwrap();
            dir.chunks(32).position(|e| &e[..11] == KERNEL_SHORT).map(|i| dir[(i - 1) * 32..i * 32].to_vec())
        })
        .unwrap();
    let units = (1..11).step_by(2).chain((14..26).step_by(2)).chain((28..32).step_by(2));
    assert_eq!(units.map(|i| kernel[i] as char).collect::<String>(), KERNEL_LONG);
}

#[test]
fn an_empty_disk_gets_v12_with_the_models_of_the_live() {
    let (mut live, files) = live();
    let mut disk = Mem::new(8 * GIB);
    assert_eq!(inspect(&mut disk).state, State::Other);
    let r = run(&mut live, &mut disk);
    assert!(!r.layout.keep_models);
    check(&mut disk, &r, &files, "ssid=live\npsk=clave-del-live\n");
    let from = source(&mut live).unwrap().models.unwrap();
    let to = Range { first: r.layout.models.unwrap().first, last: r.layout.models.unwrap().first + from.sectors() - 1 };
    assert_eq!(disk.bytes(to), live.bytes(from));

    // Again from a live without networks: they come from the boot partition.
    let esp = source(&mut live).unwrap().esp;
    let at = {
        let mut vol = Volumen::abrir(Part(&mut live, esp)).unwrap();
        vol.localizar(b"SOSOWIFI", b"TXT", 4096).unwrap().data_lba
    };
    Part(&mut live, esp).escribir(at, &[b'\n'; 4096]).unwrap();
    let again = run(&mut live, &mut disk);
    assert_eq!(again.layout, Layout { keep_models: true, ..r.layout });
    check(&mut disk, &again, &files, "ssid=live\npsk=clave-del-live\n");
}

/// The live of the profiles whose kernel has no v12 root.
#[test]
fn a_v11_live_installs_the_same() {
    let (mut live, files) = live_with_root(false);
    let mut disk = Mem::new(8 * GIB);
    let r = run(&mut live, &mut disk);
    check(&mut disk, &r, &files, "ssid=live\npsk=clave-del-live\n");
}

#[test]
fn a_damaged_v12_is_replaced_and_keeps_models_and_networks() {
    let (mut live, files) = live();
    let (mut disk, kept) = damaged_v12();
    let before = inspect(&mut disk);
    assert_eq!((before.state, before.models), (State::V12, Some(kept)));
    let models = disk.bytes(Range { first: kept.first, last: kept.first + 8191 });
    let r = run(&mut live, &mut disk);
    assert_eq!(r.layout.models, Some(kept));
    check(&mut disk, &r, &files, &format!("ssid=live\npsk=clave-del-live\n{SLOW_WIFI}"));
    assert_eq!(disk.bytes(Range { first: kept.first, last: kept.first + 8191 }), models);
}

/// Cut anywhere, the disk is either finished or can be installed again, with
/// the same models and networks.
#[test]
fn a_power_cut_never_loses_models_or_networks() {
    let (mut live, files) = live();
    let (start, kept) = damaged_v12();
    let head = Range { first: kept.first, last: kept.first + 8191 };
    let models = start.clone().bytes(head);
    let total = {
        let mut disk = start.clone();
        run(&mut live, &mut disk).result.unwrap();
        disk.writes
    };
    // Every write at both ends, where the order matters, and a sample between.
    let mut cuts: Vec<usize> = (2..14).chain(total - 6..=total).collect();
    cuts.extend((14..total - 6).step_by((total / 24).max(1)));
    let all = format!("ssid=live\npsk=clave-del-live\n{SLOW_WIFI}");
    std::thread::scope(|s| {
        for chunk in cuts.chunks(cuts.len().div_ceil(4)) {
            let (mut live, start, models, files, all) = (live.clone(), &start, &models, &files, &all);
            s.spawn(move || {
                for &cut in chunk {
                    let mut disk = start.clone();
                    disk.rng ^= cut as u64;
                    disk.cut_at = Some(cut);
                    assert!(run(&mut live, &mut disk).result.is_err(), "cut {cut}");
                    disk.untouchable = None;
                    disk.power_on();
                    assert_eq!(&disk.bytes(head), models, "cut {cut}");
                    let left = inspect(&mut disk);
                    assert!(matches!(left.state, State::Unfinished | State::V12), "cut {cut}: {:?}", left.state);
                    assert_eq!(left.models, Some(kept), "cut {cut}");
                    let again = run(&mut live, &mut disk);
                    check(&mut disk, &again, files, all);
                    assert_eq!(&disk.bytes(head), models, "cut {cut}");
                }
            });
        }
    });
}

#[test]
fn plans_refuse_what_does_not_fit() {
    let used = GIB / 4;
    assert!(matches!(plan(GIB, used, None, 0), Err(PlanError::DiskTooSmall(n)) if n > GIB));
    let near = Range { first: GIB / 2, last: GIB };
    assert_eq!(plan(8 * GIB, used, Some(near), 0), Err(PlanError::ModelsInTheWay));
    let Err(PlanError::DiskTooSmall(least)) = plan(GIB, used, None, 5000) else { panic!() };
    for sectors in [least, least + 1, least + 5001, 100 * GIB + 7, 4000 * GIB] {
        let l = plan(sectors, used, None, 5000).unwrap();
        let m = l.models.unwrap();
        assert!(l.esp.last + 1 == l.root.first && l.root.last + 1 == m.first && m.last < sectors - 33);
        for r in [l.esp, l.root, m] {
            assert!(r.first % 8 == 0 && r.sectors() % 8 == 0, "{sectors}: {r:?}");
        }
        assert!(m.sectors() >= 5000 && l.root.sectors() <= 64 * GIB);
    }
}

#[test]
fn networks_merge_without_repeating() {
    assert_eq!(wifi("ssid=a\npsk=nueva\n", "ssid=a\npsk=vieja\nssid=b\n"), "ssid=a\npsk=nueva\nssid=b\n");
    assert_eq!(wifi("", ""), "");
}
