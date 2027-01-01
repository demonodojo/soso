//! Descarga e instala actualizaciones de soso desde GitHub Releases.

#![no_std]
#![no_main]

extern crate alloc;

mod cliente;
mod net;

use alloc::format;
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use libsoso::{print, println, sys};
use soso_abi::{O_RDONLY, O_WRONLY, UPD_WHICH_KERNEL, UPD_WHICH_MAILBOX, UPD_WHICH_META, UPD_WHICH_KERNEL_STAGE, UPD_WHICH_KERNEL_STAGE_META};
use soso_update_core::canal::{self, Conf, Origen};
use soso_update_core::descarga::{self, Etapa};
use soso_update_core::txn::journal::{Contenido, Medidor};
use soso_update_core::txn::punto::{crear_punto, Almacen, Cambio, CrearError, Punto};
use soso_update_core::txn::bootrec::{BootRecord, Decision};
use soso_update_core::txn::journal::{Accion, Entrada, Journal, Progreso};
use soso_update_core::txn::{TxnState,TxnEvent};
use soso_update_core::txn::TxnId;
use soso_update_core::compat::{CompatError, Equipo};
use soso_update_core::hash::{hex_sha256, Hasher};
use soso_update_core::kernel_apply::VueltaKernel;
use soso_update_core::kernel_meta::KernelMeta;
use soso_update_core::manifest::{self, FileEntry, Manifest};
use soso_update_core::migracion;
use soso_update_core::oferta::{self, Oferta};
use soso_update_core::mailbox::Mailbox;
use soso_update_core::plan::{self, Span};
use soso_update_core::semver::{self, SemVer};

libsoso::entry!(main);

const SECTOR: usize = 512;
const CHUNK: usize = 64 * 1024;
/// Buffer de lectura para hashear ficheros ya instalados.
const HASH_BUF: usize = 256 * 1024;

fn es_interrupcion(msg: &str) -> bool {
    msg == net::ERR_INTERRUPCION
}

fn salir_interrumpido(liberar_exclusion: bool) -> u8 {
    if liberar_exclusion {
        soltar_exclusion();
    }
    println!("soso-update: interrumpido (Ctrl-C)");
    libsoso::logln!("actualiza: interrumpido (Ctrl-C)");
    130
}

fn main(args: &[String]) -> u8 {
    let mut parts: Vec<String> = args.to_vec();
    // `--traza` vale para cualquier subcomando y se quita antes de repartir.
    if let Some(i) = parts.iter().position(|p| p == "--traza") {
        parts.remove(i);
        net::encender_traza();
    }
    let cmd = parts.first().map(|s| s.as_str()).unwrap_or("aplicar");
    let rest: &[String] = parts.get(1..).unwrap_or(&[]);
    // Query policy before manifest download, staging or confirmation.
    // Unknown older kernels keep the legacy path; a known disabled
    // policy or a malformed response never enables an update.
    match ota_policy() {
        // Installed v12 root. Reading SOSOTXN.BIN needs SystemUpdate, which an
        // SSH session gets per run with `capa SystemUpdate -- soso-update`
        // (docs/PLAN-CAPACIDADES-SSH.md). The kernel gates every write and
        // PID 1 confirms, so no saldar_acreditacion here.
        OtaPolicy::Native => match cmd {
            "comprobar" | "aplicar" if native_layout_present() => {}
            "comprobar" | "aplicar" => {
                println!("soso-update: hace falta permiso para actualizar el sistema");
                println!("  prueba: capa SystemUpdate -- soso-update {cmd}");
                return 1;
            }
            "help" | "--help" | "-h" => {}
            "estado" => return estado_nativo(),
            "autocomprobar" => return autocomprobar(),
            "revertir" if native_layout_present() => return cmd_revertir_nativo(rest),
            "revertir" => {
                println!("soso-update: hace falta permiso para volver a la versión anterior");
                println!("  prueba: capa SystemUpdate -- soso-update revertir");
                return 1;
            }
            other => {
                println!("soso-update: «{other}» todavía no existe con el disco en SosoFS v12");
                return 1;
            }
        },
        OtaPolicy::PrimaryOffline => {
            if cmd=="estado" {
                println!("OTA Primary: mantenimiento offline; actualización y arranque OTA aún no habilitados");
                return 0;
            }
            if matches!(cmd,"help"|"--help"|"-h") { print_usage();return 0; }
            println!("soso-update: Primary requiere un coordinador autenticado; no se usa el actualizador convencional");
            return 1;
        },
        OtaPolicy::Disabled | OtaPolicy::Unreadable => {
            if cmd=="estado" {
                println!("OTA: deshabilitada (raíz protegida o política no disponible)");
                println!("  (un live no se actualiza: se graba uno nuevo)");
                mostrar_conversion();
                return 0;
            }
            if matches!(cmd,"help"|"--help"|"-h") { print_usage();return 0; }
            println!("soso-update: OTA deshabilitada; no se prepara ni modifica ninguna operación");
            return 1;
        }
        OtaPolicy::Legacy => saldar_acreditacion(),
    }
    let mut parts = parts.clone();
    if parts.is_empty() { parts.push("aplicar".into()); }
    if matches!(cmd, "comprobar" | "aplicar") || cmd.starts_with('-') {
        match cliente::comprobar(&mut parts, ota_policy() == OtaPolicy::Native) {
            cliente::Paso::Seguir => {}
            cliente::Paso::Hecho(codigo) => return codigo,
        }
    }
    let cmd = parts.first().map(|s| s.as_str()).unwrap_or("aplicar");
    let rest: &[String] = parts.get(1..).unwrap_or(&[]);
    match cmd {
        "estado" => cmd_estado(),
        "comprobar" => cmd_comprobar(rest),
        "aplicar" => cmd_aplicar(rest),
        "revertir" => cmd_revertir(rest),
        "transicion" | "transición" => cmd_transicion(rest),
        "recuperar" => cmd_recuperar(rest),
        "convertir" => cmd_convertir(rest),
        "help" | "--help" | "-h" => {
            print_usage();
            0
        }
        other if other.starts_with('-') => cmd_aplicar(&parts),
        other => {
            println!("soso-update: subcomando desconocido {other}");
            print_usage();
            2
        }
    }
}

/// Salda la decisión pendiente antes de mirar o tocar el registro de arranque.
///
/// Que este programa esté corriendo **es** la prueba de que el arranque llegó a
/// userland, que es lo único que init espera para acreditarlo. Hacerlo aquí
/// arregla dos cosas: `estado` deja de enseñar un «probando» eterno en un
/// sistema que evidentemente arrancó, y sobre todo se acaba la carrera por la
/// secuencia —init y este programa componiendo cada uno su registro a partir de
/// la misma lectura y escribiendo los dos en la misma ranura, con lo que la
/// vuelta atrás que acabábamos de prometer podía perderse—.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum OtaPolicy { Legacy, Native, PrimaryOffline, Disabled, Unreadable }
fn ota_policy() -> OtaPolicy {
    use soso_abi::{UPD_WHICH_POLICY,UPD_POLICY_SIZE};
    let mut bytes=[0;UPD_POLICY_SIZE];
    let n=sys::upd_read(UPD_WHICH_POLICY,0,&mut bytes);
    parse_ota_policy(n,&bytes)
}
fn parse_ota_policy(n:i64,bytes:&[u8;soso_abi::UPD_POLICY_SIZE])->OtaPolicy {
    use soso_abi::{UPD_POLICY_SIZE,UPD_POLICY_DISABLED,UPD_POLICY_LEGACY,UPD_POLICY_NATIVE,UPD_POLICY_PRIMARY_OFFLINE};
    if n==-(soso_abi::EINVAL as i64) || n==-(soso_abi::ENOTSUP as i64) {
        return OtaPolicy::Legacy; // additive selector on an older kernel
    }
    if n!=UPD_POLICY_SIZE as i64 {return OtaPolicy::Unreadable;}
    let exact=|value:&[u8]|bytes.starts_with(value)&&bytes[value.len()..].iter().all(|&b|b==0);
    if exact(UPD_POLICY_DISABLED) {OtaPolicy::Disabled}
    else if exact(UPD_POLICY_LEGACY) {OtaPolicy::Legacy}
    else if exact(UPD_POLICY_NATIVE) {OtaPolicy::Native}
    else if exact(UPD_POLICY_PRIMARY_OFFLINE) {OtaPolicy::PrimaryOffline}
    else {OtaPolicy::Unreadable}
}

#[cfg(test)]
mod a1_policy_tests {
    use super::*;
    use soso_abi::{UPD_POLICY_SIZE,UPD_POLICY_DISABLED,UPD_POLICY_LEGACY};
    #[test]
    fn exact_policy_and_old_kernel_fallback() {
        let mut bytes=[0;UPD_POLICY_SIZE];
        bytes[..UPD_POLICY_DISABLED.len()].copy_from_slice(UPD_POLICY_DISABLED);
        assert_eq!(parse_ota_policy(UPD_POLICY_SIZE as i64,&bytes),OtaPolicy::Disabled);
        bytes[UPD_POLICY_SIZE-1]=1;
        assert_eq!(parse_ota_policy(UPD_POLICY_SIZE as i64,&bytes),OtaPolicy::Unreadable);
        bytes.fill(0);
        bytes[..UPD_POLICY_LEGACY.len()].copy_from_slice(UPD_POLICY_LEGACY);
        assert_eq!(parse_ota_policy(UPD_POLICY_SIZE as i64,&bytes),OtaPolicy::Legacy);
        assert_eq!(parse_ota_policy(16,&bytes),OtaPolicy::Unreadable);
        bytes.fill(0);
        bytes[..soso_abi::UPD_POLICY_NATIVE.len()].copy_from_slice(soso_abi::UPD_POLICY_NATIVE);
        assert_eq!(parse_ota_policy(UPD_POLICY_SIZE as i64,&bytes),OtaPolicy::Native);
        bytes.fill(0);
        let primary=soso_abi::UPD_POLICY_PRIMARY_OFFLINE;
        bytes[..primary.len()].copy_from_slice(primary);
        assert_eq!(parse_ota_policy(UPD_POLICY_SIZE as i64,&bytes),OtaPolicy::PrimaryOffline);
        bytes[UPD_POLICY_SIZE-1]=1;
        assert_eq!(parse_ota_policy(UPD_POLICY_SIZE as i64,&bytes),OtaPolicy::Unreadable);
        assert_eq!(parse_ota_policy(-soso_abi::EIO,&bytes),OtaPolicy::Unreadable);
        assert_eq!(parse_ota_policy(-soso_abi::EINVAL,&bytes),OtaPolicy::Legacy);
    }
}

/// La lanza PID 1 en el arranque de prueba de una actualización: ¿podría este
/// programa instalar la siguiente? Que haya arrancado ya prueba que el kernel
/// nuevo le concede el permiso. No mira la red, que puede faltar sin culpa de
/// nadie, ni escribe nada.
fn autocomprobar() -> u8 {
    // Failing undoes the update, and the inventory also fails when somebody
    // writes in /etc while it is being read: one bad reading is not enough.
    for intento in 0..3 {
        if intento > 0 { let _ = sys::sleep_ms(2000); }
        let fallo = if !native_layout_present() { "no puedo leer el registro de arranque" }
            else if read_release().is_none() { "no puedo leer la versión instalada" }
            else {
                match native_inventory() {
                    Ok(_) => return 0,
                    Err(e) => e,
                }
            };
        println!("soso-update: {fallo}");
    }
    1
}

fn saldar_acreditacion() {
    let _ = sys::txn_confirm();
}

fn print_usage() {
    println!("uso:");
    println!("  soso-update estado");
    println!("  soso-update comprobar [--local DIR] [--channel dev|stable]");
    println!("  soso-update aplicar [--forzar] [--sin-kernel] [--local DIR] [--channel dev|stable]");
    println!("  soso-update revertir");
    println!("  soso-update transicion [--disco <id>]   (--disco, sólo desde el live)");
    println!("  soso-update recuperar --disco <id> [--pedir]   (desde el live)");
    println!("  soso-update convertir --experimental [--yes] | --cancelar   (disco a SosoFS v12)");
}

/// De qué disco arrancó el sistema — mismo `sys::disk_list` + `DISK_FLAG_BOOT`
/// que usa `soso-install` para clasificar discos, aquí sólo para informar.
fn medio_arranque() -> &'static str {
    let mut discos = [soso_abi::DiskInfo::default(); 8];
    let n = sys::disk_list(&mut discos);
    if n <= 0 {
        return "desconocido";
    }
    discos[..n as usize]
        .iter()
        .find(|d| d.flags & soso_abi::DISK_FLAG_BOOT != 0)
        .map(|d| match d.kind {
            soso_abi::DISK_KIND_USB => "USB live (pendrive)",
            soso_abi::DISK_KIND_NVME => "disco instalado",
            soso_abi::DISK_KIND_VIRTIO => "virtio (prueba QEMU)",
            _ => "desconocido",
        })
        .unwrap_or("desconocido")
}

fn cmd_estado() -> u8 {
    println!("arranque: {}", medio_arranque());
    let rel = read_release();
    if let Some(r) = &rel {
        println!("rootfs: {} ({})", r.version, r.build);
    } else {
        println!("rootfs: (sin /etc/soso-release)");
    }
    let mut kbuf = [0u8; 128];
    let n = sys::version(&mut kbuf);
    if n > 0 {
        println!(
            "kernel: {}",
            core::str::from_utf8(&kbuf[..n as usize]).unwrap_or("?")
        );
    }
    // Vuelta atrás disponible (U5a/U5b): a qué versión se puede volver y si esa
    // copia se ha comprobado releyéndola.
    let puntos = puntos_guardados();
    if puntos.is_empty() {
        println!("vuelta atrás: ninguna guardada");
    } else {
        for p in &puntos {
            let mut almacen = AlmacenSoso { libre: u64::MAX };
            let estado = match verificar_punto(p, &mut almacen) {
                Ok(()) => "verificada",
                Err(_) => "INCOMPLETA",
            };
            println!(
                "vuelta atrás: {} ({}) — {} ficheros, {}",
                p.version,
                if p.build.is_empty() { "?" } else { &p.build },
                p.entradas.len(),
                estado
            );
        }
        // La otra vía existe justamente para cuando esto no se puede escribir:
        // decirla aquí, mientras el sistema arranca, es lo único que sirve.
        println!("  «soso-update revertir», o la entrada «soso — recuperar versión");
        println!("  anterior» del menú de arranque si el sistema no llega a arrancar");
    }
    // U6: lo primero que quiere saber quien mira `estado` es si su máquina
    // puede volver atrás, no cuántos huecos tiene la ESP.
    let faltas = migracion::diagnosticar(&inventario());
    if faltas.is_empty() {
        println!("transición: al día");
    } else if migracion::admite_recuperable(&faltas) {
        println!("transición: falta algo menor ({} cosas) — «soso-update transicion»", faltas.len());
    } else {
        println!("transición: esta instalación NO admite vuelta atrás todavía");
        println!("  detalle y arreglo: «soso-update transicion»");
    }

    let mut mbuf = [0u8; 4096];
    let mn = sys::upd_read(UPD_WHICH_MAILBOX, 0, &mut mbuf);
    if mn > 0 {
        let mb = Mailbox::parse(core::str::from_utf8(&mbuf[..mn as usize]).unwrap_or(""));
        println!("buzón: {:?}", mb.cmd);
    } else if mn == -libsoso::abi::ENOTSUP {
        println!("buzón: no disponible (reinicia: el kernel repone el hueco al arrancar)");
    }
    if file_exists("/etc/actualiza.estado") {
        if let Some(s) = read_file("/etc/actualiza.estado", 256) {
            println!("estado: {s}");
        }
    }
    mostrar_conversion();
    0
}

// ---------------------------------------------------- conversión a SosoFS v12

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Conversion { Disponible, NoDisponible, APrueba, Hecha }

/// Lo que este kernel sabe hacer con su raíz. Uno anterior no conoce la
/// consulta, y eso significa que tampoco atendería la petición.
fn estado_conversion()->Conversion {
    let mut bytes=[0;soso_abi::UPD_POLICY_SIZE];
    let n=sys::upd_read(soso_abi::UPD_WHICH_CONVERSION,0,&mut bytes);
    interpretar_conversion(n,&bytes)
}
fn interpretar_conversion(n:i64,bytes:&[u8;soso_abi::UPD_POLICY_SIZE])->Conversion {
    if n!=bytes.len() as i64 {return Conversion::NoDisponible;}
    let es=|v:&[u8]|bytes.starts_with(v)&&bytes[v.len()..].iter().all(|&b|b==0);
    if es(soso_abi::UPD_CONVERSION_AVAILABLE) {Conversion::Disponible}
    else if es(soso_abi::UPD_CONVERSION_TRIAL) {Conversion::APrueba}
    else if es(soso_abi::UPD_CONVERSION_NATIVE) {Conversion::Hecha}
    else {Conversion::NoDisponible}
}

fn mostrar_conversion() {
    match estado_conversion() {
        Conversion::Hecha=>{println!("disco: SosoFS v12");return;}
        Conversion::APrueba=>{
            println!("disco: SosoFS v12 a prueba; si no se acredita, el próximo arranque vuelve a v11");
            return;
        }
        _=>{}
    }
    let Some(texto)=read_file(soso_abi::CONVERSION_PATH,256) else {return;};
    if texto.as_bytes()==soso_abi::CONVERSION_REQUEST {
        println!("conversión a v12: pedida; se hará en el próximo arranque");
    } else if texto.as_bytes()==soso_abi::CONVERSION_REALIGNING {
        println!("conversión a v12: sin terminar; continúa en el próximo arranque");
    } else if texto.as_bytes()==soso_abi::CONVERSION_STARTED {
        println!("conversión a v12: se intentó y no llegó a acreditarse; el sistema sigue en v11");
    } else if texto.as_bytes()==soso_abi::CONVERSION_UNDONE_INTERRUPTED {
        println!("conversión a v12: preparación interrumpida; se restauró v11");
    } else if texto.as_bytes()==soso_abi::CONVERSION_UNDONE_TRIAL {
        println!("conversión a v12: el arranque de prueba no llegó a acreditarse; se restauró v11");
    } else if let Some(motivo)=texto.strip_prefix(soso_abi::CONVERSION_UNDONE_INCOHERENT_PREFIX) {
        println!("conversión a v12: registro de arranque incoherente ({}) ; se restauró v11", motivo.trim());
    } else if texto.as_bytes()==soso_abi::CONVERSION_UNDONE_INCOHERENT {
        println!("conversión a v12: el registro del arranque quedó incoherente; se restauró v11");
    } else if texto.as_bytes()==soso_abi::CONVERSION_UNDONE_NOT_MOUNTED {
        println!("conversión a v12: el kernel no pudo montar la raíz; se restauró v11");
    } else if texto.as_bytes()==soso_abi::CONVERSION_UNDONE_CONFIRMATION {
        println!("conversión a v12: falló la confirmación del arranque; se restauró v11");
    } else if let Some(motivo)=texto.strip_prefix(soso_abi::CONVERSION_REFUSED) {
        println!("conversión a v12: rechazada, {}",motivo.trim());
    }
}

/// Deja pedida la conversión. La hace el kernel en el próximo arranque, antes
/// de montar nada, y sólo una vez: consume la petición antes de empezar.
fn cmd_convertir(args:&[String])->u8 {
    let tiene=|n:&str|args.iter().any(|a|a==n);
    if let Some(otro)=args.iter().find(|a|!matches!(a.as_str(),"--experimental"|"--yes"|"--cancelar")) {
        println!("soso-update: opción desconocida {otro}");
        return 2;
    }
    if tiene("--cancelar") {
        if !file_exists(soso_abi::CONVERSION_PATH) {println!("no hay ninguna conversión pedida");return 0;}
        if sys::unlink(soso_abi::CONVERSION_PATH)<0 {
            println!("soso-update: no pude retirar la petición");
            return 1;
        }
        println!("conversión cancelada");
        return 0;
    }
    match estado_conversion() {
        Conversion::Disponible=>{}
        Conversion::Hecha|Conversion::APrueba=>{println!("este disco ya está en SosoFS v12");return 0;}
        Conversion::NoDisponible=>{
            println!("soso-update: aquí no se puede convertir el disco");
            println!("  hace falta soso instalado en un NVMe y un kernel que sepa hacerlo");
            return 1;
        }
    }
    // Sin vuelta atrás y con cosas por hacer: que nadie llegue sin saberlo.
    if !tiene("--experimental") {
        println!("soso-update: la conversión a SosoFS v12 es experimental");
        println!("  una vez que arranque bien no se puede volver a v11,");
        println!("  y todavía no se ha probado en ninguna máquina real");
        println!("  si aun así la quieres: soso-update convertir --experimental");
        return 1;
    }
    match leer_bootrec_para_mutacion() {
        Ok(None)=>{}
        Ok(Some(r)) if matches!(r.decision,Decision::Idle|Decision::Confirmado|Decision::Revertido)=>{}
        Ok(Some(_))=>{
            println!("soso-update: hay una actualización sin terminar; reinicia antes de convertir");
            return 1;
        }
        Err(e)=>{println!("soso-update: {e}");return 1;}
    }
    if !tiene("--yes") {
        println!("El próximo arranque convertirá el disco del sistema a SosoFS v12 y reiniciará.");
        println!("En instalaciones antiguas antes alinea la partición y reinicia una vez más.");
        println!("Si v12 no llega a funcionar, el siguiente arranque vuelve solo a v11.");
        println!("Una vez que arranque bien no hay vuelta a v11.");
        print!("¿Convertir? [s/N] ");
        let resp:String=match libsoso::linea::Lector::new().siguiente() {
            Ok(Some(t))=>t.trim().into(),
            _=>String::new(),
        };
        if !matches!(resp.chars().next(),Some('s'|'S'|'y'|'Y')) {
            println!("cancelado; no se ha escrito nada");
            return 0;
        }
    }
    let _=sys::unlink(soso_abi::CONVERSION_PATH);
    if escribir(soso_abi::CONVERSION_PATH,soso_abi::CONVERSION_REQUEST).is_err()
        || read_file_bytes(soso_abi::CONVERSION_PATH,64).as_deref()!=Some(soso_abi::CONVERSION_REQUEST) {
        println!("soso-update: no pude guardar la petición");
        return 1;
    }
    println!("conversión pedida: reinicia con «reboot»");
    0
}

#[cfg(test)]
mod conversion_tests {
    use super::*;
    #[test]
    fn only_an_exact_answer_offers_the_conversion() {
        let mut bytes=[0;soso_abi::UPD_POLICY_SIZE];
        bytes[..soso_abi::UPD_CONVERSION_AVAILABLE.len()].copy_from_slice(soso_abi::UPD_CONVERSION_AVAILABLE);
        assert_eq!(interpretar_conversion(512,&bytes),Conversion::Disponible);
        assert_eq!(interpretar_conversion(-soso_abi::EINVAL,&bytes),Conversion::NoDisponible);
        bytes[511]=1;
        assert_eq!(interpretar_conversion(512,&bytes),Conversion::NoDisponible);
    }
}

/// Lo que se sabe de las actualizaciones en un disco v12. La decisión sólo la
/// lee quien puede actualizar; lo demás es público.
fn estado_nativo()->u8 {
    if let Some(r)=read_release() {println!("versión: soso {} ({})",r.version,fecha_humana(&r.fecha));}
    mostrar_conversion();
    let mut raw=alloc::vec![0u8;soso_update_core::UPD_BOOTREC_NATIVE_SIZE];
    if sys::upd_read(soso_abi::UPD_WHICH_TXN_NATIVE,0,&mut raw)!=raw.len() as i64 {
        println!("última actualización: para verla, capa SystemUpdate -- soso-update estado");
        return 0;
    }
    use soso_update_core::txn::bootrec::{BoundBootRecord,Decision};
    match BoundBootRecord::pick(&raw) {
        Ok(bound)=>{
            let r=bound.decision();
            let como=match r.decision {
                Decision::Armado=>"preparada; se instala al reiniciar",
                Decision::Probando=>"instalada, a prueba",
                Decision::Confirmado=>"instalada y confirmada",
                Decision::Revertir=>"deshaciéndose",
                Decision::Revertido=>"deshecha; sigue la versión anterior",
                _=>"sin decisión",
            };
            println!("última actualización: {} → {}, {como}",r.version_anterior,r.version_nueva);
            if r.decision==Decision::Confirmado {
                println!("  para volver a {}: soso-update revertir",r.version_anterior);
            }
        }
        Err(_)=>println!("última actualización: ninguna desde que el disco es v12"),
    }
    0
}

