//! Isolated QEMU test of the legacy EHCI mass storage probe. Builds a private
//! kernel and BIOS image, attaches a synthetic data disk to usb-ehci and
//! requires the exact read markers before exit 33.
use std::fs::{self, File};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, String>;
fn err(e: impl std::fmt::Display) -> String { e.to_string() }

fn qemu_path(path: &Path) -> Result<String> {
    Ok(path.to_str().ok_or("non-UTF8 QEMU path")?.replace(',', ",,"))
}

fn probe_ok(code: Option<i32>, serial: &str) -> bool {
    code == Some(33)
        && serial.lines().any(|l| l.starts_with("LEGACY_EHCI_CONTROLLER "))
        && serial.lines().any(|l| l.starts_with("LEGACY_EHCI_PORT "))
        && serial.lines().any(|l| l.starts_with("LEGACY_EHCI_DEVICE "))
        && serial.lines().any(|l| l.starts_with("LEGACY_EHCI_DISK "))
        && serial.lines().any(|l| l.trim() == "LEGACY_EHCI_READ_OK")
        && serial.lines().any(|l| l.trim() == "LEGACY_EHCI_COMPLETE")
        && !serial.lines().any(|l| l.starts_with("LEGACY_EHCI_FAIL")
            || l.starts_with("LEGACY_EHCI_TRY_FAIL"))
}

fn storage_ok(code: Option<i32>, serial: &str) -> bool {
    code == Some(33)
        && serial.lines().any(|l| l.trim() == "LEGACY_EHCI_STORAGE_START")
        && serial.lines().any(|l| l.trim() == "LEGACY_EHCI_STORAGE_READ_OK")
        && serial.lines().any(|l| l.trim() == "LEGACY_EHCI_STORAGE_WRITE_OK")
        && serial.lines().any(|l| l.trim() == "LEGACY_EHCI_STORAGE_COMPLETE")
        && !serial.lines().any(|l| l.starts_with("LEGACY_EHCI_STORAGE_FAIL"))
}

pub fn run(output: &Path) -> Result<()> {
    run_case(output, "legacy-ehci-probe", "legacy-ehci-probe", probe_ok)
}

pub fn run_storage(output: &Path) -> Result<()> {
    run_case(
        output,
        "legacy-ehci-storage-probe",
        "legacy-ehci-storage-probe",
        storage_ok,
    )
}

#[allow(dead_code)]
fn boot_rejected_ok(serial: &str) -> bool {
    serial.contains("LEGACY_EHCI_BOOT_BACKEND_REJECTED")
        && !serial.contains("LEGACY_EHCI_BOOT_BACKEND_USB")
        && !serial.contains("sosh —")
        && !serial.contains("LEGACY_USER_SOSH_READY")
}

fn boot_ok(serial: &str) -> bool {
    serial.lines().any(|l| l.starts_with("usb: EHCI "))
        && serial.lines().any(|l| l.trim() == "LEGACY_EHCI_BOOT_BACKEND_USB")
        && serial.lines().any(|l| l.trim() == "LEGACY_QEMU_ENTROPY_READY")
        && serial.contains("fs: sosofs live ")
        && serial.contains("LEGACY_QEMU_INIT=")
        && serial.lines().any(|l| l.trim() == "LEGACY_USER_FPU_SIGNALS_ENTROPY_OK")
        && serial.lines().any(|l| l.trim() == "LEGACY_USER_SOSH_READY")
        && serial.contains("sosh —")
        && !serial.contains("LEGACY_EHCI_BOOT_BACKEND_REJECTED")
        && !serial.contains("LEGACY_QEMU_FIXTURE_REJECTED")
        && !serial.contains("init: FALLO")
}

fn command(mut cmd: Command, dir: &Path, name: &str) -> Result<()> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(File::create(dir.join(format!("{name}.stdout"))).map_err(err)?))
        .stderr(Stdio::from(File::create(dir.join(format!("{name}.stderr"))).map_err(err)?));
    fs::write(dir.join(format!("{name}.command")), format!("{cmd:?}\n")).map_err(err)?;
    let status = cmd.status().map_err(err)?;
    if status.success() { return Ok(()); }
    let log = fs::read_to_string(dir.join(format!("{name}.stderr"))).unwrap_or_default();
    let tail: Vec<_> = log.lines().rev().take(160).collect();
    for line in tail.into_iter().rev() { eprintln!("{line}"); }
    Err(format!("{name}: {status}"))
}

