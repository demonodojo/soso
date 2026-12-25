//! C12. El proyecto coordina las operaciones normales de socker. Sólo se
//! administran contenedores con la marca de este fichero, proyecto y servicio.
use super::*;
mod supervisor;
use core_::compose::{Proyecto, Servicio};
use supervisor::{cancelar, estado_salud, guardar_deseo};
use core_::compose::restart::Deseo;
use core_::compose::escalado::{self, Escala};

const AYUDA: &str = "uso: socker compose [-f compose.yaml ...] [-p proyecto] [--profile PERFIL ...] [--env-file ARCHIVO ...] ORDEN
  config [-q|--profiles|--services|--volumes|--images]
                         valida o lista recursos de la configuración
  pull [--policy missing] [servicio ...] instala las imágenes OCI ausentes
  build [servicio ...]   construye o reconstruye las imágenes
  up [-d] [--wait [--wait-timeout SEG]] [--scale SERVICIO=N] [--build] [--force-recreate]
     [--remove-orphans] [servicio ...]
                         arranca, recrea lo que cambió y reconcilia réplicas
  create [--scale SERVICIO=N] [servicio ...] crea contenedores sin arrancarlos
  start [servicio ...]   arranca contenedores ya creados
  ps [-q] [servicio ...] muestra contenedores y PID del proyecto
  wait SERVICIO ...      espera a todas las réplicas y devuelve el primer fallo
  top [servicio ...]     muestra procesos de las réplicas existentes
  port [--index N] [--protocol tcp|udp] servicio PUERTO muestra puerto publicado
  kill [-s SEÑAL] [servicio ...] envía una señal a los grupos seleccionados
  logs [-f] [--tail N|all] [--index N] [--no-log-prefix] [servicio ...] muestra la salida de los servicios (follow: un servicio)
  exec [--index N] servicio CMD ... ejecuta una orden en una réplica
  run [--rm] [--name NOMBRE] [--no-deps] servicio [CMD ...] ejecuta un contenedor temporal en primer plano
  stop [servicio ...]    detiene los servicios sin borrar contenedores
  restart [servicio ...] reinicia los servicios seleccionados
  recover [servicio ...] recupera contenedores autorizados de otro arranque
  rm [servicio ...]      borra sólo contenedores parados
  down [-v|--volumes] [--remove-orphans]
                         detiene y borra sus contenedores; -v elimina volúmenes propios";

