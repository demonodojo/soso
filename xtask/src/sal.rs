//! Construcción explícita y empaquetado del SDK y compilador Sal.
use std::{
    fs,
    path::Path,
    process::{Command, exit},
};

fn ejecutar(cmd: &mut Command) {
    let status = cmd
        .status()
        .expect("no se pudo ejecutar la herramienta de Sal");
    if !status.success() {
        exit(status.code().unwrap_or(1));
    }
}

/// Checkout de Sal en desarrollo, sólo si se pide con `SOSO_SAL_SOURCE`.
/// Sin él, soso se construye con la versión publicada de `config/sal-version`.
fn sal_source_dev() -> Option<std::path::PathBuf> {
    std::env::var_os("SOSO_SAL_SOURCE").map(std::path::PathBuf::from)
}

fn compilar_sal(root: &Path, source: &Path) -> std::path::PathBuf {
    let manifest = source.join("Cargo.toml");
    ejecutar(
        Command::new("cargo")
            .current_dir(root)
            .args([
                "build",
                "--locked",
                "--release",
                "--bin",
                "sal",
                "--manifest-path",
            ])
            .arg(&manifest),
    );
    let meta = Command::new("cargo")
        .current_dir(root)
        .args(["metadata", "--format-version", "1", "--manifest-path"])
        .arg(&manifest)
        .output()
        .expect("cargo metadata (sal)");
    assert!(meta.status.success(), "cargo metadata falló");
    let meta_json: serde_json::Value =
        serde_json::from_slice(&meta.stdout).expect("JSON metadata sal");
    let target_dir = meta_json["target_directory"]
        .as_str()
        .expect("target_directory en metadata sal");
    Path::new(target_dir).join("release/sal")
}

fn rust_lld() -> std::path::PathBuf {
    let sysroot = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .expect("rustc");
    assert!(sysroot.status.success());
    Path::new(std::str::from_utf8(&sysroot.stdout).unwrap().trim())
        .join("lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld")
}

/// Versión de Sal con la que se construye soso: `sal=X.Y.Z` en
/// `config/sal-version`.
pub fn version_fijada(root: &Path) -> String {
    let texto = fs::read_to_string(root.join("config/sal-version"))
        .expect("falta config/sal-version (sal=X.Y.Z)");
    texto
        .lines()
        .find_map(|l| l.trim().strip_prefix("sal="))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("config/sal-version no tiene una línea sal=X.Y.Z")
}

/// Procedencia que queda en `target/sal/version`: `sal=X.Y.Z` con la versión
/// publicada, o `fuente=<checkout> <commit>` en modo desarrollo.
fn procedencia_fijada(root: &Path) -> String {
    format!("sal={}\n", version_fijada(root))
}

const REPO_SAL: &str = "demonodojo/sal";

fn descargar(url: &str, destino: &Path) {
    println!("sal: descargando {url}");
    ejecutar(
        Command::new("curl")
            .args(["-fsSL", "--retry", "3", "-o"])
            .arg(destino)
            .arg(url),
    );
}

/// Las releases anteriores a 0.9.0 sólo publicaron su paquete en el
/// catálogo. Para el resto no hay fallback silencioso a main: una release
/// sin los dos adjuntos nativos está incompleta y debe fallar.
fn url_paquete_nativo(v: &str, ext: &str) -> String {
    if matches!(v, "0.6.1" | "0.7.1" | "0.8.0" | "0.8.1") {
        format!("https://raw.githubusercontent.com/{REPO_SAL}/main/paquetes/sal/{v}/paquete.{ext}")
    } else {
        format!("https://github.com/{REPO_SAL}/releases/download/v{v}/sal-{v}-soso-x86_64.{ext}")
    }
}

