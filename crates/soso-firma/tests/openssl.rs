//! Signatures made by the real tool, and the stack the kernel would need.
use soso_firma::{attach, message, verify, Claim, KEY, SIGNATURE};
use std::path::Path;
use std::process::Command;

fn openssl(args: &[&str]) {
    let out = Command::new("openssl").args(args).output().expect("openssl");
    assert!(out.status.success(), "openssl {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn signed(dir: &Path) -> (Vec<u8>, Vec<u8>, Claim) {
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let claim = Claim::new("soso-update", 32, (0, 1, 23)).unwrap();
    std::fs::write(path("m"), message(b"\x7fELF", &claim)).unwrap();
    let (mut key, mut sig) = (Vec::new(), Vec::new());
    for (alg, raw) in [("ED25519", 32), ("ML-DSA-65", KEY - 32)] {
        openssl(&["genpkey", "-algorithm", alg, "-out", &path("k")]);
        openssl(&["pkey", "-in", &path("k"), "-pubout", "-outform", "DER", "-out", &path("p")]);
        openssl(&["pkeyutl", "-sign", "-rawin", "-inkey", &path("k"), "-in", &path("m"), "-out", &path("s")]);
        let der = std::fs::read(path("p")).unwrap();
        key.extend_from_slice(&der[der.len() - raw..]);
        sig.extend(std::fs::read(path("s")).unwrap());
    }
    let sig: [u8; SIGNATURE] = sig.try_into().unwrap();
    (attach(b"\x7fELF", &claim, &sig), key, claim)
}

#[test]
fn openssl_signatures_verify_within_a_small_stack() {
    let dir = std::env::temp_dir().join(format!("soso-firma-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (file, key, claim) = signed(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
    // A syscall runs on 256 KiB; this has needed between 96 and 128 of them.
    let stack = if cfg!(debug_assertions) { 1024 } else { 160 } * 1024;
    let got = std::thread::Builder::new().stack_size(stack)
        .spawn(move || verify(&file, &[key])).unwrap().join().unwrap();
    assert_eq!(got, Some(claim));
}
