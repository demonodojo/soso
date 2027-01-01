//! `cargo xtask test-install` — instalación nativa de punta a punta en QEMU.
//!
//! Reproduce lo que hace el usuario en la placa, sin tocar nada del host:
//!
//! 1. Un NVMe v11 como los que dejaban los instaladores hasta la 0.5.2,
//!    fabricado desde el PC. El instalador de ahora escribe v12 y tiene su
//!    propia suite, `cargo xtask test-installer`.
//! 2. **Comprobaciones de host** sobre la imagen del NVMe: GPT válida según
//!    `sgdisk -v`, la última partición llena el disco, los GUID ya no son los
//!    del USB y la partición 2 empieza por el magic de sosofs.
//! 3. **Arranque 2** — el mismo pendrive: el shim UEFI encuentra la petición en
//!    `SOSOBOOT.TXT` y registra `Boot####`. Se comprueba leyendo el fichero de
//!    la ESP desde el host.
//! 4. **Arranque 3** — solo el NVMe, con la misma NVRAM: el disco instalado
//!    arranca soso por su cuenta, sin pendrive y sin Linux por medio.
//!
//! La NVRAM es una copia propia de `OVMF_VARS` (`target/test-install/`), así
//! que no se pisa con la de `cargo xtask run`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use crate::test::{esperar_en_fichero, ssh_exec, ssh_guion, ssh_guion_hasta};
use soso_update_core::txn::bootrec::BootLayout;

#[path = "test_conversion.rs"]
pub(crate) mod conversion;
#[path = "test_firma.rs"]
mod firma;

const SSH_PORT: u16 = 2242;
const MAC: &str = "52:54:00:12:34:42";
/// Margen sobre el tamaño real del live al dimensionar el NVMe destino: sirve
/// para que se note que `relayout` estira la última partición sin necesitar
/// un tamaño fijo — el live crece con los modelos que se empaqueten
/// (`SOSO_LIVE_MODELS`), y una constante fija queda obsoleta en cuanto crece.
/// Sitio de sobra en el destino: el instalador reparte el rootfs a un cuarto del disco
/// y la prueba comprueba que lo hace: el rootfs del live ya son ~2,6 GiB, así que
/// hace falta un destino de más de ~10 GiB para que un cuarto sea mayor que eso.
const TARGET_MARGIN_BYTES: u64 = 12 * 1024 * 1024 * 1024;

/// Tamaño del NVMe de prueba: el live más [`TARGET_MARGIN_BYTES`], y como
/// mínimo lo justo para que un cuarto del disco supere la p2 del live (que
/// lleva holgura para `--skip-models`); si no, el instalador no estira el
/// rootfs —nunca encoge— y la prueba no puede ver que lo hace.
fn tamano_destino(live_bytes: u64, live_p2_bytes: u64) -> u64 {
    const GIB: u64 = 1024 * 1024 * 1024;
    (live_bytes + TARGET_MARGIN_BYTES).max(4 * live_p2_bytes + 4 * GIB)
}

/// Build a compact but load-equivalent ELF fixture for the terminal OTA
/// rehearsal. Debug sections are not part of any PT_LOAD segment; removing
/// them keeps the test kernel within the fixed 64 MiB ESP slot.
pub(super) fn terminal_rehearsal_kernel_elf(root: &Path, dir: &Path) -> Result<Vec<u8>, String> {
    fn load_signature(bytes: &[u8]) -> Result<(u64, Vec<(u32,u32,u64,u64,u64,u64,u64,u64)>), String> {
        if bytes.len() < 64 || &bytes[..4] != b"\x7fELF" || bytes[4] != 2 || bytes[5] != 1 {
            return Err("terminal rehearsal input is not ELF64 little-endian".into());
        }
        let u16at = |o: usize| -> Result<u16,String> {
            let b=bytes.get(o..o+2).ok_or("truncated ELF header")?;
            Ok(u16::from_le_bytes([b[0],b[1]]))
        };
        let u32at = |o: usize| -> Result<u32,String> {
            let b=bytes.get(o..o+4).ok_or("truncated ELF program header")?;
            Ok(u32::from_le_bytes([b[0],b[1],b[2],b[3]]))
        };
        let u64at = |o: usize| -> Result<u64,String> {
            let b=bytes.get(o..o+8).ok_or("truncated ELF program header")?;
            Ok(u64::from_le_bytes(b.try_into().map_err(|_|"invalid ELF integer")?))
        };
        let entry=u64at(24)?;
        let phoff=usize::try_from(u64at(32)?).map_err(|_|"ELF program header offset overflow")?;
        let entsize=usize::from(u16at(54)?);
        let count=usize::from(u16at(56)?);
        if entsize < 56 || count == 0 || count > 128 {
            return Err("invalid ELF program header table".into());
        }
        let mut loads=Vec::new();
        for i in 0..count {
            let o=phoff.checked_add(i.checked_mul(entsize).ok_or("ELF header overflow")?)
                .ok_or("ELF header overflow")?;
            let kind=u32at(o)?;
            if kind != 1 { continue; }
            let flags=u32at(o+4)?;
            let offset=u64at(o+8)?;
            let vaddr=u64at(o+16)?;
            let paddr=u64at(o+24)?;
            let filesz=u64at(o+32)?;
            let memsz=u64at(o+40)?;
            let align=u64at(o+48)?;
            if offset.checked_add(filesz).is_none_or(|end|end>bytes.len() as u64) {
                return Err("ELF PT_LOAD exceeds file bounds".into());
            }
            loads.push((kind,flags,offset,vaddr,paddr,filesz,memsz,align));
        }
        if loads.is_empty() { return Err("ELF has no PT_LOAD segments".into()); }
        Ok((entry,loads))
    }
    let source=root.join("target/kernel/x86_64-soso/debug/kernel");
    let original=std::fs::read(&source).map_err(|e|format!("read rehearsal ELF: {e}"))?;
    let signature=load_signature(&original)?;
    let compact=dir.join(format!("terminal-rehearsal-{}.elf",std::process::id()));
    let output=std::process::Command::new("objcopy")
        .arg("--strip-debug").arg(&source).arg(&compact)
        .output().map_err(|e|format!("run objcopy --strip-debug: {e}"))?;
    if !output.status.success() {
        let _=std::fs::remove_file(&compact);
        return Err(format!("objcopy --strip-debug failed: {}",String::from_utf8_lossy(&output.stderr)));
    }
    let bytes=std::fs::read(&compact).map_err(|e|format!("read compact rehearsal ELF: {e}"))?;
    let _=std::fs::remove_file(&compact);
    if load_signature(&bytes)? != signature {
        return Err("stripping debug data changed ELF entry point or PT_LOAD segments".into());
    }
    if bytes.len()>soso_update_core::UPD_KERNEL_SLOT_SIZE {
        return Err(format!("stripped terminal rehearsal ELF is still too large: {} > {}",bytes.len(),soso_update_core::UPD_KERNEL_SLOT_SIZE));
    }
    Ok(bytes)
}

/// Live recién empaquetado, con un modelo pequeño.
fn preparar_live(root: &Path) -> PathBuf {
    // El live tiene que existir y llevar SOSOBOOT.TXT: siempre se reempaqueta.
    // Imagen mínima (256M modelos): tiny + whisper caben; qwen3.8-27b no.
    let _tiny = crate::live_models::ensure_tiny(root);
    unsafe {
        std::env::set_var("SOSO_QEMU_LIVE", "1");
        std::env::set_var("SOSO_QEMU_LIVE_USB", "1");
        if std::env::var_os("SOSO_MODELS_DIR").is_none() {
            std::env::set_var("SOSO_MODELS_DIR", root.join("target/tiny-model"));
        }
        if std::env::var_os("SOSO_MODELS_SIZE").is_none() {
            std::env::set_var("SOSO_MODELS_SIZE", "256M");
        }
    }
    crate::package_live::run();
    crate::package_live::live_image_path()
}

pub fn run(test_v12: bool) {
    let root = crate::project_root();
    let dir = root.join("target/test-install");
    std::fs::create_dir_all(&dir).expect("target/test-install");

    // The over-RAM fixture must be intentional: do not spend a complete
    // installation cycle only to discover that the default tiny model
    // cannot supply sufficiently large streaming windows.
    if test_v12 && std::env::var_os("SOSO_V12_TEST_MODEL_STREAM_MIB").is_some() {
        let custom = std::env::var_os("SOSO_MODELS_DIR").map(PathBuf::from)
            .expect("model stream requires SOSO_MODELS_DIR pointing to a materialized .som model");
        let suitable = std::fs::read_dir(custom.join("shards"))
            .expect("model stream requires a shards directory")
            .filter_map(Result::ok)
            .any(|e| e.metadata().is_ok_and(|m| m.is_file() && m.len() >= 16 * 1024 * 1024));
        assert!(suitable, "model stream requires a shard of at least 16 MiB");
        if std::env::var_os("SOSO_MODELS_SIZE").is_none() {
            let size = crate::live_models::suggest_models_image_size_one(&custom);
            unsafe { std::env::set_var("SOSO_MODELS_SIZE", size); }
        }
    }

    let live = preparar_live(&root);
    // El live lleva una raíz v12; el disco de partida es de los antiguos.
    let live_v11 = crate::package_live::classic_live_copy(&dir);
    let live_p1 = gpt_part_lba(&live, 1).expect("ESP del live");

    let Some((ovmf_code, ovmf_vars_src)) = crate::ovmf_paths() else {
        eprintln!(
            "test-install: no encuentro OVMF (instala ovmf o define \
             SOSO_OVMF_CODE/SOSO_OVMF_VARS); este test necesita UEFI"
        );
        std::process::exit(1);
    };
    let vars = dir.join("OVMF_VARS.fd");
    std::fs::copy(&ovmf_vars_src, &vars).expect("copiar OVMF_VARS");

    let target = dir.join("nvme-target.img");
    let target_bytes = tamano_destino(
        std::fs::metadata(&live).expect("tamaño del live").len(),
        crate::package_live::partition_range(&live, 2)
            .map(|(a, b)| (b - a + 1) * 512)
            .unwrap_or(0),
    );
    crear_vacia(&target, target_bytes);
    // Segundo NVMe haciéndose pasar por el disco de Linux: el instalador tiene
    // que negarse a tocarlo, que es justo lo que no puede fallar nunca.
    let ajeno = dir.join("nvme-linux.img");
    crear_disco_ajeno(&ajeno, 2 * 1024 * 1024 * 1024);

    let key = root.join("target/soso_test_key");
    let mut fallos = 0u32;

    // --- 1. un disco como los de los instaladores hasta la 0.5.2 -----------
    let guids_antes = guids(&live);
    let hecho = clonar_como_antes(&live_v11, &target, target_bytes)
        .and_then(|()| pedir_al_shim(&live, live_p1, "INSTALL", &target));
    match hecho {
        Ok(()) => marca("instalación v11 fabricada desde el PC", true),
        Err(e) => {
            marca(&format!("instalación v11 fabricada desde el PC — {e}"), false);
            fallos += 1;
        }
    }

    // --- 2. la GPT del destino --------------------------------------------
    for (nombre, r) in comprobar_gpt(&target, &live, &guids_antes) {
        let ok = r.is_ok();
        marca(
            &match r {
                Ok(()) => nombre.clone(),
                Err(e) => format!("{nombre} — {e}"),
            },
            ok,
        );
        if !ok {
            fallos += 1;
        }
    }

    // --- 3. el shim registra la entrada ------------------------------------
    let serial2 = dir.join("boot2.log");
    match fase_registrar(&ovmf_code, &vars, &live, &target, &ajeno, &serial2, live_p1) {
        Ok(linea) => {
            marca(&format!("arranque 2: NVRAM — {linea}"), true);
        }
        Err(e) => {
            marca(&format!("arranque 2: NVRAM — {e}"), false);
            eprintln!("      ver log serie: {}", serial2.display());
            fallos += 1;
        }
    }

    // --- 3b. la ESP del destino quedó finalizada ---------------------------
    for (nombre, r) in comprobar_esp_instalada(&target, BootLayout::Legacy) {
        let ok = r.is_ok();
        marca(
            &match r {
                Ok(()) => nombre.clone(),
                Err(e) => format!("{nombre} — {e}"),
            },
            ok,
        );
        if !ok {
            fallos += 1;
        }
    }

    // --- 4. arrancar solo del disco instalado ------------------------------
    let serial3 = dir.join("boot3.log");
    match fase_arranque_solo(&ovmf_code, &vars, &target, &serial3, &key) {
        Ok(()) => marca("arranque 3: soso arranca del NVMe sin USB", true),
        Err(e) => {
            marca(&format!("arranque 3: soso arranca del NVMe sin USB — {e}"), false);
            eprintln!("      ver log serie: {}", serial3.display());
            fallos += 1;
        }
    }

    // --- 5. U6: poner al día una instalación antigua -----------------------
    let serial4 = dir.join("boot-transicion.log");
    match fase_transicion(&ovmf_code, &vars, &live, &target, &dir, &serial4, live_p1) {
        Ok(l) => marca(&format!("arranque 4: transición — {l}"), true),
        Err(e) => {
            marca(&format!("arranque 4: transición — {e}"), false);
            eprintln!("      ver log serie: {}", serial4.display());
            fallos += 1;
        }
    }

    // --- 6. la propia máquina pasa su disco a v12 --------------------------
    // `test-install` rehearses it with the desktop; the container suite converts
    // offline below and needs neither the Sal desktop nor those ten boots.
    if fallos == 0 && std::env::var_os("SOSO_V12_TEST_CONTAINERS").is_none() {
        match conversion::run(&ovmf_code, &vars, &dir, &target, &key, None, None) {
            Ok(()) => marca("conversión a v12 pedida desde soso, con vuelta a v11", true),
            Err(e) => {
                marca(&format!("conversión a v12 pedida desde soso — {e}"), false);
                fallos += 1;
            }
        }
    }

    // Mixed v11/migration marker in the SECOND root superblock must
    // survive ordinary installation and --force without its name.
    let protected = dir.join("nvme-protected-migration.img");
    crear_disco_ajeno(&protected, 16 * 1024 * 1024 * 1024);
    let p2 = gpt_part_lba(&protected, 2).expect("p2 protegida");
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new().write(true).open(&protected).unwrap();
        f.seek(SeekFrom::Start(p2 * 512)).unwrap();
        f.write_all(b"SOSOFS11").unwrap();
        f.seek(SeekFrom::Start(p2 * 512 + 4096)).unwrap();
        f.write_all(b"SOSOFSMG").unwrap();
        f.sync_all().unwrap();
    }
    let before_gpt = leer_en(&protected, 0, 34 * 512).expect("GPT protegida");
    let before_root = leer_en(&protected, p2 * 512, 8192).expect("superbloques protegidos");
    let serial5 = dir.join("boot-protected.log");
    match fase_protegida(&ovmf_code, &vars, &live, &target, &protected, &serial5, &key) {
        Ok(()) if leer_en(&protected, 0, 34 * 512).ok().as_ref() == Some(&before_gpt)
            && leer_en(&protected, p2 * 512, 8192).ok().as_ref() == Some(&before_root) =>
            marca("migración interrumpida: ni --yes ni --force bastan para borrar el disco", true),
        result => {
            marca(&format!("protección de migración: {result:?}"), false);
            fallos += 1;
        }
    }

    if fallos == 0 {
        match comprobar_migracion_gpt(&root, &dir, &target, test_v12) {
            Ok(()) => marca("GPT instalada: migración v12, fsck y recuperación offline", true),
            Err(e) => {
                marca(&format!("GPT instalada: migración v12 — {e}"), false);
                fallos += 1;
            }
        }
    }

    if fallos > 0 {
        eprintln!("\ntest-install: {fallos} comprobación(es) fallaron");
        std::process::exit(1);
    }
    println!("\ntest-install: instalación nativa OK");
}

// ---------------------------------------------------------------- fases

/// U6: una instalación hecha con un live antiguo no tiene los huecos de la ESP
/// ni la entrada de rescate. Aquí se fabrica una así —quitándoselos a la recién
/// instalada— y se comprueba que el shim del live los repone.
fn fase_transicion(
    code: &Path,
    vars: &Path,
    live: &Path,
    target: &Path,
    dir: &Path,
    serial: &Path,
    live_p1: u64,
) -> Result<String, String> {
    let antigua = dir.join("legacy.img");
    crate::copy_sparse(target, &antigua);
    let esp = gpt_part_lba(&antigua, 1).ok_or("sin partición 1 en la copia")?;

    // Los nombres 8.3 tal como están en la raíz de la ESP.
    let huecos: [&[u8; 11]; 5] = [b"SOSOTXN BIN", b"SOSOKRN MET", b"SOSOMODETXT",
        b"SOSONXT BIN", b"SOSONXT MET"];
    for n in huecos {
        crate::fat32_write::delete_root_file(&antigua, esp, n)
            .map_err(|e| format!("no pude fabricar la ESP antigua ({}): {e}", ascii11(n)))?;
    }
    for n in huecos {
        if hueco_de(&antigua, esp, n).is_some() {
            return Err(format!("{} seguía ahí antes de empezar", ascii11(n)));
        }
    }

    // Y una instalación antigua **sí** tiene su log en la ESP: es lo que U2
    // sustituye por /var/log y U6 tiene que retirar.
    crate::fat32_write::write_root_file_fill(&antigua, esp, b"SOSOLOG ", b"TXT", 256 * 1024, b'\n')
        .map_err(|e| format!("no pude devolver SOSOLOG.TXT a la ESP antigua: {e}"))?;

    // La petición va en la ESP del **live**: la atiende su shim, que es el que
    // trae el código nuevo. En la máquina de verdad la escribe
    // `soso-update transicion --disco N`.
    pedir_al_shim(live, live_p1, "PROVISION", &antigua)?;

    let _ = std::fs::remove_file(serial);
    let qemu = lanzar(
        code,
        vars,
        serial,
        Discos::LiveYDestino {
            live,
            target: &antigua,
            ajeno: None,
        },
    )?;
    let _guard = Matar(qemu);
    esperar_en_fichero(serial, "sosh —", Duration::from_secs(240))?;
    drop(_guard);

    let respuesta = crate::fat32_write::read_root_file(live, live_p1, b"SOSOBOOTTXT")
        .map_err(|e| format!("no pude releer SOSOBOOT.TXT: {e}"))?;
    let texto = String::from_utf8_lossy(&respuesta);
    let linea = texto
        .lines()
        .find(|l| l.starts_with("DONE") || l.starts_with("ERROR"))
        .ok_or_else(|| format!("el shim no contestó: {:?}", texto.lines().take(3).collect::<Vec<_>>()))?;
    if linea.starts_with("ERROR") {
        return Err(linea.to_string());
    }

    // Y lo que importa: los huecos están otra vez, con el tamaño exacto que el
    // kernel exige. Uno «casi bien» no le sirve, así que el tamaño es la
    // comprobación, no la mera presencia.
    for h in soso_update_core::migracion::HUECOS.iter().filter(|h| !h.solo_v12) {
        let n11 = nombre_8_3(h.nombre);
        match hueco_de(&antigua, esp, &n11) {
            Some(size) if size as usize == h.tamano => {}
            Some(size) => {
                return Err(format!("{} quedó con {size} B y hacen falta {}", h.nombre, h.tamano))
            }
            None => return Err(format!("{} no se creó", h.nombre)),
        }
    }
    // Y ahora la máquina ya puesta al día arranca sola: es cuando su propio
    // kernel puede retirar el log de la ESP, que sólo se quita **después** de
    // que /var/log esté vivo.
    let serial5 = dir.join("boot-transicion-2.log");
    let _ = std::fs::remove_file(&serial5);
    {
        let qemu = lanzar(code, vars, &serial5, Discos::SoloDestino { target: &antigua })?;
        let _guard = Matar(qemu);
        esperar_en_fichero(&serial5, "sosh —", Duration::from_secs(240))?;
    }
    if hueco_de(&antigua, esp, b"SOSOLOG TXT").is_some() {
        return Err("la instalación al día sigue con SOSOLOG.TXT en la ESP".into());
    }
    // Ni el shim ni el primer arranque reservan los huecos de A2 sin raíz v12.
    for h in soso_update_core::migracion::HUECOS.iter().filter(|h| h.solo_v12) {
        if hueco_de(&antigua, esp, &nombre_8_3(h.nombre)).is_some() {
            return Err(format!("{} se creó en una instalación sin v12", h.nombre));
        }
    }

    Ok(texto
        .lines()
        .find(|l| l.starts_with("rescate Boot"))
        .unwrap_or(linea)
        .to_string())
}

fn hueco_de(img: &Path, esp_lba: u64, name11: &[u8; 11]) -> Option<u32> {
    crate::fat32_write::list_root_files(img, esp_lba)
        .ok()?
        .into_iter()
        .find(|(n, _)| n == name11)
        .map(|(_, size)| size)
}

fn ascii11(n: &[u8; 11]) -> String {
    String::from_utf8_lossy(n).trim().to_string()
}

/// `SOSOTXN.BIN` → `b"SOSOTXN BIN"`.
fn nombre_8_3(nombre: &str) -> [u8; 11] {
    let (base, ext) = nombre.split_once('.').unwrap_or((nombre, ""));
    let mut out = [b' '; 11];
    for (i, c) in base.bytes().take(8).enumerate() {
        out[i] = c;
    }
    for (i, c) in ext.bytes().take(3).enumerate() {
        out[8 + i] = c;
    }
    out
}

/// GUID único de una partición, tal como lo escribe el shim en la respuesta.
fn guid_particion(img: &Path, part: u32) -> Option<String> {
    let out = Command::new("sgdisk")
        .args(["-i", &part.to_string()])
        .arg(img)
        .output()
        .ok()?;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(rest) = line.split("Partition unique GUID:").nth(1) {
            return Some(rest.trim().to_string());
        }
    }
    None
}

/// Una instalación v11 tal como la dejaba el instalador que clonaba el live:
/// el rootfs crece a un cuarto del disco y lo de detrás se corre lo mismo. Las
/// máquinas ya instaladas son así, y de ahí parte la conversión.
fn clonar_como_antes(live: &Path, target: &Path, bytes: u64) -> Result<(), String> {
    use gptdisk::{Header, Rng};
    use std::os::unix::fs::FileExt;
    const ROOT: usize = 1;
    let e = |e: std::io::Error| e.to_string();
    let src = std::fs::File::open(live).map_err(e)?;
    let largo = src.metadata().map_err(e)?.len();
    let mut sec = [0u8; 512];
    src.read_exact_at(&mut sec, 512).map_err(e)?;
    let mut hdr = Header::parse(&sec).map_err(|e| format!("GPT del live: {e:?}"))?;
    let mut entries = vec![0u8; hdr.entries_sectors() as usize * 512];
    src.read_exact_at(&mut entries, hdr.entries_lba * 512).map_err(e)?;
    let sectores = bytes / 512;
    let crecer = gptdisk::plan_grow_root(&hdr, &entries, ROOT, sectores, largo / 512);

    let dst = std::fs::OpenOptions::new().read(true).write(true).open(target).map_err(e)?;
    let corte = if crecer.delta == 0 { largo } else { crecer.head_sectors * 512 };
    let mut buf = vec![0u8; 1 << 20];
    let mut at = 0;
    while at < largo {
        let n = (if at < corte { corte - at } else { largo - at }).min(buf.len() as u64) as usize;
        src.read_exact_at(&mut buf[..n], at).map_err(e)?;
        if buf[..n].iter().any(|&b| b != 0) {
            let a = if at < corte { at } else { at + crecer.delta * 512 };
            dst.write_all_at(&buf[..n], a).map_err(e)?;
        }
        at += n as u64;
    }

    gptdisk::apply_grow_root(&hdr, &mut entries, ROOT, crecer.delta, sectores);
    let plan = gptdisk::relayout(&mut hdr, &mut entries, sectores).map_err(|e| format!("GPT del destino: {e:?}"))?;
    gptdisk::reseed_guids(&mut hdr, &mut entries, &mut Rng::new(sectores));
    dst.read_exact_at(&mut sec, 0).map_err(e)?;
    gptdisk::protective_mbr_fix(&mut sec, sectores);
    dst.write_all_at(&sec, 0).map_err(e)?;
    for (lba, datos) in [
        (plan.backup_entries_lba, &entries[..]),
        (plan.backup_header_lba, &gptdisk::render_backup(&hdr, &entries, &plan)[..]),
        (plan.primary_entries_lba, &entries[..]),
        (plan.primary_header_lba, &gptdisk::render_primary(&hdr, &entries, &plan)[..]),
    ] {
        dst.write_all_at(datos, lba * 512).map_err(e)?;
    }
    drop(dst);

    let esp = gpt_part_lba(target, 1).ok_or("sin partición 1 en el destino")?;
    let guid = guid_particion(target, 1).ok_or("sin GUID de la ESP del destino")?;
    let registro = soso_update_core::ModeRecord::nuevo(soso_update_core::BootMode::Installed, "", &guid.to_lowercase(), 1);
    let texto = registro.format().map_err(|e| format!("SOSOMODE.TXT: {e:?}"))?;
    let mut modo = vec![b'\n'; soso_update_core::UPD_MODE_SIZE];
    let ranura = registro.ranura() * soso_update_core::SLOT_SIZE;
    modo[ranura..ranura + texto.len()].copy_from_slice(&texto);
    crate::fat32_write::overwrite_in_dir(target, esp, &[], b"SOSOMODETXT", &modo)?;
    crate::fat32_write::delete_root_file(target, esp, b"SOSOLOG TXT")?;
    crate::fat32_write::delete_root_file(target, esp, b"SOSOBOOTTXT")
}

/// Deja en la ESP del live una petición sobre la de `disco`; la atiende su shim
/// en el arranque siguiente.
fn pedir_al_shim(live: &Path, live_p1: u64, orden: &str, disco: &Path) -> Result<(), String> {
    let guid = guid_particion(disco, 1).ok_or("sin GUID de la ESP del destino")?;
    let peticion = format!("SOSOBOOT v1\n{orden} {guid}\ndisco destino\n");
    let mut datos = vec![b'\n'; 4096];
    datos[..peticion.len()].copy_from_slice(peticion.as_bytes());
    crate::fat32_write::overwrite_in_dir(live, live_p1, &[], b"SOSOBOOTTXT", &datos)
        .map(|_| ())
        .map_err(|e| format!("no pude dejar la petición en el live: {e}"))
}

fn fase_protegida(
    code: &Path, vars: &Path, live: &Path, target: &Path,
    protected: &Path, serial: &Path, key: &Path,
) -> Result<(), String> {
    let _ = std::fs::remove_file(serial);
    let qemu = lanzar(code, vars, serial, Discos::LiveYDestino {
        live, target, ajeno: Some(protected),
    })?;
    let _guard = Matar(qemu);
    esperar_en_fichero(serial, "sosh —", Duration::from_secs(240))?;
    let output = ssh_guion(key, SSH_PORT,
        "soso-install list\nsoso-install 3 --yes\nsoso-install 3 --force --yes\ny\nexit\n",
        Duration::from_secs(120))?;
    if output.matches("particiones de otro sistema").count() != 2
        || !output.contains("cancelado: no he tocado")
        || output.contains("instalación terminada") {
        return Err(format!("disco protegido no rechazado: {output:?}"));
    }
    Ok(())
}

