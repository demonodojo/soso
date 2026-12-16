//! C12. El proyecto coordina las operaciones normales de socker. Sólo se
//! administran contenedores con la marca de este fichero, proyecto y servicio.
use super::*;
mod supervisor;
use core_::compose::{Proyecto, Servicio};
use supervisor::{cancelar, estado_salud, guardar_deseo};
use core_::compose::restart::Deseo;
use core_::compose::escalado::{self, Escala};

const AYUDA: &str = "uso: socker compose [-f compose.yaml ...] [-p proyecto] [--profile PERFIL ...] [--env-file ARCHIVO ...] ORDEN
  config [-q|--services|--volumes|--images]
                         valida o lista recursos de la configuración
  build [servicio ...]   construye las imágenes que falten
  up [-d] [--scale SERVICIO=N] [servicio ...] arranca y reconcilia réplicas
  create [--scale SERVICIO=N] [servicio ...] crea contenedores sin arrancarlos
  start [servicio ...]   arranca contenedores ya creados
  ps                     muestra contenedores y PID del proyecto
  logs [-f] [servicio ...] muestra la salida de los servicios (follow: un servicio)
  exec [--index N] servicio CMD ... ejecuta una orden en una réplica
  stop [servicio ...]    detiene los servicios sin borrar contenedores
  restart [servicio ...] reinicia los servicios seleccionados
  recover [servicio ...] recupera contenedores autorizados de otro arranque
  rm [servicio ...]      borra sólo contenedores parados
  down                   detiene y borra sus contenedores, conserva imágenes y volúmenes";