pub fn orden(args: &[&str]) -> Result<u8, String> {
    let mut boot_hash = None;
    let mut archivos = Vec::new();
    let mut perfiles_cli = Vec::new();
    let mut archivos_env = Vec::new();
    let mut nombre = None;
    let mut posicion = Vec::new();
    let mut detach = false;
    let mut esperar = false;
    let mut plazo = None;
    let mut consulta_config = None;
    let mut follow = false;
    let mut tail = None;
    let mut sin_prefijo = false;
    let mut missing = false;
    let mut escalas = Vec::new();
    let mut replica_exec = None;
    let mut protocolo = None;
    let mut senal = None;
    let mut borrar_volumenes = false;
    let mut run_rm = false;
    let mut run_name = None;
    let mut no_deps = false;
    let mut forzar = false;
    let mut reconstruir = false;
    let mut huerfanos = false;
    let mut it = args.iter().copied();
    while let Some(arg) = it.next() {
        // After the exec service, every token belongs to the guest command.
        // Never reinterpret guest --help, -f, --profile or -p as Compose flags.
        if matches!(posicion.first(), Some(&"exec" | &"run")) && posicion.len() >= 2 {
            posicion.push(arg);
            posicion.extend(it);
            break;
        }
        match arg {
            "-h" | "--help" | "--ayuda" | "help" => {
                println!("{AYUDA}");
                return Ok(0);
            }
            "-f" | "--follow" if posicion.first() == Some(&"logs") => {
                if follow { return Err("logs -f repetido".into()); }
                follow = true;
            }
            a if posicion.first() == Some(&"logs") && (a == "-n" || a == "--tail" || a.starts_with("--tail=")) => {
                if tail.is_some() { return Err("logs --tail repetido".into()); }
                let v = a.strip_prefix("--tail=").or_else(|| it.next()).ok_or("falta --tail")?;
                tail = Some(match v {
                    "all" => None,
                    _ if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) =>
                        Some(v.parse::<usize>().map_err(|_| "--tail fuera de rango")?),
                    _ => return Err("--tail requiere all o un entero no negativo".into()),
                });
            }
            "--boot-sha256" if boot_hash.is_none() => {
                boot_hash = Some(it.next().ok_or("falta hash de autorización")?);
            }
            "-f" | "--file" => {
                archivos.push(it.next().ok_or("falta la ruta de -f")?);
            }
            a if a.starts_with("--file=") => archivos.push(&a["--file=".len()..]),
            "--no-log-prefix" if posicion.first() == Some(&"logs") && !sin_prefijo => sin_prefijo = true,
            "--policy" if posicion.first() == Some(&"pull") && !missing => {
                if it.next() != Some("missing") { return Err("pull sólo admite --policy missing".into()); }
                missing = true;
            }
            "--policy=missing" if posicion.first() == Some(&"pull") && !missing => missing = true,
            a if (a == "--name" || a.starts_with("--name=")) && posicion.first() == Some(&"run") && run_name.is_none() => {
                let name = a.strip_prefix("--name=").or_else(|| it.next()).ok_or("falta --name")?;
                core_::nombre_valido(name)?;
                run_name = Some(name);
            }
            "--rm" if posicion.first() == Some(&"run") && !run_rm => run_rm = true,
            "--no-deps" if posicion.first() == Some(&"run") && !no_deps => no_deps = true,
            "--scale" => escalas.push(Escala::parse(it.next().ok_or("falta SERVICIO=N de --scale")?)?),
            a if a.starts_with("--scale=") => escalas.push(Escala::parse(&a["--scale=".len()..])?),
            "--index" if replica_exec.is_none() => {
                let v = it.next().ok_or("falta --index")?;
                let n = v.parse::<u32>().map_err(|_| "--index no válido")?;
                if !(1..=escalado::MAX_REPLICAS).contains(&n) { return Err("--index fuera de rango".into()); }
                replica_exec = Some(n);
            }
            a if a.starts_with("--index=") && replica_exec.is_none() => {
                let n = a["--index=".len()..].parse::<u32>().map_err(|_| "--index no válido")?;
                if !(1..=escalado::MAX_REPLICAS).contains(&n) { return Err("--index fuera de rango".into()); }
                replica_exec = Some(n);
            }
            "--protocol" if protocolo.is_none() => protocolo = Some(it.next().ok_or("falta --protocol")?),
            a if a.starts_with("--protocol=") && protocolo.is_none() => protocolo = Some(&a["--protocol=".len()..]),
            "-s" | "--signal" if senal.is_none() => senal = Some(it.next().ok_or("falta señal")?),
            a if a.starts_with("--signal=") && senal.is_none() => senal = Some(&a["--signal=".len()..]),
            "-v" | "--volumes" if posicion.first() == Some(&"down") && !borrar_volumenes => borrar_volumenes = true,
            "--force-recreate" if posicion.first() == Some(&"up") && !forzar => forzar = true,
            "--build" if posicion.first() == Some(&"up") && !reconstruir => reconstruir = true,
            "--remove-orphans" if matches!(posicion.first(), Some(&"up" | &"down")) && !huerfanos => huerfanos = true,
            "--env-file" => archivos_env.push(it.next().ok_or("falta la ruta de --env-file")?),
            a if a.starts_with("--env-file=") => archivos_env.push(&a["--env-file=".len()..]),
            "--profile" => perfiles_cli.push(it.next().ok_or("falta el nombre de --profile")?),
            a if a.starts_with("--profile=") => perfiles_cli.push(&a["--profile=".len()..]),
            "-p" | "--project-name" if nombre.is_none() => {
                nombre = Some(it.next().ok_or("falta el nombre de -p")?)
            }
            a if a.starts_with("--project-name=") && nombre.is_none() => nombre = Some(&a["--project-name=".len()..]),
            "-d" | "--detach" if !detach => detach = true,
            "--wait" if posicion.first() == Some(&"up") && !esperar => esperar = true,
            a if (a == "--wait-timeout" || a.starts_with("--wait-timeout="))
                && posicion.first() == Some(&"up") && plazo.is_none() => {
                let v = a.strip_prefix("--wait-timeout=").or_else(|| it.next()).ok_or("falta --wait-timeout")?;
                plazo = Some(v.parse::<i64>().ok().filter(|n| (1..=86400).contains(n))
                    .ok_or("--wait-timeout requiere entre 1 y 86400 segundos")?);
            }
            a @ ("-q" | "--quiet" | "--profiles" | "--services" | "--volumes" | "--images") if consulta_config.is_none() => {
                consulta_config = Some(a);
            }
            a if a.starts_with('-') => return Err(format!("opción desconocida o repetida «{a}»")),
            a => posicion.push(a),
        }
    }
    let accion = match posicion.as_slice() {
        [a @ ("config" | "down")] => *a,
        [a @ ("up" | "pull" | "build" | "create" | "start" | "ps" | "logs" | "stop" | "restart" | "recover" | "rm" | "top" | "kill"), ..] => *a,
        ["wait", _, ..] => "wait",
        ["port", _, _] => "port",
        ["exec", _, _, ..] => "exec",
        ["run", _, ..] => "run",
        [a @ ("__vigilar" | "__arrancar"), _, _, ..] => *a,
        _ => return Err(AYUDA.into()),
    };
    if !escalas.is_empty() && !matches!(accion, "up" | "create") {
        return Err("--scale sólo se admite con up o create".into());
    }
    if replica_exec.is_some() && !matches!(accion, "exec" | "port" | "logs") { return Err("--index sólo se admite con exec, logs o port".into()); }
    if protocolo.is_some() && accion != "port" { return Err("--protocol sólo se admite con port".into()); }
    if senal.is_some() && accion != "kill" { return Err("--signal sólo se admite con kill".into()); }
    if borrar_volumenes && accion != "down" { return Err("-v sólo se admite con down".into()); }
    let senal = if accion == "kill" { parsear_senal(senal.unwrap_or("KILL"))? } else { 0 };
    if accion == "logs" && replica_exec.is_some() && posicion.len() != 2 {
        return Err("logs --index requiere exactamente un servicio".into());
    }
    if follow && (accion != "logs" || posicion.len() != 2) {
        return Err("logs -f requiere exactamente un servicio".into());
    }
    if plazo.is_some() && !esperar { return Err("--wait-timeout requiere --wait".into()); }
    if detach && accion != "up" {
        return Err("-d sólo se admite con up".into());
    }
    if consulta_config.is_some() && accion != "config"
        && !(accion == "ps" && matches!(consulta_config, Some("-q" | "--quiet"))) {
        return Err("opción de consulta no admitida con esta orden".into());
    }
    if boot_hash.is_some() && (!matches!(accion, "recover" | "__arrancar" | "__vigilar")
        || archivos.len() != 1 || !archivos_env.is_empty() || !perfiles_cli.is_empty()
        || (accion == "recover" && (nombre.is_some() || posicion.len() != 1))) {
        return Err("recuperación automática requiere un proyecto autónomo".into());
    }
    let mut rutas = Vec::new();
    if archivos.is_empty() {
        rutas.push(buscar_compose()?);
    } else {
        for archivo in archivos {
            if archivo.is_empty() || archivo == "-" {
                return Err("-f requiere un archivo; stdin aún no soportado".into());
            }
            rutas.push(ruta_absoluta(archivo)?);
        }
    }
    if rutas.iter().any(|ruta| ruta.contains(['\n', '\r', '\0', '\t'])) {
        return Err("ruta del proyecto no válida".into());
    }
    // Preserve the v1 ownership marker for a single file; ordered multi-file
    // projects use a tab-delimited identity with no ambiguous path characters.
    let identidad = rutas.join("\t");
    let ruta = &rutas[0];
    let padre = ruta.rsplit_once('/').unwrap().0;
    let dir = if padre.is_empty() { "/" } else { padre };
    let base = dir
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("socker");
    let mut documentos = Vec::new();
    for ruta in &rutas {
        let bytes = leer(ruta).ok_or_else(|| format!("no se pudo leer {ruta}"))?;
        if let Some(expected) = boot_hash {
            use sha2::{Digest, Sha256};
            if format!("{:x}", Sha256::digest(&bytes)) != expected {
                return Err("Compose: YAML de arranque no autorizado".into());
            }
        }
        let texto = String::from_utf8(bytes).map_err(|_| format!("{ruta}: el YAML debe ser UTF-8"))?;
        documentos.push(texto);
    }
    let textos: Vec<&str> = documentos.iter().map(String::as_str).collect();
    // Explicit --env-file paths are relative to the invocation directory,
    // not to the first Compose file. Keep their absolute paths for supervision.
    let mut dotenv_rutas = Vec::new();
    for archivo in archivos_env {
        if archivo.is_empty() || archivo == "-" {
            return Err("--env-file requiere un archivo; stdin no soportado".into());
        }
        let ruta = ruta_absoluta(archivo)?;
        if ruta.contains(['\n', '\r', '\0', '\t']) {
            return Err("ruta --env-file no válida".into());
        }
        dotenv_rutas.push(ruta);
    }
    let mut dotenv = String::new();
    if boot_hash.is_some() {
        // Ambient files are outside the approved digest.
    } else if dotenv_rutas.is_empty() {
        if let Some(texto) = leer_env_file(dir, ".env")? {
            dotenv = texto;
        }
    } else {
        for ruta in &dotenv_rutas {
            let texto = leer_env_file(dir, ruta)?
                .ok_or_else(|| format!("--env-file: no existe {ruta}"))?;
            if dotenv.len().saturating_add(texto.len()).saturating_add(1) > 1024 * 1024 {
                return Err("archivos --env-file superan 1 MiB en total".into());
            }
            dotenv.push_str(&texto);
            dotenv.push('\n');
        }
    }
    let dotenv = dotenv.as_str();
    let mut entorno = alloc::vec![0u8; 1024];
    let mut n = sys::getenv("", &mut entorno);
    if n > entorno.len() as i64 {
        entorno.resize(n as usize, 0);
        n = sys::getenv("", &mut entorno);
    }
    if n < 0 || n as usize > entorno.len() {
        return Err(format!("no se pudo leer el entorno: {}", errno_str(n)));
    }
    let entorno =
        core::str::from_utf8(&entorno[..n as usize]).map_err(|_| "entorno no es UTF-8")?;
    let entorno = if boot_hash.is_some() { "" } else { entorno };
    let perfiles_default;
    let perfiles = if consulta_config == Some("--profiles") {
        alloc::vec!["*"]
    } else if perfiles_cli.is_empty() {
        perfiles_default = core_::compose::perfiles_entorno(dotenv, entorno)?;
        perfiles_default.iter().map(String::as_str).collect::<Vec<_>>()
    } else {
        perfiles_cli
    };
    let objetivos: &[&str] = match accion {
        "up" | "pull" | "build" | "create" | "start" | "ps" | "logs" | "stop" | "restart" | "recover" | "rm" | "top" | "kill" | "wait" => &posicion[1..],
        "exec" | "port" | "run" => &posicion[1..2],
        "__vigilar" | "__arrancar" => &posicion[3..],
        _ => &[],
    };
    let seleccion = if no_deps {
        core_::compose::Seleccion::Solo(posicion[1])
    } else {
        core_::compose::Seleccion::ConDependencias(objetivos)
    };
    let mut p = core_::compose::parsear_seleccion(
        &textos, base, nombre, dotenv, entorno, &perfiles, seleccion,
        |archivo| if boot_hash.is_some() { Err("env_file no autorizado al arrancar".into()) }
            else { leer_env_file(dir, archivo) },
    ).map_err(|e| format!("{ruta}: {e}"))?;
    if boot_hash.is_some() && p.servicios.iter().any(|s| s.build.is_some()
        || s.imagen != "minima" || s.comando.is_empty() || !s.archivos_ro.is_empty()
        || !s.binds.is_empty() || s.red != Red::Propia) {
        return Err("arranque automático requiere minima, comando explícito y red privada sin exportaciones".into());
    }
    for s in &mut p.servicios {
        for (src, _) in &mut s.archivos_ro {
            *src = format!("{dir}/{src}");
        }
        if matches!(accion, "config" | "up" | "create" | "run" | "start" | "restart" | "recover" | "__arrancar" | "__vigilar") {
            for b in &s.binds { validar_exportacion(&b.origen, false)?; }
            for (src, _) in &s.archivos_ro { validar_exportacion(src, true)?; }
        }
    }
    // Services of an inactive profile are not orphans, so compare with the
    // complete model and never with the current selection.
    let modelo = if huerfanos {
        Some(core_::compose::parsear_seleccion(&textos, base, nombre, dotenv, entorno, &["*"],
            core_::compose::Seleccion::ConDependencias(&[]), |archivo| leer_env_file(dir, archivo))
            .map_err(|e| format!("--remove-orphans: {ruta}: {e}"))?)
    } else { None };
    let deseadas = if (accion == "run" && !no_deps) || matches!(accion, "up" | "create" | "config") {
        escalado::materializar(&p, &escalas)?
    } else { Vec::new() };
    let app = Aplicacion {
        boot_hash,
        proyecto: &p,
        deseadas: &deseadas,
        escalas: &escalas,
        rutas: &rutas,
        dotenv_rutas: &dotenv_rutas,
        identidad: &identidad,
        entorno,
        perfiles: &perfiles,
        objetivos,
        dir,
        forzar,
        reconstruir: reconstruir || accion == "build",
        modelo: modelo.as_ref(),
    };
    match accion {
        "__vigilar" | "__arrancar" => app.vigilar(posicion[1], posicion[2], accion == "__arrancar")?,
        "config" => app.config_consulta(consulta_config),
        "pull" => app.descargar_ausentes()?,
        "ps" | "logs" => app.mostrar(accion, objetivos, follow, consulta_config.is_some(), replica_exec, sin_prefijo, tail.flatten())?,
        "top" => app.top()?,
        // Never hold the mutation lock while a supervisor may need it to retry.
        "wait" => {
            let instancias = app.existentes(false)?;
            let mut seleccion = Vec::new();
            for nombre in objetivos {
                let antes = seleccion.len();
                seleccion.extend(instancias.iter().filter(|s| s.nombre == *nombre));
                if seleccion.len() == antes {
                    return Err(format!("wait: {nombre} sin réplicas creadas"));
                }
            }
            let mut codigo = 0;
            for servicio in seleccion {
                let salida = app.esperar_terminacion(servicio, None)?;
                if codigo == 0 { codigo = salida; }
            }
            return Ok(codigo);
        }
        "run" => return app.run_temporal(posicion[1], &posicion[2..], no_deps, run_rm, run_name),
        "port" => {
            let puerto = posicion[2].parse::<u16>().ok().filter(|n| *n > 0).ok_or("puerto no válido")?;
            app.port(posicion[1], replica_exec.unwrap_or(1), protocolo.unwrap_or("tcp"), puerto)?;
        }
        "exec" => {
            let servicio = app.existentes(false)?.into_iter()
                .find(|s| s.nombre == posicion[1] && s.replica == replica_exec.unwrap_or(1))
                .ok_or("réplica no creada")?;
            if !app.propio(&servicio, false)? { return Err("servicio no creado".into()); }
            let mut args = alloc::vec![servicio.contenedor.as_str()];
            args.extend_from_slice(&posicion[2..]);
            return exec_cmd(&args);
        }
        _ => {
            // Evita dos up simultáneos sobre los mismos nombres. El cierre
            // del descriptor (también al morir el proceso) suelta el cerrojo.
            mkdir_p("/var")?;
            let fd = sys::open("/var/socker-compose.lock", abi::O_WRONLY | abi::O_CREAT);
            if fd < 0 {
                return Err(format!("cerrojo: {}", errno_str(fd)));
            }
            let rc = sys::flock(fd as u64, abi::LOCK_EX);
            let resultado = if rc < 0 {
                Err(format!("no se pudo bloquear Compose: {}", errno_str(rc)))
            } else {
                app.aplicar(accion, senal, borrar_volumenes)
            };
            let _ = sys::close(fd as u64);
            resultado?;
            if esperar { app.esperar_disponibilidad(plazo.unwrap_or(60))?; }
        }
    }
    Ok(0)
}

