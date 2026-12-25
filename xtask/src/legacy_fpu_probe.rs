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
        .args(["build", "--release", "--features", "legacy-fpu-probe"])
        .arg("--target").arg(&target_spec)
        .arg("--target-dir").arg(&target_dir)
        .env("SOSO_VERSION", super::version::read_version(&root))
        .env("SOSO_BUILD", super::version::git_build(&root))
        .stdin(Stdio::null())
        .stdout(Stdio::from(File::create(output.join("build.stdout")).map_err(err)?))
        .stderr(Stdio::from(File::create(output.join("build.stderr")).map_err(err)?));
    fs::write(output.join("build.command"), format!("{cargo:?}\n")).map_err(err)?;
    let status = cargo.status().map_err(err)?;
    if !status.success() { return Err(format!("probe build failed: {status}")); }

    let elf = target_dir.join("x86_64-soso/release/kernel");
    if !elf.is_file() { return Err(format!("missing probe kernel: {}", elf.display())); }
    let builder = bootloader::DiskImageBuilder::new(elf);
    let bios = output.join("probe-bios.img");
    let uefi = output.join("probe-uefi.img");
    builder.create_bios_image(&bios).map_err(err)?;
    builder.create_uefi_image(&uefi).map_err(err)?;

    let mut failures = Vec::new();
    for cpu in ["Nehalem", "max"] {
        for (firmware, image) in [("bios", &bios), ("uefi", &uefi)] {
            let name = format!("{cpu}-{firmware}");
            let dir = output.join(&name);
            let result = run_one(&dir, cpu, firmware, image, &ovmf_code, &ovmf_vars);
            match result {
                Ok(()) => println!("PASS {name}"),
                Err(e) => {
                    eprintln!("FAIL {name}: {e}");
                    failures.push(format!("{name}: {e}"));
                }
            }
        }
    }
    fs::write(output.join("result.txt"),
        if failures.is_empty() { "PASS 4/4\n".into() } else { failures.join("\n") + "\n" }).map_err(err)?;
    if failures.is_empty() { Ok(()) } else { Err(failures.join("; ")) }
}

fn run_one(dir: &Path, cpu: &str, firmware: &str, image: &Path,
    ovmf_code: &Path, ovmf_vars: &Path) -> Result<()> {
    fs::create_dir(dir).map_err(err)?;
    let serial = dir.join("serial.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", "q35", "-accel", "tcg", "-cpu", cpu,
        "-m", "512M", "-smp", "1", "-display", "none", "-monitor", "none",
        "-no-reboot", "-nic", "none", "-boot", "strict=on",
        "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"]);
    if firmware == "uefi" {
        let vars = dir.join("OVMF_VARS.fd");
        fs::copy(ovmf_vars, &vars).map_err(err)?;
        qemu.args(["-drive", &format!("if=pflash,format=raw,readonly=on,file={}", qemu_path(ovmf_code)?),
            "-drive", &format!("if=pflash,format=raw,file={}", qemu_path(&vars)?)]);
    }
    qemu.args(["-drive", &format!("if=none,id=probe,format=raw,file={},snapshot=on", qemu_path(image)?),
        "-device", "virtio-blk-pci,drive=probe,bootindex=1",
        "-serial", &format!("file:{}", serial.display())]);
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
                return if probe_ok(status.code(), &serial) { Ok(()) }
                    else { Err(format!("expected probe marker and exit 33; got {status}")) };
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
    fn requires_both_fresh_marker_and_success_exit() {
        assert!(probe_ok(Some(33), "boot\nLEGACY_FPU_PROBE_FXSAVE_OK\r\n"));
        assert!(!probe_ok(Some(0), "LEGACY_FPU_PROBE_FXSAVE_OK"));
        assert!(!probe_ok(Some(33), "sosh"));
        assert!(!probe_ok(Some(33), "NOT_LEGACY_FPU_PROBE_FXSAVE_OK"));
        assert!(!probe_ok(None, "LEGACY_FPU_PROBE_FXSAVE_OK"));
    }
}