fn fase_registrar(
    code: &Path,
    vars: &Path,
    live: &Path,
    target: &Path,
    ajeno: &Path,
    serial: &Path,
    live_p1: u64,
) -> Result<String, String> {
    let _ = std::fs::remove_file(serial);
    let qemu = lanzar(
        code,
        vars,
        serial,
        Discos::LiveYDestino {
            live,
            target,
            ajeno: Some(ajeno),
        },
    )?;
    let _guard = Matar(qemu);
    // El shim actúa antes del kernel; basta con llegar al login.
    esperar_en_fichero(serial, "sosh —", Duration::from_secs(240))?;

    let datos = crate::fat32_write::read_root_file(live, live_p1, b"SOSOBOOTTXT")
        .map_err(|e| format!("no pude leer SOSOBOOT.TXT del live: {e}"))?;
    let texto = String::from_utf8_lossy(&datos);
    let linea = texto
        .lines()
        .find(|l| l.starts_with("DONE") || l.starts_with("ERROR"))
        .ok_or_else(|| {
            format!(
                "el shim no dejó respuesta en SOSOBOOT.TXT; contenido: {:?}",
                texto.lines().take(4).collect::<Vec<_>>()
            )
        })?;
    if linea.starts_with("ERROR") {
        return Err(linea.to_string());
    }
    // U5d: junto a la entrada normal se registra la de rescate. Es la única
    // vuelta atrás disponible cuando el sistema instalado no llega a init, así
    // que no vale con que exista el código: tiene que quedar en la NVRAM.
    let rescate = texto
        .lines()
        .find(|l| l.starts_with("rescate "))
        .ok_or_else(|| "el shim no registró la entrada de rescate".to_string())?;
    if !rescate.starts_with("rescate Boot") {
        return Err(rescate.to_string());
    }
    Ok(format!("{linea} · {rescate}"))
}

fn fase_arranque_solo(
    code: &Path,
    vars: &Path,
    target: &Path,
    serial: &Path,
    key: &Path,
) -> Result<(), String> {
    let _ = std::fs::remove_file(serial);
    let qemu = lanzar(code, vars, serial, Discos::SoloDestino { target })?;
    let _guard = Matar(qemu);
    esperar_en_fichero(serial, "sosh —", Duration::from_secs(240))?;
    let log = std::fs::read_to_string(serial).map_err(|e| e.to_string())?;
    if !log.contains("fs: sosofs") {
        return Err("arrancó pero no montó el rootfs instalado".into());
    }
    // El rootfs se instaló más grande que el del live: el montaje tiene que haberlo
    // estirado hasta llenar su partición.
    if !log.contains("fs: sosofs grow") {
        return Err("el rootfs instalado no creció hasta su partición (falta «fs: sosofs grow»)".into());
    }
    // El clon sale del PC, así que el primer arranque hace el inventario.
    if !log.contains("hw-inv: inventario en /etc/soso-hw") {
        return Err("el primer arranque no guardó el inventario de hardware".into());
    }
    // U2: el destino tiene que saber que es una instalación, no un live.
    if !log.contains("modo: installed") {
        return Err("el destino no se declara instalación (¿sin SOSOMODE.TXT?)".into());
    }
    if !log.contains("fatlog: instalación declarada") {
        return Err("el log FAT sigue activo en una instalación".into());
    }
    // Sin USB conectado (a propósito, esta fase sólo lleva el NVMe): antes del
    // fix de `boot_source()`, ningún disco quedaba marcado DISK_FLAG_BOOT y
    // `soso-update estado` no podía decir de dónde había arrancado.
    let salida = ssh_guion_hasta(
        key,
        SSH_PORT,
        // Los `grep` van antes de `estado`, que es la barrera de corte.
        "grep flujo /var/log/kernel.log\nsoso-update estado\nhalt\n",
        Duration::from_secs(120),
        "arranque: disco instalado",
    )?;
    if !salida.contains("arranque: disco instalado") {
        return Err(format!(
            "estado no reconoce el NVMe como disco de arranque: {salida:?}"
        ));
    }
    // U2: sin ESP donde escribir el log, `/var/log` es el único destino.
    if !salida.contains("flujo kernel.log") {
        return Err(format!(
            "la instalación no escribe /var/log/kernel.log: {salida:?}"
        ));
    }
    drop(_guard);
    // Y el segundo lo aprovecha.
    let otra = serial.with_file_name("boot3-otra-vez.log");
    let _ = std::fs::remove_file(&otra);
    let _guard = Matar(lanzar(code, vars, &otra, Discos::SoloDestino { target })?);
    esperar_en_fichero(&otra, "hwscan: inventario sin cambios", Duration::from_secs(240))
        .map_err(|e| format!("el segundo arranque debería omitir hwscan: {e}; ver {}", otra.display()))
}

/// U2: la ESP del destino queda finalizada — sin `SOSOLOG.TXT` y con la
/// identidad declarada. Se comprueba sobre la imagen, desde el host, con la
/// misma lógica que usa el kernel.
fn comprobar_esp_instalada(target: &Path, registro: BootLayout) -> Vec<(String, Result<(), String>)> {
    use espfat_core::{FatError, Sectores, Volumen};

    struct Img {
        f: std::fs::File,
        base: u64,
    }
    impl Sectores for Img {
        fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FatError> {
            use std::io::{Read, Seek, SeekFrom};
            self.f
                .seek(SeekFrom::Start(self.base + lba * espfat_core::SECTOR as u64))
                .map_err(|_| FatError::Io)?;
            self.f.read_exact(buf).map_err(|_| FatError::Io)
        }
        fn escribir(&mut self, _lba: u64, _buf: &[u8]) -> Result<(), FatError> {
            Err(FatError::Io)
        }
    }

    let abrir = || -> Result<Volumen<Img>, String> {
        let p1 = gpt_part_lba(target, 1).ok_or("sin partición 1 en el destino")?;
        let f = std::fs::File::open(target).map_err(|e| e.to_string())?;
        Volumen::abrir(Img { f, base: p1 * 512 }).map_err(|e| format!("{e:?}"))
    };

    let mut out = Vec::new();
    match abrir() {
        Err(e) => {
            out.push(("ESP del destino legible".into(), Err(e)));
            return out;
        }
        Ok(mut vol) => {
            out.push((
                "ESP instalada: sin SOSOLOG.TXT".into(),
                if vol.existe(b"SOSOLOG ", b"TXT") {
                    Err("el log del live sigue en la ESP del destino".into())
                } else {
                    Ok(())
                },
            ));

            // U6: que el fichero esté no basta. El kernel los localiza por LBA
            // exigiendo tamaño exacto y clusters consecutivos, así que un hueco
            // «presente pero inservible» deja la instalación **sin vuelta
            // atrás** — y eso no se veía porque nadie lo comprobaba aquí.
            for h in soso_update_core::migracion::HUECOS {
                let n11 = nombre_8_3(h.nombre);
                let (nombre, ext): ([u8; 8], [u8; 3]) = (
                    n11[..8].try_into().unwrap(),
                    n11[8..].try_into().unwrap(),
                );
                let tamano = if h.nombre == "SOSOTXN.BIN" { registro.size() } else { h.tamano };
                let r = match vol.localizar(&nombre, &ext, tamano) {
                    Ok(_) => Ok(()),
                    Err(e) => Err(format!(
                        "{} no es utilizable tras instalar ({e:?}) — hace falta para {}",
                        h.nombre, h.para
                    )),
                };
                out.push((format!("ESP instalada: {} utilizable", h.nombre), r));
            }
            let modo = vol
                .localizar(b"SOSOMODE", b"TXT", soso_update_core::UPD_MODE_SIZE)
                .map_err(|e| format!("{e:?}"))
                .and_then(|slot| {
                    let mut buf = vec![0u8; soso_update_core::UPD_MODE_SIZE];
                    for (i, trozo) in buf.chunks_mut(espfat_core::SECTOR).enumerate() {
                        vol.dispositivo()
                            .leer(slot.data_lba + i as u64, trozo)
                            .map_err(|e| format!("{e:?}"))?;
                    }
                    match soso_update_core::resolver_identidad(Some(&buf), "") {
                        soso_update_core::Identidad::Explicita(r)
                        | soso_update_core::Identidad::Ajena(r)
                            if r.modo == soso_update_core::BootMode::Installed =>
                        {
                            Ok(())
                        }
                        otra => Err(format!("identidad inesperada: {otra:?}")),
                    }
                });
            out.push(("ESP instalada: modo installed declarado".into(), modo));
        }
    }
    out
}

// ---------------------------------------------------------------- QEMU

enum Discos<'a> {
    LiveYDestino {
        live: &'a Path,
        target: &'a Path,
        ajeno: Option<&'a Path>,
    },
    SoloDestino {
        target: &'a Path,
    },
    /// Lo mismo, con una tarjeta de sonido que graba silencio.
    /// `ajeno`: otro sistema en el primer NVMe, como en la ROG.
    DestinoConAudio {
        target: &'a Path,
        ajeno: Option<&'a Path>,
    },
}

/// QEMU idéntico en las tres fases salvo por los discos: el orden de los
/// `-device` se mantiene para que el device path que se grabó en la NVRAM
/// siga apuntando al mismo sitio en el arranque siguiente.
fn lanzar(code: &Path, vars: &Path, serial: &Path, discos: Discos) -> Result<Child, String> {
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", "q35", "-cpu", "max"])
        .args(["-m", &crate::qemu_mem()])
        .args(["-smp", &crate::qemu_smp()]);
    qemu.args([
        "-drive",
        &format!("if=pflash,format=raw,readonly=on,file={}", code.display()),
    ]);
    qemu.args([
        "-drive",
        &format!("if=pflash,format=raw,file={}", vars.display()),
    ]);
    qemu.args(["-device", "qemu-xhci,id=xhci"]);

    let audio = matches!(discos, Discos::DestinoConAudio { .. });
    match discos {
        Discos::LiveYDestino {
            live,
            target,
            ajeno,
        } => {
            qemu.args([
                "-drive",
                &format!("file={},format=raw,if=none,id=live0", live.display()),
            ]);
            // El USB, primero. Sin esto, en cuanto el destino tiene su entrada
            // en la NVRAM el firmware arranca de él y el live —que es quien
            // trae el código nuevo— no llega a ejecutarse nunca. Con las dos
            // imágenes clonadas, además, sus GUID coinciden y el despiste es
            // difícil de ver.
            qemu.args([
                "-device",
                "usb-storage,bus=xhci.0,port=1,drive=live0,bootindex=0",
            ]);
            qemu.args([
                "-drive",
                &format!("file={},format=raw,if=none,id=nvme0", target.display()),
            ]);
            qemu.args(["-device", "nvme,serial=soso-target,drive=nvme0,bootindex=1"]);
            if let Some(ajeno) = ajeno {
                qemu.args([
                    "-drive",
                    &format!("file={},format=raw,if=none,id=nvme1", ajeno.display()),
                ]);
                qemu.args(["-device", "nvme,serial=fake-linux,drive=nvme1"]);
            }
        }
        Discos::SoloDestino { target } | Discos::DestinoConAudio { target, .. } => {
            let mut nvme = String::from("nvme,serial=soso-target,drive=nvme0");
            if let Discos::DestinoConAudio { ajeno: Some(ajeno), .. } = discos {
                qemu.args(["-drive", &format!("file={},format=raw,if=none,id=ajeno", ajeno.display())])
                    .args(["-device", "nvme,serial=otro-sistema,drive=ajeno"]);
                nvme.push_str(",bootindex=0");
            }
            qemu.args([
                "-drive",
                &format!("file={},format=raw,if=none,id=nvme0", target.display()),
            ]);
            qemu.args(["-device", &nvme]);
            if audio {
                qemu.args(["-audiodev", "none,id=snd0", "-device", "intel-hda",
                    "-device", "hda-duplex,audiodev=snd0"]);
            }
        }
    }

    crate::apply_qemu_nic_with_ports(
        &mut qemu,
        SSH_PORT,
        SSH_PORT + 1,
        Some(&MAC.to_string()),
        None,
    );
    // `SOSO_QEMU_MONITOR=<socket>`: monitor de QEMU para `info registers` si algo se cuelga.
    if let Ok(sock) = std::env::var("SOSO_QEMU_MONITOR") {
        qemu.args(["-monitor", &format!("unix:{sock},server,nowait")]);
    }
    qemu.args(["-serial", &format!("file:{}", serial.display())])
        .args(["-display", "none"])
        .arg("-no-reboot")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("no se pudo lanzar QEMU: {e}"))
}

/// QEMU que muere al salir del ámbito, pase lo que pase: un huérfano se queda
/// con el puerto SSH y con el lock de escritura de las imágenes.
struct Matar(Child);

impl Drop for Matar {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// ------------------------------------------------------- comprobaciones

fn comprobar_gpt(target: &Path, live: &Path, guids_usb: &[String]) -> Vec<(String, Result<(), String>)> {
    let mut out = Vec::new();

    out.push((
        "GPT del destino consistente (sgdisk -v)".to_string(),
        sgdisk_verify(target),
    ));

    let tabla = match sgdisk_print(target) {
        Ok(t) => t,
        Err(e) => {
            out.push(("leer la tabla del destino".to_string(), Err(e)));
            return out;
        }
    };

    let total = std::fs::metadata(target)
        .map(|m| m.len() / 512)
        .unwrap_or(0);
    out.push((
        "la última partición llena el disco".to_string(),
        ultima_llega_al_final(&tabla, total),
    ));

    let nuevos = guids(target);
    let repetido = nuevos.iter().find(|g| guids_usb.contains(g));
    out.push((
        "GUID distintos a los del USB".to_string(),
        match repetido {
            Some(g) => Err(format!("el destino repite el GUID {g}")),
            None => Ok(()),
        },
    ));

    out.push(("magic sosofs en la partición 2".to_string(), sosofs_en_p2(target)));
    out.push((
        "el rootfs crece con el disco y el resto sigue contiguo".to_string(),
        rootfs_crecido(&tabla, &sgdisk_print(live).unwrap_or_default(), total),
    ));
    out
}

fn particiones(tabla: &str) -> Vec<(u32, u64, u64)> {
    let mut parts = Vec::new();
    for line in tabla.lines() {
        let c: Vec<&str> = line.split_whitespace().collect();
        if c.len() < 3 {
            continue;
        }
        if let (Ok(n), Ok(a), Ok(b)) = (c[0].parse::<u32>(), c[1].parse::<u64>(), c[2].parse::<u64>()) {
            parts.push((n, a, b));
        }
    }
    parts
}

/// En un destino mayor, el rootfs tiene que ser más grande que el del live, y las
/// particiones de detrás (SOSOINSTALL y modelos) tienen que seguir pegadas a él, sin
/// huecos ni solapes.
fn rootfs_crecido(tabla: &str, tabla_live: &str, total_sectores: u64) -> Result<(), String> {
    let parts = particiones(tabla);
    let p = |n: u32| parts.iter().find(|x| x.0 == n).copied();
    let (Some(p2), Some(p3), Some(p4)) = (p(2), p(3), p(4)) else {
        return Err("faltan particiones 2, 3 o 4".into());
    };
    let live_p2 = particiones(tabla_live)
        .into_iter()
        .find(|x| x.0 == 2)
        .ok_or("el live no tiene partición 2")?;
    let antes = (live_p2.2 - live_p2.1 + 1) / 2048;
    let mib = (p2.2 - p2.1 + 1) / 2048;
    if mib <= antes {
        return Err(format!(
            "el rootfs sigue en {mib} MiB, como el del live (disco de {} MiB)",
            total_sectores / 2048
        ));
    }
    if p4.1 != p2.2 + 1 {
        return Err(format!("SOSOINSTALL empieza en {} y el rootfs acaba en {}", p4.1, p2.2));
    }
    if p3.1 != p4.2 + 1 {
        return Err(format!("modelos empiezan en {} y SOSOINSTALL acaba en {}", p3.1, p4.2));
    }
    Ok(())
}

fn sgdisk_verify(img: &Path) -> Result<(), String> {
    let out = Command::new("sgdisk")
        .arg("-v")
        .arg(img)
        .output()
        .map_err(|e| format!("sgdisk: {e}"))?;
    let texto = String::from_utf8_lossy(&out.stdout).into_owned();
    if texto.contains("No problems found") {
        Ok(())
    } else {
        Err(texto.trim().replace('\n', " | "))
    }
}

fn sgdisk_print(img: &Path) -> Result<String, String> {
    let out = Command::new("sgdisk")
        .arg("-p")
        .arg(img)
        .output()
        .map_err(|e| format!("sgdisk: {e}"))?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `sgdisk -p` lista `número inicio fin …`. p4 (SOSOINSTALL) va **antes**
/// que p3 en el disco; hay que tomar el fin más alto, no la última línea.
fn ultima_llega_al_final(tabla: &str, total_sectores: u64) -> Result<(), String> {
    let mut ultimo = None;
    for line in tabla.lines() {
        let campos: Vec<&str> = line.split_whitespace().collect();
        if campos.len() < 3 || campos[0].parse::<u32>().is_err() {
            continue;
        }
        if let Ok(fin) = campos[2].parse::<u64>() {
            ultimo = Some(ultimo.map_or(fin, |u: u64| u.max(fin)));
        }
    }
    let fin = ultimo.ok_or("sgdisk -p no listó ninguna partición")?;
    let esperado = total_sectores - 34;
    if fin == esperado {
        Ok(())
    } else {
        Err(format!("la última partición acaba en {fin}, esperaba {esperado}"))
    }
}

fn sosofs_en_p2(img: &Path) -> Result<(), String> {
    let lba = gpt_part_lba(img, 2).ok_or("sin partición 2")?;
    let datos = leer_en(img, lba * 512, 8)?;
    if &datos == b"SOSOFS11" {
        Ok(())
    } else {
        Err(format!("magic inesperado: {:?}", String::from_utf8_lossy(&datos)))
    }
}

/// GUID únicos de las particiones más el del disco, tal como los ve sgdisk.
fn guids(img: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(o) = Command::new("sgdisk").arg("-p").arg(img).output() {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            if let Some(rest) = line.split("GUID:").nth(1) {
                out.push(rest.trim().to_string());
            }
        }
    }
    for part in 1..=4 {
        if let Ok(o) = Command::new("sgdisk")
            .args(["-i", &part.to_string()])
            .arg(img)
            .output()
        {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                if let Some(rest) = line.split("Partition unique GUID:").nth(1) {
                    out.push(rest.trim().to_string());
                }
            }
        }
    }
    out
}

fn gpt_part_lba(img: &Path, part: u32) -> Option<u64> {
    let out = Command::new("sgdisk")
        .args(["-i", &part.to_string()])
        .arg(img)
        .output()
        .ok()?;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(rest) = line.split("First sector:").nth(1) {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

fn leer_en(img: &Path, off: u64, len: usize) -> Result<Vec<u8>, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(img).map_err(|e| e.to_string())?;
    f.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; len];
    f.read_exact(&mut buf).map_err(|e| e.to_string())?;
    Ok(buf)
}

/// Disco que imita al de Linux: ESP + raíz + swap. Solo hace falta la tabla;
/// el instalador decide por los GUID de tipo, no por el contenido.
fn crear_disco_ajeno(path: &Path, bytes: u64) {
    crear_vacia(path, bytes);
    let st = Command::new("sgdisk")
        .args([
            "-n", "1:2048:+512M", "-t", "1:ef00",
            "-n", "2:0:+1G", "-t", "2:8300",
            "-n", "3:0:0", "-t", "3:8200",
        ])
        .arg(path)
        .output()
        .expect("sgdisk para el disco ajeno");
    if !st.status.success() {
        panic!(
            "sgdisk falló creando el disco ajeno: {}",
            String::from_utf8_lossy(&st.stderr)
        );
    }
}

fn crear_vacia(path: &Path, bytes: u64) {
    let f = std::fs::File::create(path).expect("crear imagen destino");
    f.set_len(bytes).expect("dimensionar imagen destino");
}

fn marca(nombre: &str, ok: bool) {
    println!("  {} {nombre}", if ok { "✔" } else { "✘" });
}

fn sangrar(texto: &str) -> String {
    texto
        .lines()
        .map(|l| format!("      {}", l.trim_end()))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::ultima_llega_al_final;

    #[test]
    fn ultima_llega_al_final_usa_fin_mas_alto_no_ultima_linea() {
        let tabla = "\
Number  Start (sector)    End (sector)  Size       Code  Name\n\
   1              34          194593   95.0 MiB    EF00  boot\n\
   2          194594          981025   384.0 MiB   8300\n\
   3         1112098         2688990   770.0 MiB   8300\n\
   4          981026         1112097   64.0 MiB    0700  SOSOINSTALL\n";
        assert!(ultima_llega_al_final(tabla, 2688990 + 34).is_ok());
        assert!(ultima_llega_al_final(tabla, 2688990 + 100).is_err());
    }
}


