//! Conversion of an installed root from v11 to v12 by the machine itself.
//!
//! Starts from the disk `test-install` just installed, which boots on its own
//! with the shim and kernel it carries: no pendrive, no second disk, no host
//! tool. The machine first takes a real classic update, because that is what
//! an existing installation looks like, and then converts. Returning to v11 is
//! exercised from disks cut in the middle of a conversion and of a trial.
//!
//! The disk is first given the layout of old installers, with every partition
//! two sectors past a 4 KiB boundary, as the ROG has it: the machine has to
//! align its root before it converts it.
use super::*;
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use sosofs::convert::{self, State};
use std::time::Instant;

#[path = "test_rehearsal.rs"]
mod rehearsal;
#[path = "test_installer.rs"]
pub(crate) mod installer;

const VERSION: &str = "9.8.7";
const RELEASE: &str = "/var/actualiza-conversion";
const KEEP: &str = "/var/antes-de-convertir";
const LIMIT: Duration = Duration::from_secs(900);

/// The root partition of the image. Fails on purpose after `writes` writes.
struct Root { file: std::fs::File, offset: u64, blocks: u64, writes: Option<usize> }
impl Root {
    fn open(image: &Path, writes: Option<usize>) -> Result<Self, String> { Self::partition(image, 2, writes) }
    fn partition(image: &Path, number: u32, writes: Option<usize>) -> Result<Self, String> {
        let (first, last) = crate::package_live::partition_range(image, number).ok_or("falta la partición")?;
        let file = std::fs::OpenOptions::new().read(true).write(true).open(image)
            .map_err(|e| e.to_string())?;
        Ok(Self { file, offset: first * 512, blocks: (last - first + 1) / 8, writes })
    }
}
impl BlockDevice for Root {
    fn block_count(&self) -> u64 { self.blocks }
    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> {
        use std::os::unix::fs::FileExt;
        if b >= self.blocks { return Err(BlockError::OutOfRange); }
        self.file.read_exact_at(out, self.offset + b * BLOCK_SIZE as u64).map_err(|_| BlockError::Io)
    }
    fn write_block(&mut self, b: u64, data: &Block) -> Result<(), BlockError> {
        use std::os::unix::fs::FileExt;
        if b >= self.blocks { return Err(BlockError::OutOfRange); }
        if let Some(left) = &mut self.writes {
            *left = left.checked_sub(1).ok_or(BlockError::Io)?;
        }
        self.file.write_all_at(data, self.offset + b * BLOCK_SIZE as u64).map_err(|_| BlockError::Io)
    }
    fn flush(&mut self) -> Result<(), BlockError> { Ok(()) }
}
impl sosofs::realign::AlignedRoot for Root {
    fn write_first_sector(&mut self, b: u64, data: &[u8; 512]) -> Result<(), BlockError> {
        use std::os::unix::fs::FileExt;
        if let Some(left) = &mut self.writes { *left = left.checked_sub(1).ok_or(BlockError::Io)?; }
        self.file.write_all_at(data, self.offset + b * BLOCK_SIZE as u64).map_err(|_| BlockError::Io)
    }
}

/// The whole image by sectors. Fails after `writes`.
struct Sectors { file: std::fs::File, writes: usize }
impl soso_resize_core::Disk512 for Sectors {
    fn read_sector(&self, lba: u64, buf: &mut [u8; 512]) -> Result<(), soso_resize_core::Error> {
        use std::os::unix::fs::FileExt;
        self.file.read_exact_at(buf, lba * 512).map_err(|_| soso_resize_core::Error::Io)
    }
    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), soso_resize_core::Error> {
        use std::os::unix::fs::FileExt;
        self.writes = self.writes.checked_sub(1).ok_or(soso_resize_core::Error::Io)?;
        self.file.write_all_at(buf, lba * 512).map_err(|_| soso_resize_core::Error::Io)
    }
}

const SKEW: u64 = 6;

/// A copy of `source` with every partition six sectors earlier, contents
/// included: two sectors past a boundary, where old installers put them.
fn misaligned_copy(source: &Path, target: &Path) -> Result<(), String> {
    use std::os::unix::fs::FileExt;
    let io = |e: std::io::Error| e.to_string();
    let input = std::fs::File::open(source).map_err(io)?;
    let len = input.metadata().map_err(io)?.len();
    let output = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true)
        .open(target).map_err(io)?;
    output.set_len(len).map_err(io)?;
    let mut head = vec![0; 512 * 34];
    input.read_exact_at(&mut head, 0).map_err(io)?;
    output.write_all_at(&head[..512], 0).map_err(io)?;
    let sectors = len / 512;
    let primary = gptdisk::validate_header(&head[512..1024], sectors, 1).map_err(|e| e.to_string())?;
    let mut last = [0; 512];
    input.read_exact_at(&mut last, len - 512).map_err(io)?;
    let backup = gptdisk::validate_header(&last, sectors, sectors - 1).map_err(|e| e.to_string())?;
    let mut entries = vec![0; primary.entries_bytes()];
    input.read_exact_at(&mut entries, primary.entries_lba * 512).map_err(io)?;
    let mut chunk = vec![0; 1 << 20];
    for i in 0..primary.num_entries as usize {
        let e = gptdisk::entry_mut(&mut entries, &primary, i).ok_or("GPT")?;
        if !gptdisk::entry_used(e) { continue; }
        let (first, end) = (gptdisk::entry_first_lba(e), gptdisk::entry_last_lba(e) + 1);
        if first % 8 != 0 { return Err(format!("la partición {} ya está desalineada", i + 1)); }
        gptdisk::set_entry_first_lba(e, first - SKEW);
        gptdisk::set_entry_last_lba(e, end - 1 - SKEW);
        let mut at = first * 512;
        while at < end * 512 {
            let n = chunk.len().min((end * 512 - at) as usize);
            input.read_exact_at(&mut chunk[..n], at).map_err(io)?;
            for (k, part) in chunk[..n].chunks(65_536).enumerate() {
                if part.iter().any(|&b| b != 0) {
                    output.write_all_at(part, at + k as u64 * 65_536 - SKEW * 512).map_err(io)?;
                }
            }
            at += n as u64;
        }
        if i == 0 {
            // Sectors before the volume, in its own boot sector.
            output.write_all_at(&((first - SKEW) as u32).to_le_bytes(), (first - SKEW) * 512 + 28).map_err(io)?;
        }
    }
    for h in [&backup, &primary] {
        output.write_all_at(&entries, h.entries_lba * 512).map_err(io)?;
        output.write_all_at(&h.render(&entries), h.my_lba * 512).map_err(io)?;
    }
    if root_offset(target)? == 0 { return Err("la raíz de la prueba quedó alineada".into()); }
    Ok(())
}