fn sha256_hex(datos: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(datos)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Baja (una vez) la versión `v` publicada de Sal a `target/sal/v<v>/`:
///
/// - `sal`: el compilador para Linux de la release de GitHub;
/// - `raiz/runtime` y `raiz/std`: las fuentes de la etiqueta `v<v>`. El
///   runtime de C entra en el SDK de soso y el compilador lo busca en
///   `<directorio actual>/runtime` al compilar para Linux (pruebas de host);
/// - `native/sal` y `native/sal-llc`: el compilador nativo de soso, del
///   paquete de la release de Sal (catálogo sólo para las versiones antiguas),
///   comprobado contra su manifiesto.
///
/// Nunca mira el checkout `../sal`.
pub fn preparar_version(root: &Path, v: &str, cross: bool) -> std::path::PathBuf {
    let dir = root.join("target/sal").join(format!("v{v}"));
    let listo = dir.join("listo");
    let listo_cross = dir.join("listo-cross");
    if listo.is_file() || (cross && listo_cross.is_file()) {
        return dir;
    }
    if !listo_cross.is_file() {
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("raiz")).unwrap();
        // Compilador para Linux.
        let sal = dir.join("sal");
        descargar(
            &format!("https://github.com/{REPO_SAL}/releases/download/v{v}/sal-{v}-linux-x86_64"),
            &sal,
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&sal, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Fuentes de la etiqueta: runtime/ y std/.
        let tgz = dir.join("fuente.tar.gz");
        descargar(
            &format!("https://codeload.github.com/{REPO_SAL}/tar.gz/refs/tags/v{v}"),
            &tgz,
        );
        ejecutar(
            Command::new("tar")
                .arg("-xzf")
                .arg(&tgz)
                .arg("-C")
                .arg(dir.join("raiz"))
                .args(["--strip-components=1", "--wildcards", "*/runtime/*", "*/std/*"]),
        );
        let _ = fs::remove_file(&tgz);
        // La release de Linux y las fuentes de la etiqueta son suficientes
        // para compilar las aplicaciones sin el paquete nativo del catálogo.
        let tag = format!("refs/tags/v{v}");
        let peeled = format!("{tag}^{{}}");
        let remoto = format!("https://github.com/{REPO_SAL}.git");
        let out = Command::new("git")
            .args(["ls-remote", "--exit-code", &remoto, &tag, &peeled])
            .output()
            .expect("git ls-remote (Sal)");
        assert!(out.status.success(), "no se pudo resolver la etiqueta Sal {v}");
        let refs = String::from_utf8(out.stdout).expect("refs Sal UTF-8");
        let commit = refs.lines().filter_map(|line| line.split_once('\t'))
            .find(|(_, name)| *name == peeled.as_str())
            .or_else(|| refs.lines().filter_map(|line| line.split_once('\t'))
                .find(|(_, name)| *name == tag.as_str()))
            .map(|(sha, _)| sha)
            .expect("la etiqueta Sal no tiene commit");
        fs::write(dir.join("raiz/ORIGEN-SAL"), format!("sal {v} {commit}\n")).unwrap();
        fs::write(dir.join("origen.txt"),
            format!("sal-version=1\nversion={v}\ncommit={commit}\nrepositorio=https://github.com/{REPO_SAL}\n")).unwrap();
        fs::write(&listo_cross, b"").unwrap();
    }
    if cross {
        return dir;
    }
    // Paquete nativo de la misma release que el compilador Linux.
    let txt_p = dir.join("paquete.txt");
    let pack_p = dir.join("paquete.pack");
    descargar(&url_paquete_nativo(v, "txt"), &txt_p);
    descargar(&url_paquete_nativo(v, "pack"), &pack_p);
    let txt = fs::read_to_string(&txt_p).unwrap();
    let pack = fs::read(&pack_p).unwrap();
    let man = soso_pkg_core::Manifest::parse(&txt)
        .unwrap_or_else(|e| panic!("paquete sal {v}: manifiesto inválido: {e:?}"));
    assert_eq!(man.version_raw, v, "el paquete sal no es la versión {v}");
    let lector = soso_pkg_core::pack::PackReader::new(&pack);
    let mut commit = String::new();
    fs::create_dir_all(dir.join("native")).unwrap();
    for f in &man.files {
        let datos = lector
            .read_entry(f)
            .unwrap_or_else(|| panic!("paquete sal {v}: falta {}", f.path));
        assert_eq!(sha256_hex(datos), f.hash_hex, "paquete sal {v}: {} no cuadra", f.path);
        let destino = match f.path.as_str() {
            "bin/sal" => Some(dir.join("native/sal")),
            "lib/sal/bin/sal-llc" => Some(dir.join("native/sal-llc")),
            _ => None,
        };
        if let Some(d) = destino {
            fs::write(d, datos).unwrap();
        }
        if f.path == "lib/sal/origen.txt" {
            let t = String::from_utf8_lossy(datos);
            commit = t
                .lines()
                .find_map(|l| l.strip_prefix("commit="))
                .unwrap_or("")
                .to_string();
        }
    }
    let cross_origin = fs::read_to_string(dir.join("origen.txt")).unwrap();
    let expected_commit = cross_origin.lines().find_map(|l| l.strip_prefix("commit=")).unwrap();
    assert_eq!(commit, expected_commit, "el paquete nativo no corresponde a la etiqueta Sal {v}");
    let _ = fs::remove_file(&pack_p);
    for n in ["native/sal", "native/sal-llc"] {
        assert!(dir.join(n).is_file(), "el paquete sal {v} no trae {n}");
    }
    // Lo que el SDK anota como origen (sal-sdk.sh) y lo que va a la imagen.
    fs::write(
        dir.join("raiz/ORIGEN-SAL"),
        format!("sal {v} {commit}\n"),
    )
    .unwrap();
    fs::write(
        dir.join("origen.txt"),
        format!("sal-version=1\nversion={v}\ncommit={commit}\nrepositorio=https://github.com/{REPO_SAL}\n"),
    )
    .unwrap();
    fs::write(&listo, b"").unwrap();
    dir
}

fn compilar_apps(root: &Path, sal_bin: &Path, lld: &Path) {
    for (source_file, name) in [
        ("user/sal/sal-contar.sal", "sal-contar"),
        ("user/sal/soso-gpu-prueba.sal", "soso-gpu-prueba"),
        ("tests/sal/hello.sal", "hello"),
        ("tests/sal/runtime.sal", "runtime"),
    ] {
        ejecutar(
            Command::new(sal_bin)
                .current_dir(root)
                .env("SAL_LD", lld)
                .env("SAL_SDK", root.join("target/sal/sdk"))
                .args(["build", source_file, "--target", "soso", "-o"])
                .arg(root.join("target/sal").join(name)),
        );
    }
    // El escritorio tiene su propia receta (para poder vivir en otro
    // repositorio): con el mismo compilador, SDK y enlazador.
    ejecutar(
        Command::new("sh")
            .current_dir(root)
            .env("SOSO", root)
            .env("SAL", sal_bin)
            .env("SAL_LD", lld)
            .env("SAL_SDK", root.join("target/sal/sdk"))
            .arg("escritorio/build.sh")
            .arg(root.join("target/sal")),
    );
}

/// `cargo xtask sal-build`: compila las aplicaciones Sal de soso y prepara el
/// SDK y el compilador nativo para la imagen.
///
/// Experimental freestanding SDK only, never installed into target/sal/sdk.
pub fn build_legacy_sdk(args: &[String]) {
    let [name] = args else {
        eprintln!("uso: cargo xtask sal-build-legacy-sdk NAME");
        exit(2);
    };
    if name.is_empty() || name.len() > 64 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        eprintln!("legacy SDK: NAME must contain only ASCII letters, numbers, - or _");
        exit(2);
    }
    let root = super::project_root();
    let source = if let Some(source) = sal_source_dev() {
        source.canonicalize().expect("legacy SDK: SAL source")
    } else {
        preparar_version(&root, &version_fijada(&root), true).join("raiz")
    };
    ejecutar(Command::new("bash")
        .current_dir(&root)
        .env("SOSO_SAL_SOURCE", source)
        .arg("scripts/sal-sdk-legacy.sh")
        .arg(name));
}