pub fn orden(args: &[&str]) -> Result<u8, String> {
    let mut archivos = Vec::new();
    let mut perfiles_cli = Vec::new();
    let mut archivos_env = Vec::new();
    let mut nombre = None;
    let mut posicion = Vec::new();
    let mut detach = false;
    let mut consulta_config = None;
    let mut follow = false;
    let mut escalas = Vec::new();
    let mut replica_exec = None;
    let mut it = args.iter().copied();
    while let Some(arg) = it.next() {
        // After the exec service, every token belongs to the guest command.
        // Never reinterpret guest --help, -f, --profile or -p as Compose flags.
        if posicion.first() == Some(&"exec") && posicion.len() >= 2 {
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
            "-f" | "--file" => {
                archivos.push(it.next().ok_or("falta la ruta de -f")?);
            }
            a if a.starts_with("--file=") => archivos.push(&a["--file=".len()..]),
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
            "--env-file" => archivos_env.push(it.next().ok_or("falta la ruta de --env-file")?),
            a if a.starts_with("--env-file=") => archivos_env.push(&a["--env-file=".len()..]),
            "--profile" => perfiles_cli.push(it.next().ok_or("falta el nombre de --profile")?),
            a if a.starts_with("--profile=") => perfiles_cli.push(&a["--profile=".len()..]),
            "-p" | "--project-name" if nombre.is_none() => {
                nombre = Some(it.next().ok_or("falta el nombre de -p")?)
            }
            a if a.starts_with("--project-name=") && nombre.is_none() => nombre = Some(&a["--project-name=".len()..]),
            "-d" | "--detach" if !detach => detach = true,
            a @ ("-q" | "--quiet" | "--services" | "--volumes" | "--images") if consulta_config.is_none() => {
                consulta_config = Some(a);
            }
            a if a.starts_with('-') => return Err(format!("opción desconocida o repetida «{a}»")),
            a => posicion.push(a),
        }
    }
    let accion = match posicion.as_slice() {
        [a @ ("config" | "down")] => *a,
        [a @ ("up" | "build" | "create" | "start" | "ps" | "logs" | "stop" | "restart" | "recover" | "rm"), ..] => *a,
        ["exec", _, _, ..] => "exec",
        [a @ ("__vigilar" | "__arrancar"), _, _, ..] => *a,
        _ => return Err(AYUDA.into()),
    };
    if !escalas.is_empty() && !matches!(accion, "up" | "create") {
        return Err("--scale sólo se admite con up o create".into());
    }
    if replica_exec.is_some() && accion != "exec" { return Err("--index sólo se admite con exec".into()); }
    if follow && (accion != "logs" || posicion.len() != 2) {
        return Err("logs -f requiere exactamente un servicio".into());
    }
    if detach && accion != "up" {
        return Err("-d sólo se admite con up".into());
    }
    if consulta_config.is_some() && accion != "config" {
        return Err("opción de consulta sólo admitida con config".into());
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
    if dotenv_rutas.is_empty() {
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
    let perfiles_default;
    let perfiles = if perfiles_cli.is_empty() {
        perfiles_default = core_::compose::perfiles_entorno(dotenv, entorno)?;
        perfiles_default.iter().map(String::as_str).collect::<Vec<_>>()
    } else {
        perfiles_cli
    };
    let objetivos: &[&str] = match accion {
        "up" | "build" | "create" | "start" | "ps" | "logs" | "stop" | "restart" | "recover" | "rm" => &posicion[1..],
        "exec" => &posicion[1..2],
        "__vigilar" | "__arrancar" => &posicion[3..],
        _ => &[],
    };
    let p = core_::compose::parsear_archivos_seleccionados(
        &textos, base, nombre, dotenv, entorno, &perfiles, objetivos,
        |archivo| leer_env_file(dir, archivo),
    ).map_err(|e| format!("{ruta}: {e}"))?;
    let deseadas = if matches!(accion, "up" | "create" | "config") {
        escalado::materializar(&p, &escalas)?
    } else { Vec::new() };
    let app = Aplicacion {
        proyecto: &p,
        deseadas: &deseadas,
        rutas: &rutas,
        dotenv_rutas: &dotenv_rutas,
        identidad: &identidad,
        entorno,
        perfiles: &perfiles,
        objetivos,
        dir,
    };
    match accion {
        "__vigilar" | "__arrancar" => app.vigilar(posicion[1], posicion[2], accion == "__arrancar")?,
        "config" => app.config_consulta(consulta_config),
        "ps" | "logs" => app.mostrar(accion, objetivos, follow)?,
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
                app.aplicar(accion)
            };
            let _ = sys::close(fd as u64);
            resultado?;
        }
    }
    Ok(0)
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
    proyecto: &'a Proyecto,
    deseadas: &'a [Servicio],
    rutas: &'a [String],
    dotenv_rutas: &'a [String],
    identidad: &'a str,
    entorno: &'a str,
    perfiles: &'a [&'a str],
    objetivos: &'a [&'a str],
    dir: &'a str,
}

fn marca(s: &Servicio) -> String {
    format!("{}/compose", core_::estado(&s.contenedor))
}

