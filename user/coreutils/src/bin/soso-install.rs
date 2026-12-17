//! Instalador nativo: clona el USB live a un NVMe y lo deja arrancable.
//!
//! Todo ocurre dentro de soso, sin volver a Linux. Tres pasos:
//!
//! 1. **Clonar** el disco de arranque sector a sector sobre el destino.
//! 2. **Reparar la GPT** del destino: el clon describe el pendrive (cabecera de
//!    respaldo a mitad de disco, partición de modelos del tamaño del USB y los
//!    mismos GUID que el original), así que se recoloca al tamaño real y se
//!    reparten GUID nuevos.
//! 3. **Pedir la entrada de arranque UEFI**: el kernel no puede llamar a
//!    `SetVariable` (no hay Runtime Services tras `ExitBootServices`), así que
//!    la petición se deja en `SOSOBOOT.TXT` de la ESP del USB y la ejecuta el
//!    shim en el siguiente arranque.
//!
//! El disco de Linux no se toca en ningún momento: el kernel rechaza escribir
//! en el disco de arranque y solo admite NVMe como destino, y aquí además se
//! rechaza cualquier disco con particiones de otro sistema. Sin destino,
//! lista los discos con su uso y pide al usuario cuál usar.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use espfat_core::{FatError, Sectores, Volumen};
use gptdisk::{GrowRoot, Guid, Header, Plan};
use libsoso::abi::{
    DISK_FLAG_BOOT, DISK_FLAG_EMPTY, DISK_FLAG_READONLY, DISK_FLAG_SOSO, DISK_KIND_NVME, DISK_KIND_USB, DiskInfo,
    O_RDONLY, UPD_WHICH_MAILBOX,
};
use libsoso::linea::Lector;
use libsoso::{print, println, sys};
use sosomfs::{parse_superblock, next_free_lba, Catalog, BLOCK_SIZE as MFS_BLOCK};

libsoso::entry!(main);

/// Coincide con `raw_disk::MAX_XFER`: cada syscall es una transferencia al
/// dispositivo, ni troceada de más ni partida por el kernel.
const CHUNK: usize = 512 * 1024;
const SECTOR: usize = 512;
/// Índice GPT del rootfs en el live (0 ESP, 1 rootfs, 2 modelos, 3 SOSOINSTALL).
const GPT_ROOT: usize = 1;
/// Sectores de 512 B por bloque de sosofs (4 KiB).
const SOSOFS_BLOCK_SECTORES: u64 = 4096 / SECTOR as u64;
const SECTORS_PER_MFS_BLOCK: u64 = MFS_BLOCK as u64 / SECTOR as u64;
const PROGRESS_INTERVAL_MS: u64 = 2000;
const PROGRESS_STEP_MIB: u64 = 64;

fn main(args: &[String]) -> u8 {
    let parts: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    if !parts.is_empty() && (parts[0] == "help" || parts[0] == "--help") {
        help();
        return 0;
    }
    if parts.first() == Some(&"list") {
        return cmd_list();
    }
    if parts.first() == Some(&"status") {
        return cmd_status();
    }

    let mut yes = false;
    let mut force = false;
    let mut prepare_v12 = false;
    let mut target: Option<String> = None;
    for p in &parts {
        if *p == "--yes" || *p == "-y" {
            yes = true;
        } else if *p == "--force" {
            force = true;
        } else if *p == "--prepare-v12" {
            prepare_v12 = true;
        } else if p.starts_with('-') {
            println!("soso-install: argumento desconocido {p}");
            return 2;
        } else if target.is_none() {
            target = Some((*p).into());
        } else {
            println!("soso-install: argumento desconocido {p}");
            return 2;
        }
    }

    if prepare_v12 && (force || target.is_none()) {
        println!("soso-install: --prepare-v12 requiere destino explícito y no admite --force");
        return 2;
    }
    let disks = match cargar_discos() {
        Ok(d) => d,
        Err(c) => return c,
    };

    let dst = match target {
        Some(ref token) => match resolver_disco(token, &disks) {
            Some(id) => id,
            None => {
                println!("soso-install: disco '{token}' no encontrado");
                imprimir_discos(&disks);
                return 1;
            }
        },
        None => {
            imprimir_discos(&disks);
            if disks.is_empty() {
                println!("soso-install: no hay discos");
                return 1;
            }
            if yes {
                println!("soso-install: indica el disco destino (id o nombre)");
                println!("  ejemplo: soso-install nvme1 --yes");
                return 2;
            }
            println!("Elige en qué disco instalar soso.");
            match pedir_destino(&disks) {
                Some(id) => id,
                None => return 1,
            }
        }
    };

    cmd_install(dst, yes, force, prepare_v12)
}

fn help() {
    println!(
        "soso-install — instalar soso en un disco NVMe (desde live USB)\n\
         \n\
         Uso:\n\
           soso-install                # lista discos y pide cuál\n\
           soso-install list           # discos, uso y particiones (sin instalar)\n\
           soso-install status         # estado de la entrada de arranque UEFI\n\
           soso-install <id|nombre> [--yes]\n\
           soso-install nvme0 --prepare-v12 [--yes]  # prepara v11 para conversión offline; no registra arranque\n\
           soso-install nvme1 [--yes]\n\
           soso-install <id|nombre> --force   # sobrescribir disco con otro SO\n\
         \n\
         El listado enseña para qué se usa cada disco (live, soso, Linux,\n\
         Windows, vacío) y si se puede elegir como destino. Nunca se toca el\n\
         pendrive de arranque; el destino tiene que ser NVMe.\n\
         \n\
         Al terminar, reinicia con el USB puesto: el shim UEFI registra la\n\
         entrada de arranque «soso». Después ya puedes quitar el USB.\n\
         \n\
         Plan B si tu firmware ignora entradas nuevas: desde Linux,\n\
         install-soso.sh --grub-only (partición SOSOINSTALL)."
    );
}

// ------------------------------------------------------------------ listado