/// Por defecto con la versión publicada de `config/sal-version`
/// ([`preparar_version`]). Con `SOSO_SAL_SOURCE=<checkout>` usa ese checkout
/// en desarrollo (compila Sal, y con LLVM 19 el compilador nativo salvo
/// `--cross-only`): es sólo para probar cambios de Sal.
pub fn build(args: &[String]) {
    let root = super::project_root();
    let cross = match args {
        [] => false,
        [a] if a == "--cross-only" => true,
        _ => {
            eprintln!("uso: cargo xtask sal-build [--cross-only]");
            exit(2);
        }
    };
    // Un fallo a medias no debe dejar artefactos marcados como listos.
    quitar(&root.join("target/sal/version"));
    quitar(&root.join("target/sal/cross-only"));
    let std_io = root.join("target/sal/std/io");
    let _ = fs::remove_dir_all(&std_io);
    fs::create_dir_all(&std_io).unwrap();
    let procedencia;
    let sal_bin;
    if let Some(fuente) = sal_source_dev() {
        let commit = Command::new("git")
            .arg("-C")
            .arg(&fuente)
            .args(["describe", "--always", "--dirty"])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        println!("sal: modo desarrollo con {} ({commit})", fuente.display());
        procedencia = format!("fuente={} {commit}\n", fuente.display());
        ejecutar(
            Command::new("bash")
                .current_dir(&root)
                .env("SOSO_SAL_SOURCE", &fuente)
                .arg("scripts/sal-sdk.sh"),
        );
        sal_bin = compilar_sal(&root, &fuente);
        copiar_std_io(&fuente.join("std/io"), &std_io);
        let native = root.join("target/sal/native");
        let _ = fs::remove_dir_all(&native);
        if !cross {
            ejecutar(
                Command::new("bash")
                    .current_dir(&root)
                    .env("SOSO_SAL_SOURCE", &fuente)
                    .arg("scripts/sal-native.sh"),
            );
            ejecutar(
                Command::new("python3")
                    .current_dir(&root)
                    .args(["scripts/sal-elf.py", "target/sal/native/sal", "target/sal/native/sal-llc"]),
            );
        }
    } else {
        let v = version_fijada(&root);
        let dir = preparar_version(&root, &v, cross);
        println!("sal: versión {v} ({})", dir.display());
        procedencia = procedencia_fijada(&root);
        ejecutar(
            Command::new("bash")
                .current_dir(&root)
                .env("SOSO_SAL_SOURCE", dir.join("raiz"))
                .arg("scripts/sal-sdk.sh"),
        );
        sal_bin = dir.join("sal");
        copiar_std_io(&dir.join("raiz/std/io"), &std_io);
        let native = root.join("target/sal/native");
        let _ = fs::remove_dir_all(&native);
        if !cross {
            fs::create_dir_all(&native).unwrap();
            for n in ["sal", "sal-llc"] {
                fs::copy(dir.join("native").join(n), native.join(n)).unwrap();
            }
        }
        fs::copy(dir.join("origen.txt"), root.join("target/sal/sdk/origen.txt")).unwrap();
    }
    compilar_apps(&root, &sal_bin, &rust_lld());
    ejecutar(
        Command::new("python3")
            .current_dir(&root)
            .args([
                "scripts/sal-elf.py",
                "target/sal/sal-contar",
                "target/sal/soso-wm",
                "target/sal/soso-comp",
                "target/sal/gprim-prueba",
                "target/sal/soso-gpu-prueba",
                "target/sal/demo-cliente",
                "target/sal/soso-mono",
                "target/sal/soso-files",
                "target/sal/hello",
                "target/sal/runtime",
            ]),
    );
    if cross {
        fs::write(root.join("target/sal/cross-only"), b"").expect("modo Sal");
    }
    fs::write(root.join("target/sal/version"), procedencia).expect("procedencia Sal");
    install(&root);
}

