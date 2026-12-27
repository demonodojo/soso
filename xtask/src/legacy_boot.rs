//! Isolated full legacy kernel/userspace test fixture. No external image,
//! network, native hardware, Sal, OTA or release artifacts.
use std::fs::{self, File};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
type Result<T> = std::result::Result<T, String>;
fn err(e: impl std::fmt::Display) -> String { e.to_string() }

fn command(mut cmd: Command, dir: &Path, name: &str) -> Result<()> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(File::create(dir.join(format!("{name}.stdout"))).map_err(err)?))
        .stderr(Stdio::from(File::create(dir.join(format!("{name}.stderr"))).map_err(err)?));
    fs::write(dir.join(format!("{name}.command")), format!("{cmd:?}\n")).map_err(err)?;
    let status = cmd.status().map_err(err)?;
    if status.success() { return Ok(()); }
    // Preserve full artifacts and also expose compiler diagnostics in CI.
    let log = fs::read_to_string(dir.join(format!("{name}.stderr"))).unwrap_or_default();
    let tail: Vec<_> = log.lines().rev().take(180).collect();
    for line in tail.into_iter().rev() { eprintln!("{line}"); }
    Err(format!("{name}: {status}"))
}
fn qpath(path: &Path) -> Result<String> {
    Ok(path.to_str().ok_or("QEMU path not UTF-8")?.replace(',', ",,"))
}
fn line(log: &str, marker: &str) -> bool { log.lines().any(|s| s.trim() == marker) }
fn accepted(log: &str, cpus: u32) -> bool {
    line(log, "LEGACY_QEMU_ENTROPY_READY")
        && line(log, &format!("LEGACY_QEMU_CPUS={cpus}"))
        && log.contains("fs: sosofs montado")
        && log.contains("LEGACY_QEMU_INIT=")
        && line(log, "LEGACY_USER_FPU_SIGNALS_ENTROPY_OK")
        && line(log, "LEGACY_USER_SOSH_READY")
        && log.contains("sosh —")
        && !log.contains("init: FALLO")
}
fn refused(log: &str, code: Option<i32>) -> bool {
    code == Some(35) && line(log, "LEGACY_QEMU_ENTROPY_REQUIRED")
        && !log.contains("LEGACY_QEMU_INIT=")
}

pub fn run(output: &Path) -> Result<()> {
    run_inner(output, false)
}

pub fn run_jitter(output: &Path) -> Result<()> {
    run_inner(output, true)
}

