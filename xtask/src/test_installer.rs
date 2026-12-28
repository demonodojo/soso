//! `cargo xtask test-installer`: soso-install from the live USB.
//!
//! On an empty disk first: the machine has to boot on its own in v12, run a
//! model and take an update. Then the way of the ROG: that same disk, with its
//! boot partition full of garbage and a model of its own, is installed again
//! and keeps models and WiFi networks and nothing else.
use super::*;
use sosofs::migration::{OFFLINE_LIMIT, OfflineV12, check_v12};
use sosofs::permissions::Identity;

const HOME_WIFI: &str = "ssid=casa\npsk=clave-de-casa\n";
const LIVE_WIFI: &str = "ssid=live\npsk=clave-del-live\n";
/// Copying file by file under TCG; the old clone took 1200 s at worst.
const INSTALL: Duration = Duration::from_secs(2400);
const READY: &str = "V12_CANDIDATE_SHELL_READY";
const END: &str = "convfin: no existe";

pub(crate) fn run() -> Result<(), String> {
    let root = crate::project_root();
    let dir = root.join("target/test-install");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let live = preparar_live(&root);
    let live_esp = gpt_part_lba(&live, 1).ok_or("live sin ESP")?;
    set_live_wifi(&live, live_esp, LIVE_WIFI)?;

    let (code, vars_src) = crate::ovmf_paths().ok_or("no encuentro OVMF")?;
    let vars = dir.join("OVMF_VARS-instalador.fd");
    std::fs::copy(&vars_src, &vars).map_err(|e| e.to_string())?;
    let key = root.join("target/soso_test_key");
    let disk = dir.join("nvme-instalador.img");
    crear_vacia(&disk, 24 << 30);
    let pc = Machine { code: &code, vars: vars.clone(), dir: &dir, key: &key, other: Some(rehearsal::other_disk(&dir)?) };
    let start = Instant::now();
    let step = |what: &str| println!("test-installer: [OK] {what} ({} s)", start.elapsed().as_secs());

    let out = install(&pc, &live, &disk, "nueva",
        "soso-install list\nsoso-install 3\nsoso-install 2 --yes\nsoso-install status")?;
    want(&out, &["particiones de otro sistema", "nada: el disco está vacío", "raíz v12, verificada", "INSTALL "])?;
    let booted = std::fs::read_to_string(dir.join("boot-instalador-nueva.log")).map_err(|e| e.to_string())?;
    if !booted.contains("V12_LIVE_ROOT_MOUNTED") {
        return Err("el live no arrancó de una raíz v12".into());
    }
    let first_guids = check_disk(&pc, &disk, LIVE_WIFI)?;
    if guids(&live).iter().any(|g| first_guids.contains(g)) {
        return Err("el disco repite un GUID del live".into());
    }
    step("disco vacío: instalado en v12, sin tocar el del otro sistema");
    register(&pc, &live, live_esp, &disk, "nueva")?;
    step("el shim registra el arranque y la entrada de rescate");

    let serial = alone(&pc, &disk, "sola", &format!("echo conservado > {KEEP}\ncat {KEEP}\nsoso-update estado\n\
        soso-llm run tiny --prompt hola --max 1"),
        &["conservado", "disco: SosoFS v12", "arranque: disco instalado", "soso-llm: generado"])?;
    let log = std::fs::read_to_string(&serial).map_err(|e| e.to_string())?;
    if !log.contains("modo: installed") || log.contains("V12_CONVERSION_") {
        return Err(format!("el sistema instalado no se ve como tal; ver {}", serial.display()));
    }
    step("arranca solo, sin USB, y usa los modelos copiados del live");

    native_release(&disk, "actualiza-v12", "9.8.8", &[("etc/conversion-marca.txt", b"de la primera en v12\n")])?;
    pc.session(&disk, "inst-actualizar", READY,
        "capa SystemUpdate -- soso-update aplicar --local /var/actualiza-v12", &["operación A2 durable y armada"])?;
    pc.until_restart(&disk, "inst-aplicar", &["V12_OTA_A2_ROOT_APPLIED_REBOOT_REQUIRED"])?;
    pc.session(&disk, "inst-prueba", "V12_OTA_A2_PAIR_CONFIRMED",
        &format!("cat {KEEP}\ncat /etc/conversion-marca.txt\ncapa SystemUpdate -- soso-update estado"),
        &["conservado", "de la primera en v12", "9.8.8, instalada y confirmada"])?;
    step("se actualiza sin haber convertido nada");

    // A model that the live does not have, a network that only the root knows
    // and garbage in the first directory of the boot partition.
    edit(&disk, "/var/mini.gguf", include_bytes!("mini.gguf"))?;
    pc.session(&disk, "inst-modelo", READY,
        "capa ModelStore -- soso-hf import /var/mini.gguf --name mini", &["listo en /models/mini"])?;
    edit(&disk, "/etc/wifi.conf", HOME_WIFI.as_bytes())?;
    let before = models(&disk)?;
    if !before.contains(&"mini".to_string()) { return Err(format!("sin el modelo importado: {before:?}")); }
    let kept = crate::package_live::partition_range(&disk, 3).ok_or("sin modelos")?;
    ruin_esp(&disk)?;

    let out = install(&pc, &live, &disk, "otra-vez",
        "soso-install list\nsoso-install 2 --yes\nno\nsoso-install 2\nnvme0")?;
    want(&out, &["reinstalar — pide escribir su nombre", "cancelado: no he tocado nvme0",
        "los modelos y 2 red(es) WiFi", "raíz v12, verificada"])?;
    let guids = check_disk(&pc, &disk, &format!("{LIVE_WIFI}{HOME_WIFI}"))?;
    if guids.iter().any(|g| first_guids.contains(g)) { return Err("reinstalar repitió un GUID".into()); }
    if crate::package_live::partition_range(&disk, 3) != Some(kept) || models(&disk)? != before {
        return Err("reinstalar cambió los modelos".into());
    }
    register(&pc, &live, live_esp, &disk, "otra-vez")?;
    alone(&pc, &disk, "otra-vez-sola", &format!("cat {KEEP}\nsoso-update estado\n\
        soso-llm run mini --prompt @bos --max 1"),
        &[&format!("{KEEP}: no existe"), "disco: SosoFS v12", "soso-llm: generado"])?;
    pc.other_untouched()?;
    step("v12 con el arranque dañado: reinstalada, con sus modelos y sus redes y sin nada más");
    std::fs::remove_file(&disk).map_err(|e| e.to_string())
}

