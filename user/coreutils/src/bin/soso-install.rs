//! Instala soso en un NVMe desde el live USB, con raíz v12.
//!
//! El live es de donde salen los archivos, no una imagen que clonar: el disco
//! recibe su propia tabla de particiones, una partición de arranque nueva y el
//! sistema archivo a archivo. Lo hace `soso-install-core`; aquí están el plan
//! que se enseña, el permiso y las syscalls.
//!
//! De una instalación anterior sólo se conservan los modelos y las redes WiFi.
//! Un disco con otro sistema exige `--force` y escribir su nombre; uno con una
//! raíz v12, escribir su nombre, y el kernel sólo lo permite desde un USB.
//!
//! El último paso, la entrada de arranque UEFI, no lo puede dar el kernel (no
//! hay Runtime Services tras `ExitBootServices`): la petición se deja en
//! `SOSOBOOT.TXT` de la ESP del USB y la ejecuta el shim al reiniciar.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};
use gptdisk::{Guid, Header};
use libsoso::abi::{
    DISK_FLAG_BOOT, DISK_FLAG_EMPTY, DISK_FLAG_READONLY, DISK_FLAG_SOSO, DISK_KIND_NVME, DISK_KIND_USB, DiskInfo,
    O_RDONLY, UPD_WHICH_MAILBOX,
};
use libsoso::linea::Lector;
use libsoso::{print, println, sys};
use soso_install_core::{self as core_install, Disk, IoError, Layout, Personal, PlanError, Source, State, Step, Target};

libsoso::entry!(main);

const SECTOR: usize = 512;
/// La instalación monta dos sistemas de archivos: los 64 KiB de la pila
/// principal son pocos.
const PILA: usize = 1024 * 1024;
const PROGRESS_INTERVAL_MS: i64 = 2000;