fn run_inner(output: &Path, jitter: bool) -> Result<()> {
    let root = super::project_root();
    let _as_user = crate::as_user::as_invoking_user_for_build(&root);
    let (ovmf_code, ovmf_vars) = super::ovmf_paths().ok_or("OVMF code/vars not found")?;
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
    let data = output.join("rootfs.img");
    let mut mkfs = Command::new("cargo");
    crate::as_user::apply_invoking_user(&mut mkfs);
    mkfs.current_dir(&root).args(["run", "--locked", "-q", "-p", "mkfs-soso", "--"])
        .arg(&fixture).arg(&data).arg("128");
    command(mkfs, &output, "mkfs")?;
    // Host fixture builder writes fresh SSH seeds. Keep them out of shared
    // normal rootfs and do not upload the fixture images as CI artifacts.
    let target_dir = output.join("kernel-build");
    let mut cargo = Command::new("cargo");
    crate::as_user::apply_invoking_user(&mut cargo);
    cargo.current_dir(root.join("kernel"))
        .args(["build", "--release", "--locked", "--no-default-features", "--features", if jitter { "legacy-jitter-qemu-boot" } else { "legacy-qemu-boot" }])
        .arg("--target").arg(root.join("kernel/x86_64-soso.json"))
        .arg("--target-dir").arg(&target_dir)
        .env("SOSO_VERSION", "legacy-qemu-test")
        .env("SOSO_BUILD", super::version::git_build(&root))
        .env_remove("RUSTFLAGS").env_remove("CARGO_ENCODED_RUSTFLAGS");
    command(cargo, &output, "kernel")?;
    let elf = target_dir.join("x86_64-soso/release/kernel");
    if !elf.is_file() { return Err("missing legacy kernel ELF".into()); }
    let builder = bootloader::DiskImageBuilder::new(elf);
    let bios = output.join("boot-bios.img");
    let uefi = output.join("boot-uefi.img");
    builder.create_bios_image(&bios).map_err(err)?;
    builder.create_uefi_image(&uefi).map_err(err)?;
    let mut failures = Vec::new();
    let mut count = 0;
    for cpu in ["Nehalem", "SandyBridge", "Haswell", "max"] {
        if jitter && cpu != "Nehalem" { continue; }
        for (fw, image) in [("bios", &bios), ("uefi", &uefi)] {
            // 1/2/4 CPUs on Nehalem; other models exercise the same baseline
            // profile (FX forced) at 2 CPUs. Modern XSAVE has its own suites.
            let counts: &[u32] = if cpu == "Nehalem" { &[1, 2, 4] } else { &[2] };
            for &cpus in counts {
                count += 1;
                let name = format!("{cpu}-{fw}-smp{cpus}");
                let result = run_one(&output.join(&name), cpu, fw, cpus, true, jitter, image, &data, &ovmf_code, &ovmf_vars);
                match result {
                    Ok(()) => println!("PASS {name}"),
                    Err(e) => { eprintln!("FAIL {name}: {e}"); failures.push(format!("{name}: {e}")); }
                }
            }
        }
    }
    // Must fail before starting init if no entropy source exists.
    if !jitter {
        count += 1;
        let name = "Nehalem-uefi-no-entropy";
        match run_one(&output.join(name), "Nehalem", "uefi", 1, false, false, &uefi, &data, &ovmf_code, &ovmf_vars) {
            Ok(()) => println!("PASS {name}"),
            Err(e) => failures.push(format!("{name}: {e}")),
        }
    } else {
        // Separate builds inject a failure at initial seeding and reseeding.
        for (feature, name) in [("legacy-jitter-qemu-fail", "Nehalem-bios-jitter-failed"),
            ("legacy-jitter-qemu-fail-reseed", "Nehalem-bios-jitter-reseed-failed")] {
            let mut cargo = Command::new("cargo");
            crate::as_user::apply_invoking_user(&mut cargo);
            cargo.current_dir(root.join("kernel"))
                .args(["build", "--release", "--locked", "--no-default-features", "--features", feature])
                .arg("--target").arg(root.join("kernel/x86_64-soso.json"))
                .arg("--target-dir").arg(&target_dir)
                .env("SOSO_VERSION", "legacy-qemu-test")
                .env("SOSO_BUILD", super::version::git_build(&root))
                .env_remove("RUSTFLAGS").env_remove("CARGO_ENCODED_RUSTFLAGS");
            command(cargo, &output, &format!("kernel-{name}"))?;
            let builder = bootloader::DiskImageBuilder::new(target_dir.join("x86_64-soso/release/kernel"));
            let failure_bios = output.join(format!("{name}.img"));
            builder.create_bios_image(&failure_bios).map_err(err)?;
            count += 1;
            match run_one(&output.join(name), "Nehalem", "bios", 1, false, true, &failure_bios, &data, &ovmf_code, &ovmf_vars) {
                Ok(()) => println!("PASS {name}"),
                Err(e) => failures.push(format!("{name}: {e}")),
            }
        }
        // Lifecycle executor: expiry is refused until a safe-context reseed,
        // and an injected periodic failure stays rejected.
        for (feature, name, reseeded) in [
            ("legacy-jitter-qemu-lifecycle", "Nehalem-bios-jitter-lifecycle", true),
            ("legacy-jitter-qemu-periodic-fail", "Nehalem-bios-jitter-periodic-fail", false),
        ] {
            let mut cargo = Command::new("cargo");
            crate::as_user::apply_invoking_user(&mut cargo);
            cargo.current_dir(root.join("kernel"))
                .args(["build", "--release", "--locked", "--no-default-features", "--features", feature])
                .arg("--target").arg(root.join("kernel/x86_64-soso.json"))
                .arg("--target-dir").arg(&target_dir)
                .env("SOSO_VERSION", "legacy-qemu-test")
                .env("SOSO_BUILD", super::version::git_build(&root))
                .env_remove("RUSTFLAGS").env_remove("CARGO_ENCODED_RUSTFLAGS");
            command(cargo, &output, &format!("kernel-{name}"))?;
            let builder = bootloader::DiskImageBuilder::new(target_dir.join("x86_64-soso/release/kernel"));
            let bios = output.join(format!("{name}.img"));
            builder.create_bios_image(&bios).map_err(err)?;
            count += 1;
            match run_lifecycle(&output.join(name), &bios, reseeded) {
                Ok(()) => println!("PASS {name}"),
                Err(e) => failures.push(format!("{name}: {e}")),
            }
        }
    }
    fs::write(output.join("result.txt"),
        format!("PASS {}/{}\n{}\n", count - failures.len(), count, failures.join("\n"))).map_err(err)?;
    if failures.is_empty() { Ok(()) } else { Err(failures.join("; ")) }
}