fn native_layout_present()->bool {
    let mut image=alloc::vec![0u8;soso_update_core::UPD_BOOTREC_NATIVE_SIZE];
    sys::upd_read(soso_abi::UPD_WHICH_TXN_NATIVE,0,&mut image)==image.len() as i64
}

fn cmd_comprobar(args: &[String]) -> u8 {
    let opts = parse_opts(args);
    // El origen **antes** de ir a por el manifiesto: DNS, TLS y descarga pueden
    // tardar, y si no se dice nada hasta el final no hay forma de distinguir
    // «trabajando» de «colgado» —ni de saber a qué servidor fue—.
    println!("Buscando actualizaciones en {}…", origen_corto(&opts.origen));
    if opts.detalle {
        println!("  origen: {} [{}]", describe_origen(&opts.origen), opts.motivo);
    }
    let (man,manifest_bytes) = match load_manifest_con_bytes(&opts) {
        Ok(m) => m,
        Err(e) => {
            if es_interrupcion(e) {
                return salir_interrumpido(false);
            }
            println!("soso-update: {e}");
            return 1;
        }
    };
    if native_layout_present() {
        match cargar_metadata_release(&opts,manifest_bytes.as_bytes()) {
            Ok((metadata,raw))=>println!("Inventario OTA nativo verificado: {} rutas, SHA-256 {}",
                metadata.len(),soso_update_core::hex_sha256(&raw)),
            Err(e)=>{println!("soso-update: {e}");return 1;},
        }
    }
    let release = read_release();
    match &release {
        Some(r) => println!("Instalada:  soso {} ({})", r.version, fecha_humana(&r.fecha)),
        None => println!("Instalada:  no sé cuál (falta /etc/soso-release)"),
    }
    println!("Disponible: soso {} ({})", man.version_raw, fecha_humana(&man.fecha));
    if opts.detalle {
        if let Some(r) = &release {
            println!("  local:  {} ({}, {})", r.version, r.build, r.fecha);
        }
        println!("  remoto: {} ({}, {})", man.version_raw, man.build, man.fecha);
        if let Some(c) = &man.compat {
            println!("  perfil: {} — abi {} fs {}", c.perfil, c.abi, c.fs);
        }
    }
    let pendientes = listar_pendientes(&man.files);
    let kernel_nuevo = man.kernel_size > 0
        && read_release().map(|r| r.kernel) != Some(man.kernel_hash.clone());
    let hay_trabajo = !pendientes.is_empty() || kernel_necesita_actualizar(&man);
    let oferta = oferta_de(&man, release.as_ref(), hay_trabajo);
    match oferta {
        Oferta::Nueva => println!("Hay una versión nueva."),
        Oferta::AlDia => {
            println!("Ya tienes la última versión; no hay nada que hacer.");
            return 0;
        }
        Oferta::Reparar => println!(
            "Es la misma versión, pero hay ficheros instalados que no coinciden con ella: «soso-update aplicar» los repone."
        ),
        Oferta::Republicada => println!(
            "Es la misma versión, publicada de nuevo después de la tuya: «soso-update aplicar» la instala."
        ),
        Oferta::BuildDistinto => {
            println!("Es la misma versión con otro build, y no sé si es más nuevo que el tuyo.");
            println!("  «soso-update aplicar» no la instala salvo con --forzar.");
        }
        Oferta::Antigua => {
            println!("La versión publicada es más antigua que la tuya.");
            println!("  «soso-update aplicar» no la instala salvo con --forzar.");
        }
    }

    let mut total = 0u64;
    let mut partes: Vec<String> = Vec::new();
    if kernel_nuevo {
        total += man.kernel_size;
        partes.push(format!("el kernel ({})", humano(man.kernel_size)));
    }
    if !pendientes.is_empty() {
        let spans = plan::plan_spans(&pendientes, plan::GAP_MAX, plan::SPAN_MAX);
        let bytes = plan::plan_bytes(&spans);
        total += bytes;
        partes.push(format!(
            "{} {} del sistema que {} cambiado ({})",
            pendientes.len(),
            if pendientes.len() == 1 { "fichero" } else { "ficheros" },
            if pendientes.len() == 1 { "ha" } else { "han" },
            humano(bytes)
        ));
    }
    if partes.is_empty() {
        println!("No hace falta descargar nada.");
    } else {
        println!("Hay que descargar {}:", humano(total));
        for p in &partes {
            println!("  · {p}");
        }
        if !pendientes.is_empty() {
            println!(
                "  (sólo lo que cambia: la versión entera ocupa {})",
                humano(man.pack_size)
            );
        }
    }
    if opts.detalle {
        for f in &pendientes {
            println!("  ~ {} ({})", f.path, humano(f.size));
        }
        if kernel_nuevo {
            println!("  kernel: hash {}", &man.kernel_hash[..16]);
        }
    }
    if matches!(oferta, Oferta::Nueva | Oferta::Reparar | Oferta::Republicada) {
        let vuelta = release.as_ref().map(|r| r.version.as_str()).unwrap_or("la versión de ahora");
        println!("Para instalarla: soso-update aplicar");
        println!("  Descarga ahora; la instalación se hace al reiniciar, y si el arranque");
        println!("  nuevo falla la máquina vuelve sola a {vuelta}.");
        if !opts.detalle && !pendientes.is_empty() {
            println!("  Qué ficheros cambian: soso-update comprobar --detalle");
        }
    }
    0
}

/// Dónde se buscan las actualizaciones, en corto: `github.com/dueño/repo` en
/// vez de la URL de descarga entera.
fn origen_corto(o: &Origen) -> String {
    match o {
        Origen::Local(d) => format!("la carpeta {d}"),
        Origen::Remoto(u) => {
            let sin = u
                .trim_start_matches("https://")
                .trim_start_matches("http://");
            match sin.find("/releases/") {
                Some(i) => String::from(&sin[..i]),
                None => String::from(sin),
            }
        }
    }
}

/// `2026-12-05` → `5 dic 2026`. Lo que no tenga esa forma se deja como está.
fn fecha_humana(f: &str) -> String {
    const MESES: [&str; 12] = [
        "ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sep", "oct", "nov", "dic",
    ];
    let p: Vec<&str> = f.trim().split('-').collect();
    if p.len() == 3 {
        if let (Ok(a), Ok(m), Ok(d)) = (p[0].parse::<u32>(), p[1].parse::<usize>(), p[2].parse::<u32>()) {
            if (1..=12).contains(&m) {
                return format!("{d} {} {a}", MESES[m - 1]);
            }
        }
    }
    String::from(f.trim())
}

/// Load the publisher's detached A2 inventory. For GitHub releases the
/// expected digest comes from the release-assets API, never from hashing the
/// downloaded bytes; local bundles are explicitly trusted local input.
fn cargar_metadata_release(opts:&Opts,manifest_bytes:&[u8])
    ->Result<(soso_update_core::txn::metadata::release::ReleaseMetadata,Vec<u8>),String> {
    let path=opts.origen.artefacto("metadata.release.rec");
    let raw=match &opts.origen {
        Origen::Local(_)=>read_file_bytes(&path,soso_update_core::txn::history::MAX_RECORD)
            .ok_or_else(||"falta metadata.release.rec en el bundle local".to_string())?,
        Origen::Remoto(_)=>net::https_get_bytes(&path,None)
            .map_err(|e|format!("no pude descargar metadata.release.rec: {e}"))?,
    };
    if raw.len()>soso_update_core::txn::history::MAX_RECORD {
        return Err("metadata.release.rec supera el límite".into());
    }
    let expected=match &opts.origen {
        Origen::Local(_)=>soso_update_core::sha256(&raw),
        Origen::Remoto(base)=>net::release_asset_sha256(base,"metadata.release.rec")
            .map_err(|e|format!("no pude autenticar metadata.release.rec: {e}"))?,
    };
    let manifest_hash=soso_update_core::sha256(manifest_bytes);
    let metadata=soso_update_core::txn::metadata::release::ReleaseMetadata::admit(
        &raw,manifest_bytes,manifest_hash,expected)
        .map_err(|e|format!("inventario de release no válido: {e:?}"))?;
    Ok((metadata,raw))
}

fn cmd_aplicar(args: &[String]) -> u8 {
    let opts = parse_opts(args);
    let (man, man_bytes) = match load_manifest_con_bytes(&opts) {
        Ok(m) => m,
        Err(e) => {
            if es_interrupcion(e) {
                return salir_interrumpido(false);
            }
            println!("soso-update: {e}");
            return 1;
        }
    };
    let actual = read_release()
        .map(|r| r.version_parsed())
        .unwrap_or(SemVer {
            major: 0,
            minor: 0,
            patch: 0,
        });
    // No reinstalar a ciegas lo que esta máquina ya rechazó: sin esto, repetir
    // `aplicar` vuelve a armar lo mismo y se entra en el bucle de aplicar,
    // fallar y deshacer.
    if !opts.forzar {
        if let Some(rec) = leer_bootrec_actual() {
            if soso_update_core::txn::punto::candidata_fallida(
                rec.decision,
                &rec.version_nueva,
                &man.version_raw,
            ) {
                println!(
                    "soso-update: la versión {} ya se instaló y hubo que deshacerla",
                    man.version_raw
                );
                println!("  si aun así quieres intentarlo otra vez: --forzar");
                return 0;
            }
        }
    }
    if !opts.forzar {
        let release = read_release();
        match oferta_de(&man, release.as_ref(), manifiesto_tiene_trabajo(&man)) {
            Oferta::Nueva => {}
            Oferta::Reparar => println!(
                "soso-update: misma versión {} y build; repongo lo que no coincide con la release",
                man.version_raw
            ),
            Oferta::Republicada => println!(
                "soso-update: {} republicada ({}, {}) después de tu build",
                man.version_raw, man.build, man.fecha
            ),
            Oferta::AlDia => {
                println!("soso-update: ya estás en {} (usa --forzar)", man.version_raw);
                return 0;
            }
            Oferta::BuildDistinto => {
                let (build, fecha) = release
                    .as_ref()
                    .map(|r| (r.build.as_str(), r.fecha.as_str()))
                    .unwrap_or(("?", "?"));
                println!(
                    "soso-update: misma versión {}, pero la release es otro build ({}, {}) y aquí hay {} ({})",
                    man.version_raw, man.build, man.fecha, build, fecha
                );
                println!("  no sé cuál es más nuevo; no la instalo sin --forzar");
                return 0;
            }
            Oferta::Antigua => {
                println!(
                    "soso-update: la release {} es más antigua que la instalada {}.{}.{}; no la instalo sin --forzar",
                    man.version_raw, actual.major, actual.minor, actual.patch
                );
                return 0;
            }
        }
    }
    // Native v12 roots use the transactional A2 writer. Keep the legacy
    // v11 path below unchanged, and do not enter it for a native layout.
    if native_layout_present() {
        let lock=sys::txn_lock(soso_abi::TXN_LOCK_TOMAR,0);
        if lock<0 {
            println!("soso-update: no puedo bloquear la operación A2 (errno {})",-lock);
            return 1;
        }
        match native_prepare_and_arm_a2(&opts,&man,&man_bytes) {
            Ok(())=>{
                println!("soso-update: operación A2 durable y armada.");
                println!("  Reinicia con «reboot»: la máquina reinicia sola un par de veces más mientras la instala.");
                return 0;
            }
            Err(e)=>{
                println!("soso-update: preparación A2 rechazada: {e}");
                soltar_exclusion();
                return 1;
            }
        }
    }

    // U6: si esta máquina no tiene dónde escribir la decisión, no se puede
    // prometer vuelta atrás — y hay que decirlo **antes** de descargar y
    // respaldar, no al final, cuando el sistema ya está tocado.
    let faltas = migracion::diagnosticar(&inventario());
    if !migracion::admite_recuperable(&faltas) {
        println!("soso-update: esta instalación todavía no admite actualización recuperable");
        for f in faltas.iter().filter(|f| f.bloquea()) {
            println!("  {}", f.descripcion());
        }
        println!("  no actualizo: prefiero no tocar nada a dejarte sin camino de regreso");
        println!("  reinicia: al arrancar, el kernel repone los huecos que no midan lo justo");
        libsoso::logln!("actualiza: instalación sin huecos de transición; no aplico");
        return 1;
    }

    // La exclusión, lo primero: una segunda instancia tiene que plantarse
    // **antes** de bajarse doce megas para nada. Desde aquí y hasta el
    // reinicio, las rutas administradas son de esta operación.
    if let Err(e) = tomar_exclusion() {
        println!("soso-update: {e}");
        return 1;
    }
    // Reject incompatible releases before touching the status file, staging
    // downloads or creating a rollback point. Recheck under the transaction
    // lock at arming as well; --forzar never bypasses the persistent floor.
    let running = read_release().map(|r| r.version).unwrap_or_default();
    let preflight = leer_bootrec_para_mutacion().and_then(|rec| {
        if rec.as_ref().is_some_and(|r| !r.permite_version(&man.version_raw) || !r.permite_version(&running)) {
            Err("actualización incompatible con el suelo de versión")
        } else { Ok(()) }
    });
    if let Err(e) = preflight {
        println!("soso-update: {e}");
        soltar_exclusion();
        return 1;
    }
    write_file(
        "/etc/actualiza.estado",
        &format!("APLICANDO {}\n", man.version_raw),
    );
    // fd 3: el relato de la actualización queda en el log persistente, no sólo
    // en la consola de quien lanzó el comando.
    libsoso::logln!(
        "actualiza: aplicando {} sobre {}.{}.{} (build {})",
        man.version_raw,
        actual.major,
        actual.minor,
        actual.patch,
        man.build
    );

    // Sólo los ficheros que de verdad cambian. El resto del pack ni se pide.
    let cambian: Vec<FileEntry> = man
        .files
        .iter()
        .filter(|f| file_needs_update(f))
        .cloned()
        .collect();

    let etapa = match preparar_etapa(&man, &man_bytes) {
        Ok(d) => d,
        Err(e) => {
            if es_interrupcion(e) {
                return salir_interrumpido(true);
            }
            println!("soso-update: {e}");
            soltar_exclusion();
            return 1;
        }
    };

    // Lo que ya está bajado **y verificado** no se vuelve a pedir: es lo que
    // hace reanudable un corte de red o un reinicio a mitad.
    let pendientes = descarga::pendientes_de(&cambian, |f| etapa_lista(&etapa, f));
    let ya = cambian.len() - pendientes.len();
    if ya > 0 {
        println!("etapa: {ya} de {} ya descargados, reanudando", cambian.len());
    }

    if let Err(e) = comprobar_espacio(&man, &cambian, &pendientes) {
        if es_interrupcion(e) {
            return salir_interrumpido(true);
        }
        println!("soso-update: {e}");
        soltar_exclusion();
        return 1;
    }

    if pendientes.is_empty() {
        if cambian.is_empty() {
            println!("rootfs: sin cambios");
        }
    } else {
        let spans = plan::plan_spans(&pendientes, plan::GAP_MAX, plan::SPAN_MAX);
        let bytes = plan::plan_bytes(&spans);
        println!(
            "rootfs: {} de {} ficheros, {} de {} ({} {})",
            pendientes.len(),
            man.files.len(),
            humano(bytes),
            humano(man.pack_size),
            spans.len(),
            if spans.len() == 1 { "petición" } else { "peticiones" }
        );
        // Bajar **antes** de tocar nada: mientras dura esto, `/bin`, `/lib` y la
        // versión instalada siguen siendo las de siempre. Un corte aquí no deja
        // el sistema a medias, sólo la etapa incompleta.
        for span in &spans {
            if let Err(e) = bajar_span(&opts, &etapa, &pendientes, span) {
                if es_interrupcion(e) {
                    println!("  lo descargado se conserva: vuelve a lanzarlo para reanudar");
                    libsoso::logln!("actualiza: descarga interrumpida (Ctrl-C); etapa conservada");
                    return salir_interrumpido(true);
                }
                println!("soso-update: {e}");
                println!("  lo descargado se conserva: vuelve a lanzarlo para reanudar");
                libsoso::logln!("actualiza: descarga interrumpida ({e}); etapa conservada");
                soltar_exclusion();
                return 1;
            }
        }
    }

    // Antes de tocar el sistema: la vuelta atrás. Si no se puede crear y
    // verificar entera, no se actualiza (U5b).
    let punto = match preparar_punto(&man, &cambian) {
        Ok(p) => {
            println!(
                "punto: vuelta atrás a {} verificada ({} ficheros)",
                p.version,
                p.entradas.len()
            );
            reservar_para_restaurar(&p);
            p
        }
        Err(e) => {
            println!("soso-update: {e}");
            libsoso::logln!("actualiza: sin punto de recuperación ({e}); no aplico");
            soltar_exclusion();
            return 1;
        }
    };

    // Y ahora se **arma**: el cliente no escribe `/bin` ni `/lib`. Deja el
    // diario y el registro de arranque, y aplica el recuperador del kernel en
    // el siguiente arranque, antes de cargar firmware y antes de `/bin/init`.
    // Mientras tanto se puede seguir usando la versión de siempre.
    // La lista entera sólo con --detalle o si es corta: una versión nueva toca
    // cientos de ficheros y no le dicen nada a quien actualiza.
    const LISTA_CORTA: usize = 12;
    if opts.detalle || cambian.len() <= LISTA_CORTA {
        for f in &cambian {
            println!("  armado {} ({})", f.path, humano(f.size));
        }
    } else {
        let bytes: u64 = cambian.iter().map(|f| f.size).sum();
        println!(
            "  {} ficheros preparados ({}); la lista, con --detalle",
            cambian.len(),
            humano(bytes)
        );
    }
    if let Err(e) = armar(&opts, &man, &etapa, &cambian, &punto) {
        println!("soso-update: {e}");
        libsoso::logln!("actualiza: no pude armar la operación ({e})");
        soltar_exclusion();
        return 1;
    }
    // Armada: la exclusión deja de ser de este proceso y dura hasta el
    // reinicio, que es cuando se aplica. La ventana que hay que proteger va
    // del respaldo al reinicio, no de este `main` a su `return`.
    let _ = sys::txn_lock(soso_abi::TXN_LOCK_ARMADO, 0);

    let _ = sys::unlink("/etc/actualiza.estado");
    libsoso::logln!("actualiza: {} armada; falta reiniciar", man.version_raw);
    println!(
        "soso-update: listo — reinicia para instalar soso {}",
        man.version_raw
    );
    println!("  Hasta entonces sigues con la versión de ahora; la nueva se instala al");
    println!("  arrancar, y si ese arranque falla se vuelve solo a {}.", punto.version);
    0
}

fn file_size(path: &str) -> Option<u64> {
    let mut st = soso_abi::Stat {
        ino: 0,
        size: 0,
        mtime: 0,
        file_type: 0,
        _pad: [0u8; 7],
    };
    if sys::stat(path, &mut st) < 0 {
        return None;
    }
    Some(st.size)
}

/// SHA-256 de un fichero leyéndolo por trozos: el pico de RAM es el buffer, no
/// el fichero.
fn hash_file(path: &str) -> Option<String> {
    let fd = sys::open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut h = Hasher::new();
    let mut buf = alloc::vec![0u8; HASH_BUF];
    loop {
        let n = sys::read(fd as u64, &mut buf);
        if n < 0 {
            let _ = sys::close(fd as u64);
            return None;
        }
        if n == 0 {
            break;
        }
        h.update(&buf[..n as usize]);
    }
    let _ = sys::close(fd as u64);
    Some(h.finish_hex())
}

fn native_stat_same(a:&soso_abi::StatV12,b:&soso_abi::StatV12)->bool {
    a.ino==b.ino && a.size==b.size && a.mtime==b.mtime && a.uid==b.uid
        && a.gid==b.gid && a.nlink==b.nlink && a.mode==b.mode
        && a.file_type==b.file_type
}

fn native_fd_matches(fd:&soso_abi::Stat,path:&soso_abi::StatV12)->bool {
    fd.ino==path.ino && fd.size==path.size && fd.mtime==path.mtime
        && fd.file_type==path.file_type
}

fn native_component_valid(name:&str)->bool {
    !name.is_empty() && name!="." && name!=".." && name.len()<=soso_abi::NAME_MAX
        && !name.contains('/') && !name.as_bytes().contains(&0)
        && !name.chars().any(|c|c.is_control())
}

/// Enumerate one native directory and prove that the path still names the
/// same inode after the read. stat_v12 is lstat-like; fstat binds the opened
/// descriptor to that inode, so a symlink swap cannot redirect the scan.
fn native_directory_entries(path:&str)->Result<Vec<(String,u8,u64)>, &'static str> {
    let mut before=soso_abi::StatV12::default();
    if sys::stat_v12(path,&mut before)<0 || before.file_type!=soso_abi::FILE_TYPE_DIRECTORY {
        return Err("directorio nativo ausente, enlazado o ilegible");
    }
    let fd=sys::open(path,O_RDONLY);
    if fd<0 {return Err("no pude abrir un directorio nativo");}
    let mut opened=soso_abi::Stat::default();
    if sys::fstat(fd as u64,&mut opened)<0 || !native_fd_matches(&opened,&before) {
        let _=sys::close(fd as u64);
        return Err("el directorio cambió al abrirlo");
    }
    let result=(||->Result<Vec<(String,u8,u64)>, &'static str> {
        let mut entries=Vec::new();
        let mut names=alloc::collections::BTreeSet::new();
        let mut batch=[soso_abi::Dirent::default();32];
        loop {
            let n=sys::getdents(fd as u64,&mut batch);
            if n<0 {return Err("falló getdents durante el inventario");}
            if n==0 {break;}
            if n as usize%soso_abi::DIRENT_SIZE!=0 {
                return Err("getdents devolvió un registro parcial");
            }
            let count=(n as usize/soso_abi::DIRENT_SIZE).min(batch.len());
            for entry in &batch[..count] {
                if entry.name_len as usize>soso_abi::NAME_MAX {
                    return Err("nombre nativo demasiado largo");
                }
                let name=core::str::from_utf8(entry.name_bytes())
                    .map_err(|_|"nombre nativo no UTF-8")?;
                if name=="." || name==".." {continue;}
                if !native_component_valid(name) || !names.insert(String::from(name)) {
                    return Err("nombre nativo inválido o duplicado");
                }
                entries.push((name.into(),entry.file_type,entry.ino));
                if entries.len()>4*soso_update_core::txn::history::MAX_ENTRADAS {return Err("directorio nativo supera el límite");}
            }
        }
        Ok(entries)
    })();
    let after_fd_result={
        let mut after=soso_abi::Stat::default();
        sys::fstat(fd as u64,&mut after)>=0 && native_fd_matches(&after,&before)
    };
    let close=sys::close(fd as u64);
    let entries=result?;
    if close<0 || !after_fd_result {return Err("el directorio cambió durante el inventario");}
    let mut after=soso_abi::StatV12::default();
    if sys::stat_v12(path,&mut after)<0 || !native_stat_same(&before,&after) {
        return Err("el directorio cambió durante el inventario");
    }
    Ok(entries)
}

/// Read and hash one regular file while checking path/descriptor identity
/// and metadata before and after the read. Hard links and non-representable
/// ownership/modes are rejected instead of being silently flattened.