/// `std/io` de Sal (`*.sal` y `Sal.toml`) para el compilador nativo del guest.
fn copiar_std_io(src: &Path, dst: &Path) {
    if let Ok(entries) = fs::read_dir(src) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "sal") || path.file_name().is_some_and(|n| n == "Sal.toml") {
                fs::copy(&path, dst.join(path.file_name().unwrap())).unwrap();
            }
        }
    }
}

fn copiar(src: &Path, dst: &Path) -> bool {
    let bytes = fs::read(src).unwrap_or_else(|e| panic!("{}: {e}", src.display()));
    if fs::read(dst).ok().as_ref() == Some(&bytes) {
        return false;
    }
    fs::create_dir_all(dst.parent().unwrap()).expect("directorio Sal");
    fs::copy(src, dst).unwrap_or_else(|e| panic!("{}: {e}", dst.display()));
    true
}

fn quitar(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => panic!("{}: {e}", path.display()),
    }
}

/// Las construcciones normales reutilizan lo que dejó `cargo xtask sal-build`.
/// Si se hizo con otra versión que la de `config/sal-version`, se niega; lo
/// hecho en modo desarrollo (`SOSO_SAL_SOURCE`) se instala con un aviso.
pub fn install(root: &Path) -> bool {
    let prepared = root.join("target/sal");
    // Las construcciones normales no recompilan Sal: un `.sal` cambiado después del
    // último `sal-build` se quedaba fuera de la imagen sin aviso (la 0.3.81 y la 0.3.82
    // salieron con la batería de la GPU vieja, que pedía y bit a bit). Si alguna fuente
    // es más nueva que su binario, se rehace todo `sal-build` (que vuelve a llamar aquí).
    if prepared.join("version").is_file() {
        let fecha = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
        for (fuente, nombre) in [
            ("user/sal/sal-contar.sal", "sal-contar"),
            ("user/sal/soso-gpu-prueba.sal", "soso-gpu-prueba"),
        ] {
            if let (Some(f), b) = (fecha(&root.join(fuente)), fecha(&prepared.join(nombre))) {
                if b.is_none_or(|b| f > b) {
                    println!("sal: {fuente} es más nuevo que target/sal/{nombre}: rehago sal-build");
                    if prepared.join("cross-only").is_file() {
                        build(&["--cross-only".to_string()]);
                    } else {
                        build(&[]);
                    }
                    return true;
                }
            }
        }
    }
    let Ok(procedencia) = fs::read_to_string(prepared.join("version")) else {
        return false;
    };
    if procedencia.starts_with("fuente=") {
        eprintln!("sal: aviso: la imagen lleva Sal de un checkout en desarrollo ({})", procedencia.trim());
    } else {
        assert_eq!(
            procedencia,
            procedencia_fijada(root),
            "Sal preparado con otra versión que config/sal-version: ejecuta cargo xtask sal-build"
        );
    }
    let mut changed = copiar(
        &prepared.join("sal-contar"),
        &root.join("rootfs/bin/sal-contar"),
    );
    changed |= copiar(
        &prepared.join("soso-wm"),
        &root.join("rootfs/bin/soso-wm"),
    );
    changed |= copiar(
        &prepared.join("soso-comp"),
        &root.join("rootfs/bin/soso-comp"),
    );
    changed |= copiar(
        &prepared.join("gprim-prueba"),
        &root.join("rootfs/bin/gprim-prueba"),
    );
    changed |= copiar(
        &prepared.join("soso-gpu-prueba"),
        &root.join("rootfs/bin/soso-gpu-prueba"),
    );
    changed |= copiar(
        &prepared.join("demo-cliente"),
        &root.join("rootfs/bin/demo-cliente"),
    );
    changed |= copiar(
        &prepared.join("soso-mono"),
        &root.join("rootfs/bin/soso-mono"),
    );
    changed |= copiar(
        &prepared.join("soso-files"),
        &root.join("rootfs/bin/soso-files"),
    );
    for file in [
        "runtime.o",
        "kernels.o",
        "libsal-soso.a",
        "link.ld",
        "sal_runtime.h",
        "manifest.txt",
    ] {
        changed |= copiar(
            &prepared.join("sdk").join(file),
            &root.join("rootfs/lib/sal").join(file),
        );
    }
    // Procedencia en la imagen: la versión publicada (`origen.txt`, como el
    // paquete `sal`), o la marca del modo desarrollo.
    let origen = prepared.join("sdk/origen.txt");
    if procedencia.starts_with("sal=") && origen.is_file() {
        changed |= copiar(&origen, &root.join("rootfs/lib/sal/origen.txt"));
    } else {
        changed |= copiar(&prepared.join("version"), &root.join("rootfs/lib/sal/origen.txt"));
    }
    changed |= quitar(&root.join("rootfs/lib/sal/source.lock"));
    changed |= copiar(
        &root.join("user/sal/sal-contar.sal"),
        &root.join("rootfs/usr/share/sal/sal-contar.sal"),
    );
    changed |= copiar(
        &root.join("tests/sal/hello.sal"),
        &root.join("rootfs/usr/share/sal/hello.sal"),
    );
    for file in ["imports.sal", "modulo.sal"] {
        changed |= copiar(
            &root.join("tests/sal").join(file),
            &root.join("rootfs/usr/share/sal").join(file),
        );
    }
    let share_esc = root.join("rootfs/usr/share/sal/escritorio");
    if let Ok(entries) = fs::read_dir(root.join("escritorio/src")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "sal") {
                changed |= copiar(&path, &share_esc.join(path.file_name().unwrap()));
            }
        }
    }
    let share_std = root.join("rootfs/usr/share/sal/std/io");
    let sal_std = prepared.join("std/io");
    if sal_std.is_dir() {
        if let Ok(entries) = fs::read_dir(&sal_std) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "sal") || path.file_name().is_some_and(|n| n == "Sal.toml") {
                    changed |= copiar(&path, &share_std.join(path.file_name().unwrap()));
                }
            }
        }
    }
    // Módulo propio de soso (tamaño de terminal) sobre el `std/io` de Sal.
    changed |= copiar(
        &root.join("user/sal/std/io/tty.sal"),
        &share_std.join("tty.sal"),
    );
    if prepared.join("native/sal").is_file() && prepared.join("native/sal-llc").is_file() {
        changed |= copiar(&prepared.join("native/sal"), &root.join("rootfs/bin/sal"));
        changed |= copiar(
            &prepared.join("native/sal-llc"),
            &root.join("rootfs/lib/sal/bin/sal-llc"),
        );
    } else {
        changed |= quitar(&root.join("rootfs/bin/sal"));
        changed |= quitar(&root.join("rootfs/lib/sal/bin/sal-llc"));
    }
    changed
}