// Early diagnostics only. The kernel repeats the walk and pins the
// complete source chain under its filesystem lock at spawn time.
fn validar_exportacion(src: &str, file: bool) -> Result<(), String> {
    let root = if file { "/var/socker-projects/" } else { "/var/socker-bind/" };
    if !src.starts_with(root) || src.len() > 256 || src.trim() != src
        || src.contains(['\0', '\r', '\n', '\t', '|', ':'])
        || src[1..].split('/').any(|p| matches!(p, "" | "." | ".." | ".socker-ocultos" | "@v12")) {
        return Err(format!("Compose requiere un origen exportado bajo {root}"));
    }
    let mut st = abi::Stat::default();
    for (i, _) in src.match_indices('/').skip(1) {
        if sys::lstat(&src[..i], &mut st) < 0 || st.file_type != abi::FT_DIR {
            return Err("directorio de exportación ausente o indirecto".into());
        }
    }
    let required = if file { abi::FT_FILE } else { abi::FT_DIR };
    if sys::lstat(src, &mut st) < 0 || st.file_type != required {
        return Err("origen de exportación ausente o de tipo incorrecto".into());
    }
    Ok(())
}

fn parsear_senal(s: &str) -> Result<u64, String> {
    let texto = s.strip_prefix("SIG").unwrap_or(s);
    match texto {
        "KILL" | "9" => Ok(abi::SIGKILL),
        "TERM" | "15" => Ok(abi::SIGTERM),
        "INT" | "2" => Ok(abi::SIGINT),
        "HUP" | "1" => Ok(abi::SIGHUP),
        "QUIT" | "3" => Ok(abi::SIGQUIT),
        "USR1" | "10" => Ok(abi::SIGUSR1),
        "USR2" | "12" => Ok(abi::SIGUSR2),
        "STOP" | "19" => Ok(abi::SIGSTOP),
        "CONT" | "18" => Ok(abi::SIGCONT),
        _ => Err("señal no admitida".into()),
    }
}

