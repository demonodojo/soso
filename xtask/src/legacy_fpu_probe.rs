//! QEMU-only early-stop FXSAVE probe. Separate cargo target and boot images,
//! never writes the normal target/kernel or target/soso-{bios,uefi}.img.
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
    code == Some(33) && serial.lines().any(|line| line.trim() == "LEGACY_FPU_PROBE_FXSAVE_OK")
}

pub fn run(output: &Path) -> Result<()> {
    run_probe(output, false)
}

pub fn run_hardware(output: &Path) -> Result<()> {
    run_probe(output, true)
}

/// Build-only diagnostic. It does not expose a seed or initialize kernel RNG.
pub fn build_jitter(output: &Path) -> Result<()> {
    let root = super::project_root();
    let _as_user = crate::as_user::as_invoking_user_for_build(&root);
    fs::create_dir(output).map_err(err)?;
    let output = output.canonicalize().map_err(err)?;
    let target_dir = output.join("kernel-build");
    let mut cargo = Command::new("cargo");
    crate::as_user::apply_invoking_user(&mut cargo);
    cargo.current_dir(root.join("kernel"))
        .args(["build", "--release", "--locked", "--no-default-features", "--features", "legacy-jitter-probe"])
        .arg("--target").arg(root.join("kernel/x86_64-soso.json"))
        .arg("--target-dir").arg(&target_dir)
        .env("SOSO_VERSION", super::version::read_version(&root))
        .env("SOSO_BUILD", super::version::git_build(&root))
        .stdin(Stdio::null())
        .stdout(Stdio::from(File::create(output.join("build.stdout")).map_err(err)?))
        .stderr(Stdio::from(File::create(output.join("build.stderr")).map_err(err)?));
    fs::write(output.join("build.command"), format!("{cargo:?}\n")).map_err(err)?;
    if !cargo.status().map_err(err)?.success() {
        return Err(format!("kernel build failed; see {}/build.stderr", output.display()));
    }
    let elf = target_dir.join("x86_64-soso/release/kernel");
    let builder = bootloader::DiskImageBuilder::new(elf);
    builder.create_bios_image(&output.join("probe-bios.img")).map_err(err)?;
    println!("Standalone diagnostic: {}", output.join("probe-bios.img").display());
    Ok(())
}

fn hardware_ok(code: Option<i32>, serial: &str) -> bool {
    code == Some(33)
        && serial.lines().any(|line| line.trim() == "LEGACY_HW_PROBE_COMPLETE")
        && serial.lines().any(|line| line.starts_with("LEGACY_HW_FRAMEBUFFER=") && !line.contains("absent"))
        && serial.lines().any(|line| line.starts_with("LEGACY_HW_PCI ") && line.ends_with(" GPU"))
        && serial.lines().any(|line| line.starts_with("LEGACY_HW_PCI ") && (line.ends_with(" IDE") || line.ends_with(" SATA-AHCI")))
        && serial.lines().any(|line| line.starts_with("LEGACY_HW_PCI ") && line.ends_with(" USB-xHCI"))
}

fn run_probe(output: &Path, hardware: bool) -> Result<()> {
    let root = super::project_root();
    let _as_user = crate::as_user::as_invoking_user_for_build(&root);
    let (ovmf_code, ovmf_vars) = super::ovmf_paths().ok_or("OVMF code/vars not found")?;
    // Require a fresh directory; never reuse stale evidence or normal images.
    fs::create_dir(output).map_err(err)?;
    let output = output.canonicalize().map_err(err)?;
    let target_dir = output.join("kernel-build");
    let target_spec = root.join("kernel/x86_64-soso.json");
    let mut cargo = Command::new("cargo");
    crate::as_user::apply_invoking_user(&mut cargo);
    cargo.current_dir(root.join("kernel"))
        .args(["build", "--release", "--locked", "--no-default-features", "--features",
            if hardware { "legacy-hardware-probe" } else { "legacy-fpu-probe" }])
        .arg("--target").arg(&target_spec)
        .arg("--target-dir").arg(&target_dir)
        .env("SOSO_VERSION", super::version::read_version(&root))
        .env("SOSO_BUILD", super::version::git_build(&root))
        .stdin(Stdio::null())
        .stdout(Stdio::from(File::create(output.join("build.stdout")).map_err(err)?))
        .stderr(Stdio::from(File::create(output.join("build.stderr")).map_err(err)?));
    fs::write(output.join("build.command"), format!("{cargo:?}\n")).map_err(err)?;
    let status = cargo.status().map_err(err)?;
    if !status.success() {
        let log = fs::read_to_string(output.join("build.stderr")).unwrap_or_default();
        // Include all compiler errors even if warnings push them beyond
        // the tail. The full stderr is retained in the CI artifact.
        let lines: Vec<_> = log.lines().collect();
        let mut selected = std::collections::BTreeSet::new();
        for (i, line) in lines.iter().enumerate() {
            if line.starts_with("error") {
                selected.extend(i..(i + 14).min(lines.len()));
            }
        }
        selected.extend(lines.len().saturating_sub(40)..lines.len());
        for i in selected { eprintln!("{}", lines[i]); }
        return Err(format!("probe build failed: {status}"));
    }

    let elf = target_dir.join("x86_64-soso/release/kernel");
    if !elf.is_file() { return Err(format!("missing probe kernel: {}", elf.display())); }
    let builder = bootloader::DiskImageBuilder::new(elf);
    let bios = output.join("probe-bios.img");
    let uefi = output.join("probe-uefi.img");
    builder.create_bios_image(&bios).map_err(err)?;
    builder.create_uefi_image(&uefi).map_err(err)?;

    let mut failures = Vec::new();
    let mut count = 0;
    for cpu in ["Nehalem", "max"] {
        for (firmware, image) in [("bios", &bios), ("uefi", &uefi)] {
            count += 1;
            let name = format!("{cpu}-{firmware}");
            let dir = output.join(&name);
            let result = run_one(&dir, cpu, firmware, image, &ovmf_code, &ovmf_vars, hardware, "q35", false);
            match result {
                Ok(()) => println!("PASS {name}"),
                Err(e) => {
                    eprintln!("FAIL {name}: {e}");
                    failures.push(format!("{name}: {e}"));
                }
            }
        }
    }
    if hardware {
        count += 1;
        let name = "Nehalem-pc-bios";
        if let Err(e) = run_one(&output.join(name), "Nehalem", "bios", &bios, &ovmf_code, &ovmf_vars, true, "pc", false) {
            failures.push(format!("{name}: {e}"));
        } else {
            println!("PASS {name}");
        }
    }
    fs::write(output.join("result.txt"),
        format!("PASS {}/{}\n{}\n", count - failures.len(), count, failures.join("\n"))).map_err(err)?;
    if failures.is_empty() { Ok(()) } else { Err(failures.join("; ")) }
}

