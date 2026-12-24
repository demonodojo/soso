//! `cargo xtask release [--bump [patch|minor|major]] [--publish]`
//!
//! Empaqueta y opcionalmente publica en GitHub Releases. `--bump` sube
//! `VERSION` y la commitea (solo ese fichero). `--publish` empuja `HEAD` y
//! crea la release con `--target` en ese commit: sin eso, `gh release create`
//! etiqueta la punta de la rama por defecto del remoto, que todavía no tiene
//! el número nuevo.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, exit};

use soso_update_core::hash::hex_sha256;
use soso_update_core::manifest::Manifest;
use soso_update_core::pack::pack_rootfs_con;
use soso_update_core::semver::{parse as parse_semver, SemVer};
use soso_update_core::txn::metadata::{FileMetadata, release::ReleaseMetadata};

use crate::drivers::{self, DriverProfile};
use crate::version;

const GITHUB_BASE: &str = "https://github.com/demonodojo/soso/releases/latest/download";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bump {
    Patch,
    Minor,
    Major,
}

pub fn run(args: &[String]) {
    let (publish, bump) = parse_args(args);
    let (profile, perfil_nombre) = live_profile();
    // The normal profile already reads both root formats. The old candidate
    // name stays a local-only package, never the latest OTA release.
    let a1=perfil_nombre.trim().eq_ignore_ascii_case("live-usb-a1");
    if a1 && (publish || bump.is_some()) {
        eprintln!("release: live-usb-a1 aún es candidata; sólo empaquetado local, sin --publish ni --bump");
        exit(2);
    }
    let root = crate::project_root();
    // Antes de tocar nada: sin claves o sin contraseña no hay release.
    let firmante = publish.then(|| {
        crate::firma::require_release_keys(&root)
            .and_then(|()| crate::firma::Signer::open(&root))
            .unwrap_or_else(|e| { eprintln!("release: ABORTADO — {e}"); exit(1) })
    });
    // Con el último build, para no dejar un commit de versión sin release; se
    // repite después de compilar, que puede generar versiones nuevas.
    if publish { exigir_paquetes_publicados(&root); }
    if let Some(kind) = bump {
        aplicar_bump(&root, kind);
    }
    if publish {
        exigir_arbol_limpio_salvo_version(&root);
    }
    if bump.is_some() {
        commitear_version(&root);
    }

    let ver = version::read_version(&root);
    if parse_semver(&ver).is_none() {
        eprintln!("release: VERSION inválida: {ver}");
        exit(1);
    }

    crate::build_user();
    if !root.join(crate::ROOTFS_SHIM).is_file() {
        eprintln!("release: ABORTADO — falta el shim en {}", crate::ROOTFS_SHIM);
        exit(1);
    }
    // Without the WM digest the kernel would refuse the desktop on a v12 root.
    if profile.kernel_features.iter().any(|f| f == "v12-a1-desktop") {
        if let Err(e) = crate::desktop_digests(&root) {
            eprintln!("release: ABORTADO — sin escritorio verificable para la raíz v12: {e}");
            exit(1);
        }
        // Without theirs, `ask` and the desktop would silently lose the GPU,
        // and nobody could switch the machine off.
        for bin in ["soso-llm", "soso-comp", "soso-voz", "soso-hf", "halt", "reboot"] {
            if !root.join("rootfs/bin").join(bin).is_file() {
                eprintln!("release: ABORTADO — falta rootfs/bin/{bin}: el kernel no podría darle sus permisos en v12");
                exit(1);
            }
        }
    }
    let _ = crate::build_image_with_profile(&profile, true);
    crate::mkfs_rootfs_with_profile(true, &profile, crate::RootfsImgMode::PackOnly);

    let out_dir = if a1 { root.join(format!("target/release-soso-a1/v{ver}")) }
        else { root.join(format!("target/release-soso/v{ver}")) };
    std::fs::create_dir_all(&out_dir).expect("release dir");

    let kernel_src = root.join("target/kernel/x86_64-soso/debug/kernel");
    let kernel_dst = out_dir.join("kernel-x86_64");
    std::fs::copy(&kernel_src, &kernel_dst).expect("copiar kernel");
    strip_kernel(&kernel_dst);
    if let Some(firmante) = &firmante {
        exigir_paquetes_publicados(&root);
        let v = parse_semver(&ver).unwrap();
        let sin_firma = std::fs::read(&kernel_dst).expect("leer kernel");
        let firmado = firmante.sign(&sin_firma, "kernel", 0, (v.major as u32, v.minor as u32, v.patch as u32))
            .unwrap_or_else(|e| { eprintln!("release: ABORTADO — {e}"); exit(1) });
        std::fs::write(&kernel_dst, firmado).expect("escribir kernel firmado");
    }

    // El cliente OTA se distribuye por soso-pkg: no actualizar el ejecutable
    // mientras se está usando para armar/aplicar la pareja kernel+rootfs.
    let (pack_blob, files) = pack_rootfs_con(&root.join("rootfs"), |p| p != "bin/soso-update")
        .expect("empaquetar rootfs");
    // Segunda barrera: `PackWriter::should_pack` ya filtra, pero una release
    // publicada con la clave SSH o los logs de la máquina que empaquetó no se
    // puede despublicar. Más vale abortar aquí.
    let coladas: Vec<_> = files
        .iter()
        .filter_map(|f| soso_update_core::por_que_se_excluye(&f.path).map(|m| (&f.path, m)))
        .collect();
    if !coladas.is_empty() {
        eprintln!("release: ABORTADO — el pack incluye rutas que nunca deben publicarse:");
        for (p, m) in &coladas {
            eprintln!("  {p} ({m:?})");
        }
        exit(1);
    }
    let pack_path = out_dir.join("rootfs.pack");
    std::fs::write(&pack_path, &pack_blob).expect("rootfs.pack");

    let kernel_bytes = std::fs::read(&kernel_dst).expect("leer kernel");
    let kernel_hash = hex_sha256(&kernel_bytes);
    let pack_hash = hex_sha256(&pack_blob);

    let manifest = Manifest {
        version: parse_semver(&ver).unwrap(),
        version_raw: ver.clone(),
        build: version::git_build(&root),
        fecha: version::build_date(),
        kernel_hash: kernel_hash.clone(),
        kernel_size: kernel_bytes.len() as u64,
        pack_hash: pack_hash.clone(),
        pack_size: pack_blob.len() as u64,
        compat: Some(compat_de(&profile, &perfil_nombre)),
        files,
    };
    // Lo mismo que hace `soso-update` al bajarlo: una release que el cliente
    // rechaza no se publica (la 0.3.8 salió con `bin/rustc` por encima del
    // límite por fichero y ningún soso podía actualizarse).
    let manifest_text = manifest.format();
    let leido = Manifest::parse(&manifest_text).unwrap_or_else(|e| {
        eprintln!("release: ABORTADO — el cliente no puede leer el manifiesto: {e}");
        exit(1);
    });
    if let Err(e) = leido.validate() {
        eprintln!("release: ABORTADO — el manifiesto no pasa la validación del cliente: {e}");
        exit(1);
    }
    let manifest_path = out_dir.join("manifest.txt");
    std::fs::write(&manifest_path, &manifest_text).expect("manifest.txt");

    // Detached publisher metadata: its hash is exposed independently by the
    // GitHub release-asset API, avoiding a circular manifest/sidecar digest.
    // The target OS uses root ownership; host UID/GID must never leak into a
    // release built by an unprivileged workstation account.
    let mut native_files=BTreeMap::new();
    for entry in &manifest.files {
        if !soso_update_core::es_administrada(&entry.path) {continue;}
        let path=root.join("rootfs").join(&entry.path);
        let metadata=native_file_metadata(&path).unwrap_or_else(|e|{
            eprintln!("release: {}: {e}",entry.path);exit(1)
        });
        native_files.insert(entry.path.clone(),metadata);
    }
    let release_identity=root.join("rootfs/etc/soso-release");
    let identity_mtime=std::fs::symlink_metadata(&release_identity).ok()
        .and_then(|m|u64::try_from(m.mtime()).ok()).unwrap_or(0);
    native_files.insert("etc/soso-release".into(),FileMetadata{
        uid:0,gid:0,mode:0o644,mtime:identity_mtime,
    });
    let native_file_count=native_files.len();
    let native_metadata=ReleaseMetadata::new(manifest_text.as_bytes(),native_files)
        .unwrap_or_else(|e|{eprintln!("release: metadata nativa inválida: {e:?}");exit(1)});
    let native_metadata_bytes=native_metadata.format(manifest_text.as_bytes())
        .unwrap_or_else(|e|{eprintln!("release: no se pudo serializar metadata nativa: {e:?}");exit(1)});
    let native_metadata_path=out_dir.join("metadata.release.rec");
    std::fs::write(&native_metadata_path,&native_metadata_bytes).expect("metadata.release.rec");

    let notes = out_dir.join("NOTES.md");
    std::fs::write(
        &notes,
        format!(
            "# soso {ver}\n\n\
             Descarga desde soso instalado:\n\n\
             ```\n\
             soso-update comprobar\n\
             soso-update aplicar\n\
             ```\n\n\
             URL base: {GITHUB_BASE}\n"
        ),
    )
    .expect("NOTES.md");

    println!("release: artefactos en {}", out_dir.display());
    println!("  kernel-x86_64 ({} B)", kernel_bytes.len());
    println!("  rootfs.pack ({} B)", pack_blob.len());
    println!("  manifest.txt ({} ficheros)", manifest.files.len());
    println!("  metadata.release.rec ({} entradas; SHA-256 {})",
        native_file_count,hex_sha256(&native_metadata_bytes));

    if !publish {
        println!("release: usa --publish para subir con gh release create");
        return;
    }

    let tag = format!("v{ver}");
    let st = Command::new("gh")
        .args(["auth", "status"])
        .status()
        .unwrap_or_else(|e| {
            eprintln!("release: gh no disponible: {e}");
            exit(1);
        });
    if !st.success() {
        eprintln!("release: gh auth status falló — ejecuta `gh auth login`");
        exit(1);
    }

    empujar_head(&root);
    let destino = sha_head(&root);
    let titulo = format!("soso {ver}");
    let notas = notes.to_str().unwrap();
    let mut gh_args = argumentos_gh(&tag, &titulo, notas, &destino);
    gh_args.push(manifest_path.to_str().unwrap().to_string());
    gh_args.push(native_metadata_path.to_str().unwrap().to_string());
    gh_args.push(pack_path.to_str().unwrap().to_string());
    gh_args.push(kernel_dst.to_str().unwrap().to_string());
    let status = Command::new("gh")
        .args(&gh_args)
        .status()
        .expect("gh release create");
    if !status.success() {
        eprintln!("release: gh release create falló; el commit ya está en origin");
        exit(status.code().unwrap_or(1));
    }
    println!("release: publicado {tag} ({destino})");
}