/// Read a local release artifact only after a stable descriptor/path/hash check.
fn leer_fichero_local(path:&str)->Option<Vec<u8>> {
    let mut stat=soso_abi::StatV12::default();
    if sys::stat_v12(path,&mut stat)<0 {return None;}
    let max=usize::try_from(stat.size).ok()?.checked_add(1)?;
    native_read_verified(path,max).ok()
}

fn native_file_image(path:&str,before:soso_abi::StatV12)
    ->Result<soso_update_core::txn::native_plan::FileImage, &'static str> {
    if before.file_type!=soso_abi::FILE_TYPE_REGULAR || before.nlink!=1
        || before.uid==u32::MAX || before.gid==u32::MAX || before.mode&!0o777!=0 {
        return Err("fichero nativo enlazado o con metadatos no representables");
    }
    let fd=sys::open(path,O_RDONLY);
    if fd<0 {return Err("no pude abrir un fichero del inventario nativo");}
    let result=(||->Result<String, &'static str> {
        let mut opened=soso_abi::Stat::default();
        if sys::fstat(fd as u64,&mut opened)<0 || !native_fd_matches(&opened,&before) {
            return Err("el fichero cambió al abrirlo");
        }
        let mut hasher=Hasher::new();
        let mut total=0u64;
        let mut buffer=alloc::vec![0u8;HASH_BUF];
        loop {
            let n=sys::read(fd as u64,&mut buffer);
            if n<0 {return Err("falló la lectura de un fichero nativo");}
            if n==0 {break;}
            total=total.checked_add(n as u64).ok_or("tamaño de fichero desbordado")?;
            if total>before.size {return Err("el fichero creció durante el inventario");}
            hasher.update(&buffer[..n as usize]);
        }
        if total!=before.size {return Err("lectura nativa incompleta");}
        let mut after=soso_abi::Stat::default();
        if sys::fstat(fd as u64,&mut after)<0 || !native_fd_matches(&after,&before) {
            return Err("el fichero cambió durante la lectura");
        }
        Ok(hasher.finish_hex())
    })();
    let close=sys::close(fd as u64);
    let hash=result?;
    if close<0 {return Err("no pude cerrar un fichero del inventario nativo");}
    let mut after=soso_abi::StatV12::default();
    if sys::stat_v12(path,&mut after)<0 || !native_stat_same(&before,&after) {
        return Err("la ruta cambió durante la lectura nativa");
    }
    Ok(soso_update_core::txn::native_plan::FileImage {
        content:Contenido{size:before.size,hash},
        metadata:soso_update_core::txn::metadata::FileMetadata{
            uid:before.uid,gid:before.gid,mode:before.mode,mtime:before.mtime,
        },
    })
}

/// Complete measured inventory of the managed native roots. Missing roots,
/// links, special files, hard-link aliases, duplicate names and read races
/// abort the whole scan; they are never interpreted as file deletions.
fn native_inventory()->Result<BTreeMap<String,soso_update_core::txn::native_plan::FileImage>, &'static str> {
    let mut pending=alloc::vec![String::from("/etc"),String::from("/lib"),String::from("/bin")];
    let mut files=BTreeMap::new();
    let mut visited=0usize;
    while let Some(directory)=pending.pop() {
        for (name,kind,ino) in native_directory_entries(&directory)? {
            let path=format!("{}/{}",directory.trim_end_matches('/'),name);
            let relative=path.trim_start_matches('/');
            // etc/soso-release is excluded from the downloadable pack, not
            // from the transaction: its identity and metadata must roll back
            // together with the managed rootfs.
            if !soso_update_core::es_inventario_nativo(relative) {continue;}
            visited+=1;
            if visited>soso_update_core::txn::history::MAX_ENTRADAS {return Err("inventario nativo con demasiadas entradas");}
            let mut stat=soso_abi::StatV12::default();
            if sys::stat_v12(&path,&mut stat)<0 || stat.ino!=ino || stat.file_type!=kind {
                return Err("la entrada cambió durante el inventario nativo");
            }
            match kind {
                soso_abi::FILE_TYPE_DIRECTORY=>pending.push(path),
                soso_abi::FILE_TYPE_REGULAR=>{
                    let image=native_file_image(&path,stat)?;
                    if files.insert(relative.into(),image).is_some() {
                        return Err("ruta duplicada en el inventario nativo");
                    }
                }
                _=>return Err("enlace o tipo especial dentro de una raíz administrada"),
            }
        }
    }
    if !files.contains_key("etc/soso-release") {
        return Err("falta etc/soso-release en el inventario activo");
    }
    Ok(files)
}

fn native_target_inventory(
    man:&Manifest,
    release:&soso_update_core::txn::metadata::release::ReleaseMetadata,
    before:&BTreeMap<String,soso_update_core::txn::native_plan::FileImage>,
    sin_kernel:bool,
)->Result<BTreeMap<String,soso_update_core::txn::native_plan::FileImage>, &'static str> {
    let mut files=BTreeMap::new();
    for entry in &man.files {
        if !soso_update_core::es_administrada(&entry.path) {continue;}
        let metadata=release.metadata(&entry.path).ok_or("falta metadata de un fichero objetivo")?;
        files.insert(entry.path.clone(),soso_update_core::txn::native_plan::FileImage{
            content:Contenido{size:entry.size,hash:entry.hash_hex.clone()},
            metadata:*metadata,
        });
    }
    let identity=texto_release(man,sin_kernel);
    let metadata=release.metadata("etc/soso-release").ok_or("falta metadata de etc/soso-release")?;
    files.insert("etc/soso-release".into(),soso_update_core::txn::native_plan::FileImage{
        content:Contenido{size:identity.len() as u64,hash:hex_sha256(identity.as_bytes())},
        metadata:*metadata,
    });
    if files.len()!=release.len() {return Err("el manifiesto y metadata.release.rec no describen el mismo inventario");}
    soso_update_core::txn::native_plan::preserve_empty_files(before,&mut files);
    soso_update_core::txn::native_plan::preserve_active_updater(before,&mut files);
    soso_update_core::txn::native_plan::preserve_mtime_only(before,&mut files);
    Ok(files)
}


/// Copy one inventoried file to `dest` in bounded chunks, proving on the way
/// that it is still the measured image, and verify the durable copy.
fn native_copy_verified(path:&str,expected:&soso_update_core::txn::native_plan::FileImage,dest:&str)
    ->Result<(),String> {
    if !soso_update_core::es_inventario_nativo(path) || path.starts_with('/') {
        return Err(format!("ruta fuera del inventario nativo: {path}"));
    }
    let full=format!("/{path}");
    let mut before=soso_abi::StatV12::default();
    if sys::stat_v12(&full,&mut before)<0 || before.file_type!=soso_abi::FILE_TYPE_REGULAR
        || before.nlink!=1 || before.mode&!0o777!=0
        || before.size!=expected.content.size || before.uid!=expected.metadata.uid
        || before.gid!=expected.metadata.gid || before.mode!=expected.metadata.mode
        || before.mtime!=expected.metadata.mtime {
        return Err(format!("metadatos o tipo cambiaron antes de respaldar {path}"));
    }
    let fd=sys::open(&full,O_RDONLY);
    if fd<0 {return Err(format!("no pude abrir {path} para respaldo (errno {})",-fd));}
    if let Some((parent,_))=dest.rsplit_once('/') {crear_arbol(parent);}
    let _=sys::unlink(dest);
    let out=sys::open(dest,O_WRONLY);
    if out<0 {let _=sys::close(fd as u64);return Err(format!("no pude crear {dest} (errno {})",-out));}
    let result=(||->Result<(),String> {
        let mut opened=soso_abi::Stat::default();
        if sys::fstat(fd as u64,&mut opened)<0 || !native_fd_matches(&opened,&before) {
            return Err(format!("{path} cambió al abrirlo"));
        }
        let copied=recorrer(fd as u64,before.size,|chunk|sys::write_all(out as u64,chunk))
            .map_err(|e|format!("no pude copiar {path} a {dest} (errno {})",-e))?;
        if copied!=expected.content {
            return Err(format!("{path} no coincide con el inventario"));
        }
        if sys::fsync(out as u64)<0 {return Err(format!("no pude hacer durable {dest}"));}
        let mut after=soso_abi::Stat::default();
        if sys::fstat(fd as u64,&mut after)<0 || !native_fd_matches(&after,&before) {
            return Err(format!("{path} cambió durante el respaldo"));
        }
        Ok(())
    })();
    let close=sys::close(fd as u64);
    let close_out=sys::close(out as u64);
    result?;
    if close<0 || close_out<0 {return Err(format!("no pude cerrar {path} o su copia"));}
    let mut after=soso_abi::StatV12::default();
    if sys::stat_v12(&full,&mut after)<0 || !native_stat_same(&before,&after) {
        return Err(format!("la ruta {path} cambió tras el respaldo"));
    }
    if medir_fichero(dest).as_ref()!=Some(&expected.content) {
        return Err(format!("la copia de {path} no se relee igual"));
    }
    if let Some((parent,_))=dest.rsplit_once('/') {native_fsync_dir(parent)?;}
    Ok(())
}

/// Lee un descriptor por tramos hasta el final (o `max` bytes), pasa cada uno
/// a `usar` y devuelve la medida de lo leído. El error es el errno negativo.
fn recorrer(fd:u64,max:u64,mut usar:impl FnMut(&[u8])->Result<(),i64>)->Result<Contenido,i64> {
    let mut medidor=Medidor::default();
    let mut buffer=alloc::vec![0u8;HASH_BUF];
    let mut left=max;
    while left>0 {
        let want=left.min(HASH_BUF as u64) as usize;
        let n=sys::read(fd,&mut buffer[..want]);
        if n<0 {return Err(n);}
        if n==0 {break;}
        medidor.tramo(&buffer[..n as usize]);
        usar(&buffer[..n as usize])?;
        left-=n as u64;
    }
    Ok(medidor.fin())
}

/// Tamaño y SHA-256 de un fichero, leído por tramos.
fn medir_fichero(path:&str)->Option<Contenido> {
    let fd=sys::open(path,O_RDONLY);
    if fd<0 {return None;}
    let medida=recorrer(fd as u64,u64::MAX,|_|Ok(()));
    let _=sys::close(fd as u64);
    medida.ok()
}

/// Copia un fichero por tramos. El destino se quita antes: sobrescribir uno
/// más largo dejaría cola del anterior.
fn copiar_fichero(origen:&str,destino:&str)->Result<(),()> {
    if let Some(padre)=parent_dir(destino) {crear_arbol(padre);}
    let _=sys::unlink(destino);
    let fd=sys::open(origen,O_RDONLY);
    if fd<0 {return Err(());}
    let out=sys::open(destino,O_WRONLY);
    if out<0 {let _=sys::close(fd as u64);return Err(());}
    let copia=recorrer(fd as u64,u64::MAX,|t|sys::write_all(out as u64,t));
    let _=sys::close(fd as u64);
    let cierre=sys::close(out as u64);
    if copia.is_err() || cierre<0 {return Err(());}
    Ok(())
}

fn native_fsync_dir(path:&str)->Result<(),String> {
    let fd=sys::open(path,O_RDONLY);
    if fd<0 {return Err(format!("no pude abrir el directorio {path} para fsync"));}
    let sync=sys::fsync(fd as u64);
    let close=sys::close(fd as u64);
    if sync<0 || close<0 {return Err(format!("no pude hacer durable el directorio {path}"));}
    Ok(())
}

fn native_fsync_existing(path:&str)->Result<(),String> {
    let fd=sys::open(path,O_RDONLY);
    if fd<0 {return Err(format!("no pude abrir {path} para fsync"));}
    let sync=sys::fsync(fd as u64);
    let close=sys::close(fd as u64);
    if sync<0 || close<0 {return Err(format!("no pude hacer durable {path}"));}
    if let Some((parent,_))=path.rsplit_once('/') {native_fsync_dir(parent)?;}
    Ok(())
}

/// Recreate one exact file, sync it, and verify the bytes through a fresh
/// descriptor. Used for all A2 sidecars, backups and staged rootfs images.
fn native_write_verified(path:&str,data:&[u8])->Result<(),String> {
    if let Some((parent,_))=path.rsplit_once('/') {
        crear_arbol(parent);
    }
    let _=sys::unlink(path);
    let fd=sys::open(path,O_WRONLY);
    if fd<0 {return Err(format!("no pude crear {path} (errno {})",-fd));}
    let write=sys::write_all(fd as u64,data);
    let sync=if write.is_ok(){sys::fsync(fd as u64)}else{-1};
    let close=sys::close(fd as u64);
    if write.is_err() || sync<0 || close<0 {
        return Err(format!("escritura durable fallida en {path}"));
    }
    let readback=read_file_bytes(path,data.len().saturating_add(1))
        .ok_or_else(||format!("no pude releer {path}"))?;
    if readback.as_slice()!=data {return Err(format!("readback distinto en {path}"));}
    if let Some((parent,_))=path.rsplit_once('/') {native_fsync_dir(parent)?;}
    Ok(())
}

/// The EFI decision must be closed before anything is staged or collected.
/// Returns the operation it names, which is still the evidence of the running
/// system: it is never collected. `None` on a disk that was never updated.
fn native_decision_closed()->Result<Option<TxnId>,String> {
    use soso_update_core::txn::bootrec::{BootLayout,BootRecord,BootRecError,BoundBootRecord,Decision};
    let mut raw=alloc::vec![0u8;soso_update_core::UPD_BOOTREC_NATIVE_SIZE];
    let n=sys::upd_read(soso_abi::UPD_WHICH_TXN_NATIVE,0,&mut raw);
    if n!=raw.len() as i64 {
        return Err("no pude certificar el registro EFI antes de preparar otra operación".into());
    }
    if let Ok(bound)=BoundBootRecord::pick(&raw) {
        let record=bound.decision();
        return match record.decision {
            Decision::Confirmado|Decision::Revertido=>Ok(Some(record.id)),
            other=>Err(format!("hay una operación A2 sin cerrar ({other:?}); reinicia para que termine")),
        };
    }
    match BootRecord::pick_layout(BootLayout::Native,&raw) {
        Ok(record) if record.decision==Decision::Idle && record.punto.is_none()=>Ok(None),
        Err(BootRecError::Registro(soso_update_core::RecordError::Vacia))=>Ok(None),
        _=>Err("el registro EFI no está vacío/Idle; se conserva todo el staging para recuperación".into()),
    }
}

/// Read a small recovery record only when path, descriptor and bytes agree.
fn native_read_verified(path:&str,max:usize)->Result<Vec<u8>,String> {
    let bytes=read_file_bytes(path,max).ok_or_else(||format!("no pude leer {path}"))?;
    let mut stat=soso_abi::StatV12::default();
    if sys::stat_v12(path,&mut stat)<0 || stat.file_type!=soso_abi::FILE_TYPE_REGULAR
        || stat.nlink!=1 || stat.size>max as u64 {
        return Err(format!("tipo, enlaces o tamaño no verificables en {path}"));
    }
    let image=native_file_image(path,stat).map_err(|e|format!("no pude verificar {path}: {e}"))?;
    if image.content.size!=bytes.len() as u64 || image.content.hash!=hex_sha256(&bytes) {
        return Err(format!("el contenido de {path} cambió durante la lectura"));
    }
    Ok(bytes)
}

const NATIVE_STAGING:&str="/var/lib/soso-update-staging";

/// Collect every operation the closed EFI decision does not name: finished
/// ones, superseded by it, and one that was published but never armed. The
/// caller must hold TXN_LOCK_TOMAR. Incomplete evidence leaves it untouched.
fn native_retire_history(current:Option<TxnId>)->Result<(),String> {
    let mut root=soso_abi::StatV12::default();
    let stat=sys::stat_v12(soso_update_core::txn::history::BASE,&mut root);
    if stat==-soso_abi::ENOENT {return Ok(());}
    if stat<0 || root.file_type!=soso_abi::FILE_TYPE_DIRECTORY {
        return Err("no pude inspeccionar la raíz del historial A2".into());
    }
    for (name,kind,ino) in native_directory_entries(soso_update_core::txn::history::BASE).map_err(String::from)? {
        if current.is_some_and(|id|id.dir()==name) {continue;}
        if kind!=soso_abi::FILE_TYPE_DIRECTORY || name.len()!=16
            || !name.bytes().all(|b|b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            return Err(format!("entrada ajena en el historial A2; no se retira: {name}"));
        }
        native_retire_operation(&name,ino)?;
    }
    Ok(())
}

/// Leave the history in one step. The staging namespace is outside every
/// admission, so a cut while its files are being removed is harmless and the
/// next run finishes the job.
fn native_move_out_of_history(name:&str)->Result<(),String> {
    crear_arbol(NATIVE_STAGING);
    let from=format!("{}/{name}",soso_update_core::txn::history::BASE);
    if sys::rename(&from,&format!("{NATIVE_STAGING}/{name}-{}",sys::getpid()))<0 {
        return Err(format!("no pude retirar la operación A2 {name} del historial"));
    }
    native_fsync_dir(NATIVE_STAGING)?;
    native_fsync_dir(soso_update_core::txn::history::BASE)
}

fn native_retire_operation(name:&str,ino:u64)->Result<(),String> {
    let base=format!("{}/{name}",soso_update_core::txn::history::BASE);
    let mut dir_stat=soso_abi::StatV12::default();
    if sys::stat_v12(&base,&mut dir_stat)<0 || dir_stat.file_type!=soso_abi::FILE_TYPE_DIRECTORY
        || dir_stat.ino!=ino {
        return Err("el directorio A2 cambió durante la inspección de la operación no armada".into());
    }
    let a=native_read_verified(&format!("{base}/diario.0"),soso_update_core::txn::history::MAX_RECORD)
        .map_err(|_|String::from("falta o no se puede verificar diario.0 en la operación A2 no armada"))?;
    let b=native_read_verified(&format!("{base}/diario.1"),soso_update_core::txn::history::MAX_RECORD)
        .map_err(|_|String::from("falta o no se puede verificar diario.1 en la operación A2 no armada"))?;
    let journal=Journal::pick_native([Some(a.as_slice()),Some(b.as_slice())])
        .map_err(|e|format!("diarios de la operación A2 no armada inválidos: {e:?}"))?;
    journal.validate_native().map_err(|e|format!("diario A2 no armado inválido: {e:?}"))?;
    if journal.id.dir()==name
        && matches!(journal.estado,TxnState::Confirmado|TxnState::Revertido|TxnState::Descartado) {
        native_move_out_of_history(name)?;
        println!("soso-update: retirada la operación A2 {name} ({}), ya cerrada y sustituida",journal.version_nueva);
        return Ok(());
    }
    if journal.id.dir()!=name || journal.estado!=TxnState::Armado
        || journal.entradas.iter().any(|e|e.progreso!=Progreso::Respaldado)
        || journal.kernel_anterior.is_none() || journal.kernel_nuevo.is_none()
    {
        return Err("el historial no es una operación A2 completa, respaldada y aún no armada en EFI".into());
    }

    let mut pair_raw=vec![0u8;soso_abi::UPD_KERNEL_STAGE_META_SIZE];
    if sys::upd_read(soso_abi::UPD_WHICH_KERNEL_STAGE_META,0,&mut pair_raw)!=pair_raw.len() as i64 {
        return Err("no pude leer la pareja de kernel del staging A2 no armado".into());
    }
    let pair=soso_update_core::txn::kernel_pair::pick(&pair_raw)
        .map_err(|e|format!("metadata de pareja A2 no armada inválida: {e:?}"))?;
    if pair.id!=journal.id
        || pair.phase!=soso_update_core::txn::kernel_pair::Phase::Staged
        || pair.version_new!=journal.version_nueva
        || pair.version_old!=journal.version_anterior
        || Some(&pair.old_kernel)!=journal.kernel_anterior.as_ref()
        || Some(&pair.new_kernel)!=journal.kernel_nuevo.as_ref()
    {
        return Err("la pareja de kernel no está en Staged ni coincide con el diario A2 no armado".into());
    }

    let staged_size=usize::try_from(pair.new_kernel.size)
        .map_err(|_|String::from("tamaño del kernel staged no representable"))?;
    if staged_size==0 || staged_size>soso_update_core::UPD_KERNEL_SLOT_SIZE {
        return Err("tamaño del kernel staged fuera de límites durante recuperación A2".into());
    }
    let staged_read_len=staged_size.checked_add(511).map(|n|n&!511)
        .ok_or_else(||String::from("tamaño alineado del kernel staged desbordado"))?;
    if staged_read_len>soso_update_core::UPD_KERNEL_SLOT_SIZE {
        return Err("kernel staged alineado excede el slot ESP durante recuperación A2".into());
    }
    let mut staged_kernel=vec![0u8;staged_read_len];
    if sys::upd_read(soso_abi::UPD_WHICH_KERNEL_STAGE,0,&mut staged_kernel)!=staged_read_len as i64
        || hex_sha256(&staged_kernel[..staged_size])!=pair.new_kernel.hash {
        return Err("la imagen de kernel staged no coincide con la pareja A2 no armada".into());
    }

    let current=read_release().ok_or_else(||String::from("falta la identidad activa de release al recuperar historial A2"))?;
    let mut measured=soso_abi::OtaKernelIdentity::default();
    let measured_len=sys::ota_kernel_identity(&mut measured);
    if measured_len!=core::mem::size_of::<soso_abi::OtaKernelIdentity>() as i64 || measured.size==0 {
        return Err("no pude acreditar el kernel activo al recuperar historial A2".into());
    }
    let active_kernel=Contenido{size:measured.size,hash:soso_update_core::hex_of(measured.sha256)};
    if current.version!=journal.version_anterior
        || (!current.kernel.is_empty() && current.kernel!=active_kernel.hash)
        || Some(&active_kernel)!=journal.kernel_anterior.as_ref()
    {
        return Err("el rootfs o el kernel activo ya no coinciden con la generación anterior; se conserva el historial".into());
    }

    let manifest=native_read_verified(&format!("{base}/{}",soso_update_core::txn::native_apply::NATIVE_MANIFEST_NAME),
        soso_update_core::txn::history::MAX_RECORD)
        .map_err(|_|String::from("falta o no se puede verificar el manifiesto del historial A2 no armado"))?;
    let release_raw=native_read_verified(&format!("{base}/{}",soso_update_core::txn::native_apply::NATIVE_RELEASE_METADATA_NAME),
        soso_update_core::txn::history::MAX_RECORD)
        .map_err(|_|String::from("falta o no se puede verificar metadata.release.rec en el historial A2 no armado"))?;
    let release_digest=native_read_verified(&format!("{base}/{}",soso_update_core::txn::native_apply::NATIVE_RELEASE_DIGEST_NAME),128)
        .map_err(|_|String::from("falta o no se puede verificar el digest de metadata.release.rec"))?;
    if String::from_utf8_lossy(&release_digest).trim()!=hex_sha256(&release_raw).as_str() {
        return Err("el digest de metadata.release.rec no coincide".into());
    }
    let _release=soso_update_core::txn::metadata::release::ReleaseMetadata::admit(
        &release_raw,&manifest,soso_update_core::sha256(&manifest),soso_update_core::sha256(&release_raw))
        .map_err(|e|format!("metadata.release.rec del historial no armado inválida: {e:?}"))?;
    let native_raw=native_read_verified(&format!("{base}/{}",soso_update_core::txn::native_apply::NATIVE_TRANSACTION_METADATA_NAME),
        soso_update_core::txn::history::MAX_RECORD)
        .map_err(|_|String::from("falta o no se puede verificar metadata.native.rec en el historial A2 no armado"))?;
    let native=soso_update_core::txn::metadata::NativeMetadata::parse(&native_raw,&journal)
        .map_err(|e|format!("metadata.native.rec del historial no armado inválida: {e:?}"))?;
    native.verify_manifest(&manifest)
        .map_err(|_|String::from("el manifiesto no autentica el identificador del historial A2"))?;

    let point_raw=native_read_verified(&format!("{base}/punto.rec"),soso_update_core::txn::history::MAX_RECORD)
        .map_err(|_|String::from("falta o no se puede verificar punto.rec en el historial A2 no armado"))?;
    let point=Punto::parse(&point_raw).map_err(|e|format!("punto.rec del historial no armado inválido: {e:?}"))?;
    let guid=guid_esp();
    if guid.is_empty() {return Err("no pude medir el GUID de la ESP al recuperar el historial A2".into());}
    point.validar_inventario_nativo(&journal,&guid)
        .map_err(|e|format!("punto.rec no corresponde al diario A2 no armado: {e:?}"))?;
    let mut store=AlmacenSoso{libre:u64::MAX};
    verificar_punto(&point,&mut store)
        .map_err(|e|format!("los respaldos del historial A2 no armado no son verificables: {e:?}"))?;

    // Check every staged after-image before deleting it. This distinguishes a
    // complete pre-arm publication from a partial/corrupt directory.
    for entry in &journal.entradas {
        if let Some(after)=&entry.nuevo {
            let path=format!("{base}/etapa/{}",entry.path);
            let mut stat=soso_abi::StatV12::default();
            if sys::stat_v12(&path,&mut stat)<0 {
                return Err(format!("falta la imagen de etapa {}",entry.path));
            }
            let image=native_file_image(&path,stat)
                .map_err(|e|format!("no pude verificar la imagen de etapa {}: {e}",entry.path))?;
            if &image.content!=after {
                return Err(format!("hash o tamaño de etapa discordante en {}",entry.path));
            }
        }
    }

    native_move_out_of_history(name)?;
    println!("soso-update: descartada la operación A2 no armada {name}; decisión EFI cerrada, pareja Staged y kernel/rootfs anteriores verificados.");
    Ok(())
}