fn main(args: &[String]) -> u8 {
    let parts: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    if !parts.is_empty() && (parts[0] == "help" || parts[0] == "--help") {
        help();
        return 0;
    }
    if let Some(codigo) = con_permiso(args) {
        return codigo;
    }
    if parts.first() == Some(&"list") {
        return cmd_list();
    }
    if parts.first() == Some(&"status") {
        return cmd_status();
    }

    let mut yes = false;
    let mut force = false;
    let mut borrar_modelos = false;
    let mut target: Option<String> = None;
    for p in &parts {
        if *p == "--yes" || *p == "-y" {
            yes = true;
        } else if *p == "--force" {
            force = true;
        } else if *p == "--borrar-modelos" {
            borrar_modelos = true;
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

    cmd_install(dst, yes, force, borrar_modelos)
}

/// En un live v12 la sesión no llega a los discos: el kernel lo permite sólo a
/// este programa, y al lanzarlo. `None` si ya tiene permiso.
fn con_permiso(args: &[String]) -> Option<u8> {
    use libsoso::abi::{CAP_DISK_READ, CAP_DISK_WRITE, CAP_LOG_WRITE, CAP_SYSTEM_UPDATE, EACCES, EPERM};
    if sys::disk_list(&mut [DiskInfo::default(); 1]) != -EPERM {
        return None;
    }
    let mut argv = vec!["soso-install"];
    argv.extend(args.iter().map(String::as_str));
    let caps = CAP_DISK_READ | CAP_DISK_WRITE | CAP_SYSTEM_UPDATE | CAP_LOG_WRITE;
    Some(match libsoso::permisos::relanzar("/bin/soso-install", &argv, caps) {
        Ok(codigo) => codigo,
        Err(e) if e == -EPERM => {
            println!("soso-install: sólo root puede instalar");
            1
        }
        Err(e) if e == -EACCES => {
            println!("soso-install: este programa no es el que venía con el kernel; no le deja tocar los discos");
            1
        }
        Err(e) => {
            println!("soso-install: no pude pedir permiso para los discos (errno {})", -e);
            1
        }
    })
}

fn help() {
    println!(
        "soso-install — instalar soso en un disco NVMe (desde el live USB)\n\
         \n\
         Uso:\n\
           soso-install                # lista discos y pide cuál\n\
           soso-install list           # discos, uso y particiones (sin instalar)\n\
           soso-install status         # estado de la entrada de arranque UEFI\n\
           soso-install <id|nombre> [--yes]\n\
           soso-install nvme1 --borrar-modelos   # empezar también sin modelos\n\
           soso-install <id|nombre> --force      # disco con otro sistema\n\
         \n\
         Antes de tocar nada enseña qué se borra, qué se conserva y cómo queda\n\
         el disco. Al reinstalar se conservan los modelos y las redes WiFi; todo\n\
         lo demás se borra. Nunca se toca el pendrive de arranque.\n\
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
            format!("{gib} GiB")
        } else {
            format!("{gib}.{dec} GiB")
        }
    } else {
        format!("{mib} MiB")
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
        out.push(format!(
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
    if d.flags & DISK_FLAG_EMPTY != 0 {
        return "vacío".into();
    }
    match core_install::inspect(&mut Disco::de(d)).state {
        State::Other => {}
        State::Classic => return "soso instalado (v11)".into(),
        State::V12 => return "soso instalado (v12)".into(),
        State::Unfinished => return "instalación de soso sin terminar".into(),
        State::Converting => return "soso, conversión a v12 sin terminar".into(),
        State::Unknown => return "formato de soso desconocido".into(),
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
        format!("Linux y Windows ({lista})")
    } else if win {
        format!("Windows ({lista})")
    } else if linux {
        format!("Linux ({lista})")
    } else {
        format!("GPT ({lista})")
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
    if d.flags & DISK_FLAG_READONLY != 0 {
        return match core_install::inspect(&mut Disco::de(d)).state {
            State::V12 | State::Converting => "reinstalar — pide escribir su nombre",
            _ => "protegido — no se toca",
        };
    }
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
            out.push(format!("p{} {}", i + 1, gptdisk::type_label(&t)));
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

// ------------------------------------------------------------------ discos

const _: () = assert!(core_install::FENCE_NOTE == libsoso::abi::DISK_RETIRE_NOTE_AT);

/// Un disco por las syscalls raw.
struct Disco {
    id: u32,
    sectores: u64,
}

impl Disco {
    fn de(d: &DiskInfo) -> Self {
        Self { id: d.id, sectores: d.sectors }
    }
}

impl Disk for Disco {
    fn sectors(&self) -> u64 {
        self.sectores
    }
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), IoError> {
        if sys::disk_read(self.id, lba, buf) < 0 { Err(IoError) } else { Ok(()) }
    }
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), IoError> {
        let r = sys::disk_write(self.id, lba, buf);
        if r < 0 {
            println!("soso-install: escribir {} sectores en {lba}: errno {}", buf.len() / SECTOR, -r);
            return Err(IoError);
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), IoError> {
        if sys::disk_flush(self.id) < 0 { Err(IoError) } else { Ok(()) }
    }
}

// ------------------------------------------------------------------ instalar

fn cmd_install(dst_id: u32, yes: bool, force: bool, borrar_modelos: bool) -> u8 {
    let disks = match cargar_discos() {
        Ok(d) => d,
        Err(c) => return c,
    };
    let Some(src) = disks.iter().find(|d| d.flags & DISK_FLAG_BOOT != 0 && d.kind != DISK_KIND_NVME) else {
        println!("soso-install: arranca desde el live USB para instalar");
        return 1;
    };
    let Some(dst) = disks.iter().find(|d| d.id == dst_id) else {
        println!("soso-install: disco destino id {dst_id} no encontrado");
        imprimir_discos(&disks);
        return 1;
    };
    let name = disk_name(dst);
    if dst.id == src.id {
        println!("soso-install: destino es el disco de arranque");
        return 1;
    }
    if dst.kind != DISK_KIND_NVME {
        println!("soso-install: destino debe ser NVMe (id {} es {name})", dst.id);
        return 1;
    }

    let antes = core_install::inspect(&mut Disco::de(dst));
    let protegido = dst.flags & DISK_FLAG_READONLY != 0;
    if antes.state == State::Unknown || protegido && !matches!(antes.state, State::V12 | State::Converting) {
        println!("soso-install: {name} está protegido y no sé qué contiene; ni --force permite escribir");
        return 1;
    }
    let ajenas = foreign_partitions(dst);
    let ajeno = !ajenas.is_empty() || antes.state == State::Other && dst.flags & DISK_FLAG_EMPTY == 0;
    if ajeno {
        if ajenas.is_empty() {
            println!("soso-install: destino {name} tiene contenido ajeno a soso");
        } else {
            println!("soso-install: {name} tiene particiones de otro sistema:");
            for p in &ajenas {
                println!("    {p}");
            }
        }
        if !force {
            println!("  uso: {}", uso_disco(dst));
            println!("  para sobrescribirlo de todos modos: soso-install {name} --force");
            return 1;
        }
    }
    if let Some(motivo) = ota_pendiente() {
        println!("soso-install: el live tiene una actualización a medias ({motivo}).");
        println!("  Su kernel y sus archivos pueden no ser de la misma versión: reinicia para");
        println!("  terminarla, o deshazla con «soso-update revertir», y vuelve a instalar.");
        return 1;
    }

    let de = match core_install::source(&mut Disco::de(src)) {
        Ok(de) => de,
        Err(e) => {
            println!("soso-install: {e}");
            return 1;
        }
    };
    let conservar = antes.models.filter(|_| !borrar_modelos);
    let nuevos = de.models.map_or(0, |m| m.sectors());
    let reparto = match core_install::plan(dst.sectors, de.root_used_sectors, conservar, nuevos) {
        Ok(l) => l,
        Err(PlanError::DiskTooSmall(n)) => {
            println!("soso-install: {name} es pequeño: hacen falta {}", tamano_humano(n));
            return 1;
        }
        Err(PlanError::ModelsInTheWay) => {
            println!("soso-install: los modelos de {name} no dejan sitio para el sistema delante de ellos");
            println!("  para instalar sin conservarlos: soso-install {name} --borrar-modelos");
            return 1;
        }
    };
    let wifi = core_install::wifi(&core_install::wifi_in_esp(&mut Disco::de(src), de.esp), &antes.wifi);
    ensenar_plan(&name, dst, &antes, &de, &reparto, ajeno, &wifi);

    // Con otro sistema o una raíz v12 no basta con --yes ni con una tecla.
    let permiso = if ajeno || protegido {
        print!("Escribe \"{name}\" para borrarlo e instalar: ");
        leer_linea_tty().is_some_and(|s| s.trim() == name)
    } else {
        yes || {
            print!("¿Borrar destino e instalar? [y/N] ");
            leer_linea_tty().is_some_and(|s| matches!(s.trim(), "y" | "Y" | "s" | "S"))
        }
    };
    if !permiso {
        println!("cancelado: no he tocado {name}");
        return 1;
    }

    let mut propio = Personal {
        seed: 0,
        host_key: [0; 32],
        host_mldsa: [0; 32],
        wifi,
        date: fecha_de_hoy(),
        now: segundos(),
    };
    let mut semilla = [0u8; 8];
    for b in [&mut semilla[..], &mut propio.host_key, &mut propio.host_mldsa] {
        if sys::getrandom(b) != b.len() as i64 {
            println!("soso-install: el sistema no da números aleatorios para las claves");
            return 1;
        }
    }
    propio.seed = u64::from_le_bytes(semilla);

    if protegido {
        let r = antes.disk_guid.map_or(-libsoso::abi::EINVAL, |g| sys::disk_retire(dst.id, &g.0, propio.wifi.as_bytes()));
        if r < 0 {
            println!("soso-install: el kernel no permite reinstalar en {name} (errno {})", -r);
            return 1;
        }
    }
    // El kernel escribe /var/log en este mismo sistema cada dos segundos.
    let pausado = sys::log_quiesce(true) >= 0;
    let mut t = Trabajo {
        live: Disco::de(src),
        de,
        destino: Disco::de(dst),
        reparto,
        propio,
        fin: Err("no pude crear el hilo de instalación"),
    };
    if let Ok(h) = libsoso::thread::spawn_que_vuelve(trabajar, &mut t as *mut Trabajo as u64, PILA) {
        let _ = h.join();
    }
    if pausado {
        sys::log_quiesce(false);
    }
    match t.fin {
        Ok(hecho) => {
            println!("soso-install: instalación terminada: {} archivos, raíz v12, verificada", hecho.files);
            println!();
            pedir_arranque(&hecho.esp_guid, dst);
            0
        }
        Err(e) => {
            println!("soso-install: {e}");
            println!("  {name} quedó con la instalación sin terminar y no arrancará. Repite:");
            println!("  soso-install {name}");
            if reparto.keep_models {
                println!("  Los modelos siguen intactos.");
            }
            1
        }
    }
}

struct Trabajo {
    live: Disco,
    de: Source,
    destino: Disco,
    reparto: Layout,
    propio: Personal,
    fin: Result<core_install::Installed, core_install::Failure>,
}

extern "C" fn trabajar(t: u64) {
    // SAFETY: quien crea el hilo espera a que acabe sin tocar el Trabajo.
    let t = unsafe { &mut *(t as *mut Trabajo) };
    let mut ultimo = (Step::Publish, 0i64);
    t.fin = core_install::install(&mut t.live, &t.de, &mut t.destino, &t.reparto, &t.propio, &mut |paso, hecho, total| {
        let ahora = sys::uptime_ms();
        let nuevo = paso != ultimo.0;
        if !nuevo && ahora - ultimo.1 < PROGRESS_INTERVAL_MS && hecho < total {
            return;
        }
        ultimo = (paso, ahora);
        let que = match paso {
            Step::Table => "particiones",
            Step::Boot => "arranque",
            Step::Files => "archivos",
            Step::Models => "modelos",
            Step::Verify => "comprobando lo escrito",
            Step::Publish => "activando el sistema",
        };
        if total == 0 {
            println!("  {que}…");
        } else {
            // Los archivos cuentan en bytes y los modelos en sectores: sólo %.
            println!("  {que}: {}%", hecho * 100 / total);
        }
    });
}

fn ensenar_plan(name: &str, dst: &DiskInfo, antes: &Target, de: &Source, l: &Layout, ajeno: bool, wifi: &str) {
    println!("soso-install: instalar {} en {name} ({})", version(), tamano_humano(dst.sectors));
    let borra = match antes.state {
        _ if ajeno => "TODO el disco, con el otro sistema que contiene",
        State::Other => "nada: el disco está vacío",
        State::Unfinished => "la instalación que quedó sin terminar",
        _ => "la instalación de soso: programas, ajustes, /home y claves SSH",
    };
    println!("  se borra:    {borra}");
    let redes = wifi.lines().filter(|l| l.starts_with("ssid=")).count();
    match (l.keep_models, antes.models.is_some()) {
        (true, _) => println!("  se conserva: los modelos y {redes} red(es) WiFi"),
        (false, true) => println!("  se borran también los modelos; redes WiFi: {redes}"),
        (false, false) => println!("  redes WiFi:  {redes}"),
    }
    println!("  quedará así:");
    println!("    arranque  {:>10}", tamano_humano(l.esp.sectors()));
    println!("    sistema   {:>10}  v12, {} ocupados", tamano_humano(l.root.sectors()), tamano_humano(de.root_used_sectors));
    if let Some(m) = l.models {
        let que = match (l.keep_models, de.models) {
            (true, _) => "sin tocar",
            (false, Some(_)) => "copiados del live",
            (false, None) => "vacía",
        };
        println!("    modelos   {:>10}  {que}", tamano_humano(m.sectors()));
    }
}

fn version() -> String {
    let mut buf = [0u8; 512];
    let fd = sys::open("/etc/soso-release", O_RDONLY);
    if fd < 0 {
        return "soso".into();
    }
    let n = sys::read(fd as u64, &mut buf).max(0) as usize;
    let _ = sys::close(fd as u64);
    let v = core::str::from_utf8(&buf[..n]).ok().and_then(|t| t.lines().find_map(|l| l.strip_prefix("version=")));
    format!("soso {}", v.unwrap_or("(versión desconocida)"))
}

/// ¿Hay una actualización en vuelo en el buzón del live? Devuelve el motivo.
fn ota_pendiente() -> Option<&'static str> {
    use soso_update_core::{Mailbox, MailboxCmd};
    let mut buf = vec![0u8; soso_update_core::UPD_MAILBOX_SIZE];
    let n = sys::upd_read(UPD_WHICH_MAILBOX, 0, &mut buf);
    if n <= 0 {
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

/// Segundos desde 1970, o 0 sin reloj utilizable.
fn segundos() -> u64 {
    let mut ts = libsoso::abi::Timespec::default();
    if sys::clock_gettime(libsoso::abi::CLOCK_REALTIME, &mut ts) < 0 {
        return 0;
    }
    // Sin RTC válido el kernel devuelve uptime, que no es una fecha.
    if ts.tv_sec < 1_600_000_000 { 0 } else { ts.tv_sec as u64 }
}

/// Fecha de hoy en ISO, o vacío si el reloj no es utilizable: una fecha
/// inventada en el registro de una instalación no ayuda a nadie.
fn fecha_de_hoy() -> String {
    let secs = segundos();
    if secs == 0 {
        return String::new();
    }
    let dias = secs / 86400;
    let resto = secs % 86400;
    let (y, m, d) = civil_desde_dias(dias);
    format!(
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

// ------------------------------------------------------------ arranque UEFI

const BOOTREQ_HEAD: &str = "SOSOBOOT v1";

/// Deja la petición en `SOSOBOOT.TXT` de la ESP del USB. Lo lee el shim en el
/// siguiente arranque, que sí está en contexto UEFI y puede tocar la NVRAM.
fn pedir_arranque(esp: &Guid, dst: &DiskInfo) {
    let payload = format!(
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