fn cargar_discos() -> Result<Vec<DiskInfo>, u8> {
    let mut disks = [DiskInfo::default(); 8];
    let n = sys::disk_list(&mut disks);
    if n < 0 {
        println!("soso-install: disk_list errno {}", -n);
        return Err(1);
    }
    Ok(disks[..n as usize].to_vec())
}

fn cmd_list() -> u8 {
    match cargar_discos() {
        Ok(disks) => {
            imprimir_discos(&disks);
            println!("para instalar: soso-install  o  soso-install <id|nombre>");
            0
        }
        Err(c) => c,
    }
}

fn imprimir_discos(disks: &[DiskInfo]) {
    println!("id  nombre      tamaño  uso");
    if disks.is_empty() {
        println!("  (ningún disco)");
        return;
    }
    for d in disks {
        let name = disk_name(d);
        println!(
            "{:2}  {:8}  {:>10}  {}  [{}]",
            d.id,
            name,
            tamano_humano(d.sectors),
            uso_disco(d),
            nota_destino(d)
        );
        // Enseñar las particiones es la mitad del trabajo del instalador: es lo
        // que deja ver que un disco lleva un sistema ajeno antes de borrarlo.
        for line in partition_lines(d) {
            println!("      {line}");
        }
    }
    if !disks
        .iter()
        .any(|d| d.kind == DISK_KIND_NVME && d.flags & DISK_FLAG_BOOT == 0)
    {
        println!("no hay ningún NVMe donde instalar (soso solo escribe en NVMe)");
    }
}

fn leer_linea_tty() -> Option<String> {
    match Lector::new().siguiente() {
        Ok(s) => s,
        Err(_) => None,
    }
}

fn pedir_destino(disks: &[DiskInfo]) -> Option<u32> {
    print!("disco destino (id o nombre, q cancela): ");
    let typed: String = match leer_linea_tty() {
        Some(s) => s.trim().into(),
        None => {
            println!("cancelado");
            return None;
        }
    };
    if typed.is_empty() || typed == "q" || typed == "Q" {
        println!("cancelado");
        return None;
    }
    match resolver_disco(&typed, disks) {
        Some(id) => Some(id),
        None => {
            println!("soso-install: disco '{typed}' no encontrado");
            None
        }
    }
}

fn resolver_disco(token: &str, disks: &[DiskInfo]) -> Option<u32> {
    if let Ok(id) = token.parse::<u32>() {
        return disks.iter().find(|d| d.id == id).map(|d| d.id);
    }
    let lower = ascii_lower(token);
    disks
        .iter()
        .find(|d| ascii_lower(&disk_name(d)) == lower)
        .map(|d| d.id)
}

fn ascii_lower(s: &str) -> String {
    s.bytes().map(|b| b.to_ascii_lowercase() as char).collect()
}

fn tamano_humano(sectors: u64) -> String {
    let mib = sectors / 2048;
    if mib >= 1024 {
        let gib = mib / 1024;
        let dec = (mib % 1024) * 10 / 1024;
        if dec == 0 {
            alloc::format!("{gib} GiB")
        } else {
            alloc::format!("{gib}.{dec} GiB")
        }
    } else {
        alloc::format!("{mib} MiB")
    }
}

/// Una línea por partición: `p2  linux     64 MiB  sosofs`.
fn partition_lines(d: &DiskInfo) -> Vec<String> {
    let mut out = Vec::new();
    let Some((hdr, entries)) = read_gpt(d.id) else {
        return out;
    };
    for i in 0..hdr.num_entries as usize {
        let Some(e) = gptdisk::entry(&entries, &hdr, i) else {
            break;
        };
        if !gptdisk::entry_used(e) {
            continue;
        }
        let first = gptdisk::entry_first_lba(e);
        let last = gptdisk::entry_last_lba(e);
        let mib = last.saturating_sub(first).saturating_add(1) / 2048;
        let mut name = [0u8; 36];
        let n = gptdisk::entry_name_ascii(e, &mut name);
        let name = core::str::from_utf8(&name[..n]).unwrap_or("");
        out.push(alloc::format!(
            "p{}  {:<10} {:>7} MiB  {}",
            i + 1,
            gptdisk::type_label(&gptdisk::entry_type(e)),
            mib,
            name
        ));
    }
    out
}

fn disk_name(d: &DiskInfo) -> String {
    let end = d.name.iter().position(|&b| b == 0).unwrap_or(d.name.len());
    String::from_utf8_lossy(&d.name[..end]).into_owned()
}

/// Para qué se está usando el disco, según GPT y flags del kernel.
fn uso_disco(d: &DiskInfo) -> String {
    if d.flags & DISK_FLAG_BOOT != 0 {
        return "pendrive live (origen)".into();
    }
    if d.kind == DISK_KIND_USB {
        return "USB (solo lectura)".into();
    }
    if d.flags & DISK_FLAG_READONLY != 0 {
        return "protegido (solo lectura)".into();
    }
    if d.flags & DISK_FLAG_EMPTY != 0 {
        return "vacío".into();
    }
    if d.flags & DISK_FLAG_SOSO != 0 {
        return "soso instalado".into();
    }
    let tipos = tipos_particion(d);
    if tipos.is_empty() {
        return "sin GPT reconocible".into();
    }
    let win = tipos
        .iter()
        .any(|t| t.starts_with("windows") || *t == "ms-reserved");
    let linux = tipos.iter().any(|t| {
        matches!(
            *t,
            "linux" | "linux-root" | "linux-home" | "swap" | "lvm" | "raid"
        )
    });
    let lista = join_tipos(&tipos);
    if win && linux {
        alloc::format!("Linux y Windows ({lista})")
    } else if win {
        alloc::format!("Windows ({lista})")
    } else if linux {
        alloc::format!("Linux ({lista})")
    } else {
        alloc::format!("GPT ({lista})")
    }
}