/// Enumerate a directory completely. Partial records and invalid names fail
/// closed; callers never infer an empty directory from an I/O error.
fn native_remove_staging_entry(path:&str,depth:usize,budget:&mut usize)->Result<(),String> {
    if depth>16 || *budget==0 {return Err("staging huérfano excede los límites de recuperación".into());}
    *budget-=1;
    let mut link=soso_abi::Stat::default();
    if sys::lstat(path,&mut link)<0 {return Err(format!("no pude inspeccionar {path}"));}
    match link.file_type {
        soso_abi::FILE_TYPE_DIRECTORY=>{
            let children=native_directory_entries(path).map_err(|_|format!("no pude enumerar staging huérfano {path}"))?;
            for (name,_,_) in children {
                native_remove_staging_entry(&format!("{path}/{name}"),depth+1,budget)?;
            }
            native_fsync_dir(path)?;
            if sys::unlink(path)<0 {return Err(format!("no pude retirar directorio huérfano {path}"));}
        }
        soso_abi::FILE_TYPE_REGULAR=>{
            let mut stat=soso_abi::StatV12::default();
            if sys::stat_v12(path,&mut stat)<0 || stat.file_type!=soso_abi::FILE_TYPE_REGULAR
                || stat.nlink!=1 {
                return Err(format!("fichero de staging con tipo/enlaces no verificables: {path}"));
            }
            if sys::unlink(path)<0 {return Err(format!("no pude retirar fichero huérfano {path}"));}
        }
        _=>return Err(format!("staging huérfano contiene enlace o tipo especial: {path}")),
    }
    if let Some((parent,_))=path.rsplit_once('/') {native_fsync_dir(parent)?;}
    Ok(())
}

/// Remove only updater-owned `<transaction-id>-<pid>` staging directories.
/// The caller has certified that the EFI decision is closed.
fn native_cleanup_orphan_staging()->Result<(),String> {
    const BASE:&str=NATIVE_STAGING;
    let mut root=soso_abi::Stat::default();
    if sys::lstat(BASE,&mut root)==-soso_abi::ENOENT {return Ok(());}
    if root.file_type!=soso_abi::FILE_TYPE_DIRECTORY {
        return Err("la ruta de staging A2 no es un directorio".into());
    }
    let names=native_directory_entries(BASE).map_err(|_|String::from("no pude enumerar staging A2"))?;
    if names.is_empty() {return Ok(());}
    for (name,kind,_) in names {
        if !soso_update_core::txn::staging::valid_temp_name(&name) {
            return Err(format!("entrada ajena en staging A2; no se borra: {name}"));
        }
        let path=format!("{BASE}/{name}");
        let mut st=soso_abi::Stat::default();
        if kind!=soso_abi::FILE_TYPE_DIRECTORY || sys::lstat(&path,&mut st)<0 || st.file_type!=soso_abi::FILE_TYPE_DIRECTORY {
            return Err(format!("staging huérfano no es un directorio normal: {name}"));
        }
        // etapa, respaldo y sus directorios
        let mut budget=4*soso_update_core::txn::history::MAX_ENTRADAS;
        native_remove_staging_entry(&path,0,&mut budget)?;
    }
    native_fsync_dir(BASE)?;
    native_fsync_dir("/var/lib")?;
    println!("soso-update: retirado staging temporal que no referencia ninguna decisión EFI");
    Ok(())
}

fn native_save_backups(base:&str,before:&BTreeMap<String,soso_update_core::txn::native_plan::FileImage>,
    journal:&Journal)->Result<(),String> {
    for entry in &journal.entradas {
        match (&entry.respaldo,before.get(&entry.path)) {
            (Some(expected),Some(image)) if expected==&image.content=>{
                native_copy_verified(&entry.path,image,&format!("{base}/respaldo/{}",entry.path))?;
            }
            (None,None)=>{},
            _=>return Err(format!("el diario y el inventario discrepan en {}",entry.path)),
        }
    }
    Ok(())
}

/// De dónde salen los contenidos de una operación A2 que no están ya en uso.
#[derive(Clone,Copy)]
enum Fuente<'a> {
    Release(&'a Opts),
    /// Lo que guardó esta operación al sustituirlo: ficheros en su respaldo y
    /// kernel en SOSOKRN.BIN.
    Punto(TxnId),
}

fn native_stage_rootfs(fuente:Fuente<'_>,man:&Manifest,man_bytes:&str,base:&str,
    plan:&soso_update_core::txn::native_plan::Plan,
    before:&BTreeMap<String,soso_update_core::txn::native_plan::FileImage>,
    after:&BTreeMap<String,soso_update_core::txn::native_plan::FileImage>)
    ->Result<String,String> {
    let etapa=format!("{base}/etapa");
    crear_arbol(&etapa);
    let etapa_rec=Etapa::nueva(plan.journal.id,man_bytes,man.pack_size).format();
    native_write_verified(&format!("{base}/etapa.rec"),&etapa_rec)?;

    let download_paths:alloc::collections::BTreeSet<String>=plan.changes.iter()
        .filter(|c|matches!(c.kind,
            soso_update_core::txn::native_plan::ChangeKind::Added
            |soso_update_core::txn::native_plan::ChangeKind::Content
            |soso_update_core::txn::native_plan::ChangeKind::ContentAndMetadata))
        .map(|c|c.path.clone()).filter(|p|p!="etc/soso-release").collect();
    let mut download_files:Vec<FileEntry>=Vec::new();
    for path in &download_paths {
        let file=man.files.iter().find(|f|f.path==*path)
            .ok_or_else(||format!("el manifiesto no contiene el fichero objetivo {path}"))?;
        download_files.push(file.clone());
    }
    match fuente {
        Fuente::Release(opts)=>{
            let pending=descarga::pendientes_de(&download_files,|f|etapa_lista(&etapa,f));
            let spans=plan::plan_spans(&pending,plan::GAP_MAX,plan::SPAN_MAX);
            for span in &spans {
                bajar_span(opts,&etapa,&pending,span).map_err(String::from)?;
            }
        }
        Fuente::Punto(id)=>for file in &download_files {
            let copia=format!("{}/respaldo/{}",dir_punto(id),file.path);
            copiar_fichero(&copia,&ruta_etapa(&etapa,file))
                .map_err(|_|format!("no pude recuperar la copia guardada de {}",file.path))?;
        },
    }

    for change in &plan.changes {
        let Some(target)=after.get(&change.path) else {continue;};
        let destination=format!("{etapa}/{}",change.path);
        if change.path=="etc/soso-release" {
            let identity=texto_release(man,false);
            native_write_verified(&destination,identity.as_bytes())?;
        } else if let Some(old)=before.get(&change.path).filter(|old|old.content==target.content) {
            native_copy_verified(&change.path,old,&destination)?;
        } else {
            let file=man.files.iter().find(|f|f.path==change.path)
                .ok_or_else(||format!("falta el artefacto de {}",change.path))?;
            if !etapa_lista(&etapa,file) {
                return Err(format!("la etapa no contiene un fichero verificado: {}",change.path));
            }
            native_fsync_existing(&destination)?;
        }
        if medir_fichero(&destination).as_ref()!=Some(&target.content) {
            return Err(format!("hash/tamaño de etapa no coincide: {}",change.path));
        }
    }
    native_fsync_dir(&etapa)?;
    Ok(etapa)
}

fn native_stage_kernel(fuente:Fuente<'_>,man:&Manifest,id:TxnId,old_kernel:&Contenido,
    version_old:&str)->Result<(),String> {
    if man.kernel_size==0 || man.kernel_size>soso_abi::UPD_KERNEL_SLOT_SIZE as u64 {
        return Err("tamaño del kernel nuevo fuera del slot A2".into());
    }
    let bytes=match fuente {
        Fuente::Release(opts)=>{
            let artifact=opts.origen.artefacto("kernel-x86_64");
            if opts.origen.es_local() {
                leer_fichero_local(&artifact).ok_or_else(||format!("no pude leer {artifact}"))?
            } else {
                net::https_download_all(&artifact,None,man.kernel_size).map_err(String::from)?
            }
        }
        Fuente::Punto(_)=>leer_copia_kernel(man.kernel_size)
            .ok_or_else(||String::from("no pude leer la copia del kernel anterior"))?,
    };
    if bytes.len() as u64!=man.kernel_size || hex_sha256(&bytes)!=man.kernel_hash {
        return Err(match fuente {
            Fuente::Release(_)=>"el artefacto kernel-x86_64 no coincide con el manifiesto",
            Fuente::Punto(_)=>"la copia del kernel no es la de la versión anterior",
        }.into());
    }
    let mut offset=0usize;
    while offset<bytes.len() {
        let end=(offset+CHUNK).min(bytes.len());
        let padded=pad_sector(&bytes[offset..end]);
        let written=sys::upd_write(UPD_WHICH_KERNEL_STAGE,offset as u64,&padded);
        if written!=padded.len() as i64 {
            return Err(format!("no pude escribir SOSONXT.BIN en el offset {offset}"));
        }
        offset=end;
    }
    let mut hasher=Hasher::new();
    let mut offset=0usize;
    while offset<bytes.len() {
        let end=(offset+CHUNK).min(bytes.len());
        let take=end-offset;
        let read_len=(take+SECTOR-1)&!(SECTOR-1);
        let mut buffer=alloc::vec![0u8;read_len];
        let n=sys::upd_read(UPD_WHICH_KERNEL_STAGE,offset as u64,&mut buffer);
        if n!=read_len as i64 {return Err(format!("readback incompleto de SOSONXT.BIN en {offset}"));}
        hasher.update(&buffer[..take]);
        offset=end;
    }
    if hasher.finish_hex()!=man.kernel_hash {
        return Err("readback SHA-256 de SOSONXT.BIN no coincide".into());
    }

    let new_kernel=Contenido{size:man.kernel_size,hash:man.kernel_hash.clone()};
    let pair=soso_update_core::txn::kernel_pair::Record::new(
        id,&man.version_raw,version_old,
        new_kernel,old_kernel.clone()).map_err(|e|format!("metadatos de pareja kernel inválidos: {e:?}"))?;
    let empty=soso_update_core::txn::kernel_pair::Record::format_empty();
    let n=sys::upd_write(UPD_WHICH_KERNEL_STAGE_META,0,&empty);
    if n!=empty.len() as i64 {return Err("no pude reinicializar SOSONXT.MET".into());}
    let publication=soso_update_core::txn::kernel_pair::Publication::prepare_first(&empty,pair)
        .map_err(|e|format!("no pude preparar SOSONXT.MET: {e:?}"))?;
    let n=sys::upd_write(UPD_WHICH_KERNEL_STAGE_META,publication.offset() as u64,publication.slot());
    if n!=publication.slot().len() as i64 {return Err("no pude publicar el registro SOSONXT.MET".into());}
    let mut readback=alloc::vec![0u8;soso_update_core::txn::kernel_pair::IMAGE_SIZE];
    let n=sys::upd_read(UPD_WHICH_KERNEL_STAGE_META,0,&mut readback);
    if n!=readback.len() as i64 {return Err("readback incompleto de SOSONXT.MET".into());}
    publication.verify(&readback).map_err(|e|format!("readback SOSONXT.MET no válido: {e:?}"))?;
    Ok(())
}

fn native_journal_bytes(plan:&mut soso_update_core::txn::native_plan::Plan)
    ->Result<(Vec<u8>,Vec<u8>,Vec<u8>,Vec<u8>),String> {
    let mut j0=plan.journal.clone();
    j0.seq=0;
    j0.validate_native().map_err(|e|format!("diario inicial A2 inválido: {e:?}"))?;
    let j0_bytes=j0.format();
    let mut j1=j0.clone();
    for entry in &mut j1.entradas {entry.progreso=Progreso::Respaldado;}
    j1.avanzar(TxnEvent::DescargaVerificada)
        .map_err(|e|format!("transición Preparado A2 inválida: {e:?}"))?;
    j1.validate_native().map_err(|e|format!("diario Preparado A2 inválido: {e:?}"))?;
    let j1_bytes=j1.format();
    let mut j2=j1.clone();
    j2.avanzar(TxnEvent::RegistroArranquePublicado)
        .map_err(|e|format!("transición Armado A2 inválida: {e:?}"))?;
    let j2_bytes=j2.prepare_native_advance([Some(j0_bytes.as_slice()),Some(j1_bytes.as_slice())])
        .map_err(|e|format!("publicación del diario Armado inválida: {e:?}"))?;
    j2.validate_native().map_err(|e|format!("diario Armado A2 inválido: {e:?}"))?;
    plan.journal=j2.clone();
    let metadata=plan.metadata_bytes().map_err(|e|format!("metadata.native.rec inválida: {e:?}"))?;
    plan.verify_readback(&j2_bytes,&metadata)
        .map_err(|e|format!("roundtrip del plan A2 falló: {e:?}"))?;
    Ok((j0_bytes,j1_bytes,j2_bytes,metadata))
}

fn native_create_point(base:&str,build_old:&str,journal:&Journal,guid:&str)
    ->Result<Punto,String> {
    let entries=journal.entradas.iter().map(|e|Entrada{
        accion:e.accion,progreso:Progreso::Respaldado,path:e.path.clone(),
        nuevo:None,respaldo:e.respaldo.clone(),
    }).collect();
    let kernel=journal.kernel_anterior.clone().ok_or_else(||String::from("falta kernel anterior en el diario"))?;
    let point=Punto::nuevo(journal.id,&journal.version_anterior,build_old,guid,kernel,entries);
    point.validar_inventario_nativo(journal,guid)
        .map_err(|e|format!("punto A2 no corresponde al diario: {e:?}"))?;
    native_write_verified(&format!("{base}/punto.rec"),&point.format())?;
    let raw=read_file_bytes(&format!("{base}/punto.rec"),soso_update_core::txn::history::MAX_RECORD)
        .ok_or_else(||String::from("no pude releer punto.rec"))?;
    if Punto::parse(&raw).map_err(|e|format!("punto.rec ilegible: {e:?}"))?!=point {
        return Err("punto.rec cambió durante el readback".into());
    }
    Ok(point)
}

/// Aplicar ocurre al arrancar, sin nadie delante: si no va a caber, se dice
/// ahora. Además del respaldo y la etapa hace falta lo que crecen los ficheros
/// y sitio para tener a la vez la versión vieja y la nueva del mayor de ellos
/// (cada fichero se publica en una transacción de copia en escritura).
fn native_check_space(plan:&soso_update_core::txn::native_plan::Plan,
    before:&BTreeMap<String,soso_update_core::txn::native_plan::FileImage>,
    after:&BTreeMap<String,soso_update_core::txn::native_plan::FileImage>,retained:u64)->Result<(),String> {
    const MARGEN:u64=64*1024*1024;
    let mut info=soso_abi::FsInfo::default();
    if sys::fsinfo(&mut info)<0 {return Err("no pude medir el espacio libre de la raíz".into());}
    let size=|m:&BTreeMap<String,soso_update_core::txn::native_plan::FileImage>,p:&str|
        m.get(p).map_or(0,|i|i.content.size);
    let (mut growth,mut largest)=(0u64,0u64);
    for change in &plan.changes {
        let (old,new)=(size(before,&change.path),size(after,&change.path));
        growth=growth.saturating_add(new.saturating_sub(old));
        largest=largest.max(old).max(new);
    }
    let need=[growth,largest,MARGEN].iter().fold(retained,|n,x|n.saturating_add(*x));
    let free=info.free_blocks.saturating_mul(info.block_size);
    if need>free {
        return Err(format!("sin espacio para actualizar y poder deshacerlo: hacen falta {} y hay {}",
            humano(need),humano(free)));
    }
    Ok(())
}

fn native_prepare_and_arm_a2(opts:&Opts,man:&Manifest,man_bytes:&str)->Result<(),String> {
    if opts.sin_kernel {return Err("--sin-kernel no está permitido en A2".into());}
    let current_op=native_decision_closed()?;
    // Con inventario cifrado lo decide el kernel: una release revertida se
    // puede repetir como otro intento.
    if current_op==Some(TxnId::from_manifest(man_bytes.as_bytes())) && !native_has_inventory() {
        return Err("esta misma release ya es la última operación A2 de esta máquina".into());
    }
    native_retire_unnamed(current_op)?;
    let (release_metadata,release_raw)=cargar_metadata_release(opts,man_bytes.as_bytes())
        .map_err(String::from)?;
    let before=native_inventory().map_err(String::from)?;
    #[cfg(feature="v12-test-ota-guest-write")]
    let cut=opts.test_cut;
    #[cfg(not(feature="v12-test-ota-guest-write"))]
    let cut=None;
    native_stage_and_arm(Fuente::Release(opts),man,man_bytes,&release_metadata,&release_raw,before,cut)
}

fn native_retire_unnamed(current_op:Option<TxnId>)->Result<(),String> {
    native_cleanup_orphan_staging()?;
    native_retire_history(current_op)?;
    native_cleanup_orphan_staging()
}

fn native_has_inventory()->bool {
    sys::txn_admit(&[],&[0;32],&mut soso_abi::TxnAdmission::default())!=-soso_abi::ENOSYS
}

/// Número de intento de esta operación. En una raíz cifrada el kernel la
/// registra, con su copia, antes de escribir nada; en las demás es siempre el
/// primero. Sólo `ENOSYS` significa «las demás»: otro error no deja seguir.
fn native_admit(man_bytes:&str,release_raw:&[u8])->Result<u64,String> {
    let mut out=soso_abi::TxnAdmission::default();
    let n=sys::txn_admit(man_bytes.as_bytes(),&soso_update_core::sha256(release_raw),&mut out);
    if n==-soso_abi::ENOSYS {return Ok(0);}
    if n==-soso_abi::EEXIST {return Err("esta release ya es la que está instalada".into());}
    if n==-soso_abi::EBUSY {return Err("hay otra actualización sin cerrar; reinicia para que termine o se deshaga".into());}
    if n!=core::mem::size_of::<soso_abi::TxnAdmission>() as i64 {
        return Err(format!("el kernel no admitió la actualización (errno {})",-n));
    }
    if TxnId::admitted(man_bytes.as_bytes(),out.attempt,out.transaction).is_none() {
        return Err("el kernel admitió otra operación distinta de la pedida".into());
    }
    Ok(out.attempt)
}

/// `before` es el inventario medido del sistema activo. El kernel vuelve a
/// certificarlo todo antes de publicar la decisión.
fn native_stage_and_arm(fuente:Fuente<'_>,man:&Manifest,man_bytes:&str,
    release_metadata:&soso_update_core::txn::metadata::release::ReleaseMetadata,release_raw:&[u8],
    before:BTreeMap<String,soso_update_core::txn::native_plan::FileImage>,_cut:Option<TestCut>)
    ->Result<(),String> {
    let after=native_target_inventory(man,release_metadata,&before,false).map_err(String::from)?;
    let current=read_release().ok_or_else(||String::from("falta etc/soso-release activo"))?;
    let mut measured=soso_abi::OtaKernelIdentity::default();
    let n=sys::ota_kernel_identity(&mut measured);
    if n!=core::mem::size_of::<soso_abi::OtaKernelIdentity>() as i64 || measured.size==0 {
        return Err("el kernel no ha podido medirse a sí mismo; no actualizo".into());
    }
    let old_kernel=Contenido{size:measured.size,hash:soso_update_core::hex_of(measured.sha256)};
    // A1 release identities were generated before the kernel digest was
    // recorded in etc/soso-release. The running kernel is still measured
    // independently and becomes the A2 predecessor identity in the journal;
    // if an older identity already declares a digest, it must match exactly.
    if !current.kernel.is_empty() && current.kernel!=old_kernel.hash {
        return Err("kernel medido no coincide con etc/soso-release".into());
    }
    let new_kernel=Contenido{size:man.kernel_size,hash:man.kernel_hash.clone()};
    let build=|attempt| soso_update_core::txn::native_plan::build_attempt(
        man_bytes.as_bytes(),attempt,&man.version_raw,&current.version,
        new_kernel.clone(),old_kernel.clone(),&before,&after)
        .map_err(|e|format!("no se pudo construir el plan A2: {e:?}"));
    let mut plan=build(0)?;

    let mut retained_total=0u64;
    for change in &plan.changes {
        for image in [before.get(&change.path),after.get(&change.path)].into_iter().flatten() {
            retained_total=retained_total.checked_add(image.content.size)
                .ok_or_else(||String::from("tamaño total del respaldo desbordado"))?;
        }
    }
    native_check_space(&plan,&before,&after,retained_total)?;
    // Lo último antes de escribir: lo que se pueda rechazar sin dejar una
    // operación abierta ya está comprobado. El intento sólo cambia la identidad.
    let attempt=native_admit(man_bytes,release_raw)?;
    if attempt!=0 {plan=build(attempt)?;}
    println!("soso-update: inventario activo ({} ficheros); plan A2 +{} -{} contenido {} metadatos {}",
        before.len(),plan.added(),plan.removed(),plan.content_changed(),plan.metadata_changed());

    let id=plan.journal.id;
    let base_tmp=format!("/var/lib/soso-update-staging/{}-{}",id.dir(),sys::getpid());
    let base_final=dir_punto(id);
    let existing=sys::open(&base_tmp,O_RDONLY);
    if existing>=0 {let _=sys::close(existing as u64);return Err("ya existe un staging A2 incompleto para este proceso".into());}
    crear_arbol(&base_tmp);
    let mut j0=plan.journal.clone();
    j0.seq=0;
    j0.validate_native().map_err(|e|format!("diario Descargando inválido: {e:?}"))?;
    native_write_verified(&format!("{base_tmp}/diario.0"),&j0.format())?;

    native_save_backups(&base_tmp,&before,&plan.journal)?;
    native_stage_rootfs(fuente,man,man_bytes,&base_tmp,&plan,&before,&after)?;
    native_stage_kernel(fuente,man,plan.journal.id,&old_kernel,&current.version)?;

    let (j0_bytes,j1_bytes,j2_bytes,metadata_native)=native_journal_bytes(&mut plan)?;
    if j0_bytes!=j0.format() {return Err("el diario inicial cambió durante la preparación".into());}
    let guid=guid_esp();
    if guid.is_empty() {return Err("no pude medir el GUID de la ESP".into());}
    let point=native_create_point(&base_tmp,&current.build,&plan.journal,&guid)?;

    let sidecars=[
        (soso_update_core::txn::native_apply::NATIVE_MANIFEST_NAME,man_bytes.as_bytes().to_vec()),
        (soso_update_core::txn::native_apply::NATIVE_RELEASE_METADATA_NAME,release_raw.to_vec()),
        (soso_update_core::txn::native_apply::NATIVE_RELEASE_DIGEST_NAME,
            format!("{}\n",hex_sha256(release_raw)).into_bytes()),
        (soso_update_core::txn::native_apply::NATIVE_TRANSACTION_METADATA_NAME,metadata_native.clone()),
    ];
    for (name,bytes) in &sidecars {
        if bytes.len()>soso_update_core::txn::history::MAX_RECORD {
            return Err(format!("{name} supera el límite de historial A2"));
        }
        native_write_verified(&format!("{base_tmp}/{name}"),bytes)?;
    }
    native_write_verified(&format!("{base_tmp}/diario.1"),&j1_bytes)?;
    native_write_verified(&format!("{base_tmp}/diario.0"),&j2_bytes)?;

    // The staging directory is outside the history namespace until every
    // sidecar, backup, rootfs file, kernel image and journal has read back.
    // Rename publishes one complete transaction directory atomically.
    crear_arbol(soso_update_core::txn::history::BASE);
    #[cfg(feature="v12-test-ota-guest-write")]
    if _cut==Some(TestCut::BeforeRename) {
        println!("V12_OTA_A2_TEST_CUT_BEFORE_RENAME");
        return Err("corte de prueba A2 antes del rename; se conserva el staging temporal".into());
    }
    if sys::rename(&base_tmp,&base_final)<0 {
        return Err("no pude publicar atómicamente el directorio de transacción A2".into());
    }
    native_fsync_dir("/var/lib")?;
    native_fsync_dir("/var/lib/soso-update-staging")?;
    native_fsync_dir(soso_update_core::txn::history::BASE)?;
    let a=read_file_bytes(&format!("{base_final}/diario.0"),soso_update_core::txn::history::MAX_RECORD)
        .ok_or_else(||String::from("falta diario.0 tras el rename"))?;
    let b=read_file_bytes(&format!("{base_final}/diario.1"),soso_update_core::txn::history::MAX_RECORD)
        .ok_or_else(||String::from("falta diario.1 tras el rename"))?;
    let picked=Journal::pick_native([Some(a.as_slice()),Some(b.as_slice())])
        .map_err(|e|format!("readback del diario A2 falló: {e:?}"))?;
    if picked!=plan.journal {return Err("el diario A2 publicado no coincide con el plan".into());}
    let mut store=AlmacenSoso{libre:u64::MAX};
    verificar_punto(&point,&mut store).map_err(|e|format!("verificación de punto A2 falló: {e:?}"))?;

    #[cfg(feature="v12-test-ota-guest-write")]
    if _cut==Some(TestCut::AfterRename) {
        println!("V12_OTA_A2_TEST_CUT_AFTER_RENAME");
        return Err("corte de prueba A2 tras publicar el historial y antes del armado EFI".into());
    }
    let armed=sys::txn_arm_a2();
    // The kernel allows one attempt to arm per boot, whatever its outcome.
    if armed<0 {return Err(format!("el kernel no la aceptó (errno {}). Sigues con la versión que tenías; para volver a intentarlo, reinicia antes",-armed));}
    let lock=sys::txn_lock(soso_abi::TXN_LOCK_ARMADO,0);
    if lock<0 {
        println!("soso-update: el registro A2 ya está publicado; la exclusión se transferirá en el próximo arranque");
    }
    println!("soso-update: A2 armada; kernel y rootfs preparados como pareja. Reinicia para instalar.");
    Ok(())
}