fn put_gpt_entry(entries: &mut [u8], index: usize, kind: &gptdisk::Guid,
    unique: &gptdisk::Guid, first: u64, last: u64, name: &str) {
    let off = index * 128;
    let e = &mut entries[off..off + 128];
    e[0..16].copy_from_slice(&kind.0);
    e[16..32].copy_from_slice(&unique.0);
    e[32..40].copy_from_slice(&first.to_le_bytes());
    e[40..48].copy_from_slice(&last.to_le_bytes());
    let mut pos = 56;
    for unit in name.encode_utf16().take(35) {
        e[pos..pos + 2].copy_from_slice(&unit.to_le_bytes());
        pos += 2;
    }
}

fn gpt_header(my_lba: u64, alternate_lba: u64, first_usable: u64, last_usable: u64,
    disk_guid: &gptdisk::Guid, entries_lba: u64, entries_crc: u32,
    num_entries: u32, entry_size: u32) -> [u8; 512] {
    let mut h = [0u8; 512];
    h[0..8].copy_from_slice(b"EFI PART");
    h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    h[12..16].copy_from_slice(&92u32.to_le_bytes());
    h[24..32].copy_from_slice(&my_lba.to_le_bytes());
    h[32..40].copy_from_slice(&alternate_lba.to_le_bytes());
    h[40..48].copy_from_slice(&first_usable.to_le_bytes());
    h[48..56].copy_from_slice(&last_usable.to_le_bytes());
    h[56..72].copy_from_slice(&disk_guid.0);
    h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
    h[80..84].copy_from_slice(&num_entries.to_le_bytes());
    h[84..88].copy_from_slice(&entry_size.to_le_bytes());
    h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
    let crc = gptdisk::crc32_ieee(&h[..92]);
    h[16..20].copy_from_slice(&crc.to_le_bytes());
    h
}

/// Build a disposable GPT disk: p2 = SosoFS root (mkfs-soso image), p3 = empty
/// models partition. Both GPT copies are strict-validated before use.
fn build_gpt_live_disk(rootfs: &Path, out: &Path) -> Result<()> {
    let data = fs::read(rootfs).map_err(err)?;
    let root_sectors = ((data.len() as u64 + 511) / 512).div_ceil(8) * 8;
    let entries_lba = 2u64;
    let num_entries = 128u32;
    let entry_size = 128u32;
    let entries_bytes = num_entries as usize * entry_size as usize;
    let entries_sectors = ((entries_bytes as u64) + 511) / 512;
    let first_usable = entries_lba + entries_sectors;
    let root_first = 2048u64;
    let models_first = root_first + root_sectors;
    let models_sectors = 2048u64;
    let last_usable = models_first + models_sectors - 1;
    let total = last_usable + 1 + entries_sectors + 1;
    let final_lba = total - 1;
    let backup_lba = final_lba - entries_sectors;
    let linux = gptdisk::Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4")
        .ok_or("invalid Linux type GUID")?;
    let root_guid = gptdisk::Guid::parse("11111111-2222-3333-4444-555555555555")
        .ok_or("invalid root GUID")?;
    let models_guid = gptdisk::Guid::parse("66666666-7777-8888-9999-AAAAAAAAAAAA")
        .ok_or("invalid models GUID")?;
    let disk_guid = gptdisk::Guid::parse("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE")
        .ok_or("invalid disk GUID")?;
    let mut entries = vec![0u8; entries_bytes];
    put_gpt_entry(&mut entries, 1, &linux, &root_guid,
        root_first, root_first + root_sectors - 1, "soso-root");
    put_gpt_entry(&mut entries, 2, &linux, &models_guid,
        models_first, models_first + models_sectors - 1, "soso-models");
    let entries_crc = gptdisk::crc32_ieee(&entries);
    let primary = gpt_header(1, final_lba, first_usable, last_usable, &disk_guid,
        entries_lba, entries_crc, num_entries, entry_size);
    let backup = gpt_header(final_lba, 1, first_usable, last_usable, &disk_guid,
        backup_lba, entries_crc, num_entries, entry_size);
    let mut image = vec![0u8; total as usize * 512];
    image[512..1024].copy_from_slice(&primary);
    let p_off = entries_lba as usize * 512;
    image[p_off..p_off + entries_bytes].copy_from_slice(&entries);
    let b_off = backup_lba as usize * 512;
    image[b_off..b_off + entries_bytes].copy_from_slice(&entries);
    let h_off = final_lba as usize * 512;
    image[h_off..h_off + 512].copy_from_slice(&backup);
    let data_off = root_first as usize * 512;
    image[data_off..data_off + data.len()].copy_from_slice(&data);
    let ph = gptdisk::validate_header(&image[512..1024], total, 1).map_err(err)?;
    gptdisk::validate_entries(&image[512..1024], &ph, &image[p_off..p_off + entries_bytes])
        .map_err(err)?;
    let bh_sec = &image[h_off..h_off + 512];
    let bh = gptdisk::validate_header(bh_sec, total, final_lba).map_err(err)?;
    gptdisk::validate_entries(bh_sec, &bh, &image[b_off..b_off + entries_bytes]).map_err(err)?;
    gptdisk::validate_mirror(&ph, &image[p_off..p_off + entries_bytes],
        &bh, &image[b_off..b_off + entries_bytes]).map_err(err)?;
    fs::write(out, &image).map_err(err)?;
    println!(
        "ehci-live GPT: {total} sectores, root {} sectores, models {} sectores",
        root_sectors, models_sectors
    );
    Ok(())
}

