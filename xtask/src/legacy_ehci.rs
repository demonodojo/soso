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
}
