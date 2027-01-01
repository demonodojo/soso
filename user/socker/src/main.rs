//! socker: contenedores de soso, al estilo de Docker.
//!
//! Un contenedor es un árbol en `/var/contenedores/<nombre>/rootfs` que pasa a
//! ser la `/` de los procesos que se lanzan en él (`spawn_io_raiz_topes`; el
//! kernel antepone la raíz a toda ruta y no deja salir con `..`). Fases C0+C1
//! de `docs/PLAN-CONTENEDORES.md`: raíz propia, tope de memoria y cuota de CPU
//! (`--mem`, `--cpu`), vista de PIDs dentro, y `parar` por grupo. C2 añade
//! capas: `--imagen <capa>` sobre `/var/imagenes/<nombre>` de solo lectura.

#![no_std]
#![no_main]

extern crate alloc;

mod compose;
mod registry;
mod blob_cache;
mod tar_extract;
mod oci_install;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use libsoso::{abi, errno_str, println, sys};
use socker_core::image_ref::{VERSIONES, dir_version, numero_version, version_de_capa};
use socker_core::{self as core_, Base, CODIGO_ERROR, InstruccionBuild, Manifiesto, Red};

libsoso::entry!(main);

fn main(args: &[String]) -> u8 {
    let mut it = args.iter().map(|s| s.as_str());
    let Some(cmd) = it.next() else {
        uso();
        return 2;
    };
    let resto: Vec<&str> = it.collect();
    let r = match cmd {
        "run" => con_opciones_docker(&resto, ejecutar),
        "exec" => exec_cmd(&resto),
        "create" => con_opciones_docker(&resto, crear_docker),
        "crear" => con_opciones_docker(&resto, crear_cmd),
        "start" => start_cmd(&resto),
        "ls" | "listar" => listar(),
        "ps" => ps_docker(&resto),
        "top" if resto.len() == 1 => ps_cmd(&resto),
        "top" => Err("uso: socker top CONTENEDOR".into()),
        "processes" => ps_cmd(&resto),
        "container" => match resto.split_first() {
            Some((&"ls", args)) => listar_docker(args),
            Some((&"top", args)) if args.len() == 1 => ps_cmd(args),
            _ => Err("uso: socker container ls [-a] [-q] | top CONTENEDOR".into()),
        },
        "parar" | "stop" => parar(&resto),
        "logs" => logs(&resto),
        "borrar" | "rm" => {
            let args: Vec<&str> = resto.iter().map(|&a| if a == "--force" { "--forzar" } else { a }).collect();
            borrar(&args)
        },
        "imagen" | "image" => imagen_cmd(&resto),
        "manifest" => registry::command(&resto),
        "build" => build_cmd(&resto),
        "compose" => compose::orden(&resto).map_err(|e| format!("compose: {e}")),
        "volumen" | "volume" => volumen_cmd(&resto),
        "--ayuda" | "-h" | "ayuda" | "help" => {
            uso();
            Ok(0)
        }
        otro => Err(format!("orden desconocida: «{otro}» (prueba «socker --ayuda»)")),
    };
    match r {
        Ok(c) => c,
        Err(e) => {
            println!("socker: {e}");
            CODIGO_ERROR
        }
    }
}

fn con_opciones_docker(args: &[&str], orden: fn(&[&str]) -> Result<u8, String>) -> Result<u8, String> {
    let normalizadas = core_::normalizar_opciones_docker(args)?;
    let refs: Vec<&str> = normalizadas.iter().map(String::as_str).collect();
    orden(&refs)
}

fn uso() {
    println!(
        "uso: socker <orden> ...
  run [-d] [--name NOMBRE] [--memory MEM] [-p HOST:CONT[/tcp|/udp]] [-v VOLUMEN:/ruta] [-e K=V] [-w DIR] IMAGEN [programa args...]
        crea siempre un contenedor nuevo; nombre automático si no se da --name.
        IMAGEN es una referencia OCI local, soso-minimal o scratch.
        --cpu PCT y --disco MiB son extensiones nativas de Soso.
        --storage-opt CLAVE=VALOR (size, soso.data-blocks, soso.metadata-items,
        soso.cow-blocks, soso.metadata-leaves); --v12-mount es experimental.
        Red propia por defecto; no se reutilizan contenedores existentes.
  create [--name NOMBRE] [opciones de run] IMAGEN [programa args...]
  start [-a|--attach] NOMBRE  arranca el comando guardado, sin crear otro contenedor
  crear [--base minima|vacia] [--imagen CAPA]... [--mem MiB] [--cpu PCT] [--disco MiB] [--ip A.B.C.D] [--red propia] [--publicar HOST:CONT]... [--publicar-udp HOST:CONT]... <nombre>
  manifest inspect IMAGE  consulta el manifiesto remoto (HTTPS anónimo)
  image install-cached REFERENCIA MANIFEST  instala capas verificadas de caché
  image install REFERENCIA DIRECTORIO_OCI  instala un árbol OCI convertido\n  imagen instalar <fuente>  copia el árbol <fuente> a /var/imagenes/<nombre>
  build -t <imagen> [-f Sockerfile] [contexto]  construye una imagen Sockerfile
  exec <nombre> [--] programa [args...]  ejecuta dentro del contenedor activo
  compose [-f fichero] [-p proyecto] config|build|up|ps|logs|stop|restart|down
        gestiona los servicios de socker-compose.yml (compose --ayuda)
  volumen crear|ls|borrar <nombre>  almacenamiento persistente gestionado por socker
  --volumen <nombre>:/ruta          conecta un volumen a un contenedor
  ls                    contenedores y si tienen algo en marcha
  ps [-a|--all] [-q|--quiet]  lista contenedores (activos por defecto)
  top <nombre>         procesos del contenedor (pids reales)
  processes [<nombre>] procesos del sistema, o del contenedor
  ps <nombre>          alias antiguo de top
  parar|stop [--forzar] <nombre>
        SIGTERM (o SIGKILL con --forzar) a **todo el grupo** del contenedor
  logs [-f] <nombre>    salida de un contenedor lanzado con -d;
        -f/--seguir la sigue en vivo hasta que el contenedor pare
  borrar|rm [--forzar|--force|-f] <nombre>
Los contenedores viven en {}/<nombre>/ (rootfs/, contenedor.txt, estado/).
Limitaciones: la NIC y el cable son los del host (con --ip, el contenedor
tiene su dirección en la misma subred); pantalla y /models compartidos. Dentro, el primer proceso
es el PID 1 y `ps` sólo ve los suyos. Código {CODIGO_ERROR} = error del propio socker.",
        core_::DIR_CONTENEDORES
    );
}

// ---------------------------------------------------------------- ficheros

fn existe(ruta: &str) -> bool {
    let mut st = abi::Stat::default();
    sys::stat(ruta, &mut st) >= 0
}

fn es_dir(ruta: &str) -> bool {
    let mut st = abi::Stat::default();
    sys::stat(ruta, &mut st) >= 0 && st.file_type == abi::FT_DIR
}

fn leer(ruta: &str) -> Option<Vec<u8>> {
    leer_limitado(ruta, usize::MAX)
}

fn leer_limitado(ruta: &str, max: usize) -> Option<Vec<u8>> {
    let fd = sys::open(ruta, abi::O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = sys::read(fd as u64, &mut buf);
        if n == -abi::EINTR {
            continue;
        }
        if n < 0 {
            let _ = sys::close(fd as u64);
            return None;
        }
        if n == 0 {
            break;
        }
        let n = n as usize;
        if n > max.saturating_sub(out.len()) || out.try_reserve(n).is_err() {
            let _ = sys::close(fd as u64);
            return None;
        }
        out.extend_from_slice(&buf[..n]);
    }
    let _ = sys::close(fd as u64);
    Some(out)
}