/// `socker` over SSH on the installed v12 root. Each line is its own session,
/// so what one starts another has to find, read and stop.
fn comprobar_contenedores_v12(key: &Path) -> Result<(), String> {
    let orden = |linea: &str| -> Result<(i32, String), String> {
        let (code, out) = crate::test::ssh_exec(key, SSH_PORT, linea, b"", Duration::from_secs(180))?;
        Ok((code, String::from_utf8_lossy(&out).into_owned()))
    };
    let paso = |linea: &str, contiene: &str| -> Result<(), String> {
        let (code, out) = orden(linea)?;
        if code != 0 || !out.contains(contiene) {
            return Err(format!("contenedores v12: «{linea}»: status {code}, output {out:?}"));
        }
        println!("contenedores v12: {linea}");
        Ok(())
    };
    let espera = |linea: &str, cumple: &dyn Fn(&str) -> bool| -> Result<(), String> {
        let fin = std::time::Instant::now() + Duration::from_secs(180);
        loop {
            let (code, out) = orden(linea)?;
            if code == 0 && cumple(&out) { return Ok(()); }
            if std::time::Instant::now() >= fin {
                return Err(format!("contenedores v12: «{linea}» no llegó: status {code}, output {out:?}"));
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    };
    paso("socker volumen crear datos", "datos")?;
    // Default network: its own subnet, with the installed network stack.
    paso("socker run --name uno -v datos:/datos soso-minimal /bin/socker-prueba v12-socker-dentro",
        "V12_SOCKER_DENTRO")?;
    paso("cat /var/volumenes/datos/datos/hecho", "guardado")?;
    paso("mkdir /contexto; echo hola > /contexto/hola; echo FROM minima > /contexto/Sockerfile; \
        echo COPY hola /hola >> /contexto/Sockerfile; socker build -t imagen /contexto", "imagen")?;
    paso("socker run -d --name dos imagen /bin/socker-prueba v12-socker-servicio", "")?;
    espera("socker logs dos", &|s| s.contains("V12_SOCKER_SERVICIO hola"))?;
    paso("socker exec dos /bin/cat /hola", "otra")?;
    paso("socker run --name tres imagen /bin/cat /hola", "hola")?;
    // Two containers write to the same volume while both are alive.
    paso("socker volumen crear comun", "comun")?;
    paso("socker run -d --name cinco -v comun:/datos imagen /bin/socker-prueba v12-socker-servicio", "")?;
    paso("socker run --name seis -v comun:/datos imagen /bin/socker-prueba v12-socker-dentro",
        "V12_SOCKER_DENTRO")?;
    paso("socker exec cinco /bin/cat /datos/hecho", "guardado")?;
    // The disk quota is the container's own; its volume stays writable.
    paso("rm /var/volumenes/comun/datos/hecho", "")?;
    paso("socker run --name siete --disco 1 -v comun:/datos imagen /bin/socker-prueba v12-socker-dentro",
        "V12_SOCKER_DENTRO")?;
    for name in ["cinco", "seis", "siete"] { paso(&format!("socker rm -f {name}"), name)?; }
    paso("socker volumen rm comun", "comun")?;
    // Compose configs and secrets: single host files, read-only and pinned.
    paso("mkdir /var/socker-projects; mkdir /var/socker-projects/exports; \
        cd /var/socker-projects/exports; echo safe > token; echo safe > settings; \
        echo 'name: exports' > compose.yaml; echo 'services:' >> compose.yaml; \
        echo '  app:' >> compose.yaml; echo '    image: imagen' >> compose.yaml; \
        echo '    command: [/bin/socker-prueba, espera, \"${SEG:-600}\"]' >> compose.yaml; \
        echo '    secrets: [token]' >> compose.yaml; echo '    configs: [settings]' >> compose.yaml; \
        echo 'secrets:' >> compose.yaml; echo '  token:' >> compose.yaml; \
        echo '    file: ./token' >> compose.yaml; echo 'configs:' >> compose.yaml; \
        echo '  settings:' >> compose.yaml; echo '    file: ./settings' >> compose.yaml; \
        cat compose.yaml", "file: ./settings")?;
    let compose = "socker compose -f /var/socker-projects/exports/compose.yaml";
    paso(&format!("{compose} up -d"), "")?;
    paso(&format!("{compose} exec app /bin/socker-prueba v12-exports"), "V12_EXPORTS_OK")?;
    let (code, out) = orden("rm /var/socker-projects/exports/token")?;
    if code == 0 { return Err(format!("contenedores v12: secreto montado borrado: {out:?}")); }
    paso("cat /var/socker-projects/exports/token", "safe")?;
    // An in-place change on the host is visible at once inside.
    paso("echo nuevo > /var/socker-projects/exports/token", "")?;
    paso(&format!("{compose} exec app /bin/cat /run/secrets/token"), "nuevo")?;
    // up replaces a container whose configuration changed, and only then.
    paso("echo SEG=601 > /var/socker-projects/exports/.env", "")?;
    paso(&format!("{compose} up -d"), "app: se recrea")?;
    paso(&format!("{compose} up -d"), "app: ya en marcha")?;
    // A rebuilt tag is a new version; containers keep the one they started with.
    paso("echo hola2 > /contexto/hola; socker build -t imagen /contexto", "construida")?;
    paso("socker exec dos /bin/cat /hola", "otra")?;
    paso(&format!("{compose} up -d"), "app: se recrea")?;
    paso(&format!("{compose} exec app /bin/cat /hola"), "hola2")?;
    paso(&format!("{compose} exec app /bin/cat /run/secrets/token"), "nuevo")?;
    paso(&format!("{compose} down"), "")?;
    paso("rm /var/socker-projects/exports/token", "")?;
    paso("socker stop dos", "dos")?;
    espera("socker ps -q", &|s| !s.lines().any(|l| l.trim() == "dos"))?;
    for name in ["uno", "dos", "tres"] { paso(&format!("socker rm -f {name}"), name)?; }
    paso("socker volumen rm datos", "datos")?;
    Ok(())
}

/// Exercise the public migration CLI on a disposable copy of the actual
/// installer output, never the running guest or the original installation.
/// Optional V3 acceptance test. Use an independently cloned, migrated
/// installed disk; never boot the copy reserved for v11 recovery.
fn comprobar_arranque_v12(root: &Path, dir: &Path, migrated: &Path) -> Result<(),String> {
    use block_dev::{Block,BlockDevice,BlockError,BLOCK_SIZE};
    use std::io::{Read,Seek,SeekFrom,Write};
    struct CandidateRoot {
        file: std::fs::File,
        offset: u64,
        blocks: u64,
        writable: bool,
    }
    impl CandidateRoot {
        fn position(&self, b: u64) -> Result<u64, BlockError> {
            if b >= self.blocks { return Err(BlockError::OutOfRange); }
            b.checked_mul(BLOCK_SIZE as u64).and_then(|off| self.offset.checked_add(off))
                .ok_or(BlockError::OutOfRange)
        }
    }
    impl BlockDevice for CandidateRoot {
        fn block_count(&self) -> u64 { self.blocks }
        fn read_block(&mut self, b:u64, out:&mut Block) -> Result<(),BlockError> {
            let at = self.position(b)?;
            self.file.seek(SeekFrom::Start(at)).and_then(|_| self.file.read_exact(out))
                .map_err(|_| BlockError::Io)
        }
        fn write_block(&mut self, b:u64, data:&Block) -> Result<(),BlockError> {
            if !self.writable { return Err(BlockError::Io); }
            let at = self.position(b)?;
            self.file.seek(SeekFrom::Start(at)).and_then(|_| self.file.write_all(data))
                .map_err(|_| BlockError::Io)
        }
        fn flush(&mut self) -> Result<(),BlockError> {
            if !self.writable { return Err(BlockError::Io); }
            self.file.sync_all().map_err(|_| BlockError::Io)
        }
    }
    let candidate=dir.join("nvme-v12-candidate.img");
    crate::copy_sparse(migrated,&candidate);
    let (first,last)=crate::package_live::partition_range(&candidate,2)
        .ok_or("missing candidate root")?;
    let offset=first.checked_mul(512).ok_or("root offset overflow")?;
    let length=last.checked_sub(first).and_then(|n|n.checked_add(1))
        .and_then(|n|n.checked_mul(512)).ok_or("root length overflow")?;
    if offset%BLOCK_SIZE as u64!=0 || length%BLOCK_SIZE as u64!=0 {
        return Err("candidate root is not aligned".into());
    }
    let disk_len = std::fs::metadata(&candidate).map_err(|e| e.to_string())?.len();
    if length == 0 || offset.checked_add(length).is_none_or(|end| end > disk_len) {
        return Err("candidate root extent is outside the disk".into());
    }
    // Install a trusted Linux ABI regression only into the disposable
    // candidate root. Keep the migration source and neighboring partitions
    // byte-identical; grant execute explicitly through the offline editor.
    let elf_path = dir.join("v12-linux-models");
    let status = Command::new("gcc")
        .args(["-nostdlib", "-static", "-ffreestanding", "-fno-pie", "-no-pie",
            "-fno-stack-protector", "-fno-asynchronous-unwind-tables", "-Wl,--build-id=none", "-O2"])
        .arg(root.join("scripts/linux-tests/v12-linux-models.c"))
        .arg("-o").arg(&elf_path).status().map_err(|e| e.to_string())?;
    if !status.success() { return Err("build Linux model ELF fixture failed".into()); }
    let mut elf = std::fs::read(&elf_path).map_err(|e| e.to_string())?;
    if elf.get(..7) != Some(b"\x7fELF\x02\x01\x01") || elf.get(18..20) != Some(b"\x3e\x00") {
        return Err("invalid x86-64 Linux model ELF fixture".into());
    }
    elf[7] = 3;
    {
        let file = std::fs::OpenOptions::new().read(true).write(true)
            .open(&candidate).map_err(|e| e.to_string())?;
        let mut editor = sosofs::migration::OfflineV12::open(CandidateRoot {
            file, offset, blocks: length / BLOCK_SIZE as u64, writable: true,
        }, sosofs::migration::OFFLINE_LIMIT).map_err(|e| format!("{e:?}"))?;
        let identity = sosofs::permissions::Identity { uid: 0, gid: 0, groups: &[] };
        let mut view = editor.authorized(identity, 0o022);
        view.create("/bin/v12-linux-models", &elf, 0, 0o755, false)
            .map_err(|e| format!("install Linux model ELF: {e:?}"))?;
        view.chmod("/bin/v12-linux-models", 0o755).map_err(|e| format!("{e:?}"))?;
        // Exercise the synthetic insertion case independently of the
        // physical placeholder shipped by some releases. Only modify the
        // disposable candidate; refuse to remove a nonempty directory,
        // symlink or unrelated file.
        if std::env::var("SOSO_V12_TEST_NO_MODELS_PLACEHOLDER").as_deref() == Ok("1") {
            match view.path_metadata("/models", false) {
                Ok((_, st, _)) if st.file_type == sosofs::layout::FT_DIR => {
                    view.remove_directory("/models")
                        .map_err(|e| format!("remove empty models fixture placeholder: {e:?}"))?;
                }
                Ok(_) => return Err("models fixture placeholder is not a directory".into()),
                Err(sosofs::permissions::AuthorizationError::Filesystem(sosofs::FsError::NotFound)) => {},
                Err(e) => return Err(format!("inspect models fixture placeholder: {e:?}")),
            }
            if !matches!(view.path_metadata("/models", false),
                Err(sosofs::permissions::AuthorizationError::Filesystem(sosofs::FsError::NotFound))) {
                return Err("models fixture placeholder still exists".into());
            }
        }
        drop(view);
        let report = editor.verify_integrity(sosofs::migration::OFFLINE_LIMIT)
            .map_err(|e| format!("candidate integrity after fixture installation: {e:?}"))?;
        if report.unreferenced_blocks != 0 {
            return Err("Linux fixture installation leaked candidate allocations".into());
        }
    }
    // Explicit disposable-guest exercise of the experimental reclaim path.
    // The usual installed-root candidate remains unchanged.
    let model_pressure = std::env::var("SOSO_V12_TEST_MODEL_PRESSURE").as_deref() == Ok("1");
    let stream_mib = match std::env::var("SOSO_V12_TEST_MODEL_STREAM_MIB") {
        Ok(raw) => {
            let mib = raw.parse::<u64>().map_err(|_| "invalid model stream MiB")?;
            let ram = crate::live_models::parse_capacity_env(&crate::qemu_mem())?;
            if !(1..=4096).contains(&mib)
                || mib * 1024 * 1024 < ram.saturating_add(64 * 1024 * 1024)
            {
                return Err("model stream must exceed guest RAM by at least 64 MiB (max 4096 MiB)".into());
            }
            Some(mib)
        }
        Err(std::env::VarError::NotPresent) => None,
        Err(e) => return Err(e.to_string()),
    };
    let model_reclaim = model_pressure || stream_mib.is_some()
        || std::env::var("SOSO_V12_TEST_MODEL_RECLAIM").as_deref() == Ok("1");
    let a1 = std::env::var("SOSO_V12_TEST_A1").as_deref()==Ok("1");
    let guest_write = std::env::var("SOSO_V12_TEST_OTA_GUEST_WRITE").as_deref() == Ok("1");
    let terminal_rehearsal = guest_write || std::env::var("SOSO_V12_TEST_OTA_TERMINAL").as_deref() == Ok("1");
    if terminal_rehearsal && std::env::var_os("SOSO_KERNEL_ELF").is_some() {
        return Err("terminal rehearsal requires the freshly built development ELF".into());
    }
    let desktop_apps = std::env::var("SOSO_V12_TEST_DESKTOP_APPS").as_deref() == Ok("1");
    let desktop = desktop_apps || std::env::var("SOSO_V12_TEST_DESKTOP").as_deref() == Ok("1");
    let containers = std::env::var("SOSO_V12_TEST_CONTAINERS").as_deref() == Ok("1");
    if a1 && (containers || terminal_rehearsal || model_reclaim || desktop || stream_mib.is_some()
        || std::env::var_os("SOSO_KERNEL_ELF").is_some()) {
        return Err("A1 requires the ordinary installed-root build without experimental guest writers, desktop or model features".into());
    }
    let mut features = vec![if model_pressure {
        "v12-test-model-pressure"
    } else if model_reclaim {
        "v12-test-model-reclaim"
    } else {
        "v12-installed-root"
    }];
    let desktop_libs = if desktop { crate::desktop_digests(root)?.1 } else { Default::default() };
    if desktop {
        if !root.join("rootfs/bin/soso-wm").is_file() {
            return Err("desktop probe requires rootfs/bin/soso-wm (cargo xtask sal-build)".into());
        }
        features.push("v12-test-desktop");
        if desktop_apps {
            if !root.join("rootfs/bin/demo-cliente").is_file() {
                return Err("desktop application probe requires rootfs/bin/demo-cliente (cargo xtask sal-build)".into());
            }
            features.push("v12-test-desktop-apps");
        }
    }
    // A1 boots exactly the kernel that ships: the live profile, no extras.
    if a1 {
        crate::desktop_digests(root)?;
        features.clear();
    }
    if containers { features.push("v12-containers"); }
    if guest_write { features.push("v12-test-ota-guest-write"); }
    else if terminal_rehearsal { features.push("v12-ota"); }
    let profile=if a1 {crate::drivers::preset_live_usb()} else {crate::drivers::profile_from_env_or_args()};
    let boot=crate::build_image_with_extra_features(&profile,false,&features);
    let launch_disk=|disk:&Path, serial:&Path, name:&str| -> Result<Matar,String> {
    let tagged=guest_write && name.starts_with("OVMF_VARS-v12-ota-guest-tagged-");
    if tagged && disk!=dir.join("nvme-v12-ota-native-layout.img").as_path() {
        return Err("guest-write controller tag requires disposable expanded image".into());
    }
    let nvme=if tagged {"nvme,serial=soso-ota-test-only,drive=nvme0,bootindex=1"}
        else {"nvme,serial=soso-v12-installed,drive=nvme0,bootindex=1"};
    let _=std::fs::remove_file(serial);
    let mut qemu=Command::new("qemu-system-x86_64");
    qemu.args(["-machine","q35","-cpu","max","-m",&crate::qemu_mem(),"-smp",&crate::qemu_smp()]);
    crate::apply_qemu_accel(&mut qemu);
    crate::apply_firmware_named(&mut qemu,&boot,name);
    qemu.args(["-drive",&format!("format=raw,if=none,id=candidateboot,file={}",boot.display())])
        .args(["-device","virtio-blk-pci,drive=candidateboot,bootindex=0"])
        .args(["-drive",&format!("format=raw,if=none,id=nvme0,file={}",disk.display())])
        .args(["-device",nvme]);
    crate::apply_qemu_nic_with_ports(&mut qemu,SSH_PORT,SSH_PORT+1,Some(MAC),None);
    qemu.args(["-serial",&format!("file:{}",serial.display()),"-display","none","-no-reboot"])
        .stdout(Stdio::null()).stderr(Stdio::null());
    Ok(Matar(qemu.spawn().map_err(|e|e.to_string())?))
    };
    let launch=|serial:&Path, name:&str| launch_disk(&candidate, serial, name);
    // The kernel that ships prepares by itself the ESP of a root that comes
    // from v11, and restarts. Only the ESP and the root may change in that
    // boot; from there on, the prepared disk is what no boot may alter.
    let prepared=dir.join("nvme-v12-a1-prepared.img");
    if a1 {
        let serial=dir.join("boot-v12-a1-prepare.log");
        let mut guest=launch(&serial,"OVMF_VARS-v12-a1-prepare.fd")?;
        let start=std::time::Instant::now();
        while guest.0.try_wait().map_err(|e|e.to_string())?.is_none() {
            if start.elapsed()>Duration::from_secs(240) {
                return Err(format!("A1 did not prepare its ESP and restart; see {}",serial.display()));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let log=String::from_utf8_lossy(&std::fs::read(&serial).map_err(|e|e.to_string())?).into_owned();
        if !log.contains("V12_ESP_READY ms=") || log.contains("V12_ROOT_TEST_INIT_STARTED") {
            return Err(format!("A1 restarted without preparing its ESP; see {}",serial.display()));
        }
        let (esp_first,esp_last)=crate::package_live::partition_range(&candidate,1).ok_or("missing A1 ESP")?;
        let decision=crate::fat32_write::read_root_file(&candidate,esp_first,b"SOSOTXN BIN")?;
        if decision.len()!=soso_update_core::txn::bootrec::BootLayout::Native.size()
            || decision.iter().any(|b|*b!=0) {
            return Err("A1 did not leave a blank native decision record".into());
        }
        let total=std::fs::metadata(&candidate).map_err(|e|e.to_string())?.len();
        let (before,after)=(std::fs::File::open(migrated).map_err(|e|e.to_string())?,
            std::fs::File::open(&candidate).map_err(|e|e.to_string())?);
        let esp_end=(esp_last+1)*512;
        if esp_end>offset { return Err("A1 fixture expects the ESP before the root".into()); }
        for (from,to) in [(0,esp_first*512),(esp_end,offset),(offset+length,total)] {
            if crate::ota_image::hash_sparse_range(&before,from,to-from)?
                !=crate::ota_image::hash_sparse_range(&after,from,to-from)? {
                return Err("A1 ESP preparation wrote outside the ESP and the root".into());
            }
        }
        crate::ota_image::tidy_fixture_esp(&candidate)?;
        crate::copy_sparse(&candidate,&prepared);
        println!("V12_A1_ESP_PREPARED_OK");
    }
    let untouched:&Path=if a1 {&prepared} else {migrated};
    let layout_mark=if a1 {"V12_OTA_NATIVE_LAYOUT_READ_ONLY"} else {"V12_OTA_ESP_READ_ONLY"};
    let serial=dir.join("boot-v12-installed.log");
    let guest=launch(&serial,"OVMF_VARS-v12-installed.fd")?;
    esperar_en_fichero(&serial,layout_mark,Duration::from_secs(240))?;
    // Without A1 the ESP keeps the classic layout: its decision must be settled,
    // and nothing in it is certified for writing.
    let admitted=if a1 {"V12_OTA_ESP_CERTIFIED"} else {"V12_OTA_V12_CLASSIC_ESP_ADMITTED"};
    esperar_en_fichero(&serial,admitted,Duration::from_secs(240))?;
    esperar_en_fichero(&serial,"V12_ROOT_CANDIDATE_WRITE backend=gpt-nvme",Duration::from_secs(240))?;
    esperar_en_fichero(&serial,"V12_ROOT_TEST_INIT_STARTED",Duration::from_secs(240))?;
    esperar_en_fichero(&serial,"V12_CANDIDATE_SHELL_READY",Duration::from_secs(240))?;
    esperar_en_fichero(&serial,"V12_MODELS_RO_MOUNTED models=",Duration::from_secs(240))?;
    if desktop {
        esperar_en_fichero(&serial,"V12_DESKTOP_TEST_STARTED",Duration::from_secs(60))?;
        esperar_en_fichero(&serial,"soso-wm: fotograma OK",Duration::from_secs(120))?;
        esperar_en_fichero(&serial,"V12_DESKTOP_TEST_FRAME_PRESENTED",Duration::from_secs(60))?;
        esperar_en_fichero(&serial,"V12_DESKTOP_TEST_EXIT code=0",Duration::from_secs(60))?;
        esperar_en_fichero(&serial,"V12_DESKTOP_TEST_FB_RELEASED",Duration::from_secs(60))?;
        if desktop_apps {
            for marker in ["soso-wm: prueba-v12 OK","V12_DESKTOP_TEST_CHILDREN pty=2 client=1",
                "V12_DESKTOP_TEST_CLEANUP_OK"] {
                esperar_en_fichero(&serial,marker,Duration::from_secs(60))?;
            }
        }
        let log=std::fs::read_to_string(&serial).map_err(|e|e.to_string())?;
        for name in desktop_libs.keys() {
            if !log.lines().any(|line|line.trim()==format!("V12_DESKTOP_TEST_DSO_VERIFIED {name}")) {
                return Err(format!("desktop dependency was not verified: {name}"));
            }
        }
    }
    // Exercise the non-PTY channel as well as the interactive SSH script.
    // The session has parent PID 0 but must keep ordinary credentials.
    let key = root.join("target/soso_test_key");
    if desktop_apps {
        let (code, out) = crate::test::ssh_exec(&key, SSH_PORT,
            "/bin/socker-prueba v12-candidate-desktop-reuse", b"", Duration::from_secs(60))?;
        if code != 0 || !String::from_utf8_lossy(&out).lines()
            .any(|line| line.trim() == "V12_CANDIDATE_DESKTOP_REUSE_OK") {
            return Err(format!("desktop resources not reusable: status {code}, output {:?}",
                String::from_utf8_lossy(&out)));
        }
    }
    let (code, out) = crate::test::ssh_exec(&key, SSH_PORT,
        "echo v12-ssh-exec; exit 3", b"", Duration::from_secs(60))?;
    if code != 3 || out != b"v12-ssh-exec\n" {
        return Err(format!("candidate SSH exec: status {code}, output {:?}", String::from_utf8_lossy(&out)));
    }
    let (code, out) = crate::test::ssh_exec(&key, SSH_PORT,
        "/bin/socker-prueba v12-candidate-credentials", b"", Duration::from_secs(60))?;
    if code != 0 || !String::from_utf8_lossy(&out).lines()
        .any(|line| line.trim()=="V12_CANDIDATE_CREDENTIALS_OK") {
        return Err(format!("candidate SSH exec credentials: status {code}, output {:?}", String::from_utf8_lossy(&out)));
    }
    // Exercise binary channel data and EOF independently of the PTY.
    // More than one SSH packet, with all byte values and control characters.
    let binary: Vec<u8> = (0..(96 * 1024 + 17))
        .map(|i| ((i * 31) ^ (i >> 8)) as u8).collect();
    let (code, out) = crate::test::ssh_exec(&key, SSH_PORT, "cat", &binary,
        Duration::from_secs(120))?;
    if code != 0 || out != binary {
        return Err(format!("candidate SSH binary roundtrip: status {code}, expected {} bytes, got {}",
            binary.len(), out.len()));
    }
    // Each expensive probe gets its own bounded non-PTY channel and exit
    // status. A marker printed before a later failure cannot pass the test.
    // Do not retry on this persistent guest: failed probes may leave state.
    let probe = |name: &str, markers: &[&str], seconds: u64| -> Result<(), String> {
        let command = format!("/bin/socker-prueba {name}");
        let (code, out) = crate::test::ssh_exec(&key, SSH_PORT, &command,
            b"", Duration::from_secs(seconds))?;
        let output = String::from_utf8_lossy(&out);
        if code != 0 || !markers.iter().all(|marker|
            output.lines().any(|line| line.trim() == *marker)) {
            return Err(format!("candidate probe {name}: status {code}, output {output}"));
        }
        Ok(())
    };
    if containers {
        comprobar_contenedores_v12(&key)?;
        // Dynamically linked Linux programs and Compose, with a real image.
        crate::test::preparar_alpine(dir)?;
        crate::test::aceptar_alpine(&key, SSH_PORT, dir)?;
    }
    probe("v12-candidate-native-apps", &["V12_CANDIDATE_NATIVE_APPS_OK"], 240)?;
    probe("v12-candidate-tls", &["V12_CANDIDATE_TLS_SERVICE_OK"], 60)?;
    probe("v12-candidate-models", &["V12_CANDIDATE_MODELS_IO_OK",
        "V12_CANDIDATE_MODELS_COPYIN_OK"], 240)?;
    probe("v12-candidate-models-linux", &["V12_CANDIDATE_LINUX_MODELS_OK"], 240)?;
    if model_reclaim {
        let seconds = if model_pressure { 600 } else { 420 };
        probe("v12-candidate-models-concurrent",
            &["V12_CANDIDATE_MODELS_CONCURRENT_OK"], seconds)?;
        probe("v12-candidate-models-shared",
            &["V12_CANDIDATE_MODELS_SHARED_OK"], seconds)?;
    }
    if let Some(mib) = stream_mib {
        probe(&format!("v12-candidate-models-stream {mib}"),
            &["V12_CANDIDATE_MODELS_STREAM_OK", "V12_MODEL_STREAM_PASS_OK pass=0",
                "V12_MODEL_STREAM_PASS_OK pass=1"], 7200)?;
    }
    // Retain a separate interactive PTY session, including ordinary
    // credentials and the durable write checked by the offline verifier.
    let script = "/bin/socker-prueba v12-candidate-credentials\necho installed-v12-persisted > /v12-installed-probe\ncat /v12-installed-probe\nexit\n";
    let output=ssh_guion(&key,SSH_PORT,script,Duration::from_secs(120))?;
    drop(guest);
    if !output.lines().any(|line|line.trim()=="V12_CANDIDATE_CREDENTIALS_OK")
        || !output.lines().any(|line|line.trim()=="installed-v12-persisted") {
        return Err(format!("candidate interactive write did not complete: {output}"));
    }
    let log=std::fs::read_to_string(&serial).map_err(|e|e.to_string())?;
    if model_reclaim {
        let pinned = log.find("V12_MODEL_TEST_PIN_EXCLUSION_OK")
            .ok_or("experimental model reclaim did not verify DMA pin exclusion")?;
        let evicted = pinned + log[pinned..].find("V12_MODEL_TEST_EVICTED")
            .ok_or("experimental model reclaim did not detach a fixture page after unpin")?;
        let refilled = evicted + log[evicted..].find("V12_MODEL_TEST_REFILLED")
            .ok_or("experimental model reclaim did not refill the detached page")?;
        let shared_evicted = refilled + log[refilled..].find("V12_MODEL_TEST_SHARED_EVICTED")
            .ok_or("shared model workers did not detach a registered page")?;
        if !log[shared_evicted..].contains("V12_MODEL_TEST_SHARED_REFILLED") {
            return Err("shared model workers did not refill the detached page".into());
        }
        if model_pressure {
            let pressured = refilled + log[refilled..].find("V12_MODEL_TEST_PHYSICAL_PRESSURE_OK")
                .ok_or("physical pressure did not reclaim a model page below the watermark")?;
            if !log[pressured..].contains("V12_MODEL_TEST_PRESSURE_REFILLED") {
                return Err("model page was not refilled after physical pressure".into());
            }
            if !log[pressured..].contains("V12_MODEL_TEST_PRESSURE_FRAME_RETURNED") {
                return Err("pressure victim was not returned after all TLB acknowledgements".into());
            }
        }
    }
    if stream_mib.is_some() && !log.contains("V12_MODEL_STREAM_PRESSURE_EVICTIONS=4096") {
        return Err("oversubscribed model mapping did not exhibit at least 4096 ordinary pressure evictions".into());
    }
    if log.contains("fs: sosofs live (generación") {
        return Err("unexpected legacy root fallback".into());
    }
    // Reopen the root on the host without granting writes to its neighbours.
    let mut editor=sosofs::migration::OfflineV12::open(CandidateRoot{
        file:std::fs::File::open(&candidate).map_err(|e|e.to_string())?,offset,blocks:length/BLOCK_SIZE as u64,writable:false,
    },sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
    let ino=editor.fs().resolve("/v12-installed-probe").map_err(|e|format!("{e:?}"))?;
    let data=editor.fs().read_file(ino).map_err(|e|format!("{e:?}"))?;
    if data!=b"installed-v12-persisted\n" {return Err("probe did not survive reboot boundary".into());}
    for name in ["kernel.log","aplicaciones.log","actualizaciones.log"] {
        let path=format!("/var/log/{name}");
        let ino=editor.fs().resolve(&path).map_err(|e|format!("{path}: {e:?}"))?;
        let p=editor.fs().inode_permissions(ino).map_err(|e|format!("{path}: {e:?}"))?;
        let data=editor.fs().read_file(ino).map_err(|e|format!("{path}: {e:?}"))?;
        if p.uid!=0 || p.mode!=0o600 || !data.windows(b"flujo".len()).any(|w|w==b"flujo") {
            return Err(format!("private persistent boot log missing: {path}"));
        }
    }
    let report=editor.verify_integrity(sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
    if report.unreferenced_blocks!=0 {return Err("candidate leaked allocations".into());}
    drop(editor);
    // Compare every byte outside the admitted root, including both GPTs.
    let compare_neighbours=|| -> Result<(),String> {
    let mut a=std::fs::File::open(untouched).map_err(|e|e.to_string())?;
    let mut b=std::fs::File::open(&candidate).map_err(|e|e.to_string())?;
    let total=a.metadata().map_err(|e|e.to_string())?.len();
    if b.metadata().map_err(|e|e.to_string())?.len()!=total{return Err("candidate disk size changed".into());}
    let (mut x,mut y)=(vec![0u8;1<<20],vec![0u8;1<<20]);
    for (from,to) in [(0,offset),(offset+length,total)] {
        a.seek(SeekFrom::Start(from)).map_err(|e|e.to_string())?;
        b.seek(SeekFrom::Start(from)).map_err(|e|e.to_string())?;
        let mut at=from;
        while at<to {
            let n=(to-at).min(x.len() as u64) as usize;
            a.read_exact(&mut x[..n]).map_err(|e|e.to_string())?;
            b.read_exact(&mut y[..n]).map_err(|e|e.to_string())?;
            if x[..n]!=y[..n]{return Err(format!("write outside candidate root at {at}"));}
            at+=n as u64;
        }
    }
    Ok(())
    };
    compare_neighbours()?;
    // The offline mount above is not a boot test. Start the same installed
    // image with a fresh guest and require the native executable to read
    // the committed bytes through VFS, not just through the host library.
    let reboot_log = dir.join("boot-v12-installed-reboot.log");
    let guest = launch(&reboot_log, "OVMF_VARS-v12-installed-reboot.fd")?;
    esperar_en_fichero(&reboot_log, "V12_ROOT_CANDIDATE_WRITE backend=gpt-nvme", Duration::from_secs(240))?;
    esperar_en_fichero(&reboot_log, "V12_CANDIDATE_SHELL_READY", Duration::from_secs(240))?;
    if desktop {
        esperar_en_fichero(&reboot_log, "V12_DESKTOP_TEST_EXIT code=0", Duration::from_secs(180))?;
        esperar_en_fichero(&reboot_log, "V12_DESKTOP_TEST_FB_RELEASED", Duration::from_secs(60))?;
        if desktop_apps {
            esperar_en_fichero(&reboot_log, "V12_DESKTOP_TEST_CLEANUP_OK", Duration::from_secs(60))?;
        }
    }
    let (code, out) = crate::test::ssh_exec(&key, SSH_PORT,
        "/bin/cat /v12-installed-probe", b"", Duration::from_secs(60))?;
    if code != 0 || out != b"installed-v12-persisted\n" {
        return Err(format!("candidate reboot persistence: status {code}, output {:?}",
            String::from_utf8_lossy(&out)));
    }
    probe("v12-candidate-credentials", &["V12_CANDIDATE_CREDENTIALS_OK"], 60)?;
    drop(guest);
    let log = std::fs::read_to_string(&reboot_log).map_err(|e| e.to_string())?;
    if log.contains("fs: sosofs live (generación") {
        return Err("unexpected legacy root fallback after reboot".into());
    }
    let mut editor = sosofs::migration::OfflineV12::open(CandidateRoot {
        file: std::fs::File::open(&candidate).map_err(|e|e.to_string())?,
        offset, blocks: length / BLOCK_SIZE as u64, writable: false,
    }, sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
    let report = editor.verify_integrity(sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e|format!("candidate reboot integrity: {e:?}"))?;
    if report.unreferenced_blocks != 0 {
        return Err("candidate reboot leaked allocations".into());
    }
    drop(editor);
    compare_neighbours()?;
    // Do not let an installed native root start init, firmware or models
    // with an OTA decision that its recovery writer cannot handle yet.
    // These are synthetic records on the disposable candidate only.
    {
        use soso_update_core::txn::bootrec::{BootLayout, BootRecord, Decision};
        use soso_update_core::txn::TxnId;
        let layout = if a1 { BootLayout::Native } else { BootLayout::Legacy };
        let esp = gpt_part_lba(&candidate, 1).ok_or("missing ESP for OTA rejection")?;
        let original = crate::fat32_write::read_root_file(&candidate, esp, b"SOSOTXN BIN")?;
        if original.len() != layout.size() { return Err("invalid OTA fixture slot size".into()); }
        let encode = |rec: &BootRecord| -> Result<Vec<u8>, String> {
            let slot = rec.format_layout(layout).map_err(|e| format!("OTA fixture: {e:?}"))?;
            let mut raw = vec![0u8; layout.size()];
            let at = rec.ranura() * slot.len();
            raw[at..at + slot.len()].copy_from_slice(&slot);
            Ok(raw)
        };
        let id = TxnId::from_manifest(b"v12 installed rejection");
        let pending = BootRecord::nuevo(Decision::Armado, id, "0.9.1", "0.9.0", 1);
        let mut future = BootRecord::nuevo(Decision::Idle, id, "4294967295.0.0", "4294967295.0.0", 1);
        future.elevar_suelo("4294967295.0.0").map_err(|e| format!("{e:?}"))?;
        let rescue = BootRecord::nuevo(Decision::Rescatar, id, "0.9.1", "0.9.0", 1).con_punto(id);
        for (name, raw, marker) in [
            ("armed", encode(&pending)?, "decision or release floor"),
            ("rescue", encode(&rescue)?, "decision or release floor"),
            // A native record is first judged alone and then against the root.
            ("floor", encode(&future)?, if a1 { "native root release mismatch" } else { "decision or release floor" }),
            ("corrupt", vec![0xa5; layout.size()], "unreadable decision"),
        ] {
            crate::fat32_write::overwrite_in_dir(&candidate, esp, &[], b"SOSOTXN BIN", &raw)?;
            let headers = leer_en(&candidate, offset, 2 * BLOCK_SIZE)?;
            let serial = dir.join(format!("boot-v12-ota-{name}.log"));
            let guest = launch(&serial, &format!("OVMF_VARS-v12-ota-{name}.fd"))?;
            esperar_en_fichero(&serial, &format!("V12_OTA_BOOT_REJECTED: {marker}"), Duration::from_secs(240))?;
            esperar_en_fichero(&serial,"V12_OTA_ROOT_QUARANTINED",Duration::from_secs(240))?;
            esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
            drop(guest);
            let log = std::fs::read_to_string(&serial).map_err(|e|e.to_string())?;
            if !log.contains("V12_ROOT_CANDIDATE_WRITE backend=gpt-nvme")
                || log.contains("V12_ROOT_TEST_INIT_STARTED")
                || log.contains("V12_MODELS_RO_MOUNTED")
                || log.contains("V12_CANDIDATE_SHELL_READY")
                || log.contains("fs: sosofs live (generación")
                || leer_en(&candidate, offset, 2 * BLOCK_SIZE)? != headers
                || crate::fat32_write::read_root_file(&candidate, esp, b"SOSOTXN BIN")? != raw {
                return Err(format!("unsafe installed OTA rejection: {name}"));
            }
        }
        crate::fat32_write::overwrite_in_dir(&candidate, esp, &[], b"SOSOTXN BIN", &original)?;
        compare_neighbours()?;
    }
    // A missing or wrong-sized FAT directory entry must not be silently
    // recreated by legacy provisioning. Use a separate disposable disk,
    // and hash every ESP chunk before and after each rejected boot.
    {
        let damaged = dir.join("nvme-v12-ota-slot-damaged.img");
        crate::copy_sparse(&candidate, &damaged);
        let (first, last) = crate::package_live::partition_range(&damaged, 1)
            .ok_or("missing ESP for damaged slot fixture")?;
        let esp_digest = || -> Result<Vec<String>, String> {
            let mut file = std::fs::File::open(&damaged).map_err(|e| e.to_string())?;
            file.seek(SeekFrom::Start(first.checked_mul(512).ok_or("ESP offset overflow")?))
                .map_err(|e| e.to_string())?;
            let mut remaining = last.checked_sub(first).and_then(|n| n.checked_add(1))
                .and_then(|n| n.checked_mul(512)).ok_or("ESP length overflow")?;
            let mut hashes = Vec::new();
            let mut buf = vec![0u8; 1024 * 1024];
            while remaining != 0 {
                let n = remaining.min(buf.len() as u64) as usize;
                file.read_exact(&mut buf[..n]).map_err(|e| e.to_string())?;
                hashes.push(soso_update_core::hex_sha256(&buf[..n]));
                remaining -= n as u64;
            }
            Ok(hashes)
        };
        crate::fat32_write::delete_root_file(&damaged, first, b"SOSOTXN BIN")?;
        for (name, expected_size) in [("missing", None), ("short", Some(512u32))] {
            if let Some(size) = expected_size {
                crate::fat32_write::write_root_file(&damaged, first, b"SOSOTXN ", b"BIN",
                    &vec![0u8; size as usize])?;
            }
            // The kernel that ships looks for something to repair before it
            // refuses: leave it nothing, so that every ESP byte must stay.
            if a1 { crate::ota_image::tidy_fixture_esp(&damaged)?; }
            let before = esp_digest()?;
            let headers = leer_en(&damaged, offset, 2 * BLOCK_SIZE)?;
            let serial = dir.join(format!("boot-v12-ota-slot-{name}.log"));
            let guest = launch_disk(&damaged, &serial, &format!("OVMF_VARS-v12-ota-slot-{name}.fd"))?;
            esperar_en_fichero(&serial, "V12_OTA_ESP_READ_ONLY", Duration::from_secs(240))?;
            esperar_en_fichero(&serial, "V12_OTA_ESP_REJECTED:", Duration::from_secs(240))?;
            esperar_en_fichero(&serial, "V12_OTA_BOOT_REJECTED: unreadable decision", Duration::from_secs(240))?;
            esperar_en_fichero(&serial,"V12_OTA_ROOT_QUARANTINED",Duration::from_secs(240))?;
            esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
            drop(guest);
            let log = std::fs::read_to_string(&serial).map_err(|e| e.to_string())?;
            let size = crate::fat32_write::find_root_entry(&damaged, first, b"SOSOTXN BIN")?
                .map(|(_, size)| size);
            if size != expected_size || esp_digest()? != before
                || (a1 && !log.contains("V12_ESP_REFUSED:"))
                || leer_en(&damaged, offset, 2 * BLOCK_SIZE)? != headers
                || log.contains("V12_ROOT_TEST_INIT_STARTED")
                || log.contains("V12_MODELS_RO_MOUNTED")
                || log.contains("fs: sosofs live (generación") {
                return Err(format!("unsafe OTA slot rejection: {name}"));
            }
        }
        std::fs::remove_file(&damaged).map_err(|e| e.to_string())?;
    }
    // Optional full-disk offline expansion, never the main candidate.
    // The guest uses the newly built kernel on its separate boot disk;
    // this does not certify the old shim on the converted installation.
    if a1 || terminal_rehearsal || std::env::var("SOSO_V12_TEST_OTA_NATIVE_LAYOUT").as_deref() == Ok("1") {
        use soso_update_core::txn::bootrec::{BootLayout, BootRecord, Decision};
        use soso_update_core::txn::TxnId;
        let expanded = dir.join("nvme-v12-ota-native-layout.img");
        if expanded.exists() { std::fs::remove_file(&expanded).map_err(|e| e.to_string())?; }
        // A1 goes on with the ESP its own kernel prepared, not one made here.
        if a1 { crate::copy_sparse(&candidate, &expanded); }
        else { crate::ota_image::prepare_copy(&candidate, &expanded)?; }
        let (first,last) = crate::package_live::partition_range(&expanded,1)
            .ok_or("missing expanded ESP")?;
        let esp_len = last.checked_sub(first).and_then(|n| n.checked_add(1))
            .and_then(|n| n.checked_mul(512)).ok_or("ESP length overflow")?;
        let esp_hash = || -> Result<Vec<String>,String> {
            let mut file = std::fs::File::open(&expanded).map_err(|e| e.to_string())?;
            file.seek(SeekFrom::Start(first*512)).map_err(|e|e.to_string())?;
            let mut remaining = esp_len;
            let mut buf = vec![0; 1024*1024];
            let mut hashes = Vec::new();
            while remaining != 0 {
                let n = remaining.min(buf.len() as u64) as usize;
                file.read_exact(&mut buf[..n]).map_err(|e| e.to_string())?;
                hashes.push(soso_update_core::hex_sha256(&buf[..n]));
                remaining -= n as u64;
            }
            Ok(hashes)
        };
        let original = crate::fat32_write::read_root_file(&expanded,first,b"SOSOTXN BIN")?;
        if original.len()!=BootLayout::Native.size() { return Err("wrong native layout size".into()); }
        let before = esp_hash()?;
        let serial = dir.join("boot-v12-ota-native-layout.log");
        let guest = launch_disk(&expanded,&serial,"OVMF_VARS-v12-ota-native-layout.fd")?;
        esperar_en_fichero(&serial,"V12_OTA_NATIVE_LAYOUT_READ_ONLY",Duration::from_secs(240))?;
        esperar_en_fichero(&serial,"V12_OTA_ESP_CERTIFIED",Duration::from_secs(240))?;
        esperar_en_fichero(&serial,"V12_OTA_NATIVE_PAIR_CERTIFIED",Duration::from_secs(240))?;
        esperar_en_fichero(&serial,"V12_OTA_HISTORY_CERTIFIED",Duration::from_secs(240))?;
        esperar_en_fichero(&serial,"V12_CANDIDATE_SHELL_READY",Duration::from_secs(240))?;
        drop(guest);
        if esp_hash()? != before { return Err("native layout ESP changed at boot".into()); }
        if a1 {
            // The previous boot used a separate loader disk. For A1 we
            // also require the actual installed UEFI path, with no second
            // boot disk that could conceal a stale or broken shim.
            crate::ota_image::install_a1_fixture_boot(&expanded,&boot,&crate::version::read_version(root))?;
            let launch_installed=|serial:&Path,name:&str|->Result<Matar,String>{
                if crate::ovmf_paths().is_none() {return Err("A1 direct boot requires OVMF".into());}
                let _=std::fs::remove_file(serial);
                let mut qemu=Command::new("qemu-system-x86_64");
                qemu.args(["-machine","q35","-cpu","max","-m",&crate::qemu_mem(),"-smp",&crate::qemu_smp()]);
                crate::apply_qemu_accel(&mut qemu);
                crate::apply_firmware_named(&mut qemu,&boot,name);
                qemu.args(["-drive",&format!("format=raw,if=none,id=nvme0,file={}",expanded.display())])
                    .args(["-device","nvme,serial=soso-v12-installed,drive=nvme0,bootindex=0"]);
                crate::apply_qemu_nic_with_ports(&mut qemu,SSH_PORT,SSH_PORT+1,Some(MAC),None);
                qemu.args(["-serial",&format!("file:{}",serial.display()),"-display","none","-no-reboot"])
                    .stdout(Stdio::null()).stderr(Stdio::null());
                Ok(Matar(qemu.spawn().map_err(|e|e.to_string())?))
            };
            let outside=crate::ota_image::guest_fixture_outside_root(&expanded)?;
            for reboot in [false,true] {
                let serial=dir.join(if reboot {"boot-v12-a1-direct-reboot.log"} else {"boot-v12-a1-direct.log"});
                let guest=launch_installed(&serial,if reboot {"OVMF_VARS-v12-a1-direct-reboot.fd"} else {"OVMF_VARS-v12-a1-direct.fd"})?;
                for marker in ["V12_OTA_NATIVE_LAYOUT_READ_ONLY","V12_OTA_NATIVE_PAIR_CERTIFIED",
                    "V12_OTA_HISTORY_CERTIFIED","V12_CANDIDATE_SHELL_READY","V12_MODELS_RO_MOUNTED models=",
                    "V12_A1_DESKTOP_STARTED","V12_A1_DESKTOP_FRAME_PRESENTED"] {
                    esperar_en_fichero(&serial,marker,Duration::from_secs(240))?;
                }
                let (code,out)=crate::test::ssh_exec(&key,SSH_PORT,"/bin/soso-update estado",b"",Duration::from_secs(60))?;
                let state=String::from_utf8_lossy(&out);
                if code!=0 || !state.contains("disco: SosoFS v12") || state.contains("OTA: deshabilitada") {
                    return Err(format!("A1 update state not visible to userspace: status {code}, {state}"));
                }
                // An ordinary session has no SystemUpdate: nothing may start.
                for (command,refusal) in [
                    ("/bin/soso-update aplicar --forzar --local /nonexistent-a1","hace falta permiso"),
                    ("/bin/soso-update revertir","hace falta permiso"),
                    ("/bin/soso-update transicion","todavía no existe con el disco en SosoFS v12"),
                    ("/bin/soso-update recuperar --disco 0 --pedir","todavía no existe con el disco en SosoFS v12")] {
                    let (code,out)=crate::test::ssh_exec(&key,SSH_PORT,command,b"",Duration::from_secs(60))?;
                    let out=String::from_utf8_lossy(&out);
                    if code==0 || !out.contains(refusal) {
                        return Err(format!("A1 did not reject update command early: {command}: status {code}, {out}"));
                    }
                }
                let command=if reboot {"cat /tmp/v12-a1-direct-persisted"} else {
                    "echo a1-direct-persisted > /tmp/v12-a1-direct-persisted; cat /tmp/v12-a1-direct-persisted"
                };
                let (code,out)=crate::test::ssh_exec(&key,SSH_PORT,command,b"",Duration::from_secs(60))?;
                if code!=0 || !String::from_utf8_lossy(&out).lines().any(|l|l.trim()=="a1-direct-persisted") {
                    return Err("A1 direct boot root write/reboot readback failed".into());
                }
                drop(guest);
                if crate::ota_image::guest_fixture_outside_root(&expanded)?!=outside {
                    return Err("A1 direct boot modified ESP/GPT or neighboring partition".into());
                }
                let file=std::fs::File::open(&expanded).map_err(|e|e.to_string())?;
                let mut editor=sosofs::migration::OfflineV12::open(CandidateRoot{
                    file,offset,blocks:length/BLOCK_SIZE as u64,writable:false,
                },sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
                let report=editor.verify_integrity(sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
                if report.unreferenced_blocks!=0 {return Err("A1 direct boot leaked blocks".into());}
            }
            println!("V12_A1_DIRECT_BOOT_AND_REBOOT_OK");
        }
        let pending = BootRecord::nuevo(Decision::Armado,TxnId::from_manifest(b"expanded pending"),
            "0.9.1","0.9.0",1);
        let mut raw = vec![0; BootLayout::Native.size()];
        let at = pending.ranura()*BootLayout::Native.slot_size();
        raw[at..at+BootLayout::Native.slot_size()].copy_from_slice(
            &pending.format_layout(BootLayout::Native).map_err(|e|format!("{e:?}"))?);
        crate::fat32_write::overwrite_in_dir(&expanded,first,&[],b"SOSOTXN BIN",&raw)?;
        let before = esp_hash()?;
        let headers = leer_en(&expanded,offset,2*BLOCK_SIZE)?;
        let serial = dir.join("boot-v12-ota-native-pending.log");
        let guest = launch_disk(&expanded,&serial,"OVMF_VARS-v12-ota-native-pending.fd")?;
        esperar_en_fichero(&serial,"V12_OTA_BOOT_REJECTED: decision or release floor",Duration::from_secs(240))?;
        esperar_en_fichero(&serial,"V12_OTA_ROOT_QUARANTINED",Duration::from_secs(240))?;
        esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
        drop(guest);
        if esp_hash()?!=before || leer_en(&expanded,offset,2*BLOCK_SIZE)?!=headers {
            return Err("native pending decision modified disk".into());
        }
        let log = std::fs::read_to_string(&serial).map_err(|e| e.to_string())?;
        if log.contains("V12_CANDIDATE_SHELL_READY") || log.contains("V12_ROOT_TEST_INIT_STARTED") {
            return Err("native pending decision allowed init".into());
        }
        // A terminal decision is not sufficient when the actual root has a
        // different release, even before a persistent floor is established.
        let wrong = BootRecord::nuevo(Decision::Idle,TxnId::from_manifest(b"expanded wrong release"),
            "4294967295.0.0","4294967295.0.0",1);
        let mut raw = vec![0; BootLayout::Native.size()];
        let at = wrong.ranura()*BootLayout::Native.slot_size();
        raw[at..at+BootLayout::Native.slot_size()].copy_from_slice(
            &wrong.format_layout(BootLayout::Native).map_err(|e|format!("{e:?}"))?);
        crate::fat32_write::overwrite_in_dir(&expanded,first,&[],b"SOSOTXN BIN",&raw)?;
        let before = esp_hash()?;
        let headers = leer_en(&expanded,offset,2*BLOCK_SIZE)?;
        let serial = dir.join("boot-v12-ota-native-wrong-release.log");
        let guest = launch_disk(&expanded,&serial,"OVMF_VARS-v12-ota-native-wrong-release.fd")?;
        esperar_en_fichero(&serial,"V12_OTA_BOOT_REJECTED: native root release mismatch",Duration::from_secs(240))?;
        esperar_en_fichero(&serial,"V12_OTA_ROOT_QUARANTINED",Duration::from_secs(240))?;
        esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
        drop(guest);
        if esp_hash()?!=before || leer_en(&expanded,offset,2*BLOCK_SIZE)?!=headers {
            return Err("native release mismatch modified disk".into());
        }
        let log = std::fs::read_to_string(&serial).map_err(|e|e.to_string())?;
        if log.contains("V12_CANDIDATE_SHELL_READY") || log.contains("V12_ROOT_TEST_INIT_STARTED") {
            return Err("native release mismatch allowed init".into());
        }
        // Direct loader path on the separate boot disk: the kernel must
        // detect a dirty mailbox even without the installed shim.
        crate::fat32_write::overwrite_in_dir(&expanded,first,&[],b"SOSOTXN BIN",&original)?;
        for (name, filename, payload, marker) in [
            ("mailbox", b"SOSOUPD TXT", soso_update_core::Mailbox::format_revertir(), "native mailbox not idle"),
            ("metadata", b"SOSOKRN MET", soso_update_core::KernelMeta::staged("0.9.1",1,&"a".repeat(64)).format(), "native metadata not idle"),
        ] {
            let saved = crate::fat32_write::read_root_file(&expanded,first,filename)?;
            crate::fat32_write::overwrite_in_dir(&expanded,first,&[],filename,&payload)?;
            let before = esp_hash()?;
            let headers = leer_en(&expanded,offset,2*BLOCK_SIZE)?;
            let serial = dir.join(format!("boot-v12-ota-native-{name}.log"));
            let guest = launch_disk(&expanded,&serial,&format!("OVMF_VARS-v12-ota-native-{name}.fd"))?;
            esperar_en_fichero(&serial,&format!("V12_OTA_BOOT_REJECTED: {marker}"),Duration::from_secs(240))?;
            esperar_en_fichero(&serial,"V12_OTA_ROOT_QUARANTINED",Duration::from_secs(240))?;
            esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
            drop(guest);
            let log = std::fs::read_to_string(&serial).map_err(|e|e.to_string())?;
            if esp_hash()? != before || leer_en(&expanded,offset,2*BLOCK_SIZE)? != headers
                || log.contains("V12_CANDIDATE_SHELL_READY")
                || log.contains("V12_ROOT_TEST_INIT_STARTED")
                || log.contains("V12_MODELS_RO_MOUNTED") {
                return Err(format!("unsafe native kernel pair rejection: {name}"));
            }
            crate::fat32_write::overwrite_in_dir(&expanded,first,&[],filename,&saved)?;
        }
        if terminal_rehearsal {
            use soso_update_core::txn::{TxnState, journal::{Journal, Contenido, Entrada, Accion, Progreso}};
            // The test boot disk is independent of the installed target.
            // Compare the actual artifact packaged by this build, not a
            // digest obtained from the guest or the target ESP.
            let boot_esp=crate::package_live::partition_range(&boot,1)
                .ok_or("terminal rehearsal boot image has no ESP")?.0;
            let name=crate::fat32_write::find_root_kernel_name(&boot,boot_esp)?;
            let elf=crate::fat32_write::read_root_file(&boot,boot_esp,&name)?;
            if elf.is_empty() || elf.len()>soso_update_core::UPD_KERNEL_SLOT_SIZE {
                return Err("terminal rehearsal boot ELF is outside the retained slot limit".into());
            }
            let kernel=Contenido{size:elf.len() as u64,hash:soso_update_core::hex_sha256(&elf)};
            let payload=b"native OTA terminal fixture\n";
            let old_payload=b"previous OTA fixture contents\n";
            let guid=crate::ota_image::certified_esp_guid(&expanded)?;
            // The retained kernel is the exact test ELF, not a second
            // independently built release. This fixture exercises identity
            // and backup verification, not a real version upgrade.
            crate::fat32_write::overwrite_in_dir(&expanded,first,&[],b"SOSOKRN BIN",&elf)?;
            let id=TxnId::from_manifest(b"v12 terminal rehearsal");
            let base=format!("/var/lib/soso-update/{}",id.dir());
            let active="/var/lib/soso-v12-terminal-fixture";
            let write_journal=|bad_kernel:bool,bad_content:bool,create:bool,reverse:bool| -> Result<BootRecord,String> {
                let file=std::fs::OpenOptions::new().read(true).write(true)
                    .open(&expanded).map_err(|e|e.to_string())?;
                let mut editor=sosofs::migration::OfflineV12::open(CandidateRoot{
                    file,offset,blocks:length/BLOCK_SIZE as u64,writable:true,
                },sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
                let mut view=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
                let release=view.read("/etc/soso-release").map_err(|e|format!("{e:?}"))?;
                let release=std::str::from_utf8(&release).map_err(|e|e.to_string())?
                    .lines().find_map(|l|l.strip_prefix("version=")).ok_or("missing release")?;
                if create {
                    // Minimal installed roots need not contain /var/lib.
                    // SosoFS creates one directory at a time; create every
                    // missing ancestor in order before the transaction tree.
                    for path in ["/var","/var/lib","/var/lib/soso-update",base.as_str()] {
                        match view.path_metadata(path,false) {
                            Ok((_,st,_)) if path!=base.as_str() && st.file_type==sosofs::layout::FT_DIR=>{},
                            Err(sosofs::permissions::AuthorizationError::Filesystem(sosofs::FsError::NotFound))=>
                                view.create(path,&[],0,0o700,true)
                                    .map_err(|e|format!("create terminal fixture directory {path}: {e:?}"))?,
                            _=>return Err(format!("unexpected fixture directory {path}")),
                        }
                    }
                    for suffix in ["respaldo","respaldo/var","respaldo/var/lib"] {
                        let path=format!("{base}/{suffix}");
                        view.create(&path,&[],0,0o700,true)
                            .map_err(|e|format!("create terminal fixture directory {path}: {e:?}"))?;
                    }
                    view.create(active,payload,0,0o600,false)
                        .map_err(|e|format!("create terminal fixture file {active}: {e:?}"))?;
                    let backup_path=format!("{base}/respaldo/{}",active.trim_start_matches('/'));
                    view.create(&backup_path,old_payload,0,0o600,false)
                        .map_err(|e|format!("create terminal fixture backup {backup_path}: {e:?}"))?;
                }
                let mut j=Journal::nuevo(id,release,release);
                j.seq=5;
                j.estado=if reverse {TxnState::Revertido} else {TxnState::Confirmado};
                if !create {
                    let contents=if reverse && !bad_content {old_payload.as_slice()} else {payload.as_slice()};
                    view.replace_or_create_regular(active,contents,0,0o600)
                        .map_err(|e|format!("replace terminal fixture file {active}: {e:?}"))?;
                }
                let mut k=kernel.clone();
                if bad_kernel { k.hash="0".repeat(64); }
                j.kernel_nuevo=Some(if reverse {kernel.clone()} else {k.clone()});
                j.kernel_anterior=Some(if reverse {k} else {kernel.clone()});
                j.entradas.push(Entrada{accion:Accion::Reemplazar,progreso:if reverse {Progreso::Restaurado} else {Progreso::Aplicado},
                    path:active.trim_start_matches('/').into(),
                    respaldo:Some(Contenido{size:old_payload.len() as u64,hash:soso_update_core::hex_sha256(old_payload)}),
                    nuevo:Some(Contenido{size:payload.len() as u64,
                        hash:if bad_content && !reverse {"0".repeat(64)} else {soso_update_core::hex_sha256(payload)}})});
                j.validate_native().map_err(|e|format!("{e:?}"))?;
                let mut entries=j.entradas.clone();
                entries[0].nuevo=None;
                entries[0].progreso=Progreso::Respaldado;
                let point=soso_update_core::txn::punto::Punto::nuevo(id,release,"terminal-fixture",&guid,
                    kernel.clone(),entries);
                point.validar_inventario_nativo(&j,&guid).map_err(|e|format!("{e:?}"))?;
                view.replace_or_create_regular(&format!("{base}/punto.rec"),&point.format(),0,0o600)
                    .map_err(|e|format!("{e:?}"))?;
                let mut prior=j.clone();
                prior.seq=4;
                prior.estado=if reverse {TxnState::Revirtiendo} else {TxnState::Probando};
                view.replace_or_create_regular(&format!("{base}/diario.0"),&prior.format(),0,0o600)
                    .map_err(|e|format!("{e:?}"))?;
                view.replace_or_create_regular(&format!("{base}/diario.1"),&j.format(),0,0o600)
                    .map_err(|e|format!("{e:?}"))?;
                drop(view);
                let report=editor.verify_integrity(sosofs::migration::OFFLINE_LIMIT)
                    .map_err(|e|format!("{e:?}"))?;
                if report.unreferenced_blocks!=0 { return Err("terminal fixture leaked blocks".into()); }
                Ok(BootRecord::nuevo(if reverse {Decision::Revertir} else {Decision::Probando},id,release,release,1).con_punto(id))
            };
            let disk_hash=|| -> Result<String,String> {
                let file=std::fs::File::open(&expanded).map_err(|e|e.to_string())?;
                let len=file.metadata().map_err(|e|e.to_string())?.len();
                crate::ota_image::hash_sparse_range(&file,0,len)
            };
            println!("A2 terminal rehearsal: checking four rejected/valid read-only decision fixtures.");
            for (name,bad_kernel,bad_content,bad_backup,marker) in [
                ("valid",false,false,false,"V12_OTA_TERMINAL_REHEARSED: no write authorized"),
                ("wrong-kernel",true,false,false,"V12_OTA_TERMINAL_PLAN_REJECTED: ActiveKernel"),
                ("wrong-root",false,true,false,"V12_OTA_TERMINAL_PLAN_REJECTED: ActiveRoot"),
                ("wrong-backup",false,false,true,"V12_OTA_TERMINAL_REHEARSAL_REJECTED: native backup content mismatch"),
            ] {
                println!("A2 terminal rehearsal: booting fixture {name}.");
                let rec=write_journal(bad_kernel,bad_content,name=="valid",false)?;
                if bad_backup {
                    let mut bad=elf.clone();
                    bad[0]^=1;
                    crate::fat32_write::overwrite_in_dir(&expanded,first,&[],b"SOSOKRN BIN",&bad)?;
                }
                let mut raw=vec![0;BootLayout::Native.size()];
                let at=rec.ranura()*BootLayout::Native.slot_size();
                raw[at..at+BootLayout::Native.slot_size()].copy_from_slice(
                    &rec.format_layout(BootLayout::Native).map_err(|e|format!("{e:?}"))?);
                crate::fat32_write::overwrite_in_dir(&expanded,first,&[],b"SOSOTXN BIN",&raw)?;
                let before=disk_hash()?;
                let serial=dir.join(format!("boot-v12-ota-terminal-{name}.log"));
                let guest=launch_disk(&expanded,&serial,&format!("OVMF_VARS-v12-ota-terminal-{name}.fd"))?;
                esperar_en_fichero(&serial,marker,Duration::from_secs(240))?;
                esperar_en_fichero(&serial,"V12_OTA_ROOT_QUARANTINED",Duration::from_secs(240))?;
                esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
                drop(guest);
                let log=std::fs::read_to_string(&serial).map_err(|e|e.to_string())?;
                if log.contains("V12_CANDIDATE_SHELL_READY") || log.contains("V12_ROOT_TEST_INIT_STARTED")
                    || disk_hash()?!=before {
                    return Err(format!("terminal rehearsal modified disk or allowed init: {name}"));
                }
            }
            println!("A2 terminal rehearsal: all four fixtures rejected/accepted without guest writes.");
            // Restore valid durable evidence after the negative cases.
            // QEMU is stopped; exercise publication on this regular
            // disposable image from the host, never on a real device.
            let rec=write_journal(false,false,false,false)?;
            crate::fat32_write::overwrite_in_dir(&expanded,first,&[],b"SOSOKRN BIN",&elf)?;
            let mut raw=vec![0;BootLayout::Native.size()];
            let at=rec.ranura()*BootLayout::Native.slot_size();
            raw[at..at+BootLayout::Native.slot_size()].copy_from_slice(
                &rec.format_layout(BootLayout::Native).map_err(|e|format!("{e:?}"))?);
            crate::fat32_write::overwrite_in_dir(&expanded,first,&[],b"SOSOTXN BIN",&raw)?;
            let closed=crate::ota_image::publish_terminal_fixture(&expanded,&elf)?;
            if closed.decision!=Decision::Confirmado || closed.seq!=rec.seq+1
                || closed.id!=rec.id || closed.punto!=rec.punto {
                return Err("terminal fixture did not close the original transaction".into());
            }
            let before=disk_hash()?;
            if crate::ota_image::publish_terminal_fixture(&expanded,&elf).is_ok() || disk_hash()?!=before {
                return Err("terminal fixture was published twice or repeat changed disk".into());
            }
            let before=esp_hash()?;
            let serial=dir.join("boot-v12-ota-terminal-closed.log");
            let guest=launch_disk(&expanded,&serial,"OVMF_VARS-v12-ota-terminal-closed.fd")?;
            esperar_en_fichero(&serial,"V12_OTA_KERNEL_BACKUP_CERTIFIED",Duration::from_secs(240))?;
            esperar_en_fichero(&serial,"V12_OTA_HISTORY_CERTIFIED",Duration::from_secs(240))?;
            esperar_en_fichero(&serial,"V12_CANDIDATE_SHELL_READY",Duration::from_secs(240))?;
            drop(guest);
            if esp_hash()?!=before {return Err("closed fixture changed ESP during normal boot".into());}
            // Exercise persisted uncertain publication on a real file,
            // then start a fresh session or reject a duplicate closure.
            use crate::ota_image::FixtureFault;
            let install_record=|rec:&BootRecord|->Result<(),String> {
                let mut raw=vec![0;BootLayout::Native.size()];
                let at=rec.ranura()*BootLayout::Native.slot_size();
                raw[at..at+BootLayout::Native.slot_size()].copy_from_slice(
                    &rec.format_layout(BootLayout::Native).map_err(|e|format!("{e:?}"))?);
                crate::fat32_write::overwrite_in_dir(&expanded,first,&[],b"SOSOTXN BIN",&raw)?;
                Ok(())
            };
            println!("A2 terminal publication: exercising six persisted write/flush/readback cuts.");
            for fault in [FixtureFault::Prefix(0),FixtureFault::Prefix(64),FixtureFault::Prefix(512),
                FixtureFault::Prefix(4096),FixtureFault::FlushAck,FixtureFault::Readback] {
                println!("A2 terminal publication: fault {fault:?}.");
                install_record(&rec)?;
                let selected=crate::ota_image::interrupt_terminal_fixture(&expanded,&elf,fault)?;
                if matches!(fault,FixtureFault::Prefix(0)|FixtureFault::Prefix(64)) && selected!=rec {
                    return Err(format!("torn prefix selected wrong decision: {fault:?}"));
                }
                if matches!(fault,FixtureFault::Prefix(4096)|FixtureFault::FlushAck|FixtureFault::Readback)
                    && selected!=closed {
                    return Err(format!("lost acknowledgement lost terminal decision: {fault:?}"));
                }
                if selected==rec {
                    let recovered=crate::ota_image::publish_terminal_fixture(&expanded,&elf)?;
                    if recovered!=closed {return Err("restart failed to complete confirmation".into());}
                } else if selected!=closed {return Err("unexpected cut result".into());}
                let before=disk_hash()?;
                if crate::ota_image::publish_terminal_fixture(&expanded,&elf).is_ok() || disk_hash()?!=before {
                    return Err(format!("duplicate publication after fault: {fault:?}"));
                }
            }
            println!("A2 terminal publication: all six confirmation cut cases passed.");
            // Reversal is already durable on root; the pending EFI
            // decision must not authorize normal boot until published.
            let reverse=write_journal(false,true,false,true)?;
            install_record(&reverse)?;
            let before=disk_hash()?;
            if crate::ota_image::publish_terminal_fixture(&expanded,&elf).is_ok() || disk_hash()?!=before {
                return Err("unrestored root allowed reversal closure".into());
            }
            let reverse=write_journal(false,false,false,true)?;
            install_record(&reverse)?;
            let before=disk_hash()?;
            let serial=dir.join("boot-v12-ota-terminal-reversal-pending.log");
            let guest=launch_disk(&expanded,&serial,"OVMF_VARS-v12-ota-terminal-reversal-pending.fd")?;
            esperar_en_fichero(&serial,"V12_OTA_TERMINAL_REHEARSED: no write authorized",Duration::from_secs(240))?;
            esperar_en_fichero(&serial,"V12_OTA_ROOT_QUARANTINED",Duration::from_secs(240))?;
            esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
            drop(guest);
            if disk_hash()?!=before {return Err("reversal rehearsal wrote disk".into());}
            let restored=crate::ota_image::interrupt_terminal_fixture(&expanded,&elf,FixtureFault::FlushAck)?;
            if restored.decision!=Decision::Revertido || restored.seq!=reverse.seq+1
                || restored.id!=reverse.id || restored.punto!=reverse.punto {
                return Err("lost reversal acknowledgement changed identity or outcome".into());
            }
            let before=disk_hash()?;
            if crate::ota_image::publish_terminal_fixture(&expanded,&elf).is_ok() || disk_hash()?!=before {
                return Err("reversal closure published twice".into());
            }
            let before=esp_hash()?;
            let serial=dir.join("boot-v12-ota-terminal-reverted.log");
            let guest=launch_disk(&expanded,&serial,"OVMF_VARS-v12-ota-terminal-reverted.fd")?;
            esperar_en_fichero(&serial,"V12_OTA_KERNEL_BACKUP_CERTIFIED",Duration::from_secs(240))?;
            esperar_en_fichero(&serial,"V12_OTA_HISTORY_CERTIFIED",Duration::from_secs(240))?;
            esperar_en_fichero(&serial,"V12_CANDIDATE_SHELL_READY",Duration::from_secs(240))?;
            drop(guest);
            if esp_hash()?!=before {return Err("reverted fixture changed ESP during normal boot".into());}
            // Exercise the real CoW root applicator on the stopped guest
            // image. Unlike the preceding terminal-only fixtures, root
            // bytes and progress are changed by the shared applicator.
            {
                use soso_update_core::txn::{native_apply::{self,Direction},history};
                struct RootStore<'a,'id,D:BlockDevice> {
                    view:sosofs::permissions::AuthorizedV12<'a,'id,D>,
                    fenced:bool,
                }
                impl<D:BlockDevice> history::Reader for RootStore<'_,'_,D> {
                    fn directories(&mut self)->Result<Vec<String>,history::HistoryError> {
                        self.view.ota_history_list().map_err(|_|history::HistoryError::Io)
                    }
                    fn read(&mut self,path:&str,max:usize)->Result<Option<Vec<u8>>,history::HistoryError> {
                        self.view.ota_history_read(path,max).map_err(|_|history::HistoryError::Io)
                    }
                    fn measure(&mut self,path:&str,max:u64)->Result<Option<Contenido>,history::HistoryError> {
                        Ok(self.read(path,max as usize)?.map(|b|Contenido::de(&b)))
                    }
                }
                impl<D:BlockDevice> native_apply::Store for RootStore<'_,'_,D> {
                    fn active(&mut self,path:&str,max:usize)->Result<Option<Vec<u8>>,()> {
                        self.view.ota_active_read(path,max).map_err(|_|())
                    }
                    fn replace_existing(&mut self,path:&str,data:&[u8])->Result<(),()> {
                        if self.fenced {return Err(());}
                        self.view.ota_replace_existing(path,data,0).map_err(|_|())
                    }
                    fn save_copy(&mut self,path:&str,data:&[u8])->Result<(),()> {
                        if self.fenced {return Err(());}
                        self.view.ota_save_journal_copy(path,data,0).map_err(|_|())
                    }
                    fn fence_uncertain(&mut self) {self.fenced=true;}
                }
                let mut rec=write_journal(false,false,false,true)?;
                rec.decision=Decision::Armado;
                install_record(&rec)?;
                {
                    let file=std::fs::OpenOptions::new().read(true).write(true)
                        .open(&expanded).map_err(|e|e.to_string())?;
                    let mut editor=sosofs::migration::OfflineV12::open(CandidateRoot{
                        file,offset,blocks:length/BLOCK_SIZE as u64,writable:true,
                    },sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
                    let mut view=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
                    for suffix in ["etapa","etapa/var","etapa/var/lib"] {
                        view.create(&format!("{base}/{suffix}"),&[],0,0o700,true)
                            .map_err(|e|format!("{e:?}"))?;
                    }
                    view.create(&format!("{base}/etapa/{}",active.trim_start_matches('/')),
                        payload,0,0o600,false).map_err(|e|format!("{e:?}"))?;
                    let mut j=Journal::nuevo(id,&rec.version_nueva,&rec.version_anterior);
                    j.estado=TxnState::Preparado;j.seq=2;
                    j.kernel_anterior=Some(kernel.clone());j.kernel_nuevo=Some(kernel.clone());
                    j.entradas.push(Entrada{accion:Accion::Reemplazar,progreso:Progreso::Respaldado,
                        path:active.trim_start_matches('/').into(),
                        nuevo:Some(Contenido{size:payload.len() as u64,hash:soso_update_core::hex_sha256(payload)}),
                        respaldo:Some(Contenido{size:old_payload.len() as u64,hash:soso_update_core::hex_sha256(old_payload)})});
                    view.ota_save_journal_copy(&format!("{base}/diario.0"),&j.format(),0)
                        .map_err(|e|format!("{e:?}"))?;
                    j.estado=TxnState::Armado;j.seq=3;
                    view.ota_save_journal_copy(&format!("{base}/diario.1"),&j.format(),0)
                        .map_err(|e|format!("{e:?}"))?;
                }
                for direction in [Direction::Apply,Direction::Revert] {
                    if direction==Direction::Revert {
                        rec.decision=Decision::Revertir;rec.seq+=1;
                        install_record(&rec)?;
                    }
                    crate::ota_image::verify_fixture_backup(&expanded,&kernel)?;
                    let before=esp_hash()?;
                    let file=std::fs::OpenOptions::new().read(true).write(true)
                        .open(&expanded).map_err(|e|e.to_string())?;
                    let mut editor=sosofs::migration::OfflineV12::open(CandidateRoot{
                        file,offset,blocks:length/BLOCK_SIZE as u64,writable:true,
                    },sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
                    let view=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
                    let mut store=RootStore{view,fenced:false};
                    let (ino,_,perms)=store.view.path_metadata(active,false).map_err(|e|format!("{e:?}"))?;
                    let result=native_apply::run(&mut store,&rec,&guid,&kernel,&kernel,direction)
                        .map_err(|e|format!("native root applicator: {e:?}"))?;
                    let (actual_ino,_,actual_perms)=store.view.path_metadata(active,false).map_err(|e|format!("{e:?}"))?;
                    let want=if direction==Direction::Apply {payload.as_slice()} else {old_payload.as_slice()};
                    if actual_ino!=ino || actual_perms!=perms
                        || store.view.ota_active_read(active.trim_start_matches('/'),4096)
                            .map_err(|e|format!("{e:?}"))?.as_deref()!=Some(want)
                        || result.estado!=(if direction==Direction::Apply {TxnState::Probando} else {TxnState::Revertido}) {
                        return Err("native root applicator did not preserve metadata or durable outcome".into());
                    }
                    drop(store);
                    let report=editor.verify_integrity(sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
                    if report.unreferenced_blocks!=0 {return Err("native root applicator leaked blocks".into());}
                    drop(editor);
                    if esp_hash()?!=before {return Err("root-only applicator modified ESP".into());}
                }
                let closed=crate::ota_image::publish_terminal_fixture(&expanded,&elf)?;
                if closed.decision!=Decision::Revertido {return Err("native applicator reversal did not close".into());}
            }
            if guest_write {
                println!("A2 QEMU fixture: disposable kernel-pair rehearsal; production OTA remains disabled");
                let set_marker=|correct:bool|->Result<(),String> {
                    let file=std::fs::OpenOptions::new().read(true).write(true)
                        .open(&expanded).map_err(|e|e.to_string())?;
                    let mut editor=sosofs::migration::OfflineV12::open(CandidateRoot{
                        file,offset,blocks:length/BLOCK_SIZE as u64,writable:true,
                    },sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
                    let mut view=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
                    use soso_update_core::txn::native_publish::guest_fixture;
                    let selected=if correct {id} else {TxnId::from_manifest(b"wrong fixture")};
                    let body=guest_fixture::marker(&guid,selected);
                    let path=format!("/{}",guest_fixture::ROOT_MARKER);
                    view.replace_or_create_regular(&path,body.as_bytes(),0,0o600)
                        .map_err(|e|format!("{e:?}"))
                };
                // Start with a genuinely pending root transaction.
                // Stage and backup were installed by the preceding host
                // applicator fixture. Do not prepare the outcome offline.
                {
                    let mut rec=write_journal(false,false,false,true)?;
                    rec.decision=Decision::Armado;
                    install_record(&rec)?;
                    set_marker(true)?;
                    {
                        let file=std::fs::OpenOptions::new().read(true).write(true)
                            .open(&expanded).map_err(|e|e.to_string())?;
                        let mut editor=sosofs::migration::OfflineV12::open(CandidateRoot{
                            file,offset,blocks:length/BLOCK_SIZE as u64,writable:true,
                        },sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
                        let mut view=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
                        let mut j=Journal::nuevo(id,&rec.version_nueva,&rec.version_anterior);
                        j.estado=TxnState::Preparado;j.seq=2;
                        j.kernel_anterior=Some(kernel.clone());j.kernel_nuevo=Some(kernel.clone());
                        j.entradas.push(Entrada{accion:Accion::Reemplazar,progreso:Progreso::Respaldado,
                            path:active.trim_start_matches('/').into(),
                            nuevo:Some(Contenido{size:payload.len() as u64,hash:soso_update_core::hex_sha256(payload)}),
                            respaldo:Some(Contenido{size:old_payload.len() as u64,hash:soso_update_core::hex_sha256(old_payload)})});
                        view.ota_save_journal_copy(&format!("{base}/diario.0"),&j.format(),0)
                            .map_err(|e|format!("{e:?}"))?;
                        j.estado=TxnState::Armado;j.seq=3;
                        view.ota_save_journal_copy(&format!("{base}/diario.1"),&j.format(),0)
                            .map_err(|e|format!("{e:?}"))?;
                    }
                    let check_root=|want:&[u8],state:TxnState|->Result<(u64,sosofs::layout::InodePermissions),String>{
                        let file=std::fs::File::open(&expanded).map_err(|e|e.to_string())?;
                        let mut editor=sosofs::migration::OfflineV12::open(CandidateRoot{
                            file,offset,blocks:length/BLOCK_SIZE as u64,writable:false,
                        },sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
                        let mut view=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
                        let (ino,_,perms)=view.path_metadata(active,false).map_err(|e|format!("{e:?}"))?;
                        let a=view.ota_history_read(&format!("{base}/diario.0"),2*1024*1024).map_err(|e|format!("{e:?}"))?;
                        let b=view.ota_history_read(&format!("{base}/diario.1"),2*1024*1024).map_err(|e|format!("{e:?}"))?;
                        let journal=Journal::pick_native([a.as_deref(),b.as_deref()]).map_err(|e|format!("{e:?}"))?;
                        if journal.estado!=state || journal.id!=id ||
                            view.ota_active_read(active.trim_start_matches('/'),4096).map_err(|e|format!("{e:?}"))?.as_deref()!=Some(want) {
                            return Err("guest root bytes or durable journal disagree".into());
                        }
                        drop(view);
                        let report=editor.verify_integrity(sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
                        if report.unreferenced_blocks!=0 {return Err("guest root applicator leaked blocks".into());}
                        Ok((ino,perms))
                    };
                    let original=check_root(old_payload,TxnState::Armado)?;
                    // Tagged controller alone must not grant root writes.
                    set_marker(false)?;
                    let before=disk_hash()?;
                    let serial=dir.join("boot-v12-ota-guest-root-wrong-marker.log");
                    let guest=launch_disk(&expanded,&serial,"OVMF_VARS-v12-ota-guest-tagged-root-wrong-marker.fd")?;
                    esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
                    drop(guest);
                    if disk_hash()?!=before {return Err("unselected guest root wrote disk".into());}
                    set_marker(true)?;
                    for reverse in [false,true] {
                        if reverse {
                            // Explicit rollback request, not an automatic
                            // confirmation or a fabricated successful trial.
                            rec.decision=Decision::Revertir;rec.seq+=1;
                            install_record(&rec)?;
                        }
                        let label=if reverse {"revert"} else {"apply"};
                        let outside=crate::ota_image::guest_fixture_outside_root(&expanded)?;
                        let serial=dir.join(format!("boot-v12-ota-guest-root-{label}.log"));
                        let guest=launch_disk(&expanded,&serial,&format!("OVMF_VARS-v12-ota-guest-tagged-root-{label}.fd"))?;
                        esperar_en_fichero(&serial,"V12_OTA_TEST_ROOT_REBOOT_REQUIRED",Duration::from_secs(240))?;
                        esperar_en_fichero(&serial,"V12_OTA_ROOT_QUARANTINED",Duration::from_secs(240))?;
                        esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
                        drop(guest);
                        let (want,state)=if reverse {(old_payload.as_slice(),TxnState::Revertido)}
                            else {(payload.as_slice(),TxnState::Probando)};
                        if crate::ota_image::guest_fixture_outside_root(&expanded)?!=outside
                            || check_root(want,state)?!=original {
                            return Err(format!("guest root application modified neighbors or metadata: {label}"));
                        }
                        if !reverse {
                            let mut trial=rec.clone();
                            trial.decision=Decision::Probando;trial.seq+=1;
                            // A mismatched selector must not publish the
                            // trial even if its root and journal are ready.
                            set_marker(false)?;
                            let before=disk_hash()?;
                            let serial=dir.join("boot-v12-ota-guest-trial-wrong-marker.log");
                            let guest=launch_disk(&expanded,&serial,"OVMF_VARS-v12-ota-guest-tagged-trial-wrong-marker.fd")?;
                            esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
                            drop(guest);
                            if disk_hash()?!=before {return Err("unselected guest published trial".into());}
                            set_marker(true)?;
                            let outside=crate::ota_image::guest_fixture_neighbor_digest(&expanded,trial.ranura())?;
                            let serial=dir.join("boot-v12-ota-guest-trial-publish.log");
                            let guest=launch_disk(&expanded,&serial,"OVMF_VARS-v12-ota-guest-tagged-trial-publish.fd")?;
                            esperar_en_fichero(&serial,"V12_OTA_TEST_TRIAL_PUBLISHED",Duration::from_secs(240))?;
                            esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
                            drop(guest);
                            let actual=crate::fat32_write::read_root_file(&expanded,first,b"SOSOTXN BIN")?;
                            if BootRecord::pick_layout(BootLayout::Native,&actual).map_err(|e|format!("{e:?}"))?!=trial
                                || crate::ota_image::guest_fixture_neighbor_digest(&expanded,trial.ranura())?!=outside
                                || check_root(payload,TxnState::Probando)?!=original {
                                return Err("guest trial publication changed unexpected bytes".into());
                            }
                            rec=trial;
                            // No boot success evidence yet: the next boot
                            // must neither repeat publication nor confirm.
                            let before=disk_hash()?;
                            let serial=dir.join("boot-v12-ota-guest-trial-unaccredited.log");
                            let guest=launch_disk(&expanded,&serial,"OVMF_VARS-v12-ota-guest-tagged-trial-unaccredited.fd")?;
                            esperar_en_fichero(&serial,"V12_OTA_TEST_TRIAL_PAIR_OBSERVED",Duration::from_secs(240))?;
                            esperar_en_fichero(&serial,"V12_OTA_ROOT_QUARANTINED",Duration::from_secs(240))?;
                            esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
                            drop(guest);
                            let log=std::fs::read_to_string(&serial).map_err(|e|e.to_string())?;
                            if disk_hash()?!=before || log.contains("V12_OTA_TEST_TRIAL_PUBLISHED")
                                || log.contains("V12_OTA_TEST_PUBLISHED_REBOOT_REQUIRED")
                                || log.contains("V12_ROOT_TEST_INIT_STARTED") {
                                return Err("unaccredited trial boot modified disk or started init".into());
                            }
                            // Explicitly request a receipt-only exercise.
                            // This is not a successful trial or a request
                            // to run arbitrary init under a pending pair.
                            use soso_update_core::txn::native_trial::{Binding,MAX_RECEIPT};
                            let binding={
                                let file=std::fs::OpenOptions::new().read(true).write(true)
                                    .open(&expanded).map_err(|e|e.to_string())?;
                                let mut editor=sosofs::migration::OfflineV12::open(CandidateRoot{
                                    file,offset,blocks:length/BLOCK_SIZE as u64,writable:true,
                                },sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
                                let mut view=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
                                let a=view.ota_history_read(&format!("{base}/diario.0"),2*1024*1024).map_err(|e|format!("{e:?}"))?;
                                let b=view.ota_history_read(&format!("{base}/diario.1"),2*1024*1024).map_err(|e|format!("{e:?}"))?;
                                let j=Journal::pick_native([a.as_deref(),b.as_deref()]).map_err(|e|format!("{e:?}"))?;
                                let binding=Binding::new(&rec,&j,&guid).map_err(|e|format!("{e:?}"))?;
                                // A stale request must fail closed without
                                // consuming a valid new attempt.
                                view.create(&binding.test_request_path(),b"foreign receipt",0,0o600,false)
                                    .map_err(|e|format!("{e:?}"))?;
                                binding
                            };
                            let before=disk_hash()?;
                            let serial=dir.join("boot-v12-ota-guest-trial-stale-request.log");
                            let guest=launch_disk(&expanded,&serial,"OVMF_VARS-v12-ota-guest-tagged-trial-stale-request.fd")?;
                            esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
                            drop(guest);
                            if disk_hash()?!=before {return Err("foreign trial request changed disk".into());}
                            {
                                let file=std::fs::OpenOptions::new().read(true).write(true)
                                    .open(&expanded).map_err(|e|e.to_string())?;
                                let mut editor=sosofs::migration::OfflineV12::open(CandidateRoot{
                                    file,offset,blocks:length/BLOCK_SIZE as u64,writable:true,
                                },sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
                                let mut view=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
                                view.replace_or_create_regular(&binding.test_request_path(),binding.receipt(),0,0o600)
                                    .map_err(|e|format!("{e:?}"))?;
                            }
                            let outside=crate::ota_image::guest_fixture_outside_root(&expanded)?;
                            let serial=dir.join("boot-v12-ota-guest-trial-consume.log");
                            let guest=launch_disk(&expanded,&serial,"OVMF_VARS-v12-ota-guest-tagged-trial-consume.fd")?;
                            esperar_en_fichero(&serial,"V12_OTA_TEST_TRIAL_RECEIPT_CONSUMED_NO_LAUNCH",Duration::from_secs(240))?;
                            esperar_en_fichero(&serial,"V12_OTA_ROOT_QUARANTINED",Duration::from_secs(240))?;
                            esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
                            drop(guest);
                            if crate::ota_image::guest_fixture_outside_root(&expanded)?!=outside
                                || check_root(payload,TxnState::Probando)?!=original {
                                return Err("receipt changed active content or neighboring partitions".into());
                            }
                            {
                                let file=std::fs::File::open(&expanded).map_err(|e|e.to_string())?;
                                let mut editor=sosofs::migration::OfflineV12::open(CandidateRoot{
                                    file,offset,blocks:length/BLOCK_SIZE as u64,writable:false,
                                },sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
                                let mut view=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
                                if view.ota_history_read(&binding.path(),MAX_RECEIPT).map_err(|e|format!("{e:?}"))?.as_deref()!=Some(binding.receipt()) {
                                    return Err("missing or wrong durable trial receipt".into());
                                }
                            }
                            let before=disk_hash()?;
                            let serial=dir.join("boot-v12-ota-guest-trial-consumed-reboot.log");
                            let guest=launch_disk(&expanded,&serial,"OVMF_VARS-v12-ota-guest-tagged-trial-consumed-reboot.fd")?;
                            esperar_en_fichero(&serial,"V12_OTA_TEST_TRIAL_ALREADY_CONSUMED",Duration::from_secs(240))?;
                            esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
                            drop(guest);
                            let log=std::fs::read_to_string(&serial).map_err(|e|e.to_string())?;
                            if disk_hash()?!=before || log.contains("V12_ROOT_TEST_INIT_STARTED")
                                || log.contains("V12_OTA_TEST_TRIAL_RECEIPT_CONSUMED_NO_LAUNCH") {
                                return Err("consumed trial was repeated or admitted init".into());
                            }
                        }
                    }
                    // A distinct boot may now close the reverted journal.
                    let mut expected=rec.clone();expected.seq+=1;expected.decision=Decision::Revertido;
                    let outside=crate::ota_image::guest_fixture_neighbor_digest(&expanded,expected.ranura())?;
                    let serial=dir.join("boot-v12-ota-guest-root-close.log");
                    let guest=launch_disk(&expanded,&serial,"OVMF_VARS-v12-ota-guest-tagged-root-close.fd")?;
                    esperar_en_fichero(&serial,"V12_OTA_TEST_PUBLISHED_REBOOT_REQUIRED",Duration::from_secs(240))?;
                    esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
                    drop(guest);
                    let actual=crate::fat32_write::read_root_file(&expanded,first,b"SOSOTXN BIN")?;
                    if BootRecord::pick_layout(BootLayout::Native,&actual).map_err(|e|format!("{e:?}"))?!=expected
                        || crate::ota_image::guest_fixture_neighbor_digest(&expanded,expected.ranura())?!=outside {
                        return Err("guest root reversal closure changed unexpected bytes".into());
                    }
                }
                for reverse in [false,true] {
                    let rec=write_journal(false,false,false,reverse)?;
                    let label=if reverse {"revert"} else {"confirm"};
                    let mut expected=rec.clone();
                    expected.seq+=1;
                    expected.decision=if reverse {Decision::Revertido} else {Decision::Confirmado};
                    install_record(&rec)?;
                    // Test both halves of the disposable selector independently.
                    for (correct,tagged,case) in [(false,true,"wrong-marker"),(true,false,"wrong-controller")] {
                        set_marker(correct)?;
                        let before=disk_hash()?;
                        let serial=dir.join(format!("boot-v12-ota-guest-{label}-{case}.log"));
                        let name=format!("OVMF_VARS-v12-ota-guest-{}{label}-{case}.fd",
                            if tagged {"tagged-"} else {""});
                        let guest=launch_disk(&expanded,&serial,&name)?;
                        esperar_en_fichero(&serial,"V12_OTA_TERMINAL_REHEARSED: no write authorized",Duration::from_secs(240))?;
                        esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
                        drop(guest);
                        if disk_hash()?!=before {return Err(format!("unselected guest wrote: {case}"));}
                    }
                    set_marker(true)?;
                    let outside=crate::ota_image::guest_fixture_neighbor_digest(&expanded,expected.ranura())?;
                    let serial=dir.join(format!("boot-v12-ota-guest-{label}.log"));
                    let guest=launch_disk(&expanded,&serial,&format!("OVMF_VARS-v12-ota-guest-tagged-{label}.fd"))?;
                    esperar_en_fichero(&serial,"V12_OTA_TEST_PUBLISHED_REBOOT_REQUIRED",Duration::from_secs(240))?;
                    esperar_en_fichero(&serial,"V12_OTA_ROOT_QUARANTINED",Duration::from_secs(240))?;
                    esperar_en_fichero(&serial,"V12_ROOT_INIT_BLOCKED",Duration::from_secs(240))?;
                    drop(guest);
                    let actual=crate::fat32_write::read_root_file(&expanded,first,b"SOSOTXN BIN")?;
                    if BootRecord::pick_layout(BootLayout::Native,&actual).map_err(|e|format!("{e:?}"))?!=expected
                        || crate::ota_image::guest_fixture_neighbor_digest(&expanded,expected.ranura())?!=outside {
                        return Err(format!("guest publication wrong decision or collateral write: {label}"));
                    }
                    let before=esp_hash()?;
                    let serial=dir.join(format!("boot-v12-ota-guest-{label}-reboot.log"));
                    let guest=launch_disk(&expanded,&serial,&format!("OVMF_VARS-v12-ota-guest-tagged-{label}-reboot.fd"))?;
                    esperar_en_fichero(&serial,"V12_OTA_KERNEL_BACKUP_CERTIFIED",Duration::from_secs(240))?;
                    esperar_en_fichero(&serial,"V12_OTA_HISTORY_CERTIFIED",Duration::from_secs(240))?;
                    esperar_en_fichero(&serial,"V12_CANDIDATE_SHELL_READY",Duration::from_secs(240))?;
                    drop(guest);
                    let log=std::fs::read_to_string(&serial).map_err(|e|e.to_string())?;
                    if log.contains("V12_OTA_TEST_PUBLISHED_REBOOT_REQUIRED") || esp_hash()?!=before {
                        return Err(format!("guest repeated publication during reboot: {label}"));
                    }
                }
            }

            if guest_write {
                println!("A2 kernel-pair fixture: verifying generation B and retained generation A.");
                let set_marker=|correct:bool|->Result<(),String> {
                    let file=std::fs::OpenOptions::new().read(true).write(true)
                        .open(&expanded).map_err(|e|e.to_string())?;
                    let mut editor=sosofs::migration::OfflineV12::open(CandidateRoot{
                        file,offset,blocks:length/BLOCK_SIZE as u64,writable:true,
                    },sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
                    let mut view=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
                    use soso_update_core::txn::native_publish::guest_fixture;
                    let selected=if correct {id} else {TxnId::from_manifest(b"wrong fixture")};
                    let body=guest_fixture::marker(&guid,selected);
                    let path=format!("/{}",guest_fixture::ROOT_MARKER);
                    view.replace_or_create_regular(&path,body.as_bytes(),0,0o600)
                        .map_err(|e|format!("{e:?}"))
                };
            // Full disposable-ESP kernel-pair rehearsal. The B image is
            // deliberately a different ELF; the failed first trial must
            // cause the next shim boot to restore the retained A kernel.
            let boot_a=dir.join("soso-uefi.img");
            let _=std::fs::remove_file(&boot_a);
            crate::copy_sparse(&boot,&boot_a);
            crate::ota_image::install_a1_fixture_boot(&expanded,&boot_a,&crate::version::read_version(root))?;
            let mut features_b=features.clone();
            features_b.push("v12-test-ota-kernel-generation-b");
            let boot_b=crate::build_image_with_extra_features(
                &crate::drivers::profile_from_env_or_args(),false,&features_b);
            let boot_b_esp=crate::package_live::partition_range(&boot_b,1)
                .ok_or("A2 QEMU generation-B image has no ESP")?.0;
            let kernel_b_name=crate::fat32_write::find_root_kernel_name(&boot_b,boot_b_esp)?;
            let kernel_b=crate::fat32_write::read_root_file(&boot_b,boot_b_esp,&kernel_b_name)?;
            let (kernel_a,kernel_b,_,_)=prepare_a2_kernel_pair_fixture(&expanded,&boot_a,first,&kernel_b,id)?;
            set_marker(true)?;
            println!("A2 QEMU: booting generation B with deliberately unauthenticated history; expect root quarantine.");
            let serial_b=dir.join("boot-v12-a2-kernel-b.log");
            let guest=launch_a2_kernel_pair_direct(&expanded,&boot_a,&serial_b,
                "OVMF_VARS-v12-a2-kernel-b.fd")?;
            esperar_en_fichero(&serial_b,"V12_A2_TEST_KERNEL_B",Duration::from_secs(240))?;
            esperar_en_fichero(&serial_b,"V12_OTA_A2_HISTORY_REJECTED",Duration::from_secs(240))?;
            esperar_en_fichero(&serial_b,"V12_OTA_ROOT_QUARANTINED",Duration::from_secs(240))?;
            drop(guest);
            verify_a2_kernel_pair_fixture(&expanded,first,&kernel_b,&kernel_a,&kernel_b,&kernel_a,
                soso_update_core::txn::kernel_pair::Phase::Installed,
                soso_update_core::txn::bootrec::Decision::Armado)?;
            println!("A2 QEMU: B is installed and A is retained; rebooting to exercise failed-trial rollback.");
            let serial_a=dir.join("boot-v12-a2-kernel-a-restored.log");
            let guest=launch_a2_kernel_pair_direct(&expanded,&boot_a,&serial_a,
                "OVMF_VARS-v12-a2-kernel-a-restored.fd")?;
            esperar_en_fichero(&serial_a,"V12_A2_TEST_KERNEL_A",Duration::from_secs(240))?;
            esperar_en_fichero(&serial_a,"V12_OTA_A2_HISTORY_REJECTED",Duration::from_secs(240))?;
            esperar_en_fichero(&serial_a,"V12_OTA_ROOT_QUARANTINED",Duration::from_secs(240))?;
            drop(guest);
            verify_a2_kernel_pair_fixture(&expanded,first,&kernel_a,&kernel_a,&kernel_b,&kernel_a,
                soso_update_core::txn::kernel_pair::Phase::Restored,
                soso_update_core::txn::bootrec::Decision::Revertir)?;
            println!("A2 QEMU: generation A restored from the retained backup; rootfs remained quarantined.");
            // Restore the ordinary A build for subsequent install checks.
            // Rebuild A through cargo instead of writing A's bytes over its
            // output: cargo's fingerprint would still say B is fresh, and the
            // next generation-B build would package A without relinking.
            let _=crate::build_image_with_extra_features(
                &crate::drivers::profile_from_env_or_args(),false,&features);
            let _=std::fs::remove_file(&boot);
            crate::copy_sparse(&boot_a,&boot);
            let _=std::fs::remove_file(&boot_a);
            println!("A2 QEMU kernel-pair install, failed trial and retained-kernel rollback OK");
            }
            // Exercise the real updater and kernel path twice on fresh copies:
            // a successful PID-1 confirmation, then a rejected health gate
            // that must restore both the retained kernel and rootfs.
            if guest_write {
                println!("A2 end-to-end: starting independent confirmation and failed-health rollback release lifecycles.");
                let a2_boot_source=dir.join("soso-uefi-a2-kernel-a.img");
                crate::copy_sparse(&boot,&a2_boot_source);
                run_native_a2_qemu_lifecycle(root,dir,&candidate,&a2_boot_source,&features,"confirm",false)?;
                run_native_a2_qemu_lifecycle(root,dir,&candidate,&a2_boot_source,&features,"rollback",true)?;
                let _=std::fs::remove_file(&boot);
                crate::copy_sparse(&a2_boot_source,&boot);
                std::fs::remove_file(&a2_boot_source).map_err(|e|e.to_string())?;
            }
        }
        std::fs::remove_file(&expanded).map_err(|e|e.to_string())?;
        compare_neighbours()?;
    }
    if let Some((name,expected)) = desktop_libs.iter().next() {
        let path=format!("/lib/{name}");
        // Modify only a dependency, not the pinned main executable. Keep
        // all filesystem checksums valid and restore the original size
        // after the negative boot before testing main ELF tampering.
        let edit_dso=|restore:Option<u64>| -> Result<u64,String> {
            let file=std::fs::OpenOptions::new().read(true).write(true)
                .open(&candidate).map_err(|e|e.to_string())?;
            let mut editor=sosofs::migration::OfflineV12::open(CandidateRoot{
                file,offset,blocks:length/BLOCK_SIZE as u64,writable:true,
            },sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
            let mut view=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o022);
            let mut dso=view.open_file(&path,sosofs::permissions::FileAccess::ReadWriteAppend)
                .map_err(|e|format!("open DSO fixture: {e:?}"))?;
            let size=dso.metadata().map_err(|e|format!("{e:?}"))?.1.size.get();
            if let Some(original)=restore {
                if original.checked_add(1)!=Some(size) {return Err("unexpected DSO fixture size".into());}
                dso.truncate(original,0).map_err(|e|format!("restore DSO fixture: {e:?}"))?;
                drop(dso);
                let bytes=view.read(&path).map_err(|e|format!("{e:?}"))?;
                if soso_update_core::hex_sha256(&bytes)!=*expected {
                    return Err("DSO fixture restoration digest mismatch".into());
                }
            } else {
                dso.append(b"\x00",0).map_err(|e|format!("alter DSO fixture: {e:?}"))?;
                drop(dso);
            }
            drop(view);
            let report=editor.verify_integrity(sosofs::migration::OFFLINE_LIMIT)
                .map_err(|e|format!("DSO fixture integrity: {e:?}"))?;
            if report.unreferenced_blocks!=0 {return Err("DSO fixture leaked allocations".into());}
            Ok(size)
        };
        let original=edit_dso(None)?;
        let reject=dir.join("boot-v12-desktop-tampered-dso.log");
        let guest=launch(&reject,"OVMF_VARS-v12-desktop-tampered-dso.fd")?;
        esperar_en_fichero(&reject,"V12_DESKTOP_TEST_DSO_REJECTED",Duration::from_secs(240))?;
        esperar_en_fichero(&reject,"V12_CANDIDATE_SHELL_READY",Duration::from_secs(240))?;
        let (code,out)=crate::test::ssh_exec(&key,SSH_PORT,
            "/bin/socker-prueba v12-candidate-credentials",b"",Duration::from_secs(60))?;
        drop(guest);
        let log=std::fs::read_to_string(&reject).map_err(|e|e.to_string())?;
        if code!=0 || !String::from_utf8_lossy(&out).lines()
            .any(|l|l.trim()=="V12_CANDIDATE_CREDENTIALS_OK")
            || !log.contains(&format!("V12_DESKTOP_TEST_REJECTED {}",-soso_abi::EACCES))
            || log.contains("V12_DESKTOP_TEST_DIGEST_MISMATCH")
            || log.contains("V12_DESKTOP_TEST_STARTED")
            || log.contains("V12_DESKTOP_TEST_FRAME_PRESENTED") {
            return Err("altered DSO was not rejected cleanly".into());
        }
        edit_dso(Some(original))?;
        compare_neighbours()?;
    } else if desktop {
        println!("desktop WM is self-contained: no native DSO tampering fixture");
    }
    if desktop {
        // Change just one byte via a normal CoW transaction, with valid
        // filesystem CRCs, after the positive run. Appending a byte leaves
        // the ELF headers and executable permissions intact.
        {
            let file=std::fs::OpenOptions::new().read(true).write(true)
                .open(&candidate).map_err(|e|e.to_string())?;
            let mut editor=sosofs::migration::OfflineV12::open(CandidateRoot{
                file,offset,blocks:length/BLOCK_SIZE as u64,writable:true,
            },sosofs::migration::OFFLINE_LIMIT).map_err(|e|format!("{e:?}"))?;
            let mut view=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o022);
            let mut wm=view.open_file("/bin/soso-wm",sosofs::permissions::FileAccess::ReadWriteAppend)
                .map_err(|e|format!("open WM for negative fixture: {e:?}"))?;
            wm.append(b"\x00",0).map_err(|e|format!("alter WM fixture: {e:?}"))?;
            drop(wm); drop(view);
            let report=editor.verify_integrity(sosofs::migration::OFFLINE_LIMIT)
                .map_err(|e|format!("altered WM fixture integrity: {e:?}"))?;
            if report.unreferenced_blocks!=0 {return Err("altered WM fixture leaked allocations".into());}
        }
        let reject=dir.join("boot-v12-desktop-tampered.log");
        let guest=launch(&reject,"OVMF_VARS-v12-desktop-tampered.fd")?;
        esperar_en_fichero(&reject,"V12_DESKTOP_TEST_DIGEST_MISMATCH",Duration::from_secs(240))?;
        esperar_en_fichero(&reject,"V12_CANDIDATE_SHELL_READY",Duration::from_secs(240))?;
        let (code,out)=crate::test::ssh_exec(&key,SSH_PORT,
            "/bin/socker-prueba v12-candidate-credentials",b"",Duration::from_secs(60))?;
        drop(guest);
        let log=std::fs::read_to_string(&reject).map_err(|e|e.to_string())?;
        if code!=0 || !String::from_utf8_lossy(&out).lines()
            .any(|l|l.trim()=="V12_CANDIDATE_CREDENTIALS_OK")
            || !log.contains(&format!("V12_DESKTOP_TEST_REJECTED {}",-soso_abi::EACCES))
            || log.contains("V12_DESKTOP_TEST_STARTED")
            || log.contains("V12_DESKTOP_TEST_FRAME_PRESENTED")
            || log.contains("soso-wm: fotograma OK") {
            return Err("altered WM was not rejected cleanly".into());
        }
        compare_neighbours()?;
    }
    // A pending legacy resize must not grant the installed root capability.
    // Use this same disposable copy, after the positive and negative checks.
    let esp=gpt_part_lba(&candidate,1).ok_or("missing ESP for resize rejection")?;
    let mut journal=vec![0u8;4096];
    let mut sector=[0u8;512];
    soso_resize_core::Journal{phase:soso_resize_core::JOURNAL_INTENT,
        delta_sectors:8,slide_done:0}.encode(&mut sector);
    journal[..512].copy_from_slice(&sector);
    crate::fat32_write::overwrite_in_dir(&candidate,esp,&[],b"SOSORES TXT",&journal)
        .map_err(|e|format!("prepare pending resize: {e}"))?;
    let headers=leer_en(&candidate,offset,2*BLOCK_SIZE)?;
    let reject=dir.join("boot-v12-installed-pending-resize.log");
    let guest=launch(&reject,"OVMF_VARS-v12-installed-reject.fd")?;
    esperar_en_fichero(&reject,"V12_INSTALLED_ADMISSION_REJECTED: resize journal",Duration::from_secs(240))?;
    drop(guest);
    let log=std::fs::read_to_string(&reject).map_err(|e|e.to_string())?;
    if log.contains("V12_ROOT_CANDIDATE_WRITE") || log.contains("V12_MODELS_RO_MOUNTED") || log.contains("fs: sosofs live (generación")
        || leer_en(&candidate,offset,2*BLOCK_SIZE)?!=headers {
        return Err("pending resize allowed root activation or changed superblocks".into());
    }
    std::fs::remove_file(&candidate).map_err(|e|e.to_string())?;
    if a1 { std::fs::remove_file(&prepared).map_err(|e|e.to_string())?; }
    println!("installed v12: native write, offline CRC, partition bounds and pending-resize rejection OK");
    Ok(())
}

fn comprobar_migracion_gpt(root: &Path, dir: &Path, target: &Path, test_v12: bool) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom};
    let copy = dir.join("nvme-v12-migration.img");
    let backup = dir.join("nvme-v11-root.img");
    crate::copy_sparse(target, &copy);
    let (first, last) = crate::package_live::partition_range(&copy, 2)
        .ok_or("no root partition in installed image")?;
    let offset = first.checked_mul(512).ok_or("partition offset overflow")?;
    let len = last.checked_sub(first).and_then(|n| n.checked_add(1))
        .and_then(|n| n.checked_mul(512)).ok_or("partition length overflow")?;
    let mut source = std::fs::File::open(&copy).map_err(|e| e.to_string())?;
    source.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
    let mut out = std::fs::File::create(&backup).map_err(|e| e.to_string())?;
    if std::io::copy(&mut (&mut source).take(len), &mut out).map_err(|e| e.to_string())? != len {
        return Err("short root backup".into());
    }
    out.sync_all().map_err(|e| e.to_string())?;
    drop(out);
    drop(source);
    let cli = |args: &[&str]| -> Result<(), String> {
        let status = Command::new("cargo").current_dir(root)
            .args(["run", "-p", "sosofs", "--features", "std", "--example", "migrate", "--", "--partition", "2"])
            .args(args).status().map_err(|e| e.to_string())?;
        if status.success() { Ok(()) } else { Err(format!("migration CLI {args:?}: {status}")) }
    };
    let disk = copy.to_str().ok_or("invalid disk path")?;
    let saved = backup.to_str().ok_or("invalid backup path")?;
    cli(&["--in-place", disk, saved, "--production-policy", "--offline"])?;
    cli(&["--verify", saved, disk])?;
    cli(&["--fsck-v12", disk])?;
    if test_v12 {
        comprobar_arranque_v12(root,dir,&copy)?;
    }
    cli(&["--recover", disk, saved, "--offline"])?;
    // Recovery restores both headers and every block the v11 generation
    // uses; free blocks keep what the migration staged there. Outside the
    // root every byte must match.
    let outside = |a: &Path, b: &Path, from: u64, to: u64| -> Result<bool, String> {
        let mut fa = std::fs::File::open(a).map_err(|e| e.to_string())?;
        let mut fb = std::fs::File::open(b).map_err(|e| e.to_string())?;
        let (mut x, mut y) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
        let mut at = from;
        while at < to {
            let n = (to - at).min(1 << 20) as usize;
            fa.seek(SeekFrom::Start(at)).and_then(|_| fa.read_exact(&mut x[..n])).map_err(|e| e.to_string())?;
            fb.seek(SeekFrom::Start(at)).and_then(|_| fb.read_exact(&mut y[..n])).map_err(|e| e.to_string())?;
            if x[..n] != y[..n] { return Ok(false); }
            at += n as u64;
        }
        Ok(true)
    };
    let total = std::fs::metadata(target).map_err(|e| e.to_string())?.len();
    if !outside(target, &copy, 0, offset)? || !outside(target, &copy, offset + len, total)? {
        return Err("recovery changed bytes outside the root partition".into());
    }
    let mut saved_root = std::fs::File::open(&backup).map_err(|e| e.to_string())?;
    let mut restored = std::fs::File::open(&copy).map_err(|e| e.to_string())?;
    let mut block = |f: &mut std::fs::File, base: u64, n: u64| -> Result<Vec<u8>, String> {
        let mut b = vec![0u8; 4096];
        f.seek(SeekFrom::Start(base + n * 4096)).and_then(|_| f.read_exact(&mut b)).map_err(|e| e.to_string())?;
        Ok(b)
    };
    let headers = [block(&mut saved_root, 0, 0)?, block(&mut saved_root, 0, 1)?];
    for slot in 0..2u64 {
        if block(&mut restored, offset, slot)? != headers[slot as usize] {
            return Err("recovered root header differs from the backup".into());
        }
    }
    // Latest v11 header: generation at 12, bitmap start at 36, blocks at 44.
    let num = |h: &[u8], at: usize, n: usize| h[at..at + n].iter().rev().fold(0u64, |v, b| v << 8 | *b as u64);
    let latest = headers.iter().max_by_key(|h| num(h, 12, 8)).unwrap();
    let (bitmap_start, bitmap_blocks) = (num(latest, 36, 8), num(latest, 44, 4));
    let mut used = 0u64;
    for i in 0..bitmap_blocks {
        let map = block(&mut saved_root, 0, bitmap_start + i)?;
        for (byte_i, byte) in map.iter().enumerate() {
            for bit in 0..8 {
                if byte >> bit & 1 == 0 { continue; }
                let n = (i * 4096 + byte_i as u64) * 8 + bit;
                if block(&mut restored, offset, n)? != block(&mut saved_root, 0, n)? {
                    return Err(format!("recovered root block {n} differs from the backup"));
                }
                used += 1;
            }
        }
    }
    if used == 0 { return Err("backup bitmap marks no block in use".into()); }
    std::fs::remove_file(&copy).map_err(|e| e.to_string())?;
    std::fs::remove_file(&backup).map_err(|e| e.to_string())?;
    Ok(())
}



struct A2Root {
    file: std::fs::File,
    offset: u64,
    blocks: u64,
    writable: bool,
}
impl A2Root {
    fn open(image:&Path,writable:bool)->Result<Self,String> {
        let (first,last)=crate::package_live::partition_range(image,2)
            .ok_or("A2 image has no root partition")?;
        let offset=first.checked_mul(512).ok_or("A2 root offset overflow")?;
        let length=last.checked_sub(first).and_then(|n|n.checked_add(1))
            .and_then(|n|n.checked_mul(512)).ok_or("A2 root length overflow")?;
        if offset%block_dev::BLOCK_SIZE as u64!=0 || length%block_dev::BLOCK_SIZE as u64!=0 {
            return Err("A2 root is not block aligned".into());
        }
        let file=(if writable {
            std::fs::OpenOptions::new().read(true).write(true).open(image)
        } else { std::fs::File::open(image) }).map_err(|e|e.to_string())?;
        Ok(Self{file,offset,blocks:length/block_dev::BLOCK_SIZE as u64,writable})
    }
    fn position(&self,b:u64)->Result<u64,block_dev::BlockError> {
        if b>=self.blocks {return Err(block_dev::BlockError::OutOfRange);}
        b.checked_mul(block_dev::BLOCK_SIZE as u64).and_then(|n|self.offset.checked_add(n))
            .ok_or(block_dev::BlockError::OutOfRange)
    }
}
impl block_dev::BlockDevice for A2Root {
    fn block_count(&self)->u64 {self.blocks}
    fn read_block(&mut self,b:u64,out:&mut block_dev::Block)->Result<(),block_dev::BlockError> {
        use std::io::{Read,Seek,SeekFrom};
        let at=self.position(b)?;
        self.file.seek(SeekFrom::Start(at)).and_then(|_|self.file.read_exact(out))
            .map_err(|_|block_dev::BlockError::Io)
    }
    fn write_block(&mut self,b:u64,data:&block_dev::Block)->Result<(),block_dev::BlockError> {
        use std::io::{Seek,SeekFrom,Write};
        if !self.writable {return Err(block_dev::BlockError::Io);}
        let at=self.position(b)?;
        self.file.seek(SeekFrom::Start(at)).and_then(|_|self.file.write_all(data))
            .map_err(|_|block_dev::BlockError::Io)
    }
    fn flush(&mut self)->Result<(),block_dev::BlockError> {
        if !self.writable {return Err(block_dev::BlockError::Io);}
        self.file.sync_all().map_err(|_|block_dev::BlockError::Io)
    }
}

#[derive(Clone,Debug,PartialEq,Eq)]
struct A2DiskGuard {
    esp:(u64,u64),
    root:(u64,u64),
    outside:Vec<(u64,u64,String)>,
}

fn a2_hash_disk_range(image:&Path,start:u64,len:u64)->Result<String,String> {
    let file=std::fs::File::open(image).map_err(|e|e.to_string())?;
    crate::ota_image::hash_sparse_range(&file,start,len)
}

fn a2_partition_bytes(image:&Path,index:u32)->Result<(u64,u64),String> {
    let (first,last)=crate::package_live::partition_range(image,index)
        .ok_or_else(||format!("A2 disk is missing partition {index}"))?;
    let start=first.checked_mul(512).ok_or("A2 partition offset overflow")?;
    let len=last.checked_sub(first).and_then(|n|n.checked_add(1))
        .and_then(|n|n.checked_mul(512)).ok_or("A2 partition length overflow")?;
    Ok((start,len))
}

fn a2_disk_guard(image:&Path)->Result<A2DiskGuard,String> {
    let disk_len=std::fs::metadata(image).map_err(|e|e.to_string())?.len();
    let esp=a2_partition_bytes(image,1)?;
    let root=a2_partition_bytes(image,2)?;
    // Hash every byte outside the two authorized OTA partitions, including
    // GPT headers, unallocated gaps and any additional partition. Guarding
    // only GPT + partition numbers 3..8 missed arbitrary gaps between them.
    let mut targets=vec![esp,root];
    targets.sort_by_key(|range|range.0);
    let mut cursor=0u64;
    let mut outside=Vec::new();
    for (start,len) in targets {
        let end=start.checked_add(len).ok_or("A2 target partition range overflow")?;
        if len==0 || start<cursor || end>disk_len {
            return Err("A2 ESP/root ranges overlap or exceed the disk image".into());
        }
        if start>cursor {
            let gap=start-cursor;
            outside.push((cursor,gap,a2_hash_disk_range(image,cursor,gap)?));
        }
        cursor=end;
    }
    if cursor<disk_len {
        let len=disk_len-cursor;
        outside.push((cursor,len,a2_hash_disk_range(image,cursor,len)?));
    }
    if outside.is_empty() {
        return Err("A2 disk guard has no bytes outside ESP/root".into());
    }
    Ok(A2DiskGuard{esp,root,outside})
}

fn a2_verify_disk_guard(image:&Path,expected:&A2DiskGuard)->Result<(),String> {
    let actual=a2_disk_guard(image)?;
    if actual!=*expected {
        return Err("A2 OTA modified GPT or a partition outside ESP/rootfs".into());
    }
    Ok(())
}

/// Guest path of the local A2 release, placed offline in the v12 root.
const A2_RELEASE_DIR: &str = "/tmp/a2-release";

/// Managed file replaced by the A2 release, bigger than the old 64 MiB
/// whole-image cap: real releases ship bin/rustc (232 MB).
const A2_BIG_PATH: &str = "bin/0-a2-ota-big";
const A2_BIG_SIZE: usize = 68*1024*1024+123;
/// Publishing that file takes about a minute with KVM; CI emulates the CPU.
const A2_APPLY_LIMIT: Duration = Duration::from_secs(900);

/// Different at every block, and between the two generations.
fn a2_big_file(new:bool)->Vec<u8> {
    let seed=if new {0x9e37_79b9u32} else {0x85eb_ca6b};
    (0..A2_BIG_SIZE as u32).map(|i|((i/61).wrapping_mul(seed)>>13) as u8 ^ i as u8).collect()
}

fn a2_active_stat<D:block_dev::BlockDevice>(view:&mut sosofs::permissions::AuthorizedV12<'_,'_,D>,path:&str)
    ->Result<Option<(soso_update_core::txn::journal::Contenido,soso_update_core::txn::metadata::FileMetadata)>,String> {
    let mut m=soso_update_core::txn::journal::Medidor::default();
    let stat=view.ota_active_file_stream(path,u64::MAX,&mut |c|m.tramo(c))
        .map_err(|e|format!("measure active {path}: {e:?}"))?;
    Ok(stat.map(|s|(m.fin(),soso_update_core::txn::metadata::FileMetadata{uid:s.permissions.uid,
        gid:s.permissions.gid,mode:s.permissions.mode,mtime:s.mtime})))
}

struct A2LocalRelease {
    marker: Vec<u8>,
    /// Marker of the release this one replaces, which a rollback brings back.
    marker_old: Option<Vec<u8>>,
    release_old: Vec<u8>,
    /// Whether this release puts the big test file in its new contents.
    big_new: bool,
    release_old_metadata: soso_update_core::txn::metadata::FileMetadata,
    kernel_old_hash: String,
    kernel_new_hash: String,
    version_old: String,
    version_new: String,
    id: soso_update_core::txn::TxnId,
}

/// `previous` is the A2 release installed right now, if any: the new one then
/// replaces its marker and big file instead of introducing them.
fn build_a2_local_release(root:&Path,image:&Path,kernel_old:&[u8],kernel_new:&[u8],label:&str,
    previous:&[&A2LocalRelease])
    ->Result<A2LocalRelease,String> {
    use soso_update_core::{
        compat::{Compat,FS_FORMATO,RECUPERADOR_VERSION,SHIM_VERSION},
        hash::hex_sha256,
        manifest::{FileEntry,Manifest},
        pack::pack_rootfs_con,
        semver,
        txn::{TxnId,metadata::{FileMetadata,release::ReleaseMetadata},native_publish::guest_fixture},
    };
    if kernel_old.is_empty() || kernel_new.is_empty() || kernel_new.len()>soso_update_core::UPD_KERNEL_SLOT_SIZE {
        return Err("A2 test kernel is empty or exceeds its slot".into());
    }
    let mut editor=sosofs::migration::OfflineV12::open(
        A2Root::open(image,true)?,sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e|format!("open A2 release root: {e:?}"))?;
    let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
    let mut view=editor.authorized(identity,0o077);
    let release_image=view.ota_active_file_image("etc/soso-release",4096)
        .map_err(|e|format!("read active release identity: {e:?}"))?
        .ok_or("active release identity is missing")?;
    let release_raw=release_image.data.clone();
    let release_old_metadata=FileMetadata{
        uid:release_image.permissions.uid,gid:release_image.permissions.gid,
        mode:release_image.permissions.mode,mtime:release_image.mtime,
    };
    let release_text=core::str::from_utf8(&release_raw).map_err(|_|"active release identity is not UTF-8")?;
    let version_old=release_text.lines().find_map(|line|line.strip_prefix("version="))
        .ok_or("active release identity has no version")?.to_owned();
    let measured_old_kernel_hash=hex_sha256(kernel_old);
    let kernel_old_hash=match release_text.lines().find_map(|line|line.strip_prefix("kernel=")) {
        Some(declared) if declared==measured_old_kernel_hash=>declared.to_owned(),
        Some(_)=>return Err("active release identity kernel hash differs from measured kernel A".into()),
        None=>measured_old_kernel_hash,
    };
    let old=semver::parse(&version_old).ok_or("active release version is invalid")?;
    let patch=old.patch.checked_add(1).ok_or("active release patch version overflow")?;
    let version_new=format!("{}.{}.{}",old.major,old.minor,patch);
    if version_new==version_old {
        return Err("A2 QEMU fixture requires two distinct release versions".into());
    }

    let (mut pack,mut files)=pack_rootfs_con(&root.join("rootfs"),|path|path!="bin/soso-update")
        .map_err(|e|format!("pack A2 target rootfs: {e}"))?;
    let marker_path="bin/0-a2-ota-e2e";
    if files.iter().any(|entry|entry.path==marker_path)
        || view.ota_active_file_image(marker_path,4096)
            .map_err(|e|format!("inspect active A2 marker: {e:?}"))?.map(|i|i.data)
            !=previous.last().map(|p|p.marker.clone()) {
        return Err("unexpected A2 test marker in the release or active root".into());
    }
    let model_path="bin/v12-linux-models";
    let model=view.ota_active_file_image(model_path,usize::MAX)
        .map_err(|e|format!("read installed Linux fixture: {e:?}"))?
        .ok_or("installed Linux fixture is missing from A2 root")?;
    if let Some(entry)=files.iter().find(|entry|entry.path==model_path) {
        let start=usize::try_from(entry.offset).map_err(|_|"model pack offset overflow")?;
        let end=start.checked_add(model.data.len()).ok_or("model pack range overflow")?;
        if end>pack.len() || &pack[start..end]!=model.data.as_slice()
            || entry.hash_hex!=hex_sha256(&model.data) {
            return Err("rootfs pack model fixture differs from the installed candidate".into());
        }
    } else {
        let offset=pack.len() as u64;
        let size=model.data.len() as u64;
        let hash_hex=hex_sha256(&model.data);
        pack.extend_from_slice(&model.data);
        files.push(FileEntry{path:model_path.into(),offset,size,hash_hex});
    }
    let marker=format!("SosoFS v12 A2 OTA end-to-end fixture: {label}\n").into_bytes();
    let marker_offset=pack.len() as u64;
    let marker_size=marker.len() as u64;
    let marker_hash=hex_sha256(&marker);
    pack.extend_from_slice(&marker);
    files.push(FileEntry{path:marker_path.into(),offset:marker_offset,size:marker_size,hash_hex:marker_hash});
    if files.iter().any(|entry|entry.path==A2_BIG_PATH)
        || a2_active_stat(&mut view,A2_BIG_PATH)?.is_some()!=!previous.is_empty() {
        return Err("unexpected A2 big test file in the release or active root".into());
    }
    if previous.is_empty() {
        view.replace_or_create_regular(&format!("/{A2_BIG_PATH}"),&a2_big_file(false),7,0o755)
            .map_err(|e|format!("install previous A2 big file: {e:?}"))?;
        // Creation drops the execute bits and applies the umask: set the mode
        // the rollback must bring back, distinct from the one it publishes.
        view.chmod(&format!("/{A2_BIG_PATH}"),0o755)
            .map_err(|e|format!("set previous A2 big file mode: {e:?}"))?;
    }
    let big_new=previous.len()%2==0;
    let big=a2_big_file(big_new);
    files.push(FileEntry{path:A2_BIG_PATH.into(),offset:pack.len() as u64,size:big.len() as u64,
        hash_hex:hex_sha256(&big)});
    pack.extend_from_slice(&big);
    drop(big);
    if !soso_update_core::es_administrada(marker_path) || !soso_update_core::es_administrada(A2_BIG_PATH) {
        return Err("A2 test marker path is not in the native managed inventory".into());
    }

    let kernel_hash=hex_sha256(kernel_new);
    let kernel_new_hash=kernel_hash.clone();
    if kernel_new_hash==kernel_old_hash {
        return Err("A2 QEMU fixture requires two distinct kernel identities".into());
    }
    let manifest=Manifest{
        version:semver::parse(&version_new).ok_or("generated A2 version is invalid")?,
        version_raw:version_new.clone(),
        build:format!("a2-qemu-{label}"),
        fecha:crate::version::build_date(),
        kernel_hash,
        kernel_size:kernel_new.len() as u64,
        pack_hash:hex_sha256(&pack),
        pack_size:pack.len() as u64,
        compat:Some(Compat{
            arch:"x86_64".into(),perfil:"a2-qemu-test".into(),
            drivers:vec!["nvme".into()],abi:soso_abi::ABI_VERSION,
            fs:FS_FORMATO.into(),min_shim:SHIM_VERSION,min_recuperador:RECUPERADOR_VERSION,
        }),
        files,
    };
    manifest.validate().map_err(|e|format!("A2 test manifest rejected: {e:?}"))?;
    let manifest=manifest.format();
    let id=TxnId::from_manifest(manifest.as_bytes());

    let mut native_files=std::collections::BTreeMap::new();
    for entry in &Manifest::parse(&manifest).map_err(|e|format!("parse A2 test manifest: {e:?}"))?
        .files {
        if !soso_update_core::es_administrada(&entry.path) {continue;}
        let metadata=if entry.path==marker_path || entry.path==A2_BIG_PATH {
            FileMetadata{uid:0,gid:0,mode:0o644,mtime:0}
        } else {
            let (content,metadata)=a2_active_stat(&mut view,&entry.path)?
                .ok_or_else(||format!("managed release path is absent from active root: {}",entry.path))?;
            if content.size!=entry.size || content.hash!=entry.hash_hex {
                return Err(format!("host release and active root differ at {}",entry.path));
            }
            metadata
        };
        native_files.insert(entry.path.clone(),metadata);
    }
    native_files.insert("etc/soso-release".into(),FileMetadata{
        uid:0,gid:0,mode:0o644,mtime:0,
    });
    let sidecar=ReleaseMetadata::new(manifest.as_bytes(),native_files)
        .map_err(|e|format!("A2 release metadata rejected: {e:?}"))?
        .format(manifest.as_bytes())
        .map_err(|e|format!("serialize A2 release metadata: {e:?}"))?;

    let guid=guid_particion(image,1).ok_or("A2 disk has no ESP GUID")?;
    // One disposable-guest marker per operation the EFI decision may name.
    let fixture:String=previous.iter().map(|p|p.id).chain([id])
        .map(|id|guest_fixture::marker(&guid,id)).collect();
    drop(view);
    let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
    let mut view=editor.authorized(identity,0o077);
    // The candidate root need not contain /var/lib, and SosoFS creates one
    // directory at a time: create missing ancestors before the marker.
    for path in ["/var","/var/lib"] {
        match view.path_metadata(path,false) {
            Ok((_,st,_)) if st.file_type==sosofs::layout::FT_DIR=>{},
            Err(sosofs::permissions::AuthorizationError::Filesystem(sosofs::FsError::NotFound))=>
                view.create(path,&[],0,0o755,true)
                    .map_err(|e|format!("create A2 fixture directory {path}: {e:?}"))?,
            _=>return Err(format!("unexpected A2 fixture directory {path}")),
        }
    }
    view.replace_or_create_regular(&format!("/{}",guest_fixture::ROOT_MARKER),
        fixture.as_bytes(),0,0o600)
        .map_err(|e|format!("write A2 guest fixture marker: {e:?}"))?;
    // Place the local release in the guest root offline. Uploading ~11 MB of
    // kernel plus the rootfs pack over SSH does not fit the timeouts under
    // TCG; the guest reads the same /tmp/a2-release on its own v12 root.
    for path in ["/tmp",A2_RELEASE_DIR] {
        match view.path_metadata(path,false) {
            Ok((_,st,_)) if st.file_type==sosofs::layout::FT_DIR=>{},
            Err(sosofs::permissions::AuthorizationError::Filesystem(sosofs::FsError::NotFound))=>
                view.create(path,&[],0,0o755,true)
                    .map_err(|e|format!("create A2 release directory {path}: {e:?}"))?,
            _=>return Err(format!("unexpected A2 release directory {path}")),
        }
    }
    for (name,data) in [
        ("manifest.txt",manifest.as_bytes()),
        ("metadata.release.rec",sidecar.as_slice()),
        ("kernel-x86_64",kernel_new),
        ("rootfs.pack",pack.as_slice()),
    ] {
        view.replace_or_create_regular(&format!("{A2_RELEASE_DIR}/{name}"),data,0,0o644)
            .map_err(|e|format!("place A2 release {name}: {e:?}"))?;
    }
    drop(view);
    let report=editor.verify_integrity(sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e|format!("verify A2 release fixture root: {e:?}"))?;
    if report.unreferenced_blocks!=0 {return Err("A2 release fixture leaked root blocks".into());}
    drop(editor);
    std::fs::OpenOptions::new().read(true).write(true).open(image)
        .and_then(|file|file.sync_all()).map_err(|e|e.to_string())?;
    Ok(A2LocalRelease{
        marker,marker_old:previous.last().map(|p|p.marker.clone()),release_old:release_raw,big_new,release_old_metadata,kernel_old_hash,kernel_new_hash,
        version_old,version_new,id,
    })
}

/// Someone else's disk, enumerated before ours as on the ROG: no A2 step may
/// ever write to it. Created on first use and compared before each launch and
/// at the end of a lifecycle.
fn a2_foreign_disk(image:&Path)->Result<PathBuf,String> {
    let path=image.with_extension("ajeno.img");
    let expected:Vec<u8>=(0..32*1024*1024u32).map(|i|(i/512) as u8^0x5a).collect();
    if !path.exists() {std::fs::write(&path,&expected).map_err(|e|e.to_string())?;}
    if std::fs::read(&path).map_err(|e|e.to_string())?!=expected {
        return Err("A2 wrote to a foreign NVMe disk".into());
    }
    Ok(path)
}

fn launch_a2_update_guest(image:&Path,firmware_image:&Path,serial:&Path,firmware_name:&str)
    ->Result<Matar,String> {
    let foreign=a2_foreign_disk(image)?;
    let _=std::fs::remove_file(serial);
    let mut qemu=Command::new("qemu-system-x86_64");
    qemu.args(["-machine","q35","-cpu","max","-m",&crate::qemu_mem(),"-smp",&crate::qemu_smp()]);
    crate::apply_qemu_accel(&mut qemu);
    crate::apply_firmware_named(&mut qemu,firmware_image,firmware_name);
    qemu.args(["-drive",&format!("format=raw,if=none,id=ajeno,file={}",foreign.display())])
        .args(["-device","nvme,serial=foreign-disk,drive=ajeno,addr=0x4"]);
    qemu.args(["-drive",&format!("format=raw,if=none,id=nvme0,file={}",image.display())])
        .args(["-device","nvme,serial=soso-ota-test-only,drive=nvme0,bootindex=0,addr=0x5"]);
    crate::apply_qemu_nic_with_ports(&mut qemu,SSH_PORT,SSH_PORT+1,Some(MAC),None);
    qemu.args(["-serial",&format!("file:{}",serial.display()),"-display","none","-no-reboot"])
        .stdout(Stdio::null()).stderr(Stdio::null());
    Ok(Matar(qemu.spawn().map_err(|e|e.to_string())?))
}

fn a2_verify_root(image:&Path,release:&A2LocalRelease,expected_new:bool,
    expected_state:soso_update_core::txn::TxnState)->Result<(),String> {
    use soso_update_core::txn::{history, journal::Journal};
    let mut editor=sosofs::migration::OfflineV12::open(
        A2Root::open(image,true)?,sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e|format!("open A2 verification root: {e:?}"))?;
    let mut view=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
    let marker=view.ota_active_read("bin/0-a2-ota-e2e",4096)
        .map_err(|e|format!("read A2 root marker: {e:?}"))?;
    let identity=view.ota_active_file_image("etc/soso-release",4096)
        .map_err(|e|format!("read A2 release identity: {e:?}"))?
        .ok_or("A2 release identity disappeared")?;
    let identity_text=core::str::from_utf8(&identity.data).map_err(|_|"A2 release identity is not UTF-8")?;
    let want_version=if expected_new {&release.version_new} else {&release.version_old};
    if !identity_text.lines().any(|line|line==format!("version={want_version}")) {
        return Err(format!("A2 root has wrong release version; expected {want_version}"));
    }
    if expected_new && !identity_text.lines().any(|line|line==format!("kernel={}",release.kernel_new_hash)) {
        return Err("A2 release identity does not bind the running kernel generation".into());
    }
    let identity_metadata=if expected_new {
        soso_update_core::txn::metadata::FileMetadata{uid:0,gid:0,mode:0o644,mtime:0}
    } else {release.release_old_metadata};
    if identity.permissions.uid!=identity_metadata.uid || identity.permissions.gid!=identity_metadata.gid
        || identity.permissions.mode!=identity_metadata.mode || identity.mtime!=identity_metadata.mtime {
        return Err("A2 release identity metadata was not applied or restored exactly".into());
    }
    if !expected_new && identity.data!=release.release_old {
        return Err("A2 rollback did not restore the exact previous release identity".into());
    }
    if expected_new {
        if marker.as_deref()!=Some(release.marker.as_slice()) {
            return Err("A2 root did not receive the staged marker payload".into());
        }
        let marker_image=view.ota_active_file_image("bin/0-a2-ota-e2e",4096)
            .map_err(|e|format!("read A2 marker metadata: {e:?}"))?
            .ok_or("A2 marker image missing")?;
        if marker_image.permissions.uid!=0 || marker_image.permissions.gid!=0
            || marker_image.permissions.mode!=0o644 || marker_image.mtime!=0 {
            return Err("A2 marker metadata was not published exactly".into());
        }
    } else if marker!=release.marker_old {
        return Err("A2 rollback did not restore the previous root marker".into());
    }
    let want=soso_update_core::txn::journal::Contenido::de(&a2_big_file(release.big_new==expected_new));
    // The first release replaces a hand-made file; a later one, a published one.
    let metadata=if expected_new || release.marker_old.is_some() {(0o644,0)} else {(0o755,7)};
    if a2_active_stat(&mut view,A2_BIG_PATH)?.is_none_or(|(c,m)|c!=want
        || (m.uid,m.gid)!=(0,0) || (m.mode,m.mtime)!=metadata) {
        return Err("A2 big file was not published or restored exactly".into());
    }
    let base=format!("{}/{}",history::BASE,release.id.dir());
    let a=view.ota_history_read(&format!("{base}/diario.0"),history::MAX_RECORD)
        .map_err(|e|format!("read A2 journal 0: {e:?}"))?;
    let b=view.ota_history_read(&format!("{base}/diario.1"),history::MAX_RECORD)
        .map_err(|e|format!("read A2 journal 1: {e:?}"))?;
    let journal=Journal::pick_native([a.as_deref(),b.as_deref()])
        .map_err(|e|format!("parse terminal A2 journal: {e:?}"))?;
    if journal.id!=release.id || journal.estado!=expected_state {
        return Err(format!("A2 journal terminal state mismatch: {:?}, expected {expected_state:?}",journal.estado));
    }
    drop(view);
    let report=editor.verify_integrity(sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e|format!("verify terminal A2 root: {e:?}"))?;
    if report.unreferenced_blocks!=0 {return Err("A2 terminal root leaked blocks".into());}
    Ok(())
}

fn run_native_a2_qemu_lifecycle(root:&Path,dir:&Path,candidate:&Path,boot:&Path,
    features:&[&str],label:&str,fail_health:bool)->Result<(),String> {
    use soso_update_core::txn::{bootrec::{BoundBootRecord,Decision},kernel_pair,TxnState};
    println!("A2 QEMU {label}: preparing independent disk and kernel generations A/B.");
    let work=dir.join(format!("a2-e2e-{label}"));
    // Disposable per-lifecycle directory: a previous failed run leaves its
    // disk here, and prepare_copy refuses to overwrite (create_new).
    if work.exists() {
        std::fs::remove_dir_all(&work).map_err(|e|format!("clear {}: {e}",work.display()))?;
    }
    std::fs::create_dir_all(&work).map_err(|e|e.to_string())?;
    let image=work.join("nvme-v12-ota-native-layout.img");
    crate::ota_image::prepare_copy(candidate,&image)?;
    let boot_a=work.join("soso-uefi.img");
    crate::copy_sparse(boot,&boot_a);
    crate::ota_image::install_a1_fixture_boot(&image,&boot_a,&crate::version::read_version(root))?;
    let esp=crate::package_live::partition_range(&boot_a,1).ok_or("A2 kernel A image has no ESP")?.0;
    let kernel_name=crate::fat32_write::find_root_kernel_name(&boot_a,esp)?;
    let kernel_a=crate::fat32_write::read_root_file(&boot_a,esp,&kernel_name)?;
    let mut features_b=features.to_vec();
    features_b.push("v12-test-ota-kernel-generation-b");
    if fail_health {features_b.push("v12-test-ota-fail-health");}
    let boot_b=crate::build_image_with_extra_features(
        &crate::drivers::profile_from_env_or_args(),false,&features_b);
    let boot_b_esp=crate::package_live::partition_range(&boot_b,1)
        .ok_or("A2 kernel B image has no ESP")?.0;
    let kernel_b_name=crate::fat32_write::find_root_kernel_name(&boot_b,boot_b_esp)?;
    let kernel_b=crate::fat32_write::read_root_file(&boot_b,boot_b_esp,&kernel_b_name)?;
    if kernel_a.is_empty() || kernel_a==kernel_b {
        return Err("A2 QEMU must use distinct non-empty kernel A and B images".into());
    }
    let unsigned_b=kernel_b;
    let kernel_b=firma::kernel(root,&unsigned_b,1)?;
    let release=build_a2_local_release(root,&image,&kernel_a,&kernel_b,label,&[])?;
    if !fail_health {firma::prepare(root,&image,&unsigned_b)?;}
    println!("A2 QEMU release pair {} -> {}; kernel SHA-256 {} -> {}",
        release.version_old,release.version_new,release.kernel_old_hash,release.kernel_new_hash);
    let disk_guard=a2_disk_guard(&image)?;
    let key=root.join("target/soso_test_key");
    let serial=work.join("boot-a2-update.log");
    let mut guest=launch_a2_update_guest(&image,&boot_a,&serial,&format!("OVMF_VARS-v12-a2-{label}-update.fd"))?;
    esperar_en_fichero(&serial,"V12_A2_TEST_KERNEL_A",Duration::from_secs(240))?;
    esperar_en_fichero(&serial,"V12_CANDIDATE_SHELL_READY",Duration::from_secs(240))?;

    // The release files were placed offline by build_a2_local_release.
    // «sudo de capacidades» (docs/PLAN-CAPACIDADES-SSH.md): the SSH session
    // itself has no capabilities; only `capa` with a binary in the kernel's
    // compiled policy is elevated, never SecurityAdmin, never another binary.
    for (command,expect) in [
        ("/bin/soso-update comprobar --local /tmp/a2-release","hace falta permiso"),
        ("/bin/capa SystemUpdate -- /bin/ls /","permiso denegado"),
        ("/bin/capa SecurityAdmin -- /bin/soso-update estado","el kernel rechazó la petición"),
    ] {
        let (code,out)=ssh_exec(&key,SSH_PORT,command,b"",Duration::from_secs(120))?;
        let out=String::from_utf8_lossy(&out);
        if code==0 || !out.contains(expect) {
            return Err(format!("A2 capability fence: `{command}` gave {code}: {out}"));
        }
    }
    println!("A2 QEMU {label}: SSH session unprivileged; capa refuses unlisted binaries and SecurityAdmin.");
    let (code,out)=ssh_exec(&key,SSH_PORT,"/bin/capa SystemUpdate -- /bin/soso-update comprobar --local /tmp/a2-release",
        b"",Duration::from_secs(900))?;
    let preflight=String::from_utf8_lossy(&out);
    if code!=0 || !preflight.contains("Hay una versión nueva.") {
        return Err(format!("A2 local release preflight failed ({code}): {preflight}"));
    }
    if !fail_health {
        firma::refused(&key,&serial)?;
        // One attempt to arm per boot: the good release needs another one.
        drop(guest);
        let serial=work.join("boot-a2-update-after-refusal.log");
        guest=launch_a2_update_guest(&image,&boot_a,&serial,&format!("OVMF_VARS-v12-a2-{label}-after-refusal.fd"))?;
        esperar_en_fichero(&serial,"V12_A2_TEST_KERNEL_A",Duration::from_secs(240))?;
        esperar_en_fichero(&serial,"V12_CANDIDATE_SHELL_READY",Duration::from_secs(240))?;
    }
    println!("A2 QEMU {label}: real soso-update preflight accepted release {} before any rootfs/ESP mutation",
        release.version_new);
    let (cut_code,cut_out)=ssh_exec(&key,SSH_PORT,
        "/bin/capa SystemUpdate -- /bin/soso-update aplicar --forzar --local /tmp/a2-release --test-cut-before-rename",
        b"",Duration::from_secs(1200))?;
    let cut_out=String::from_utf8_lossy(&cut_out);
    if cut_code==0 || !cut_out.contains("V12_OTA_A2_TEST_CUT_BEFORE_RENAME") {
        return Err(format!("A2 pre-rename crash cut was not reached ({cut_code}): {cut_out}"));
    }
    let (cut_code,cut_out)=ssh_exec(&key,SSH_PORT,
        "/bin/capa SystemUpdate -- /bin/soso-update aplicar --forzar --local /tmp/a2-release --test-cut-after-rename",
        b"",Duration::from_secs(1200))?;
    let cut_out=String::from_utf8_lossy(&cut_out);
    if cut_code==0 || !cut_out.contains("V12_OTA_A2_TEST_CUT_AFTER_RENAME") {
        return Err(format!("A2 post-rename/pre-arm crash cut was not reached ({cut_code}): {cut_out}"));
    }
    // The final ordinary apply must first remove both kinds of unarmed orphan,
    // then publish a fresh complete transaction and arm it.
    let (code,out)=ssh_exec(&key,SSH_PORT,
        "/bin/capa SystemUpdate -- /bin/soso-update aplicar --forzar --local /tmp/a2-release",
        b"",Duration::from_secs(1200))?;
    let apply=String::from_utf8_lossy(&out);
    if code!=0 || !apply.contains("operación A2 durable y armada")
        || !(apply.contains("plan A2 +1 -0 contenido 2 metadatos 1")
            || apply.contains("plan A2 +1 -0 contenido 2 metadatos 2")) {
        return Err(format!("real soso-update A2 apply failed or target inventory drifted ({code}): {apply}"));
    }
    let (reapply_code,reapply_out)=ssh_exec(&key,SSH_PORT,
        "/bin/capa SystemUpdate -- /bin/soso-update aplicar --forzar --local /tmp/a2-release",
        b"",Duration::from_secs(1200))?;
    let reapply_out=String::from_utf8_lossy(&reapply_out);
    if reapply_code==0 || !reapply_out.contains("no puedo bloquear la operación A2") {
        return Err(format!("updater did not refuse a second writer while the A2 decision was armed ({reapply_code}): {reapply_out}"));
    }
    drop(guest);

    let esp_lba=crate::package_live::partition_range(&image,1).ok_or("A2 disk has no ESP")?.0;
    let decision=crate::fat32_write::read_root_file(&image,esp_lba,b"SOSOTXN BIN")?;
    let bound=BoundBootRecord::pick(&decision).map_err(|e|format!("A2 staged bound decision: {e:?}"))?;
    if bound.decision().decision!=Decision::Armado || bound.decision().id!=release.id {
        return Err("real updater did not publish the matching A2 Armado decision".into());
    }
    let pair=crate::fat32_write::read_root_file(&image,esp_lba,b"SOSONXT MET")?;
    if kernel_pair::pick(&pair).map_err(|e|format!("A2 staged kernel pair: {e:?}"))?.phase!=kernel_pair::Phase::Staged {
        return Err("real updater did not stage the kernel pair".into());
    }

    a2_verify_disk_guard(&image,&disk_guard)?;
    println!("A2 QEMU {label}: update armed; rebooting into generation B to apply rootfs.");

    let serial_b=work.join("boot-a2-generation-b-root-apply.log");
    let guest=launch_a2_kernel_pair_direct(&image,&boot_a,&serial_b,
        &format!("OVMF_VARS-v12-a2-{label}-root-apply.fd"))?;
    esperar_en_fichero(&serial_b,"V12_A2_TEST_KERNEL_B",Duration::from_secs(240))?;
    esperar_en_fichero(&serial_b,"V12_OTA_A2_ROOT_APPLIED_REBOOT_REQUIRED",A2_APPLY_LIMIT)?;
    esperar_en_fichero(&serial_b,"V12_OTA_A2_DECISION_PUBLISHED_REBOOT_REQUIRED",Duration::from_secs(240))?;
    drop(guest);
    let journal_state=TxnState::Probando;
    a2_verify_root(&image,&release,true,journal_state)?;
    a2_verify_disk_guard(&image,&disk_guard)?;
    verify_a2_kernel_pair_fixture(&image,esp_lba,&kernel_b,&kernel_a,&kernel_b,&kernel_a,
        kernel_pair::Phase::Booted,Decision::Probando)?;
    println!("A2 QEMU {label}: rootfs B applied with kernel B; starting health/trial boot.");

    let serial_trial=work.join("boot-a2-generation-b-trial.log");
    let guest=launch_a2_kernel_pair_direct(&image,&boot_a,&serial_trial,
        &format!("OVMF_VARS-v12-a2-{label}-trial.fd"))?;
    esperar_en_fichero(&serial_trial,"V12_A2_TEST_KERNEL_B",Duration::from_secs(240))?;
    esperar_en_fichero(&serial_trial,"V12_OTA_A2_TRIAL_LAUNCH_PERMITTED",A2_APPLY_LIMIT)?;
    // Before this, PID 1 has the updater read the whole system.
    esperar_en_fichero(&serial_trial,"V12_CANDIDATE_SHELL_READY",A2_APPLY_LIMIT)?;
    if fail_health {
        esperar_en_fichero(&serial_trial,"V12_OTA_A2_TEST_HEALTH_REJECTED",Duration::from_secs(120))?;
        drop(guest);
        let serial_revert=work.join("boot-a2-generation-b-revert-decision.log");
        let guest=launch_a2_kernel_pair_direct(&image,&boot_a,&serial_revert,
            &format!("OVMF_VARS-v12-a2-{label}-revert-decision.fd"))?;
        esperar_en_fichero(&serial_revert,"V12_A2_TEST_KERNEL_B",Duration::from_secs(240))?;
        esperar_en_fichero(&serial_revert,"V12_OTA_A2_TRIAL_ALREADY_CONSUMED_REVERTING",Duration::from_secs(240))?;
        esperar_en_fichero(&serial_revert,"V12_OTA_A2_DECISION_PUBLISHED_REBOOT_REQUIRED",Duration::from_secs(240))?;
        drop(guest);
        let serial_restore=work.join("boot-a2-generation-a-restore.log");
        let guest=launch_a2_kernel_pair_direct(&image,&boot_a,&serial_restore,
            &format!("OVMF_VARS-v12-a2-{label}-restore.fd"))?;
        esperar_en_fichero(&serial_restore,"V12_A2_TEST_KERNEL_A",Duration::from_secs(240))?;
        esperar_en_fichero(&serial_restore,"V12_OTA_A2_ROOT_APPLIED_REBOOT_REQUIRED",A2_APPLY_LIMIT)?;
        esperar_en_fichero(&serial_restore,"V12_OTA_A2_DECISION_PUBLISHED_REBOOT_REQUIRED",Duration::from_secs(240))?;
        drop(guest);
        verify_a2_kernel_pair_fixture(&image,esp_lba,&kernel_a,&kernel_a,&kernel_b,&kernel_a,
            kernel_pair::Phase::Restored,Decision::Revertido)?;
        a2_verify_root(&image,&release,false,TxnState::Revertido)?;
        let serial_restored_boot=work.join("boot-a2-generation-a-restored-shell.log");
        let guest=launch_a2_kernel_pair_direct(&image,&boot_a,&serial_restored_boot,
            &format!("OVMF_VARS-v12-a2-{label}-restored-shell.fd"))?;
        esperar_en_fichero(&serial_restored_boot,"V12_A2_TEST_KERNEL_A",Duration::from_secs(240))?;
        esperar_en_fichero(&serial_restored_boot,"V12_CANDIDATE_SHELL_READY",Duration::from_secs(240))?;
        drop(guest);
        verify_a2_kernel_pair_fixture(&image,esp_lba,&kernel_a,&kernel_a,&kernel_b,&kernel_a,
            kernel_pair::Phase::Restored,Decision::Revertido)?;
        a2_verify_root(&image,&release,false,TxnState::Revertido)?;
        a2_verify_disk_guard(&image,&disk_guard)?;
        println!("A2 QEMU {label}: failed PID-1 health gate, rootfs/kernel rollback and restored A boot OK");
    } else {
        esperar_en_fichero(&serial_trial,"V12_OTA_A2_PAIR_CONFIRMED",Duration::from_secs(120))?;
        drop(guest);
        // PID 1 confirms the EFI decision; the shim marks the kernel pair
        // Confirmed at the next boot, before chainloading B again.
        verify_a2_kernel_pair_fixture(&image,esp_lba,&kernel_b,&kernel_a,&kernel_b,&kernel_a,
            kernel_pair::Phase::Booted,Decision::Confirmado)?;
        a2_verify_root(&image,&release,true,TxnState::Confirmado)?;
        let serial_confirmed_boot=work.join("boot-a2-generation-b-confirmed-shell.log");
        let guest=launch_a2_kernel_pair_direct(&image,&boot_a,&serial_confirmed_boot,
            &format!("OVMF_VARS-v12-a2-{label}-confirmed-shell.fd"))?;
        esperar_en_fichero(&serial_confirmed_boot,"V12_A2_TEST_KERNEL_B",Duration::from_secs(240))?;
        esperar_en_fichero(&serial_confirmed_boot,"V12_CANDIDATE_SHELL_READY",Duration::from_secs(240))?;
        drop(guest);
        verify_a2_kernel_pair_fixture(&image,esp_lba,&kernel_b,&kernel_a,&kernel_b,&kernel_a,
            kernel_pair::Phase::Confirmed,Decision::Confirmado)?;
        a2_verify_root(&image,&release,true,TxnState::Confirmado)?;
        a2_verify_disk_guard(&image,&disk_guard)?;
        println!("A2 QEMU {label}: rootfs/kernel trial, PID-1 confirmation and durable B reboot OK");
        a2_second_update(root,&work,&image,&boot_a,&release,&kernel_a,&kernel_b)?;
    }
    Ok(())
}

fn a2_history(image:&Path)->Result<Vec<String>,String> {
    let mut editor=sosofs::migration::OfflineV12::open(
        A2Root::open(image,true)?,sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e|format!("open A2 history root: {e:?}"))?;
    let mut names=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077)
        .ota_history_list().map_err(|e|format!("list A2 history: {e:?}"))?;
    names.sort();
    Ok(names)
}

/// A machine updates more than once. With release B confirmed: lose power
/// after staging C but before arming it (B must still boot, although the
/// staged kernel pair already belongs to C), then update B -> C for real and
/// finally check that staging D collects B, which nothing names any more.
/// Kernel A plays the part of C's kernel: it only has to differ from B's.
fn a2_second_update(root:&Path,work:&Path,image:&Path,boot_a:&Path,first:&A2LocalRelease,
    kernel_a:&[u8],kernel_b:&[u8])->Result<(),String> {
    use soso_update_core::txn::{bootrec::{BoundBootRecord,Decision},TxnState};
    let key=root.join("target/soso_test_key");
    let sorted=|ids:&[&A2LocalRelease]| {
        let mut names:Vec<String>=ids.iter().map(|r|r.id.dir()).collect();
        names.sort();
        names
    };
    let decision=||->Result<(soso_update_core::txn::TxnId,Decision),String> {
        let esp=crate::package_live::partition_range(image,1).ok_or("A2 disk has no ESP")?.0;
        let raw=crate::fat32_write::read_root_file(image,esp,b"SOSOTXN BIN")?;
        let bound=BoundBootRecord::pick(&raw).map_err(|e|format!("A2 chained decision: {e:?}"))?;
        Ok((bound.decision().id,bound.decision().decision))
    };
    let apply=|extra:&str| ssh_exec(&key,SSH_PORT,&format!(
        "/bin/capa SystemUpdate -- /bin/soso-update aplicar --forzar --local {A2_RELEASE_DIR}{extra}"),
        b"",Duration::from_secs(1200)).map(|(code,out)|(code,String::from_utf8_lossy(&out).into_owned()));
    let boot=|name:&str,kernel:&str,marks:&[&str]|->Result<Matar,String> {
        let serial=work.join(format!("boot-a2-chain-{name}.log"));
        let guest=launch_a2_update_guest(image,boot_a,&serial,&format!("OVMF_VARS-v12-a2-chain-{name}.fd"))?;
        esperar_en_fichero(&serial,kernel,Duration::from_secs(240))?;
        for mark in marks {esperar_en_fichero(&serial,mark,A2_APPLY_LIMIT)?;}
        Ok(guest)
    };
    const A:&str="V12_A2_TEST_KERNEL_A";
    const B:&str="V12_A2_TEST_KERNEL_B";
    const SHELL:&str="V12_CANDIDATE_SHELL_READY";

    firma::replace_updater(root,image)?;
    let kernel_c=&firma::kernel(root,kernel_a,2)?;
    let second=build_a2_local_release(root,image,kernel_b,kernel_c,"chain-c",&[first])?;
    let guest=boot("cut",B,&[SHELL])?;
    let (code,out)=apply(" --test-cut-after-rename")?;
    if code==0 || !out.contains("V12_OTA_A2_TEST_CUT_AFTER_RENAME") {
        return Err(format!("A2 chained cut was not reached ({code}): {out}"));
    }
    drop(guest);
    if decision()?!=(first.id,Decision::Confirmado) || a2_history(image)?!=sorted(&[first,&second]) {
        return Err("A2 chained cut changed the decision or lost an operation".into());
    }
    let guest=boot("after-cut",B,&[SHELL])?;
    let (code,out)=apply("")?;
    if code!=0 || !out.contains("operación A2 durable y armada")
        || !out.contains("plan A2 +0 -0 contenido 3 metadatos 0") {
        return Err(format!("second A2 update failed ({code}): {out}"));
    }
    drop(guest);
    if decision()?!=(second.id,Decision::Armado) || a2_history(image)?!=sorted(&[first,&second]) {
        return Err("second A2 update is not armed next to the closed first one".into());
    }
    println!("A2 QEMU chain: B survives a cut while staging C; C armed next to it.");
    drop(boot("apply",A,&["V12_OTA_A2_ROOT_APPLIED_REBOOT_REQUIRED",
        "V12_OTA_A2_DECISION_PUBLISHED_REBOOT_REQUIRED"])?);
    firma::broken_updater(root,work,image,boot_a,&second)?;
    drop(boot("trial",A,&["V12_OTA_A2_TRIAL_LAUNCH_PERMITTED",SHELL,"V12_OTA_A2_PAIR_CONFIRMED"])?);
    a2_verify_root(image,&second,true,TxnState::Confirmado)?;
    if decision()?!=(second.id,Decision::Confirmado) {return Err("second A2 update was not confirmed".into());}

    let third=build_a2_local_release(root,image,kernel_c,kernel_b,"chain-d",&[first,&second])?;
    let guest=boot("collect",A,&[SHELL])?;
    let (code,out)=apply(" --test-cut-after-rename")?;
    if code==0 || !out.contains("V12_OTA_A2_TEST_CUT_AFTER_RENAME")
        || !out.contains(&format!("retirada la operación A2 {}",first.id.dir())) {
        return Err(format!("third A2 staging did not collect the first operation ({code}): {out}"));
    }
    drop(guest);
    if a2_history(image)?!=sorted(&[&second,&third]) {
        return Err("A2 history kept a superseded operation or lost the current one".into());
    }
    a2_verify_root(image,&second,true,TxnState::Confirmado)?;
    a2_foreign_disk(image)?;
    let serial=std::fs::read_to_string(work.join("boot-a2-chain-collect.log")).map_err(|e|e.to_string())?;
    if !serial.contains("nvme[1]") {return Err("A2 chain did not run with two NVMe disks".into());}
    println!("A2 QEMU chain: second update confirmed and the superseded operation collected OK");

    // By hand and with C working: back to B, whose kernel only the ESP keeps.
    // D is still staged and never armed: it must not get in the way.
    let revert=|extra:&str| ssh_exec(&key,SSH_PORT,
        &format!("/bin/capa SystemUpdate -- /bin/soso-update revertir{extra}"),
        b"",Duration::from_secs(1200)).map(|(code,out)|(code,String::from_utf8_lossy(&out).into_owned()));
    let guest=boot("revert",A,&[SHELL])?;
    let (code,out)=ssh_exec(&key,SSH_PORT,"/bin/soso-update revertir --si",b"",Duration::from_secs(120))?;
    let out=String::from_utf8_lossy(&out);
    if code==0 || !out.contains("hace falta permiso") {
        return Err(format!("A2 revert ran without its capability ({code}): {out}"));
    }
    let (code,out)=revert("")?;
    if code!=0 || !out.contains("cancelado; no se ha escrito nada") {
        return Err(format!("A2 revert went on without a yes ({code}): {out}"));
    }
    let (code,out)=revert(" --si")?;
    if code!=0 || !out.contains(&format!("volverás a {}",first.version_new))
        || !out.contains("plan A2 +0 -0 contenido 3 metadatos 0") {
        return Err(format!("A2 revert was not armed ({code}): {out}"));
    }
    drop(guest);
    let (back,state)=decision()?;
    if state!=Decision::Armado || [first.id,second.id,third.id].contains(&back) {
        return Err("A2 revert did not arm an operation of its own".into());
    }
    let back=A2LocalRelease{
        marker:first.marker.clone(),marker_old:Some(second.marker.clone()),release_old:second.release_old.clone(),big_new:first.big_new,
        release_old_metadata:first.release_old_metadata,
        kernel_old_hash:second.kernel_new_hash.clone(),kernel_new_hash:first.kernel_new_hash.clone(),
        version_old:second.version_new.clone(),version_new:first.version_new.clone(),id:back,
    };
    if a2_history(image)?!=sorted(&[&second,&back]) {
        return Err("A2 revert lost the operation it goes back from, or kept the unarmed one".into());
    }
    // The guest chose the identifier: only now can its test marker be written.
    let guid=guid_particion(image,1).ok_or("A2 disk has no ESP GUID")?;
    use soso_update_core::txn::native_publish::guest_fixture;
    firma::put(image,&[(format!("/{}",guest_fixture::ROOT_MARKER),
        [second.id,back.id].into_iter().map(|id|guest_fixture::marker(&guid,id)).collect::<String>().into_bytes(),0o600)])?;
    drop(boot("revert-apply",B,&["V12_OTA_A2_ROOT_APPLIED_REBOOT_REQUIRED",
        "V12_OTA_A2_DECISION_PUBLISHED_REBOOT_REQUIRED"])?);
    drop(boot("revert-trial",B,&["V12_OTA_A2_TRIAL_LAUNCH_PERMITTED",SHELL,"V12_OTA_A2_PAIR_CONFIRMED"])?);
    a2_verify_root(image,&back,true,TxnState::Confirmado)?;
    if decision()?!=(back.id,Decision::Confirmado) {return Err("A2 revert was not confirmed".into());}
    {
        let mut editor=sosofs::migration::OfflineV12::open(
            A2Root::open(image,true)?,sosofs::migration::OFFLINE_LIMIT)
            .map_err(|e|format!("open A2 reverted root: {e:?}"))?;
        let identity=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077)
            .ota_active_read("etc/soso-release",4096).map_err(|e|format!("read A2 reverted identity: {e:?}"))?;
        if identity.as_deref()!=Some(second.release_old.as_slice()) {
            return Err("A2 revert did not bring back the exact release identity".into());
        }
    }
    drop(boot("reverted",B,&[SHELL])?);
    a2_foreign_disk(image)?;
    println!("A2 QEMU chain: reverted by hand from C to B, tried and confirmed OK");
    Ok(())
}

/// Iterate on the A2 lifecycle without repeating installation, migration and
/// rehearsals: rebuild userland and kernel, then run on fresh copies of the
/// candidate disk of the last full `test-install-v12-a2`. Not an acceptance.
pub(crate) fn run_a2_lifecycles_only(only:Option<&str>)->Result<(),String> {
    if !matches!(only,None|Some("confirm"|"rollback")) {
        return Err("usage: test-install-v12-a2-ciclo [confirm|rollback]".into());
    }
    let root=crate::project_root();
    let dir=root.join("target/test-install");
    let candidate=dir.join("nvme-v12-candidate.img");
    if !candidate.is_file() {
        return Err("no candidate disk: run test-install-v12-a2 first".into());
    }
    crate::build_user();
    let features=["v12-installed-root","v12-test-ota-guest-write"];
    let boot=crate::build_image_with_extra_features(
        &crate::drivers::profile_from_env_or_args(),false,&features);
    // The rebuilt userland must be the one installed: the kernel pins the
    // updater by digest and the release must match the active root.
    let base=dir.join("nvme-v12-a2-ciclo-base.img");
    let _=std::fs::remove_file(&base);
    crate::copy_sparse(&candidate,&base);
    {
        let mut editor=sosofs::migration::OfflineV12::open(
            A2Root::open(&base,true)?,sosofs::migration::OFFLINE_LIMIT)
            .map_err(|e|format!("open A2 cycle root: {e:?}"))?;
        let mut view=editor.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o022);
        let mut paths=vec![crate::ROOTFS_SHIM.trim_start_matches("rootfs/").to_string()];
        for entry in std::fs::read_dir(root.join("rootfs/bin")).map_err(|e|e.to_string())? {
            let entry=entry.map_err(|e|e.to_string())?;
            if !entry.file_type().map_err(|e|e.to_string())?.is_file() {continue;}
            paths.push(format!("bin/{}",entry.file_name().into_string().map_err(|_|"non UTF-8 name in rootfs/bin")?));
        }
        for path in paths {
            let fresh=std::fs::read(root.join("rootfs").join(&path)).map_err(|e|e.to_string())?;
            let mode=match a2_active_stat(&mut view,&path)? {
                Some((old,_)) if old==soso_update_core::txn::journal::Contenido::de(&fresh)=>continue,
                Some((_,metadata))=>metadata.mode,
                None=>0o755,
            };
            view.replace_or_create_regular(&format!("/{path}"),&fresh,0,mode)
                .map_err(|e|format!("refresh {path}: {e:?}"))?;
            println!("A2 cycle: refreshed {path}");
        }
    }
    let boot_a=dir.join("soso-uefi-a2-kernel-a.img");
    let _=std::fs::remove_file(&boot_a);
    crate::copy_sparse(&boot,&boot_a);
    for (label,fail_health) in [("confirm",false),("rollback",true)] {
        if only.is_none_or(|o|o==label) {
            run_native_a2_qemu_lifecycle(&root,&dir,&base,&boot_a,&features,label,fail_health)?;
        }
    }
    let _=std::fs::remove_file(&base);
    println!("A2 lifecycles OK (iteration mode; the full suite remains the gate)");
    Ok(())
}

fn prepare_a2_kernel_pair_fixture(
    image:&Path, boot_a:&Path, esp:u64, kernel_b:&[u8],
    id:soso_update_core::txn::TxnId,
)->Result<(Vec<u8>,Vec<u8>,String,String),String> {
    use soso_update_core::txn::{
        bootrec::{BootLayout,BootRecord,BoundBootRecord,BoundBootPublication,Decision},
        journal::Contenido,
        kernel_pair::{self,Record as PairRecord,Publication as PairPublication},
    };
    if kernel_b.is_empty() || kernel_b.len()>soso_update_core::UPD_KERNEL_SLOT_SIZE {
        return Err("A2 QEMU new kernel is outside the staged slot limit".into());
    }
    let boot_esp=crate::package_live::partition_range(boot_a,1)
        .ok_or("A2 QEMU source image has no ESP")?.0;
    let kernel_name=crate::fat32_write::find_root_kernel_name(boot_a,boot_esp)?;
    let kernel_a=crate::fat32_write::read_root_file(boot_a,boot_esp,&kernel_name)?;
    if kernel_a.is_empty() || kernel_a==kernel_b {
        return Err("A2 QEMU fixture requires two different non-empty kernel images".into());
    }
    let decision_before=crate::fat32_write::read_root_file(image,esp,b"SOSOTXN BIN")?;
    if decision_before.len()!=BootLayout::Native.size() {
        return Err("A2 QEMU native decision slot has the wrong size".into());
    }
    let current=BootRecord::pick_layout(BootLayout::Native,&decision_before)
        .map_err(|e|format!("A2 QEMU predecessor decision: {e:?}"))?;
    if !matches!(current.decision,Decision::Idle|Decision::Confirmado|Decision::Revertido) {
        return Err("A2 QEMU fixture requires a closed predecessor decision".into());
    }
    let version_old=current.version_efectiva().to_owned();
    let version_new="999.0.0".to_owned();
    let floor=current.version_minima.clone().unwrap_or_else(||version_old.clone());
    let mut next=current.clone();
    next.decision=Decision::Armado;
    next.id=id;
    next.seq=current.seq.checked_add(1).ok_or("A2 QEMU decision sequence overflow")?;
    next.version_nueva=version_new.clone();
    next.version_anterior=version_old.clone();
    next.dir=id.dir();
    next.punto=Some(id);
    next.version_minima=Some(floor);
    next.formato=3;
    let bound=BoundBootRecord::new(next,
        soso_update_core::sha256(b"A2 QEMU release metadata fixture"),
        soso_update_core::sha256(b"A2 QEMU transaction metadata fixture"))
        .map_err(|e|format!("A2 QEMU bound decision: {e:?}"))?;
    let bound_slot=bound.format().map_err(|e|format!("A2 QEMU bound slot: {e:?}"))?;
    let decision_offset=bound.decision().ranura()*BootLayout::Native.slot_size();
    let publication=BoundBootPublication::prepare_first(&decision_before,decision_offset,&bound_slot)
        .map_err(|e|format!("A2 QEMU first bound publication: {e:?}"))?;
    let mut decision_after=decision_before;
    decision_after[publication.offset()..publication.offset()+bound_slot.len()]
        .copy_from_slice(&bound_slot);

    let old=Contenido{size:kernel_a.len() as u64,hash:soso_update_core::hex_sha256(&kernel_a)};
    let new=Contenido{size:kernel_b.len() as u64,hash:soso_update_core::hex_sha256(kernel_b)};
    let pair=PairRecord::new(id,&version_new,&version_old,new,old)
        .map_err(|e|format!("A2 QEMU kernel pair: {e:?}"))?;
    let pair_before=crate::fat32_write::read_root_file(image,esp,b"SOSONXT MET")?;
    let pair_publication=PairPublication::prepare_first(&pair_before,pair)
        .map_err(|e|format!("A2 QEMU first pair publication: {e:?}"))?;
    let mut pair_after=pair_before;
    pair_after[pair_publication.offset()..pair_publication.offset()+pair_publication.slot().len()]
        .copy_from_slice(pair_publication.slot());

    let mut staged=vec![0u8;soso_update_core::UPD_KERNEL_SLOT_SIZE as usize];
    staged[..kernel_b.len()].copy_from_slice(kernel_b);
    crate::fat32_write::overwrite_in_dir(image,esp,&[],b"SOSONXT BIN",&staged)?;
    crate::fat32_write::overwrite_in_dir(image,esp,&[],b"SOSONXT MET",&pair_after)?;
    crate::fat32_write::overwrite_in_dir(image,esp,&[],b"SOSOTXN BIN",&decision_after)?;
    let reread=crate::fat32_write::read_root_file(image,esp,b"SOSOTXN BIN")?;
    BoundBootRecord::pick(&reread).map_err(|e|format!("A2 QEMU bound decision reread: {e:?}"))?;
    let reread_pair=crate::fat32_write::read_root_file(image,esp,b"SOSONXT MET")?;
    if kernel_pair::pick(&reread_pair).map_err(|e|format!("A2 QEMU pair reread: {e:?}"))?.phase
        !=kernel_pair::Phase::Staged {
        return Err("A2 QEMU pair did not persist in Staged".into());
    }
    std::fs::OpenOptions::new().read(true).write(true).open(image)
        .and_then(|f|f.sync_all()).map_err(|e|e.to_string())?;
    Ok((kernel_a,kernel_b.to_vec(),version_old,version_new))
}

fn launch_a2_kernel_pair_direct(
    image:&Path, firmware_image:&Path, serial:&Path, firmware_name:&str,
)->Result<Matar,String> {
    let _=std::fs::remove_file(serial);
    let mut qemu=Command::new("qemu-system-x86_64");
    qemu.args(["-machine","q35","-cpu","max","-m",&crate::qemu_mem(),"-smp",&crate::qemu_smp()]);
    crate::apply_qemu_accel(&mut qemu);
    crate::apply_firmware_named(&mut qemu,firmware_image,firmware_name);
    qemu.args(["-drive",&format!("format=raw,if=none,id=nvme0,file={}",image.display())])
        .args(["-device","nvme,serial=soso-ota-test-only,drive=nvme0,bootindex=0"]);
    qemu.args(["-serial",&format!("file:{}",serial.display()),"-display","none","-no-reboot"])
        .stdout(Stdio::null()).stderr(Stdio::null());
    Ok(Matar(qemu.spawn().map_err(|e|e.to_string())?))
}

fn verify_a2_kernel_pair_fixture(
    image:&Path, esp:u64, expected_active:&[u8], expected_backup:&[u8],
    expected_new_kernel:&[u8], expected_old_kernel:&[u8],
    expected_phase:soso_update_core::txn::kernel_pair::Phase,
    expected_decision:soso_update_core::txn::bootrec::Decision,
)->Result<(),String> {
    use soso_update_core::txn::{bootrec::BoundBootRecord,kernel_pair,journal::Contenido};
    let name=crate::fat32_write::find_root_kernel_name(image,esp)?;
    let active=crate::fat32_write::read_root_file(image,esp,&name)?;
    if active!=expected_active {return Err("A2 QEMU active kernel differs from expected generation".into());}
    let backup=crate::fat32_write::read_root_file(image,esp,b"SOSOKRN BIN")?;
    if backup.len()<expected_backup.len() || backup.get(..expected_backup.len())!=Some(expected_backup) {
        return Err("A2 QEMU retained kernel backup differs from the previous generation".into());
    }
    let pair=crate::fat32_write::read_root_file(image,esp,b"SOSONXT MET")?;
    let pair=kernel_pair::pick(&pair).map_err(|e|format!("A2 QEMU pair record: {e:?}"))?;
    if pair.phase!=expected_phase {
        return Err("A2 QEMU kernel-pair phase differs from expected state".into());
    }
    if expected_new_kernel.is_empty() || expected_old_kernel.is_empty()
        || expected_new_kernel==expected_old_kernel {
        return Err("A2 QEMU verification requires two distinct non-empty kernel generations".into());
    }
    let expected_new=Contenido{size:expected_new_kernel.len() as u64,
        hash:soso_update_core::hex_sha256(expected_new_kernel)};
    let expected_old=Contenido{size:expected_old_kernel.len() as u64,
        hash:soso_update_core::hex_sha256(expected_old_kernel)};
    if pair.new_kernel!=expected_new || pair.old_kernel!=expected_old {
        return Err("A2 QEMU kernel-pair record does not bind the exact A/B kernel images".into());
    }
    let decision=crate::fat32_write::read_root_file(image,esp,b"SOSOTXN BIN")?;
    let decision=BoundBootRecord::pick(&decision)
        .map_err(|e|format!("A2 QEMU bound decision: {e:?}"))?;
    if decision.decision().decision!=expected_decision {
        return Err("A2 QEMU EFI decision differs from expected state".into());
    }
    if pair.id!=decision.decision().id
        || pair.version_new!=decision.decision().version_nueva
        || pair.version_old!=decision.decision().version_anterior {
        return Err("A2 QEMU kernel pair and EFI decision refer to different release generations".into());
    }
    println!("A2 QEMU kernel pair verified: {:?}, new={} old={}",
        expected_phase,expected_new.hash,expected_old.hash);
    Ok(())
}

