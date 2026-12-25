//! Signature cases of the A2 suite: which updaters and kernels an installed v12
//! accepts, and how it gets out of an update that leaves it without an updater.

use super::*;
use soso_update_core::txn::TxnState;

/// `soso-update` as the kernel would find it signed by the catalogue. `n` makes
/// each one a different file: only the signature can admit them.
fn updater(root: &Path, n: u32) -> Result<Vec<u8>, String> {
    let mut elf = soso_firma::body(&std::fs::read(root.join("rootfs/bin/soso-update")).map_err(|e| e.to_string())?).to_vec();
    elf.extend_from_slice(format!("variante {n}").as_bytes());
    crate::firma::test_signer()?.sign(&elf, "soso-update", soso_abi::CAP_SYSTEM_UPDATE, (0, 1, n))
}

/// The version `n` patches after the one being built.
pub(super) fn kernel(root: &Path, body: &[u8], n: u32) -> Result<Vec<u8>, String> {
    let v = soso_update_core::semver::parse(&crate::version::read_version(root)).ok_or("VERSION inválida")?;
    crate::firma::test_signer()?.sign(body, "kernel", 0, (v.major, v.minor, v.patch + n))
}

/// Write `files` in the root of a disk that is off, creating their directories.
pub(super) fn put(image: &Path, files: &[(String, Vec<u8>, u16)]) -> Result<(), String> {
    let mut editor = sosofs::migration::OfflineV12::open(A2Root::open(image, true)?, sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e| format!("{e:?}"))?;
    let mut view = editor.authorized(sosofs::permissions::Identity { uid: 0, gid: 0, groups: &[] }, 0o022);
    for (path, data, mode) in files {
        for (at, _) in path.match_indices('/').filter(|(at, _)| *at != 0) {
            match view.path_metadata(&path[..at], false) {
                Ok(_) => {}
                Err(sosofs::permissions::AuthorizationError::Filesystem(sosofs::FsError::NotFound)) =>
                    view.create(&path[..at], &[], 1, 0o755, true).map_err(|e| format!("{path}: {e:?}"))?,
                Err(e) => return Err(format!("{path}: {e:?}")),
            }
        }
        view.replace_or_create_regular(path, data, 1, *mode).map_err(|e| format!("{path}: {e:?}"))?;
        view.chmod(path, *mode).map_err(|e| format!("{path}: {e:?}"))?;
    }
    Ok(())
}

fn catalogue(root: &Path, work: &Path, n: u32) -> Result<Vec<(String, Vec<u8>, u16)>, String> {
    let dir = work.join(format!("catalogo-{n}"));
    let version = format!("0.1.{n}");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    crate::pkg_pack::catalogo_de_prueba(&dir, &version, updater(root, n)?)?;
    ["indice.txt".to_string(), format!("soso-update/{version}/paquete.txt"), format!("soso-update/{version}/paquete.pack")]
        .into_iter().map(|f| Ok((format!("/var/catalogo-{n}/{f}"),
            std::fs::read(dir.join(&f)).map_err(|e| format!("{f}: {e}"))?, 0o644))).collect()
}

const UNSIGNED: &str = "/tmp/a2-sin-firma";