fn escribir(ruta: &str, datos: &[u8]) -> Result<(), String> {
    let fd = sys::open(ruta, abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
    if fd < 0 {
        return Err(format!("{ruta}: {}", errno_str(fd)));
    }
    let r = sys::write_all(fd as u64, datos);
    let c = sys::close(fd as u64);
    if r.is_err() || c < 0 {
        return Err(format!("{ruta}: no se pudo escribir"));
    }
    Ok(())
}

fn mkdir_p(ruta: &str) -> Result<(), String> {
    if ruta.is_empty() || es_dir(ruta) {
        return Ok(());
    }
    if let Some(i) = ruta.rfind('/') {
        if i > 0 {
            mkdir_p(&ruta[..i])?;
        }
    }
    let r = sys::mkdir(ruta);
    if r < 0 && !es_dir(ruta) {
        return Err(format!("mkdir {ruta}: {}", errno_str(r)));
    }
    Ok(())
}

fn copiar(origen: &str, destino: &str) -> Result<(), String> {
    let src = sys::open(origen, abi::O_RDONLY);
    if src < 0 {
        return Err(format!("{origen}: {}", errno_str(src)));
    }
    let dst = sys::open(destino, abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
    if dst < 0 {
        let _ = sys::close(src as u64);
        return Err(format!("{destino}: {}", errno_str(dst)));
    }
    let mut buf = alloc::vec![0u8; 64 * 1024];
    let mut ok = true;
    loop {
        let n = sys::read(src as u64, &mut buf);
        if n < 0 {
            ok = false;
            break;
        }
        if n == 0 {
            break;
        }
        if sys::write_all(dst as u64, &buf[..n as usize]).is_err() {
            ok = false;
            break;
        }
    }
    let _ = sys::close(src as u64);
    if sys::close(dst as u64) < 0 || !ok {
        return Err(format!("no se pudo copiar {origen} → {destino}"));
    }
    // SosoFS v12 crea todo fichero sin permiso de ejecución: sin esto, los
    // programas copiados no arrancan dentro del contenedor.
    let mut st = abi::StatV12::default();
    if sys::stat_v12(origen, &mut st) >= 0 && st.file_type == abi::FT_FILE {
        fijar_modo(destino, st.mode as u32)?;
    }
    Ok(())
}

/// Lo mismo para un directorio: el dueño conserva siempre el acceso completo,
/// porque `socker` aún tiene que llenarlo, y se admite el bit de `/tmp`.
fn fijar_modo_dir(ruta: &str, modo: u32) -> Result<(), String> {
    match sys::chmod(ruta, (modo & 0o1777) as u16 | 0o700) {
        r if r >= 0 || r == -abi::ENOSYS => Ok(()),
        r => Err(format!("permisos de {ruta}: {}", errno_str(r))),
    }
}

/// Aplica los permisos de `modo` a un fichero recién creado en SosoFS v12. El
/// dueño conserva siempre lectura y escritura (aquí root no se salta los
/// permisos) y no se admiten setuid ni setgid. En v11 no hay modos.
fn fijar_modo(ruta: &str, modo: u32) -> Result<(), String> {
    let modo = (modo & 0o777) as u16 | 0o600;
    if modo == 0o600 {
        return Ok(());
    }
    match sys::chmod(ruta, modo) {
        r if r >= 0 || r == -abi::ENOSYS => Ok(()),
        r => Err(format!("permisos de {ruta}: {}", errno_str(r))),
    }
}

/// En SosoFS v12 el kernel prepara la raíz sobre una generación del sistema de
/// ficheros y devuelve `EAGAIN` si otro proceso escribe antes de publicarla.
fn con_reintento(mut lanzar: impl FnMut() -> i64) -> i64 {
    for _ in 0..50 {
        let r = lanzar();
        if r != -abi::EAGAIN {
            return r;
        }
        let _ = sys::sleep_ms(20);
    }
    lanzar()
}

fn listar_dir(ruta: &str) -> Vec<String> {
    let fd = sys::open(ruta, abi::O_RDONLY);
    if fd < 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut ents = [abi::Dirent::default(); 32];
    loop {
        let n = sys::getdents(fd as u64, &mut ents);
        if n <= 0 {
            break;
        }
        let cuantas = (n as usize / abi::DIRENT_SIZE).min(ents.len());
        for e in &ents[..cuantas] {
            let nombre = libsoso::str_hasta_nul(e.name_bytes());
            if !nombre.is_empty() && nombre != "." && nombre != ".." {
                out.push(nombre.to_string());
            }
        }
    }
    let _ = sys::close(fd as u64);
    out
}

/// Borra un árbol de dentro hacia fuera; los nombres se copian antes de
/// borrar (desligar con el directorio abierto mueve sus entradas).
fn borrar_arbol(ruta: &str) {
    // Never descend through a symlink: absolute targets in a container's
    // rootfs are otherwise resolved in the host namespace during removal.
    let mut st=abi::Stat::default();
    if sys::lstat(ruta,&mut st)>=0 && st.file_type==abi::FT_DIR {
        for h in listar_dir(ruta) {
            borrar_arbol(&format!("{ruta}/{h}"));
        }
    }
    let _ = sys::unlink(ruta);
}

// ---------------------------------------------------------------- estado

fn cargar(nombre: &str) -> Result<Manifiesto, String> {
    core_::nombre_valido(nombre)?;
    let texto = leer(&core_::manifiesto(nombre))
        .ok_or_else(|| format!("no existe el contenedor «{nombre}»"))?;
    let texto = core::str::from_utf8(&texto).map_err(|_| "manifiesto no es UTF-8".to_string())?;
    let m = Manifiesto::parse(texto)?;
    if m.nombre != nombre {
        return Err(format!("el manifiesto de «{nombre}» dice llamarse «{}»", m.nombre));
    }
    Ok(m)
}

fn boot_id() -> Result<u64, String> {
    let id = sys::raw4(abi::SYS_BOOT_ID, 0, 0, 0, 0);
    if id <= 0 { return Err("identidad de arranque no disponible; no se usarán PID persistentes".into()); }
    Ok(id as u64)
}

fn escribir_estado_atomico(ruta: &str, datos: &[u8]) -> Result<(), String> {
    let temporal = format!("{ruta}.{}.{}", boot_id()?, sys::getpid());
    // An exclusive create must not follow a preexisting symbolic link.
    let fd = sys::open(&temporal, abi::O_WRONLY | abi::O_CREAT | abi::O_EXCL);
    if fd < 0 { return Err(format!("estado: {}", errno_str(fd))); }
    let escritura = sys::write_all(fd as u64, datos);
    let sync = if escritura.is_ok() { sys::raw4(abi::SYS_FSYNC, fd as u64, 0, 0, 0) } else { -abi::EIO };
    let cierre = sys::close(fd as u64);
    if escritura.is_err() || sync < 0 || cierre < 0 || sys::rename(&temporal, ruta) < 0 {
        let _ = sys::unlink(&temporal);
        return Err("no se pudo publicar el estado de arranque".into());
    }
    Ok(())
}

fn leer_pid_arranque(ruta: &str) -> Option<u64> {
    let boot = boot_id().ok()?;
    let texto = leer_limitado(ruta, 128)?;
    core_::compose::restart::PidArranque::parse(core::str::from_utf8(&texto).ok()?)
        .ok()?.vigente(boot)
}

fn registrar_pid_arranque(ruta: &str, pid: u64) -> Result<(), String> {
    let registro = core_::compose::restart::PidArranque { boot: boot_id()?, pid };
    escribir_estado_atomico(ruta, registro.texto().as_bytes())
}

fn pid_registrado(nombre: &str) -> Option<u64> {
    leer_pid_arranque(&core_::fichero_pid(nombre))
}

/// PID del proceso principal si sigue vivo en este mismo arranque.
fn pid_vivo(nombre: &str) -> Option<u64> {
    let pid = pid_registrado(nombre)?;
    // EPERM: existe, pero esta sesión no tiene permiso para tocarlo.
    let r = sys::kill(pid as i64, abi::SIGPROBE);
    (r >= 0 || r == -abi::EPERM).then_some(pid)
}

fn crear_topes(
    nombre: &str,
    base: Base,
    mem_mib: u64,
    cpu_pct: u64,
    disco_mib: u64,
    ip: [u8; 4],
    capas: Vec<String>,
    volumenes: Vec<(String, String)>,
    volumenes_ro: &[String],
    v12_mounts: &[String],
    v12_storage: Option<core_::V12Storage>,
    binds: &[(String,String,bool)],
    red: Red,
    publicar: Vec<(u16, u16)>,
    publicar_udp: Vec<(u16, u16)>,
) -> Result<Manifiesto, String> {
    core_::nombre_valido(nombre)?;
    if red == Red::Propia && ip != [0; 4] {
        return Err("red propia e IP fija se excluyen: la subred la da el kernel".into());
    }
    if (!publicar.is_empty() || !publicar_udp.is_empty()) && red != Red::Propia {
        return Err("publicar necesita red propia".into());
    }
    for c in &capas {
        if !es_dir(c) {
            return Err(format!("la capa «{c}» no es un directorio existente"));
        }
    }
    for (nombre_vol, _) in &volumenes {
        core_::nombre_valido(nombre_vol)?;
        if !es_dir(&core_::datos_volumen(nombre_vol)) {
            return Err(format!("no existe el volumen «{nombre_vol}»; créalo con socker volumen crear"));
        }
    }
    let dir = core_::dir(nombre);
    // Reclamar el directorio con mkdir exclusivo, no stat + mkdir_p:
    // dos run concurrentes con el mismo nombre no deben compartir raíz.
    mkdir_p(core_::DIR_CONTENEDORES)?;
    let claim = sys::mkdir(&dir);
    if claim < 0 {
        return Err(format!("crear «{nombre}»: {}", errno_str(claim)));
    }
    let r = (|| {
        let raiz = core_::raiz(nombre);
        for sub in ["bin", "etc", "tmp", "var"] {
            mkdir_p(&format!("{raiz}/{sub}"))?;
        }
        for (_, destino) in &volumenes {
            mkdir_p(&format!("{}{}", raiz.trim_end_matches('/'), destino))?;
        }
        mkdir_p(&core_::estado(nombre))?;
        if base == Base::Minima {
            for b in core_::BASE_MINIMA {
                let origen = format!("/bin/{b}");
                if existe(&origen) {
                    copiar(&origen, &format!("{raiz}/bin/{b}"))?;
                }
            }
            escribir(&format!("{raiz}/etc/socker"), format!("{nombre}\n").as_bytes())?;
        }
        let mut m = Manifiesto::nuevo(nombre, base.clone());
        m.mem_mib = mem_mib;
        m.cpu_pct = cpu_pct;
        m.disco_mib = disco_mib;
        m.ip = ip;
        m.capas = capas;
        for (nombre, destino) in volumenes {
            let ro = volumenes_ro.contains(&nombre);
            m.agregar_montaje(&format!("{nombre}:{destino}"), ro)?;
        }
        m.set_v12_mounts(v12_mounts)?;
        m.set_binds(binds)?;
        m.set_v12_storage(v12_storage)?;
        m.red = red;
        m.publicar = publicar;
        m.publicar_udp = publicar_udp;
        aplicar_defaults_imagen(&mut m);
        escribir(&core_::manifiesto(nombre), m.a_texto().as_bytes())?;
        Ok::<_, String>(m)
    })();
    // Sin directorios a medias: o queda entero o no queda.
    if r.is_err() {
        borrar_arbol(&dir);
    }
    r
}

// ---------------------------------------------------------------- órdenes

struct Opciones<'a> {
    base: Option<Base>,
    imagen: Vec<String>,
    v12_mounts: Vec<String>,
    v12_storage: Option<core_::V12Storage>,
    binds: Vec<(String,String,bool)>,
    volumenes: Vec<(String, String)>,
    volumenes_ro: Vec<String>,
    mem_mib: Option<u64>,
    cpu_pct: Option<u64>,
    disco_mib: Option<u64>,
    ip: Option<[u8; 4]>,
    red: Option<Red>,
    publicar: Vec<(u16, u16)>,
    publicar_udp: Vec<(u16, u16)>,
    segundo_plano: bool,
    env: Vec<&'a str>,
    cwd: &'a str,
    forzar: bool,
    /// `logs -f`: seguir la salida en vivo hasta que el contenedor pare.
    seguir: bool,
    nombre: Option<&'a str>,
    nombre_docker: Option<&'a str>,
    programa: Vec<&'a str>,
}

fn opciones<'a>(args: &[&'a str]) -> Result<Opciones<'a>, String> {
    opciones_impl(args, false)
}