fn root_offset(image: &Path) -> Result<u64, String> {
    Ok(crate::package_live::partition_range(image, 2).ok_or("sin raíz")?.0 % 8)
}

/// What the kernel does on its first boot after the request, cut by a power
/// failure: while copying (`None`), or after so many writes to the partition
/// tables. Two is the whole backup copy; three, the primary entries as well.
fn cut_alignment(image: &Path, table_writes: Option<usize>) -> Result<(), String> {
    let copying = table_writes.is_none();
    leave_request(image, soso_abi::CONVERSION_REALIGNING)?;
    let (first, last) = crate::package_live::partition_range(image, 2).ok_or("sin raíz")?;
    let to = soso_resize_core::realign::aligned_extent(first, last).ok_or("nada que alinear")?;
    let mut old = Root::open(image, Some(0))?;
    let mut new = Root::open(image, copying.then_some(4000))?;
    new.offset = to.0 * 512;
    new.blocks = (to.1 + 1 - to.0) / 8;
    let copied = sosofs::realign::relocate(&mut old, &mut new, sosofs::migration::KERNEL_STREAM_LIMIT);
    if copied.is_err() != copying { return Err(format!("copia alineada: {copied:?}")); }
    let Some(writes) = table_writes else { return Ok(()); };
    let file = std::fs::OpenOptions::new().read(true).write(true).open(image).map_err(|e| e.to_string())?;
    let sectors = file.metadata().map_err(|e| e.to_string())?.len() / 512;
    match soso_resize_core::realign::move_partition(&mut Sectors { file, writes }, sectors, 1, (first, last), to) {
        Err(soso_resize_core::Error::Io) => Ok(()),
        other => Err(format!("el cambio de la GPT no se cortó: {other:?}")),
    }
}

fn leave_request(image: &Path, text: &[u8]) -> Result<(), String> {
    let mut fs = sosofs::Sosofs::mount(Root::open(image, None)?).map_err(|e| format!("{e:?}"))?;
    let ino = fs.resolve(soso_abi::CONVERSION_PATH).map_err(|e| format!("petición: {e:?}"))?;
    fs.replace_contents(ino, text, 1).map_err(|e| format!("{e:?}"))
}

fn state(image: &Path) -> Result<State, String> {
    convert::state(&mut Root::open(image, None)?).map_err(|e| format!("estado del disco: {e:?}"))
}

fn expect(image: &Path, wanted: State, when: &str) -> Result<(), String> {
    match state(image)? {
        s if s == wanted => Ok(()),
        other => Err(format!("{when}: el disco está en {other:?}, esperaba {wanted:?}")),
    }
}

/// The kernel of a release: without debug symbols nor the padding that fills the
/// slot of a live. Otherwise it does not fit its own.
fn as_published(kernel: &[u8]) -> Result<Vec<u8>, String> {
    let path = crate::project_root().join("target/test-install/kernel-publicado");
    std::fs::write(&path, kernel).map_err(|e| e.to_string())?;
    crate::release::strip_kernel(&path);
    let kernel = std::fs::read(&path).map_err(|e| e.to_string())?;
    std::fs::remove_file(&path).map_err(|e| e.to_string())?;
    Ok(kernel)
}

/// A release that changes one file and the kernel, left inside the guest.
fn install_release(image: &Path, dir: &Path, newer: Option<&Path>) -> Result<(), String> {
    use soso_update_core::{hash::hex_sha256, manifest::Manifest, pack::pack_rootfs_con, semver};
    let esp = gpt_part_lba(image, 1).ok_or("sin ESP")?;
    let name = crate::fat32_write::find_root_kernel_name(image, esp)?;
    let kernel = match newer {
        Some(path) => std::fs::read(path).map_err(|e| e.to_string())?,
        None => crate::fat32_write::read_root_file(image, esp, &name).map_err(|e| e.to_string())?,
    };
    let mut kernel = as_published(&kernel)?;
    // Same code, another identity: the loader ignores what follows the ELF.
    kernel.extend_from_slice(b"soso-conversion!");
    let tree = dir.join("conversion-release");
    let _ = std::fs::remove_dir_all(&tree);
    std::fs::create_dir_all(tree.join("etc")).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(tree.join("lib/soso")).map_err(|e| e.to_string())?;
    std::fs::copy(crate::project_root().join(crate::ROOTFS_SHIM), tree.join("lib/soso/bootx64.efi"))
        .map_err(|e| format!("shim: {e}"))?;
    if newer.is_some() {
        // The disk was installed by an older tree; the updater goes with the kernel.
        std::fs::create_dir_all(tree.join("bin")).map_err(|e| e.to_string())?;
        // So do the programs the kernel recognises by their exact contents.
        for bin in ["soso-update", "sosh", "halt", "reboot", "soso-voz", "soso-hf", "soso-llm"] {
            std::fs::copy(crate::project_root().join("rootfs/bin").join(bin), tree.join("bin").join(bin))
                .map_err(|e| format!("{bin}: {e}"))?;
        }
    }
    std::fs::write(tree.join("etc/soso-release"), format!("version={VERSION}\nbuild=conversion\nfecha=2026-12-23\n"))
        .and_then(|_| std::fs::write(tree.join("etc/conversion-marca.txt"), "de la actualización\n"))
        .and_then(|_| std::fs::write(tree.join("etc/mini.gguf"), include_bytes!("mini.gguf")))
        .map_err(|e| e.to_string())?;
    let (pack, files) = pack_rootfs_con(&tree, |_| true).map_err(|e| e.to_string())?;
    std::fs::remove_dir_all(&tree).map_err(|e| e.to_string())?;
    let manifest = Manifest {
        version: semver::parse(VERSION).ok_or("versión")?,
        version_raw: VERSION.into(),
        build: "conversion".into(),
        fecha: "2026-12-23".into(),
        kernel_hash: hex_sha256(&kernel),
        kernel_size: kernel.len() as u64,
        pack_hash: hex_sha256(&pack),
        pack_size: pack.len() as u64,
        compat: Some(soso_update_core::Compat {
            arch: "x86_64".into(),
            perfil: "live-usb".into(),
            drivers: vec!["nvme".into(), "live-disk".into()],
            abi: soso_abi::ABI_VERSION,
            fs: soso_update_core::compat::FS_FORMATO.into(),
            min_shim: soso_update_core::compat::SHIM_VERSION,
            min_recuperador: soso_update_core::compat::RECUPERADOR_VERSION,
        }),
        files,
    };
    let (first, last) = crate::package_live::partition_range(image, 2).ok_or("sin raíz")?;
    let mut fs = crate::sosofs_img::montar(image, first, last - first + 1)?;
    let var = fs.resolve("/var").map_err(|e| format!("/var: {e:?}"))?;
    let target = fs.mkdir(var, RELEASE.rsplit('/').next().unwrap(), 1).map_err(|e| format!("{e:?}"))?;
    for (name, data) in [("kernel-x86_64", kernel), ("rootfs.pack", pack), ("manifest.txt", manifest.format().into_bytes())] {
        fs.create_file(target, name, &data, 1).map_err(|e| format!("{name}: {e:?}"))?;
    }
    Ok(())
}

