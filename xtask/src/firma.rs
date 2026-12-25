//! Signing keys and signatures (`crates/soso-firma`). `openssl` guards the
//! private keys, encrypted with a passphrase and always outside the repository.

use std::io::{BufRead, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use soso_firma::{Claim, KEY, SIGNATURE, Version};

const NAMES: [&str; 2] = ["principal", "reserva"];
/// Algorithm, file suffix and raw public key length, in signature order.
const ALGORITHMS: [(&str, &str, usize); 2] =
    [("ED25519", "ed25519", 32), ("ML-DSA-65", "mldsa65", KEY - 32)];
/// Public key of a disposable test signer. A release refuses to be built with it.
pub const TEST_KEY_ENV: &str = "SOSO_FIRMA_CLAVE_PRUEBA";

fn key_dir() -> Result<PathBuf, String> {
    if let Some(d) = std::env::var_os("SOSO_FIRMA_DIR") { return Ok(d.into()); }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/soso-firma"))
        .ok_or_else(|| "no hay HOME: usa SOSO_FIRMA_DIR".into())
}

fn private(dir: &Path, name: &str, suffix: &str) -> PathBuf { dir.join(format!("{name}-{suffix}.pem")) }
fn public(root: &Path, name: &str) -> PathBuf { root.join("config/firma").join(format!("{name}.pub")) }

/// Run openssl with the passphrase on stdin, never in arguments or environment.
fn openssl(args: &[&str], passphrase: &str) -> Result<Vec<u8>, String> {
    let mut child = Command::new("openssl").args(args)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|e| format!("openssl: {e} (hace falta la 3.5 o posterior)"))?;
    // It may refuse before reading; its own message is the useful one.
    let _ = writeln!(child.stdin.take().unwrap(), "{passphrase}");
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("openssl {}: {}", args[0], String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(out.stdout)
}

fn ask_passphrase(prompt: &str) -> Result<String, String> {
    let tty = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty")
        .map_err(|_| "la contraseña se pide en una terminal, y aquí no hay ninguna")?;
    let echo = |on: bool| Command::new("stty").arg(if on { "echo" } else { "-echo" })
        .stdin(tty.try_clone().map(Stdio::from).unwrap_or(Stdio::null())).status().is_ok_and(|s| s.success());
    if !echo(false) { return Err("no pude ocultar la contraseña al escribirla".into()); }
    let _ = write!(&tty, "{prompt}: ");
    let mut line = String::new();
    let read = std::io::BufReader::new(&tty).read_line(&mut line);
    echo(true);
    let _ = writeln!(&tty);
    read.map_err(|e| e.to_string())?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

pub fn create(root: &Path, args: &[String]) -> Result<(), String> {
    let [name] = args else { return Err("uso: cargo xtask firma-crear principal|reserva".into()) };
    if !NAMES.contains(&name.as_str()) { return Err(format!("«{name}» no es principal ni reserva")); }
    let dir = key_dir()?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(|e| e.to_string())?;
    let real = dir.canonicalize().map_err(|e| e.to_string())?;
    if real.starts_with(root.canonicalize().map_err(|e| e.to_string())?) {
        return Err("las claves privadas no pueden estar dentro del repositorio".into());
    }
    let files = ALGORITHMS.map(|(_, suffix, _)| private(&dir, name, suffix));
    for f in files.iter().chain([&public(root, name)]) {
        if f.exists() { return Err(format!("{} ya existe y no se sustituye", f.display())); }
    }
    let passphrase = ask_passphrase(&format!("Contraseña para la clave {name}"))?;
    if passphrase.chars().count() < 12 { return Err("usa al menos 12 caracteres".into()); }
    if ask_passphrase("Repítela")? != passphrase { return Err("no coinciden".into()); }
    let hex = create_with(&dir, name, &passphrase)?;
    std::fs::write(public(root, name), hex + "\n").map_err(|e| e.to_string())?;
    println!("Clave {name} creada.");
    println!("  privadas (cifradas): {}", files.map(|f| f.display().to_string()).join("\n                       "));
    println!("  pública: {}", public(root, name).display());
    if name == "reserva" {
        println!("Copia las dos privadas de reserva a un soporte externo, comprueba la copia y bórralas de aquí.");
    }
    Ok(())
}

/// Both private keys in `dir`; returns the joint public key in hexadecimal.
fn create_with(dir: &Path, name: &str, passphrase: &str) -> Result<String, String> {
    let mut hex = String::new();
    for (algorithm, suffix, raw) in ALGORITHMS {
        let path = private(dir, name, suffix);
        let pem = openssl(&["genpkey", "-algorithm", algorithm, "-aes-256-cbc", "-pass", "stdin"], passphrase)?;
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)
            .and_then(|mut f| { f.write_all(&pem)?; f.sync_all() })
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let der = openssl(&["pkey", "-in", path.to_str().ok_or("ruta no UTF-8")?, "-passin", "stdin",
            "-pubout", "-outform", "DER"], passphrase)?;
        let key = der.len().checked_sub(raw).map(|at| &der[at..]).ok_or("clave pública inesperada")?;
        hex.extend(key.iter().map(|b| format!("{b:02x}")));
    }
    Ok(hex)
}

/// A signer whose passphrase has been checked by using it.
pub struct Signer { dir: PathBuf, name: String, passphrase: String, key: Vec<u8> }

impl Signer {
    /// Ask for the passphrase of `SOSO_FIRMA_NOMBRE` (default `principal`).
    pub fn open(root: &Path) -> Result<Self, String> {
        let name = std::env::var("SOSO_FIRMA_NOMBRE").unwrap_or_else(|_| NAMES[0].into());
        let text = std::fs::read_to_string(public(root, &name))
            .map_err(|_| format!("falta la clave «{name}»: créala con cargo xtask firma-crear {name}"))?;
        let key = soso_firma::parse_keys(text.trim()).and_then(|mut k| k.pop()).ok_or("clave pública ilegible")?;
        let signer = Self { dir: key_dir()?, passphrase: ask_passphrase(&format!("Contraseña de la clave {name}"))?, name, key };
        signer.sign(b"", "kernel", 0, (0, 0, 0))?;
        Ok(signer)
    }

    /// `body` with its signature attached, already verified.
    pub fn sign(&self, body: &[u8], name: &str, capabilities: u64, version: Version) -> Result<Vec<u8>, String> {
        let body = soso_firma::body(body);
        let claim = Claim::new(name, capabilities, version).ok_or("nombre de programa inválido")?;
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let message = std::env::temp_dir().join(format!("soso-firma-{}-{n}", std::process::id()));
        // Public bytes, but nobody may swap them between writing and signing.
        let _ = std::fs::remove_file(&message);
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&message)
            .and_then(|mut f| f.write_all(&soso_firma::message(body, &claim)))
            .map_err(|e| format!("{}: {e}", message.display()))?;
        let mut signature = Vec::new();
        let mut failed = None;
        for (_, suffix, _) in ALGORITHMS {
            let key = private(&self.dir, &self.name, suffix);
            match openssl(&["pkeyutl", "-sign", "-rawin", "-inkey", key.to_str().ok_or("ruta no UTF-8")?,
                "-passin", "stdin", "-in", message.to_str().ok_or("ruta no UTF-8")?], &self.passphrase) {
                Ok(s) => signature.extend(s),
                Err(e) => { failed = Some(e); break; }
            }
        }
        let _ = std::fs::remove_file(&message);
        if let Some(e) = failed { return Err(e); }
        let signature: [u8; SIGNATURE] = signature.try_into().map_err(|_| "firma de tamaño inesperado")?;
        let file = soso_firma::attach(body, &claim, &signature);
        if soso_firma::verify(&file, std::slice::from_ref(&self.key)) != Some(claim) {
            return Err("la clave privada no corresponde a la pública del repositorio".into());
        }
        Ok(file)
    }
}