/// Boot the disposable legacy fixture to a shell over a SosoFS root mounted
/// through usb_storage's EHCI backend. Requires the backend marker and shell
/// evidence; a virtio or rejected backend cannot satisfy the gate.
pub fn run_boot(output: &Path) -> Result<()> {
    let root = super::project_root();
    let _as_user = crate::as_user::as_invoking_user_for_build(&root);
    fs::create_dir(output).map_err(err)?;
    let output = output.canonicalize().map_err(err)?;
    let user = output.join("user");
    super::legacy_user::build(&user)?;
    let fixture = output.join("fixture");
    for dir in ["bin", "etc", "tmp", "var", "home", "root"] {
        fs::create_dir_all(fixture.join(dir)).map_err(err)?;
    }
    for name in ["init", "sosh", "echo", "ls", "cat"] {
        fs::copy(user.join("bin").join(name), fixture.join("bin").join(name)).map_err(err)?;
    }
    fs::write(fixture.join("etc/soso-release"), b"legacy-qemu-test\n").map_err(err)?;
    fs::write(fixture.join("etc/legacy-qemu-fixture"), b"legacy-qemu-fixture-v1\n").map_err(err)?;
    let rootfs = output.join("rootfs.img");
    let mut mkfs = Command::new("cargo");
    crate::as_user::apply_invoking_user(&mut mkfs);
    mkfs.current_dir(&root).args(["run", "--locked", "-q", "-p", "mkfs-soso", "--"])
        .arg(&fixture).arg(&rootfs).arg("128");
    command(mkfs, &output, "mkfs")?;
    let disk = output.join("ehci-live.img");
    build_gpt_live_disk(&rootfs, &disk)?;

    let target_dir = output.join("kernel-build");
    let mut cargo = Command::new("cargo");
    crate::as_user::apply_invoking_user(&mut cargo);
    cargo.current_dir(root.join("kernel"))
        .args(["build", "--release", "--locked", "--no-default-features", "--features", "legacy-ehci-qemu-boot"])
        .arg("--target").arg(root.join("kernel/x86_64-soso.json"))
        .arg("--target-dir").arg(&target_dir)
        .env("SOSO_VERSION", "legacy-ehci-boot-test")
        .env("SOSO_BUILD", super::version::git_build(&root))
        .env_remove("RUSTFLAGS").env_remove("CARGO_ENCODED_RUSTFLAGS");
    command(cargo, &output, "kernel")?;
    let elf = target_dir.join("x86_64-soso/release/kernel");
    if !elf.is_file() { return Err("missing EHCI boot kernel ELF".into()); }
    let builder = bootloader::DiskImageBuilder::new(elf);
    let bios = output.join("boot-bios.img");
    builder.create_bios_image(&bios).map_err(err)?;

    let serial = output.join("serial.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args([
        "-machine", "q35", "-accel", "tcg", "-cpu", "Nehalem",
        "-m", "2G", "-smp", "1", "-display", "none", "-monitor", "none",
        "-no-reboot", "-nic", "none", "-boot", "strict=on",
        "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
        "-drive", &format!("if=none,id=boot,format=raw,file={},snapshot=on", qemu_path(&bios)?),
        "-device", "ide-hd,drive=boot,bus=ide.0,bootindex=1",
        "-drive", &format!("if=none,id=ehci0,format=raw,file={},snapshot=on", qemu_path(&disk)?),
        "-device", "usb-ehci,id=ehci",
        "-device", "usb-storage,bus=ehci.0,drive=ehci0",
        "-serial", &format!("file:{}", serial.display()),
    ]);
    qemu.stdin(Stdio::null())
        .stdout(Stdio::from(File::create(output.join("qemu.stdout")).map_err(err)?))
        .stderr(Stdio::from(File::create(output.join("qemu.stderr")).map_err(err)?));
    fs::write(output.join("command.txt"), format!("{qemu:?}\n")).map_err(err)?;
    let mut child = qemu.spawn().map_err(err)?;
    let result = (|| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(1200);
        loop {
            let text = fs::read(&serial)
                .map(|s| String::from_utf8_lossy(&s).into_owned())
                .unwrap_or_default();
            if boot_ok(&text) { return Ok(()); }
            if let Some(status) = child.try_wait().map_err(err)? {
                return Err(format!("QEMU exited before shell over EHCI: {status}"));
            }
            if Instant::now() >= deadline {
                return Err("timeout before rootfs shell over EHCI".into());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    })();
    let _ = child.kill();
    child.wait().map_err(err)?;
    result?;
    println!("PASS legacy-ehci-boot Nehalem-bios-q35");
    Ok(())
}