/// The ESP of the image, relative to its first sector. Fails after `writes`.
struct Esp { file: std::fs::File, offset: u64, writes: usize }
impl Esp {
    fn open(image: &Path, writes: usize) -> Result<espfat_core::Volumen<Self>, String> {
        let first = gpt_part_lba(image, 1).ok_or("sin ESP")?;
        let file = std::fs::OpenOptions::new().read(true).write(true).open(image).map_err(|e| e.to_string())?;
        espfat_core::Volumen::abrir(Self { file, offset: first * 512, writes }).map_err(|e| format!("ESP: {e:?}"))
    }
}
impl espfat_core::Sectores for Esp {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), espfat_core::FatError> {
        use std::os::unix::fs::FileExt;
        self.file.read_exact_at(buf, self.offset + lba * 512).map_err(|_| espfat_core::FatError::Io)
    }
    fn escribir(&mut self, lba: u64, buf: &[u8]) -> Result<(), espfat_core::FatError> {
        use std::os::unix::fs::FileExt;
        self.writes = self.writes.checked_sub(1).ok_or(espfat_core::FatError::Io)?;
        self.file.write_all_at(buf, self.offset + lba * 512).map_err(|_| espfat_core::FatError::Io)
    }
}

const BOOT_DIR: [[u8; 8]; 2] = [*b"EFI     ", *b"BOOT    "];

/// Leave the ESP as older installations have it: another shim and none of the
/// slots that only v12 uses.
fn age_esp(image: &Path) -> Result<(), String> {
    let mut old = std::fs::read(crate::project_root().join(crate::ROOTFS_SHIM)).map_err(|e| e.to_string())?;
    old.extend_from_slice(&[0; 1024]);
    let mut vol = Esp::open(image, usize::MAX)?;
    for ext in [b"BIN", b"MET"] {
        if vol.existe(b"SOSONXT ", ext) { vol.borrar(b"SOSONXT ", ext).map_err(|e| format!("{e:?}"))?; }
    }
    vol.publicar(&BOOT_DIR, b"BOOTX64 ", b"EFI", &old, None).map_err(|e| format!("shim antiguo: {e:?}"))?;
    let mut map = vec![0; vol.bytes_mapa()];
    vol.sanear(&mut map).map_err(|e| format!("{e:?}"))?;
    Ok(())
}

/// Power lost while the shim is being renewed: one FAT copy already reserves
/// clusters that the other one still shows as free.
fn cut_esp(image: &Path) -> Result<(), String> {
    let shim = std::fs::read(crate::project_root().join(crate::ROOTFS_SHIM)).map_err(|e| e.to_string())?;
    match Esp::open(image, 1)?.publicar(&BOOT_DIR, b"BOOTX64 ", b"EFI", &shim, None) {
        Err(espfat_core::FatError::Io) => Ok(()),
        other => Err(format!("la renovación del shim no se cortó: {other:?}")),
    }
}