fn opciones_impl<'a>(args: &[&'a str], run_docker: bool) -> Result<Opciones<'a>, String> {
    let mut o = Opciones {
        base: None,
        imagen: Vec::new(),
        v12_mounts: Vec::new(),
        v12_storage: None,
        binds: Vec::new(),
        volumenes: Vec::new(),
        volumenes_ro: Vec::new(),
        mem_mib: None,
        cpu_pct: None,
        disco_mib: None,
        ip: None,
        red: None,
        publicar: Vec::new(),
        publicar_udp: Vec::new(),
        segundo_plano: false,
        env: Vec::new(),
        cwd: "",
        forzar: false,
        seguir: false,
        nombre: None,
        nombre_docker: None,
        programa: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if o.nombre.is_some() {
            // Tras el nombre, todo es el programa (`--` opcional).
            if !(a == "--" && o.programa.is_empty()) {
                o.programa.push(a);
            }
        } else {
            let mut valor = || {
                i += 1;
                args.get(i).copied().ok_or_else(|| format!("{a} necesita un valor"))
            };
            match a {
                "-d" | "--detach" => o.segundo_plano = true,
                "--forzar" => o.forzar = true,
                // `-f` es `--forzar` en parar/borrar y «seguir» en logs:
                // se distingue por la orden, que aquí aún no se ve, así que
                // se anota y `logs` lo interpreta; en el resto manda forzar.
                "-f" | "--seguir" | "--follow" => {
                    o.forzar = true;
                    o.seguir = true;
                }
                "--name" if run_docker => {
                    if o.nombre_docker.is_some() {
                        return Err("--name repetido".into());
                    }
                    let name = valor()?;
                    core_::nombre_valido(name)?;
                    o.nombre_docker = Some(name);
                }
                "--base" => {
                    let v = valor()?;
                    o.base = Some(Base::parse(v).ok_or_else(|| format!("base desconocida: «{v}»"))?);
                }
                "--imagen" => {
                    let v = valor()?;
                    o.imagen.push(normalizar_imagen(v)?);
                }
                "--mount" | "--volumen" => {
                    let value=valor()?;
                    let normalized=if a=="--mount" {core_::docker_volume_mount(value)?}
                        else {String::from(value)};
                    if normalized.starts_with('/') {
                        let (source,target,ro)=core_::docker_bind_short(&normalized)?;
                        core_::agregar_bind(&mut o.binds,&source,&target,ro)?;
                    }else{
                        let (spec,ro)=core_::modo_volumen(&normalized)?;
                        core_::agregar_volumen(&mut o.volumenes,spec)?;
                        if ro {o.volumenes_ro.push(o.volumenes.last().unwrap().0.clone());}
                    }
                }
                "--env" | "-e" => {
                    let v = valor()?;
                    if !v.contains('=') {
                        return Err(format!("--env espera CLAVE=VALOR, no «{v}»"));
                    }
                    o.env.push(v);
                }
                "--cwd" | "-w" => o.cwd = valor()?,
                "--mem" => {
                    let v = valor()?;
                    o.mem_mib = Some(
                        v.parse()
                            .map_err(|_| format!("--mem espera MiB enteros, no «{v}»"))?,
                    );
                }
                "--cpu" => {
                    let v = valor()?;
                    let pct: u64 = v
                        .parse()
                        .map_err(|_| format!("--cpu espera un porcentaje, no «{v}»"))?;
                    if pct > 100 {
                        return Err(format!("--cpu fuera de rango (0-100): «{v}»"));
                    }
                    o.cpu_pct = Some(pct);
                }
                "--storage-opt" => {
                    let spec=valor()?;
                    let (key,value)=spec.split_once('=').ok_or("--storage-opt requiere CLAVE=VALOR")?;
                    core_::aplicar_storage_opt(&mut o.disco_mib,&mut o.v12_storage,key,value)?;
                }
                "--v12-mount" => {
                    core_::agregar_v12_mount(&mut o.v12_mounts,valor()?)?;
                }
                "--disco" => {
                    if o.disco_mib.is_some(){return Err("cuota de disco repetida".into());}
                    let v = valor()?;
                    o.disco_mib = Some(
                        v.parse()
                            .map_err(|_| format!("--disco espera MiB enteros, no «{v}»"))?,
                    );
                }
                "--ip" => {
                    let v = valor()?;
                    o.ip = Some(
                        core_::parsear_ip(v)
                            .map_err(|e| format!("--ip: {e}"))?,
                    );
                }
                "--red" => {
                    let v = valor()?;
                    o.red = Some(
                        Red::parse(v)
                            .ok_or_else(|| format!("--red desconocida: «{v}» (propia|compartida)"))?,
                    );
                }
                "--publicar" | "-p" => {
                    let v = valor()?;
                    core_::agregar_publicacion(&mut o.publicar, v)
                        .map_err(|e| format!("--publicar: {e}"))?;
                }
                "--publicar-udp" => {
                    let v = valor()?;
                    core_::agregar_publicacion(&mut o.publicar_udp, v)
                        .map_err(|e| format!("--publicar-udp: {e}"))?;
                }
                _ if a.starts_with('-') => return Err(format!("opción desconocida: «{a}»")),
                _ => o.nombre = Some(a),
            }
        }
        i += 1;
    }
    Ok(o)
}

fn nombre_de<'a>(o: &Opciones<'a>) -> Result<&'a str, String> {
    o.nombre.ok_or_else(|| "falta el nombre del contenedor".to_string())
}

/// `--imagen` acepta una ruta absoluta o el nombre corto de una imagen en
/// `/var/imagenes/<nombre>`. Devuelve la ruta real ya validada.
fn normalizar_imagen(v: &str) -> Result<String, String> {
    if v.starts_with('/') {
        core_::capa_valida(v).map_err(|e| format!("--imagen: {e}"))
    } else {
        let dir = directorio_imagen(v)?;
        let version = version_actual(&dir)?;
        if version != 0 { return Ok(format!("{}/rootfs", dir_version(&dir, version))); }
        let anidada = format!("{dir}/rootfs");
        if dir.starts_with(&format!("{}/.oci/", core_::DIR_IMAGENES)) || es_dir(&anidada) {
            Ok(anidada)
        } else {
            Ok(dir)
        }
    }
}

fn directorio_imagen(referencia: &str) -> Result<String, String> {
    core_::image_ref::ImageRef::parse(referencia)?.local_tag_dir()
}

/// Published version of a rebuilt tag; 0 when it was never rebuilt.
fn version_actual(dir: &str) -> Result<u32, String> {
    let ruta = format!("{dir}/{VERSIONES}/actual");
    if !existe(&ruta) { return Ok(0); }
    leer_limitado(&ruta, 16).and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| numero_version(&t))
        .ok_or_else(|| format!("versión de imagen no válida en {ruta}"))
}

/// Same names, kinds, modes, link targets and contents.
fn arboles_iguales(a: &str, b: &str) -> bool {
    let (mut sa, mut sb) = (abi::Stat::default(), abi::Stat::default());
    if sys::lstat(a, &mut sa) < 0 || sys::lstat(b, &mut sb) < 0 || sa.file_type != sb.file_type { return false; }
    if sa.file_type == 3 {
        let (mut ta, mut tb) = (alloc::vec![0u8; 4096], alloc::vec![0u8; 4096]);
        let (na, nb) = (sys::readlink(a, &mut ta), sys::readlink(b, &mut tb));
        return na >= 0 && na == nb && ta[..na as usize] == tb[..na as usize];
    }
    let (mut ma, mut mb) = (abi::StatV12::default(), abi::StatV12::default());
    let (ra, rb) = (sys::stat_v12(a, &mut ma), sys::stat_v12(b, &mut mb));
    if (ra >= 0) != (rb >= 0) || (ra >= 0 && ma.mode != mb.mode) { return false; }
    if sa.file_type == abi::FT_DIR {
        let (mut ha, mut hb) = (listar_dir(a), listar_dir(b));
        ha.sort_unstable();
        hb.sort_unstable();
        return ha == hb && ha.iter().all(|h| arboles_iguales(&format!("{a}/{h}"), &format!("{b}/{h}")));
    }
    if sa.size != sb.size { return false; }
    let (fa, fb) = (sys::open(a, abi::O_RDONLY), sys::open(b, abi::O_RDONLY));
    let mut iguales = fa >= 0 && fb >= 0;
    let (mut ba, mut bb) = (alloc::vec![0u8; 64 * 1024], alloc::vec![0u8; 64 * 1024]);
    while iguales {
        let (na, nb) = (leer_lleno(fa as u64, &mut ba), leer_lleno(fb as u64, &mut bb));
        iguales = na.is_some() && na == nb && ba[..na.unwrap_or(0)] == bb[..na.unwrap_or(0)];
        if na == Some(0) { break; }
    }
    if fa >= 0 { let _ = sys::close(fa as u64); }
    if fb >= 0 { let _ = sys::close(fb as u64); }
    iguales
}

fn leer_lleno(fd: u64, buf: &mut [u8]) -> Option<usize> {
    let mut leidos = 0;
    while leidos < buf.len() {
        let n = sys::read(fd, &mut buf[leidos..]);
        if n == -abi::EINTR { continue; }
        if n < 0 { return None; }
        if n == 0 { break; }
        leidos += n as usize;
    }
    Some(leidos)
}

/// Publish a finished build. Called with the image store lock held.
fn publicar_imagen(temporal: &str, destino: &str) -> Result<bool, String> {
    if !existe(destino) {
        if sys::rename(temporal, destino) < 0 { return Err("no se pudo publicar".into()); }
        return Ok(true);
    }
    let actual = version_actual(destino)?;
    let vigente = dir_version(destino, actual);
    let meta = |dir: &str| leer(&format!("{dir}/socker-image.txt"));
    if meta(&vigente).is_some() && meta(&vigente) == meta(temporal)
        && arboles_iguales(&format!("{vigente}/rootfs"), &format!("{temporal}/rootfs")) {
        borrar_arbol(temporal);
        return Ok(false);
    }
    let versiones = format!("{destino}/{VERSIONES}");
    mkdir_p(&versiones)?;
    let numeros = || listar_dir(&versiones).iter().filter_map(|n| numero_version(n)).collect::<Vec<_>>();
    let nueva = numeros().into_iter().max().unwrap_or(0).max(actual)
        .checked_add(1).ok_or("demasiadas versiones de la imagen")?;
    let dir = dir_version(destino, nueva);
    if sys::rename(temporal, &dir) < 0 { return Err("no se pudo publicar la versión nueva".into()); }
    if let Err(e) = escribir_estado_atomico(&format!("{versiones}/actual"), nueva.to_string().as_bytes()) {
        borrar_arbol(&dir);
        return Err(e);
    }
    // Reclaim old contents only with a complete view of what containers use.
    // A container without a readable manifest may be in the middle of `create`.
    let mut capas = Vec::new();
    for c in listar_dir(core_::DIR_CONTENEDORES) {
        let Ok(m) = cargar(&c) else { return Ok(true); };
        capas.extend(m.capas);
    }
    let mut existentes = numeros();
    if es_dir(&format!("{destino}/rootfs")) { existentes.push(0); }
    for n in core_::image_ref::versiones_sobrantes(destino, &existentes, nueva, &capas) {
        // Version 0 shares its directory with the others and the marker.
        if n == 0 { borrar_arbol(&format!("{destino}/rootfs")); }
        else { borrar_arbol(&dir_version(destino, n)); }
    }
    Ok(true)
}

fn meta_imagen(capa: &str) -> Option<(Manifiesto, String)> {
    let padre = capa.rsplit_once('/')?.0;
    let bytes = leer(&format!("{padre}/socker-image.txt"))?;
    let texto = core::str::from_utf8(&bytes).ok()?;
    let m = Manifiesto::parse(texto).ok()?;
    let cwd = texto.lines().find_map(|l| l.strip_prefix("cwd="))
        .unwrap_or("/").to_string();
    Some((m, cwd))
}

fn aplicar_defaults_imagen(m: &mut Manifiesto) {
    for capa in m.capas.iter().rev() {
        if let Some((imagen, _)) = meta_imagen(capa) {
            m.comando = imagen.comando;
            m.args = imagen.args;
            m.env = imagen.env;
            break;
        }
    }
}

fn cwd_imagen(capas: &[String]) -> Option<String> {
    capas.iter().rev().find_map(|c| meta_imagen(c).map(|(_, cwd)| cwd))
}

fn validar_imagenes(capas: &[String]) -> Result<(), String> {
    for c in capas {
        if !es_dir(c) {
            return Err(format!("la capa «{c}» no es un directorio existente"));
        }
    }
    Ok(())
}