pub fn test() {
    let root = super::project_root();
    build(&[]);
    ejecutar(
        Command::new("python3")
            .current_dir(&root)
            .arg("escritorio/tests/probar_host.py"),
    );
    super::build_image();
    super::build_user();
    ejecutar(Command::new("cargo").current_dir(root.join("user")).args([
        "build",
        "--release",
        "-p",
        "sal-runtime",
        "--example",
        "sonda",
    ]));
    ejecutar(Command::new("cargo").current_dir(&root).args([
        "build",
        "--release",
        "-p",
        "mkfs-soso",
    ]));
    ejecutar(
        Command::new("python3")
            .current_dir(&root)
            .arg("tests/sal/probar.py"),
    );
}

/// Versión `[package]` del `Cargo.toml` de un checkout de Sal.
fn version_de(fuente: &Path) -> Result<String, String> {
    let toml = fs::read_to_string(fuente.join("Cargo.toml"))
        .map_err(|e| format!("{}: {e}", fuente.join("Cargo.toml").display()))?;
    let mut en_package = false;
    for linea in toml.lines() {
        let l = linea.trim();
        if l.starts_with('[') {
            en_package = l == "[package]";
            continue;
        }
        if en_package {
            if let Some(v) = l.strip_prefix("version").map(str::trim_start) {
                if let Some(v) = v.strip_prefix('=') {
                    return Ok(v.trim().trim_matches('"').to_string());
                }
            }
        }
    }
    Err("el Cargo.toml de Sal no declara [package] version".into())
}