fn file_exists(path: &str) -> bool {
    let mut st = libsoso::abi::Stat::default();
    sys::stat(path, &mut st) >= 0
}

fn read_file(path: &str, max: usize) -> Option<String> {
    read_file_bytes(path, max).map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn read_file_bytes(path: &str, max: usize) -> Option<Vec<u8>> {
    let fd = sys::open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = sys::read(fd as u64, &mut buf);
        if n <= 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
        if out.len() >= max {
            break;
        }
    }
    let _ = sys::close(fd as u64);
    Some(out)
}

fn write_file(path: &str, content: &str) -> bool {
    write_path(path, content.as_bytes())
}

fn write_path(path: &str, data: &[u8]) -> bool {
    escribir(path, data).is_ok()
}

/// Escribe un fichero devolviendo el errno y la fase que falló: con
/// `Fd::WriteBuf` el contenido se materializa en el `close`, así que un fallo
/// de disco aparece ahí y no en el `write`.
fn escribir(path: &str, data: &[u8]) -> Result<(), (&'static str, i64)> {
    let fd = sys::open(path, O_WRONLY);
    if fd < 0 {
        return Err(("open", fd));
    }
    if let Err(e) = sys::write_all(fd as u64, data) {
        let _ = sys::close(fd as u64);
        return Err(("write", e));
    }
    let r = sys::close(fd as u64);
    if r < 0 { Err(("close", r)) } else { Ok(()) }
}

fn parent_dir(path: &str) -> Option<&str> {
    path.rfind('/').filter(|&i| i > 0).map(|i| &path[..i])
}

// ---------------------------------------------------- área de preparación

/// Directorio de la operación: `/var/lib/soso-update/<id>/etapa`.
///
/// El identificador es el hash del manifiesto (contrato U0), no la versión: dos
/// builds del mismo número comparten versión, y reutilizar lo bajado entre
/// ellos mezclaría los offsets de dos packs distintos.
fn preparar_etapa(man: &Manifest, man_bytes: &str) -> Result<String, &'static str> {
    let id = TxnId::from_manifest(man_bytes.as_bytes());
    let base = format!("/var/lib/soso-update/{}", id.dir());
    for d in ["/var", "/var/lib", "/var/lib/soso-update", &base] {
        let _ = sys::mkdir(d);
    }
    let etapa = format!("{base}/etapa");
    let _ = sys::mkdir(&etapa);

    // Si lo que hay guardado es de otra release, no sirve: se descarta antes de
    // reutilizar nada.
    let rec = format!("{base}/etapa.rec");
    let vale = read_file_bytes(&rec, 4096)
        .and_then(|b| Etapa::parse(&b).ok())
        .map(|e| e.sirve_para(man_bytes.as_bytes()))
        .unwrap_or(false);
    if !vale {
        let _ = sys::unlink(&rec);
        let nueva = Etapa::nueva(id, &man.version_raw, man.pack_size);
        if escribir(&rec, &nueva.format()).is_err() {
            return Err("no pude abrir el área de preparación");
        }
    }
    Ok(etapa)
}

fn ruta_etapa(etapa: &str, f: &FileEntry) -> String {
    format!("{etapa}/{}", f.path)
}

/// ¿Está este fichero ya bajado **y verificado**? Sólo eso cuenta como hecho:
/// un fichero truncado por un corte tiene que volver a bajarse entero.
fn etapa_lista(etapa: &str, f: &FileEntry) -> bool {
    medir_fichero(&ruta_etapa(etapa, f)).is_some_and(|c| c.size == f.size && c.hash == f.hash_hex)
}

/// Baja un tramo del pack y reparte sus bytes entre los ficheros de la etapa.
///
/// Se piden tramos, no ficheros sueltos, para no hacer una petición HTTP por
/// binario; pero en RAM sólo se sostiene el fichero en curso, no el tramo.
fn bajar_span(
    opts: &Opts,
    etapa: &str,
    pendientes: &[FileEntry],
    span: &Span,
) -> Result<(), &'static str> {
    const SIN_ESCRIBIR: &str = "no pude escribir en el área de preparación";
    /// Fichero de la etapa a medio llegar. Va al disco según se recibe, así
    /// que su tamaño no depende de la memoria. Si se corta, lo que quede no
    /// cuenta como bajado: `etapa_lista` exige tamaño y hash.
    struct EnCurso {
        fd: u64,
        medidor: Medidor,
    }
    impl Drop for EnCurso {
        fn drop(&mut self) {
            let _ = sys::close(self.fd);
        }
    }
    let mut idx = 0usize;
    let mut pos = span.start;
    let mut actual: Option<EnCurso> = None;

    let mut recibir = |trozo: &[u8]| -> Result<(), &'static str> {
        let mut resto = trozo;
        while !resto.is_empty() {
            let Some(&i) = span.files.get(idx) else { return Ok(()) };
            let f = &pendientes[i];
            let fin = f.offset + f.size;
            if pos < f.offset {
                // Hueco entre ficheros: el tramo los cubre a los dos y lo de en
                // medio no interesa.
                let salto = ((f.offset - pos) as usize).min(resto.len());
                resto = &resto[salto..];
                pos += salto as u64;
                continue;
            }
            let cabe = ((fin - pos) as usize).min(resto.len());
            let en_curso = match &mut actual {
                Some(e) => e,
                None => {
                    let ruta = ruta_etapa(etapa, f);
                    if let Some(padre) = parent_dir(&ruta) {
                        crear_arbol(padre);
                    }
                    let _ = sys::unlink(&ruta);
                    let fd = sys::open(&ruta, O_WRONLY);
                    if fd < 0 {
                        return Err(SIN_ESCRIBIR);
                    }
                    actual.insert(EnCurso { fd: fd as u64, medidor: Medidor::default() })
                }
            };
            en_curso.medidor.tramo(&resto[..cabe]);
            sys::write_all(en_curso.fd, &resto[..cabe]).map_err(|_| SIN_ESCRIBIR)?;
            resto = &resto[cabe..];
            pos += cabe as u64;
            if pos == fin {
                if let Some(mut e) = actual.take() {
                    let medida = core::mem::take(&mut e.medidor).fin();
                    let cierre = sys::close(e.fd);
                    core::mem::forget(e);
                    if cierre < 0 {
                        return Err(SIN_ESCRIBIR);
                    }
                    if medida.size != f.size || medida.hash != f.hash_hex {
                        let _ = sys::unlink(&ruta_etapa(etapa, f));
                        return Err("hash corrupto en fichero descargado");
                    }
                }
                idx += 1;
            }
        }
        Ok(())
    };

    if opts.origen.es_local() {
        leer_span(&opts.origen.artefacto("rootfs.pack"), span.start, span.len(), &mut recibir)?;
    } else {
        net::https_download_span_a(
            &opts.origen.artefacto("rootfs.pack"),
            None,
            span.start,
            span.len(),
            &mut recibir,
        )?;
    }
    Ok(())
}

fn crear_arbol(dir: &str) {
    let mut acc = String::new();
    for parte in dir.trim_start_matches('/').split('/') {
        if parte.is_empty() {
            continue;
        }
        acc.push('/');
        acc.push_str(parte);
        let _ = sys::mkdir(&acc);
    }
}

/// Comprobación previa: sin sitio para preparar **y** deshacer, no se empieza.
fn comprobar_espacio(
    man: &Manifest,
    cambian: &[FileEntry],
    pendientes: &[FileEntry],
) -> Result<(), &'static str> {
    let mut fs = soso_abi::FsInfo::default();
    if sys::fsinfo(&mut fs) < 0 || fs.block_size == 0 {
        // Sin el dato no se inventa una comprobación: se avisa y se sigue.
        println!("soso-update: aviso: no pude leer el espacio libre");
        return Ok(());
    }
    let necesidad = descarga::necesidad(man, cambian, pendientes, |ruta| {
        let mut st = soso_abi::Stat::default();
        (sys::stat(&format!("/{ruta}"), &mut st) >= 0).then_some(st.size)
    });
    let cap = soso_update_core::txn::Capacidad {
        sosofs_libre: fs.free_blocks.saturating_mul(fs.block_size),
        hueco_kernel: soso_update_core::UPD_KERNEL_SLOT_SIZE as u64,
        registro_arranque: soso_update_core::UPD_BOOTREC_SIZE,
        meta_kernel: soso_update_core::UPD_KERNEL_META_SIZE,
    };
    match soso_update_core::txn::preflight(&necesidad, &cap) {
        Ok(()) => Ok(()),
        Err(soso_update_core::txn::PreflightError::SinEspacio { necesita, libre }) => {
            println!(
                "espacio: hacen falta {} y hay {}",
                humano(necesita),
                humano(libre)
            );
            Err("sin espacio para preparar la actualización y poder deshacerla")
        }
        Err(soso_update_core::txn::PreflightError::KernelNoCabe { .. }) => {
            Err("el kernel de la release no cabe en el hueco de la ESP")
        }
        Err(_) => Err("los huecos de la ESP no tienen el tamaño esperado"),
    }
}

// ------------------------------------------------- punto de recuperación

/// Directorio del punto de una operación.
fn dir_punto(id: TxnId) -> String {
    format!("/var/lib/soso-update/{}", id.dir())
}

/// `Almacen` sobre el sistema real: lee del rootfs y guarda las copias dentro
/// del directorio de la operación, donde el recuperador del kernel las busca.
struct AlmacenSoso {
    libre: u64,
}

impl Almacen for AlmacenSoso {
    fn medir_sistema(&mut self, ruta: &str) -> Result<Option<Contenido>, ()> {
        let mut st = soso_abi::Stat::default();
        match sys::stat(&format!("/{ruta}"), &mut st) {
            e if e == -soso_abi::ENOENT => Ok(None),
            e if e < 0 => Err(()),
            _ => medir_fichero(&format!("/{ruta}")).map(Some).ok_or(()),
        }
    }

    fn copiar(&mut self, punto: TxnId, ruta: &str) -> Result<(), ()> {
        copiar_fichero(&format!("/{ruta}"), &format!("{}/respaldo/{ruta}", dir_punto(punto)))
    }

    fn medir_copia(&mut self, punto: TxnId, ruta: &str) -> Option<Contenido> {
        medir_fichero(&format!("{}/respaldo/{ruta}", dir_punto(punto)))
    }

    fn guardar_punto(&mut self, p: &Punto) -> Result<(), ()> {
        let destino = format!("{}/punto.rec", dir_punto(p.id));
        if let Some(padre) = parent_dir(&destino) {
            crear_arbol(padre);
        }
        // Se borra antes: sobrescribir uno más largo dejaría cola del anterior.
        let _ = sys::unlink(&destino);
        escribir(&destino, &p.format()).map_err(|_| ())
    }

    fn borrar_punto(&mut self, punto: TxnId) -> Result<(), ()> {
        let _ = sys::unlink(&format!("{}/punto.rec", dir_punto(punto)));
        Ok(())
    }

    fn espacio_libre(&mut self) -> u64 {
        self.libre
    }
}

/// Comprueba un punto releyendo sus copias, que es la única forma de saber si
/// sirve. `Almacen` guarda; `Sistema` es lo que lee el verificador.
fn verificar_punto(p: &Punto, a: &mut AlmacenSoso) -> Result<(), soso_update_core::txn::aplicador::Fallo> {
    struct Lector<'a> {
        a: &'a mut AlmacenSoso,
        id: TxnId,
    }
    impl soso_update_core::txn::aplicador::Sistema for Lector<'_> {
        fn leer(
            &mut self,
            _de: soso_update_core::txn::aplicador::De,
            _ruta: &str,
        ) -> Option<Vec<u8>> {
            None // verificar sólo mide
        }
        fn medir(
            &mut self,
            de: soso_update_core::txn::aplicador::De,
            ruta: &str,
        ) -> Option<Contenido> {
            (de == soso_update_core::txn::aplicador::De::Respaldo)
                .then(|| self.a.medir_copia(self.id, ruta))
                .flatten()
        }
        fn escribir(&mut self, _r: &str, _d: &[u8]) -> Result<(), ()> {
            Ok(())
        }
        fn borrar(&mut self, _r: &str) -> Result<(), ()> {
            Ok(())
        }
        fn guardar_diario(
            &mut self,
            _j: &soso_update_core::txn::journal::Journal,
        ) -> Result<(), ()> {
            Ok(())
        }
    }
    p.verificar(&mut Lector { a, id: p.id })
}

/// Puntos de recuperación guardados, del más reciente al más antiguo según el
/// orden del directorio. Es lo que permite a `estado` decir **a qué versión se
/// puede volver** y si esa vuelta está verificada.
fn puntos_guardados() -> Vec<Punto> {
    let mut out = Vec::new();
    let fd = sys::open("/var/lib/soso-update", O_RDONLY);
    if fd < 0 {
        return out;
    }
    let mut ents = [soso_abi::Dirent::default(); 32];
    // `getdents` devuelve **bytes**, no entradas, y **por lotes**: hay que
    // llamarlo hasta que dé 0, como hace `ls`.
    let mut nombres: Vec<String> = Vec::new();
    loop {
        let n = sys::getdents(fd as u64, &mut ents);
        if n <= 0 {
            break;
        }
        let cuantas = (n as usize / soso_abi::DIRENT_SIZE).min(ents.len());
        for e in &ents[..cuantas] {
            if let Ok(s) = core::str::from_utf8(e.name_bytes()) {
                nombres.push(s.into());
            }
        }
    }
    let _ = sys::close(fd as u64);
    for nombre in nombres {
        let e = nombre.as_str();
        let nombre = e;
        if nombre == "." || nombre == ".." || nombre.is_empty() {
            continue;
        }
        let ruta = alloc::format!("/var/lib/soso-update/{nombre}/punto.rec");
        if let Some(datos) = read_file_bytes(&ruta, soso_update_core::txn::history::MAX_RECORD) {
            if let Ok(p) = Punto::parse(&datos) {
                out.push(p);
            }
        }
    }
    out
}

/// GUID de **esta** ESP, leído de `SOSOMODE.TXT`. Es lo que ata un punto a su
/// instalación: uno de otra máquina no se aplica aquí.
fn guid_esp() -> String {
    let mut buf = alloc::vec![0u8; soso_update_core::UPD_MODE_SIZE];
    let n = sys::upd_read(soso_abi::UPD_WHICH_MODE, 0, &mut buf);
    if n <= 0 {
        return String::new();
    }
    match soso_update_core::resolver_identidad(Some(&buf[..n as usize]), "") {
        soso_update_core::Identidad::Explicita(r) | soso_update_core::Identidad::Ajena(r) => {
            r.esp_guid
        }
        _ => String::new(),
    }
}

/// Crea y verifica el punto de recuperación de la versión **actual** antes de
/// tocar nada.
///
/// Es la regla de U5b: si el punto no se puede crear entero y releer, la
/// actualización **no sigue**. Prometer una vuelta atrás que nadie ha
/// comprobado es peor que no ofrecerla.
fn preparar_punto(man: &Manifest, cambian: &[FileEntry]) -> Result<Punto, &'static str> {
    let actual = read_release();
    let version = actual
        .as_ref()
        .map(|r| r.version.clone())
        .unwrap_or_else(|| "desconocida".into());
    let build = actual.as_ref().map(|r| r.build.clone()).unwrap_or_default();
    let kernel_hash = actual.map(|r| r.kernel).unwrap_or_default();

    let mut fs = soso_abi::FsInfo::default();
    let libre = if sys::fsinfo(&mut fs) >= 0 && fs.block_size > 0 {
        fs.free_blocks.saturating_mul(fs.block_size)
    } else {
        u64::MAX
    };

    let mut cambios: Vec<Cambio> = cambian.iter().map(|f| Cambio::Trae(f.path.clone())).collect();
    // `/etc/soso-release` se aplica y se deshace como el resto: si no, volver
    // atrás dejaría los binarios viejos anunciando la versión nueva.
    cambios.push(Cambio::Trae("etc/soso-release".into()));
    let id = TxnId::from_manifest(man.format().as_bytes());
    let mut almacen = AlmacenSoso { libre };
    match crear_punto(
        id,
        &version,
        &build,
        &guid_esp(),
        // El kernel activo: su tamaño no lo sabe el cliente —está en la ESP—,
        // así que se anota el hash que declara `/etc/soso-release`.
        Contenido { size: 0, hash: kernel_hash },
        &cambios,
        &mut almacen,
    ) {
        Ok(p) => Ok(p),
        Err(CrearError::SinEspacio { necesita, libre }) => {
            println!(
                "punto: hacen falta {} para poder deshacer y hay {}",
                humano(necesita),
                humano(libre)
            );
            Err("sin espacio para guardar la vuelta atrás")
        }
        Err(CrearError::Copia(r)) => {
            println!("punto: no pude copiar {r}");
            Err("no pude guardar la vuelta atrás")
        }
        Err(CrearError::Incompleto(r)) => {
            println!("punto: {r} no se relee igual que se escribió");
            Err("la vuelta atrás no se pudo verificar")
        }
        Err(CrearError::Registro) => Err("no pude registrar la vuelta atrás"),
    }
}

// ------------------------------------------------------ transición (U6)

/// Qué tiene esta máquina y qué le falta para poder recibir una actualización
/// **recuperable**. No toca nada: mirar antes de prometer es justamente el
/// punto —una instalación hecha con un live antiguo se actualiza, pero sin
/// vuelta atrás, y eso hay que decirlo antes de descargar, no después—.
fn cmd_transicion(args: &[String]) -> u8 {
    if let Some(i) = args.iter().position(|a| a == "--disco") {
        let Some(id) = args.get(i + 1).and_then(|s| s.parse::<u32>().ok()) else {
            println!("soso-update: --disco necesita el id del disco (mira «soso-install»)");
            return 2;
        };
        return pedir_provision(id);
    }
    let inv = inventario();
    let faltas = migracion::diagnosticar(&inv);
    if faltas.is_empty() {
        println!("transición: nada que hacer, esta instalación está al día");
        return 0;
    }
    println!("transición: falta algo en esta instalación");
    for f in &faltas {
        let marca = if f.bloquea() { "!!" } else { "  " };
        println!("  {marca} {}", f.descripcion());
    }
    if migracion::admite_recuperable(&faltas) {
        println!("puede actualizarse con vuelta atrás; lo marcado con «!!» sería lo que la impide");
    } else {
        println!("NO puede actualizarse con vuelta atrás todavía");
        println!("  reinicia: el kernel repone al arrancar los huecos que no estén a su tamaño");
    }
    0
}

/// Pide al shim que ponga al día la ESP de otro disco.
///
/// Lo hace el shim y no el kernel porque **crear** ficheros en FAT exige un
/// driver FAT completo: el kernel sólo sabe sobrescribir por LBA huecos que ya
/// existen. Bajo UEFI ese driver está, y puede abrir la ESP del disco instalado
/// por GUID. Por eso esto sólo tiene sentido desde el live: la petición la
/// atiende el shim **del live**, que es el que trae el código nuevo.
fn pedir_provision(disco: u32) -> u8 {
    if !arrancado_de_live() {
        println!("soso-update: «--disco» es para poner al día otra instalación desde el live");
        println!("  arrancado así, la petición la atendería el shim de esta misma máquina,");
        println!("  que es justo el que todavía no sabe hacerlo");
        return 1;
    }
    if let Some((esp_lba, _, _)) = particiones_de(disco) {
        let mut sectors = SectoresDisco { disco, base: esp_lba };
        let expanded = espfat_core::Volumen::abrir(&mut sectors).ok()
            .and_then(|mut vol| vol.localizar_cualquiera(b"SOSOTXN ", b"BIN").ok())
            .is_some_and(|slot| slot.size as usize >= soso_update_core::txn::bootrec::NATIVE_BOOTREC_SIZE);
        if expanded {
            println!("soso-update: transición legacy prohibida sobre registro OTA nativo");
            return 1;
        }
    }
    let Some(esp) = esp_guid_de(disco) else {
        println!("soso-update: no encuentro una ESP en el disco {disco}");
        println!("  «soso-install» lista los discos y sus particiones");
        return 1;
    };
    let payload = format!("SOSOBOOT v1\nPROVISION {esp}\ndisco id {disco}\n");
    if sys::bootreq_write(payload.as_bytes()) < 0 {
        println!("soso-update: no pude escribir la petición en SOSOBOOT.TXT de este USB");
        return 1;
    }
    println!("transición: pedida para la ESP {esp} del disco {disco}");
    println!("  reinicia **con el USB puesto**: el shim creará los huecos que falten,");
    println!("  actualizará su cargador y registrará la entrada de recuperación");
    libsoso::logln!("actualiza: transición pedida para la ESP {}", esp);
    0
}