static TEST: std::sync::OnceLock<Signer> = std::sync::OnceLock::new();

/// Signer for the QEMU suites, whose kernels also trust it: the real keys need
/// a person at the terminal. It lives in `target/` and protects nothing.
pub fn use_test_signer(root: &Path) -> Result<(), String> {
    const PASSPHRASE: &str = "solo para pruebas en QEMU";
    let dir = root.join("target/firma-prueba");
    let file = dir.join("prueba.pub");
    if !file.is_file() {
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        for (_, suffix, _) in ALGORITHMS { let _ = std::fs::remove_file(private(&dir, "prueba", suffix)); }
        std::fs::write(&file, create_with(&dir, "prueba", PASSPHRASE)?).map_err(|e| e.to_string())?;
    }
    let hex = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
    let key = soso_firma::parse_keys(hex.trim()).and_then(|mut k| k.pop()).ok_or("clave de pruebas ilegible")?;
    unsafe { std::env::set_var(TEST_KEY_ENV, hex.trim()); }
    let _ = TEST.set(Signer { dir, name: "prueba".into(), passphrase: PASSPHRASE.into(), key });
    Ok(())
}

pub fn test_signer() -> Result<&'static Signer, String> {
    TEST.get().ok_or_else(|| "esta orden no preparó la clave de pruebas".into())
}