fn copiar_arbol(origen: &str, destino: &str) -> Result<(), String> {
    let nuevo = !es_dir(destino);
    mkdir_p(destino)?;
    // A directory that was already there keeps its own mode, as in Docker.
    let mut dir = abi::StatV12::default();
    if nuevo && sys::stat_v12(origen, &mut dir) >= 0 && dir.file_type == abi::FT_DIR {
        fijar_modo_dir(destino, dir.mode as u32)?;
    }
    for h in listar_dir(origen) {
        let o = format!("{origen}/{h}");
        let d = format!("{destino}/{h}");
        let mut st=abi::Stat::default();
        if sys::lstat(&o,&mut st)<0{return Err(format!("lstat: {o}"))}
        if st.file_type==3 {
            let mut buf=[0u8;4096];
            let n=sys::readlink(&o,&mut buf);
            if n<0{return Err(format!("readlink: {o}"))}
            let target=core::str::from_utf8(&buf[..n as usize]).map_err(|_|"invalid link target")?;
            if sys::symlink(target,&d)<0{return Err(format!("symlink: {d}"))}
        } else if st.file_type==abi::FT_DIR {
            copiar_arbol(&o, &d)?;
        } else {
            copiar(&o, &d)?;
        }
    }
    Ok(())
}

fn volumen_cmd(args: &[&str]) -> Result<u8, String> {
    match args {
        ["crear", nombre] | ["create", nombre] => {
            core_::nombre_valido(nombre)?;
            let dir = core_::volumen(nombre);
            if existe(&dir) { return Err(format!("ya existe el volumen «{nombre}»")); }
            mkdir_p(&core_::datos_volumen(nombre))?;
            if let Err(e) = escribir(&format!("{dir}/volumen.txt"), format!("SOCKER-VOLUME v1\nnombre={nombre}\n").as_bytes()) {
                borrar_arbol(&dir);
                return Err(e);
            }
            println!("socker: volumen «{nombre}» creado");
            Ok(0)
        }
        ["ls"] | ["listar"] | ["list"] => {
            for nombre in listar_dir(core_::DIR_VOLUMENES) { println!("{nombre}"); }
            Ok(0)
        }
        ["borrar", nombre] | ["rm", nombre] | ["remove", nombre] => {
            core_::nombre_valido(nombre)?;
            let dir = core_::volumen(nombre);
            if !es_dir(&dir) { return Err(format!("no existe el volumen «{nombre}»")); }
            for cont in listar_dir(core_::DIR_CONTENEDORES) {
                let ruta = core_::manifiesto(&cont);
                if existe(&ruta) {
                    let m = cargar(&cont)?;
                    if m.volumenes.iter().any(|(n, _)| n == nombre) {
                        return Err(format!("el volumen «{nombre}» está conectado al contenedor «{cont}»"));
                    }
                }
            }
            borrar_arbol(&dir);
            println!("socker: volumen «{nombre}» borrado");
            Ok(0)
        }
        _ => Err("uso: socker volumen crear <nombre> | ls | borrar <nombre>".into()),
    }
}

// The OCI converter transfers only regular files. Decode and validate the
// manifest before creating real symlink inodes inside the installed root.
fn instalar_enlaces(destino:&str,duros:bool)->Result<(),String>{
    let nombre=if duros{"socker-hardlinks.txt"}else{"socker-links.txt"};
    let manifest=format!("{destino}/{nombre}");
    let mut mst=abi::Stat::default();
    let status=sys::lstat(&manifest,&mut mst);
    if status==-abi::ENOENT{return Ok(())}
    if status<0 || mst.file_type!=abi::FT_FILE || mst.size>core_::OCI_LINK_BYTES_MAX as u64{return Err("invalid link manifest file".into())}
    let bytes=leer_limitado(&manifest,core_::OCI_LINK_BYTES_MAX).ok_or("cannot read bounded link manifest")?;
    let entries=core_::parse_oci_link_manifest(&bytes,duros)?;
    let root=format!("{destino}/rootfs");
    // All ancestors must be real directories, never a link from this or a
    // previous record. Validate before mutating anything.
    for p in entries.keys(){
        let mut parent=root.clone();
        let mut st=abi::Stat::default();
        if sys::lstat(&parent,&mut st)<0 || st.file_type!=abi::FT_DIR{return Err("invalid rootfs".into())}
        let mut comps=p.split('/').peekable();
        while let Some(c)=comps.next(){
            parent.push('/');parent.push_str(c);
            if comps.peek().is_some(){
                if sys::lstat(&parent,&mut st)<0 || st.file_type!=abi::FT_DIR{return Err("link parent is not a directory".into())}
            }else if sys::lstat(&parent,&mut st)!=-abi::ENOENT{return Err("link destination exists or is inaccessible".into())}
        }
    }
    if duros {
        for t in entries.values(){
            let mut path=root.clone();
            let mut comps=t.split('/').peekable();
            while let Some(c)=comps.next(){
                path.push('/');path.push_str(c);
                let mut st=abi::Stat::default();
                if sys::lstat(&path,&mut st)<0{return Err("missing hard link target".into())}
                if comps.peek().is_some(){
                    if st.file_type!=abi::FT_DIR{return Err("invalid hard link target parent".into())}
                }else if st.file_type!=abi::FT_FILE || st.size>1024*1024{
                    return Err("invalid hard link target".into())
                }
            }
        }
    }
    for (p,t) in entries{
        let path=format!("{root}/{p}");
        let result=if duros{sys::link(&format!("{root}/{t}"),&path)}else{sys::symlink(&t,&path)};
        if result<0{return Err(format!("cannot install link {p}"))}
    }
    if sys::unlink(&manifest)<0{return Err("cannot remove link manifest".into())}
    Ok(())
}

/// Instala el árbol convertido por el importador OCI bajo una referencia
/// explícita. No se afirma que el contenido corresponda a un digest remoto.
fn instalar_imagen_referenciada(referencia: &str, fuente: &str) -> Result<u8, String> {
    let referencia = core_::image_ref::ImageRef::parse(referencia)?;
    let destino = referencia.local_tag_dir()?;
    let fuente = ruta_absoluta(fuente)?;
    // No copiar un árbol que contenga el propio destino temporal.
    if fuente == "/" || fuente == core_::DIR_IMAGENES
        || core_::DIR_IMAGENES.starts_with(&format!("{fuente}/"))
        || fuente.starts_with(&format!("{}/", core_::DIR_IMAGENES)) {
        return Err("image install: usa un árbol de transporte fuera del almacén".into());
    }
    if !es_dir(&format!("{fuente}/rootfs")) {
        return Err("image install: falta rootfs del árbol OCI convertido".into());
    }
    let bytes = leer(&format!("{fuente}/socker-image.txt")).ok_or("falta socker-image.txt")?;
    let meta = core::str::from_utf8(&bytes).map_err(|_| "metadata OCI no UTF-8")?;
    Manifiesto::parse(meta)?;
    mkdir_p(core_::DIR_IMAGENES)?;
    let lock = format!("{}/.oci-install.lock", core_::DIR_IMAGENES);
    let fd = sys::open(&lock, abi::O_WRONLY | abi::O_CREAT);
    if fd < 0 { return Err(format!("image install: lock: {}", errno_str(fd))); }
    let resultado = (|| {
        if sys::flock(fd as u64, abi::LOCK_EX) < 0 {
            return Err("image install: no se pudo adquirir el cerrojo".into());
        }
        if existe(&destino) {
            return Err(format!("image install: ya existe {}", referencia.canonical()));
        }
        let padre = destino.rsplit_once('/').ok_or("ruta de imagen inválida")?.0;
        mkdir_p(padre)?;
        let temporal = format!("{}/.oci-stage-{}", core_::DIR_IMAGENES, sys::getpid());
        if sys::mkdir(&temporal) < 0 {
            return Err("image install: no se pudo reclamar un directorio temporal".into());
        }
        let r = copiar_arbol(&fuente, &temporal)
            .and_then(|_| instalar_enlaces(&temporal, true))
            .and_then(|_| instalar_enlaces(&temporal, false))
            .and_then(|_| {
                if existe(&destino) || sys::rename(&temporal, &destino) < 0 {
                    Err("image install: no se pudo publicar la imagen".into())
                } else { Ok(()) }
            });
        if r.is_err() { borrar_arbol(&temporal); }
        r
    })();
    let _ = sys::close(fd as u64);
    resultado?;
    println!("{}", referencia.canonical());
    Ok(0)
}

fn imagen_cmd(args: &[&str]) -> Result<u8, String> {
    match args {
        ["install-cached", referencia, manifest] => oci_install::cached(referencia, manifest),
        ["install", referencia, fuente] => instalar_imagen_referenciada(referencia, fuente),
        ["fetch-blob", resto @ ..] => registry::fetch_blob(resto),
        ["fetch-layers", resto @ ..] => registry::fetch_layers(resto),
        ["check-layer", resto @ ..] => tar_extract::command(resto),
        ["instalar", fuente] => {
            if !es_dir(fuente) {
                return Err(format!("«{fuente}» no es un directorio (árbol de la imagen)"));
            }
            let nombre = fuente.trim_end_matches('/').rsplit('/').next().unwrap_or("");
            if nombre.is_empty() {
                return Err("la fuente no tiene nombre".into());
            }
            core_::nombre_valido(nombre)?;
            let destino = format!("{}/{}", core_::DIR_IMAGENES, nombre);
            if existe(&destino) {
                return Err(format!("ya existe la imagen «{nombre}» ({destino})"));
            }
            mkdir_p(core_::DIR_IMAGENES)?;
            if let Err(e)=copiar_arbol(fuente,&destino).and_then(|_|instalar_enlaces(&destino,true)).and_then(|_|instalar_enlaces(&destino,false)){
                borrar_arbol(&destino);return Err(e)
            }
            println!("socker: imagen «{nombre}» instalada en {destino}");
            Ok(0)
        }
        _ => Err("uso: socker image install REFERENCIA DIRECTORIO_OCI".into()),
    }
}

fn ruta_absoluta(ruta: &str) -> Result<String, String> {
    let inicio = if ruta.starts_with('/') {
        String::from("/")
    } else {
        let mut buf = [0u8; 4096];
        let n = sys::getcwd(&mut buf);
        if n < 0 { return Err(format!("getcwd: {}", errno_str(n))); }
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from(core::str::from_utf8(&buf[..len]).map_err(|_| "cwd no es UTF-8")?)
    };
    let combinado = if ruta.starts_with('/') { ruta.to_string() } else { format!("{inicio}/{ruta}") };
    let mut partes: Vec<&str> = Vec::new();
    for p in combinado.split('/') {
        match p {
            "" | "." => {}
            ".." => { partes.pop(); }
            _ => partes.push(p),
        }
    }
    Ok(format!("/{}", partes.join("/")))
}