fn tipos_particion(d: &DiskInfo) -> Vec<&'static str> {
    let mut out = Vec::new();
    let Some((hdr, entries)) = read_gpt(d.id) else {
        return out;
    };
    for i in 0..hdr.num_entries as usize {
        let Some(e) = gptdisk::entry(&entries, &hdr, i) else {
            break;
        };
        if !gptdisk::entry_used(e) {
            continue;
        }
        let label = gptdisk::type_label(&gptdisk::entry_type(e));
        if !out.iter().any(|x| *x == label) {
            out.push(label);
        }
    }
    out
}

fn join_tipos(tipos: &[&str]) -> String {
    let mut s = String::new();
    for (i, t) in tipos.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        s.push_str(t);
    }
    s
}

fn nota_destino(d: &DiskInfo) -> &'static str {
    if d.flags & DISK_FLAG_BOOT != 0 {
        return "no se toca";
    }
    if d.kind != DISK_KIND_NVME {
        return "no se puede instalar (solo NVMe)";
    }
    if d.flags & DISK_FLAG_READONLY != 0 { return "protegido — no se toca"; }
    let ajenas = foreign_partitions(d);
    if !disk_safe(d) || !ajenas.is_empty() {
        return "ocupado — --force para borrar";
    }
    if d.flags & DISK_FLAG_SOSO != 0 {
        return "reinstalar";
    }
    "se puede instalar"
}

fn disk_safe(d: &DiskInfo) -> bool {
    d.flags & DISK_FLAG_READONLY == 0 && (d.flags & DISK_FLAG_SOSO != 0 || d.flags & DISK_FLAG_EMPTY != 0)
}

/// Particiones que delatan otro sistema operativo (swap, LVM, Windows, raíces
/// Linux con GUID de tipo propio…). El live usa 0x8300 genérico, así que ese
/// tipo por sí solo no cuenta, y la p4 `SOSOINSTALL` (tipo 0700) tampoco.
fn foreign_partitions(d: &DiskInfo) -> Vec<String> {
    let mut out = Vec::new();
    let Some((hdr, entries)) = read_gpt(d.id) else {
        return out;
    };
    for i in 0..hdr.num_entries as usize {
        let Some(e) = gptdisk::entry(&entries, &hdr, i) else {
            break;
        };
        if !gptdisk::entry_used(e) {
            continue;
        }
        if gptdisk::entry_is_foreign(e) {
            let t = gptdisk::entry_type(e);
            out.push(alloc::format!("p{} {}", i + 1, gptdisk::type_label(&t)));
        }
    }
    out
}

// ------------------------------------------------------------------ GPT

/// Lee cabecera primaria y array de entradas de un disco.
fn read_gpt(id: u32) -> Option<(Header, Vec<u8>)> {
    let mut sec = [0u8; SECTOR];
    if sys::disk_read(id, 1, &mut sec) < 0 {
        return None;
    }
    let hdr = Header::parse(&sec).ok()?;
    let bytes = hdr.entries_bytes();
    let padded = bytes.div_ceil(SECTOR) * SECTOR;
    let mut entries = vec![0u8; padded];
    if sys::disk_read(id, hdr.entries_lba, &mut entries) < 0 {
        return None;
    }
    entries.truncate(bytes);
    Some((hdr, entries))
}

/// Adapta la GPT recién clonada al disco destino y devuelve el GUID de su ESP
/// —que es lo que el shim necesita para localizarla en el siguiente arranque—
/// y su primera LBA, que hace falta para finalizarla como instalación.
fn fix_gpt(
    id: u32,
    disk_sectors: u64,
    seed: u64,
    crecer: GrowRoot,
) -> Result<(Guid, u64), &'static str> {
    let (mut hdr, mut entries) = read_gpt(id).ok_or("no pude leer la GPT clonada")?;
    let bytes = hdr.entries_bytes();
    entries.resize(bytes.div_ceil(SECTOR) * SECTOR, 0);

    // El clon dejó el rootfs con el tamaño del live y lo de detrás ya copiado
    // `delta` sectores más allá: la tabla tiene que decir lo mismo.
    gptdisk::apply_grow_root(&hdr, &mut entries, GPT_ROOT, crecer.delta, disk_sectors);

    let plan: Plan =
        gptdisk::relayout(&mut hdr, &mut entries, disk_sectors).map_err(|_| "relayout")?;
    let mut rng = gptdisk::Rng::new(seed);
    gptdisk::reseed_guids(&mut hdr, &mut entries, &mut rng);

    let entrada_esp = gptdisk::entry(&entries, &hdr, 0).ok_or("sin partición 1")?;
    let esp = gptdisk::entry_unique(entrada_esp);
    let esp_lba = gptdisk::entry_first_lba(entrada_esp);

    // Respaldo primero y cabecera primaria al final: si se corta la corriente a
    // medias, el disco es un destino dedicado y se reinstala, pero al menos la
    // primaria vieja sigue describiendo algo coherente hasta el último paso.
    let backup = gptdisk::render_backup(&hdr, &entries, &plan);
    write_sectors(id, plan.backup_entries_lba, &entries)?;
    write_sectors(id, plan.backup_header_lba, &backup)?;

    let primary = gptdisk::render_primary(&hdr, &entries, &plan);
    write_sectors(id, plan.primary_entries_lba, &entries)?;

    let mut mbr = [0u8; SECTOR];
    if sys::disk_read(id, 0, &mut mbr) < 0 {
        return Err("no pude leer el MBR protector");
    }
    gptdisk::protective_mbr_fix(&mut mbr, disk_sectors);
    write_sectors(id, 0, &mbr)?;

    write_sectors(id, plan.primary_header_lba, &primary)?;
    Ok((esp, esp_lba))
}

fn write_sectors(id: u32, lba: u64, buf: &[u8]) -> Result<(), &'static str> {
    if sys::disk_write(id, lba, buf) < 0 {
        return Err("escritura de la GPT falló");
    }
    Ok(())
}

// ------------------------------------------------------------------ instalar

