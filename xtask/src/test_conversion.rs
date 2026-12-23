//! Conversion of an installed root from v11 to v12 by the machine itself.
//!
//! Starts from the disk `test-install` just installed, which boots on its own
//! with the shim and kernel it carries: no pendrive, no second disk, no host
//! tool. The machine first takes a real classic update, because that is what
//! an existing installation looks like, and then converts. Returning to v11 is
//! exercised from disks cut in the middle of a conversion and of a trial.
use super::*;
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use sosofs::convert::{self, State};
use std::time::Instant;

const VERSION: &str = "9.8.7";
const RELEASE: &str = "/var/actualiza-conversion";
const KEEP: &str = "/var/antes-de-convertir";
const LIMIT: Duration = Duration::from_secs(240);

/// The root partition of the image. Fails on purpose after `writes` writes.
struct Root { file: std::fs::File, offset: u64, blocks: u64, writes: Option<usize> }
impl Root {
    fn open(image: &Path, writes: Option<usize>) -> Result<Self, String> {
        let (first, last) = crate::package_live::partition_range(image, 2).ok_or("sin raíz")?;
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

fn state(image: &Path) -> Result<State, String> {
    convert::state(&mut Root::open(image, None)?).map_err(|e| format!("estado del disco: {e:?}"))
}

fn expect(image: &Path, wanted: State, when: &str) -> Result<(), String> {
    match state(image)? {
        s if s == wanted => Ok(()),
        other => Err(format!("{when}: el disco está en {other:?}, esperaba {wanted:?}")),
    }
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
    // Without debug symbols, as published: otherwise it does not fit its slot.
    let stripped = dir.join("conversion-kernel");
    std::fs::write(&stripped, kernel).map_err(|e| e.to_string())?;
    crate::release::strip_kernel(&stripped);
    let mut kernel = std::fs::read(&stripped).map_err(|e| e.to_string())?;
    std::fs::remove_file(&stripped).map_err(|e| e.to_string())?;
    // Same code, another identity: the loader ignores what follows the ELF.
    kernel.extend_from_slice(b"soso-conversion!");
    let tree = dir.join("conversion-release");
    let _ = std::fs::remove_dir_all(&tree);
    std::fs::create_dir_all(tree.join("etc")).map_err(|e| e.to_string())?;
    std::fs::write(tree.join("etc/soso-release"), format!("version={VERSION}\nbuild=conversion\nfecha=2026-12-23\n"))
        .and_then(|_| std::fs::write(tree.join("etc/conversion-marca.txt"), "de la actualización\n"))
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

struct Machine<'a> { code: &'a Path, vars: PathBuf, dir: &'a Path, key: &'a Path }
impl Machine<'_> {
    fn boot(&self, image: &Path, name: &str) -> Result<(Matar, PathBuf), String> {
        let serial = self.dir.join(format!("boot-conversion-{name}.log"));
        let _ = std::fs::remove_file(&serial);
        println!("test-conversion: arranque «{name}»");
        Ok((Matar(lanzar(self.code, &self.vars, &serial, Discos::SoloDestino { target: image })?), serial))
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
        if let Some(line) = log.lines().find(|l| l.contains("V12_CONVERSION_DONE")) { println!("      {line}"); }
        Ok(())
    }

    /// Boot to a shell, run a script and stop the machine cleanly.
    fn session(&self, image: &Path, name: &str, ready: &str, script: &str, wanted: &[&str]) -> Result<PathBuf, String> {
        let (mut guest, serial) = self.boot(image, name)?;
        esperar_en_fichero(&serial, ready, LIMIT).map_err(|e| format!("{name}: {e}; ver {}", serial.display()))?;
        // Typed text is echoed: the end mark is the shell's answer, not the input.
        let out = ssh_guion_hasta(self.key, SSH_PORT, &format!("{script}\nconvfin\n"),
            Duration::from_secs(300), "convfin: no existe")?;
        for w in wanted {
            if !out.contains(w) { return Err(format!("{name}: falta «{w}» en la sesión: {out}")); }
        }
        let _ = ssh_guion_hasta(self.key, SSH_PORT, "halt\n", Duration::from_secs(20), "apagando");
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            if guest.0.try_wait().map_err(|e| e.to_string())?.is_some() { break; }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(serial)
    }
}

pub(super) fn run(code: &Path, vars: &Path, dir: &Path, installed: &Path, key: &Path,
    newer: Option<&Path>) -> Result<(), String> {
    let start = Instant::now();
    let step = |what: &str| println!("test-conversion: [OK] {what} ({} s)", start.elapsed().as_secs());
    // Its own NVRAM: the entries of the installed disk, without touching those
    // of the scenarios that follow.
    let own = dir.join("OVMF_VARS-conversion.fd");
    std::fs::copy(vars, &own).map_err(|e| e.to_string())?;
    let pc = Machine { code, vars: own, dir, key };
    let disk = dir.join("nvme-conversion.img");
    crate::copy_sparse(installed, &disk);
    install_release(&disk, dir, newer)?;

    pc.session(&disk, "actualizar", "sosh —",
        &format!("echo conservado > {KEEP}\nsoso-update convertir\nsoso-update aplicar --local {RELEASE} --forzar"),
        &["la conversión a SosoFS v12 es experimental", "soso-update: listo"])?;
    // Asked while the update is still on trial would be refused; once it is
    // accredited the request is accepted.
    let serial = pc.session(&disk, "pedir", "txn: pareja confirmada",
        "soso-update convertir --experimental --yes\nsoso-update estado",
        &["conversión pedida", "pedida; se hará en el próximo arranque"])?;
    exigir(&serial, VERSION)?;
    expect(&disk, State::Legacy, "tras pedirla")?;
    step("máquina con una actualización clásica acreditada; conversión pedida");

    // Cut with part of the metadata written, from the very same disk.
    let cut = dir.join("nvme-conversion-corte.img");
    crate::copy_sparse(&disk, &cut);
    {
        // The kernel consumes the request before it starts converting.
        let mut fs = sosofs::Sosofs::mount(Root::open(&cut, None)?).map_err(|e| format!("{e:?}"))?;
        let ino = fs.resolve(soso_abi::CONVERSION_PATH).map_err(|e| format!("petición: {e:?}"))?;
        fs.replace_contents(ino, soso_abi::CONVERSION_STARTED, 1).map_err(|e| format!("{e:?}"))?;
    }
    let failed = convert::convert(&mut Root::open(&cut, Some(300))?, 65_536, &Default::default());
    if failed.is_ok() { return Err("la conversión no llegó a cortarse".into()); }
    expect(&cut, State::Interrupted, "corte durante la conversión")?;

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
    let serial = pc.session(&disk, "segundo", "V12_CANDIDATE_SHELL_READY",
        &format!("cat {KEEP}"), &["conservado"])?;
    if std::fs::read_to_string(&serial).map_err(|e| e.to_string())?.contains("V12_CONVERSION_") {
        return Err("un v12 acreditado no debe tocar la conversión".into());
    }
    let report = sosofs::migration::check_v12(Root::open(&disk, None)?, sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e| format!("fsck v12: {e:?}"))?;
    println!("      fsck v12: {} ficheros y directorios, {} bloques sin dueño", report.inodes, report.unreferenced_blocks);
    std::fs::remove_file(&disk).map_err(|e| e.to_string())?;
    step("v12 arranca, se acredita, conserva los datos y vuelve a arrancar");

    for (image, name, what) in [(&cut, "corte", "corte durante la conversión: vuelve solo a v11"),
        (&trial, "sin-acreditar", "v12 sin acreditar: vuelve solo a v11 con los datos de antes")] {
        pc.until_restart(image, &format!("{name}-vuelta"), &["V12_CONVERSION_UNDONE"])?;
        expect(image, State::Legacy, name)?;
        pc.session(image, &format!("{name}-v11"), "sosh —",
            &format!("cat {KEEP}\nls /var\nsoso-update estado"),
            &["conservado", "no llegó a acreditarse"])?;
        expect(image, State::Legacy, name)?;
        std::fs::remove_file(image).map_err(|e| e.to_string())?;
        step(what);
    }
    Ok(())
}

fn exigir(serial: &Path, text: &str) -> Result<(), String> {
    let log = std::fs::read_to_string(serial).map_err(|e| e.to_string())?;
    if log.contains(text) { Ok(()) } else { Err(format!("falta «{text}» en {}", serial.display())) }
}

/// Only this scenario, on the disk left by the last `test-install`. The update
/// it takes first brings the kernel of the current tree.
pub(crate) fn run_only() -> Result<(), String> {
    let root = crate::project_root();
    let dir = root.join("target/test-install");
    let (code, _) = crate::ovmf_paths().ok_or("no encuentro OVMF")?;
    crate::build_image_with_profile(&crate::drivers::preset_live_usb(), true);
    run(&code, &dir.join("OVMF_VARS.fd"), &dir, &dir.join("nvme-target.img"), &root.join("target/soso_test_key"),
        Some(&root.join("target/kernel/x86_64-soso/debug/kernel")))
}