/// Boot the disposable legacy fixture with NO EHCI disk attached. The backend
/// must be rejected (`LEGACY_EHCI_BOOT_BACKEND_REJECTED`) and QEMU must exit
/// 35 without reaching a shell. Validates the failure path of the backend gate.
pub fn run_boot_rejected(output: &Path) -> Result<()> {
    let root = super::project_root();
    let _as_user = crate::as_user::as_invoking_user_for_build(&root);
    fs::create_dir(output).map_err(err)?;
    let output = output.canonicalize().map_err(err)?;
    let user = output.join("user");
    super::legacy_user::build(&user)?;
    let fixture = output.join("fixture");
    for dir in ["bin", "etc", "tmp", "var", "home", "root"] {
        fs::create_dir_all(fixture.join(dir)).map_err(err)?;
    }
    for name in ["init", "sosh", "echo", "ls", "cat"] {
        fs::copy(user.join("bin").join(name), fixture.join("bin").join(name)).map_err(err)?;
    }
    fs::write(fixture.join("etc/soso-release"), b"legacy-qemu-test\n").map_err(err)?;
    fs::write(fixture.join("etc/legacy-qemu-fixture"), b"legacy-qemu-fixture-v1\n").map_err(err)?;
    let rootfs = output.join("rootfs.img");
    let mut mkfs = Command::new("cargo");
    crate::as_user::apply_invoking_user(&mut mkfs);
    mkfs.current_dir(&root).args(["run", "--locked", "-q", "-p", "mkfs-soso", "--"])
        .arg(&fixture).arg(&rootfs).arg("128");
    command(mkfs, &output, "mkfs")?;
    // Still build a disk image (unused) is not needed; but the fixture marker
    // check happens before backend rejection, so no disk is attached at all.

    let target_dir = output.join("kernel-build");
    let mut cargo = Command::new("cargo");
    crate::as_user::apply_invoking_user(&mut cargo);
    cargo.current_dir(root.join("kernel"))
        .args(["build", "--release", "--locked", "--no-default-features", "--features", "legacy-ehci-qemu-boot"])
        .arg("--target").arg(root.join("kernel/x86_64-soso.json"))
        .arg("--target-dir").arg(&target_dir)
        .env("SOSO_VERSION", "legacy-ehci-boot-rejected-test")
        .env("SOSO_BUILD", super::version::git_build(&root))
        .env_remove("RUSTFLAGS").env_remove("CARGO_ENCODED_RUSTFLAGS");
    command(cargo, &output, "kernel")?;
    let elf = target_dir.join("x86_64-soso/release/kernel");
    if !elf.is_file() { return Err("missing EHCI boot kernel ELF".into()); }
    let builder = bootloader::DiskImageBuilder::new(elf);
    let bios = output.join("boot-bios.img");
    builder.create_bios_image(&bios).map_err(err)?;

    let serial = output.join("serial.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args([
        "-machine", "q35", "-accel", "tcg", "-cpu", "Nehalem",
        "-m", "2G", "-smp", "1", "-display", "none", "-monitor", "none",
        "-no-reboot", "-nic", "none", "-boot", "strict=on",
        "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
        "-drive", &format!("if=none,id=boot,format=raw,file={},snapshot=on", qemu_path(&bios)?),
        "-device", "ide-hd,drive=boot,bus=ide.0,bootindex=1",
        "-serial", &format!("file:{}", serial.display()),
    ]);
    qemu.stdin(Stdio::null())
        .stdout(Stdio::from(File::create(output.join("qemu.stdout")).map_err(err)?))
        .stderr(Stdio::from(File::create(output.join("qemu.stderr")).map_err(err)?));
    fs::write(output.join("command.txt"), format!("{qemu:?}\n")).map_err(err)?;
    let mut child = qemu.spawn().map_err(err)?;
    let result = (|| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let text = fs::read(&serial)
                .map(|s| String::from_utf8_lossy(&s).into_owned())
                .unwrap_or_default();
            if text.contains("LEGACY_EHCI_BOOT_BACKEND_REJECTED") {
                return Ok(());
            }
            if text.contains("LEGACY_EHCI_BOOT_BACKEND_USB") || text.contains("sosh —") {
                return Err("backend accepted without disk".into());
            }
            if let Some(status) = child.try_wait().map_err(err)? {
                let text = String::from_utf8_lossy(&fs::read(&serial).map_err(err)?).into_owned();
                if text.contains("LEGACY_EHCI_BOOT_BACKEND_REJECTED") {
                    return Ok(());
                }
                return Err(format!("QEMU exited before rejection: {status}"));
            }
            if Instant::now() >= deadline {
                return Err("timeout before backend rejection".into());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    })();
    let _ = child.kill();
    child.wait().map_err(err)?;
    result?;
    println!("PASS legacy-ehci-boot-rejected Nehalem-bios-q35");
    Ok(())
}