fn cmd_install(dst_id: u32, yes: bool, force: bool, prepare_v12: bool) -> u8 {
    let mut disks = [DiskInfo::default(); 8];
    let n = sys::disk_list(&mut disks);
    if n < 0 {
        println!("soso-install: disk_list errno {}", -n);
        return 1;
    }
    let list = &disks[..n as usize];
    let Some(src) = list.iter().find(|d| d.flags & DISK_FLAG_BOOT != 0) else {
        println!("soso-install: no hay disco de arranque live (¿arrancaste desde USB?)");
        return 1;
    };
    let Some(dst) = list.iter().find(|d| d.id == dst_id) else {
        println!("soso-install: disco destino id {dst_id} no encontrado");
        imprimir_discos(list);
        return 1;
    };
    if dst.kind != DISK_KIND_NVME {
        println!(
            "soso-install: destino debe ser NVMe (id {} es {})",
            dst.id,
            disk_name(dst)
        );
        return 1;
    }
    if dst.id == src.id {
        println!("soso-install: destino es el disco de arranque");
        return 1;
    }

    if dst.flags & DISK_FLAG_READONLY != 0 {
        println!("soso-install: destino protegido de solo lectura; ni --force permite escribir");
        return 1;
    }

    if prepare_v12 && (disk_name(dst)!="nvme0" || dst.flags & DISK_FLAG_EMPTY==0
        || src.kind!=DISK_KIND_USB) {
        println!("soso-install: preparación v12 sólo desde USB hacia nvme0 vacío");
        return 1;
    }
    let ajenas = foreign_partitions(dst);
    if !disk_safe(dst) || !ajenas.is_empty() {
        let name = disk_name(dst);
        if !ajenas.is_empty() {
            println!("soso-install: {name} tiene particiones de otro sistema:");
            for p in &ajenas {
                println!("    {p}");
            }
        } else {
            println!("soso-install: destino {name} tiene contenido ajeno a soso");
        }
        if !force {
            println!("  uso: {}", uso_disco(dst));
            println!("  para sobrescribirlo de todos modos: soso-install {name} --force");
            return 1;
        }
        print!("ATENCIÓN: sobrescribir {name}. Escribe \"{name}\" para confirmar: ");
        let typed: String = match leer_linea_tty() {
            Some(s) => s.trim().into(),
            None => {
                println!("cancelado");
                return 1;
            }
        };
        if typed != name {
            println!("cancelado (esperaba \"{name}\", recibí \"{typed}\")");
            return 1;
        }
    }

    if let Some(motivo) = ota_pendiente() {
        println!("soso-install: el origen tiene una actualización a medias ({motivo}).");
        println!(
            "  Clonarlo copiaría esa operación al destino, que arrancaría\n           \x20 intentando aplicar o revertir algo que no es suyo. Termina la\n           \x20 actualización (reinicia) o deshazla con «soso-update revertir»\n           \x20 y vuelve a instalar."
        );
        return 1;
    }

    let live_bytes = match read_live_bytes() {
        Some(b) => b,
        None => {
            println!("soso-install: falta /etc/soso-live.bytes");
            return 1;
        }
    };
    let copy_bytes = bytes_a_copiar(src.id, live_bytes);
    let sectors = copy_bytes.div_ceil(512);
    if dst.sectors < sectors {
        println!(
            "soso-install: destino pequeño ({} sectores, hacen falta {})",
            dst.sectors, sectors
        );
        return 1;
    }

    let crecer = plan_crecimiento(src.id, dst.sectors, sectors);
    if prepare_v12 {
        let Some((first,count))=root_range(src.id) else {
            println!("soso-install: raíz de origen inválida");
            return 1;
        };
        if first%SOSOFS_BLOCK_SECTORES!=0
            || count.checked_add(crecer.delta).is_none_or(|n|n%SOSOFS_BLOCK_SECTORES!=0)
            || legacy_headers(src.id,first,count).is_none() {
            println!("soso-install: preparación v12 requiere raíz v11 válida y alineada a 4 KiB");
            return 1;
        }
        println!("soso-install: preparando destino v11; conversión v12 posterior offline");
    }
    println!(
        "soso-install: {} (id {}) → {} (id {}), {} MiB",
        disk_name(src),
        src.id,
        disk_name(dst),
        dst.id,
        copy_bytes / (1024 * 1024)
    );
    if copy_bytes < live_bytes {
        println!(
            "  imagen live {} MiB — omitiendo {} MiB de cola vacía en modelos",
            live_bytes / (1024 * 1024),
            (live_bytes - copy_bytes) / (1024 * 1024)
        );
    }
    if crecer.delta > 0 {
        let antes = rootfs_sectores(src.id).unwrap_or(0);
        println!(
            "  rootfs: {} MiB → {} MiB (el resto del disco va a modelos)",
            antes / 2048,
            (antes + crecer.delta) / 2048
        );
    }
    println!("  destino: {} [{}]", uso_disco(dst), nota_destino(dst));

    if !yes {
        print!("¿Borrar destino e instalar? [y/N] ");
        let typed: String = match leer_linea_tty() {
            Some(s) => s.trim().into(),
            None => {
                println!("cancelado");
                return 1;
            }
        };
        let ans = typed.chars().next().unwrap_or('\0');
        if ans != 'y' && ans != 'Y' {
            println!("cancelado");
            return 1;
        }
    }

    // El sosofs de origen no puede cambiar mientras se copia. Desde U1 el
    // kernel escribe `/var/log` cada dos segundos sobre ese mismo rootfs, y un
    // commit de sosofs a mitad del clon deja en el destino un superbloque que
    // apunta a bloques que aún no se habían copiado.
    let pausado = sys::log_quiesce(true) >= 0;
    if !pausado {
        println!("soso-install: aviso: no pude pausar el log; el clon puede salir incoherente");
        if prepare_v12 { return 1; }
    }
    let before=if prepare_v12 {
        root_range(src.id).and_then(|(first,count)|legacy_headers(src.id,first,count).map(|h|(first,count,h)))
    } else {None};
    if prepare_v12 && before.is_none() {
        sys::log_quiesce(false);
        println!("soso-install: no pude certificar los superbloques del origen");
        return 1;
    }
    let mut copiado = clonar(src.id, dst.id, copy_bytes, crecer);
    if let Some((first,count,headers))=before.as_ref() {
        copiado &= legacy_headers(src.id,*first,*count).as_ref()==Some(headers)
            && legacy_headers(dst.id,*first,*count).as_ref()==Some(headers);
        if !copiado {println!("soso-install: el clon no conserva los superbloques estables del origen");}
    }
    if pausado {
        sys::log_quiesce(false);
    }
    if !copiado {
        return 1;
    }
    println!("soso-install: copia terminada");

    // Semilla de GUID: no hace falta calidad criptográfica, solo que el destino
    // no acabe con los mismos identificadores que el pendrive del que salió.
    let seed = (sys::uptime_ms() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ dst.sectors
        ^ (dst.id as u64) << 32;
    let (esp, esp_lba) = match fix_gpt(dst.id, dst.sectors, seed, crecer) {
        Ok(v) => v,
        Err(e) => {
            println!("soso-install: no pude reparar la GPT del destino: {e}");
            println!("  el disco tiene los datos pero no arrancará; reinstala");
            return 1;
        }
    };
    println!(
        "soso-install: GPT ajustada al disco ({} MiB) — ESP {esp}",
        dst.sectors / 2048
    );

    if prepare_v12 && !certified_staging_gpt(dst.id,dst.sectors) {
        println!("soso-install: GPT destino no certificada para v12; no registro arranque");
        return 1;
    }
    finalizar_instalacion(dst.id, esp_lba, &esp);
    if prepare_v12 {
        if !verify_installed_identity(dst.id,esp_lba,&esp) {
            println!("soso-install: identidad de instalación no verificable; no registro arranque");
            return 1;
        }
        println!("V12_INSTALL_STAGED_V11: destino preparado, no convertido ni registrado");
        println!("Apaga el equipo. La conversión v12 y el kernel candidato requieren mantenimiento offline.");
        return 0;
    }

    println!();
    pedir_arranque(&esp, dst);
    0
}

/// ¿Hay una actualización en vuelo en el buzón del origen? Devuelve el motivo.
///
/// Una instalación que hereda un buzón a medias arranca intentando aplicar o
/// revertir un kernel que no es el suyo, con un backup que se quedó en el USB.
fn ota_pendiente() -> Option<&'static str> {
    use soso_update_core::{Mailbox, MailboxCmd};
    let mut buf = vec![0u8; soso_update_core::UPD_MAILBOX_SIZE];
    let n = sys::upd_read(UPD_WHICH_MAILBOX, 0, &mut buf);
    if n <= 0 {
        // Sin buzón legible no hay operación que heredar.
        return None;
    }
    let texto = core::str::from_utf8(&buf[..n as usize]).unwrap_or("");
    match Mailbox::parse(texto).cmd {
        MailboxCmd::Kernel { .. } => Some("kernel preparado, sin reiniciar"),
        MailboxCmd::Probando { .. } => Some("kernel a prueba, sin confirmar"),
        MailboxCmd::Revertir => Some("reversión pedida, sin reiniciar"),
        MailboxCmd::Idle | MailboxCmd::Ok { .. } | MailboxCmd::Revertido { .. } => None,
    }
}