fn want(out: &str, wanted: &[&str]) -> Result<(), String> {
    match wanted.iter().find(|w| !out.contains(**w)) {
        Some(w) => Err(format!("falta «{w}» en la sesión: {out}")),
        None => Ok(()),
    }
}

/// Live and disk together; the disk of the other system behind, as nvme1.
fn with_live(pc: &Machine, live: &Path, disk: &Path, name: &str) -> Result<(Matar, PathBuf), String> {
    let serial = pc.dir.join(format!("boot-instalador-{name}.log"));
    let _ = std::fs::remove_file(&serial);
    println!("test-installer: arranque «{name}»");
    let guest = Matar(lanzar(pc.code, &pc.vars, &serial,
        Discos::LiveYDestino { live, target: disk, ajeno: pc.other.as_deref() })?);
    esperar_en_fichero(&serial, "sosh —", LIMIT).map_err(|e| format!("{name}: {e}; ver {}", serial.display()))?;
    Ok((guest, serial))
}

fn install(pc: &Machine, live: &Path, disk: &Path, name: &str, script: &str) -> Result<String, String> {
    let (_guest, _) = with_live(pc, live, disk, name)?;
    let start = Instant::now();
    let out = ssh_guion_hasta(pc.key, SSH_PORT, &format!("{script}\nconvfin\n"), INSTALL, END)?;
    println!("{}\n      sesión de instalación: {} s", sangrar(&out), start.elapsed().as_secs());
    Ok(out)
}

/// The shim of the live answers in the file where the installer asked.
fn register(pc: &Machine, live: &Path, live_esp: u64, disk: &Path, name: &str) -> Result<(), String> {
    let (_guest, _) = with_live(pc, live, disk, &format!("{name}-registrar"))?;
    let raw = crate::fat32_write::read_root_file(live, live_esp, b"SOSOBOOTTXT")?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    if text.lines().any(|l| l.starts_with("DONE")) && text.lines().any(|l| l.starts_with("rescate Boot")) {
        return Ok(());
    }
    Err(format!("{name}: el shim no registró el arranque: {:?}", text.lines().take(4).collect::<Vec<_>>()))
}