fn lifecycle_ok(log: &str, code: Option<i32>, reseeded: bool) -> bool {
    code == Some(33)
        && line(log, "LEGACY_JITTER_QEMU_SEEDED")
        && line(log, "LEGACY_JITTER_LIFECYCLE_EXPIRED_BEFORE_RESEED")
        && line(log, "LEGACY_JITTER_LIFECYCLE_OK") == reseeded
        && line(log, "LEGACY_JITTER_QEMU_RESEEDED") == reseeded
        && line(log, "LEGACY_JITTER_QEMU_EXPIRED") == !reseeded
        && line(log, "LEGACY_JITTER_LIFECYCLE_REJECTED") == !reseeded
        && !log.contains("LEGACY_JITTER_LIFECYCLE_SERVED_STALE")
        && !log.contains("LEGACY_JITTER_LIFECYCLE_UNEXPECTED_PASS")
}

fn run_lifecycle(dir: &Path, boot: &Path, reseeded: bool) -> Result<()> {
    fs::create_dir(dir).map_err(err)?;
    let serial = dir.join("serial.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", "q35", "-accel", "tcg", "-cpu", "Nehalem", "-m", "2G", "-smp", "1",
        "-display", "none", "-monitor", "none", "-no-reboot", "-nic", "none",
        "-boot", "strict=on", "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
        "-drive", &format!("if=none,id=boot,format=raw,file={},snapshot=on", qpath(boot)?),
        "-device", "ide-hd,drive=boot,bus=ide.0,bootindex=1",
        "-serial", &format!("file:{}", serial.display())]);
    qemu.stdin(Stdio::null())
        .stdout(Stdio::from(File::create(dir.join("qemu.stdout")).map_err(err)?))
        .stderr(Stdio::from(File::create(dir.join("qemu.stderr")).map_err(err)?));
    fs::write(dir.join("command.txt"), format!("{qemu:?}\n")).map_err(err)?;
    let mut child = qemu.spawn().map_err(err)?;
    let end = Instant::now() + Duration::from_secs(120);
    let result = loop {
        if let Some(status) = child.try_wait().map_err(err)? {
            let log = fs::read(&serial).map(|s| String::from_utf8_lossy(&s).into_owned()).unwrap_or_default();
            break if lifecycle_ok(&log, status.code(), reseeded) { Ok(()) }
                else { Err(format!("unexpected lifecycle result: {status}")) };
        }
        if Instant::now() >= end { break Err("timeout before lifecycle evidence".into()); }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = child.kill();
    child.wait().map_err(err)?;
    result
}