/// Before the first boot: updaters to be judged by their signature, and the
/// same release with its kernel unsigned.
pub(super) fn prepare(root: &Path, image: &Path, kernel: &[u8]) -> Result<(), String> {
    use soso_update_core::{hash::hex_sha256, manifest::Manifest, txn::{TxnId, metadata::release::ReleaseMetadata,
        native_publish::guest_fixture}};
    let good = updater(root, 90)?;
    let mut altered = good.clone();
    altered[0x200] ^= 1;
    let old = crate::firma::test_signer()?.sign(&good, "soso-update", soso_abi::CAP_SYSTEM_UPDATE, (0, 0, 1))?;
    let other = crate::firma::test_signer()?.sign(&good, "soso-otro", soso_abi::CAP_SYSTEM_UPDATE, (0, 1, 90))?;
    let unsigned = soso_firma::body(&good).to_vec();

    let (manifest, sidecar, pack, mut fixture) = {
        let mut editor = sosofs::migration::OfflineV12::open(A2Root::open(image, true)?, sosofs::migration::OFFLINE_LIMIT)
            .map_err(|e| format!("{e:?}"))?;
        let mut view = editor.authorized(sosofs::permissions::Identity { uid: 0, gid: 0, groups: &[] }, 0o077);
        let mut read = |path: &str| view.read(path).map_err(|e| format!("{path}: {e:?}"));
        (read(&format!("{A2_RELEASE_DIR}/manifest.txt"))?, read(&format!("{A2_RELEASE_DIR}/metadata.release.rec"))?,
            read(&format!("{A2_RELEASE_DIR}/rootfs.pack"))?, read(&format!("/{}", guest_fixture::ROOT_MARKER))?)
    };
    let hash = soso_update_core::sha256;
    let metadata = ReleaseMetadata::admit(&sidecar, &manifest, hash(&manifest), hash(&sidecar)).map_err(|e| format!("{e:?}"))?;
    let mut changed = Manifest::parse(std::str::from_utf8(&manifest).map_err(|e| e.to_string())?).map_err(|e| format!("{e:?}"))?;
    changed.kernel_hash = hex_sha256(kernel);
    changed.kernel_size = kernel.len() as u64;
    let changed = changed.format().into_bytes();
    let sidecar = ReleaseMetadata::new(&changed, metadata.iter().map(|(p, m)| (p.to_string(), m.clone())).collect())
        .and_then(|m| m.format(&changed)).map_err(|e| format!("{e:?}"))?;
    let guid = guid_particion(image, 1).ok_or("sin GUID de la ESP")?;
    fixture.extend(guest_fixture::marker(&guid, TxnId::from_manifest(&changed)).into_bytes());
    let at = |name: &str| format!("/var/firma/{name}");
    put(image, &[
        (at("buena"), good, 0o755), (at("alterada"), altered, 0o755), (at("retirada"), old, 0o755),
        (at("de-otro"), other, 0o755), (at("sin-firma"), unsigned, 0o755),
        (format!("{UNSIGNED}/manifest.txt"), changed, 0o644),
        (format!("{UNSIGNED}/metadata.release.rec"), sidecar, 0o644),
        (format!("{UNSIGNED}/kernel-x86_64"), kernel.to_vec(), 0o644),
        (format!("{UNSIGNED}/rootfs.pack"), pack, 0o644),
        (format!("/{}", guest_fixture::ROOT_MARKER), fixture, 0o600),
    ])
}

/// On the running guest of `prepare`, before its real update.
pub(super) fn refused(key: &Path, serial: &Path) -> Result<(), String> {
    let run = |command: &str| ssh_exec(key, SSH_PORT, command, b"", Duration::from_secs(1200))
        .map(|(code, out)| (code, String::from_utf8_lossy(&out).into_owned()));
    for name in ["alterada", "retirada", "de-otro", "sin-firma"] {
        let (code, out) = run(&format!("/bin/capa SystemUpdate -- /var/firma/{name} estado"))?;
        if code == 0 || !out.contains("permiso denegado") { return Err(format!("soso-update «{name}» admitido ({code}): {out}")); }
    }
    let (code, out) = run(&format!("/bin/capa SystemUpdate -- /var/firma/buena comprobar --local {A2_RELEASE_DIR}"))?;
    if code != 0 || !out.contains("Hay una versión nueva.") { return Err(format!("soso-update firmado no admitido ({code}): {out}")); }
    println!("A2 QEMU firma: soso-update admitido sólo con firma válida, propia y vigente.");

    let (code, out) = run(&format!("/bin/capa SystemUpdate -- /bin/soso-update aplicar --forzar --local {UNSIGNED}"))?;
    let log = std::fs::read_to_string(serial).map_err(|e| e.to_string())?;
    if code == 0 || out.contains("durable y armada") || !out.contains("reinicia antes")
        || !log.contains("V12_OTA_A2_ARM_SYSCALL_REJECTED: the new kernel is not signed by a trusted key") {
        return Err(format!("un kernel sin firma no se rechazó por eso ({code}): {out}"));
    }
    println!("A2 QEMU firma: kernel sin firma rechazado antes de armar.");
    Ok(())
}

/// From here on `/bin/soso-update` is one that no kernel knows by its hash.
pub(super) fn replace_updater(root: &Path, image: &Path) -> Result<(), String> {
    put(image, &[("/bin/soso-update".into(), updater(root, 97)?, 0o755)])
}