/// GUID **único** de la primera partición de tipo ESP del disco.
fn esp_guid_de(disco: u32) -> Option<String> {
    const T_ESP: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
    let mut sec = [0u8; 512];
    if sys::disk_read(disco, 1, &mut sec) < 0 {
        return None;
    }
    let hdr = gptdisk::Header::parse(&sec).ok()?;
    let mut entradas = alloc::vec![0u8; hdr.entries_sectors() as usize * 512];
    if sys::disk_read(disco, hdr.entries_lba, &mut entradas) < 0 {
        return None;
    }
    let esperado = gptdisk::Guid::parse(T_ESP)?;
    for i in 0..hdr.num_entries as usize {
        let e = gptdisk::entry(&entradas, &hdr, i)?;
        if gptdisk::entry_used(e) && gptdisk::entry_type(e) == esperado {
            return Some(format!("{}", gptdisk::entry_unique(e)));
        }
    }
    None
}

/// ¿Estamos en el live? Se pregunta al registro de identidad de la ESP (U2).
fn arrancado_de_live() -> bool {
    let mut buf = alloc::vec![0u8; soso_update_core::UPD_MODE_SIZE];
    let n = sys::upd_read(soso_abi::UPD_WHICH_MODE, 0, &mut buf);
    let datos = (n > 0).then(|| &buf[..n as usize]);
    match soso_update_core::resolver_identidad(datos, "") {
        soso_update_core::Identidad::Explicita(r) => r.modo == soso_update_core::BootMode::Live,
        // Sin registro legible se trata como live, que es lo que hace el resto
        // del sistema con una ESP anterior a U2.
        _ => true,
    }
}

/// Mira los huecos de la ESP uno a uno. El kernel sólo los da por buenos si
/// están, miden lo que deben y sus clusters son consecutivos, así que un
/// `upd_read` que falle es exactamente «no se puede usar».
fn inventario() -> migracion::Inventario {
    let mut native=alloc::vec![0u8;soso_update_core::UPD_BOOTREC_NATIVE_SIZE];
    let native_read=sys::upd_read(soso_abi::UPD_WHICH_TXN_NATIVE,0,&mut native);
    let native_layout=native_read==native.len() as i64;
    let native_format=if native_layout {
        soso_update_core::txn::bootrec::BoundBootRecord::pick(&native).ok().map(|_|4)
            .or_else(||soso_update_core::txn::bootrec::BootRecord::pick_layout(
                soso_update_core::txn::bootrec::BootLayout::Native,&native).ok().map(|r|r.formato))
    } else {None};
    let mut huecos = Vec::new();
    for h in migracion::HUECOS {
        let which = match h.nombre {
            "SOSOTXN.BIN" if native_layout=>soso_abi::UPD_WHICH_TXN_NATIVE,
            "SOSOTXN.BIN" => soso_abi::UPD_WHICH_TXN,
            "SOSOKRN.BIN" => soso_abi::UPD_WHICH_KERNEL,
            "SOSOKRN.MET" => soso_abi::UPD_WHICH_META,
            "SOSOUPD.TXT" => UPD_WHICH_MAILBOX,
            "SOSONXT.BIN" => UPD_WHICH_KERNEL_STAGE,
            "SOSONXT.MET" => UPD_WHICH_KERNEL_STAGE_META,
            _ => soso_abi::UPD_WHICH_MODE,
        };
        let mut buf = [0u8; 512];
        let r = sys::upd_read(which, 0, &mut buf);
        huecos.push(if r > 0 {
            migracion::EstadoHueco::Listo
        } else if r == -libsoso::abi::ENOENT {
            migracion::EstadoHueco::Ausente
        } else {
            migracion::EstadoHueco::Inservible
        });
    }
    migracion::Inventario {
        huecos,
        formato_registro:native_format.or_else(||leer_bootrec_actual().map(|r|r.formato)),
        entrada_rescate: entrada_rescate_registrada(),
        log_fat:false,
        es_live:arrancado_de_live(),
    }
}

/// La NVRAM no la puede leer ni el kernel (no hay Runtime Services tras
/// `ExitBootServices`), así que se mira lo que el shim dejó escrito al
/// registrar las entradas.
fn entrada_rescate_registrada() -> bool {
    let mut buf = alloc::vec![0u8; soso_abi::BOOTREQ_SIZE];
    let n = sys::bootreq_read(&mut buf);
    if n <= 0 {
        return false;
    }
    let texto = String::from_utf8_lossy(&buf[..n as usize]);
    texto.lines().any(|l| l.trim_start().starts_with("rescate Boot"))
}

// ------------------------------------------------- exclusión de escritores

/// Toma la exclusión para esta operación. El mensaje de error dice **qué**
/// pasa, no un número: quien lo lee está intentando actualizar su ordenador.
///
/// Se toma **antes** de crear el punto, sin reserva todavía: lo primero es que
/// nadie más escriba las rutas que se van a copiar. La reserva se fija después,
/// cuando el punto ya dice cuánto ocupará restaurarlo.
fn tomar_exclusion() -> Result<(), String> {
    match sys::txn_lock(soso_abi::TXN_LOCK_TOMAR, 0) {
        r if r >= 0 => Ok(()),
        r if r == -libsoso::abi::EBUSY => Err(
            "ya hay una actualización en curso en esta máquina\n               espera a que termine, o reinicia si se quedó a medias"
                .into(),
        ),
        // Un kernel viejo no conoce la syscall. No es motivo para no
        // actualizar: es exactamente la máquina que más falta le hace.
        r if r == -libsoso::abi::ENOSYS => Ok(()),
        r => Err(format!("no pude tomar la exclusión de escritores (errno {})", -r)),
    }
}

fn soltar_exclusion() {
    let _ = sys::txn_lock(soso_abi::TXN_LOCK_SOLTAR, 0);
}

/// Con el punto ya creado se sabe el peor caso de la restauración: se reserva
/// para que los demás escritores no se lo coman antes de que haga falta.
fn reservar_para_restaurar(punto: &Punto) {
    let mut fs = soso_abi::FsInfo::default();
    let bloque = if sys::fsinfo(&mut fs) >= 0 && fs.block_size > 0 {
        fs.block_size
    } else {
        4096
    };
    let bloques = soso_update_core::txn::punto::reserva_efectiva(punto).div_ceil(bloque);
    let _ = sys::txn_lock(soso_abi::TXN_LOCK_TOMAR, bloques);
}

// --------------------------------------------------------------- armar

/// Contenido de `/etc/soso-release` para la versión nueva.
fn texto_release(man: &Manifest, sin_kernel: bool) -> String {
    let kernel_hash = if sin_kernel {
        read_release()
            .map(|r| r.kernel)
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| man.kernel_hash.clone())
    } else {
        man.kernel_hash.clone()
    };
    format!(
        "version={}\nbuild={}\nfecha={}\nkernel={}\n",
        man.version_raw, man.build, man.fecha, kernel_hash
    )
}

/// Deja la operación **armada**: diario durable, kernel preparado y registro de
/// arranque publicado. A partir de aquí no instala el cliente, sino el
/// recuperador del kernel en el siguiente arranque, antes de cargar firmware y
/// antes de `/bin/init`.
///
/// El orden es el del contrato U0: nada se publica en la ESP hasta que
/// completar o deshacer es posible **sólo** con lo que ya está en sosofs.
fn armar(
    opts: &Opts,
    man: &Manifest,
    etapa: &str,
    cambian: &[FileEntry],
    punto: &Punto,
) -> Result<(), &'static str> {
    let id = punto.id;
    let actual = read_release();
    let version_anterior = actual
        .as_ref()
        .map(|r| r.version.clone())
        .unwrap_or_else(|| "desconocida".into());

    let anterior = leer_bootrec_para_mutacion()?;
    if anterior.as_ref().is_some_and(|r| !r.permite_version(&man.version_raw) || !r.permite_version(&version_anterior)) {
        return Err("actualización incompatible con el suelo de versión");
    }

    // `/etc/soso-release` es un fichero administrado más: así la versión se
    // aplica y se deshace con el resto, en vez de escribirla alguien aparte.
    let release = texto_release(man, opts.sin_kernel);
    let ruta_release = format!("{etapa}/etc/soso-release");
    if let Some(p) = parent_dir(&ruta_release) {
        crear_arbol(p);
    }
    escribir(&ruta_release, release.as_bytes()).map_err(|_| "no pude preparar la versión")?;

    let mut j = Journal::nuevo(id, &man.version_raw, &version_anterior);
    j.kernel_nuevo = Some(Contenido {
        size: man.kernel_size,
        hash: man.kernel_hash.clone(),
    });
    // Sólo si de verdad consta: en una máquina recién instalada nadie ha
    // anotado el hash del kernel activo. Su vuelta atrás la gobierna
    // `SOSOKRN.MET`, que sí lo respalda al arrancar.
    j.kernel_anterior = (punto.kernel.hash.len() == 64).then(|| punto.kernel.clone());

    let respaldo_de = |ruta: &str| {
        punto
            .entradas
            .iter()
            .find(|e| e.path == ruta)
            .and_then(|e| e.respaldo.clone())
    };
    for f in cambian {
        let respaldo = respaldo_de(&f.path);
        j.entradas.push(Entrada {
            accion: if respaldo.is_some() { Accion::Reemplazar } else { Accion::Crear },
            progreso: Progreso::Respaldado,
            path: f.path.clone(),
            nuevo: Some(Contenido { size: f.size, hash: f.hash_hex.clone() }),
            respaldo,
        });
    }
    let resp_release = respaldo_de("etc/soso-release");
    j.entradas.push(Entrada {
        accion: if resp_release.is_some() { Accion::Reemplazar } else { Accion::Crear },
        progreso: Progreso::Respaldado,
        path: "etc/soso-release".into(),
        nuevo: Some(Contenido {
            size: release.len() as u64,
            hash: hex_sha256(release.as_bytes()),
        }),
        respaldo: resp_release,
    });

    // La secuencia tiene que seguir a la del diario que ya hubiera: se elige
    // siempre la copia de secuencia más alta, y empezar de cero dejaría ganar
    // al diario de la operación anterior.
    j.seq = seq_diario_existente(id) + 1;
    j.estado = TxnState::Preparado;
    j.validate().map_err(|_| "el diario de la operación no es coherente")?;
    guardar_diario(&j)?;

    // El kernel a su hueco de la ESP; su recuperación sigue siendo la del buzón.
    if !opts.sin_kernel {
        apply_kernel(opts, man).map_err(|_| "no pude preparar el kernel")?;
    }

    // Punto de compromiso: sólo ahora se publica el registro de arranque.
    let mut rec = BootRecord::nuevo(
        Decision::Armado,
        id,
        &man.version_raw,
        &version_anterior,
        anterior.as_ref().map(|r| r.seq + 1).unwrap_or(1),
    )
    .con_punto(id);
    if let Some(floor) = anterior.as_ref().and_then(|r| r.version_minima.as_deref()) {
        rec.elevar_suelo(floor).map_err(|_| "suelo de versión inválido")?;
    }
    publicar_bootrec(&rec)?;

    j.seq += 1;
    j.estado = TxnState::Armado;
    guardar_diario(&j)?;

    // Con la operación ya armada, sobra lo que no referencia nadie. El punto de
    // la versión activa y el que acabamos de crear se conservan: durante un
    // A→B→C conviven dos a propósito.
    let mut refs = alloc::vec![id];
    if let Some(p) = anterior.and_then(|r| r.punto) {
        if !refs.contains(&p) {
            refs.push(p);
        }
    }
    recoger_puntos(&refs);
    Ok(())
}

/// Secuencia más alta de los diarios que ya existan para esta operación.
fn seq_diario_existente(id: TxnId) -> u64 {
    let mut max = 0u64;
    for n in 0..2 {
        let ruta = format!("{}/diario.{n}", dir_punto(id));
        if let Some(d) = read_file_bytes(&ruta, soso_update_core::txn::history::MAX_RECORD) {
            if let Ok(j) = Journal::parse(&d) {
                max = max.max(j.seq);
            }
        }
    }
    max
}

/// El diario se escribe por turnos entre dos copias: una escritura cortada no
/// puede llevarse por delante la anterior.
fn guardar_diario(j: &Journal) -> Result<(), &'static str> {
    let destino = format!("{}/diario.{}", dir_punto(j.id), j.seq % 2);
    if let Some(p) = parent_dir(&destino) {
        crear_arbol(p);
    }
    escribir(&destino, &j.format()).map_err(|_| "no pude escribir el diario de la operación")
}

fn leer_bootrec_actual() -> Option<BootRecord> {
    let mut buf = alloc::vec![0u8; soso_update_core::UPD_BOOTREC_SIZE];
    let n = sys::upd_read(soso_abi::UPD_WHICH_TXN, 0, &mut buf);
    (n > 0).then(|| BootRecord::pick(&buf[..n as usize]).ok()).flatten()
}

fn leer_bootrec_para_mutacion() -> Result<Option<BootRecord>, &'static str> {
    let mut buf = alloc::vec![0u8; soso_update_core::UPD_BOOTREC_SIZE];
    let n = sys::upd_read(soso_abi::UPD_WHICH_TXN, 0, &mut buf);
    if n != buf.len() as _ {
        return Err("registro de arranque incompleto o inaccesible");
    }
    match BootRecord::pick(&buf) {
        Ok(r) if r.seq < u64::MAX => Ok(Some(r)),
        Err(soso_update_core::txn::bootrec::BootRecError::Registro(
            soso_update_core::RecordError::Vacia,
        )) => Ok(None),
        _ => Err("registro de arranque inválido; no se puede actualizar"),
    }
}

/// Escribe el registro en la ranura que le toca por secuencia.
fn publicar_bootrec(rec: &BootRecord) -> Result<(), &'static str> {
    let bytes = rec.format().map_err(|_| "registro de arranque inválido")?;
    let off = (rec.ranura() * soso_update_core::SLOT_SIZE) as u64;
    if sys::upd_write(soso_abi::UPD_WHICH_TXN, off, &bytes) < 0 {
        return Err("no pude publicar el registro de arranque (¿falta SOSOTXN.BIN?)");
    }
    Ok(())
}

// ------------------------------------------------- limpieza de puntos (U5e)

/// Borra un árbol entero. `unlink` quita ficheros y directorios **vacíos**, así
/// que hay que vaciarlos de dentro afuera.
fn borrar_arbol(ruta: &str) {
    let fd = sys::open(ruta, O_RDONLY);
    if fd >= 0 {
        let mut ents = [soso_abi::Dirent::default(); 32];
        let mut hijos: Vec<String> = Vec::new();
        loop {
            let n = sys::getdents(fd as u64, &mut ents);
            if n <= 0 {
                break;
            }
            let cuantas = (n as usize / soso_abi::DIRENT_SIZE).min(ents.len());
            for e in &ents[..cuantas] {
                if let Ok(nombre) = core::str::from_utf8(e.name_bytes()) {
                    if nombre != "." && nombre != ".." && !nombre.is_empty() {
                        hijos.push(nombre.into());
                    }
                }
            }
        }
        let _ = sys::close(fd as u64);
        for h in hijos {
            borrar_arbol(&format!("{ruta}/{h}"));
        }
    }
    let _ = sys::unlink(ruta);
}

/// Recoge los puntos que ya no referencia nadie.
///
/// `referencias` son el punto con el que la versión activa puede volver atrás y
/// el que se está armando. Si no consta ninguna, **no se recoge nada**: sin
/// saber cuál es el bueno, borrar es peor que ocupar sitio. Y no se recoge por
/// tiempo ni por falta de espacio, nunca (sección 3.6 del plan).
fn recoger_puntos(referencias: &[TxnId]) {
    let todos: Vec<TxnId> = puntos_guardados().into_iter().map(|p| p.id).collect();
    for id in soso_update_core::txn::punto::a_recoger(&todos, referencias) {
        println!("  recogido el punto {} (ya no lo referencia nadie)", id.dir());
        borrar_arbol(&dir_punto(id));
    }
}

// ------------------------------------------ recuperación desde el live (U6)

/// Mira, desde el live, qué vuelta atrás tiene guardada **otra** instalación, y
/// —con `--pedir`— se la deja registrada para su próximo arranque.
///
/// Es la cuarta vía de recuperación de §3.6: la de cuando falla el shim, la ESP
/// o la recuperación interna. No llama al instalador: aquí no se formatea nada.
fn cmd_recuperar(args: &[String]) -> u8 {
    let pedir = args.iter().any(|a| a == "--pedir");
    let restaurar = args.iter().any(|a| a == "--restaurar");
    let disco = match args.iter().position(|a| a == "--disco") {
        Some(i) => match args.get(i + 1).and_then(|s| s.parse::<u32>().ok()) {
            Some(d) => d,
            None => {
                println!("soso-update: --disco necesita el id del disco (mira «soso-install»)");
                return 2;
            }
        },
        // Sin disco se enumera: quien llega aquí desde un live no tiene por qué
        // saberse los números de sus discos de memoria.
        None => return enumerar_recuperables(),
    };

    let (esp_lba, fs_lba, fs_bloques) = match particiones_de(disco) {
        Some(v) => v,
        None => {
            println!("soso-update: el disco {disco} no parece una instalación de soso");
            println!("  hace falta una ESP y una partición con sosofs");
            return 1;
        }
    };

    // 1) El registro de arranque de esa máquina: qué dice y a qué punto apunta.
    let mut sectores = SectoresDisco { disco, base: esp_lba };
    use soso_update_core::txn::bootrec::BootLayout;
    let declared_size = espfat_core::Volumen::abrir(&mut sectores).ok()
        .and_then(|mut vol| vol.localizar_cualquiera(b"SOSOTXN ", b"BIN").ok())
        .map(|slot| slot.size as usize);
    if declared_size.is_some_and(|size| size >= BootLayout::Native.size()) {
        // Diagnostic only. Do not mount the foreign native root with the
        // legacy FS adapter or request a legacy ESP provisioning operation.
        if let Some(raw) = leer_hueco_esp(&mut sectores, b"SOSOTXN ", b"BIN", BootLayout::Native.size()) {
            match BootRecord::pick_layout(BootLayout::Native, &raw) {
                Ok(rec) => println!("disco {disco}: {} → decisión nativa «{}»",
                    rec.version_efectiva(), rec.decision.as_str()),
                Err(soso_update_core::txn::bootrec::BootRecError::Registro(
                    soso_update_core::RecordError::Vacia)) =>
                    println!("disco {disco}: registro nativo vacío"),
                Err(e) => {
                    println!("disco {disco}: registro nativo inválido ({e:?})");
                    return 1;
                }
            }
        } else {
            println!("disco {disco}: registro nativo no utilizable; no se modifica");
            return 1;
        }
        println!("  recuperación nativa en solo lectura; transición legacy prohibida");
        return if pedir || restaurar { 1 } else { 0 };
    }
    let Some(raw) = leer_hueco_esp(&mut sectores, b"SOSOTXN ", b"BIN", soso_update_core::UPD_BOOTREC_SIZE) else {
        println!("soso-update: esa ESP no tiene SOSOTXN.BIN utilizable");
        println!("  ponla al día primero: soso-update transicion --disco {disco}");
        return 1;
    };
    let rec = match BootRecord::pick(&raw) {
        Ok(r) => r,
        // Un hueco a ceros no es un registro roto: es una máquina que no ha
        // actualizado nunca, y decirlo como avería sería alarmar por nada.
        Err(soso_update_core::txn::bootrec::BootRecError::Registro(
            soso_update_core::RecordError::Vacia,
        )) => {
            println!("disco {disco}: nunca ha actualizado; no hay nada que deshacer");
            return 1;
        }
        Err(e) => {
            println!("soso-update: su registro de arranque no se puede leer ({e:?})");
            return 1;
        }
    };
    println!("disco {disco}: {} → decisión «{}»", rec.version_efectiva(), rec.decision.as_str());
    let Some(punto_id) = rec.punto else {
        println!("  no consta ninguna copia guardada a la que volver");
        return 1;
    };

    // 2) Su sosofs. Sólo lectura salvo que se pida restaurar aquí mismo: el
    //    disco de otra máquina no se escribe por si acaso.
    let dev = BloquesDisco {
        disco,
        base: fs_lba,
        bloques: fs_bloques,
        escritura: restaurar,
    };
    let mut fs = match sosofs::Sosofs::mount(dev) {
        Ok(fs) => fs,
        Err(e) => {
            println!("soso-update: no pude montar su sistema de ficheros ({e:?})");
            return 1;
        }
    };
    let dir = punto_id.dir();
    let ruta = format!("/var/lib/soso-update/{dir}/punto.rec");
    let datos = fs
        .resolve(&ruta)
        .ok()
        .and_then(|ino| fs.read_file(ino).ok());
    let Some(datos) = datos else {
        println!("  el registro apunta a un punto que no está en su disco ({ruta})");
        return 1;
    };
    let punto = match Punto::parse(&datos) {
        Ok(p) => p,
        Err(e) => {
            println!("  su punto guardado está ilegible ({e:?})");
            return 1;
        }
    };
    if !rec.permite_version(&punto.version) || !rec.permite_version(&rec.version_anterior)
        || (rec.version_minima.is_some() && punto.version != rec.version_anterior) || rec.seq == u64::MAX {
        println!("soso-update: punto incompatible con el registro de arranque");
        return 1;
    }
    println!("  vuelta atrás guardada: {} ({} ficheros)", punto.version, punto.entradas.len());

    let mut sis = SistemaAjeno {
        fs: &mut fs,
        dir: dir.clone(),
        ahora: ahora_secs(),
    };
    if let Err(e) = punto.verificar(&mut sis) {
        println!("  pero la copia NO está completa ({e:?})");
        println!("  no registro nada: arrancaría a medias");
        return 1;
    }
    println!("  copia verificada");

    if restaurar {
        return restaurar_ahora(&mut sis, &punto, &rec, punto_id, &mut sectores, disco);
    }
    if !pedir {
        println!("para que la haga ese arranque:  soso-update recuperar --disco {disco} --pedir");
        println!("para hacerla desde aquí ahora:  soso-update recuperar --disco {disco} --restaurar");
        return 0;
    }

    // 3) Se **pide**, no se restaura desde aquí. Quien escribe en ese sosofs
    //    tiene que ser su propio kernel: es el único que puede excluir a otros
    //    escritores y llevar el diario. Aquí sólo se deja la decisión.
    let mut nuevo = BootRecord::nuevo(
        Decision::Rescatar,
        rec.id,
        rec.version_efectiva(),
        &rec.version_anterior,
        rec.seq + 1,
    )
    .con_punto(punto_id);
    if let Some(floor) = &rec.version_minima {
        if nuevo.elevar_suelo(floor).is_err() { return 1; }
    }
    let bytes = match nuevo.format() {
        Ok(b) => b,
        Err(e) => {
            println!("soso-update: no pude formar el registro ({e:?})");
            return 1;
        }
    };
    let off = nuevo.ranura() * soso_update_core::SLOT_SIZE;
    if !escribir_hueco_esp(&mut sectores, b"SOSOTXN ", b"BIN", soso_update_core::UPD_BOOTREC_SIZE, off, &bytes) {
        println!("soso-update: no pude escribir en su SOSOTXN.BIN");
        return 1;
    }
    println!("registrado: al arrancar ese disco volverá a {}", rec.version_anterior);
    libsoso::logln!("actualiza: rescate registrado para el disco {} → {}", disco, rec.version_anterior);
    0
}