/// Preparation is intentionally not conversion. Generic raw writes must
/// never be allowed to continue after v12 protection markers appear.
fn root_range(id:u32)->Option<(u64,u64)> {
    let (h,e)=read_gpt(id)?;
    let root=gptdisk::entry(&e,&h,GPT_ROOT)?;
    if !gptdisk::entry_used(root) {return None;}
    let first=gptdisk::entry_first_lba(root);
    let count=gptdisk::entry_last_lba(root).checked_sub(first)?.checked_add(1)?;
    Some((first,count))
}

fn legacy_headers(id:u32,first:u64,count:u64)->Option<Vec<u8>> {
    if count<2*SOSOFS_BLOCK_SECTORES {return None;}
    let mut data=vec![0u8;8192];
    if sys::disk_read(id,first,&mut data)!=8192 {return None;}
    for slot in data.chunks_exact(4096) {
        let sb=sosofs::layout::Superblock::parse(slot.try_into().ok()?)?;
        if sb.block_count.get()>count/SOSOFS_BLOCK_SECTORES {return None;}
    }
    Some(data)
}

fn certified_staging_gpt(id:u32,sectors:u64)->bool {
    let read=|lba:u64|->Option<(Header,Vec<u8>)> {
        let mut sec=[0u8;SECTOR];
        if sys::disk_read(id,lba,&mut sec)!=SECTOR as i64 {return None;}
        let h=gptdisk::validate_header(&sec,sectors,lba).ok()?;
        // Bound memory and the transfer size before trusting on-disk fields.
        if h.num_entries==0 || h.num_entries>512 {return None;}
        let len=usize::try_from(h.entries_sectors()).ok()?.checked_mul(SECTOR)?;
        if len>CHUNK {return None;}
        let mut e=vec![0u8;len];
        if sys::disk_read(id,h.entries_lba,&mut e)!=len as i64 {return None;}
        gptdisk::validate_entries(&sec,&h,&e).ok()?;
        Some((h,e))
    };
    let Some((a,e))=read(1) else {return false;};
    let Some((b,f))=sectors.checked_sub(1).and_then(read) else {return false;};
    if gptdisk::validate_mirror(&a,&e,&b,&f).is_err(){return false;}
    let Some(root)=gptdisk::entry(&e,&a,GPT_ROOT) else {return false;};
    let Some(esp)=gptdisk::entry(&e,&a,0) else {return false;};
    if !gptdisk::entry_used(root) || !gptdisk::entry_used(esp)
        || Some(gptdisk::entry_type(root))!=Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4")
        || Some(gptdisk::entry_type(esp))!=Guid::parse("C12A7328-F81F-11D2-BA4B-00A0C93EC93B") {return false;}
    let first=gptdisk::entry_first_lba(root);
    let Some(count)=gptdisk::entry_last_lba(root).checked_sub(first).and_then(|n|n.checked_add(1))
        else {return false;};
    first%SOSOFS_BLOCK_SECTORES==0 && count%SOSOFS_BLOCK_SECTORES==0
        && legacy_headers(id,first,count).is_some()
}