const ARTEFACTOS: [&str; 4] = ["manifest.txt", "metadata.release.rec", "rootfs.pack", "kernel-x86_64"];

/// `release-firmar [vX.Y.Z]`: firma y publica el borrador que dejó CI, que no
/// tiene la clave. Se firma lo que CI compiló, sin recompilarlo aquí.
pub fn firmar_borrador(args: &[String]) -> Result<(), String> {
    let root = crate::project_root();
    let ver = match args {
        [] => version::read_version(&root),
        [v] => v.trim_start_matches('v').to_string(),
        _ => return Err("uso: cargo xtask release-firmar [vX.Y.Z]".into()),
    };
    parse_semver(&ver).ok_or_else(|| format!("versión inválida: {ver}"))?;
    let tag = format!("v{ver}");
    crate::firma::require_release_keys(&root)?;
    let sin_firma = crate::pkg_pack::sin_firma_valida(&root)?;
    if !sin_firma.is_empty() {
        return Err(format!("el catálogo no tiene firmado {}: cargo xtask pkg-publicar", sin_firma.join(", ")));
    }
    let gh = |args: &[&str]| -> Result<String, String> {
        let out = Command::new("gh").args(args).current_dir(&root).output().map_err(|e| format!("gh: {e}"))?;
        if out.status.success() { Ok(String::from_utf8_lossy(&out.stdout).trim().to_string()) }
        else { Err(format!("gh {} {}: {}", args[0], args[1], String::from_utf8_lossy(&out.stderr).trim())) }
    };
    let datos = gh(&["release", "view", &tag, "--json", "isDraft,targetCommitish",
        "--jq", "\"\\(.isDraft) \\(.targetCommitish)\""])?;
    let Some(("true", commit)) = datos.split_once(' ') else {
        return Err(format!("{tag} no es un borrador: ya está publicada y no se cambia"));
    };
    let dir = root.join("target/release-soso").join(format!("borrador-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    println!("release: bajando el borrador {tag} (commit {commit})");
    gh(&["release", "download", &tag, "--dir", dir.to_str().ok_or("ruta no UTF-8")?])?;
    let firmante = crate::firma::Signer::open(&root)?;
    firmar_artefactos(&dir, &ver, commit, &firmante)?;
    let rutas: Vec<String> = ARTEFACTOS.iter().filter(|a| **a != "rootfs.pack")
        .map(|a| dir.join(a).to_string_lossy().into_owned()).collect();
    let mut subir = vec!["release", "upload", &tag, "--clobber"];
    subir.extend(rutas.iter().map(String::as_str));
    gh(&subir)?;
    // Lo último: hasta aquí un fallo deja un borrador que se puede repetir.
    gh(&["release", "edit", &tag, "--draft=false", "--latest"])?;
    println!("release: publicado {tag} firmado ({commit})");
    Ok(())
}

/// Firma el kernel de `dir` y rehace lo que depende de sus bytes. Antes
/// comprueba que los artefactos son los que dice el manifiesto.
fn firmar_artefactos(dir: &Path, ver: &str, commit: &str, firmante: &crate::firma::Signer) -> Result<(), String> {
    let leer = |n: &str| std::fs::read(dir.join(n)).map_err(|e| format!("{n}: {e}"));
    let viejo = leer("manifest.txt")?;
    let mut man = Manifest::parse(std::str::from_utf8(&viejo).map_err(|e| e.to_string())?)
        .map_err(|e| format!("manifiesto del borrador: {e}"))?;
    man.validate().map_err(|e| format!("manifiesto del borrador: {e}"))?;
    let (kernel, pack) = (leer("kernel-x86_64")?, leer("rootfs.pack")?);
    if man.version_raw != ver { return Err(format!("el borrador es de la {}, no de la {ver}", man.version_raw)); }
    // `git describe` da el commit abreviado, o `vX.Y.Z-N-gCOMMIT`.
    // Compilar en CI puede tocar algún fichero generado que está en git.
    let build = man.build.trim_end_matches("-dirty").rsplit("-g").next().unwrap_or("");
    if build.len() < 7 || !commit.starts_with(build) {
        return Err(format!("el borrador se compiló desde «{}», no desde {commit}", man.build));
    }
    if hex_sha256(&kernel) != man.kernel_hash || hex_sha256(&pack) != man.pack_hash {
        return Err("los ficheros del borrador no son los de su manifiesto".into());
    }
    let raw = leer("metadata.release.rec")?;
    let meta = ReleaseMetadata::admit(&raw, &viejo, soso_update_core::sha256(&viejo), soso_update_core::sha256(&raw))
        .map_err(|e| format!("metadata del borrador: {e:?}"))?;
    let v = man.version;
    let kernel = firmante.sign(&kernel, "kernel", 0, (v.major, v.minor, v.patch))?;
    man.kernel_hash = hex_sha256(&kernel);
    man.kernel_size = kernel.len() as u64;
    let nuevo = man.format();
    Manifest::parse(&nuevo).map_err(|e| e.to_string())?.validate().map_err(|e| e.to_string())?;
    let meta = ReleaseMetadata::new(nuevo.as_bytes(), meta.iter().map(|(p, m)| (p.to_string(), m.clone())).collect())
        .and_then(|m| m.format(nuevo.as_bytes())).map_err(|e| format!("metadata nativa: {e:?}"))?;
    for (n, bytes) in [("kernel-x86_64", &kernel[..]), ("manifest.txt", nuevo.as_bytes()), ("metadata.release.rec", &meta)] {
        std::fs::write(dir.join(n), bytes).map_err(|e| format!("{n}: {e}"))?;
    }
    Ok(())
}

/// `soso-update` y `soso-pkg` llegan sólo por el catálogo: una release con
/// paquetes sin publicar deja a las máquinas con los clientes viejos.
fn exigir_paquetes_publicados(root: &Path) {
    let faltan = crate::pkg_pack::pendientes(root)
        .unwrap_or_else(|e| { eprintln!("release: ABORTADO — {e}"); exit(1) });
    if faltan.is_empty() { return; }
    eprintln!("release: ABORTADO — hay paquetes sin publicar en el catálogo:");
    for f in &faltan { eprintln!("  {f}"); }
    eprintln!("  ejecuta «cargo xtask pkg-publicar» y commitea rootfs/share/paquetes");
    exit(1);
}

/// Argumentos de `gh release create`. `--target` es el commit empujado:
/// el valor por defecto de gh es la punta remota de la rama por defecto.
fn argumentos_gh(tag: &str, titulo: &str, notas: &str, destino: &str) -> Vec<String> {
    [
        "release",
        "create",
        tag,
        "--target",
        destino,
        "--title",
        titulo,
        "--notes-file",
        notas,
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn empujar_head(root: &Path) {
    println!("release: git push origin HEAD");
    let status = Command::new("git")
        .args(["-C", root.to_str().unwrap(), "push", "origin", "HEAD"])
        .status()
        .unwrap_or_else(|e| {
            eprintln!("release: git push: {e}");
            exit(1);
        });
    if !status.success() {
        eprintln!("release: git push falló; no creo la release. Sin --force.");
        exit(status.code().unwrap_or(1));
    }
}

fn sha_head(root: &Path) -> String {
    let out = Command::new("git")
        .args(["-C", root.to_str().unwrap(), "rev-parse", "HEAD"])
        .output()
        .unwrap_or_else(|e| {
            eprintln!("release: git rev-parse: {e}");
            exit(1);
        });
    if !out.status.success() {
        eprintln!("release: git rev-parse falló");
        exit(1);
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.len() != 40 {
        eprintln!("release: HEAD no es un SHA completo: {sha}");
        exit(1);
    }
    sha
}

fn parse_args(args: &[String]) -> (bool, Option<Bump>) {
    let mut publish = false;
    let mut bump = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--publish" => publish = true,
            "--bump" => {
                bump = Some(match args.get(i + 1).map(String::as_str) {
                    Some("major") => {
                        i += 1;
                        Bump::Major
                    }
                    Some("minor") => {
                        i += 1;
                        Bump::Minor
                    }
                    Some("patch") => {
                        i += 1;
                        Bump::Patch
                    }
                    Some(other) if other.starts_with('-') || other.is_empty() => Bump::Patch,
                    Some(other) => {
                        eprintln!("release: --bump espera patch, minor o major, no {other}");
                        exit(1);
                    }
                    None => Bump::Patch,
                });
            }
            other => {
                eprintln!(
                    "release: argumento desconocido: {other}\n\
                     uso: cargo xtask release [--bump [patch|minor|major]] [--publish]"
                );
                exit(1);
            }
        }
        i += 1;
    }
    (publish, bump)
}

fn aplicar_bump(root: &Path, kind: Bump) {
    let actual = version::read_version(root);
    let parsed = parse_semver(&actual).unwrap_or_else(|| {
        eprintln!("release: VERSION inválida: {actual}");
        exit(1);
    });
    let nueva = bump_semver(parsed, kind);
    let texto = format_semver(&nueva);
    let tag = format!("v{texto}");
    if tag_existe(root, &tag) {
        eprintln!("release: la etiqueta {tag} ya existe");
        exit(1);
    }
    version::write_version(root, &texto);
    println!("release: VERSION {actual} → {texto}");
}

fn bump_semver(v: SemVer, kind: Bump) -> SemVer {
    match kind {
        Bump::Major => SemVer {
            major: v.major + 1,
            minor: 0,
            patch: 0,
        },
        Bump::Minor => SemVer {
            major: v.major,
            minor: v.minor + 1,
            patch: 0,
        },
        Bump::Patch => SemVer {
            major: v.major,
            minor: v.minor,
            patch: v.patch + 1,
        },
    }
}

fn format_semver(v: &SemVer) -> String {
    format!("{}.{}.{}", v.major, v.minor, v.patch)
}

fn tag_existe(root: &Path, tag: &str) -> bool {
    Command::new("git")
        .args([
            "-C",
            root.to_str().unwrap(),
            "rev-parse",
            "-q",
            "--verify",
            &format!("refs/tags/{tag}"),
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn exigir_arbol_limpio_salvo_version(root: &Path) {
    let sucios = rutas_sucias(root);
    let ajenos: Vec<_> = sucios.into_iter().filter(|p| p != "VERSION").collect();
    if !ajenos.is_empty() {
        eprintln!("release: el árbol tiene cambios que no son VERSION:");
        for p in &ajenos {
            eprintln!("  {p}");
        }
        eprintln!("release: commitea o aparta esos cambios antes de --publish");
        exit(1);
    }
}

fn rutas_sucias(root: &Path) -> Vec<String> {
    let out = Command::new("git")
        .args(["-C", root.to_str().unwrap(), "status", "--porcelain"])
        .output()
        .unwrap_or_else(|e| {
            eprintln!("release: git status: {e}");
            exit(1);
        });
    if !out.status.success() {
        eprintln!("release: git status falló");
        exit(1);
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(ruta_porcelain)
        .collect()
}

fn ruta_porcelain(line: &str) -> Option<String> {
    if line.len() < 4 {
        return None;
    }
    let path = line[3..].trim();
    let path = path.split(" -> ").last().unwrap_or(path);
    if path.is_empty() {
        None
    } else {
        Some(path.to_string())
    }
}

fn commitear_version(root: &Path) {
    let ver = version::read_version(root);
    let add = Command::new("git")
        .args(["-C", root.to_str().unwrap(), "add", "--", "VERSION"])
        .status()
        .unwrap_or_else(|e| {
            eprintln!("release: git add VERSION: {e}");
            exit(1);
        });
    if !add.success() {
        eprintln!("release: git add VERSION falló");
        exit(1);
    }
    let staged = Command::new("git")
        .args([
            "-C",
            root.to_str().unwrap(),
            "diff",
            "--cached",
            "--quiet",
            "--",
            "VERSION",
        ])
        .status()
        .unwrap_or_else(|e| {
            eprintln!("release: git diff VERSION: {e}");
            exit(1);
        });
    if staged.success() {
        println!("release: VERSION {ver} ya estaba commiteada");
        return;
    }
    let commit = Command::new("git")
        .args(["-C", root.to_str().unwrap(), "commit", "-m", &ver])
        .status()
        .unwrap_or_else(|e| {
            eprintln!("release: git commit VERSION: {e}");
            exit(1);
        });
    if !commit.success() {
        eprintln!("release: git commit VERSION falló");
        exit(1);
    }
    println!("release: commit {ver}");
}

/// Quita la información de depuración del kernel que se publica.
///
/// El perfil de compilación es `debug`, así que dos tercios largos del ELF son
/// secciones `.debug_*` que nadie lee en tiempo de ejecución (el kernel no
/// resuelve símbolos para sus panics). Descargarlas en cada actualización sería
/// pagar ~25 MB por nada; el binario con símbolos sigue en `target/` para gdb.
pub(crate) fn strip_kernel(path: &std::path::Path) {
    let antes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    for tool in ["strip", "llvm-strip"] {
        let ok = Command::new(tool)
            .arg("-s")
            .arg(path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            let despues = std::fs::metadata(path).map(|m| m.len()).unwrap_or(antes);
            println!(
                "release: kernel sin símbolos de depuración ({antes} B -> {despues} B, {tool})"
            );
            return;
        }
    }
    eprintln!("release: aviso — no encontré strip/llvm-strip, publico el kernel entero ({antes} B)");
}

/// Perfil con el que se construye la release, y su nombre para el manifiesto.
fn live_profile() -> (DriverProfile, String) {
    match std::env::var("SOSO_DRIVERS") {
        Ok(v) if !v.is_empty() => (drivers::profile_from_arg(&v), v),
        _ => (drivers::preset_live_usb(), "live-usb".to_string()),
    }
}

/// Contrato de compatibilidad de la release (U0 §8, emitido en U3).
///
/// Sin estas líneas el cliente no puede saber si el paquete sirve para su
/// máquina, y `compat::exigir` rechaza los manifiestos que no las traen.
fn compat_de(profile: &DriverProfile, perfil: &str) -> soso_update_core::Compat {
    soso_update_core::Compat {
        arch: "x86_64".to_string(),
        perfil: perfil.to_string(),
        drivers: drivers_declarados(profile),
        abi: soso_abi::ABI_VERSION,
        fs: soso_update_core::compat::FS_FORMATO.to_string(),
        min_shim: soso_update_core::compat::SHIM_VERSION,
        min_recuperador: soso_update_core::compat::RECUPERADOR_VERSION,
    }
}

/// Drivers que trae la release, con el nombre corto que usa el cliente.
/// `drv-all` se expande: un manifiesto que dijera «all» obligaría al cliente a
/// conocer el significado de cada meta-feature de este repositorio.
fn drivers_declarados(profile: &DriverProfile) -> Vec<String> {
    let feats = drivers::kernel_feature_args(profile);
    let mut out: Vec<String> = Vec::new();
    let mut push = |n: &str| {
        let n = n.to_string();
        if !out.contains(&n) {
            out.push(n);
        }
    };
    const TODOS: &[&str] = &[
        "virtio-blk", "virtio-net", "e1000e", "rtl8169", "nvme", "usb", "gpu-nvidia",
        "live-disk", "hda",
    ];
    for f in &feats {
        if f == "drv-all" {
            for t in TODOS {
                push(t);
            }
        } else if let Some(n) = f.strip_prefix("drv-") {
            push(n);
        }
    }
    for p in &profile.lxdde_ports {
        push(p);
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn bump_patch_por_defecto() {
        let (publish, bump) = parse_args(&args(&["--bump", "--publish"]));
        assert!(publish);
        assert_eq!(bump, Some(Bump::Patch));
    }

    #[test]
    fn a_draft_is_signed_only_if_it_is_what_it_says() {
        let dir = std::env::temp_dir().join(format!("xtask-borrador-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("raiz/etc")).unwrap();
        std::fs::write(dir.join("raiz/etc/motd"), "hola\n").unwrap();
        let firmante = crate::firma::test_signer(&dir);
        let (pack, files) = pack_rootfs_con(&dir.join("raiz"), |_| true).unwrap();
        let (perfil, nombre) = live_profile();
        let kernel = b"\x7fELF kernel".to_vec();
        let man = Manifest {
            version: parse_semver("0.6.0").unwrap(), version_raw: "0.6.0".into(),
            build: "0123456-dirty".into(), fecha: "2026-12-24".into(),
            kernel_hash: hex_sha256(&kernel), kernel_size: kernel.len() as u64,
            pack_hash: hex_sha256(&pack), pack_size: pack.len() as u64,
            compat: Some(compat_de(&perfil, &nombre)), files,
        }.format();
        let uno = FileMetadata { uid: 0, gid: 0, mode: 0o644, mtime: 7 };
        let meta = ReleaseMetadata::new(man.as_bytes(), BTreeMap::from([("etc/motd".to_string(), uno.clone()), ("etc/soso-release".to_string(), uno)]))
            .unwrap().format(man.as_bytes()).unwrap();
        let poner = |k: &[u8]| {
            for (n, b) in [("kernel-x86_64", k), ("manifest.txt", man.as_bytes()), ("rootfs.pack", &pack), ("metadata.release.rec", &meta)] {
                std::fs::write(dir.join(n), b).unwrap();
            }
        };
        let commit = "0123456789abcdef0123456789abcdef01234567";
        poner(b"otro kernel");
        assert!(firmar_artefactos(&dir, "0.6.0", commit, &firmante).is_err());
        poner(&kernel);
        assert!(firmar_artefactos(&dir, "0.6.1", commit, &firmante).is_err());
        assert!(firmar_artefactos(&dir, "0.6.0", &commit.replace('0', "f"), &firmante).is_err());
        firmar_artefactos(&dir, "0.6.0", commit, &firmante).unwrap();

        let firmado = std::fs::read(dir.join("kernel-x86_64")).unwrap();
        let claim = soso_firma::verify(&firmado, &[firmante.key().to_vec()]).unwrap();
        assert!(claim.is_named("kernel") && claim.version == (0, 6, 0) && claim.capabilities == 0);
        assert_eq!(soso_firma::body(&firmado), kernel);
        let nuevo = std::fs::read(dir.join("manifest.txt")).unwrap();
        let man = Manifest::parse(std::str::from_utf8(&nuevo).unwrap()).unwrap();
        assert_eq!((man.kernel_hash.as_str(), man.kernel_size), (hex_sha256(&firmado).as_str(), firmado.len() as u64));
        let raw = std::fs::read(dir.join("metadata.release.rec")).unwrap();
        ReleaseMetadata::admit(&raw, &nuevo, soso_update_core::sha256(&nuevo), soso_update_core::sha256(&raw)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bump_minor() {
        let (publish, bump) = parse_args(&args(&["--publish", "--bump", "minor"]));
        assert!(publish);
        assert_eq!(bump, Some(Bump::Minor));
    }

    #[test]
    fn solo_empaquetar() {
        let (publish, bump) = parse_args(&args(&[]));
        assert!(!publish);
        assert_eq!(bump, None);
    }

    #[test]
    fn la_etiqueta_apunta_al_commit_empujado() {
        let gh = argumentos_gh(
            "v0.3.26",
            "soso 0.3.26",
            "NOTES.md",
            "0123456789abcdef0123456789abcdef01234567",
        );
        let target = gh.iter().position(|a| a == "--target").unwrap();
        assert_eq!(gh[target + 1], "0123456789abcdef0123456789abcdef01234567");
        assert!(gh.iter().any(|a| a == "v0.3.26"));
    }

    #[test]
    fn bump_semver_resetea_los_campos_menores() {
        let v = parse_semver("0.3.2").unwrap();
        assert_eq!(format_semver(&bump_semver(v, Bump::Patch)), "0.3.3");
        assert_eq!(format_semver(&bump_semver(v, Bump::Minor)), "0.4.0");
        assert_eq!(format_semver(&bump_semver(v, Bump::Major)), "1.0.0");
    }

    #[test]
    fn porcelain_ignora_renombres_y_toma_el_destino() {
        assert_eq!(
            ruta_porcelain("R  docs/a.md -> docs/b.md").as_deref(),
            Some("docs/b.md")
        );
        assert_eq!(ruta_porcelain(" M VERSION").as_deref(), Some("VERSION"));
        assert_eq!(ruta_porcelain(""), None);
    }
}

/// `cargo xtask placa-kernel [--base MANIFEST]`: un kernel de prueba para una
/// placa ya instalada, sin publicar release.
///
/// Compila el kernel con el perfil de la release y escribe en
/// `target/placa-kernel/` ese kernel y el manifiesto de la versión instalada
/// (`--base`, por defecto `target/release-soso/v<VERSION>/manifest.txt`) con la
/// línea `kernel` cambiada. Como los ficheros del rootfs son los de la placa,
/// `soso-update aplicar --local` no necesita el `rootfs.pack` (793 MB): sólo
/// lee del pack los tramos de ficheros que cambian, y no cambia ninguno. Lo
/// demás —transacción, vuelta atrás si no arranca— es el camino de siempre.
/// `scripts/placa-kernel.sh` lo sube por SSH y lo aplica.
pub fn placa_kernel(args: &[String]) {
    let root = crate::project_root();
    let ver = version::read_version(&root);
    let mut base = root.join(format!("target/release-soso/v{ver}/manifest.txt"));
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--base" && i + 1 < args.len() {
            base = std::path::PathBuf::from(&args[i + 1]);
            i += 1;
        }
        i += 1;
    }
    let base_text = std::fs::read_to_string(&base).unwrap_or_else(|e| {
        eprintln!(
            "placa-kernel: no puedo leer {} ({e}); bájalo con `gh release download v<VERSIÓN> -p manifest.txt`",
            base.display()
        );
        exit(1);
    });
    let mut man = Manifest::parse(&base_text).unwrap_or_else(|e| {
        eprintln!("placa-kernel: manifiesto base ilegible: {e}");
        exit(1);
    });

    let (profile, _) = live_profile();
    let _ = crate::build_image_with_profile(&profile, true);

    let out_dir = root.join("target/placa-kernel");
    std::fs::create_dir_all(&out_dir).expect("placa-kernel dir");
    let kernel_dst = out_dir.join("kernel-x86_64");
    std::fs::copy(root.join("target/kernel/x86_64-soso/debug/kernel"), &kernel_dst)
        .expect("copiar kernel");
    strip_kernel(&kernel_dst);
    let kernel_bytes = std::fs::read(&kernel_dst).expect("leer kernel");

    // El build distingue la prueba de la release en `soso-update estado`, y
    // así la siguiente release de verdad se ofrece como nueva.
    man.build = format!("{}-k", version::git_build(&root));
    man.kernel_hash = hex_sha256(&kernel_bytes);
    man.kernel_size = kernel_bytes.len() as u64;
    let text = man.format();
    if let Err(e) = Manifest::parse(&text).map_err(|e| e.to_string()).and_then(|m| {
        m.validate().map_err(|e| e.to_string())
    }) {
        eprintln!("placa-kernel: el cliente no aceptaría el manifiesto: {e}");
        exit(1);
    }
    std::fs::write(out_dir.join("manifest.txt"), &text).expect("manifest.txt");
    println!("placa-kernel: {} sobre la base {}", out_dir.display(), base.display());
    println!("  kernel-x86_64 ({} B, build {})", kernel_bytes.len(), man.build);
}

/// Metadata a released file gets on v12. The mode follows the policy that
/// converted and freshly installed roots use: the one of the build machine
/// depends on its umask, and would make every update rewrite the whole root.
pub(crate) fn native_file_metadata(path:&Path)->Result<FileMetadata,String> {
    use std::io::Read;
    let meta=std::fs::symlink_metadata(path).map_err(|e|e.to_string())?;
    if !meta.file_type().is_file() || meta.nlink()!=1 {
        return Err("no es un fichero regular sin alias".into());
    }
    let mut head=Vec::new();
    std::fs::File::open(path).and_then(|f|f.take(4).read_to_end(&mut head)).map_err(|e|e.to_string())?;
    Ok(FileMetadata{
        uid:0,gid:0,mode:if sosofs::policy::is_executable(&head) {0o755} else {0o644},
        mtime:u64::try_from(meta.mtime()).map_err(|_|"mtime negativo")?,
    })
}