/// Read only the explicitly requested service environment file with the
/// caller's filesystem permissions. No host paths are mounted in containers.
fn leer_env_file(dir: &str, archivo: &str) -> Result<Option<String>, String> {
    let ruta = if archivo.starts_with('/') {
        ruta_absoluta(archivo)?
    } else {
        ruta_absoluta(&format!("{dir}/{archivo}"))?
    };
    let mut st = abi::Stat::default();
    let rc = sys::stat(&ruta, &mut st);
    if rc == -abi::ENOENT {
        return Ok(None);
    }
    if rc < 0 || st.file_type != abi::FT_FILE {
        return Err(format!("env_file: no se pudo leer un archivo regular en {ruta}"));
    }
    let bytes = leer_limitado(&ruta, 1024 * 1024)
        .ok_or_else(|| format!("env_file: no se pudo leer {ruta} o supera 1 MiB"))?;
    String::from_utf8(bytes).map(Some).map_err(|_| format!("env_file: {ruta} no es UTF-8"))
}

/// Busca primero en el directorio actual y luego en cada padre.
fn buscar_compose() -> Result<String, String> {
    let mut dir = ruta_absoluta(".")?;
    loop {
        for fichero in ["compose.yaml", "compose.yml", "docker-compose.yaml", "docker-compose.yml"] {
            let ruta = format!("{}/{}", dir.trim_end_matches('/'), fichero);
            if existe(&ruta) {
                // No ocultar un fichero prioritario inaccesible o inválido.
                return Ok(ruta);
            }
        }
        if dir == "/" {
            break;
        }
        let padre = dir.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        dir = if padre.is_empty() { "/".into() } else { padre.into() };
    }
    Err("no se encontró compose.yaml, compose.yml ni docker-compose.yaml/yml (usa -f)".into())
}

struct Aplicacion<'a> {
    boot_hash: Option<&'a str>,
    proyecto: &'a Proyecto,
    deseadas: &'a [Servicio],
    escalas: &'a [Escala],
    rutas: &'a [String],
    dotenv_rutas: &'a [String],
    identidad: &'a str,
    entorno: &'a str,
    perfiles: &'a [&'a str],
    objetivos: &'a [&'a str],
    dir: &'a str,
    forzar: bool,
    /// Rebuild existing images too: `build` and `up --build`.
    reconstruir: bool,
    /// Every service of every profile, only with --remove-orphans.
    modelo: Option<&'a Proyecto>,
}

fn marca(s: &Servicio) -> String {
    format!("{}/compose", core_::estado(&s.contenedor))
}