fn run_one(dir: &Path, cpu: &str, fw: &str, cpus: u32, rng: bool, jitter: bool, boot: &Path, data: &Path,
    ovmf_code: &Path, ovmf_vars: &Path) -> Result<()> {
    fs::create_dir(dir).map_err(err)?;
    let serial = dir.join("serial.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", "q35", "-accel", "tcg", "-cpu", cpu, "-m", "2G", "-smp", &cpus.to_string(),
        "-display", "none", "-monitor", "none", "-no-reboot", "-nic", "none",
        "-boot", "strict=on", "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"]);
    if fw == "uefi" {
        let vars = dir.join("OVMF_VARS.fd");
        fs::copy(ovmf_vars, &vars).map_err(err)?;
        qemu.args(["-drive", &format!("if=pflash,format=raw,readonly=on,file={}", qpath(ovmf_code)?),
            "-drive", &format!("if=pflash,format=raw,file={}", qpath(&vars)?)]);
    }
    // The bootloader disk is not a virtio disk: the kernel must discover
    // exactly one virtio block device, the disposable native root.
    qemu.args(["-drive", &format!("if=none,id=boot,format=raw,file={},snapshot=on", qpath(boot)?),
        "-device", "ide-hd,drive=boot,bus=ide.0,bootindex=1",
        "-drive", &format!("if=none,id=root,format=raw,file={},snapshot=on", qpath(data)?),
        "-device", "virtio-blk-pci,drive=root",
        "-serial", &format!("file:{}", serial.display())]);
    if rng && !jitter {
        qemu.args(["-object", "rng-random,id=rng0,filename=/dev/urandom",
            "-device", "virtio-rng-pci,rng=rng0"]);
    }
    qemu.stdin(Stdio::null())
        .stdout(Stdio::from(File::create(dir.join("qemu.stdout")).map_err(err)?))
        .stderr(Stdio::from(File::create(dir.join("qemu.stderr")).map_err(err)?));
    fs::write(dir.join("command.txt"), format!("{qemu:?}\n")).map_err(err)?;
    let mut child = qemu.spawn().map_err(err)?;
    let result = (|| -> Result<()> {
        let end = Instant::now() + Duration::from_secs(240);
        loop {
            let log = fs::read(&serial).map(|s| String::from_utf8_lossy(&s).into_owned()).unwrap_or_default();
            if rng && accepted(&log, cpus) && (!jitter || line(&log, "LEGACY_JITTER_QEMU_SEEDED")) { return Ok(()); }
            if let Some(status) = child.try_wait().map_err(err)? {
                let log = fs::read(&serial).map(|s| String::from_utf8_lossy(&s).into_owned()).unwrap_or_default();
                if !rng && refused(&log, status.code()) {
                    // This case must have reached reseeding; an unrelated
                    // startup failure must not make its negative test pass.
                    let reseed_case = dir.file_name().is_some_and(|s| s == "Nehalem-bios-jitter-reseed-failed");
                    if !reseed_case || line(&log, "LEGACY_JITTER_QEMU_INITIALIZED") { return Ok(()); }
                }
                return Err(format!("QEMU exited before expected result: {status}"));
            }
            if Instant::now() >= end { return Err("timeout before required evidence".into()); }
            std::thread::sleep(Duration::from_millis(250));
        }
    })();
    let _ = child.kill();
    child.wait().map_err(err)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gate_requires_root_shell_test_and_exact_smp_count() {
        let log = "LEGACY_QEMU_ENTROPY_READY\nLEGACY_QEMU_CPUS=2\nfs: sosofs montado\nLEGACY_QEMU_INIT=1\nLEGACY_USER_FPU_SIGNALS_ENTROPY_OK\nsosh —\nLEGACY_USER_SOSH_READY\n";
        assert!(accepted(log, 2));
        assert!(!accepted(log, 4));
        for marker in ["LEGACY_QEMU_ENTROPY_READY", "fs: sosofs montado", "LEGACY_USER_FPU_SIGNALS_ENTROPY_OK", "LEGACY_USER_SOSH_READY"] {
            assert!(!accepted(&log.replace(marker, ""), 2));
        }
        assert!(!accepted(&format!("{log}init: FALLO"), 2));
        assert!(refused("LEGACY_QEMU_ENTROPY_REQUIRED\n", Some(35)));
        assert!(!refused("LEGACY_QEMU_ENTROPY_REQUIRED\nLEGACY_QEMU_INIT=1", Some(35)));
        assert!(!refused("LEGACY_QEMU_ENTROPY_REQUIRED\n", Some(0)));
    }
    #[test]
    fn lifecycle_gate_requires_expiry_and_selected_reseed_outcome() {
        let base = "LEGACY_JITTER_QEMU_SEEDED\nLEGACY_JITTER_LIFECYCLE_EXPIRED_BEFORE_RESEED\n";
        let ok = format!("{base}LEGACY_JITTER_QEMU_RESEEDED\nLEGACY_JITTER_LIFECYCLE_OK\n");
        let rejected = format!("{base}LEGACY_JITTER_QEMU_EXPIRED\nLEGACY_JITTER_LIFECYCLE_REJECTED\n");
        assert!(lifecycle_ok(&ok, Some(33), true));
        assert!(!lifecycle_ok(&ok, Some(33), false));
        assert!(lifecycle_ok(&rejected, Some(33), false));
        assert!(!lifecycle_ok(&rejected, Some(33), true));
        assert!(!lifecycle_ok(&ok, Some(35), true));
        assert!(!lifecycle_ok(&format!("{ok}LEGACY_JITTER_LIFECYCLE_SERVED_STALE\n"), Some(33), true));
        assert!(!lifecycle_ok(base, Some(33), true));
    }
}