/// Restaura el punto **desde aquí**, sobre el disco de la otra máquina.
///
/// Es la vía para cuando su kernel no arranca y por tanto no puede atender un
/// `rescatar`. El orden es el mismo que usa ese kernel cuando sí puede: el
/// punto ya está verificado entero, se restauran los ficheros, se cierra el
/// diario de la operación deshecha y sólo entonces se publica la decisión —si
/// se corta antes, el registro sigue pidiendo rescate y repetirlo es inofensivo,
/// porque cada paso es idempotente—.
///
/// Se publica `revertido`, no `restaurado-a-prueba`. «A prueba» significa que
/// **un arranque de esa máquina lo intentó y no sabemos cómo acabó**, y aquí no
/// ha arrancado nadie: dejarlo a prueba hace que su primer encendido diagnostique
/// un fallo que no ha ocurrido —que es exactamente lo que pasó la primera vez
/// que se probó esto—. Un estado que describe un arranque sólo lo puede escribir
/// ese arranque.
fn restaurar_ahora(
    sis: &mut SistemaAjeno<'_>,
    punto: &Punto,
    rec: &BootRecord,
    punto_id: TxnId,
    sectores: &mut SectoresDisco,
    disco: u32,
) -> u8 {
    use soso_update_core::txn::aplicador;

    if let Err(e) = aplicador::restaurar(&punto.entradas, sis) {
        println!("soso-update: fallo restaurando ({e:?})");
        println!("  su disco puede haber quedado a medias: repite esta misma orden");
        return 1;
    }
    println!("restaurados {} ficheros de {}", punto.entradas.len(), punto.version);

    if let Some(mut j) = leer_diario_ajeno(sis) {
        if soso_update_core::txn::rescate::cerrar_diario(&mut j) {
            use soso_update_core::txn::aplicador::Sistema;
            if sis.guardar_diario(&j).is_err() {
                println!("soso-update: no pude cerrar su diario; no publico la decisión");
                println!("  repite la orden: hasta que se publique, su registro sigue pidiendo rescate");
                return 1;
            }
        }
    }

    let mut nuevo = BootRecord::nuevo(
        Decision::Revertido,
        rec.id,
        rec.version_efectiva(),
        &rec.version_anterior,
        rec.seq + 1,
    )
    .con_punto(punto_id);
    if let Some(floor) = &rec.version_minima {
        if nuevo.elevar_suelo(floor).is_err() { return 1; }
    }
    let Ok(bytes) = nuevo.format() else {
        println!("soso-update: no pude formar su registro de arranque");
        return 1;
    };
    let off = nuevo.ranura() * soso_update_core::SLOT_SIZE;
    if !escribir_hueco_esp(
        sectores,
        b"SOSOTXN ",
        b"BIN",
        soso_update_core::UPD_BOOTREC_SIZE,
        off,
        &bytes,
    ) {
        println!("soso-update: restauré los ficheros pero no pude escribir su SOSOTXN.BIN");
        println!("  repite la orden con el disco conectado");
        return 1;
    }
    println!("disco {disco}: vuelto a {}; ya puede arrancar", rec.version_anterior);
    libsoso::logln!(
        "actualiza: restaurado el disco {} a {} desde el live",
        disco,
        rec.version_anterior
    );
    0
}

/// El diario de la operación que se acaba de deshacer, si está.
fn leer_diario_ajeno(sis: &mut SistemaAjeno<'_>) -> Option<Journal> {
    let mut mejor: Option<Journal> = None;
    for n in 0..2 {
        let ruta = format!("/var/lib/soso-update/{}/diario.{n}", sis.dir);
        let datos = sis.fs.resolve(&ruta).ok().and_then(|i| sis.fs.read_file(i).ok());
        if let Some(j) = datos.and_then(|d| Journal::parse(&d).ok()) {
            if mejor.as_ref().is_none_or(|m| j.seq > m.seq) {
                mejor = Some(j);
            }
        }
    }
    mejor
}

/// Recorre los discos que no son el de arranque y dice de cuáles se puede
/// recuperar algo. No escribe nada.
fn enumerar_recuperables() -> u8 {
    let mut discos = [soso_abi::DiskInfo::default(); 8];
    let n = sys::disk_list(&mut discos);
    if n <= 0 {
        println!("soso-update: no veo ningún disco");
        return 1;
    }
    let mut vistos = 0;
    for d in &discos[..n as usize] {
        if d.flags & soso_abi::DISK_FLAG_BOOT != 0 {
            continue;
        }
        if particiones_de(d.id).is_none() {
            continue;
        }
        vistos += 1;
        println!("--- disco {} ---", d.id);
        let _ = cmd_recuperar(&[String::from("--disco"), alloc::format!("{}", d.id)]);
    }
    if vistos == 0 {
        println!("soso-update: ningún otro disco tiene una instalación de soso");
        return 1;
    }
    0
}

/// `(primer LBA de la ESP, primer LBA del sosofs, bloques del sosofs)`.
fn particiones_de(disco: u32) -> Option<(u64, u64, u64)> {
    const T_ESP: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
    let mut sec = [0u8; 512];
    if sys::disk_read(disco, 1, &mut sec) < 0 {
        return None;
    }
    let hdr = gptdisk::Header::parse(&sec).ok()?;
    let mut entradas = alloc::vec![0u8; hdr.entries_sectors() as usize * 512];
    if sys::disk_read(disco, hdr.entries_lba, &mut entradas) < 0 {
        return None;
    }
    let tipo_esp = gptdisk::Guid::parse(T_ESP)?;
    let (mut esp, mut fs) = (None, None);
    for i in 0..hdr.num_entries as usize {
        let Some(e) = gptdisk::entry(&entradas, &hdr, i) else {
            continue;
        };
        if !gptdisk::entry_used(e) {
            continue;
        }
        let primero = gptdisk::entry_first_lba(e);
        if esp.is_none() && gptdisk::entry_type(e) == tipo_esp {
            esp = Some(primero);
            continue;
        }
        // El sosofs se reconoce por su superbloque, no por el tipo de
        // partición: el tipo lo elige quien particiona y puede ser cualquiera.
        if fs.is_none() {
            let mut cab = [0u8; 512];
            if sys::disk_read(disco, primero, &mut cab) >= 0 && sosofs::layout::looks_like_sosofs(&cab) {
                let bloques = (gptdisk::entry_last_lba(e) + 1 - primero) / 8;
                fs = Some((primero, bloques));
            }
        }
    }
    let (fs_lba, fs_bloques) = fs?;
    Some((esp?, fs_lba, fs_bloques))
}

fn leer_hueco_esp(
    s: &mut SectoresDisco,
    nombre: &[u8; 8],
    ext: &[u8; 3],
    tamano: usize,
) -> Option<Vec<u8>> {
    let slot = {
        let mut vol = espfat_core::Volumen::abrir(&mut *s).ok()?;
        vol.localizar(nombre, ext, tamano).ok()?
    };
    let mut datos = alloc::vec![0u8; tamano];
    for (i, trozo) in datos.chunks_mut(espfat_core::SECTOR).enumerate() {
        if sys::disk_read(s.disco, s.base + slot.data_lba + i as u64, trozo) < 0 {
            return None;
        }
    }
    Some(datos)
}

fn escribir_hueco_esp(
    s: &mut SectoresDisco,
    nombre: &[u8; 8],
    ext: &[u8; 3],
    tamano: usize,
    offset: usize,
    datos: &[u8],
) -> bool {
    let Some(slot) = espfat_core::Volumen::abrir(&mut *s)
        .ok()
        .and_then(|mut v| v.localizar(nombre, ext, tamano).ok())
    else {
        return false;
    };
    let base = slot.data_lba + (offset / espfat_core::SECTOR) as u64;
    for (i, trozo) in datos.chunks(espfat_core::SECTOR).enumerate() {
        if sys::disk_write(s.disco, s.base + base + i as u64, trozo) < 0 {
            return false;
        }
    }
    true
}

/// Acceso por sectores a una partición de **otro** disco, para `espfat-core`.
struct SectoresDisco {
    disco: u32,
    base: u64,
}

// Por referencia también: los dos ayudantes de abajo prestan el mismo acceso a
// sectores dos veces —una para localizar el hueco y otra para leerlo o
// escribirlo— y sin esto habría que duplicarlo.
impl espfat_core::Sectores for &mut SectoresDisco {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), espfat_core::FatError> {
        (**self).leer(lba, buf)
    }
    fn escribir(&mut self, lba: u64, buf: &[u8]) -> Result<(), espfat_core::FatError> {
        (**self).escribir(lba, buf)
    }
}

impl espfat_core::Sectores for SectoresDisco {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), espfat_core::FatError> {
        if sys::disk_read(self.disco, self.base + lba, buf) < 0 {
            return Err(espfat_core::FatError::Io);
        }
        Ok(())
    }
    fn escribir(&mut self, lba: u64, buf: &[u8]) -> Result<(), espfat_core::FatError> {
        if sys::disk_write(self.disco, self.base + lba, buf) < 0 {
            return Err(espfat_core::FatError::Io);
        }
        Ok(())
    }
}

/// Acceso por bloques de 4 KiB al sosofs de otro disco.
///
/// Nace **sólo lectura** a propósito: mirar el disco de otra máquina es lo
/// normal, y escribirlo la excepción que hay que pedir a mano. Con `escritura`
/// puesto, es la reparación offline: para cuando el kernel de esa máquina no
/// arranca y por tanto no puede atender una petición de rescate.
struct BloquesDisco {
    disco: u32,
    base: u64,
    bloques: u64,
    escritura: bool,
}

impl block_dev::BlockDevice for BloquesDisco {
    fn block_count(&self) -> u64 {
        self.bloques
    }
    fn read_block(&mut self, block: u64, buf: &mut block_dev::Block) -> Result<(), block_dev::BlockError> {
        if block >= self.bloques {
            return Err(block_dev::BlockError::OutOfRange);
        }
        if sys::disk_read(self.disco, self.base + block * 8, buf) < 0 {
            return Err(block_dev::BlockError::Io);
        }
        Ok(())
    }
    fn write_block(&mut self, block: u64, buf: &block_dev::Block) -> Result<(), block_dev::BlockError> {
        if !self.escritura {
            return Err(block_dev::BlockError::Io);
        }
        if block >= self.bloques {
            return Err(block_dev::BlockError::OutOfRange);
        }
        if sys::disk_write(self.disco, self.base + block * 8, buf) < 0 {
            return Err(block_dev::BlockError::Io);
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), block_dev::BlockError> {
        Ok(())
    }
}

/// El sistema de ficheros de la otra máquina, visto por el verificador y por el
/// restaurador. Lo que pueda hacer depende del dispositivo: si se montó sólo
/// lectura, las escrituras fallan abajo, no aquí.
struct SistemaAjeno<'a> {
    fs: &'a mut sosofs::Sosofs<BloquesDisco>,
    dir: String,
    ahora: u64,
}

impl soso_update_core::txn::aplicador::Sistema for SistemaAjeno<'_> {
    fn leer(&mut self, de: soso_update_core::txn::aplicador::De, ruta: &str) -> Option<Vec<u8>> {
        let ino = self.fs.resolve(&self.copia(de, ruta)).ok()?;
        self.fs.read_file(ino).ok()
    }
    fn medir(&mut self, de: soso_update_core::txn::aplicador::De, ruta: &str) -> Option<Contenido> {
        self.por_tramos(de, ruta, None).ok()
    }
    fn poner(
        &mut self,
        de: soso_update_core::txn::aplicador::De,
        ruta: &str,
        c: &Contenido,
    ) -> Result<(), soso_update_core::txn::aplicador::Fallo> {
        use soso_update_core::txn::aplicador::{De, Fallo};
        match self.medir(de, ruta) {
            None if de == De::Preparado => return Err(Fallo::FaltaPreparado(ruta.into())),
            None => return Err(Fallo::FaltaRespaldo(ruta.into())),
            Some(m) if m != *c => return Err(Fallo::HashDistinto(ruta.into())),
            Some(_) => {}
        }
        let copiado = self.escribir(ruta, &[]).and_then(|_| {
            let destino = self.fs.resolve(&format!("/{}", ruta.trim_start_matches('/'))).map_err(|_| ())?;
            self.por_tramos(de, ruta, Some(destino))
        });
        if copiado.as_ref() != Ok(c) {
            return Err(Fallo::Escritura(ruta.into()));
        }
        Ok(())
    }
    fn escribir(&mut self, rel: &str, datos: &[u8]) -> Result<(), ()> {
        let destino = format!("/{}", rel.trim_start_matches('/'));
        let (dir, nombre) = partir(&destino).ok_or(())?;
        let padre = self.crear_arbol(dir)?;
        // Igual que el aplicador del kernel: quitar y crear, no modificar en
        // sitio. La copia en escritura del sosofs deja la generación anterior
        // intacta hasta el commit, así que un corte aquí no mezcla nada.
        let _ = self.fs.unlink(padre, nombre);
        self.fs
            .create_file(padre, nombre, datos, self.ahora)
            .map(|_| ())
            .map_err(|_| ())
    }

    fn borrar(&mut self, rel: &str) -> Result<(), ()> {
        let destino = format!("/{}", rel.trim_start_matches('/'));
        let Some((dir, nombre)) = partir(&destino) else {
            return Ok(());
        };
        let Ok(padre) = self.fs.resolve(dir) else {
            return Ok(());
        };
        // Que ya no esté no es un error: restaurar es idempotente.
        let _ = self.fs.unlink(padre, nombre);
        Ok(())
    }

    fn guardar_diario(&mut self, j: &Journal) -> Result<(), ()> {
        let destino = format!(
            "/var/lib/soso-update/{}/diario.{}",
            self.dir,
            j.seq % 2
        );
        let (dir, nombre) = partir(&destino).ok_or(())?;
        let padre = self.crear_arbol(dir)?;
        let datos = j.format();
        let _ = self.fs.unlink(padre, nombre);
        self.fs
            .create_file(padre, nombre, &datos, self.ahora)
            .map(|_| ())
            .map_err(|_| ())
    }
}

impl SistemaAjeno<'_> {
    fn copia(&self, de: soso_update_core::txn::aplicador::De, ruta: &str) -> String {
        use soso_update_core::txn::aplicador::De;
        match de {
            De::Preparado => format!("/var/lib/soso-update/{}/etapa/{ruta}", self.dir),
            De::Respaldo => format!("/var/lib/soso-update/{}/respaldo/{ruta}", self.dir),
        }
    }

    /// Recorre una copia por tramos, la mide y, si hay destino, la añade a él.
    fn por_tramos(
        &mut self,
        de: soso_update_core::txn::aplicador::De,
        ruta: &str,
        destino: Option<u64>,
    ) -> Result<Contenido, ()> {
        let ino = self.fs.resolve(&self.copia(de, ruta)).map_err(|_| ())?;
        let total = self.fs.stat_inode(ino).map_err(|_| ())?.size.get() as usize;
        let mut buf = alloc::vec![0u8; total.min(HASH_BUF)];
        let mut medidor = Medidor::default();
        let mut hecho = 0;
        while hecho < total {
            let n = (total - hecho).min(HASH_BUF);
            self.fs.read_file_range(ino, hecho, n, &mut buf[..n]).map_err(|_| ())?;
            medidor.tramo(&buf[..n]);
            if let Some(d) = destino {
                self.fs.append_file(d, &buf[..n], self.ahora).map_err(|_| ())?;
            }
            hecho += n;
        }
        Ok(medidor.fin())
    }

    /// `mkdir -p` sobre el sistema de ficheros ajeno.
    fn crear_arbol(&mut self, ruta: &str) -> Result<u64, ()> {
        let mut ino = sosofs::layout::ROOT_INODE;
        for parte in ruta.split('/').filter(|p| !p.is_empty()) {
            ino = match self.fs.lookup(ino, parte) {
                Ok(hijo) => hijo,
                Err(_) => self.fs.mkdir(ino, parte, self.ahora).map_err(|_| ())?,
            };
        }
        Ok(ino)
    }
}

/// Hora de pared del **live**, para las fechas de lo que se escriba en el
/// disco ajeno. No es la de esa máquina, pero es la única que hay y anotar cero
/// sería peor.
fn ahora_secs() -> u64 {
    let mut t = soso_abi::Timespec::default();
    if sys::clock_gettime(soso_abi::CLOCK_REALTIME, &mut t) < 0 {
        return 0;
    }
    t.tv_sec as u64
}

/// `/a/b/c` → `("/a/b", "c")`.
fn partir(ruta: &str) -> Option<(&str, &str)> {
    let i = ruta.rfind('/')?;
    let (dir, nombre) = ruta.split_at(i);
    let nombre = &nombre[1..];
    if nombre.is_empty() {
        return None;
    }
    Some((if dir.is_empty() { "/" } else { dir }, nombre))
}



// Restored legacy CLI and compatibility helpers required by the retained commands.

fn humano(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{},{} MB", bytes / (1024 * 1024), (bytes % (1024 * 1024)) / 104858)
    } else if bytes >= 1024 {
        format!("{} kB", bytes / 1024)
    } else {
        format!("{bytes} B")
    }
}

/// Vuelta atrás manual (U5d).
///
/// Es la vía para cuando la versión nueva arranca pero algo no funciona —una
/// aplicación, el WiFi—, que es justo cuando la confirmación ya se dio por
/// buena. Muestra qué va a hacer, **verifica el punto antes de prometer nada** y
/// deja la petición durable; la restauración la ejecuta el arranque siguiente,
/// que es la única forma de no sustituir ejecutables por debajo de procesos
/// vivos.

fn cmd_revertir(args: &[String]) -> u8 {
    let si = args.iter().any(|a| a == "--yes" || a == "--si");
    let anterior = match leer_bootrec_para_mutacion() {
        Ok(r) => r,
        Err(e) => { println!("soso-update: {e}"); return 1; }
    };
    let puntos = puntos_guardados();
    let Some(punto) = elegir_punto(puntos) else {
        println!("soso-update: no hay ninguna vuelta atrás guardada");
        println!("  sólo se puede volver a una versión que esta máquina haya instalado");
        diagnostico_puntos();
        return 1;
    };

    let actual = read_release()
        .map(|r| r.version)
        .unwrap_or_else(|| "desconocida".into());
    if anterior.as_ref().is_some_and(|r| !r.permite_version(&punto.version) || !r.permite_version(&actual)) {
        println!("soso-update: vuelta atrás incompatible con el suelo de versión");
        return 1;
    }
    println!("vuelta atrás: {actual} → {}", punto.version);
    println!("  operación {}", punto.id.dir());
    println!("  {} ficheros a restaurar", punto.entradas.len());

    // Verificar **antes** de escribir la petición: prometer una vuelta atrás
    // que no se ha comprobado es lo que este contrato evita.
    let mut almacen = AlmacenSoso { libre: u64::MAX };
    if let Err(e) = verificar_punto(&punto, &mut almacen) {
        println!("soso-update: la copia guardada no está completa ({e:?})");
        println!("  no registro la petición: arrancaría a medias");
        return 1;
    }
    let kernel = match plan_kernel_vuelta(&punto) {
        Ok(k) => k,
        Err(e) => {
            println!("soso-update: {e}");
            println!("  no registro la petición: kernel y sistema quedarían de versiones distintas");
            return 1;
        }
    };
    println!("  copia verificada");

    if !si {
        print!("¿Volver a {} en el próximo arranque? [s/N] ", punto.version);
        let resp: String = match libsoso::linea::Lector::new().siguiente() {
            Ok(Some(t)) => t.trim().into(),
            _ => String::new(),
        };
        let c = resp.chars().next().unwrap_or('\0');
        if c != 's' && c != 'S' && c != 'y' && c != 'Y' {
            println!("cancelado; no se ha escrito nada");
            return 0;
        }
    }

    let mut rec = BootRecord::nuevo(
        Decision::Rescatar,
        punto.id,
        &actual,
        &punto.version,
        anterior.as_ref().map(|r| r.seq + 1).unwrap_or(1),
    )
    .con_punto(punto.id);
    if let Some(floor) = anterior.as_ref().and_then(|r| r.version_minima.as_deref()) {
        if rec.elevar_suelo(floor).is_err() { return 1; }
    }
    // La identidad de la copia va antes que nada: es lo que usa el shim, también
    // los antiguos, para restaurar los bytes exactos.
    if let VueltaKernel::Restaurar(meta) = &kernel {
        if sys::upd_write(UPD_WHICH_META, 0, &meta.format()) < 0 {
            println!("soso-update: no pude identificar la copia del kernel; no registro la petición");
            return 1;
        }
    }
    if let Err(e) = publicar_bootrec(&rec) {
        println!("soso-update: {e}");
        return 1;
    }
    let buzon = match &kernel {
        VueltaKernel::SinCambios => None,
        VueltaKernel::Cancelar => Some(Mailbox::format_idle()),
        VueltaKernel::Restaurar(_) => Some(Mailbox::format_revertir()),
    };
    if buzon.is_some_and(|b| sys::upd_write(UPD_WHICH_MAILBOX, 0, &b) < 0) {
        println!("soso-update: el sistema volverá, pero no pude pedir el kernel; repite la orden antes de reiniciar");
        return 1;
    }
    if kernel == VueltaKernel::Cancelar {
        let _ = sys::upd_write(UPD_WHICH_META, 0, &KernelMeta::idle().format());
    }

    libsoso::logln!("actualiza: vuelta atrás a {} registrada", punto.version);
    println!("soso-update: registrado — reinicia y volverás a {}", punto.version);
    0
}

/// La operación confirmada a la que se le puede dar la vuelta, con todas sus
/// copias releídas.
struct VueltaNativa {
    journal: Journal,
    metadata: soso_update_core::txn::metadata::NativeMetadata,
    release: ReleaseInfo,
}

fn vuelta_nativa()->Result<VueltaNativa,String> {
    use soso_update_core::txn::{bootrec::BoundBootRecord,history::MAX_RECORD,native_apply};
    let mut raw=alloc::vec![0u8;soso_update_core::UPD_BOOTREC_NATIVE_SIZE];
    if sys::upd_read(soso_abi::UPD_WHICH_TXN_NATIVE,0,&mut raw)!=raw.len() as i64 {
        return Err("no pude leer la decisión de arranque".into());
    }
    let bound=BoundBootRecord::pick(&raw)
        .map_err(|_|String::from("no hay ninguna actualización de la que volver"))?;
    let record=bound.decision();
    match record.decision {
        Decision::Confirmado=>{}
        Decision::Revertido=>return Err(format!("la última actualización ya se deshizo; sigues en {}",record.version_anterior)),
        _=>return Err("hay una actualización sin terminar; reinicia antes".into()),
    }
    if !record.permite_version(&record.version_anterior) {
        return Err(format!("esta instalación ya no admite volver a {}",record.version_anterior));
    }
    let base=dir_punto(record.id);
    let a=native_read_verified(&format!("{base}/diario.0"),MAX_RECORD)?;
    let b=native_read_verified(&format!("{base}/diario.1"),MAX_RECORD)?;
    let journal=Journal::pick_native([Some(a.as_slice()),Some(b.as_slice())])
        .map_err(|e|format!("el diario de la última actualización no es válido: {e:?}"))?;
    if journal.id!=record.id || journal.estado!=TxnState::Confirmado {
        return Err("el diario no es el de la última actualización".into());
    }
    let metadata=native_read_verified(&format!("{base}/{}",native_apply::NATIVE_TRANSACTION_METADATA_NAME),MAX_RECORD)?;
    let metadata=bound.verify_inventory(&journal,&metadata)
        .map_err(|e|format!("los metadatos guardados no son los de la última actualización: {e:?}"))?;
    let point=Punto::parse(&native_read_verified(&format!("{base}/punto.rec"),MAX_RECORD)?)
        .map_err(|e|format!("el registro de la copia no es válido: {e:?}"))?;
    point.validar_inventario_nativo(&journal,&guid_esp())
        .map_err(|e|format!("la copia no corresponde a la última actualización: {e:?}"))?;
    verificar_punto(&point,&mut AlmacenSoso{libre:u64::MAX})
        .map_err(|e|format!("la copia guardada no está completa: {e:?}"))?;
    if leer_copia_kernel(point.kernel.size).is_none_or(|k|hex_sha256(&k)!=point.kernel.hash) {
        return Err("la copia del kernel no es la de la versión anterior".into());
    }
    // Una actualización que no cambió la identidad tampoco guardó copia de ella.
    let copia=format!("{base}/respaldo/etc/soso-release");
    let release=if journal.entradas.iter().any(|e|e.path=="etc/soso-release") {leer_release_de(&copia)}
        else {read_release()}.ok_or("no pude leer la versión anterior de su copia")?;
    if release.version!=journal.version_anterior {
        return Err("la copia guardada es de otra versión".into());
    }
    Ok(VueltaNativa{journal,metadata,release})
}