fn copiar_build(origen: &str, destino: &str) -> Result<(), String> {
    if es_dir(origen) {
        copiar_arbol(origen, destino)
    } else {
        let destino = if es_dir(destino) || destino == "/" {
            let nombre = origen.rsplit('/').next().unwrap_or(origen);
            format!("{}/{}", destino.trim_end_matches('/'), nombre)
        } else {
            destino.to_string()
        };
        if let Some((padre, _)) = destino.rsplit_once('/') {
            mkdir_p(if padre.is_empty() { "/" } else { padre })?;
        }
        copiar(origen, &destino)
    }
}

fn entorno_set(env: &mut Vec<String>, clave: &str, valor: &str) {
    env.retain(|v| v.split_once('=').map(|(k, _)| k) != Some(clave));
    env.push(format!("{clave}={valor}"));
}

fn ejecutar_run_build(raiz: &str, cwd: &str, env: &[String], comando: &str) -> Result<(), String> {
    if !es_dir(&format!("{raiz}/bin")) || !existe(&format!("{raiz}/bin/sosh")) {
        return Err("RUN necesita /bin/sosh en la imagen base".into());
    }
    let argv = ["/bin/sosh", "-c", comando];
    let entorno: Vec<&str> = env.iter().map(String::as_str).collect();
    let pid = con_reintento(|| sys::spawn_io_raiz(
        "/bin/sosh", &argv, &entorno,
        [abi::FD_CLOSED, abi::FD_INHERIT_TTY, abi::FD_INHERIT_TTY, abi::FD_KERNEL_LOG],
        cwd, raiz,
    ));
    if pid < 0 {
        return Err(format!("no se pudo iniciar RUN: {}", errno_str(pid)));
    }
    loop {
        match sys::waitpid(pid, 0) {
            Ok(Some((_, abi::WAIT_EXIT, 0))) => return Ok(()),
            Ok(Some((_, abi::WAIT_EXIT, codigo))) => return Err(format!("RUN terminó con código {codigo}: {comando}")),
            Ok(_) => {}
            Err(e) if e == -abi::EINTR => {}
            Err(e) => return Err(format!("waitpid de RUN: {}", errno_str(e))),
        }
    }
}

fn preparar_base(rootfs: &str, origen: &str) -> Result<Option<(Manifiesto, String)>, String> {
    mkdir_p(rootfs)?;
    if matches!(origen, "scratch" | "vacia" | "vacía") {
        return Ok(None);
    }
    if matches!(origen, "minima" | "mínima" | "sistema") {
        mkdir_p(&format!("{rootfs}/bin"))?;
        mkdir_p(&format!("{rootfs}/etc"))?;
        for b in core_::BASE_MINIMA {
            let src = format!("/bin/{b}");
            if existe(&src) { copiar(&src, &format!("{rootfs}/bin/{b}"))?; }
        }
        escribir(&format!("{rootfs}/etc/socker"), b"imagen\n")?;
        return Ok(None);
    }
    let base = normalizar_imagen(origen)?;
    if !es_dir(&base) { return Err(format!("FROM: no existe la imagen «{origen}»")); }
    copiar_arbol(&base, rootfs)?;
    Ok(meta_imagen(&base))
}

fn build_cmd(args: &[&str]) -> Result<u8, String> {
    construir_imagen(args, None)
}

fn construir_imagen(args: &[&str], receta_compose: Option<&str>) -> Result<u8, String> {
    let mut nombre = None;
    let mut fichero = None;
    let mut contexto = None;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-t" | "--tag" => {
                if nombre.is_some() { return Err("build: -t solo puede indicarse una vez".into()); }
                i += 1;
                nombre = Some(*args.get(i).ok_or("build: -t necesita un nombre")?);
            }
            "-f" | "--file" => {
                if fichero.is_some() { return Err("build: -f solo puede indicarse una vez".into()); }
                i += 1;
                fichero = Some(*args.get(i).ok_or("build: -f necesita una ruta")?);
            }
            a if a.starts_with('-') => return Err(format!("build: opción desconocida «{a}»")),
            a => {
                if contexto.replace(a).is_some() { return Err("build: solo se admite un contexto".into()); }
            }
        }
        i += 1;
    }
    let nombre = nombre.ok_or("uso: socker build -t imagen [-f Sockerfile] [contexto]")?;
    let destino = directorio_imagen(nombre)?;
    let contexto = ruta_absoluta(contexto.unwrap_or("."))?;
    if !es_dir(&contexto) { return Err(format!("build: el contexto «{contexto}» no es un directorio")); }
    let fichero = fichero.unwrap_or("Sockerfile");
    if fichero.starts_with('/') || fichero.split('/').any(|p| p == "..") {
        return Err("build: Sockerfile debe estar dentro del contexto".into());
    }
    let ruta_fichero = format!("{contexto}/{fichero}");
    let bytes = leer(&ruta_fichero).ok_or_else(|| format!("build: no se puede leer {ruta_fichero}"))?;
    let texto = core::str::from_utf8(&bytes).map_err(|_| "build: Sockerfile no es UTF-8")?;
    let instrucciones = core_::parsear_sockerfile(texto)?;
    // Only an image that was built here can be rebuilt. An installed one keeps
    // its contents.
    let construida = |dir: &str| leer(&format!("{dir}/socker-image.txt")).is_some_and(|b|
        core::str::from_utf8(&b).is_ok_and(|t| t.lines().any(|l| l.starts_with("from="))));
    if existe(&destino) && !construida(&dir_version(&destino, version_actual(&destino)?)) {
        return Err(format!("build: «{nombre}» ya existe y no se construyó aquí, elige otra etiqueta"));
    }
    mkdir_p(destino.rsplit_once('/').ok_or("build: ruta de imagen inválida")?.0)?;
    let temporal = format!("{}/.build-{}", core_::DIR_IMAGENES, sys::getpid());
    if sys::mkdir(&temporal) < 0 {
        return Err("build: no se pudo reclamar un directorio temporal".into());
    }
    let rootfs = format!("{temporal}/rootfs");
    let resultado = (|| {
        let mut base = None;
        let mut workdir = String::from("/");
        let mut env: Vec<String> = core_::ENTORNO_POR_DEFECTO.iter().map(|s| s.to_string()).collect();
        let mut cmd = alloc::vec![core_::COMANDO_POR_DEFECTO.to_string()];
        for inst in instrucciones {
            match inst {
                InstruccionBuild::From(nombre) => {
                    if let Some((meta, dir)) = preparar_base(&rootfs, &nombre)? {
                        cmd.clear();
                        cmd.push(meta.comando);
                        cmd.extend(meta.args);
                        env = meta.env;
                        workdir = dir;
                    }
                    base = Some(nombre);
                }
                InstruccionBuild::Copy { origen, destino: destino_rel } => {
                    let src = format!("{contexto}/{origen}");
                    if !existe(&src) { return Err(format!("COPY: no existe «{origen}» en el contexto")); }
                    let dst = if destino_rel == "/" { rootfs.clone() } else { format!("{rootfs}{destino_rel}") };
                    copiar_build(&src, &dst)?;
                }
                InstruccionBuild::Run(run) => {
                    ejecutar_run_build(&rootfs, &workdir, &env, &run)?;
                }
                InstruccionBuild::Env { clave, valor } => entorno_set(&mut env, &clave, &valor),
                InstruccionBuild::Workdir(dir) => {
                    let fs_dir = if dir == "/" { rootfs.clone() } else { format!("{rootfs}{dir}") };
                    mkdir_p(&fs_dir)?;
                    workdir = dir;
                }
                InstruccionBuild::Cmd(args) => cmd = args,
            }
        }
        // El nombre del manifiesto sigue siendo un componente seguro, no
        // la referencia OCI, que contiene separadores de registro y etiqueta.
        let nombre_meta = if core_::nombre_valido(nombre).is_ok() { nombre } else { "image" };
        let mut meta = Manifiesto::nuevo(nombre_meta, Base::Vacia);
        meta.comando = cmd.remove(0);
        meta.args = cmd;
        meta.env = env;
        let mut meta_txt = meta.a_texto();
        meta_txt.push_str(&format!("cwd={workdir}\nfrom={}\n", base.unwrap_or_default()));
        escribir(&format!("{temporal}/socker-image.txt"), meta_txt.as_bytes())?;
        if let Some(receta) = receta_compose {
            escribir(&format!("{temporal}/compose"), receta.as_bytes())?;
        }
        let lock = format!("{}/.oci-install.lock", core_::DIR_IMAGENES);
        let fd = sys::open(&lock, abi::O_WRONLY | abi::O_CREAT);
        if fd < 0 { return Err("build: no se pudo abrir el cerrojo".into()); }
        let publicado = if sys::flock(fd as u64, abi::LOCK_EX) < 0 { Err("cerrojo".into()) }
            else { publicar_imagen(&temporal, &destino) };
        let _ = sys::close(fd as u64);
        publicado.map_err(|e| format!("build: no se pudo publicar la imagen «{nombre}»: {e}"))
    })();
    match resultado {
        Err(e) => {
            borrar_arbol(&temporal);
            return Err(e);
        }
        Ok(true) => println!("socker: imagen «{nombre}» construida desde {ruta_fichero}"),
        Ok(false) => println!("socker: imagen «{nombre}» sin cambios"),
    }
    Ok(0)
}

/// Red efectiva de la orden, con las reglas cruzadas de C7: `--ip` y
/// `--red propia` se excluyen (la subred la da el kernel) y publicar sólo
/// tiene sentido con red propia.
fn red_de(o: &Opciones, actual: Red) -> Result<Red, String> {
    let red = o.red.unwrap_or(actual);
    if red == Red::Propia && o.ip.is_some() {
        return Err("--red propia y --ip se excluyen: la subred la da el kernel".into());
    }
    if (!o.publicar.is_empty() || !o.publicar_udp.is_empty()) && red != Red::Propia {
        return Err("--publicar necesita --red propia".into());
    }
    Ok(red)
}

fn crear_cmd(args: &[&str]) -> Result<u8, String> {
    let o = opciones(args)?;
    let nombre = nombre_de(&o)?;
    validar_imagenes(&o.imagen)?;
    let red = red_de(&o, Red::Compartida)?;
    // Con imagen manda la imagen: la capa de escritura nace vacía (dedup
    // real, sin copiar /bin encima) salvo que se pida otra base.
    let base = o.base.clone().unwrap_or(if o.imagen.is_empty() { Base::Minima } else { Base::Vacia });
    crear_topes(
        nombre,
        base,
        o.mem_mib.unwrap_or(0),
        o.cpu_pct.unwrap_or(0),
        o.disco_mib.unwrap_or(0),
        o.ip.unwrap_or([0; 4]),
        o.imagen.clone(),
        o.volumenes.clone(),
        &o.volumenes_ro,
        &o.v12_mounts,
        o.v12_storage,
        &o.binds,
        red,
        o.publicar.clone(),
        o.publicar_udp.clone(),
    )?;
    println!("socker: creado «{nombre}»");
    Ok(0)
}