impl Aplicacion<'_> {
    fn config_consulta(&self, consulta: Option<&str>) {
        match consulta {
            Some("-q" | "--quiet") => (),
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
                "cambió «{}», ejecuta down y up para recrear sus contenedores",
                s.nombre
            ));
        }
        cargar(nombre)?;
        Ok(true)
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
                if i > 1 && plantilla.contenedor != format!("{}-{}", self.proyecto.nombre, plantilla.nombre) {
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

    fn mostrar(&self, accion: &str, filtro: &[&str], follow: bool) -> Result<(), String> {
        let mut encontrado = false;
        if accion == "ps" {
            println!("SERVICIO  CONTENEDOR  ESTADO");
        }
        let existentes = self.existentes(true)?;
        if follow && existentes.iter().filter(|s| filtro.contains(&s.nombre.as_str())).count() != 1 {
            return Err("logs -f sólo soporta un servicio de una réplica".into());
        }
        for s in &existentes {
            if !filtro.is_empty() && !filtro.contains(&s.nombre.as_str()) {
                continue;
            }
            encontrado = true;
            let existe = self.propio(s, false)?;
            if accion == "logs" {
                if existe {
                    println!("--- {} ---", s.nombre);
                    if follow { logs(&["-f", &s.contenedor])?; }
                    else { logs(&[&s.contenedor])?; }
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

    fn construir(&self) -> Result<(), String> {
        for s in &self.proyecto.servicios {
            let Some(b) = &s.build else { continue };
            let contexto = if b.contexto.starts_with('/') {
                ruta_absoluta(&b.contexto)?
            } else {
                ruta_absoluta(&format!("{}/{}", self.dir, b.contexto))?
            };
            let dir = directorio_imagen(&s.imagen)?;
            let origen = format!("{dir}/compose");
            let receta = format!("{contexto}\n{}\n", b.fichero);
            if existe(&dir) {
                if leer(&origen).as_deref() != Some(receta.as_bytes())
                    || !es_dir(&format!("{dir}/rootfs"))
                {
                    return Err(format!(
                        "«{}» ya existe con otro origen, elige otra etiqueta en image",
                        s.imagen
                    ));
                }
                println!("{}: se reutiliza la imagen «{}»", s.nombre, s.imagen);
                continue;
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
        self.construir()?;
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

    fn crear(&self, s: &Servicio) -> Result<(), String> {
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
            s.red,
            s.tcp.clone(),
            s.udp.clone(),
        )?;
        if let Err(e) = escribir(&marca(s), self.registro(s).as_bytes()) {
            borrar_arbol(&core_::dir(&s.contenedor));
            return Err(e);
        }
        Ok(())
    }

    fn aplicar(&self, accion: &str) -> Result<(), String> {
        if accion == "build" {
            return self.construir();
        }
        // The parser loads dependency closure for validation, but operations
        // on existing resources must not stop/restart/remove dependencies.
        let boot = boot_id()?;
        let existentes = self.existentes(!matches!(accion, "up" | "create" | "recover"))?;
        let origen = if matches!(accion, "up" | "create") { self.deseadas } else { existentes.as_slice() };
        let mut servicios: Vec<&Servicio> = origen.iter()
            .filter(|s| !matches!(accion, "stop" | "restart" | "rm" | "start" | "recover")
                || self.objetivos.is_empty() || self.objetivos.contains(&s.nombre.as_str()))
            .collect();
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
            existentes.iter().filter(|s| !self.deseadas.iter().any(|d| d.contenedor == s.contenedor && d.nombre == s.nombre)).collect()
        } else { Vec::new() };
        if accion == "create" && !sobrantes.is_empty() {
            return Err("create no retira réplicas existentes; usa up --scale para reducir".into());
        }
        let arranque = matches!(accion, "up" | "restart" | "start" | "recover");
        // Comprueba todos los nombres antes de modificar el primer recurso.
        for &s in &servicios {
            let existe = self.propio(s, arranque || accion == "create")?;
            if accion == "rm" && existe && grupo_vivo(s)?.is_some() {
                return Err(format!("{}: detén el servicio antes de rm", s.nombre));
            }
            if matches!(accion, "start" | "restart" | "recover") && !existe {
                return Err(format!("{}: contenedor no creado; usa create o up", s.nombre));
            }
        }
        if matches!(accion, "up" | "create") {
            self.preparar()?;
        }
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
            return Ok(());
        }
        let mut iniciados = Vec::new();
        for &s in &servicios {
            let resultado = (|| {
                // Explicit start/restart may check but must not start unrelated services.
                for dep in &s.esperar_salud {
                    self.esperar_salud(dep, origen)?;
                }
                if !self.propio(s, true)? {
                    if accion != "up" { return Err("el contenedor dejó de existir".into()); }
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

fn arrancar(s: &Servicio) -> Result<(), String> {
    let mut args: Vec<&str> = alloc::vec!["-d"];
    for par in &s.entorno {
        args.extend(["--env", par.as_str()]);
    }
    if !s.cwd.is_empty() {
        args.extend(["--cwd", &s.cwd]);
    }
    args.push(&s.contenedor);
    args.extend(s.comando.iter().map(String::as_str));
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
