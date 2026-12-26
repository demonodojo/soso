//! Experimental userspace build only. Do not mix artifacts with the normal
//! rootfs, Sal SDK, catalog or release. No claim of legacy boot until the
//! kernel and all dependencies are validated in QEMU.
use std::fs::{self, File};
use std::path::Path;
use std::process::{Command, Stdio};

type Result<T> = std::result::Result<T, String>;
fn err(e: impl std::fmt::Display) -> String { e.to_string() }

const TARGET: &str = "x86_64-soso-user-legacy";
const PACKAGES: &[&str] = &["init", "sosh", "coreutils", "soso-llm", "soso-voz", "soso-gfx-demo"];
const BINS: &[&str] = &[
    "init", "sosh", "ask-modelo", "bajar", "bateria", "capa", "cat", "cp",
    "diff", "dns", "echo", "find", "fondo", "grep", "halt", "head", "hexdump",
    "ip", "kill", "log", "ls", "mkdir", "mv", "ping", "printf", "ps", "reboot",
    "redmon", "rm", "sftp-server", "soso-install", "soso-resize", "stat", "tail",
    "tcpconn", "uname", "wc", "wild-soso", "soso-llm", "soso-voz", "soso-gfx-demo",
];

/// Check the build target contract before invoking cargo. Reject accidental
/// ISA expansion even if somebody changes the spec. This is not a binary ISA
/// verifier: handwritten assembly and native archives still require audit.
fn check_target(spec: &str) -> Result<()> {
    let v: serde_json::Value = serde_json::from_str(spec).map_err(err)?;
    if v["arch"].as_str() != Some("x86_64")
        || v["cpu"].as_str() != Some("x86-64")
        || v["llvm-target"].as_str() != Some("x86_64-unknown-none-elf")
    { return Err("unexpected legacy target architecture".into()); }
    let features = v["features"].as_str().ok_or("missing target features")?;
    let allowed = ["+sse", "+sse2", "+sse3", "+ssse3", "+sse4.1", "+sse4.2"];
    for feature in features.split(',') {
        if feature.starts_with('+') && !allowed.contains(&feature) {
            return Err(format!("unexpected enabled legacy feature {feature}"));
        }
    }
    for required in allowed.into_iter().chain(["-avx", "-avx2", "-fma", "-f16c", "-rdrand", "-rdseed", "-bmi", "-bmi2", "-avx512f"]) {
        if features.split(',').filter(|f| *f == required).count() != 1 {
            return Err(format!("missing or duplicated legacy feature {required}"));
        }
    }
    Ok(())
}

pub fn build(output: &Path) -> Result<()> {
    let root = super::project_root();
    let _as_user = crate::as_user::as_invoking_user_for_build(&root);
    let source_spec = root.join("user").join(format!("{TARGET}.json"));
    let spec = fs::read_to_string(&source_spec).map_err(err)?;
    check_target(&spec)?;
    // Fresh isolated output: no existing rootfs or release can be overwritten.
    fs::create_dir(output).map_err(err)?;
    let output = output.canonicalize().map_err(err)?;
    fs::write(output.join(format!("{TARGET}.json")), &spec).map_err(err)?;
    let target_dir = output.join("cargo-target");
    let tmp = output.join("tmp");
    fs::create_dir(&tmp).map_err(err)?;
    let mut cargo = Command::new("cargo");
    crate::as_user::apply_invoking_user(&mut cargo);
    cargo.current_dir(root.join("user")).args(["build", "--release", "--locked", "--bins"])
        .arg("--target").arg(output.join(format!("{TARGET}.json")))
        .arg("--target-dir").arg(&target_dir)
        .env("TMPDIR", &tmp)
        .env_remove("RUSTFLAGS")
        .env_remove("SOSO_V12_TEST_OTA_GUEST_WRITE")
        // Explicit target flags override inherited Cargo rustflags, including
        // target-cpu=native. The JSON is still the authoritative ISA contract.
        .env("CARGO_ENCODED_RUSTFLAGS", "-C\x1flink-arg=-Tlink.ld\x1f-C\x1frelocation-model=static")
        .stdin(Stdio::null())
        .stdout(Stdio::from(File::create(output.join("build.stdout")).map_err(err)?))
        .stderr(Stdio::from(File::create(output.join("build.stderr")).map_err(err)?));
    for package in PACKAGES { cargo.args(["-p", package]); }
    fs::write(output.join("build.command"), format!("{cargo:?}\n")).map_err(err)?;
    let status = cargo.status().map_err(err)?;
    if !status.success() { return Err(format!("legacy build failed: {status}; see build.stderr")); }
    let artifacts = target_dir.join(TARGET).join("release");
    // All expected executables must exist before staging any of them.
    for name in BINS {
        if !artifacts.join(name).is_file() { return Err(format!("missing legacy binary {name}")); }
    }
    let bin = output.join("bin");
    fs::create_dir(&bin).map_err(err)?;
    let mut manifest = String::from("profile=legacy-nehalem\nstatus=build-only-not-boot-certified\n");
    for name in BINS {
        let path = artifacts.join(name);
        let bytes = fs::read(&path).map_err(err)?;
        if bytes.len() < 64 || &bytes[..4] != b"\x7fELF" || bytes[4] != 2 || bytes[5] != 1
            || u16::from_le_bytes([bytes[18], bytes[19]]) != 62
        { return Err(format!("not an x86-64 ELF: {name}")); }
        fs::copy(&path, bin.join(name)).map_err(err)?;
        manifest.push_str(&format!("{}  bin/{}\n", soso_update_core::hex_sha256(&bytes), name));
    }
    fs::write(output.join("manifest.txt"), manifest).map_err(err)?;
    println!("legacy userspace build-only artifacts: {}", bin.display());
    println!("Not a complete rootfs; no Sal, external packages or native toolchain certified.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const SPEC: &str = include_str!("../../user/x86_64-soso-user-legacy.json");
    #[test]
    fn legacy_spec_is_baseline_only() {
        assert!(check_target(SPEC).is_ok());
    }
    #[test]
    fn refuses_isa_expansion() {
        for feature in ["avx", "avx2", "fma", "f16c", "rdrand", "avx512f"] {
            let changed = SPEC.replace(&format!("-{feature}"), &format!("+{feature}"));
            assert!(check_target(&changed).is_err(), "{feature}");
        }
        assert!(check_target(&SPEC.replace("\"x86-64\"", "\"native\"")).is_err());
    }
}