impl Aplicacion<'_> {
    fn config_consulta(&self, consulta: Option<&str>) {
        match consulta {
            Some("-q" | "--quiet") => (),
            Some("--profiles") => {
                for perfil in &self.proyecto.perfiles { println!("{perfil}"); }
            }
            Some("--services") => {
                for s in &self.proyecto.servicios { println!("{}", s.nombre); }
            }
            Some("--volumes") => {
                for v in &self.proyecto.volumenes { println!("{}", v.clave); }
            }
            Some("--images") => {
                let mut vistas = Vec::new();
                for s in &self.proyecto.servicios {
                    if !vistas.contains(&s.imagen.as_str()) {
                        vistas.push(s.imagen.as_str());
                        println!("{}", s.imagen);
                    }
                }
            }
            _ => self.config(),
        }
    }

    fn config(&self) {
        println!("proyecto {}", self.proyecto.nombre);
        for v in &self.proyecto.volumenes {
            let tipo = if v.externo { "externo" } else { "gestionado" };
            println!("volumen {} -> {} ({tipo})", v.clave, v.nombre);
        }
        for s in &self.proyecto.servicios {
            println!(
                "{} -> {}  imagen={} red={}",
                s.nombre,
                s.contenedor,
                s.imagen,
                s.red.como_texto()
            );
            if !s.redes.is_empty() {
                println!("  networks {}", s.redes.join(", "));
            }
            if let Some(n) = s.replicas {
                println!("  replicas {n}");
            }
            if s.reiniciar {
                println!("  restart {}", s.politica.texto());
            }
            if let Some(h) = &s.salud {
                println!(
                    "  healthcheck cada {} ms, plazo {} ms, {} intentos",
                    h.intervalo, h.timeout, h.intentos
                );
            }
            if let Some(b) = &s.build {
                println!("  build {}/{}", b.contexto, b.fichero);
            }
            for (protocolo, lista) in [("tcp", &s.tcp), ("udp", &s.udp)] {
                for (host, cont) in lista {
                    println!("  {host}:{cont}/{protocolo}");
                }
            }
            for b in &s.binds { println!("  bind {}:ro", b.destino); }
            for (_, dest) in &s.archivos_ro { println!("  file {dest}:ro"); }
            for (vol, ruta) in &s.volumenes {
                let modo = if s.volumenes_ro.contains(vol) { ":ro" } else { "" };
                println!("  {vol}:{ruta}{modo}");
            }
            if !s.depende.is_empty() {
                println!("  depende de {}", s.depende.join(", "));
            }
        }
    }

    fn propietario(&self, s: &Servicio) -> String {
        format!(
            "SOCKER-COMPOSE v1\n{}\n{}\n{}\n",
            self.identidad, self.proyecto.nombre, s.nombre
        )
    }

    // La marca de propiedad no cambia al editar el YAML. Se compara aparte
    // la configuración efectiva para evitar arrancar con opciones obsoletas.
    fn registro(&self, s: &Servicio) -> String {
        let mut huella = 0xcbf29ce484222325u64;
        let debug = format!("{s:?}");
        let debug = debug.strip_suffix(", v12_mounts: [] }").map(|v| format!("{v} }}")).unwrap_or(debug);
        let debug = debug.strip_suffix(", v12_storage: None }").map(|v| format!("{v} }}")).unwrap_or(debug);
        // container_name explicitness only affects planning, never launch.
        let debug = debug.rsplit_once(", nombre_explicito: ").map(|(v, _)| format!("{v} }}")).unwrap_or(debug);
        let debug = debug.strip_suffix(", entrypoint: None }").map(|v| format!("{v} }}")).unwrap_or(debug);
        let debug = debug.strip_suffix(", archivos_ro: [] }").map(|v| format!("{v} }}")).unwrap_or(debug);
        let debug = debug.strip_suffix(", binds: [] }").map(|v| format!("{v} }}")).unwrap_or(debug);
        let debug = debug.strip_suffix(", esperar_exito: [] }").map(|v| format!("{v} }}")).unwrap_or(debug);
        let debug = debug.strip_suffix(", replica: 1 }").map(|v| format!("{v} }}")).unwrap_or(debug);
        let debug = debug.strip_suffix(", replicas: None }").map(|v| format!("{v} }}")).unwrap_or(debug);
        let debug = debug.strip_suffix(", entorno_unset: [] }").map(|v| format!("{v} }}")).unwrap_or(debug);
        let debug = debug.strip_suffix(", volumenes_ro: [] }").map(|v| format!("{v} }}")).unwrap_or(debug);
        // Preserve the fingerprint of legacy no/always services; the new
        // policy field is last and other policies must change the fingerprint.
        let debug = match s.politica {
            core_::compose::restart::Politica::No => debug.strip_suffix(", politica: No }").map(|v| format!("{v} }}")).unwrap_or(debug),
            core_::compose::restart::Politica::Always => debug.strip_suffix(", politica: Always }").map(|v| format!("{v} }}")).unwrap_or(debug),
            _ => debug,
        };
        for b in debug.bytes() {
            huella = (huella ^ b as u64).wrapping_mul(0x100000001b3);
        }
        // Driver settings are effective configuration, not planning metadata.
        // Hash them explicitly because the legacy debug projection omits
        // fields following nombre_explicito.
        if let Some(storage)=s.v12_storage {
            for b in format!("\nv12_storage={}",core_::format_v12_storage(storage)).bytes() {
                huella=(huella ^ b as u64).wrapping_mul(0x100000001b3);
            }
        }
        for mount in &s.v12_mounts {
            for b in format!("\nv12_mount={mount}").bytes() {
                huella=(huella ^ b as u64).wrapping_mul(0x100000001b3);
            }
        }
        format!("{}{huella:016x}\n", self.propietario(s))
    }

    fn propio(&self, s: &Servicio, comprobar_config: bool) -> Result<bool, String> {
        let nombre = &s.contenedor;
        if !existe(&core_::dir(nombre)) {
            return Ok(false);
        }
        let bytes = leer(&marca(s)).unwrap_or_default();
        if !bytes.starts_with(self.propietario(s).as_bytes()) {
            return Err(format!(
                "«{nombre}» ya existe y no pertenece a este servicio"
            ));
        }
        if comprobar_config && bytes != self.registro(s).as_bytes() {
            return Err(format!(
                "cambió la configuración de «{}», ejecuta up para recrear sus contenedores",
                s.nombre
            ));
        }
        cargar(nombre)?;
        Ok(true)
    }

    /// `up` replaces a container whose effective configuration or image changed. With
    /// explicit targets, --force-recreate leaves their dependencies alone.
    fn recrear(&self, s: &Servicio) -> Result<bool, String> {
        if s.imagen != "minima" {
            let imagen = normalizar_imagen(&s.imagen)?;
            if cargar(&s.contenedor)?.capas.last() != Some(&imagen) { return Ok(true); }
        }
        Ok((self.forzar && (self.objetivos.is_empty() || self.objetivos.contains(&s.nombre.as_str())))
            || leer(&marca(s)).as_deref() != Some(self.registro(s).as_bytes()))
    }

    /// Containers of this file set and project without a service in the model.
    /// The exact ownership marker decides, never the container name.
    fn retirar_huerfanos(&self) -> Result<(), String> {
        let Some(modelo) = self.modelo else { return Ok(()); };
        let Some(plantilla) = modelo.servicios.first() else { return Ok(()); };
        for contenedor in listar_dir(core_::DIR_CONTENEDORES) {
            let mut s = plantilla.clone();
            s.contenedor = contenedor;
            let Some(texto) = leer(&marca(&s)).and_then(|b| String::from_utf8(b).ok()) else { continue };
            let Some(servicio) = escalado::servicio_marcado(&texto, self.identidad, &self.proyecto.nombre) else { continue };
            if !escalado::es_huerfano(modelo, servicio, &s.contenedor) { continue; }
            s.nombre = servicio.into();
            if self.propio(&s, false)? {
                detener(&s)?;
                borrar(&[&s.contenedor])?;
            }
        }
        Ok(())
    }

    /// Inspect only canonical names and exact ownership markers. Never
    /// derive authority to stop/remove a container from a name prefix.
    fn existentes(&self, incluir_ausentes: bool) -> Result<Vec<Servicio>, String> {
        let nombres = listar_dir(core_::DIR_CONTENEDORES);
        let mut salida = Vec::new();
        for plantilla in &self.proyecto.servicios {
            let mut instancias = Vec::new();
            for nombre in &nombres {
                let Some(i) = escalado::indice(&plantilla.contenedor, nombre) else { continue; };
                // Custom container_name cannot have additional replicas.
                if i > 1 && (plantilla.nombre_explicito || plantilla.contenedor != format!("{}-{}", self.proyecto.nombre, plantilla.nombre)) {
                    continue;
                }
                let mut s = plantilla.clone();
                s.contenedor = nombre.clone();
                s.replica = i;
                s.replicas = None;
                let bytes = leer(&marca(&s)).unwrap_or_default();
                if bytes.starts_with(self.propietario(&s).as_bytes()) {
                    self.propio(&s, false)?;
                    instancias.push(s);
                } else if i == 1 && incluir_ausentes {
                    // Preserve the legacy error for an occupied base name.
                    self.propio(&s, false)?;
                }
            }
            if incluir_ausentes && instancias.is_empty() {
                let mut s = plantilla.clone();
                s.replicas = None;
                instancias.push(s);
            }
            instancias.sort_by_key(|s| s.replica);
            salida.extend(instancias);
        }
        Ok(salida)
    }

    // Check all replicas on the same pass, after releasing the mutation
    // lock. Supervisors remain free to restart a transiently failed seed.
    fn esperar_disponibilidad(&self, segundos: i64) -> Result<(), String> {
        let fin = sys::uptime_ms() + segundos * 1000;
        loop {
            let mut listo = true;
            for s in self.deseadas {
                if !self.propio(s, true)? { return Err(format!("{} desapareció", s.contenedor)); }
                if self.deseadas.iter().any(|d| d.esperar_exito.contains(&s.nombre)) {
                    if self.esperar_terminacion(s, Some(fin))? != 0 {
                        return Err(format!("{} terminó con error", s.contenedor));
                    }
                } else if let Some(pid) = grupo_vivo(s)? {
                    if s.salud.is_some() { listo &= estado_salud(s, pid) == "healthy"; }
                } else if !s.reiniciar {
                    return Err(format!("{} no está en marcha", s.contenedor));
                } else {
                    listo = false;
                }
            }
            if listo { return Ok(()); }
            if sys::uptime_ms() >= fin { return Err("up --wait: plazo agotado".into()); }
            sys::sleep_ms(100);
        }
    }

    fn descargar_ausentes(&self) -> Result<(), String> {
        let mut pendientes = Vec::new();
        for s in &self.proyecto.servicios {
            if !self.objetivos.is_empty() && !self.objetivos.contains(&s.nombre.as_str()) { continue; }
            if s.build.is_some() {
                return Err(format!("{}: usa compose build para imágenes construibles", s.nombre));
            }
            if s.imagen == "minima" || es_dir(&normalizar_imagen(&s.imagen)?) { continue; }
            let canonical = core_::image_ref::ImageRef::parse(&s.imagen)?.canonical();
            if !pendientes.contains(&canonical) { pendientes.push(canonical); }
        }
        if pendientes.is_empty() { return Ok(()); }
        for referencia in pendientes {
            registry::pull(&referencia)?;
        }
        Ok(())
    }

    fn mostrar(&self, accion: &str, filtro: &[&str], follow: bool, quiet: bool, indice: Option<u32>, sin_prefijo: bool, tail: Option<usize>) -> Result<(), String> {
        let mut encontrado = false;
        if accion == "ps" && !quiet {
            println!("SERVICIO  CONTENEDOR  ESTADO");
        }
        let mut existentes = self.existentes(indice.is_none())?;
        if let Some(i) = indice { existentes.retain(|s| s.replica == i); }
        if follow && existentes.iter().filter(|s| filtro.contains(&s.nombre.as_str())).count() != 1 {
            return Err("logs -f sólo soporta un servicio de una réplica".into());
        }
        for s in &existentes {
            if !filtro.is_empty() && !filtro.contains(&s.nombre.as_str()) {
                continue;
            }
            encontrado = true;
            let existe = self.propio(s, false)?;
            if quiet {
                if existe { println!("{}", s.contenedor); }
                continue;
            }
            if accion == "logs" {
                if existe {
                    if !sin_prefijo { println!("--- {} ---", s.nombre); }
                    mostrar_logs(&s.contenedor, follow, tail)?;
                }
            } else {
                let estado = if !existe {
                    String::from("sin crear")
                } else if let Some(pid) = grupo_vivo(s)? {
                    if s.salud.is_some() {
                        format!("en marcha ({pid}) {}", estado_salud(s, pid))
                    } else {
                        format!("en marcha ({pid})")
                    }
                } else {
                    String::from("parado")
                };
                println!("{}  {}  {estado}", s.nombre, s.contenedor);
            }
        }
        if !encontrado {
            return Err("servicio desconocido".into());
        }
        Ok(())
    }

    fn port(&self, servicio: &str, replica: u32, protocolo: &str, puerto: u16) -> Result<(), String> {
        let s = self.existentes(false)?.into_iter().find(|s| s.nombre == servicio && s.replica == replica)
            .ok_or("réplica no creada")?;
        self.propio(&s, false)?;
        let m = cargar(&s.contenedor)?;
        let lista = match protocolo {
            "tcp" => &m.publicar,
            "udp" => &m.publicar_udp,
            _ => return Err("--protocol requiere tcp o udp".into()),
        };
        let host = lista.iter().find(|(_, cont)| *cont == puerto).ok_or("puerto no publicado")?.0;
        println!("0.0.0.0:{host}");
        Ok(())
    }

    fn top(&self) -> Result<(), String> {
        let instancias = self.existentes(false)?;
        for s in instancias.iter().filter(|s| self.objetivos.is_empty() || self.objetivos.contains(&s.nombre.as_str())) {
            self.propio(s, false)?;
            println!("--- {} ---", s.contenedor);
            ps_cmd(&[&s.contenedor])?;
        }
        Ok(())
    }

    /// Check all managed volumes before removing any service. External volumes
    /// and volumes belonging to another project are never deleted.
    fn volumenes_para_borrar(&self, servicios: &[&Servicio]) -> Result<Vec<String>, String> {
        let mut salida = Vec::new();
        for v in &self.proyecto.volumenes {
            if v.externo || !existe(&core_::volumen(&v.nombre)) { continue; }
            let marca = format!("{}/compose", core_::volumen(&v.nombre));
            if !es_dir(&core_::datos_volumen(&v.nombre))
                || leer(&marca).as_deref() != Some(self.proyecto.nombre.as_bytes()) {
                return Err(format!("volumen «{}» sin propiedad del proyecto", v.nombre));
            }
            for cont in listar_dir(core_::DIR_CONTENEDORES) {
                if !existe(&core_::manifiesto(&cont)) { continue; }
                let m = cargar(&cont)?;
                if m.volumenes.iter().any(|(n, _)| n == &v.nombre)
                    && !servicios.iter().any(|s| s.contenedor == cont) {
                    return Err(format!("volumen «{}» conectado a un contenedor fuera de down", v.nombre));
                }
            }
            salida.push(v.nombre.clone());
        }
        Ok(salida)
    }

    fn construir(&self, solo_objetivos: bool) -> Result<(), String> {
        let mut hechas: Vec<(&str, String)> = Vec::new();
        for s in &self.proyecto.servicios {
            let Some(b) = &s.build else { continue };
            // build names its targets; up needs the images of dependencies too.
            if solo_objetivos && !self.objetivos.is_empty() && !self.objetivos.contains(&s.nombre.as_str()) { continue; }
            let contexto = if b.contexto.starts_with('/') {
                ruta_absoluta(&b.contexto)?
            } else {
                ruta_absoluta(&format!("{}/{}", self.dir, b.contexto))?
            };
            let dir = directorio_imagen(&s.imagen)?;
            let origen = format!("{dir}/compose");
            let receta = format!("{contexto}\n{}\n", b.fichero);
            // Services sharing one image and recipe build it once.
            if hechas.iter().any(|(i, r)| *i == s.imagen && *r == receta) { continue; }
            hechas.push((&s.imagen, receta.clone()));
            if existe(&dir) {
                if leer(&origen).as_deref() != Some(receta.as_bytes())
                    || !es_dir(&normalizar_imagen(&s.imagen)?)
                {
                    return Err(format!(
                        "«{}» ya existe con otro origen, elige otra etiqueta en image",
                        s.imagen
                    ));
                }
                if !self.reconstruir {
                    println!("{}: se reutiliza la imagen «{}»", s.nombre, s.imagen);
                    continue;
                }
            }
            construir_imagen(
                &["-t", &s.imagen, "-f", &b.fichero, &contexto],
                Some(&receta),
            )?;
        }
        Ok(())
    }

    fn preparar(&self) -> Result<(), String> {
        for v in &self.proyecto.volumenes {
            let datos = core_::datos_volumen(&v.nombre);
            if !es_dir(&datos) && (v.externo || existe(&core_::volumen(&v.nombre))) {
                return Err(format!("el volumen «{}» no está disponible", v.nombre));
            }
            if !v.externo && es_dir(&datos) {
                let marca = format!("{}/compose", core_::volumen(&v.nombre));
                if leer(&marca).as_deref() != Some(self.proyecto.nombre.as_bytes()) {
                    return Err(format!(
                        "el volumen «{}» pertenece a otro origen, usa external para compartirlo",
                        v.nombre
                    ));
                }
            }
        }
        self.construir(false)?;
        for s in &self.proyecto.servicios {
            if s.imagen != "minima" && !es_dir(&normalizar_imagen(&s.imagen)?) {
                return Err(format!(
                    "{}: no existe la imagen local «{}»",
                    s.nombre, s.imagen
                ));
            }
        }
        for v in &self.proyecto.volumenes {
            if !v.externo && !es_dir(&core_::datos_volumen(&v.nombre)) {
                volumen_cmd(&["crear", &v.nombre])?;
                let marca = format!("{}/compose", core_::volumen(&v.nombre));
                escribir(&marca, self.proyecto.nombre.as_bytes())?;
            }
        }
        Ok(())
    }

    fn crear_raiz(&self, s: &Servicio) -> Result<(), String> {
        let (base, capas) = if s.imagen == "minima" {
            (Base::Minima, Vec::new())
        } else {
            (Base::Vacia, alloc::vec![normalizar_imagen(&s.imagen)?])
        };
        crear_topes(
            &s.contenedor,
            base,
            s.mem_mib,
            s.cpu_pct,
            s.disco_mib,
            [0; 4],
            capas,
            s.volumenes.clone(),
            &s.volumenes_ro,
            &s.v12_mounts,
            s.v12_storage,
            &[],
            s.red,
            s.tcp.clone(),
            s.udp.clone(),
        )?;
        // These are empty mount points in a newly claimed upper tree.
        // Payloads never enter the writable layer or persistent metadata.
        let root = core_::raiz(&s.contenedor);
        let result = (|| {
            for b in &s.binds { mkdir_p(&format!("{root}{}", b.destino))?; }
            for (_, dest) in &s.archivos_ro {
                let parent = dest.rsplit_once('/').ok_or("destino no válido")?.0;
                mkdir_p(&format!("{root}{parent}"))?;
                let fd = sys::open(&format!("{root}{dest}"), abi::O_WRONLY | abi::O_CREAT | abi::O_EXCL);
                if fd < 0 || sys::close(fd as u64) < 0 {
                    return Err(String::from("no se pudo reservar el destino de recurso"));
                }
            }
            Ok(())
        })();
        if result.is_err() { borrar_arbol(&core_::dir(&s.contenedor)); }
        result
    }

    fn crear(&self, s: &Servicio) -> Result<(), String> {
        self.crear_raiz(s)?;
        if let Err(e) = escribir(&marca(s), self.registro(s).as_bytes()) {
            borrar_arbol(&core_::dir(&s.contenedor));
            return Err(e);
        }
        Ok(())
    }

    fn run_temporal(&self, nombre: &str, comando: &[&str], no_deps: bool, rm: bool, name: Option<&str>) -> Result<u8, String> {
        let mut s = self.proyecto.servicios.iter().find(|s| s.nombre == nombre)
            .ok_or("servicio desconocido")?.clone();
        let iniciar_deps = !no_deps && !s.depende.is_empty();
        // Never publish the service's ports or use its service alias. A one-off
        // belongs to the same private networks but is not a service replica.
        let id = match name {
            Some(n) => String::from(n),
            None => format!("run-{}-{}", boot_id()?, sys::getpid()),
        };
        if self.proyecto.servicios.iter().any(|other| escalado::indice(&other.contenedor, &id).is_some()) {
            return Err("run: nombre reservado para una réplica".into());
        }
        core_::nombre_valido(&id)?;
        s.contenedor = id.clone();
        s.nombre = id;
        s.tcp.clear();
        s.udp.clear();
        s.reiniciar = false;
        s.politica = core_::compose::restart::Politica::No;
        s.salud = None;
        s.replicas = None;
        s.replica = 1;
        mkdir_p("/var")?;
        let fd = sys::open("/var/socker-compose.lock", abi::O_WRONLY | abi::O_CREAT);
        if fd < 0 { return Err("no se pudo abrir cerrojo Compose".into()); }
        let creado = (|| {
            if sys::flock(fd as u64, abi::LOCK_EX) < 0 { return Err("no se pudo bloquear Compose".into()); }
            if existe(&core_::dir(&s.contenedor)) {
                return Err("run: nombre ocupado".into());
            }
            if iniciar_deps {
                self.aplicar("deps", 0, false)?;
            } else {
                self.preparar()?;
            }
            self.crear_raiz(&s)?;
            let marker = format!("{}/compose-run", core_::estado(&s.contenedor));
            if let Err(e) = escribir(&marker, b"one-off v1\n") {
                borrar_arbol(&core_::dir(&s.contenedor));
                return Err(e);
            }
            Ok::<(), String>(())
        })();
        let _ = sys::close(fd as u64);
        creado?;
        // Never give temporary instances the persistent Compose ownership
        // marker. Ordinary up/down/recover must not adopt them.
        let resultado = (|| {
            let m = cargar(&s.contenedor)?;
            let argv = argumentos(&s, &m, comando)?;
            let mut env: Vec<&str> = m.env.iter().map(String::as_str)
                .filter(|e| !s.entorno_unset.iter().any(|k| e.split_once('=').is_some_and(|(n, _)| n == k))).collect();
            for e in &s.entorno {
                let k = e.split('=').next().unwrap_or("");
                env.retain(|v| v.split('=').next() != Some(k));
                env.push(e);
            }
            let cwd_meta = cwd_imagen(&m.capas);
            let cwd = if s.cwd.is_empty() { cwd_meta.as_deref().unwrap_or("") } else { &s.cwd };
            lanzar_configurado(&s.contenedor, &m, &argv, &env, cwd, false, Some(&s))
        })();
        // Retire any surviving descendants before removing the writable tree.
        // On cleanup failure, retain the tree rather than deleting live files.
        detener(&s)?;
        if rm || resultado.is_err() {
            borrar(&[&s.contenedor])?;
        } else {
            println!("run: contenedor parado {}", s.contenedor);
        }
        resultado
    }

    fn aplicar(&self, accion: &str, senal: u64, borrar_volumenes: bool) -> Result<(), String> {
        if accion == "build" {
            return self.construir(true);
        }
        // The parser loads dependency closure for validation, but operations
        // on existing resources must not stop/restart/remove dependencies.
        let boot = boot_id()?;
        let existentes = self.existentes(!matches!(accion, "up" | "create" | "recover" | "deps"))?;
        // A one-off never reconciles surplus replicas. Keep the target as a
        // barrier only, so failure rolls back just the newly started deps.
        let barrera = |s: &Servicio| accion == "deps" && self.objetivos.contains(&s.nombre.as_str());
        let origen = if matches!(accion, "up" | "create" | "deps") { self.deseadas } else { existentes.as_slice() };
        let mut servicios: Vec<&Servicio> = origen.iter()
            .filter(|s| !matches!(accion, "stop" | "restart" | "rm" | "start" | "recover" | "kill")
                || self.objetivos.is_empty() || self.objetivos.contains(&s.nombre.as_str()))
            .collect();
        if accion == "deps" {
            servicios.retain(|s| !barrera(s));
            servicios.push(self.proyecto.servicios.iter().find(|s| barrera(s)).ok_or("run sin servicio")?);
        }
        if accion == "recover" {
            let mut elegidos = Vec::new();
            for s in servicios {
                if supervisor::intento(s)?.is_some_and(|i| i.recuperar(boot, s.politica)) {
                    elegidos.push(s);
                }
            }
            servicios = elegidos;
        }
        let sobrantes: Vec<&Servicio> = if matches!(accion, "up" | "create") {
            existentes.iter()
                .filter(|s| escalado::permite_reduccion(&s.nombre, self.objetivos, self.escalas))
                .filter(|s| !self.deseadas.iter().any(|d| d.contenedor == s.contenedor && d.nombre == s.nombre))
                .collect()
        } else { Vec::new() };
        if accion == "create" && !sobrantes.is_empty() {
            return Err("create no retira réplicas existentes; usa up --scale para reducir".into());
        }
        let arranque = matches!(accion, "up" | "deps" | "restart" | "start" | "recover");
        // Comprueba todos los nombres antes de modificar el primer recurso.
        for &s in &servicios {
            if barrera(s) { continue; }
            // up replaces changed containers itself, further down.
            let existe = self.propio(s, (arranque && accion != "up") || accion == "create")?;
            if accion == "rm" && existe && grupo_vivo(s)?.is_some() {
                return Err(format!("{}: detén el servicio antes de rm", s.nombre));
            }
            if matches!(accion, "start" | "restart" | "recover") && !existe {
                return Err(format!("{}: contenedor no creado; usa create o up", s.nombre));
            }
        }
        if accion == "down" { self.retirar_huerfanos()?; }
        let volumenes_borrar = if borrar_volumenes { self.volumenes_para_borrar(&servicios)? } else { Vec::new() };
        if accion == "kill" {
            // Terminal manual signals must withdraw restart permission first.
            for &s in servicios.iter().rev() {
                if self.propio(s, false)? {
                    if matches!(senal, abi::SIGKILL | abi::SIGTERM) {
                        guardar_deseo(s, Deseo::ParadoManual)?;
                        cancelar(s)?;
                    }
                    if let Some(pid) = grupo_vivo(s)? {
                        let rc = sys::kill(-pid, senal);
                        if rc < 0 && rc != -abi::ESRCH { return Err(format!("kill: {}", errno_str(rc))); }
                    }
                }
            }
            return Ok(());
        }
        if matches!(accion, "up" | "create" | "deps") {
            self.preparar()?;
        }
        if accion == "up" { self.retirar_huerfanos()?; }
        if accion == "rm" {
            // Validate all selected services before removing any.
            for &s in servicios.iter().rev() {
                if self.propio(s, false)? {
                    detener(s)?;
                    borrar(&[&s.contenedor])?;
                }
            }
            return Ok(());
        }
        if accion == "create" {
            let mut creados: Vec<&Servicio> = Vec::new();
            for &s in &servicios {
                if !self.propio(s, true)? {
                    if let Err(e) = self.crear(s) {
                        for previo in creados.into_iter().rev() {
                            if self.propio(previo, false).unwrap_or(false) {
                                let _ = borrar(&[&previo.contenedor]);
                            }
                        }
                        return Err(e);
                    }
                    creados.push(s);
                }
            }
            return Ok(());
        }
        if matches!(accion, "stop" | "restart" | "down") {
            for &s in servicios.iter().rev() {
                if self.propio(s, false)? {
                    detener(s)?;
                    if accion == "down" {
                        borrar(&[&s.contenedor])?;
                    }
                }
            }
        }
        if !arranque {
            for nombre in &volumenes_borrar {
                // Recheck the ownership marker at deletion, and use the
                // normal volume removal path to recheck all references.
                let marca = format!("{}/compose", core_::volumen(nombre));
                if leer(&marca).as_deref() != Some(self.proyecto.nombre.as_bytes()) {
                    return Err("cambió la propiedad del volumen".into());
                }
                volumen_cmd(&["rm", nombre.as_str()])?;
                if existe(&core_::volumen(nombre)) { return Err("no se pudo borrar el volumen".into()); }
            }
            return Ok(());
        }
        let mut iniciados = Vec::new();
        for &s in &servicios {
            let resultado = (|| {
                // Explicit start/restart may check but must not start unrelated services.
                for dep in &s.esperar_exito {
                    let fin = sys::uptime_ms() + 60_000;
                    let mut vistas = 0;
                    for job in origen.iter().filter(|j| j.nombre == *dep) {
                        if !self.propio(job, true)? {
                            return Err(format!("dependencia {dep} no creada"));
                        }
                        let codigo = self.esperar_terminacion(job, Some(fin))?;
                        if codigo != 0 {
                            return Err(format!("{} terminó con código {codigo}", job.contenedor));
                        }
                        vistas += 1;
                    }
                    if vistas == 0 { return Err(format!("{dep} sin réplicas")); }
                }
                for dep in &s.esperar_salud {
                    self.esperar_salud(dep, origen)?;
                }
                if barrera(s) { return Ok(()); }
                if accion == "up" && self.propio(s, false)? && self.recrear(s)? {
                    println!("{}: se recrea «{}»", s.nombre, s.contenedor);
                    detener(s)?;
                    borrar(&[&s.contenedor])?;
                }
                if !self.propio(s, true)? {
                    if !matches!(accion, "up" | "deps") { return Err("el contenedor dejó de existir".into()); }
                    self.crear(s)?;
                } else if let Some(pid) = grupo_vivo(s)? {
                    guardar_deseo(s, Deseo::EnMarcha)?;
                    self.supervisar(s, false)?;
                    println!("{}: ya en marcha ({pid})", s.nombre);
                    return Ok(());
                }
                cancelar(s)?;
                guardar_deseo(s, Deseo::EnMarcha)?;
                // Include this service in rollback even if the supervisor
                // launches successfully but its acknowledgement fails.
                iniciados.push(s);
                self.supervisar(s, true)?;
                Ok::<_, String>(())
            })();
            if let Err(e) = resultado {
                for previo in iniciados.into_iter().rev() {
                    if let Err(error) = detener(previo) {
                        println!("compose: {error}");
                    }
                }
                return Err(format!("{}: {e}", s.nombre));
            }
        }
        // Only after desired replicas started successfully, retire surplus
        // owned instances in reverse dependency/replica order. Named volumes
        // are never removed by scale-down.
        for s in sobrantes.into_iter().rev() {
            if self.propio(s, false)? {
                detener(s)?;
                borrar(&[&s.contenedor])?;
            }
        }
        Ok(())
    }
}