/// Only the installed disk in the machine: neither USB nor boot order.
fn alone(pc: &Machine, disk: &Path, name: &str, script: &str, wanted: &[&str]) -> Result<PathBuf, String> {
    let serial = pc.dir.join(format!("boot-instalador-{name}.log"));
    let _ = std::fs::remove_file(&serial);
    println!("test-installer: arranque «{name}»");
    let mut guest = Matar(lanzar(pc.code, &pc.vars, &serial, Discos::SoloDestino { target: disk })?);
    esperar_en_fichero(&serial, READY, LIMIT).map_err(|e| format!("{name}: {e}; ver {}", serial.display()))?;
    let out = ssh_guion_hasta(pc.key, SSH_PORT, &format!("{script}\nconvfin\n"), Duration::from_secs(1200), END)?;
    want(&out, wanted)?;
    pc.switch_off(&mut guest, &serial, name, "halt", "halt: apagando soso")?;
    Ok(serial)
}

/// Table, boot files and root as the PC sees them. Returns the GUIDs.
fn check_disk(pc: &Machine, disk: &Path, networks: &str) -> Result<Vec<String>, String> {
    pc.other_untouched()?;
    sgdisk_verify(disk)?;
    let report = check_v12(Root::open(disk, None)?, OFFLINE_LIMIT).map_err(|e| format!("fsck v12: {e:?}"))?;
    println!("      raíz v12: {} ficheros y directorios, {} bloques sin dueño", report.inodes, report.unreferenced_blocks);
    for (name, result) in comprobar_esp_instalada(disk, BootLayout::Native) {
        result.map_err(|e| format!("{name}: {e}"))?;
    }
    let esp = gpt_part_lba(disk, 1).ok_or("sin ESP")?;
    let saved = crate::fat32_write::read_root_file(disk, esp, b"SOSOWIFITXT")?;
    if String::from_utf8_lossy(&saved).trim_end_matches(['\0', '\n']) != networks.trim_end() {
        return Err(format!("redes guardadas: {:?}", String::from_utf8_lossy(&saved).trim_end()));
    }
    fsck_esp(pc.dir, disk)?;
    Ok(guids(disk))
}

/// A FAT made by us, judged by a program that is not ours.
fn fsck_esp(dir: &Path, disk: &Path) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom};
    let (first, last) = crate::package_live::partition_range(disk, 1).ok_or("sin ESP")?;
    let copy = dir.join("esp-instalador.img");
    let mut from = std::fs::File::open(disk).map_err(|e| e.to_string())?;
    from.seek(SeekFrom::Start(first * 512)).map_err(|e| e.to_string())?;
    let mut to = std::fs::File::create(&copy).map_err(|e| e.to_string())?;
    std::io::copy(&mut from.take((last - first + 1) * 512), &mut to).map_err(|e| e.to_string())?;
    let out = Command::new("fsck.fat").args(["-n", "-v"]).arg(&copy).output().map_err(|e| format!("fsck.fat: {e}"))?;
    std::fs::remove_file(&copy).map_err(|e| e.to_string())?;
    if out.status.success() { Ok(()) } else { Err(format!("fsck.fat: {}", String::from_utf8_lossy(&out.stdout))) }
}

fn edit(disk: &Path, path: &str, data: &[u8]) -> Result<(), String> {
    OfflineV12::open(A2Root::open(disk, true)?, OFFLINE_LIMIT).map_err(|e| format!("{e:?}"))?
        .authorized(Identity { uid: 0, gid: 0, groups: &[] }, 0o022)
        .replace_or_create_regular(path, data, 1, 0o644)
        .map_err(|e| format!("{path}: {e:?}"))?;
    Ok(())
}

fn ruin_esp(disk: &Path) -> Result<(), String> {
    use espfat_core::Sectores;
    let mut vol = Esp::open(disk, usize::MAX)?;
    let at = vol.params().cluster_to_lba(vol.raiz()).map_err(|e| format!("{e:?}"))?;
    vol.dispositivo().escribir(at, &[0xA5; 4096]).map_err(|e| format!("{e:?}"))
}

fn set_live_wifi(live: &Path, esp: u64, networks: &str) -> Result<(), String> {
    let mut data = vec![b'\n'; 4096];
    data[..networks.len()].copy_from_slice(networks.as_bytes());
    crate::fat32_write::overwrite_in_dir(live, esp, &[], b"SOSOWIFITXT", &data).map(|_| ())
}