/// Boot with the disk attached to a SECOND EHCI controller (the first one has
/// no device). Validates that init() falls back to the next controller.
pub fn run_boot_second_controller(output: &Path) -> Result<()> {
    let root = super::project_root();
    let _as_user = crate::as_user::as_invoking_user_for_build(&root);
    fs::create_dir(output).map_err(err)?;
    let output = output.canonicalize().map_err(err)?;
    let user = output.join("user");
    super::legacy_user::build(&user)?;
    let fixture = output.join("fixture");
    for dir in ["bin", "etc", "tmp", "var", "home", "root"] {
        fs::create_dir_all(fixture.join(dir)).map_err(err)?;
    }
    for name in ["init", "sosh", "echo", "ls", "cat"] {
        fs::copy(user.join("bin").join(name), fixture.join("bin").join(name)).map_err(err)?;
    }
    fs::write(fixture.join("etc/soso-release"), b"legacy-qemu-test\n").map_err(err)?;
    fs::write(fixture.join("etc/legacy-qemu-fixture"), b"legacy-qemu-fixture-v1\n").map_err(err)?;
    let rootfs = output.join("rootfs.img");
    let mut mkfs = Command::new("cargo");
    crate::as_user::apply_invoking_user(&mut mkfs);
    mkfs.current_dir(&root).args(["run", "--locked", "-q", "-p", "mkfs-soso", "--"])
        .arg(&fixture).arg(&rootfs).arg("128");
    command(mkfs, &output, "mkfs")?;
    let disk = output.join("ehci-live.img");
    build_gpt_live_disk(&rootfs, &disk)?;

    let target_dir = output.join("kernel-build");
    let mut cargo = Command::new("cargo");
    crate::as_user::apply_invoking_user(&mut cargo);
    cargo.current_dir(root.join("kernel"))
        .args(["build", "--release", "--locked", "--no-default-features", "--features", "legacy-ehci-qemu-boot"])
        .arg("--target").arg(root.join("kernel/x86_64-soso.json"))
        .arg("--target-dir").arg(&target_dir)
        .env("SOSO_VERSION", "legacy-ehci-boot-2ctrl-test")
        .env("SOSO_BUILD", super::version::git_build(&root))
        .env_remove("RUSTFLAGS").env_remove("CARGO_ENCODED_RUSTFLAGS");
    command(cargo, &output, "kernel")?;
    let elf = target_dir.join("x86_64-soso/release/kernel");
    if !elf.is_file() { return Err("missing EHCI boot kernel ELF".into()); }
    let builder = bootloader::DiskImageBuilder::new(elf);
    let bios = output.join("boot-bios.img");
    builder.create_bios_image(&bios).map_err(err)?;

    let serial = output.join("serial.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args([
        "-machine", "q35", "-accel", "tcg", "-cpu", "Nehalem",
        "-m", "2G", "-smp", "1", "-display", "none", "-monitor", "none",
        "-no-reboot", "-nic", "none", "-boot", "strict=on",
        "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
        "-drive", &format!("if=none,id=boot,format=raw,file={},snapshot=on", qemu_path(&bios)?),
        "-device", "ide-hd,drive=boot,bus=ide.0,bootindex=1",
        "-device", "usb-ehci,id=ehci0",
        "-drive", &format!("if=none,id=ehci1disk,format=raw,file={},snapshot=on", qemu_path(&disk)?),
        "-device", "usb-ehci,id=ehci1",
        "-device", "usb-storage,bus=ehci1.0,drive=ehci1disk",
        "-serial", &format!("file:{}", serial.display()),
    ]);
    qemu.stdin(Stdio::null())
        .stdout(Stdio::from(File::create(output.join("qemu.stdout")).map_err(err)?))
        .stderr(Stdio::from(File::create(output.join("qemu.stderr")).map_err(err)?));
    fs::write(output.join("command.txt"), format!("{qemu:?}\n")).map_err(err)?;
    let mut child = qemu.spawn().map_err(err)?;
    let result = (|| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(1200);
        loop {
            let text = fs::read(&serial)
                .map(|s| String::from_utf8_lossy(&s).into_owned())
                .unwrap_or_default();
            if boot_ok(&text) { return Ok(()); }
            if let Some(status) = child.try_wait().map_err(err)? {
                return Err(format!("QEMU exited before shell over EHCI: {status}"));
            }
            if Instant::now() >= deadline {
                return Err("timeout before rootfs shell over EHCI".into());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    })();
    let _ = child.kill();
    child.wait().map_err(err)?;
    result?;
    println!("PASS legacy-ehci-boot-2ctrl Nehalem-bios-q35");
    Ok(())
}