fn terminal() -> [u64; 4] {
    let h = |fd: u64| {
        if sys::isatty(fd) {
            abi::FD_INHERIT_TTY
        } else {
            fd
        }
    };
    [h(0), h(1), h(2), abi::FD_KERNEL_LOG]
}

// C17. Sólo se envía la identidad esperada. El kernel toma el entorno,
// las capas, los límites y la vista de procesos de la semilla viva.
fn entrar(nombre: &str, pid: u64, argv: &[&str], fds: [u64; 4], sonda: bool) -> i64 {
    let tipo = if sonda { "sonda" } else { "exec" };
    let bloque = format!("{}\n{tipo}={pid}", core_::raiz(nombre));
    con_reintento(|| sys::spawn_io_raiz(argv[0], argv, &[], fds, "", &bloque))
}

fn exec_cmd(args: &[&str]) -> Result<u8, String> {
    let uso = "uso: socker exec nombre [--] programa [args...]";
    let (nombre, resto) = args.split_first().ok_or(uso)?;
    let argv = resto.strip_prefix(&["--"]).unwrap_or(resto);
    if argv.first().is_none_or(|a| a.is_empty()) {
        return Err(uso.into());
    }
    cargar(nombre)?;
    let semilla = pid_vivo(nombre).ok_or_else(|| format!("«{nombre}» está parado"))?;
    let pid = entrar(nombre, semilla, argv, terminal(), false);
    if pid == -abi::ENOENT {
        println!("socker: «{}» no existe dentro de «{nombre}»", argv[0]);
        return Ok(127);
    }
    if pid < 0 {
        return Err(format!("exec en «{nombre}»: {}", errno_str(pid)));
    }
    esperar_salida(pid)
}

fn esperar_salida(pid: i64) -> Result<u8, String> {
    loop {
        match sys::waitpid(pid, 0) {
            Ok(Some((_, abi::WAIT_EXIT, c))) => return Ok(c),
            Ok(_) => continue,
            Err(e) if e == -abi::EINTR => continue,
            Err(e) => return Err(format!("waitpid {pid}: {}", errno_str(e))),
        }
    }
}

fn ejecutar(args: &[&str]) -> Result<u8, String> {
    ejecutar_servicio(args, None)
}

fn crear_docker(args: &[&str]) -> Result<u8, String> {
    ejecutar_impl(args, None, true)
}

fn ejecutar_servicio(args: &[&str], servicio: Option<&core_::compose::Servicio>) -> Result<u8, String> {
    ejecutar_impl(args, servicio, false)
}

fn ejecutar_impl(args: &[&str], servicio: Option<&core_::compose::Servicio>, solo_crear: bool) -> Result<u8, String> {
    let mut o = opciones_impl(args, servicio.is_none())?;
    // El contrato público es IMAGE [COMMAND...], incluso sin --name.
    // Compose conserva su entrada interna basada en el nombre del servicio.
    let nuevo = servicio.is_none();
    let automatico;
    let nombre = if nuevo {
        let imagen = nombre_de(&o)?;
        core_::image_ref::ImageRef::parse(imagen)?;
        if o.base.is_some() || !o.imagen.is_empty() {
            return Err("run: usa IMAGE en lugar de --base o --imagen".into());
        }
        // Imágenes integradas de Soso para las pruebas y aplicaciones nativas.
        match imagen {
            "soso-minimal" => o.base = Some(Base::Minima),
            "scratch" => o.base = Some(Base::Vacia),
            _ => o.imagen.push(normalizar_imagen(imagen)?),
        }
        if o.red.is_none() && o.ip.is_none() {
            o.red = Some(Red::Propia);
        }
        if let Some(nombre) = o.nombre_docker {
            nombre
        } else {
            // mkdir exclusivo en crear_topes resuelve cualquier carrera:
            // nunca se abre un contenedor existente con un nombre generado.
            let pid = sys::getpid();
            automatico = (0..1024)
                .map(|n| format!("socker-{pid}-{n}"))
                .find(|n| !existe(&core_::dir(n)))
                .ok_or("no hay nombre automático disponible")?;
            automatico.as_str()
        }
    } else {
        nombre_de(&o)?
    };
    let mut m = if !nuevo && existe(&core_::dir(nombre)) {
        if o.base.is_some() {
            let m = cargar(nombre)?;
            if Some(&m.base) != o.base.as_ref() {
                return Err(format!(
                    "«{nombre}» ya existe con base {}; bórralo para cambiarla",
                    m.base.como_texto()
                ));
            }
            m
        } else {
            cargar(nombre)?
        }
    } else {
        validar_imagenes(&o.imagen)?;
        let base = o.base.clone().unwrap_or(if o.imagen.is_empty() { Base::Minima } else { Base::Vacia });
        crear_topes(
            nombre,
            base,
            o.mem_mib.unwrap_or(0),
            o.cpu_pct.unwrap_or(0),
            o.disco_mib.unwrap_or(0),
            o.ip.unwrap_or([0; 4]),
            o.imagen.clone(),
            o.volumenes.clone(),
            &o.volumenes_ro,
            &o.v12_mounts,
        o.v12_storage,
        &o.binds,
            red_de(&o, Red::Compartida)?,
            o.publicar.clone(),
            o.publicar_udp.clone(),
        )?
    };
    // A Compose ownership marker alone cannot authorize a modified host
    // manifest. Check the exact object that is about to be passed to spawn.
    if let Some(s) = servicio.filter(|s| s.imagen == "minima") {
        let mut expected = Manifiesto::nuevo(nombre, Base::Minima);
        expected.red = s.red;
        expected.mem_mib = s.mem_mib;
        expected.cpu_pct = s.cpu_pct;
        expected.disco_mib = s.disco_mib;
        expected.publicar = s.tcp.clone();
        expected.publicar_udp = s.udp.clone();
        for (src, dest) in &s.volumenes {
            expected.agregar_montaje(&format!("{src}:{dest}"), s.volumenes_ro.contains(src))?;
        }
        if expected.a_texto() != m.a_texto() {
            return Err("el manifiesto local no coincide con el servicio Compose".into());
        }
    }
    if !o.binds.is_empty() && o.binds.as_slice()!=m.binds() {return Err("no se pueden sustituir binds de un contenedor existente".into());}
    if o.v12_storage.is_some() && o.v12_storage!=m.v12_storage() {
        return Err("no se puede sustituir la cuota v12 de un contenedor existente".into());
    }
    if !o.v12_mounts.is_empty() && o.v12_mounts.as_slice()!=m.v12_mounts() {
        return Err("no se pueden sustituir montajes v12 de un contenedor existente".into());
    }
    // Red propia (C7) sobre un contenedor existente: se puede activar o
    // reemplazar la lista de puertos publicados, pero no mezclar con --ip.
    let red = red_de(&o, m.red)?;
    let mut manifiesto_cambia = false;
    if red != m.red {
        if m.ip != [0; 4] {
            return Err(format!(
                "«{nombre}» tiene --ip; bórralo para pasar a red propia"
            ));
        }
        m.red = red;
        if red == Red::Compartida {
            m.publicar.clear();
            m.publicar_udp.clear();
        }
        manifiesto_cambia = true;
    }
    if !o.publicar.is_empty() && m.publicar != o.publicar {
        m.publicar = o.publicar.clone();
        manifiesto_cambia = true;
    }
    if !o.publicar_udp.is_empty() && m.publicar_udp != o.publicar_udp {
        m.publicar_udp = o.publicar_udp.clone();
        manifiesto_cambia = true;
    }
    if !o.volumenes.is_empty() && (m.volumenes != o.volumenes
        || o.volumenes.iter().any(|(n, _)| m.volumen_solo_lectura(n) != o.volumenes_ro.contains(n))) {
        // Until an explicit mode-aware replacement API exists, never drop
        // or rewrite a read-only mount through the legacy volume list.
        if m.tiene_volumenes_ro() || !o.volumenes_ro.is_empty() {
            return Err("no se pueden sustituir montajes de solo lectura con esta orden".into());
        }
        if pid_vivo(nombre).is_some() {
            return Err(format!("no se pueden cambiar los volúmenes de «{nombre}» mientras está en marcha"));
        }
        for (nombre_vol, _) in &o.volumenes {
            if !es_dir(&core_::datos_volumen(nombre_vol)) {
                return Err(format!("no existe el volumen «{nombre_vol}»; créalo con socker volumen crear"));
            }
        }
        for (_, destino) in &o.volumenes {
            mkdir_p(&format!("{}{}", core_::raiz(nombre).trim_end_matches('/'), destino))?;
        }
        m.volumenes = o.volumenes.clone();
        manifiesto_cambia = true;
    }
    if manifiesto_cambia {
        escribir(&core_::manifiesto(nombre), m.a_texto().as_bytes())?;
    }
    // --imagen sobre un contenedor existente reemplaza sus capas (y queda en
    // el manifiesto para los próximos lanzamientos).
    if existe(&core_::dir(nombre)) && !o.imagen.is_empty() {
        validar_imagenes(&o.imagen)?;
        if m.capas != o.imagen {
            m.capas = o.imagen.clone();
            aplicar_defaults_imagen(&mut m);
            escribir(&core_::manifiesto(nombre), m.a_texto().as_bytes())?;
        }
    }
    // --mem/--cpu/--disco sobre un contenedor existente: mandan los de esta
    // orden y quedan en el manifiesto para los próximos lanzamientos.
    let mut topes_cambian = false;
    if let Some(v) = o.mem_mib {
        topes_cambian |= m.mem_mib != v;
        m.mem_mib = v;
    }
    if let Some(v) = o.cpu_pct {
        topes_cambian |= m.cpu_pct != v;
        m.cpu_pct = v;
    }
    if let Some(v) = o.disco_mib {
        topes_cambian |= m.disco_mib != v;
        m.disco_mib = v;
    }
    if let Some(v) = o.ip {
        topes_cambian |= m.ip != v;
        m.ip = v;
    }
    if topes_cambian {
        escribir(&core_::manifiesto(nombre), m.a_texto().as_bytes())?;
    }
    if let Some(pid) = pid_vivo(nombre) {
        if o.segundo_plano {
            return Err(format!("«{nombre}» ya tiene en marcha el pid {pid}"));
        }
    }

    let mut argv: Vec<&str> = Vec::new();
    if let Some(s) = servicio {
        argv = compose::argumentos(s, &m, &[])?;
    } else if o.programa.is_empty() {
        argv.push(&m.comando);
        argv.extend(m.args.iter().map(|s| s.as_str()));
    } else {
        argv.extend(o.programa.iter().copied());
    }
    let mut env: Vec<&str> = m.env.iter().map(|s| s.as_str()).collect();
    if let Some(s) = servicio {
        env.retain(|e| !s.entorno_unset.iter().any(|k| e.split_once('=').is_some_and(|(nombre, _)| nombre == k)));
    }
    for e in &o.env {
        let clave = e.split('=').next().unwrap_or("");
        env.retain(|x| x.split('=').next() != Some(clave));
        env.push(e);
    }
    let cwd_meta = cwd_imagen(&m.capas);
    let cwd = if o.cwd.is_empty() { cwd_meta.as_deref().unwrap_or("") } else { o.cwd };
    if nuevo {
        // Persist exactly the effective argv, environment and working directory.
        // This is host-side state, outside the writable container root.
        if let Err(e) = guardar_arranque(nombre, &argv, &env, cwd) {
            borrar_arbol(&core_::dir(nombre));
            return Err(e);
        }
    }
    if solo_crear {
        println!("{nombre}");
        return Ok(0);
    }
    lanzar_configurado(nombre, &m, &argv, &env, cwd, o.segundo_plano, servicio)
}