/// `image` has an update applied and not yet tried. On a copy, its updater is
/// signed but useless: the trial must be undone, and the catalogue must be able
/// to repair the machine without any update of the system.
pub(super) fn broken_updater(root: &Path, work: &Path, image: &Path, boot_a: &Path, release: &A2LocalRelease)
    -> Result<(), String> {
    let work = work.join("roto");
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let disk = work.join(image.file_name().ok_or("imagen sin nombre")?);
    crate::copy_sparse(image, &disk);
    let cat = std::fs::read(root.join("rootfs/bin/cat")).map_err(|e| e.to_string())?;
    let mut files = vec![("/bin/soso-update".to_string(),
        crate::firma::test_signer()?.sign(&cat, "soso-update", soso_abi::CAP_SYSTEM_UPDATE, (0, 1, 98))?, 0o755)];
    files.extend(catalogue(root, &work, 98)?);
    files.extend(catalogue(root, &work, 99)?);
    put(&disk, &files)?;
    let boot = |name: &str, marks: &[&str]| -> Result<Matar, String> {
        let serial = work.join(format!("boot-{name}.log"));
        let guest = launch_a2_update_guest(&disk, boot_a, &serial, &format!("OVMF_VARS-v12-a2-roto-{name}.fd"))?;
        for mark in marks { esperar_en_fichero(&serial, mark, A2_APPLY_LIMIT)?; }
        Ok(guest)
    };
    drop(boot("prueba", &["V12_OTA_A2_TRIAL_LAUNCH_PERMITTED", "V12_TRIAL_UPDATER_UNUSABLE", "reboot: reiniciando soso"])?);
    drop(boot("decision", &["V12_OTA_A2_TRIAL_ALREADY_CONSUMED_REVERTING", "V12_OTA_A2_DECISION_PUBLISHED_REBOOT_REQUIRED"])?);
    drop(boot("vuelta", &["V12_A2_TEST_KERNEL_B", "V12_OTA_A2_ROOT_APPLIED_REBOOT_REQUIRED",
        "V12_OTA_A2_DECISION_PUBLISHED_REBOOT_REQUIRED"])?);
    a2_verify_root(&disk, release, false, TxnState::Revertido)?;
    println!("A2 QEMU firma: una versión con soso-update inservible se deshace sola.");

    let guest = boot("arreglo", &["V12_A2_TEST_KERNEL_B", "V12_CANDIDATE_SHELL_READY"])?;
    let key = root.join("target/soso_test_key");
    for (command, works, expect) in [
        ("/bin/capa SystemUpdate -- /bin/soso-update estado".to_string(), false, ""),
        ("/bin/soso-pkg actualizar soso-update --origen /var/catalogo-98".to_string(), true, "0.1.98"),
        ("/bin/capa SystemUpdate -- /bin/soso-update estado".to_string(), true, "deshecha; sigue la versión anterior"),
        (format!("/bin/capa SystemUpdate -- /bin/soso-update comprobar --local {A2_RELEASE_DIR} --catalogo /var/catalogo-99"),
            true, "para instalarla: soso-pkg actualizar soso-update"),
        (format!("/bin/capa SystemUpdate -- /bin/soso-update comprobar --local {A2_RELEASE_DIR} --catalogo /var/catalogo-99 --cliente-nuevo"),
            true, "Hay una versión nueva."),
    ] {
        let (code, out) = ssh_exec(&key, SSH_PORT, &command, b"", Duration::from_secs(900))?;
        let out = String::from_utf8_lossy(&out);
        if (code == 0) != works || !out.contains(expect) { return Err(format!("`{command}` dio {code}: {out}")); }
    }
    let again = format!("/bin/capa SystemUpdate -- /bin/soso-update comprobar --local {A2_RELEASE_DIR} --catalogo /var/catalogo-99");
    let (code, out) = ssh_exec(&key, SSH_PORT, &again, b"", Duration::from_secs(900))?;
    let out = String::from_utf8_lossy(&out);
    if code != 0 || out.contains("versión nueva de soso-update") { return Err(format!("se ofrece la versión ya instalada ({code}): {out}")); }
    drop(guest);
    let mut editor = sosofs::migration::OfflineV12::open(A2Root::open(&disk, true)?, sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e| format!("{e:?}"))?;
    let installed = editor.authorized(sosofs::permissions::Identity { uid: 0, gid: 0, groups: &[] }, 0o077)
        .ota_active_file_image("bin/soso-update", usize::MAX).map_err(|e| format!("{e:?}"))?.ok_or("falta soso-update")?;
    // Without the signature itself: ML-DSA is randomized, no two are equal.
    let signed = |file: &[u8]| soso_firma::split(file).map(|(body, claim, _)| (body.to_vec(), claim));
    let accepted = signed(&updater(root, 99)?);
    if accepted.is_none() || signed(&installed.data) != accepted { return Err("el soso-update aceptado no es el que quedó instalado".into()); }
    drop(editor);
    println!("A2 QEMU firma: soso-update arreglado por el catálogo y sustituido por el más nuevo al aceptarlo.");
    std::fs::remove_dir_all(&work).map_err(|e| e.to_string())
}