fn verify_installed_identity(id:u32,esp_lba:u64,esp:&Guid)->bool {
    let Ok(mut vol)=Volumen::abrir(ParticionDisco{id,primera_lba:esp_lba}) else {return false;};
    let Ok(slot)=vol.localizar(b"SOSOMODE",b"TXT",soso_update_core::UPD_MODE_SIZE) else {return false;};
    let mut buf=vec![0u8;soso_update_core::UPD_MODE_SIZE];
    if vol.dispositivo().leer(slot.data_lba,&mut buf).is_err(){return false;}
    soso_update_core::identity::resolver(Some(&buf),&alloc::format!("{esp}")).puede_retirar_fatlog()
}

// ------------------------------------------------- finalizar la instalación

/// Acceso por sectores a una partición del disco destino, que no está montada.
/// Los LBA son relativos al inicio de la partición, como espera `espfat-core`.
struct ParticionDisco {
    id: u32,
    primera_lba: u64,
}

impl Sectores for ParticionDisco {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FatError> {
        if sys::disk_read(self.id, self.primera_lba + lba, buf) < 0 {
            return Err(FatError::Io);
        }
        Ok(())
    }
    fn escribir(&mut self, lba: u64, buf: &[u8]) -> Result<(), FatError> {
        if sys::disk_write(self.id, self.primera_lba + lba, buf) < 0 {
            return Err(FatError::Io);
        }
        Ok(())
    }
}

/// Convierte el clon en una **instalación**: declara su identidad y retira el
/// log de la ESP.
///
/// Sin esto el destino es un live con otros GUID: seguiría escribiendo
/// `SOSOLOG.TXT` y nadie sabría, al arrancar, que ya no es un medio de
/// diagnóstico. `/var/log` no hay que crearlo: el kernel lo hace en el primer
/// arranque, dentro del sosofs que se acaba de copiar.
fn finalizar_instalacion(id: u32, esp_lba: u64, esp: &Guid) {
    let mut vol = match Volumen::abrir(ParticionDisco { id, primera_lba: esp_lba }) {
        Ok(v) => v,
        Err(e) => {
            println!("soso-install: aviso: no pude leer la ESP del destino ({e:?});");
            println!("  arrancará, pero seguirá comportándose como un live");
            return;
        }
    };

    // 1) Identidad. El GUID es el **nuevo**, el del destino: si algún día se
    //    vuelve a clonar este disco, la copia se detectará como ajena.
    let fecha = fecha_de_hoy();
    let registro = soso_update_core::ModeRecord::nuevo(
        soso_update_core::BootMode::Installed,
        &fecha,
        &alloc::format!("{esp}"),
        1,
    );
    match registro.format() {
        Ok(bytes) => {
            let escrito = vol
                .localizar(b"SOSOMODE", b"TXT", soso_update_core::UPD_MODE_SIZE)
                .map_err(|e| alloc::format!("{e:?}"))
                .and_then(|slot| {
                    // Ranura, no sector: el registro se divide en ranuras de 1 KiB.
                    let ranura = registro.ranura() * soso_update_core::SLOT_SIZE;
                    let mut buf = vec![b'\n'; soso_update_core::UPD_MODE_SIZE];
                    buf[ranura..ranura + bytes.len()].copy_from_slice(&bytes);
                    vol.dispositivo()
                        .escribir(slot.data_lba, &buf)
                        .map_err(|e| alloc::format!("{e:?}"))
                });
            match escrito {
                Ok(()) => println!("soso-install: destino declarado como instalación"),
                Err(e) => println!(
                    "soso-install: aviso: no pude escribir SOSOMODE.TXT ({e}); \
                     el destino seguirá tratándose como live"
                ),
            }
        }
        Err(e) => println!("soso-install: aviso: SOSOMODE.TXT no cabe ({e:?})"),
    }

    // 2) El log de la ESP se **borra**, no se pone a ceros: a ceros la entrada
    //    de directorio sigue ahí y la instalación seguiría teniendo su
    //    SOSOLOG.TXT. El live conserva el suyo: esto es el disco destino.
    match vol.borrar(b"SOSOLOG ", b"TXT") {
        Ok(()) => println!("soso-install: SOSOLOG.TXT retirado de la ESP del destino"),
        Err(FatError::NoEncontrado) => {}
        Err(e) => println!("soso-install: aviso: no pude retirar SOSOLOG.TXT ({e:?})"),
    }

    // 3) Estados transitorios heredados del live que no significan nada en el
    //    destino: la petición de arranque es del USB, no suya.
    let _ = vol.borrar(b"SOSOBOOT", b"TXT");
}

/// Fecha de hoy en ISO, o vacío si el reloj no es utilizable: una fecha
/// inventada en el registro de una instalación no ayuda a nadie.
fn fecha_de_hoy() -> String {
    let mut ts = libsoso::abi::Timespec::default();
    if sys::clock_gettime(libsoso::abi::CLOCK_REALTIME, &mut ts) < 0 {
        return String::new();
    }
    let secs = ts.tv_sec as u64;
    // Sin RTC válido el kernel devuelve uptime, que no es una fecha.
    if secs < 1_600_000_000 {
        return String::new();
    }
    let dias = secs / 86400;
    let resto = secs % 86400;
    let (y, m, d) = civil_desde_dias(dias);
    alloc::format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        resto / 3600,
        (resto % 3600) / 60,
        resto % 60
    )
}

fn civil_desde_dias(dias: u64) -> (u64, u64, u64) {
    let z = dias as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as u64, m as u64, d as u64)
}

/// Cuánto estirar el rootfs del destino (ver `gptdisk::plan_grow_root`). Si no se puede
/// leer la GPT del origen o no hay sitio, el clon sale como siempre.
fn plan_crecimiento(src_id: u32, dst_sectors: u64, copy_sectors: u64) -> GrowRoot {
    match read_gpt(src_id) {
        Some((hdr, entries)) => {
            gptdisk::plan_grow_root(&hdr, &entries, GPT_ROOT, dst_sectors, copy_sectors)
        }
        None => GrowRoot {
            head_sectors: 0,
            delta: 0,
        },
    }
}