/// A complete release for a v12 root, as `cargo xtask release` makes it, plus
/// `changes`, placed inside the guest.
fn native_release(image: &Path, name: &str, version: &str, changes: &[(&str, &[u8])])
    -> Result<(), String> {
    use soso_update_core::{hash::hex_sha256, manifest::{FileEntry, Manifest}, pack::pack_rootfs_con, semver};
    use soso_update_core::txn::metadata::{FileMetadata, release::ReleaseMetadata};
    let rootfs = crate::project_root().join("rootfs");
    let esp = gpt_part_lba(image, 1).ok_or("sin ESP")?;
    let active = crate::fat32_write::find_root_kernel_name(image, esp)?;
    let kernel = crate::fat32_write::read_root_file(image, esp, &active).map_err(|e| e.to_string())?;
    // Same code, another identity: the loader ignores what follows the ELF.
    let v = semver::parse(version).ok_or("versión")?;
    let kernel = crate::firma::test_signer()?.sign(&as_published(&kernel)?, "kernel", 0, (v.major, v.minor, v.patch))?;
    let (mut pack, mut files) = pack_rootfs_con(&rootfs, |p| p != "bin/soso-update").map_err(|e| e.to_string())?;
    let mut metadata = std::collections::BTreeMap::new();
    for f in files.iter().filter(|f| soso_update_core::es_administrada(&f.path)) {
        let m = crate::release::native_file_metadata(&rootfs.join(&f.path)).map_err(|e| format!("{}: {e}", f.path))?;
        metadata.insert(f.path.clone(), m);
    }
    for (path, data) in changes {
        files.retain(|f| f.path != *path);
        files.push(FileEntry { path: (*path).into(), offset: pack.len() as u64, size: data.len() as u64, hash_hex: hex_sha256(data) });
        pack.extend_from_slice(data);
        let mode = if path.starts_with("bin/") { 0o755 } else { 0o644 };
        metadata.insert((*path).into(), FileMetadata { uid: 0, gid: 0, mode, mtime: 1 });
    }
    metadata.insert("etc/soso-release".into(), FileMetadata { uid: 0, gid: 0, mode: 0o644, mtime: 1 });
    let manifest = Manifest {
        version: semver::parse(version).ok_or("versión")?,
        version_raw: version.into(),
        build: name.into(),
        fecha: "2026-12-23".into(),
        kernel_hash: hex_sha256(&kernel),
        kernel_size: kernel.len() as u64,
        pack_hash: hex_sha256(&pack),
        pack_size: pack.len() as u64,
        compat: Some(soso_update_core::Compat {
            arch: "x86_64".into(),
            perfil: "live-usb".into(),
            drivers: vec!["nvme".into(), "live-disk".into()],
            abi: soso_abi::ABI_VERSION,
            fs: soso_update_core::compat::FS_FORMATO.into(),
            min_shim: soso_update_core::compat::SHIM_VERSION,
            min_recuperador: soso_update_core::compat::RECUPERADOR_VERSION,
        }),
        files,
    };
    manifest.validate().map_err(|e| format!("manifiesto: {e}"))?;
    let manifest = manifest.format();
    let sidecar = ReleaseMetadata::new(manifest.as_bytes(), metadata).and_then(|m| m.format(manifest.as_bytes()))
        .map_err(|e| format!("metadata.release.rec: {e:?}"))?;
    let mut editor = sosofs::migration::OfflineV12::open(A2Root::open(image, true)?, sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e| format!("{e:?}"))?;
    let mut view = editor.authorized(sosofs::permissions::Identity { uid: 0, gid: 0, groups: &[] }, 0o022);
    let target = format!("/var/{name}");
    view.create(&target, &[], 1, 0o755, true).map_err(|e| format!("{target}: {e:?}"))?;
    for (file, data) in [("manifest.txt", manifest.as_bytes()), ("metadata.release.rec", &sidecar[..]),
        ("kernel-x86_64", &kernel[..]), ("rootfs.pack", &pack[..])] {
        view.replace_or_create_regular(&format!("{target}/{file}"), data, 1, 0o644)
            .map_err(|e| format!("{file}: {e:?}"))?;
    }
    Ok(())
}

/// QEMU has no NVIDIA card. The kernel's software device goes through the same
/// system calls, and so through the same permission. First `ask`, which starts
/// its server by itself; then who may and who may not have the GPU.
const GPU_SCRIPT: &str = "ask :modelo tiny\nask :max 1\nask hola\n\
    capa Gpu -- /bin/otro-llm\n\
    capa Gpu -- /bin/soso-update estado\n\
    soso-llm run tiny --prompt test --gpu-soft --max 1\n\
    capa Gpu,Telemetry -- soso-llm run tiny --prompt test --gpu-soft --max 4";

fn check_gpu_grants(serial: &Path) -> Result<(), String> {
    let log = std::fs::read_to_string(serial).map_err(|e| e.to_string())?;
    let count = |what: &str| log.matches(what).count();
    let server = format!("(soso-llm) recibe {:#x}", soso_abi::CAP_GPU | soso_abi::CAP_TELEMETRY);
    // The server that `ask` started and the run through `capa`.
    if count(&server) != 2 { return Err(format!("«{server}»: {} veces en {}", count(&server), serial.display())); }
    let compositor = format!("(soso-comp) recibe {:#x}", soso_abi::CAP_GPU | soso_abi::CAP_DISPLAY_INPUT);
    for what in [compositor.as_str(), "soso-wm: compositor enganchado", "V12_A1_DESKTOP_FRAME_PRESENTED"] {
        if count(what) != 1 { return Err(format!("«{what}»: {} veces en {}", count(what), serial.display())); }
    }
    if count("capa: denegada máscara 0x2 ") != 2 {
        return Err(format!("el kernel no denegó la GPU a quien no debe; ver {}", serial.display()));
    }
    if count("gpu: dispositivo software activado") != 1 {
        return Err(format!("la GPU de pruebas no se usó; ver {}", serial.display()));
    }
    Ok(())
}

/// Names in the models partition, as the kernel would mount it. The small ones,
/// which are those the test touches, are read whole against their checksums.
fn models(image: &Path) -> Result<Vec<String>, String> {
    let mut fs = sosomfs::Sosomfs::mount_checked_single(sosomfs::SingleDev::new(Root::partition(image, 3, Some(0))?), 64)
        .map_err(|e| format!("modelos: {e:?}"))?;
    let catalog = fs.catalog_ref().clone();
    for (model, shard) in catalog.models.iter()
        .filter(|m| m.shards.iter().map(|s| s.byte_len).sum::<u64>() < 64 << 20)
        .flat_map(|m| m.shards.iter().map(move |s| (m, s))) {
        let mut data = vec![0; shard.byte_len as usize];
        fs.read_range_checked(shard, 0, &mut data).map_err(|e| format!("{}/{}: {e:?}", model.name, shard.rel_path))?;
    }
    Ok(catalog.models.iter().map(|m| m.name.clone()).collect())
}