pub(super) fn argumentos<'a>(s: &'a Servicio, m: &'a Manifiesto, override_: &[&'a str]) -> Result<Vec<&'a str>, String> {
    let image = core::iter::once(m.comando.as_str()).chain(m.args.iter().map(String::as_str));
    let mut args = Vec::new();
    if let Some(prefix) = &s.entrypoint {
        args.extend(prefix.iter().map(String::as_str));
    } else if override_.is_empty() && s.comando.is_empty() {
        return Ok(image.collect());
    } else if let Some((parent, _)) = m.capas.last().and_then(|c| c.rsplit_once('/')) {
        if let Some(data) = leer(&format!("{parent}/socker-image.txt")) {
            let text = core::str::from_utf8(&data).map_err(|_| "metadata OCI inválida")?;
            if let Some(raw) = text.lines().find_map(|l| l.strip_prefix("entrypoint_len=")) {
                let n = raw.parse::<usize>().map_err(|_| "entrypoint OCI inválido")?;
                if n > m.args.len() + 1 { return Err("entrypoint OCI incompleto".into()); }
                args.extend(image.take(n));
            }
        }
    }
    if override_.is_empty() { args.extend(s.comando.iter().map(String::as_str)); }
    else { args.extend_from_slice(override_); }
    if args.is_empty() { return Err("servicio sin programa".into()); }
    Ok(args)
}