/// Tamaño actual de la partición del rootfs en el origen, en sectores.
fn rootfs_sectores(src_id: u32) -> Option<u64> {
    let (hdr, entries) = read_gpt(src_id)?;
    let e = gptdisk::entry(&entries, &hdr, GPT_ROOT)?;
    Some(gptdisk::entry_last_lba(e) - gptdisk::entry_first_lba(e) + 1)
}

/// Copia `bytes` desde LBA 0. Si hay que estirar el rootfs, lo que va detrás de él
/// (SOSOINSTALL y modelos) se copia `crecer.delta` sectores más allá.
/// Tramo `[inicio, fin)` de sectores del rootfs del origen que no hace falta
/// copiar: lo que queda en p2 detrás del último bloque que usa sosofs. En el
/// live el volumen crece hasta llenar la p2 (con holgura de varios GiB para los
/// `--skip-models`), y casi todo eso está libre. Lo que haya en el destino en
/// ese tramo da igual: sosofs no lee un bloque libre sin escribirlo antes.
fn hueco_rootfs(src_id: u32) -> Option<(u64, u64)> {
    let (hdr, entries) = read_gpt(src_id)?;
    let e = gptdisk::entry(&entries, &hdr, GPT_ROOT)?;
    let (first, last) = (gptdisk::entry_first_lba(e), gptdisk::entry_last_lba(e));
    let por_bloque = SOSOFS_BLOCK_SECTORES;
    let usados = sosofs::uso::bloques_en_uso(|b, buf: &mut [u8; 4096]| {
        sys::disk_read(src_id, first + b * por_bloque, buf) >= 0
    })?;
    let inicio = first + usados * por_bloque;
    if inicio > last {
        return None;
    }
    Some((inicio, last + 1))
}

fn clonar(src_id: u32, dst_id: u32, bytes: u64, crecer: GrowRoot) -> bool {
    // En el heap, no en la pila: la pila de usuario son 64 KiB.
    let mut buf = vec![0u8; CHUNK];
    let start_ms = sys::uptime_ms();
    let mut prog = Progreso {
        start_ms,
        last_ms: start_ms,
        last_done: 0,
    };
    let total_sectores = bytes / SECTOR as u64;
    let (cabeza, desplazar) = if crecer.delta > 0 && crecer.head_sectors <= total_sectores {
        (crecer.head_sectors, crecer.delta)
    } else {
        (total_sectores, 0)
    };
    // (origen, destino, sectores). La cola libre del rootfs no se copia.
    let mut tramos: Vec<(u64, u64, u64)> = Vec::new();
    match hueco_rootfs(src_id) {
        Some((h0, h1)) if h1 <= cabeza => {
            println!(
                "  rootfs: omito {} MiB libres de la partición",
                (h1 - h0) / 2048
            );
            tramos.push((0, 0, h0));
            tramos.push((h1, h1, cabeza - h1));
        }
        _ => tramos.push((0, 0, cabeza)),
    }
    tramos.push((cabeza, cabeza + desplazar, total_sectores - cabeza));
    let bytes: u64 = tramos.iter().map(|t| t.2 * SECTOR as u64).sum();
    let mut hecho = 0u64;
    for (src_lba, dst_lba, sectores) in tramos {
        if !copiar_tramo(
            src_id, dst_id, src_lba, dst_lba, sectores, &mut buf, &mut hecho, bytes, &mut prog,
        ) {
            return false;
        }
    }
    imprimir_progreso(bytes, bytes, start_ms);
    true
}

struct Progreso {
    start_ms: i64,
    last_ms: i64,
    last_done: u64,
}

#[allow(clippy::too_many_arguments)]
fn copiar_tramo(
    src_id: u32,
    dst_id: u32,
    mut src_lba: u64,
    mut dst_lba: u64,
    sectores: u64,
    buf: &mut [u8],
    hecho: &mut u64,
    total: u64,
    prog: &mut Progreso,
) -> bool {
    let mut left = sectores as usize * SECTOR;
    while left > 0 {
        let chunk = left.min(CHUNK) / SECTOR * SECTOR;
        if chunk == 0 {
            break;
        }
        if sys::disk_read(src_id, src_lba, &mut buf[..chunk]) < 0 {
            println!("soso-install: lectura falló en LBA {src_lba}");
            return false;
        }
        if sys::disk_write(dst_id, dst_lba, &buf[..chunk]) < 0 {
            println!("soso-install: escritura falló en LBA {dst_lba}");
            return false;
        }
        src_lba += (chunk / SECTOR) as u64;
        dst_lba += (chunk / SECTOR) as u64;
        left -= chunk;
        *hecho += chunk as u64;
        let now = sys::uptime_ms();
        let step_bytes = PROGRESS_STEP_MIB * 1024 * 1024;
        if now.saturating_sub(prog.last_ms) >= PROGRESS_INTERVAL_MS as i64
            || hecho.saturating_sub(prog.last_done) >= step_bytes
        {
            imprimir_progreso(*hecho, total, prog.start_ms);
            prog.last_ms = now;
            prog.last_done = *hecho;
        }
    }
    true
}

fn imprimir_progreso(done: u64, total: u64, start_ms: i64) {
    let mib_done = done / (1024 * 1024);
    let mib_total = total / (1024 * 1024);
    let elapsed_ms = sys::uptime_ms().saturating_sub(start_ms).max(1) as u64;
    let speed = (done as f64 / (1024.0 * 1024.0)) / (elapsed_ms as f64 / 1000.0);
    let pct = if total > 0 { done * 100 / total } else { 100 };
    println!("  {pct}%  {mib_done} / {mib_total} MiB  ({speed:.1} MiB/s)");
}