fn git_salida(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `cargo xtask sal-paquete --fuente DIR --out DIR [--forzar]`: fabrica el
/// paquete `sal` de soso (compilador nativo, backend LLVM y SDK) a partir de un
/// checkout **limpio** de Sal y lo publica en `<out>/sal/<versión>/`, con el
/// `indice.txt` de `<out>` regenerado.
///
/// Lo invoca el repositorio de Sal (`scripts/paquete-soso.sh`), que es quien
/// publica el paquete: soso sólo pone la receta, porque el SDK y la toolchain
/// para soso viven aquí. La versión sale del `Cargo.toml` de la fuente, nunca
/// de una constante de soso, y se compila en `target/sal-paquete/<versión>`
/// para no pisar el SDK con el que se construye el propio soso.
pub fn paquete(args: &[String]) {
    let mut fuente = None;
    let mut out = None;
    let mut forzar = false;
    let mut i = args.iter();
    while let Some(a) = i.next() {
        match a.as_str() {
            "--fuente" => fuente = i.next().map(std::path::PathBuf::from),
            "--out" => out = i.next().map(std::path::PathBuf::from),
            "--forzar" => forzar = true,
            _ => {
                eprintln!("uso: cargo xtask sal-paquete --fuente <checkout de Sal> --out <dir del repositorio> [--forzar]");
                exit(2);
            }
        }
    }
    let (Some(fuente), Some(out)) = (fuente, out) else {
        eprintln!("uso: cargo xtask sal-paquete --fuente <checkout de Sal> --out <dir del repositorio> [--forzar]");
        exit(2);
    };
    if let Err(e) = paquete_en(&fuente, &out, forzar) {
        eprintln!("xtask sal-paquete: {e}");
        exit(1);
    }
}

fn paquete_en(fuente: &Path, out: &Path, forzar: bool) -> Result<(), String> {
    let root = super::project_root();
    let fuente = fs::canonicalize(fuente).map_err(|e| format!("{}: {e}", fuente.display()))?;
    // Lo publicado tiene que poder rehacerse desde un commit: nada de cambios
    // sin commitear (era el problema de empaquetar el checkout de trabajo).
    let sucio = git_salida(&fuente, &["status", "--porcelain", "--untracked-files=no"])?;
    if !sucio.is_empty() {
        return Err(format!(
            "{} tiene cambios sin commitear; usa un worktree limpio de la etiqueta",
            fuente.display()
        ));
    }
    let version = version_de(&fuente)?;
    let commit = git_salida(&fuente, &["rev-parse", "HEAD"])?;
    let destino = out.join("sal").join(&version);
    if destino.exists() && !forzar {
        return Err(format!(
            "{} ya existe: una versión publicada no se rehace (--forzar si nadie la ha bajado aún)",
            destino.display()
        ));
    }
    let area = root.join("target/sal-paquete").join(&version);
    let _ = fs::remove_dir_all(&area);
    fs::create_dir_all(&area).map_err(|e| e.to_string())?;
    for script in ["scripts/sal-sdk.sh", "scripts/sal-native.sh"] {
        ejecutar(
            Command::new("bash")
                .current_dir(&root)
                .env("SOSO_SAL_SOURCE", &fuente)
                .env("SOSO_SAL_OUT", &area)
                .arg(script),
        );
    }
    ejecutar(
        Command::new("python3")
            .current_dir(&root)
            .arg("scripts/sal-elf.py")
            .arg(area.join("native/sal"))
            .arg(area.join("native/sal-llc")),
    );
    let leer = |p: std::path::PathBuf| fs::read(&p).map_err(|e| format!("{}: {e}", p.display()));
    let mut files = vec![("bin/sal".to_string(), leer(area.join("native/sal"))?)];
    for file in [
        "runtime.o",
        "kernels.o",
        "libsal-soso.a",
        "link.ld",
        "sal_runtime.h",
        "manifest.txt",
    ] {
        files.push((format!("lib/sal/{file}"), leer(area.join("sdk").join(file))?));
    }
    files.push(("lib/sal/bin/sal-llc".into(), leer(area.join("native/sal-llc"))?));
    // Standard está escrito en Sal; compilarlo directamente para soso
    // evita depender del wrapper Rust y de un árbol de fuentes en el guest.
    let host = compilar_sal(&root, &fuente);
    ejecutar(
        Command::new("bash")
            .current_dir(&root)
            .env("SOSO_SAL_SOURCE", &fuente)
            .env("SOSO_SAL_OUT", &area)
            .arg("scripts/sal-standard.sh")
            .arg(host),
    );
    files.push(("bin/standard".into(), leer(area.join("native/standard"))?));
    let repo = git_salida(&fuente, &["remote", "get-url", "origin"]).unwrap_or_default();
    files.push((
        "lib/sal/origen.txt".into(),
        format!("sal-paquete=1\nversion={version}\ncommit={commit}\nrepositorio={repo}\n").into_bytes(),
    ));
    let (_, pack, mut man) = soso_pkg_core::empaquetar::empaquetar(
        "sal",
        &version,
        Some(soso_abi::ABI_VERSION),
        files,
    )
    .map_err(|e| format!("{e}"))?;
    man.destino_sistema = true;
    // Los destinos `lib/sal/` sólo los entiende soso-pkg 0.3.0 en adelante.
    man.dependencias.push(soso_pkg_core::Dependency {
        nombre: "soso-pkg".into(),
        version: ">=0.3.0".into(),
    });
    let _ = fs::remove_dir_all(&destino);
    fs::create_dir_all(&destino).map_err(|e| e.to_string())?;
    fs::write(destino.join("paquete.txt"), man.format()).map_err(|e| e.to_string())?;
    fs::write(destino.join("paquete.pack"), &pack).map_err(|e| e.to_string())?;
    super::pkg_pack::generar_indice_en(out, |_| true)?;
    println!(
        "Paquete sal {version} ({}): {} ({} bytes)",
        &commit[..12],
        destino.display(),
        pack.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::url_paquete_nativo;

    #[test]
    fn paquete_nativo_usa_la_release_versionada() {
        for v in ["0.9.0", "0.10.0", "1.0.0"] {
            for ext in ["txt", "pack"] {
                assert_eq!(
                    url_paquete_nativo(v, ext),
                    format!("https://github.com/demonodojo/sal/releases/download/v{v}/sal-{v}-soso-x86_64.{ext}")
                );
            }
        }
    }

    #[test]
    fn paquetes_anteriores_conservan_su_origen() {
        for v in ["0.6.1", "0.7.1", "0.8.0", "0.8.1"] {
            for ext in ["txt", "pack"] {
                assert_eq!(
                    url_paquete_nativo(v, ext),
                    format!("https://raw.githubusercontent.com/demonodojo/sal/main/paquetes/sal/{v}/paquete.{ext}")
                );
            }
        }
    }
}