/// Microphone, models and power on an installed v12: what a session gets, what
/// it is refused, and what is left on the disk.
fn check_services(pc: &Machine, disk: &Path) -> Result<(), String> {
    // In /var: a complete release takes out of /etc what it does not bring.
    sosofs::migration::OfflineV12::open(A2Root::open(disk, true)?, sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e| format!("{e:?}"))?
        .authorized(sosofs::permissions::Identity { uid: 0, gid: 0, groups: &[] }, 0o022)
        .replace_or_create_regular("/var/mini.gguf", include_bytes!("mini.gguf"), 1, 0o644)
        .map_err(|e| format!("mini.gguf: {e:?}"))?;
    let before = models(disk)?;
    let serial = pc.session_until(disk, "servicios-1", "V12_CANDIDATE_SHELL_READY",
        "soso-voz probar\ncapa Audio -- soso-voz probar\nsoso-voz dictar --wav /etc/no-existe.wav\n\
         capa Shutdown -- /bin/soso-hf rm tiny\n\
         ask :modelo tiny\nask :max 1\nask hola\n\
         soso-hf import /var/mini.gguf --name mini\nsoso-hf rm tiny\n\
         capa ModelStore -- soso-hf import /var/mini.gguf --name mini\n\
         capa ModelStore -- soso-hf import /var/mini.gguf --name mini\n\
         soso-llm run mini --prompt @bos --max 1\n\
         capa ModelStore -- soso-hf rm tiny\ncapa ModelStore -- soso-hf rm nada",
        &["prueba: capa Audio -- soso-voz probar", "micrófono abierto", "permiso denegado: /bin/soso-hf",
            "prueba: capa ModelStore -- soso-hf import", "prueba: capa ModelStore -- soso-hf rm",
            "listo en /models/mini", "ya hay un modelo «mini»", "soso-llm: generado",
            "«tiny» está en uso", "no hay ningún modelo «nada»"],
        "reboot", "reboot: reiniciando soso")?;
    let voice = format!("(soso-voz) recibe {:#x}", soso_abi::CAP_AUDIO | soso_abi::CAP_GPU);
    for mark in [voice.as_str(), "(reboot) recibe 0x100"] { exigir(&serial, mark)?; }
    let mut wanted = before;
    wanted.push("mini".into());
    if models(disk)? != wanted { return Err(format!("modelos tras importar: {:?}", models(disk)?)); }

    let serial = pc.session(disk, "servicios-2", "V12_CANDIDATE_SHELL_READY",
        "soso-llm run mini --prompt @bos --max 1\ncapa ModelStore -- soso-hf rm mini\n\
         capa ModelStore -- soso-hf rm tiny\nsoso-llm run tiny --prompt hola --max 1\n\
         capa ModelStore -- soso-hf import /var/mini.gguf --name otro\n\
         soso-llm run otro --prompt @bos --max 1",
        &["soso-llm: generado", "«mini» borrado", "«tiny» borrado", "listo en /models/otro"])?;
    exigir(&serial, "(halt) recibe 0x100")?;
    wanted.retain(|m| m != "mini" && m != "tiny");
    wanted.push("otro".into());
    if models(disk)? != wanted { return Err(format!("modelos tras borrar: {:?}", models(disk)?)); }
    Ok(())
}