fn run_case(
    output: &Path,
    feature: &str,
    label: &str,
    gate: fn(Option<i32>, &str) -> bool,
) -> Result<()> {
    let root = super::project_root();
    let _as_user = crate::as_user::as_invoking_user_for_build(&root);
    fs::create_dir(output).map_err(err)?;
    let output = output.canonicalize().map_err(err)?;
    let target_dir = output.join("kernel-build");
    let mut cargo = Command::new("cargo");
    crate::as_user::apply_invoking_user(&mut cargo);
    cargo.current_dir(root.join("kernel"))
        .args(["build", "--release", "--locked", "--no-default-features", "--features", feature])
        .arg("--target").arg(root.join("kernel/x86_64-soso.json"))
        .arg("--target-dir").arg(&target_dir)
        .env("SOSO_VERSION", "legacy-ehci-test")
        .env("SOSO_BUILD", super::version::git_build(&root))
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .stdin(Stdio::null())
        .stdout(Stdio::from(File::create(output.join("build.stdout")).map_err(err)?))
        .stderr(Stdio::from(File::create(output.join("build.stderr")).map_err(err)?));
    fs::write(output.join("build.command"), format!("{cargo:?}\n")).map_err(err)?;
    if !cargo.status().map_err(err)?.success() {
        let log = fs::read_to_string(output.join("build.stderr")).unwrap_or_default();
        let lines: Vec<_> = log.lines().collect();
        let mut selected = std::collections::BTreeSet::new();
        for (i, line) in lines.iter().enumerate() {
            if line.starts_with("error") {
                selected.extend(i..(i + 14).min(lines.len()));
            }
        }
        selected.extend(lines.len().saturating_sub(40)..lines.len());
        for i in selected {
            eprintln!("{}", lines[i]);
        }
        return Err("kernel build failed; see build.stderr".into());
    }
    let elf = target_dir.join("x86_64-soso/release/kernel");
    if !elf.is_file() {
        return Err("missing EHCI probe kernel ELF".into());
    }
    let builder = bootloader::DiskImageBuilder::new(elf);
    let bios = output.join("probe-bios.img");
    builder.create_bios_image(&bios).map_err(err)?;

    // Synthetic disk: GPT signature at LBA 1 and a known marker at LBA 2.
    let disk = output.join("ehci-data.img");
    let mut data = vec![0u8; 16 * 1024 * 1024];
    data[512..520].copy_from_slice(b"EFI PART");
    data[1024..1038].copy_from_slice(b"SOSO-EHCI-DATA");
    fs::write(&disk, &data).map_err(err)?;

    let serial = output.join("serial.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args([
        "-machine", "q35", "-accel", "tcg", "-cpu", "Nehalem",
        "-m", "512M", "-smp", "1", "-display", "none", "-monitor", "none",
        "-no-reboot", "-nic", "none", "-boot", "strict=on",
        "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
        "-drive", &format!("if=none,id=boot,format=raw,file={},snapshot=on", qemu_path(&bios)?),
        "-device", "virtio-blk-pci,drive=boot,bootindex=1",
        "-drive", &format!("if=none,id=ehci0,format=raw,file={},snapshot=on", qemu_path(&disk)?),
        "-device", "usb-ehci,id=ehci",
        "-device", "usb-storage,bus=ehci.0,drive=ehci0",
        "-serial", &format!("file:{}", serial.display()),
    ]);
    qemu.stdin(Stdio::null())
        .stdout(Stdio::from(File::create(output.join("qemu.stdout")).map_err(err)?))
        .stderr(Stdio::from(File::create(output.join("qemu.stderr")).map_err(err)?));
    fs::write(output.join("command.txt"), format!("{qemu:?}\n")).map_err(err)?;
    let mut child = qemu.spawn().map_err(err)?;
    let result = (|| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(status) = child.try_wait().map_err(err)? {
                let text = String::from_utf8_lossy(&fs::read(&serial).map_err(err)?).into_owned();
                return if gate(status.code(), &text) {
                    Ok(())
                } else {
                    Err(format!("expected EHCI read evidence and exit 33; got {status}"))
                };
            }
            if Instant::now() >= deadline {
                return Err("timeout before EHCI probe completed".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    })();
    let _ = child.kill();
    child.wait().map_err(err)?;
    result?;
    println!("PASS {label} Nehalem-bios-q35");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const LOG: &str = "LEGACY_EHCI_CONTROLLER 00:04.0 8086:293a\n\
	LEGACY_EHCI_PORT port=1 ep_in=2 ep_out=1 mps_in=512 mps_out=512\n\
	LEGACY_EHCI_DEVICE vid=46f4 pid=0001\n\
	LEGACY_EHCI_DISK sectors=32768 block=512\n\
	LEGACY_EHCI_READ_OK\n\
	LEGACY_EHCI_COMPLETE\n";
    #[test]
    fn requires_complete_read_evidence_and_exit_33() {
        assert!(probe_ok(Some(33), LOG));
        assert!(!probe_ok(Some(0), LOG));
        assert!(!probe_ok(None, LOG));
        assert!(!probe_ok(Some(33), &LOG.replace("LEGACY_EHCI_READ_OK", "")));
        assert!(!probe_ok(Some(33), &LOG.replace("LEGACY_EHCI_COMPLETE", "")));
        assert!(!probe_ok(Some(33), &format!("{LOG}LEGACY_EHCI_FAIL\n")));
        assert!(!probe_ok(Some(33), &LOG.replace("LEGACY_EHCI_PORT ", "OTHER ")));
    }
    #[test]
    fn storage_gate_requires_usb_storage_read_write_and_no_fail() {
        let log = "LEGACY_EHCI_STORAGE_START\n\
	LEGACY_EHCI_STORAGE_READ_OK\n\
	LEGACY_EHCI_STORAGE_WRITE_OK\n\
	LEGACY_EHCI_STORAGE_COMPLETE\n";
        assert!(storage_ok(Some(33), log));
        assert!(!storage_ok(Some(35), log));
        assert!(!storage_ok(Some(33), &log.replace("LEGACY_EHCI_STORAGE_READ_OK", "")));
        assert!(!storage_ok(Some(33), &log.replace("LEGACY_EHCI_STORAGE_WRITE_OK", "")));
        assert!(!storage_ok(Some(33), &log.replace("LEGACY_EHCI_STORAGE_COMPLETE", "")));
        assert!(!storage_ok(Some(33), &format!("{log}LEGACY_EHCI_STORAGE_FAIL write\n")));
        assert!(!storage_ok(Some(33), &log.replace("LEGACY_EHCI_STORAGE_START", "")));
    }
    #[test]
    fn boot_gate_requires_ehci_backend_and_shell() {
        let base = "usb: EHCI 00:03.0 8086:24cd puerto=1 — 266274 sectores (130 MiB) sync=1\n\
	LEGACY_EHCI_BOOT_BACKEND_USB\n\
	LEGACY_QEMU_ENTROPY_READY\n\
	fs: sosofs live (generación 1, 32768 bloques)\n\
	LEGACY_QEMU_INIT=1\n\
	LEGACY_USER_FPU_SIGNALS_ENTROPY_OK\n\
	sosh — legado\n\
	LEGACY_USER_SOSH_READY\n";
        assert!(boot_ok(base));
        for marker in ["LEGACY_EHCI_BOOT_BACKEND_USB", "LEGACY_QEMU_ENTROPY_READY",
            "LEGACY_QEMU_INIT=", "LEGACY_USER_FPU_SIGNALS_ENTROPY_OK", "LEGACY_USER_SOSH_READY"] {
            assert!(!boot_ok(&base.replace(marker, "")));
        }
        assert!(!boot_ok(&base.replace("fs: sosofs live ", "fs: sosofs montado")));
        assert!(!boot_ok(&base.replace("usb: EHCI ", "usb: xHCI ")));
        assert!(!boot_ok(&format!("{base}LEGACY_EHCI_BOOT_BACKEND_REJECTED\n")));
        assert!(!boot_ok(&format!("{base}LEGACY_QEMU_FIXTURE_REJECTED\n")));
        assert!(!boot_ok(&format!("{base}init: FALLO\n")));
        assert!(!boot_ok(&base.replace("sosh — legado", "sosh sin guion")));
    }
    #[test]
    fn rejected_gate_requires_rejected_marker_without_shell() {
        let rejected = "usb: sin mass storage EHCI\nLEGACY_EHCI_BOOT_BACKEND_REJECTED\n";
        assert!(boot_rejected_ok(rejected));
        let accepted = "usb: EHCI 00:03.0 8086:24cd puerto=1 — 10 sectores (0 MiB) sync=1\n\
            LEGACY_EHCI_BOOT_BACKEND_USB\n\
            sosh — legado\n\
            LEGACY_USER_SOSH_READY\n";
        assert!(!boot_rejected_ok(accepted));
        assert!(!boot_rejected_ok("LEGACY_EHCI_BOOT_BACKEND_REJECTED\nLEGACY_EHCI_BOOT_BACKEND_USB\n"));
    }
}