fn arrancar(s: &Servicio) -> Result<(), String> {
    let mut args: Vec<&str> = alloc::vec!["-d"];
    for par in &s.entorno {
        args.extend(["--env", par.as_str()]);
    }
    if !s.cwd.is_empty() {
        args.extend(["--cwd", &s.cwd]);
    }
    args.push(&s.contenedor);
    println!("{}: arrancando «{}»", s.nombre, s.contenedor);
    let codigo = ejecutar_servicio(&args, Some(s))?;
    if codigo != 0 {
        return Err(format!("falló el lanzamiento (código {codigo})"));
    }
    Ok(())
}

// El líder puede terminar antes que los demás procesos del grupo. En ese
// caso up debe seguir reconociéndolo, sin sobrescribir su PID registrado.
fn grupo_vivo(s: &Servicio) -> Result<Option<i64>, String> {
    let Some(pid) = pid_registrado(&s.contenedor) else {
        return Ok(None);
    };
    if pid < 2 || pid > i64::MAX as u64 {
        return Err(format!("PID no válido en «{}»", s.contenedor));
    }
    let pid = pid as i64;
    match sys::kill(-pid, abi::SIGPROBE) {
        rc if rc == -abi::ESRCH => Ok(None),
        rc if rc < 0 => Err(format!(
            "consultando el grupo de «{}»: {}",
            s.contenedor,
            errno_str(rc)
        )),
        _ => Ok(Some(pid)),
    }
}

fn detener(s: &Servicio) -> Result<(), String> {
    // Record stop intent before withdrawing the supervisor permission.
    guardar_deseo(s, Deseo::ParadoManual)?;
    cancelar(s)?;
    let Some(pid) = grupo_vivo(s)? else {
        return Ok(());
    };
    let grupo = -pid;
    for (senal, plazo) in [(abi::SIGTERM, 2000), (abi::SIGKILL, 1000)] {
        let _ = sys::kill(grupo, senal);
        let fin = sys::uptime_ms() + plazo;
        while sys::uptime_ms() < fin {
            if sys::kill(grupo, abi::SIGPROBE) == -abi::ESRCH {
                let _ = sys::unlink(&core_::fichero_pid(&s.contenedor));
                println!("{}: parado", s.nombre);
                return Ok(());
            }
            sys::sleep_ms(25);
        }
    }
    Err(format!("no se pudo parar el grupo de «{}»", s.contenedor))
}