/// Public keys of the repository, in the form the kernel is built with.
pub fn public_keys(root: &Path) -> Result<String, String> {
    let mut all = Vec::new();
    for name in NAMES {
        let Ok(text) = std::fs::read_to_string(public(root, name)) else { continue };
        let text = text.trim();
        if soso_firma::parse_keys(text).is_none_or(|k| k.len() != 1) {
            return Err(format!("{} no es una clave válida", public(root, name).display()));
        }
        all.push(text.to_string());
    }
    Ok(all.join(","))
}

/// Everything a published kernel needs: both keys, and no test key.
pub fn require_release_keys(root: &Path) -> Result<(), String> {
    if std::env::var_os(TEST_KEY_ENV).is_some() { return Err(format!("{TEST_KEY_ENV} es sólo para pruebas")); }
    match public_keys(root)?.split(',').filter(|k| !k.is_empty()).count() {
        2 => Ok(()),
        n => Err(format!("hacen falta las claves principal y reserva en config/firma, y hay {n}")),
    }
}

pub fn kernel_env(root: &Path, cmd: &mut Command) {
    let mut keys = public_keys(root).unwrap_or_else(|e| panic!("claves de firma: {e}"));
    if let Ok(test) = std::env::var(TEST_KEY_ENV) {
        if !keys.is_empty() { keys.push(','); }
        keys.push_str(&test);
    }
    let floor = std::fs::read_to_string(root.join("config/firma/version-minima")).expect("config/firma/version-minima");
    assert!(soso_update_core::parse_semver(floor.trim()).is_some(), "config/firma/version-minima inválida");
    cmd.env("SOSO_FIRMA_CLAVES", keys).env("SOSO_FIRMA_MINIMA", floor.trim());
}

#[cfg(test)]
pub(crate) fn signer_in(dir: &Path) -> Signer {
    let key = soso_firma::parse_keys(&create_with(dir, "principal", "una frase larga").unwrap()).unwrap().remove(0);
    Signer { dir: dir.into(), name: "principal".into(), passphrase: "una frase larga".into(), key }
}
#[cfg(test)]
impl Signer { pub(crate) fn key(&self) -> &[u8] { &self.key } }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_signs_only_with_its_passphrase() {
        let dir = std::env::temp_dir().join(format!("xtask-firma-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = soso_firma::parse_keys(&create_with(&dir, "principal", "una frase larga").unwrap()).unwrap().remove(0);
        for f in ["principal-ed25519.pem", "principal-mldsa65.pem"] {
            assert!(std::fs::read_to_string(dir.join(f)).unwrap().starts_with("-----BEGIN ENCRYPTED"), "{f}");
        }
        let mut signer = Signer { dir: dir.clone(), name: "principal".into(), passphrase: "una frase larga".into(), key: key.clone() };
        let once = signer.sign(b"\x7fELF", "soso-update", 32, (1, 2, 3)).unwrap();
        // Signing again replaces the trailer instead of stacking another.
        let twice = signer.sign(&once, "soso-update", 32, (1, 2, 4)).unwrap();
        assert_eq!(once.len(), twice.len());
        assert_eq!(soso_firma::verify(&twice, &[key]).unwrap().version, (1, 2, 4));
        signer.passphrase = "otra frase larga".into();
        assert!(signer.sign(b"\x7fELF", "soso-update", 32, (1, 2, 3)).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