fn guardar_arranque(nombre: &str, argv: &[&str], env: &[&str], cwd: &str) -> Result<(), String> {
    // NUL-delimited UTF-8 fields: preserve empty arguments, spaces and newlines
    // without injecting keys into the line-based legacy manifest.
    let count = argv.len().to_string();
    let mut datos = Vec::new();
    for campo in core::iter::once(cwd).chain(core::iter::once(count.as_str()))
        .chain(argv.iter().copied()).chain(env.iter().copied())
    {
        if campo.contains('\0') || datos.len().saturating_add(campo.len()).saturating_add(1) > 1024 * 1024 {
            return Err("configuración de arranque no representable".into());
        }
        datos.extend_from_slice(campo.as_bytes());
        datos.push(0);
    }
    escribir(&format!("{}/inicio", core_::estado(nombre)), &datos)
}

fn start_cmd(args: &[&str]) -> Result<u8, String> {
    let (nombre, attach) = match args {
        [nombre] if !nombre.starts_with('-') => (*nombre, false),
        ["-a" | "--attach", nombre] => (*nombre, true),
        _ => return Err("uso: socker start [-a|--attach] NOMBRE".into()),
    };
    let m = cargar(nombre)?;
    let estado = core_::estado(nombre);
    if existe(&format!("{estado}/compose-run")) {
        return Err("contenedor de ejecución única; usa compose run para otra ejecución".into());
    }
    if existe(&format!("{estado}/compose")) {
        return Err("usa compose start para conservar redes, permisos y supervisión".into());
    }
    let ruta_lock = format!("{estado}/start.lock");
    let fd = sys::open(&ruta_lock, abi::O_WRONLY | abi::O_CREAT);
    if fd < 0 { return Err(format!("start: cerrojo: {}", errno_str(fd))); }
    let resultado = (|| {
        if sys::flock(fd as u64, abi::LOCK_EX | abi::LOCK_NB) < 0 || pid_vivo(nombre).is_some() {
            return Err(format!("«{nombre}» ya está en marcha o arrancando"));
        }
        let ruta = format!("{}/inicio", core_::estado(nombre));
        if existe(&ruta) {
            let bytes = leer_limitado(&ruta, 1024 * 1024).ok_or("start: no se pudo leer la configuración")?;
            if bytes.len() > 1024 * 1024 || bytes.last() != Some(&0) {
                return Err("start: configuración de arranque inválida".into());
            }
            let texto = core::str::from_utf8(&bytes[..bytes.len()-1]).map_err(|_| "start: UTF-8 inválido")?;
            let mut campos = texto.split('\0');
            let cwd = campos.next().ok_or("start: falta cwd")?;
            let count = campos.next().ok_or("start: falta argc")?.parse::<usize>()
                .map_err(|_| "start: argc inválido")?;
            let campos: Vec<&str> = campos.collect();
            if count == 0 || count > campos.len() || campos[0].is_empty() {
                return Err("start: argv inválido".into());
            }
            lanzar_configurado(nombre, &m, &campos[..count], &campos[count..], cwd, !attach, None)
        } else {
            // Existing containers predating the saved startup configuration.
            let mut argv = alloc::vec![m.comando.as_str()];
            argv.extend(m.args.iter().map(|s| s.as_str()));
            let env: Vec<&str> = m.env.iter().map(|s| s.as_str()).collect();
            let cwd = cwd_imagen(&m.capas).unwrap_or_default();
            lanzar_configurado(nombre, &m, &argv, &env, &cwd, !attach, None)
        }
    })();
    let _ = sys::close(fd as u64);
    resultado
}