pub(crate) fn run_one(dir: &Path, cpu: &str, firmware: &str, image: &Path,
    ovmf_code: &Path, ovmf_vars: &Path, hardware: bool, machine: &str, usb: bool) -> Result<()> {
    fs::create_dir(dir).map_err(err)?;
    let serial = dir.join("serial.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", machine, "-accel", "tcg", "-cpu", cpu,
        "-m", if hardware { "2G" } else { "512M" }, "-smp", "1", "-display", "none", "-monitor", "none",
        "-no-reboot", "-nic", "none", "-boot", "strict=on",
        "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"]);
    if firmware == "uefi" {
        let vars = dir.join("OVMF_VARS.fd");
        fs::copy(ovmf_vars, &vars).map_err(err)?;
        qemu.args(["-drive", &format!("if=pflash,format=raw,readonly=on,file={}", qemu_path(ovmf_code)?),
            "-drive", &format!("if=pflash,format=raw,file={}", qemu_path(&vars)?)]);
    }
    qemu.args(["-drive", &format!("if=none,id=probe,format=raw,file={},snapshot=on", qemu_path(image)?),
        "-serial", &format!("file:{}", serial.display())]);
    if hardware || usb {
        qemu.args(["-device", "qemu-xhci,id=probe-xhci"]);
    }
    if usb {
        qemu.args(["-device", "usb-storage,bus=probe-xhci.0,drive=probe,bootindex=1"]);
    } else {
        qemu.args(["-device", "virtio-blk-pci,drive=probe,bootindex=1"]);
    }
    qemu.stdin(Stdio::null())
        .stdout(Stdio::from(File::create(dir.join("qemu.stdout")).map_err(err)?))
        .stderr(Stdio::from(File::create(dir.join("qemu.stderr")).map_err(err)?));
    fs::write(dir.join("command.txt"), format!("{qemu:?}\n")).map_err(err)?;
    let mut child = qemu.spawn().map_err(err)?;
    let result = (|| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Some(status) = child.try_wait().map_err(err)? {
                let serial = String::from_utf8_lossy(&fs::read(&serial).map_err(err)?).into_owned();
                let ok = if hardware { hardware_ok(status.code(), &serial) }
                    else { probe_ok(status.code(), &serial) };
                return if ok { Ok(()) }
                    else { Err(format!("expected probe evidence and exit 33; got {status}")) };
            }
            if Instant::now() >= deadline { return Err("timeout before probe completed".into()); }
            std::thread::sleep(Duration::from_millis(100));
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
    fn hardware_gate_requires_framebuffer_and_real_inventory() {
        let log = "LEGACY_HW_FRAMEBUFFER=1024x768 stride=1024 bpp=4\nLEGACY_HW_PCI 00:01.0 1234:1111 03:00:00 GPU\nLEGACY_HW_PCI 00:1f.2 8086:2922 01:06:01 SATA-AHCI\nLEGACY_HW_PCI 00:04.0 1b36:000d 0c:03:30 USB-xHCI\nLEGACY_HW_PROBE_COMPLETE\n";
        assert!(hardware_ok(Some(33), log));
        assert!(!hardware_ok(Some(33), &log.replace("GPU", "other")));
        assert!(!hardware_ok(Some(33), &log.replace("USB-xHCI", "other")));
        assert!(!hardware_ok(Some(33), &log.replace("SATA-AHCI", "other")));
        assert!(!hardware_ok(Some(33), &log.replace("1024x768", "absent")));
        assert!(!hardware_ok(Some(35), log));
    }
    #[test]
    fn requires_both_fresh_marker_and_success_exit() {
        assert!(probe_ok(Some(33), "boot\nLEGACY_FPU_PROBE_FXSAVE_OK\r\n"));
        assert!(!probe_ok(Some(0), "LEGACY_FPU_PROBE_FXSAVE_OK"));
        assert!(!probe_ok(Some(33), "sosh"));
        assert!(!probe_ok(Some(33), "NOT_LEGACY_FPU_PROBE_FXSAVE_OK"));
        assert!(!probe_ok(None, "LEGACY_FPU_PROBE_FXSAVE_OK"));
    }
}