struct Machine<'a> {
    code: &'a Path, vars: PathBuf, dir: &'a Path, key: &'a Path,
    /// Another system's disk, which the machine finds before ours.
    other: Option<PathBuf>,
}
impl Machine<'_> {
    fn boot(&self, image: &Path, name: &str) -> Result<(Matar, PathBuf), String> {
        let serial = self.dir.join(format!("boot-conversion-{name}.log"));
        let _ = std::fs::remove_file(&serial);
        println!("test-conversion: arranque «{name}»");
        Ok((Matar(lanzar(self.code, &self.vars, &serial, Discos::DestinoConAudio { target: image, ajeno: self.other.as_deref() })?), serial))
    }

    /// Run the guest until it restarts by itself (QEMU exits: `-no-reboot`).
    fn until_restart(&self, image: &Path, name: &str, marks: &[&str]) -> Result<(), String> {
        let (mut guest, serial) = self.boot(image, name)?;
        let start = Instant::now();
        while guest.0.try_wait().map_err(|e| e.to_string())?.is_none() {
            if start.elapsed() > LIMIT { return Err(format!("{name}: no reinició; ver {}", serial.display())); }
            std::thread::sleep(Duration::from_millis(100));
        }
        let log = String::from_utf8_lossy(&std::fs::read(&serial).map_err(|e| e.to_string())?).into_owned();
        for mark in marks {
            if !log.contains(mark) { return Err(format!("{name}: falta «{mark}»; ver {}", serial.display())); }
        }
        for line in log.lines().filter(|l| l.contains("V12_CONVERSION_DONE") || l.contains("V12_REALIGN_COPIED")) {
            println!("      {line}");
        }
        Ok(())
    }

    /// Boot to a shell, run a script and switch the machine off with `halt`.
    fn session(&self, image: &Path, name: &str, ready: &str, script: &str, wanted: &[&str]) -> Result<PathBuf, String> {
        self.session_until(image, name, ready, script, wanted, "halt", "halt: apagando soso")
    }

    #[allow(clippy::too_many_arguments)]
    fn session_until(&self, image: &Path, name: &str, ready: &str, script: &str, wanted: &[&str],
        end: &str, mark: &str) -> Result<PathBuf, String> {
        let (mut guest, serial) = self.boot(image, name)?;
        esperar_en_fichero(&serial, ready, LIMIT).map_err(|e| format!("{name}: {e}; ver {}", serial.display()))?;
        // Typed text is echoed: the end mark is the shell's answer, not the input.
        let out = ssh_guion_hasta(self.key, SSH_PORT, &format!("{script}\nconvfin\n"),
            Duration::from_secs(1200), "convfin: no existe")?;
        for w in wanted {
            if !out.contains(w) { return Err(format!("{name}: falta «{w}» en la sesión: {out}")); }
        }
        self.switch_off(&mut guest, &serial, name, end, mark)?;
        Ok(serial)
    }

    fn switch_off(&self, guest: &mut Matar, serial: &Path, name: &str, end: &str, mark: &str) -> Result<(), String> {
        // The connection dies with the machine; what counts is that it went by itself.
        let _ = ssh_guion_hasta(self.key, SSH_PORT, &format!("{end}\n"), Duration::from_secs(20), "ndo…");
        let start = Instant::now();
        while guest.0.try_wait().map_err(|e| e.to_string())?.is_none() {
            // The first boot may be of an older kernel, which does not switch
            // off a virtual machine without QEMU's debug exit.
            if name == "actualizar" && start.elapsed() > Duration::from_secs(20) { break; }
            if start.elapsed() > Duration::from_secs(60) {
                return Err(format!("{name}: «{end}» no detuvo la máquina; ver {}", serial.display()));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        exigir(serial, mark)
    }
}

/// A machine like the installed ones, that took a classic update and asks for
/// the conversion once that update is accredited.
fn ask_for_conversion(pc: &Machine, installed: &Path, disk: &Path, newer: Option<&Path>) -> Result<(), String> {
    misaligned_copy(installed, disk)?;
    install_release(disk, pc.dir, newer)?;
    age_esp(disk)?;

    pc.session(disk, "actualizar", "sosh —",
        &format!("echo conservado > {KEEP}\nsoso-update aplicar --local {RELEASE} --forzar"),
        &["soso-update: listo"])?;
    // Asked while the update is still on trial would be refused; once it is
    // accredited the request is accepted.
    let serial = pc.session(disk, "pedir", "txn: pareja confirmada",
        "soso-hf import /etc/mini.gguf --name viejo\nsoso-llm run viejo --prompt @bos --max 1\nsoso-hf rm viejo\n\
         soso-update convertir\nsoso-update convertir --experimental --yes\nsoso-update estado",
        &["listo en /models/viejo", "soso-llm: generado", "borrar modelos sólo se puede en un disco con SosoFS v12",
            "la conversión a SosoFS v12 es experimental", "conversión pedida", "pedida; se hará en el próximo arranque"])?;
    exigir(&serial, VERSION)?;
    expect(disk, State::Legacy, "tras pedirla")
}

pub(super) fn run(code: &Path, vars: &Path, dir: &Path, installed: &Path, key: &Path,
    newer: Option<&Path>, other: Option<PathBuf>) -> Result<(), String> {
    // check_gpu_grants requires the actual compositor to start and present
    // a frame after the v12 trial. Do not spend the conversion matrix on an
    // incomplete rootfs or silently skip the desktop evidence.
    let wm = crate::project_root().join("rootfs/bin/soso-wm");
    if !std::fs::metadata(&wm).is_ok_and(|m| m.is_file() && m.len() > 0) {
        return Err("conversion acceptance requires rootfs/bin/soso-wm (cargo xtask sal-build before packaging)".into());
    }
    let start = Instant::now();
    let step = |what: &str| println!("test-conversion: [OK] {what} ({} s)", start.elapsed().as_secs());
    // Its own NVRAM: the entries of the installed disk, without touching those
    // of the scenarios that follow.
    let own = dir.join("OVMF_VARS-conversion.fd");
    std::fs::copy(vars, &own).map_err(|e| e.to_string())?;
    let pc = Machine { code, vars: own, dir, key, other };
    let disk = dir.join("nvme-conversion.img");
    ask_for_conversion(&pc, installed, &disk, newer)?;
    step("máquina con una actualización clásica acreditada; conversión pedida");

    let copying = dir.join("nvme-conversion-alinear-corte.img");
    let backup_only = dir.join("nvme-conversion-tabla-corte-1.img");
    let table = dir.join("nvme-conversion-tabla-corte-2.img");
    for (image, table_writes) in [(&copying, None), (&backup_only, Some(2)), (&table, Some(3))] {
        crate::copy_sparse(&disk, image);
        cut_alignment(image, table_writes)?;
    }
    pc.session(&copying, "alinear-corte", "sosh —", &format!("cat {KEEP}\nsoso-update estado"),
        &["conservado", "se cortó mientras alineaba el disco"])?;
    if root_offset(&copying)? == 0 { return Err("un corte al copiar movió la raíz".into()); }
    std::fs::remove_file(&copying).map_err(|e| e.to_string())?;
    step("corte mientras alineaba: sigue en v11 y en su sitio");
    // Both tables are valid and differ: firmware leaves that to us.
    let serial = pc.session(&backup_only, "tabla-corte-1", "sosh —", &format!("cat {KEEP}\nsoso-update estado"),
        &["conservado", "se cortó mientras alineaba el disco"])?;
    exigir(&serial, "V12_REALIGN_TABLE_SETTLED")?;
    if root_offset(&backup_only)? == 0 { return Err("la raíz se movió sin tabla principal".into()); }
    std::fs::remove_file(&backup_only).map_err(|e| e.to_string())?;
    step("corte antes de tocar la tabla principal: soso las iguala y sigue en v11");
    // The primary table is damaged: firmware may repair it from the backup
    // before we boot. Either way the move ends and the conversion goes on.
    pc.until_restart(&table, "tabla-corte-2", &["V12_CONVERSION_DONE"])?;
    if root_offset(&table)? != 0 { return Err("la raíz no quedó alineada".into()); }
    expect(&table, State::Ready, "tras el corte en la GPT")?;
    std::fs::remove_file(&table).map_err(|e| e.to_string())?;
    step("corte a mitad de la tabla principal: se termina el cambio y convierte");

    pc.until_restart(&disk, "alinear", &["V12_REALIGN_STARTED", "V12_REALIGN_COPIED", "V12_REALIGN_DONE"])?;
    if root_offset(&disk)? != 0 { return Err("la raíz no quedó alineada".into()); }
    expect(&disk, State::Legacy, "tras alinear")?;
    step("el kernel alineó la raíz a 4 KiB, todavía en v11");

    // Cut with part of the metadata written, from the very same disk.
    let cut = dir.join("nvme-conversion-corte.img");
    crate::copy_sparse(&disk, &cut);
    // The kernel consumes the request before it starts converting.
    leave_request(&cut, soso_abi::CONVERSION_STARTED)?;
    let failed = convert::convert(&mut Root::open(&cut, Some(300))?, 65_536, &Default::default());
    if failed.is_ok() { return Err("la conversión no llegó a cortarse".into()); }
    expect(&cut, State::Interrupted, "corte durante la conversión")?;

    // What a disk that was always aligned would have here.
    leave_request(&disk, soso_abi::CONVERSION_REQUEST)?;
    pc.until_restart(&disk, "convertir", &["V12_CONVERSION_REQUESTED", "V12_CONVERSION_DONE"])?;
    expect(&disk, State::Ready, "tras convertir")?;
    step("el propio kernel convirtió el disco y reinició");

    // A boot that mounted v12, wrote to it and died before being accredited.
    let trial = dir.join("nvme-conversion-prueba.img");
    crate::copy_sparse(&disk, &trial);
    {
        let mut root = Root::open(&trial, None)?;
        convert::begin_trial(&mut root).map_err(|e| format!("{e:?}"))?;
        let mut fs = sosofs::migration::RestrictedV12::open_streaming(root,
            sosofs::migration::KERNEL_STREAM_LIMIT).map_err(|e| format!("{e:?}"))?;
        let id = sosofs::permissions::Identity { uid: 0, gid: 0, groups: &[] };
        fs.authorized(id, 0o022).unlink_file(KEEP).map_err(|e| format!("{e:?}"))?;
        fs.authorized(id, 0o022).create("/var/solo-en-v12", &[1; 1 << 20], 1, 0o644, false)
            .map_err(|e| format!("{e:?}"))?;
    }

    let serial = pc.session(&disk, "estrenar", "V12_CANDIDATE_SHELL_READY",
        &format!("cat {KEEP}\ncat /etc/conversion-marca.txt\nsoso-update estado"),
        &["conservado", "de la actualización", "disco: SosoFS v12"])?;
    let log = std::fs::read_to_string(&serial).map_err(|e| e.to_string())?;
    for mark in ["V12_CONVERSION_TRIAL_MOUNTED", "V12_CONVERSION_CONFIRMED", "V12_ROOT_CANDIDATE_WRITE backend=gpt-nvme"] {
        if !log.contains(mark) { return Err(format!("estrenar: falta «{mark}»")); }
    }
    expect(&disk, State::Native, "tras acreditarse")?;
    step("v12 arranca, se acredita y conserva los datos");

    cut_esp(&disk)?;
    pc.until_restart(&disk, "preparar", &["V12_ESP_FAT_REPAIRED", "V12_ESP_SHIM_RENEWED",
        "V12_ESP_CLASSIC_HISTORY_ASIDE", "V12_ESP_READY"])?;
    let shim = std::fs::read(crate::project_root().join(crate::ROOTFS_SHIM)).map_err(|e| e.to_string())?;
    let esp = gpt_part_lba(&disk, 1).ok_or("sin ESP")?;
    if crate::fat32_write::read_in_dir(&disk, esp, &[*b"EFI        ", *b"BOOT       "], b"BOOTX64 EFI")? != shim {
        return Err("la máquina no renovó su cargador".into());
    }
    step("tras un corte a mitad, la máquina prepara sola su partición de arranque");

    // The same program with one more byte is another program.
    let mut altered = std::fs::read(crate::project_root().join("rootfs/bin/soso-llm")).map_err(|e| e.to_string())?;
    altered.push(0);
    native_release(&disk, "actualiza-v12", "9.8.8",
        &[("etc/conversion-marca.txt", b"de la primera en v12\n"), ("bin/otro-llm", &altered)])?;
    let serial = pc.session(&disk, "segundo", "V12_CANDIDATE_SHELL_READY",
        &format!("cat {KEEP}\nsoso-update aplicar --local /var/actualiza-v12\n\
            capa SystemUpdate -- soso-update aplicar --local /var/actualiza-v12"),
        &["conservado", "hace falta permiso", "operación A2 durable y armada"])?;
    let log = std::fs::read_to_string(&serial).map_err(|e| e.to_string())?;
    if log.contains("V12_CONVERSION_") || log.contains("V12_ESP_") {
        return Err("un v12 ya preparado no debe tocar la conversión ni la ESP".into());
    }
    pc.until_restart(&disk, "v12-aplicar", &["V12_OTA_A2_ROOT_APPLIED_REBOOT_REQUIRED"])?;
    let serial = pc.session(&disk, "v12-prueba", "V12_OTA_A2_PAIR_CONFIRMED",
        &format!("cat {KEEP}\ncat /etc/conversion-marca.txt\ncapa SystemUpdate -- soso-update estado\n{GPU_SCRIPT}"),
        &["conservado", "de la primera en v12", "9.8.8, instalada y confirmada",
            "permiso denegado: /bin/otro-llm", "permiso denegado: /bin/soso-update",
            "no se pudo activar el dispositivo software", "dispositivo «soft", "soso-llm: generado"])?;
    check_gpu_grants(&serial)?;
    // Certifying the pair holds the machine for longer than the desktop's own
    // deadline: that must not cost the user their session.
    if std::fs::read_to_string(&serial).map_err(|e| e.to_string())?.contains("no dio señales de vida") {
        return Err("acreditar la actualización cerró el escritorio".into());
    }
    step("actualización en v12: instalada, reiniciada sola y confirmada");
    step("GPU en v12: sólo para el servidor de ask y el compositor");

    native_release(&disk, "actualiza-rota", "9.8.9",
        &[("etc/conversion-marca.txt", b"de la rota\n"), ("bin/init", b"esto no es un ejecutable\n")])?;
    pc.session(&disk, "v12-rota", "V12_CANDIDATE_SHELL_READY",
        "capa SystemUpdate -- soso-update aplicar --local /var/actualiza-rota", &["operación A2 durable y armada"])?;
    pc.until_restart(&disk, "v12-rota-aplicar", &["V12_OTA_A2_ROOT_APPLIED_REBOOT_REQUIRED"])?;
    // Nobody can accredit it, and nobody has to switch it off either.
    pc.until_restart(&disk, "v12-rota-prueba", &["V12_GPT_INIT_UNUSABLE", "V12_OTA_A2_TRIAL_BOOT_ADMITTED",
        "V12_OTA_A2_TRIAL_HOPELESS_REBOOTING"])?;
    pc.until_restart(&disk, "v12-rota-revertir", &["V12_OTA_A2_TRIAL_ALREADY_CONSUMED_REVERTING"])?;
    pc.until_restart(&disk, "v12-rota-restaurar", &["V12_OTA_A2_ROOT_APPLIED_REBOOT_REQUIRED"])?;
    pc.session(&disk, "v12-restaurada", "V12_CANDIDATE_SHELL_READY",
        &format!("cat {KEEP}\ncat /etc/conversion-marca.txt\ncapa SystemUpdate -- soso-update estado"),
        &["conservado", "de la primera en v12", "9.8.9, deshecha"])?;
    step("una versión que no arranca se deshace sola");
    finish(&pc, &disk, &cut, &trial, &step)
}

/// What is left once the machine runs v12 and has undone a broken version.
fn finish(pc: &Machine, disk: &Path, cut: &Path, trial: &Path, step: &dyn Fn(&str)) -> Result<(), String> {
    check_services(pc, disk)?;
    pc.other_untouched()?;
    step("micrófono, modelos y apagado en v12: con permiso, y sólo a quien toca");
    let report = sosofs::migration::check_v12(Root::open(disk, None)?, sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e| format!("fsck v12: {e:?}"))?;
    println!("      fsck v12: {} ficheros y directorios, {} bloques sin dueño", report.inodes, report.unreferenced_blocks);
    std::fs::remove_file(disk).map_err(|e| e.to_string())?;
    for (image, name, what, result) in [(cut, "corte", "corte durante la conversión: vuelve solo a v11", "preparación interrumpida"),
        (trial, "sin-acreditar", "v12 sin acreditar: vuelve solo a v11 con los datos de antes", "arranque de prueba no llegó a acreditarse")] {
        pc.until_restart(image, &format!("{name}-vuelta"), &["V12_CONVERSION_UNDONE"])?;
        expect(image, State::Legacy, name)?;
        pc.session(image, &format!("{name}-v11"), "sosh —",
            &format!("cat {KEEP}\nls /var\nsoso-update estado"),
            &["conservado", result])?;
        expect(image, State::Legacy, name)?;
        std::fs::remove_file(image).map_err(|e| e.to_string())?;
        step(what);
    }
    pc.other_untouched()
}

fn exigir(serial: &Path, text: &str) -> Result<(), String> {
    let log = std::fs::read_to_string(serial).map_err(|e| e.to_string())?;
    if log.contains(text) { Ok(()) } else { Err(format!("falta «{text}» en {}", serial.display())) }
}

/// The short way to a converted machine of the current tree, to try only what
/// a session may do on it. Everything else is in `run`.
fn run_services(code: &Path, vars: &Path, dir: &Path, installed: &Path, key: &Path, newer: &Path) -> Result<(), String> {
    let own = dir.join("OVMF_VARS-conversion.fd");
    std::fs::copy(vars, &own).map_err(|e| e.to_string())?;
    let pc = Machine { code, vars: own, dir, key, other: None };
    let disk = dir.join("nvme-servicios.img");
    crate::copy_sparse(installed, &disk);
    install_release(&disk, dir, Some(newer))?;
    pc.session(&disk, "actualizar", "sosh —",
        &format!("soso-update aplicar --local {RELEASE} --forzar"), &["soso-update: listo"])?;
    pc.session(&disk, "pedir", "txn: pareja confirmada", "soso-update convertir --experimental --yes", &["conversión pedida"])?;
    pc.until_restart(&disk, "convertir", &["V12_CONVERSION_DONE"])?;
    pc.session(&disk, "estrenar", "V12_CONVERSION_CONFIRMED", "soso-update estado", &["disco: SosoFS v12"])?;
    if pc.until_restart(&disk, "preparar", &["V12_ESP_READY"]).is_err() {
        println!("      la partición de arranque ya estaba preparada");
    }
    check_services(&pc, &disk)?;
    println!("test-conversion: [OK] micrófono, modelos y apagado en v12");
    std::fs::remove_file(&disk).map_err(|e| e.to_string())
}

/// Only this scenario, on the disk left by the last `test-install`. The update
/// it takes first brings the kernel of the current tree.
pub(crate) fn run_only(part: Option<&str>) -> Result<(), String> {
    let root = crate::project_root();
    let dir = root.join("target/test-install");
    if part == Some("ensayo-v12") || part == Some("ensayo-prueba") {
        let input = if part == Some("ensayo-v12") {
            dir.join("nvme-ensayo-v12.img")
        } else {
            dir.join("nvme-ensayo-a-prueba.img")
        };
        if !input.is_file() {
            return Err(format!("falta {}; ejecuta primero `cargo xtask test-conversion ensayo`", input.display()));
        }
    }
    let (code, _) = crate::ovmf_paths().ok_or("no encuentro OVMF")?;
    if part == Some("resto") {
        let start = Instant::now();
        let key = root.join("target/soso_test_key");
        let pc = Machine { code: &code, vars: dir.join("OVMF_VARS-conversion.fd"), dir: &dir, key: &key, other: None };
        return finish(&pc, &dir.join("nvme-conversion.img"), &dir.join("nvme-conversion-corte.img"),
            &dir.join("nvme-conversion-prueba.img"),
            &|what| println!("test-conversion: [OK] {what} ({} s)", start.elapsed().as_secs()));
    }
    crate::build_user();
    crate::build_image_with_profile(&crate::drivers::preset_live_usb(), true);
    if part == Some("servicios") {
        return run_services(&code, &dir.join("OVMF_VARS.fd"), &dir, &dir.join("nvme-target.img"),
            &root.join("target/soso_test_key"), &root.join("target/kernel/x86_64-soso/debug/kernel"));
    }
    let (installed, key) = (dir.join("nvme-target.img"), root.join("target/soso_test_key"));
    let newer = root.join("target/kernel/x86_64-soso/debug/kernel");
    // `ensayo`: the way of the ROG with real power cuts. From the disk that a
    // failed run left: `ensayo-v12`, once in v12; `ensayo-prueba`, with the
    // update applied and not tried yet.
    if let Some(part @ ("ensayo" | "ensayo-v12" | "ensayo-prueba")) = part {
        let vars = dir.join("OVMF_VARS-conversion.fd");
        std::fs::copy(dir.join("OVMF_VARS.fd"), &vars).map_err(|e| e.to_string())?;
        let pc = Machine { code: &code, vars, dir: &dir, key: &key, other: Some(rehearsal::other_disk(&dir)?) };
        return rehearsal::run(&pc, &installed, Some(&newer), part);
    }
    run(&code, &dir.join("OVMF_VARS.fd"), &dir, &installed, &key, Some(&newer), Some(rehearsal::other_disk(&dir)?))
}