fn lanzar_configurado(
    nombre: &str, m: &Manifiesto, argv: &[&str], env: &[&str], cwd: &str,
    segundo_plano: bool, servicio: Option<&core_::compose::Servicio>,
) -> Result<u8, String> {
    m.validar_v12()?;
    for (source,_,_) in m.binds() {if !es_dir(source){return Err(format!("bind: no existe el directorio {source}"));}}
    if let Some(s) = servicio {
        let layer=if s.v12_storage.is_some() || !s.v12_mounts.is_empty() {
            // A restart keeps the version the container was created with.
            let dir = directorio_imagen(&s.imagen)?;
            match m.capas.first() {
                Some(c) if version_de_capa(&dir, c).is_some() => Some(c.clone()),
                _ => Some(normalizar_imagen(&s.imagen)?),
            }
        } else {None};
        core_::compose::validar_almacenamiento_v12(s,m,layer.as_deref())?;
    }
    // Never launch a process that we cannot safely identify later.
    boot_id()?;
    let marca = format!("SOCKER={nombre}");
    let mut env = env.to_vec();
    env.retain(|e| !e.starts_with("SOCKER="));
    env.push(&marca);
    let raiz = core_::raiz(nombre);
    let fds = if segundo_plano {
        let log = core_::fichero_log(nombre);
        let fd = sys::open(&log, abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
        if fd < 0 {
            return Err(format!("{log}: {}", errno_str(fd)));
        }
        // WriteBuf duplicates currently have independent offsets: using a
        // second handle to the same inode could overwrite stdout. Store
        // stderr separately and drain both streams in logs.
        let error = format!("{}/stderr", core_::estado(nombre));
        let errfd = sys::open(&error, abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
        if errfd < 0 {
            let _ = sys::close(fd as u64);
            return Err(format!("{error}: {}", errno_str(errfd)));
        }
        [abi::FD_CLOSED, fd as u64, errfd as u64, abi::FD_KERNEL_LOG]
    } else {
        // tty heredada si lo es; si no (tubería, fichero), se le pasa el fd.
        terminal()
    };
    let mem_paginas = m.mem_mib.saturating_mul(1024 * 1024 / 4096);
    let disco_bytes = m.disco_mib.saturating_mul(1024 * 1024);
    // Bloque de raíz C4: raíz, capas (abajo→arriba) y, si hay cuota, una
    // línea `disco=<bytes>` al final. El kernel la separa antes de validar
    // las capas; un socker viejo no la escribe y no ve diferencia.
    let mut bloque = raiz.clone();
    for c in &m.capas {
        bloque.push('\n');
        bloque.push_str(c);
    }
    for mount in m.v12_mounts() {
        bloque.push_str(&format!("\nv12_mount={mount}"));
    }
    if let Some(storage)=m.v12_storage() {
        bloque.push_str(&format!("\nv12_storage={}",core_::format_v12_storage(storage)));
    }
    if disco_bytes != 0 {
        bloque.push_str(&format!("\ndisco={disco_bytes}"));
    }
    // IP propia (C5): línea `ip=<a.b.c.d>` al final del bloque, tras la
    // cuota de disco. El kernel la separa antes de validar las capas.
    if m.ip != [0; 4] {
        bloque.push_str(&format!("\nip={}", core_::texto_ip(m.ip)));
    }
    // Red propia (C7): la dirección sale del nombre (estable entre `run`), así
    // que se manda como `ip=` y el kernel la trata como subred virtual.
    if m.red == Red::Propia {
        bloque.push_str(&format!(
            "\nip={}",
            core_::texto_ip(core_::ip_de_red(nombre))
        ));
    }
    // Nombre resoluble (C6/C7): el kernel lo registra con su IP y el resolver
    // lo responde antes que al DNS externo. Con red propia la IP la pone el
    // kernel, así que el nombre es la única forma de apuntarle.
    if m.ip != [0; 4] || m.red == Red::Propia {
        bloque.push_str(&format!("\nnombre={nombre}"));
    }
    // Red propia (C7): subred virtual y puertos publicados. El kernel separa
    // estas líneas antes de validar las capas.
    if m.red == Red::Propia {
        bloque.push_str("\nred=propia");
        for (host, cont) in &m.publicar {
            bloque.push_str(&format!("\npublicar={host}:{cont}"));
        }
        for (host, cont) in &m.publicar_udp {
            bloque.push_str(&format!("\npublicar_udp={host}:{cont}"));
        }
    }
    for (nombre_vol, destino) in &m.volumenes {
        let clave = if m.volumen_solo_lectura(nombre_vol) { "vol_ro" } else { "vol" };
        bloque.push_str(&format!("\n{clave}={destino}|{}", core_::datos_volumen(nombre_vol)));
    }
    for (source,target,ro) in m.binds() {
        let key=if *ro {"bind_ro"}else{"bind_rw"};
        bloque.push_str(&format!("\n{key}={target}|{source}"));
    }
    if let Some(s) = servicio {
        for b in &s.binds {
            bloque.push_str(&format!("\nbind_ro={}|{}", b.destino, b.origen));
        }
        for (src, dest) in &s.archivos_ro {
            bloque.push_str(&format!("\nfile_ro={dest}|{src}"));
        }
    }
    if let Some(s) = servicio.filter(|s| !s.redes.is_empty()) {
        // Canonical replicas share a service alias only within their
        // project and identical private networks; the kernel validates it.
        bloque.push_str(&format!("\nservicio={}", s.nombre));
        for red in &s.redes {
            bloque.push_str(&format!("\nprivada={red}"));
        }
    }
    let pid = con_reintento(|| sys::spawn_io_raiz_topes_capas(
        argv[0],
        argv,
        &env,
        fds,
        cwd,
        &bloque,
        &[],
        mem_paginas,
        m.cpu_pct,
    ));
    // En v12 el hijo recibe su propia copia y los originales siguen aquí: el
    // supervisor de Compose perdería dos descriptores en cada reinicio. En v11
    // ya se movieron al hijo y `close` responde EBADF.
    if segundo_plano {
        let _ = sys::close(fds[1]);
        let _ = sys::close(fds[2]);
    }
    if pid < 0 {
        if pid == -abi::ENOENT {
            println!("socker: «{}» no existe dentro de «{nombre}»", argv[0]);
            return Ok(127);
        }
        return Err(format!("no se pudo lanzar {}: {}", argv[0], errno_str(pid)));
    }
    let pid = pid as u64;
    // Un comando en primer plano puede convivir con una semilla anterior.
    // Conserva el PID que usan `parar`, `ps` y `logs -f` para esa semilla.
    let registra_pid = pid_vivo(nombre).is_none();
    if registra_pid {
        if let Err(e) = registrar_pid_arranque(&core_::fichero_pid(nombre), pid) {
            let _ = sys::kill(-(pid as i64), abi::SIGKILL);
            let _ = sys::waitpid(pid as i64, 0);
            return Err(e);
        }
    }
    if segundo_plano {
        println!("{pid}");
        return Ok(0);
    }
    let codigo = esperar_salida(pid as i64)?;
    if registra_pid && pid_registrado(nombre) == Some(pid)
        && sys::kill(-(pid as i64), abi::SIGPROBE) == -abi::ESRCH {
        let _ = sys::unlink(&core_::fichero_pid(nombre));
    }
    Ok(codigo)
}

fn ps_docker(args: &[&str]) -> Result<u8, String> {
    // Conserva ps NOMBRE como alias histórico de top; ps sin argumentos
    // sigue ahora el contrato Docker. processes conserva la vista del host.
    if args.len() == 1 && !args[0].starts_with('-') {
        return ps_cmd(args);
    }
    listar_docker(args)
}

fn listar_docker(args: &[&str]) -> Result<u8, String> {
    let mut all = false;
    let mut quiet = false;
    for &arg in args {
        match arg {
            "-a" | "--all" => all = true,
            "-q" | "--quiet" => quiet = true,
            "-aq" | "-qa" => { all = true; quiet = true; }
            _ => return Err(format!("ps: opción no soportada: {arg}")),
        }
    }
    let mut nombres = listar_dir(core_::DIR_CONTENEDORES);
    nombres.sort();
    if !quiet {
        println!("NAMES                STATUS           COMMAND");
    }
    for nombre in nombres {
        let Ok(m) = cargar(&nombre) else { continue; };
        let vivo = pid_vivo(&nombre).is_some();
        if !vivo && !all { continue; }
        if quiet {
            // En Socker el identificador estable disponible es el nombre.
            println!("{nombre}");
        } else {
            let estado = if vivo { "Up" } else { "Exited" };
            println!("{nombre:<20} {estado:<16} {}", m.comando);
        }
    }
    Ok(0)
}

fn listar() -> Result<u8, String> {
    let mut nombres = listar_dir(core_::DIR_CONTENEDORES);
    nombres.sort();
    println!("NOMBRE               ESTADO           COMANDO");
    for n in nombres {
        let (estado, comando) = match cargar(&n) {
            Ok(m) => {
                let e = match pid_vivo(&n) {
                    Some(pid) => format!("en marcha ({pid})"),
                    None => "parado".to_string(),
                };
                (e, m.comando)
            }
            Err(e) => ("roto".to_string(), e),
        };
        println!("{n:<20} {estado:<16} {comando}");
    }
    Ok(0)
}

fn parar(args: &[&str]) -> Result<u8, String> {
    let o = opciones(args)?;
    let nombre = nombre_de(&o)?;
    cargar(nombre)?;
    let Some(pid) = pid_vivo(nombre) else {
        println!("socker: «{nombre}» no tiene nada en marcha");
        return Ok(0);
    };
    let sig = if o.forzar { abi::SIGKILL } else { abi::SIGTERM };
    // C1: se mata el **grupo** (-pid), no sólo el proceso principal: un
    // hijo lanzado dentro (otra shell, un servidor) comparte el grupo del
    // principal porque nace con su pgid. Si el grupo no existe (el
    // principal ya es un huérfano de otro grupo), cae al pid a secas.
    let r = sys::kill(-(pid as i64), sig);
    let r = if r < 0 { sys::kill(pid as i64, sig) } else { r };
    if r < 0 {
        return Err(format!("kill {pid}: {}", errno_str(r)));
    }
    println!("socker: parado «{nombre}» (pid {pid}, grupo incluido)");
    Ok(0)
}

/// `socker ps [<nombre>]`: procesos del sistema, o sólo los de un
/// contenedor. Todos los pid son **reales** (socker corre fuera): el del
/// contenedor es el de `estado/pid`, y de ahí se sigue el árbol por `ppid`.
fn ps_cmd(args: &[&str]) -> Result<u8, String> {
    let mut buf = [abi::ProcInfo::default(); 128];
    let n = sys::pslist(&mut buf);
    if n < 0 {
        return Err(format!("pslist: {}", errno_str(n)));
    }
    let n = (n as usize).min(buf.len());
    let procs = &buf[..n];
    let semilla = if args.is_empty() {
        None
    } else if args.len() == 1 {
        cargar(args[0])?;
        Some(pid_vivo(args[0]))
    } else {
        return Err("ps acepta como mucho un contenedor".into());
    };
    let dentro = |p: &abi::ProcInfo| -> bool {
        let Some(Some(raiz)) = semilla.as_ref().map(|s| s.map(|pid| pid)) else {
            return semilla.is_none();
        };
        // Pertenece al contenedor si es la semilla o desciende de ella.
        let mut cur = p.pid;
        for _ in 0..64 {
            if cur == raiz {
                return true;
            }
            let Some(padre) = procs.iter().find(|q| q.pid == cur) else {
                return false;
            };
            if padre.ppid == 0 || padre.ppid == cur {
                return false;
            }
            cur = padre.ppid;
        }
        false
    };
    println!("  PID  PADRE   PGID  ESTADO     COMANDO");
    for p in procs.iter().filter(|p| dentro(p)) {
        let cmd = libsoso::str_hasta_nul(&p.name);
        let hilo = if p.flags & abi::PROC_FLAG_THREAD != 0 { " (hilo)" } else { "" };
        println!(
            " {:>4} {:>6} {:>6}  {:<10} {cmd}{hilo}",
            p.pid,
            p.ppid,
            p.pgid,
            estado_texto(p.state),
        );
    }
    Ok(0)
}

fn estado_texto(s: u8) -> &'static str {
    match s {
        abi::PROC_STATE_RUNNABLE => "listo",
        abi::PROC_STATE_RUNNING => "corriendo",
        abi::PROC_STATE_SLEEPING => "dormido",
        abi::PROC_STATE_WAIT_CHILD => "hijo",
        abi::PROC_STATE_WAIT_TTY => "tty",
        abi::PROC_STATE_WAIT_PIPE => "pipe",
        abi::PROC_STATE_WAIT_FUTEX => "futex",
        abi::PROC_STATE_WAIT_SOCKET => "socket",
        abi::PROC_STATE_ZOMBIE => "zombi",
        abi::PROC_STATE_STOPPED => "parado",
        abi::PROC_STATE_WAIT_EVENTOS => "eventos",
        abi::PROC_STATE_WAIT_FLOCK => "flock",
        _ => "?",
    }
}

fn logs(args: &[&str]) -> Result<u8, String> {
    let o = opciones(args)?;
    mostrar_logs(nombre_de(&o)?, o.seguir, None)
}

fn posicionar_log(fd: u64, lineas: usize) -> Result<i64, String> {
    let fin = sys::seek(fd, 0, abi::SEEK_END);
    if fin < 0 { return Err("no se pudo medir el log".into()); }
    let inicio = core_::compose::inicio_log(fin, lineas, |pos, buf| {
        if sys::seek(fd, pos, abi::SEEK_SET) != pos { return Err("seek del log"); }
        let mut leidos = 0;
        while leidos < buf.len() {
            let n = sys::read(fd, &mut buf[leidos..]);
            if n == -abi::EINTR { continue; }
            if n <= 0 { return Err("lectura incompleta del log"); }
            leidos += n as usize;
        }
        Ok(())
    })?;
    if sys::seek(fd, inicio, abi::SEEK_SET) != inicio { return Err("seek inicial del log".into()); }
    Ok(fin - inicio)
}

fn mostrar_logs(nombre: &str, seguir: bool, tail: Option<usize>) -> Result<u8, String> {
    cargar(nombre)?;
    let rutas = [core_::fichero_log(nombre), format!("{}/stderr", core_::estado(nombre))];
    if !seguir && tail.is_none() {
        // Older containers may not have a stderr file.
        for ruta in &rutas {
            if let Some(d) = leer(ruta) {
                sys::write_all(1, &d).map_err(|_| "no se pudieron escribir los logs")?;
            }
        }
        return Ok(0);
    }
    let mut fds = Vec::new();
    for ruta in &rutas {
        let fd = sys::open(ruta, abi::O_RDONLY);
        if fd == -abi::ENOENT && ruta == &rutas[1] {
            continue;
        }
        if fd < 0 {
            for fd in fds { let _ = sys::close(fd); }
            return Err(format!("{ruta}: {}", errno_str(fd)));
        }
        fds.push(fd as u64);
    }
    let resultado = (|| {
        let mut buf = [0u8; 4096];
        let mut restantes = [0i64; 2];
        if let Some(n) = tail {
            for (i, &fd) in fds.iter().enumerate() { restantes[i] = posicionar_log(fd, n)?; }
        }
        let mut vivo = seguir && pid_vivo(nombre).is_some();
        loop {
            let mut datos = false;
            for (i, &fd) in fds.iter().enumerate() {
                let limite = if seguir { buf.len() } else { restantes[i].min(buf.len() as i64) as usize };
                if limite == 0 { continue; }
                let n = sys::read(fd, &mut buf[..limite]);
                if n == -abi::EINTR { datos = true; continue; }
                if n > 0 {
                    if !seguir { restantes[i] -= n; }
                    sys::write_all(1, &buf[..n as usize]).map_err(|_| "no se pudieron escribir los logs")?;
                    datos = true;
                } else if n < 0 && n != -abi::EINTR {
                    return Err(format!("leyendo logs: {}", errno_str(n)));
                }
            }
            if datos { continue; }
            vivo = vivo && pid_vivo(nombre).is_some();
            if !vivo { break; }
            let _ = sys::sleep_ms(100);
        }
        Ok(0)
    })();
    for fd in fds { let _ = sys::close(fd); }
    resultado
}

fn borrar(args: &[&str]) -> Result<u8, String> {
    let o = opciones(args)?;
    let nombre = nombre_de(&o)?;
    core_::nombre_valido(nombre)?;
    let dir = core_::dir(nombre);
    if !existe(&dir) {
        return Err(format!("no existe el contenedor «{nombre}»"));
    }
    if let Some(pid) = pid_vivo(nombre) {
        if !o.forzar {
            return Err(format!("«{nombre}» tiene en marcha el pid {pid} (usa --forzar)"));
        }
        // Todo el grupo, como `stop`: en SosoFS v12 la raíz queda reservada
        // mientras viva cualquiera de sus procesos y no se puede borrar.
        let grupo = -(pid as i64);
        if sys::kill(grupo, abi::SIGKILL) < 0 {
            let _ = sys::kill(pid as i64, abi::SIGKILL);
        }
        let fin = sys::uptime_ms() + 5000;
        while (sys::kill(grupo, abi::SIGPROBE) >= 0 || pid_vivo(nombre).is_some())
            && sys::uptime_ms() < fin {
            let _ = sys::sleep_ms(20);
        }
    }
    borrar_arbol(&dir);
    for _ in 0..20 {
        if !existe(&dir) { break; }
        let _ = sys::sleep_ms(50);
        borrar_arbol(&dir);
    }
    if existe(&dir) {
        return Err(format!("no se pudo borrar {dir} entero"));
    }
    println!("socker: borrado «{nombre}»");
    Ok(0)
}