/// Cuántos bytes copiar desde LBA 0: prefijo hasta el fin de los modelos
/// empaquetados (sin la cola vacía de p3 ni la GPT de respaldo de la imagen).
/// Si no puede leer sosomfs, usa `fallback` (`/etc/soso-live.bytes`).
fn bytes_a_copiar(src_id: u32, fallback: u64) -> u64 {
    let Some((hdr, entries)) = read_gpt(src_id) else {
        return fallback;
    };
    let Some(p3_first) = models_part_first_lba(&hdr, &entries) else {
        return fallback;
    };
    let Some(sb) = read_mfs_superblock(src_id, p3_first) else {
        return fallback;
    };
    let Some(catalog) = read_mfs_catalog(src_id, p3_first, &sb) else {
        return fallback;
    };
    let used_in_part = next_free_lba(&sb, &catalog) * MFS_BLOCK as u64;
    let total = p3_first * SECTOR as u64 + used_in_part;
    if total == 0 || total > fallback {
        fallback
    } else {
        total
    }
}

/// Primera LBA (512 B) de la partición de modelos: en el live es la de mayor
/// `first_lba` (p3 va detrás de ESP, rootfs y SOSOINSTALL).
fn models_part_first_lba(hdr: &Header, entries: &[u8]) -> Option<u64> {
    let mut best = None;
    for i in 0..hdr.num_entries as usize {
        let Some(e) = gptdisk::entry(entries, hdr, i) else {
            break;
        };
        if !gptdisk::entry_used(e) {
            continue;
        }
        let first = gptdisk::entry_first_lba(e);
        if best.is_none_or(|b| first > b) {
            best = Some(first);
        }
    }
    best
}

fn read_mfs_superblock(disk_id: u32, part_first: u64) -> Option<sosomfs::Superblock> {
    let mut best: Option<sosomfs::Superblock> = None;
    for slot in 0..sosomfs::SUPERBLOCK_SLOTS {
        let mut block = [0u8; MFS_BLOCK];
        let lba = part_first + slot * SECTORS_PER_MFS_BLOCK;
        if disk_read_exact(disk_id, lba, &mut block).is_err() {
            continue;
        }
        if let Ok(sb) = parse_superblock(&block) {
            if best.as_ref().is_none_or(|b| sb.generation > b.generation) {
                best = Some(sb);
            }
        }
    }
    best
}

fn read_mfs_catalog(
    disk_id: u32,
    part_first: u64,
    sb: &sosomfs::Superblock,
) -> Option<Catalog> {
    let nblocks = sb.catalog_blocks as usize;
    if nblocks == 0 || nblocks > 256 {
        return None;
    }
    let mut cat_bytes = vec![0u8; nblocks * MFS_BLOCK];
    for i in 0..nblocks {
        let block_lba = sb.catalog_bucket_root + i as u64;
        let gpt_lba = part_first + block_lba * SECTORS_PER_MFS_BLOCK;
        let off = i * MFS_BLOCK;
        if disk_read_exact(disk_id, gpt_lba, &mut cat_bytes[off..off + MFS_BLOCK]).is_err() {
            return None;
        }
    }
    Catalog::parse(&cat_bytes).ok()
}

fn disk_read_exact(disk_id: u32, lba: u64, buf: &mut [u8]) -> Result<(), ()> {
    if buf.len() % SECTOR != 0 || buf.is_empty() {
        return Err(());
    }
    if sys::disk_read(disk_id, lba, buf) < 0 {
        Err(())
    } else {
        Ok(())
    }
}

// ------------------------------------------------------------ arranque UEFI

const BOOTREQ_HEAD: &str = "SOSOBOOT v1";

/// Deja la petición en `SOSOBOOT.TXT` de la ESP del USB. Lo lee el shim en el
/// siguiente arranque, que sí está en contexto UEFI y puede tocar la NVRAM.
fn pedir_arranque(esp: &Guid, dst: &DiskInfo) {
    let payload = alloc::format!(
        "{BOOTREQ_HEAD}\nINSTALL {esp}\ndisco {} id {}\n",
        disk_name(dst),
        dst.id
    );
    let r = sys::bootreq_write(payload.as_bytes());
    if r < 0 {
        println!("=== Falta un paso: hacer arrancable el disco ===");
        println!(
            "No pude escribir SOSOBOOT.TXT en la ESP del USB (errno {}).\n\
             El disco está instalado, pero nadie ha registrado la entrada de\n\
             arranque. Opciones:\n\
           \x20 - elegir el disco directamente en el menú de arranque de la placa\n\
           \x20   (F12 / Boot menu): la ESP tiene EFI\\BOOT\\BOOTX64.EFI\n\
           \x20 - desde Linux: install-soso.sh --grub-only",
            -r
        );
        return;
    }
    println!("=== Último paso: reinicia con el USB puesto ===");
    println!(
        "Petición de arranque anotada en SOSOBOOT.TXT (ESP del USB).\n\
         \n\
         1) Reinicia SIN quitar el pendrive.\n\
         2) El shim UEFI registrará la entrada de arranque «soso» apuntando a\n\x20  \
            la ESP {esp} del disco {}.\n\
         3) Apaga, quita el USB y arranca: «soso» estará en el menú de la placa.\n\
         \n\
         Comprueba con: soso-install status",
        disk_name(dst)
    );
}

fn cmd_status() -> u8 {
    let mut buf = [0u8; 512];
    let n = sys::bootreq_read(&mut buf);
    if n < 0 {
        println!("soso-install: sin SOSOBOOT.TXT en la ESP (errno {})", -n);
        return 1;
    }
    let text = core::str::from_utf8(&buf[..n as usize]).unwrap_or("");
    let mut vacio = true;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        vacio = false;
        println!("{line}");
    }
    if vacio {
        println!("soso-install: sin petición de arranque pendiente");
    }
    0
}

// ------------------------------------------------------------------ varios

fn read_live_bytes() -> Option<u64> {
    let fd = sys::open("/etc/soso-live.bytes", O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut buf = [0u8; 32];
    let n = sys::read(fd as u64, &mut buf);
    let _ = sys::close(fd as u64);
    if n <= 0 {
        return None;
    }
    let s = core::str::from_utf8(&buf[..n as usize]).ok()?;
    s.trim().parse().ok()
}