/// Volver en v12 es una actualización más cuyo destino es la versión anterior:
/// se prueba, se confirma o se deshace como cualquiera, y guarda a su vez la
/// versión que deja.
fn cmd_revertir_nativo(args:&[String])->u8 {
    let si=args.iter().any(|a|a=="--yes" || a=="--si");
    #[cfg(feature="v12-test-ota-guest-write")]
    let cut=parse_opts(args).test_cut;
    #[cfg(not(feature="v12-test-ota-guest-write"))]
    let cut=None;
    let vuelta=match vuelta_nativa() {
        Ok(v)=>v,
        Err(e)=>{println!("soso-update: no se puede volver atrás: {e}");return 1;}
    };
    println!("vuelta atrás: {} → {} ({})",vuelta.journal.version_nueva,vuelta.release.version,
        fecha_humana(&vuelta.release.fecha));
    println!("  {} ficheros a restaurar; copia verificada",vuelta.journal.entradas.len());
    if !si {
        print!("¿Volver a {} en el próximo arranque? [s/N] ",vuelta.release.version);
        let resp:String=match libsoso::linea::Lector::new().siguiente() {
            Ok(Some(t))=>t.trim().into(),
            _=>String::new(),
        };
        if !matches!(resp.chars().next(),Some('s'|'S'|'y'|'Y')) {
            println!("cancelado; no se ha escrito nada");
            return 0;
        }
    }
    let lock=sys::txn_lock(soso_abi::TXN_LOCK_TOMAR,0);
    if lock<0 {
        println!("soso-update: no puedo bloquear la operación A2 (errno {})",-lock);
        return 1;
    }
    match native_revert_and_arm(&vuelta,cut) {
        Ok(())=>{
            libsoso::logln!("actualiza: vuelta atrás a {} registrada",vuelta.release.version);
            println!("soso-update: registrado; reinicia con «reboot» y volverás a {}.",vuelta.release.version);
            println!("  La máquina reinicia sola un par de veces más. Si esa versión no arranca, sigues en {}.",
                vuelta.journal.version_nueva);
            0
        }
        Err(e)=>{
            println!("soso-update: no se puede volver atrás: {e}");
            soltar_exclusion();
            1
        }
    }
}

fn native_revert_and_arm(vuelta:&VueltaNativa,cut:Option<TestCut>)->Result<(),String> {
    use soso_update_core::txn::native_revert::{self,RevertError};
    // Entre la comprobación y el candado pudo armarse otra operación.
    let current=native_decision_closed()?;
    if current!=Some(vuelta.journal.id) {
        return Err("la última actualización cambió mientras tanto; repite la orden".into());
    }
    native_retire_unnamed(current)?;
    let before=native_inventory().map_err(String::from)?;
    let previous=native_revert::describe(&before,&vuelta.journal,&vuelta.metadata,
        native_revert::Identity{build:&vuelta.release.build,fecha:&vuelta.release.fecha})
        .map_err(|e|match e {
            RevertError::EmptyFile(path)=>format!("la versión anterior tenía {path} vacío y eso no se puede restaurar"),
            e=>format!("no pude describir la versión anterior: {e:?}"),
        })?;
    for path in &previous.overwritten {
        println!("  aviso: {path} cambió después de actualizar; vuelve a como estaba antes");
    }
    native_stage_and_arm(Fuente::Punto(vuelta.journal.id),&previous.manifest,&previous.manifest_text,
        &previous.metadata,&previous.metadata_raw,before,cut)
}

/// Qué hacer con el kernel para volver a `punto`, comprobando su copia.
fn plan_kernel_vuelta(punto: &Punto) -> Result<VueltaKernel, &'static str> {
    use soso_update_core::kernel_apply::{plan_vuelta, SinCopiaKernel};
    let copias: Vec<Vec<u8>> = (0..2)
        .filter_map(|n| read_file_bytes(&format!("{}/diario.{n}", dir_punto(punto.id)), soso_update_core::txn::history::MAX_RECORD))
        .collect();
    let refs: Vec<&[u8]> = copias.iter().map(|c| c.as_slice()).collect();
    let diario = Journal::pick(&refs).ok();
    let hash = |c: &Option<Contenido>| c.as_ref().map(|c| c.hash.clone());
    let nuevo = diario.as_ref().and_then(|j| hash(&j.kernel_nuevo));
    let anterior = diario.as_ref().and_then(|j| hash(&j.kernel_anterior))
        .or_else(|| (punto.kernel.hash.len() == 64).then(|| punto.kernel.hash.clone()));
    let mut raw = alloc::vec![0u8; soso_update_core::UPD_KERNEL_META_SIZE];
    let n = sys::upd_read(UPD_WHICH_META, 0, &mut raw);
    let meta = (n > 0)
        .then(|| core::str::from_utf8(&raw[..n as usize]).ok())
        .flatten()
        .and_then(|t| KernelMeta::parse(t).ok())
        .unwrap_or_default();
    plan_vuelta(
        nuevo.as_deref(),
        anterior.as_deref(),
        &meta,
        soso_update_core::UPD_KERNEL_SLOT_SIZE as u64,
        leer_copia_kernel,
    )
    .map_err(|e| match e {
        SinCopiaKernel::Ilegible => "no hay copia legible del kernel anterior en la partición de arranque",
        SinCopiaKernel::OtroKernel => "la copia del kernel no es la de esa versión",
    })
}

/// Los primeros `n` bytes de la copia del kernel anterior.
fn leer_copia_kernel(n: u64) -> Option<Vec<u8>> {
    let total = usize::try_from(n).ok()?;
    let mut out = alloc::vec![0u8; total.div_ceil(SECTOR) * SECTOR];
    for (i, trozo) in out.chunks_mut(CHUNK).enumerate() {
        if sys::upd_read(UPD_WHICH_KERNEL, (i * CHUNK) as u64, trozo) != trozo.len() as i64 {
            return None;
        }
    }
    out.truncate(total);
    Some(out)
}

/// Por qué no se encontró ningún punto. Sin esto, «no hay vuelta atrás» no
/// distingue entre no haber actualizado nunca y no poder leer el directorio.

fn diagnostico_puntos() {
    let fd = sys::open("/var/lib/soso-update", O_RDONLY);
    if fd < 0 {
        println!("  (no puedo abrir /var/lib/soso-update: errno {})", -fd);
        return;
    }
    let mut ents = [soso_abi::Dirent::default(); 32];
    let mut total = 0usize;
    loop {
        let n = sys::getdents(fd as u64, &mut ents);
        if n <= 0 {
            break;
        }
        for e in &ents[..(n as usize / soso_abi::DIRENT_SIZE).min(ents.len())] {
            let nombre = core::str::from_utf8(e.name_bytes()).unwrap_or("?");
            if nombre == "." || nombre == ".." {
                continue;
            }
            total += 1;
            let ruta = alloc::format!("/var/lib/soso-update/{nombre}/punto.rec");
            let mut st = soso_abi::Stat::default();
            if sys::stat(&ruta, &mut st) < 0 {
                println!("  {nombre}: sin punto.rec");
                continue;
            }
            match read_file_bytes(&ruta, soso_update_core::txn::history::MAX_RECORD) {
                None => println!("  {nombre}: punto.rec de {} B ilegible", st.size),
                Some(d) => match Punto::parse(&d) {
                    Ok(p) => println!("  {nombre}: punto de {} (leído {} B)", p.version, d.len()),
                    Err(e) => println!(
                        "  {nombre}: punto.rec no se puede interpretar ({e:?}); {} B en disco, {} leídos",
                        st.size,
                        d.len()
                    ),
                },
            }
        }
    }
    let _ = sys::close(fd as u64);
    if total == 0 {
        println!("  (el directorio está vacío)");
    }
}

/// De los puntos guardados, el que toca: el que referencia el registro de
/// arranque si lo dice, y si no, el único que haya.

fn elegir_punto(mut puntos: Vec<Punto>) -> Option<Punto> {
    if puntos.is_empty() {
        return None;
    }
    if let Some(p) = leer_bootrec_actual().and_then(|r| r.punto) {
        if let Some(i) = puntos.iter().position(|x| x.id == p) {
            return Some(puntos.remove(i));
        }
    }
    if puntos.len() == 1 {
        return puntos.pop();
    }
    println!("soso-update: hay {} puntos guardados y el registro no dice cuál", puntos.len());
    None
}

/// Sólo la build de prueba puede pedir un corte.
#[cfg_attr(not(feature="v12-test-ota-guest-write"),allow(dead_code))]
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum TestCut { BeforeRename, AfterRename }

struct Opts {
    local: Option<String>,
    forzar: bool,
    /// `--detalle`/`-v`: origen, perfil, builds y la lista de ficheros. Sin
    /// esto, `comprobar` y `aplicar` cuentan lo que pasa en pocas líneas.
    detalle: bool,
    sin_kernel: bool,
    channel: Option<String>,
    /// Origen resuelto **una sola vez** por comando: con `latest`, volver a
    /// resolverlo en cada petición puede traer artefactos de dos releases
    /// distintas si alguien publica a mitad de la descarga.
    origen: Origen,
    motivo: &'static str,
    #[cfg(feature="v12-test-ota-guest-write")]
    test_cut: Option<TestCut>,
}

fn parse_opts(args: &[String]) -> Opts {
    let mut opts = Opts {
        local: None,
        forzar: false,
        detalle: false,
        sin_kernel: false,
        channel: None,
        origen: Origen::Remoto(String::new()),
        motivo: "",
        #[cfg(feature="v12-test-ota-guest-write")]
        test_cut: None,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--local" => {
                i += 1;
                opts.local = args.get(i).cloned();
            }
            "--forzar" => opts.forzar = true,
            "--detalle" | "-v" => opts.detalle = true,
            "--sin-kernel" => opts.sin_kernel = true,
            #[cfg(feature="v12-test-ota-guest-write")]
            "--test-cut-before-rename" => opts.test_cut=Some(TestCut::BeforeRename),
            #[cfg(feature="v12-test-ota-guest-write")]
            "--test-cut-after-rename" => opts.test_cut=Some(TestCut::AfterRename),
            "--channel" => {
                i += 1;
                opts.channel = args.get(i).cloned();
            }
            _ => {}
        }
        i += 1;
    }
    let conf = Conf::parse(&read_file("/etc/actualiza.conf", 512).unwrap_or_default());
    opts.origen = canal::resolver(opts.local.as_deref(), opts.channel.as_deref(), &conf);
    opts.motivo = canal::motivo(opts.local.as_deref(), opts.channel.as_deref(), &conf);
    opts
}

struct ReleaseInfo {
    kernel: String,
    version: String,
    build: String,
    fecha: String,
}

impl ReleaseInfo {
    fn version_parsed(&self) -> SemVer {
        semver::parse(&self.version).unwrap_or(SemVer {
            major: 0,
            minor: 0,
            patch: 0,
        })
    }
}

fn read_release() -> Option<ReleaseInfo> {
    leer_release_de("/etc/soso-release")
}

fn leer_release_de(ruta: &str) -> Option<ReleaseInfo> {
    let text = read_file(ruta, 512)?;
    let mut version = String::new();
    let mut build = String::new();
    let mut fecha = String::new();
    let mut kernel = String::new();
    let mut kernel_seen=false;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("version=") {
            version = v.into();
        } else if let Some(v) = line.strip_prefix("build=") {
            build = v.into();
        } else if let Some(v) = line.strip_prefix("fecha=") {
            fecha = v.into();
        } else if let Some(v) = line.strip_prefix("kernel=") {
            // Absence is the A1 legacy format. An empty or duplicate field is
            // malformed, not a legacy identity that may be silently upgraded.
            if kernel_seen || v.is_empty() {return None;}
            kernel_seen=true;
            kernel = v.into();
        }
    }
    if version.is_empty() {
        return None;
    }
    Some(ReleaseInfo {
        version,
        build,
        fecha,
        kernel,
    })
}

fn load_manifest(opts: &Opts) -> Result<Manifest, &'static str> {
    load_manifest_con_bytes(opts).map(|(m, _)| m)
}

fn load_manifest_con_bytes(opts: &Opts) -> Result<(Manifest, String), &'static str> {
    let destino = opts.origen.artefacto("manifest.txt");
    let bytes = if opts.origen.es_local() {
        // El manifiesto ya supera 256 KiB con las fuentes y el toolchain.
        // Leer sólo un prefijo puede rechazar una release válida o, peor,
        // aceptar un inventario incompleto si el corte cae entre líneas.
        let mut st = soso_abi::Stat::default();
        let r = sys::stat(&destino, &mut st);
        if r < 0 {
            println!("  manifiesto: {destino}: stat falló (errno {})", -r);
            return Err("no se pudo leer el manifiesto local");
        }
        read_file_span(&destino, 0, st.size).ok_or_else(|| {
            println!("  manifiesto: {destino}: no se pudieron leer los {} B completos", st.size);
            "lectura del manifiesto local incompleta"
        })?
    } else {
        net::https_get_bytes(&destino, None)?
    };
    let data = String::from_utf8(bytes).map_err(|e| {
        println!("  manifiesto: {destino}: UTF-8 inválido en el byte {}", e.utf8_error().valid_up_to());
        "manifest UTF-8"
    })?;
    let m = Manifest::parse(&data).map_err(|e| {
        println!("  manifiesto: {destino} ({} B): {e}", data.len());
        // Una cabecera HTML o un prefijo HTTP no es lo mismo que una
        // release mal formada. Acotar y escapar evita volcar el documento
        // entero o secuencias de control del servidor a la consola.
        let linea = match &e {
            manifest::ParseError::BadMagic => data.lines().find(|l| !l.trim().is_empty()),
            manifest::ParseError::BadLine { line, .. } => data.lines().nth(line - 1),
            _ => None,
        };
        if let Some(linea) = linea {
            let muestra: String = linea.chars().take(160).collect();
            println!("  contenido recibido: {muestra:?}");
        }
        "manifest inválido"
    })?;
    m.validate().map_err(|e| {
        println!("  manifiesto: versión {} ({} B): {e}", m.version_raw, data.len());
        "manifest no válido"
    })?;
    comprobar_compat(&m)?;
    Ok((m, data))
}

/// Rechaza un paquete que no sirve para esta máquina **antes** de bajarlo.
///
/// Sin esto, una release con otra ABI, otro formato de FS o sin el driver del
/// disco de arranque se instala igual y sólo se descubre al reiniciar, que es
/// el peor momento posible.

fn comprobar_compat(m: &Manifest) -> Result<(), &'static str> {
    let equipo = Equipo {
        arch: "x86_64".into(),
        abi: soso_abi::ABI_VERSION,
        fs: soso_update_core::compat::FS_FORMATO.into(),
        shim: soso_update_core::compat::SHIM_VERSION,
        recuperador: soso_update_core::compat::RECUPERADOR_VERSION,
        drivers: drivers_necesarios(),
    };
    match soso_update_core::compat::exigir(m.compat.as_ref(), &equipo) {
        Ok(()) => Ok(()),
        Err(CompatError::NoDeclarada) => Err(
            "el manifiesto no declara compatibilidad (release anterior a este cliente)",
        ),
        Err(CompatError::Abi { .. }) => Err("la release es para otra ABI de syscalls"),
        Err(CompatError::Fs { .. }) => Err("la release es para otro formato de sistema de ficheros"),
        Err(CompatError::Arch { .. }) => Err("la release es para otra arquitectura"),
        Err(CompatError::ShimAntiguo { .. }) | Err(CompatError::RecuperadorAntiguo { .. }) => Err(
            "la release exige un shim/recuperador más nuevo: hace falta una release puente",
        ),
        Err(CompatError::DriverAusente(_)) => Err(
            "la release no trae el driver del disco desde el que arrancas",
        ),
        Err(_) => Err("manifiesto de compatibilidad inválido"),
    }
}

/// Drivers que esta máquina **necesita** que la release traiga. Hoy se deduce
/// del medio de arranque, que es el mínimo imprescindible: sin él la máquina
/// no vuelve a arrancar.

fn describe_origen(o: &Origen) -> String {
    match o {
        Origen::Local(d) => alloc::format!("{d} (local)"),
        Origen::Remoto(u) => u.clone(),
    }
}

fn drivers_necesarios() -> Vec<String> {
    let mut v = Vec::new();
    let mut discos = [soso_abi::DiskInfo::default(); 8];
    let n = sys::disk_list(&mut discos);
    if n > 0 {
        if let Some(d) = discos[..n as usize]
            .iter()
            .find(|d| d.flags & soso_abi::DISK_FLAG_BOOT != 0)
        {
            match d.kind {
                soso_abi::DISK_KIND_NVME => v.push("nvme".into()),
                soso_abi::DISK_KIND_USB => v.push("usb".into()),
                soso_abi::DISK_KIND_VIRTIO => v.push("virtio-blk".into()),
                _ => {}
            }
        }
    }
    v
}

/// Trae `[start, start+len)` del pack, de la copia local o por HTTP `Range`.

/// Pasa a `usar`, por tramos, un trozo de un fichero local. Que falten bytes es
/// un error: un prefijo no vale.
fn leer_span(
    path: &str,
    start: u64,
    len: u64,
    usar: &mut dyn FnMut(&[u8]) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let fd = sys::open(path, O_RDONLY);
    if fd < 0 {
        return Err("no pude abrir el fichero local");
    }
    let mut fallo = "no pude leer el fichero local";
    let leido = if sys::seek(fd as u64, start as i64, soso_abi::SEEK_SET) < 0 {
        Err(-1)
    } else {
        recorrer(fd as u64, len, |t| usar(t).map_err(|e| { fallo = e; -1 }))
    };
    let _ = sys::close(fd as u64);
    match leido {
        Ok(c) if c.size == len => Ok(()),
        _ => Err(fallo),
    }
}

/// Lee entero un trozo de un fichero local pequeño (el manifiesto).
fn read_file_span(path: &str, start: u64, len: u64) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve(usize::try_from(len).ok()?).ok()?;
    leer_span(path, start, len, &mut |t| {
        out.extend_from_slice(t);
        Ok(())
    })
    .ok()?;
    Some(out)
}

fn apply_kernel(opts: &Opts, man: &Manifest) -> Result<(), &'static str> {
    // El kernel es el otro bloque grande. Si el que ya está instalado tiene el
    // hash que pide el manifest, no hay nada que descargar ni que reflashear.
    if !man.kernel_hash.is_empty()
        && read_release().map(|r| r.kernel) == Some(man.kernel_hash.clone())
    {
        println!("kernel: sin cambios");
        return Ok(());
    }
    println!("kernel: {}", humano(man.kernel_size));
    let destino = opts.origen.artefacto("kernel-x86_64");
    let data = if opts.origen.es_local() {
        read_file_bytes(&destino, man.kernel_size as usize + 1).ok_or("kernel local")?
    } else {
        net::https_download_all(&destino, None, man.kernel_size)?
    };
    if data.len() as u64 != man.kernel_size || hex_sha256(&data) != man.kernel_hash {
        return Err("kernel corrupto");
    }
    let mut off = 0u64;
    while off < man.kernel_size {
        let end = (off + CHUNK as u64).min(man.kernel_size);
        let chunk = &data[off as usize..end as usize];
        let pad = pad_sector(chunk);
        let r = sys::upd_write(UPD_WHICH_KERNEL, off, &pad);
        if r < 0 {
            if r == -libsoso::abi::ENOTSUP {
                return Err(
                    "el hueco del kernel en la partición de arranque no está usable; reinicia para reponerlo",
                );
            }
            return Err("upd_write falló");
        }
        off = end;
    }
    let meta = KernelMeta::staged(&man.version_raw, man.kernel_size, &man.kernel_hash);
    let r = sys::upd_write(UPD_WHICH_META, 0, &meta.format());
    if r < 0 && r != -libsoso::abi::ENOTSUP {
        return Err("meta kernel falló");
    }
    let hash = hex_sha256(&data);
    let payload = Mailbox::format_kernel(man.kernel_size, &hash, &man.version_raw);
    let r = sys::upd_write(UPD_WHICH_MAILBOX, 0, &payload);
    if r < 0 {
        return Err("no pude escribir buzón KERNEL");
    }
    Ok(())
}

fn pad_sector(chunk: &[u8]) -> Vec<u8> {
    let mut v = chunk.to_vec();
    let rem = v.len() % SECTOR;
    if rem != 0 {
        v.resize(v.len() + (SECTOR - rem), 0);
    }
    v
}

fn oferta_de(man: &Manifest, release: Option<&ReleaseInfo>, hay_trabajo: bool) -> Oferta {
    let local = match release {
        Some(r) => oferta::Lado {
            version: r.version_parsed(),
            build: &r.build,
            fecha: &r.fecha,
        },
        None => oferta::Lado {
            version: SemVer {
                major: 0,
                minor: 0,
                patch: 0,
            },
            build: "",
            fecha: "",
        },
    };
    let remota = oferta::Lado {
        version: man.version,
        build: &man.build,
        fecha: &man.fecha,
    };
    oferta::decidir(&remota, &local, hay_trabajo)
}

/// Hay algo que `comprobar` marcaría como descarga (rootfs o kernel), aunque el
/// semver local ya coincida con el remoto (p. ej. kernel reflasheado in situ).

fn manifiesto_tiene_trabajo(man: &Manifest) -> bool {
    man.files.iter().any(|f| file_needs_update(f)) || kernel_necesita_actualizar(man)
}

fn kernel_necesita_actualizar(man: &Manifest) -> bool {
    if man.kernel_size == 0 || man.kernel_hash.is_empty() {
        return false;
    }
    read_release().map(|r| r.kernel) != Some(man.kernel_hash.clone())
}

fn file_needs_update(entry: &manifest::FileEntry) -> bool {
    let mut _bytes = 0u64;
    file_needs_update_contando(entry, &mut _bytes)
}

fn file_needs_update_contando(entry: &manifest::FileEntry, bytes_leidos: &mut u64) -> bool {
    let path = format!("/{}", entry.path);
    // El tamaño descarta la mayoría de los casos sin tocar el contenido: leer
    // los 63 MB de un firmware GSP sólo para descubrir que ha cambiado sería
    // tirar el disco a la basura.
    match file_size(&path) {
        None => true,
        Some(size) if size != entry.size => true,
        Some(size) => {
            *bytes_leidos += size;
            hash_file(&path)
                .map(|h| h != entry.hash_hex)
                .unwrap_or(true)
        }
    }
}

fn listar_pendientes(files: &[manifest::FileEntry]) -> Vec<FileEntry> {
    let n = files.len();
    if n > 0 {
        println!("Comparando tu sistema con la versión publicada ({n} ficheros)…");
    }
    let mut pendientes = Vec::new();
    let mut bytes_leidos = 0u64;
    let mut ultimo_prog = sys::uptime_ms();
    for (i, entry) in files.iter().enumerate() {
        if file_needs_update_contando(entry, &mut bytes_leidos) {
            pendientes.push(entry.clone());
        }
        let now = sys::uptime_ms();
        if n > 0 && now.saturating_sub(ultimo_prog) >= 3000 {
            println!(
                "  … {} de {} ficheros revisados ({} leídos)",
                i + 1,
                n,
                humano(bytes_leidos)
            );
            ultimo_prog = now;
        }
    }
    pendientes
}
