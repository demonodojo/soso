//! C12. Configuración de Socker Compose y planificación sin E/S.
mod yaml;
mod overlay;
mod perfiles;
pub mod restart;
pub mod escalado;
pub mod recursos;

use crate::{Red, agregar_publicacion, agregar_volumen, ip_de_red, nombre_valido};
use alloc::{format, string::String, vec, vec::Vec};
use yaml::{Campo, Elemento};

pub struct Proyecto {
    pub perfiles: Vec<String>,
    pub nombre: String,
    /// Orden de arranque. La parada recorre la lista al revés.
    pub servicios: Vec<Servicio>,
    pub volumenes: Vec<Volumen>,
}

pub struct Volumen {
    pub clave: String,
    pub nombre: String,
    pub externo: bool,
}

#[derive(Clone, Debug)]
pub struct Build {
    pub contexto: String,
    pub fichero: String,
}

#[derive(Clone, Debug)]
pub struct Salud {
    pub comando: Vec<String>,
    pub intervalo: u64,
    pub timeout: u64,
    pub inicio: u64,
    pub intentos: u32,
}

fn duracion(c: &Campo, cero: bool) -> Result<u64, String> {
    let texto = c.texto()?;
    for (unidad, factor) in [("ms", 1), ("s", 1000), ("m", 60000), ("h", 3600000)] {
        if let Some(ms) = texto
            .strip_suffix(unidad)
            .and_then(|v| v.parse::<u64>().ok())
            .and_then(|n| n.checked_mul(factor))
            .filter(|n| *n <= 86400000 && (*n > 0 || cero))
        {
            return Ok(ms);
        }
    }
    Err(format!(
        "{} requiere una duración en ms, s, m o h de hasta 24 h",
        c.clave
    ))
}

fn salud(c: &Campo) -> Result<Salud, String> {
    let mut h = Salud {
        comando: Vec::new(),
        intervalo: 30000,
        timeout: 30000,
        inicio: 0,
        intentos: 3,
    };
    let shell = |cmd: String| vec!["/bin/sosh".into(), "-c".into(), cmd];
    for campo in c.mapa()? {
        match campo.clave {
            "test" => {
                h.comando = if campo.es_lista() {
                    let args = campo.lista()?;
                    match args.split_first() {
                        Some((tipo, [cmd])) if tipo == "CMD-SHELL" => shell(cmd.clone()),
                        Some((tipo, resto)) if tipo == "CMD" => resto.to_vec(),
                        _ => return Err("healthcheck.test requiere CMD o CMD-SHELL".into()),
                    }
                } else {
                    shell(campo.texto()?)
                }
            }
            "interval" => h.intervalo = duracion(&campo, false)?,
            "timeout" => h.timeout = duracion(&campo, false)?,
            "start_period" => h.inicio = duracion(&campo, true)?,
            "retries" => {
                h.intentos = u32::try_from(numero(&campo)?)
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("retries debe ser positivo")?
            }
            _ => return Err(campo.desconocido()),
        }
    }
    if h.comando.first().is_none_or(String::is_empty)
        || h.comando.last().is_some_and(String::is_empty)
    {
        return Err("falta un healthcheck.test válido".into());
    }
    Ok(h)
}

#[derive(Clone, Debug)]
pub struct Servicio {
    pub nombre: String,
    pub contenedor: String,
    pub imagen: String,
    pub build: Option<Build>,
    pub comando: Vec<String>,
    pub entorno: Vec<String>,
    pub cwd: String,
    pub depende: Vec<String>,
    pub esperar_salud: Vec<String>,
    pub reiniciar: bool,
    pub salud: Option<Salud>,
    pub redes: Vec<String>,
    pub volumenes: Vec<(String, String)>,
    pub tcp: Vec<(u16, u16)>,
    pub udp: Vec<(u16, u16)>,
    pub red: Red,
    pub mem_mib: u64,
    pub cpu_pct: u64,
    pub disco_mib: u64,
    pub politica: restart::Politica,
    pub volumenes_ro: Vec<String>,
    /// Variables explicitly removed, including defaults inherited from the image.
    pub entorno_unset: Vec<String>,
    /// Desired replica count; not part of an individual container's configuration.
    pub replicas: Option<u32>,
    /// Runtime instance index; templates and the historical first replica use 1.
    pub replica: u32,
    pub esperar_exito: Vec<String>,
    pub binds: Vec<crate::bind::Bind>,
    pub archivos_ro: Vec<(String, String)>,
    pub entrypoint: Option<Vec<String>>,
    pub nombre_explicito: bool,
    pub v12_storage: Option<crate::V12Storage>,
    pub v12_mounts: Vec<String>,
}

/// Validate the actual launch manifest against the requested V12 storage
/// configuration. The caller resolves the image reference on the host.
pub fn validar_almacenamiento_v12(s:&Servicio,m:&crate::Manifiesto,layer:Option<&str>)->Result<(),String> {
    m.validar_v12()?;
    if m.v12_storage()!=s.v12_storage || m.v12_mounts()!=s.v12_mounts.as_slice() {
        return Err("cuotas o montajes v12 del manifiesto no coinciden con Compose".into());
    }
    if s.v12_storage.is_none() && s.v12_mounts.is_empty() {return Ok(());}
    if s.imagen=="minima" || m.base!=crate::Base::Vacia || m.capas.len()!=1
        || m.capas.first().map(String::as_str)!=layer
        || m.disco_mib!=s.disco_mib || m.volumenes!=s.volumenes
        || m.volumenes.iter().any(|(n,_)|m.volumen_solo_lectura(n)!=s.volumenes_ro.contains(n))
        || !m.binds().is_empty() || !s.binds.is_empty() || !s.archivos_ro.is_empty() {
        return Err("configuración de almacenamiento v12 no coincide con Compose".into());
    }
    Ok(())
}

/// Both forms attach by name. Never discard network-specific settings.
fn redes_servicio(c: &Campo) -> Result<Vec<String>, String> {
    let nombres = if c.es_lista() {
        c.lista()?
    } else {
        let mut nombres = Vec::new();
        for red in c.mapa()? {
            if !red.mapa()?.is_empty() {
                return Err(format!("opciones de red no soportadas en {}", red.clave));
            }
            nombres.push(String::from(red.clave));
        }
        nombres
    };
    if nombres.is_empty() { return Err("networks vacío".into()); }
    for (i, nombre) in nombres.iter().enumerate() {
        nombre_valido(nombre)?;
        if nombres[..i].contains(nombre) { return Err(format!("red repetida «{nombre}»")); }
    }
    Ok(nombres)
}

fn build(c: &Campo) -> Result<Build, String> {
    let mut contexto = String::from(".");
    let mut fichero = String::from("Dockerfile");
    let mut fichero_explicito = false;
    if c.hijos.is_empty() {
        contexto = c.texto()?;
    } else {
        for campo in c.mapa()? {
            match campo.clave {
                "context" => contexto = campo.texto()?,
                "dockerfile" | "x-soso-sockerfile" => {
                    if fichero_explicito {
                        return Err("build: dockerfile y x-soso-sockerfile son excluyentes".into());
                    }
                    fichero_explicito = true;
                    fichero = campo.texto()?;
                }
                _ => return Err(campo.desconocido()),
            }
        }
    }
    if contexto.is_empty() || fichero.split('/').any(|p| matches!(p, "" | "." | "..")) {
        return Err("build necesita un contexto y un Dockerfile relativo a él".into());
    }
    Ok(Build { contexto, fichero })
}

fn entorno(c: &Campo, variables: &yaml::Variables) -> Result<(Vec<String>, Vec<String>), String> {
    let mut pares = Vec::new();
    if c.es_lista() {
        for par in c.lista()? {
            let (k, v) = match par.split_once('=') {
                Some((k, v)) => (String::from(k), Some(String::from(v))),
                None => (par, None),
            };
            pares.push((k, v));
        }
    } else {
        for variable in c.mapa()? {
            let v = if matches!(variable.valor, "" | "null" | "Null" | "NULL" | "~") && variable.hijos.is_empty() {
                None
            } else {
                Some(variable.texto()?)
            };
            pares.push((String::from(variable.clave), v));
        }
    }
    let mut claves = Vec::new();
    let mut valores = Vec::new();
    let mut unset = Vec::new();
    for (k, v) in pares {
        if !crate::clave_valida(&k) || k == "SOCKER" || claves.contains(&k) {
            return Err("variable no válida, reservada o repetida".into());
        }
        let v = v.or_else(|| variables.iter().rev().find(|(nombre, _)| nombre == &k).map(|(_, v)| v.clone()));
        if let Some(v) = v {
            if v.contains(['\n', '\r', '\0']) {
                return Err("valor de environment no representable".into());
            }
            valores.push(format!("{k}={v}"));
        } else {
            unset.push(k.clone());
        }
        claves.push(k);
    }
    Ok((valores, unset))
}

fn numero(c: &Campo) -> Result<u64, String> {
    c.texto()?.parse().map_err(|_| {
        format!(
            "línea {}: {} requiere un entero positivo o cero",
            c.n, c.clave
        )
    })
}

/// El kernel expresa memoria en MiB y CPU en centésimas de un núcleo.
/// Rechazar valores no representables: nunca quitar o ampliar un límite.
fn memoria_mib(s: &str) -> Result<u64, String> {
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    let cantidad = s[..n].parse::<u64>().map_err(|_| "mem_limit no válido")?;
    let unidad = s[n..].to_ascii_lowercase();
    let factor = match unidad.as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1024,
        "m" | "mb" => 1024 * 1024,
        "g" | "gb" => 1024 * 1024 * 1024,
        _ => return Err("unidad de mem_limit no admitida".into()),
    };
    let bytes = cantidad.checked_mul(factor).ok_or("mem_limit desbordado")?;
    if bytes != 0 && (bytes < 6 * 1024 * 1024 || bytes % (1024 * 1024) != 0) {
        return Err("mem_limit debe ser cero o al menos 6 MiB enteros".into());
    }
    Ok(bytes / (1024 * 1024))
}

fn cpus_pct(s: &str) -> Result<u64, String> {
    let (entera, decimal) = s.split_once('.').unwrap_or((s, ""));
    if entera.is_empty() || !entera.bytes().all(|b| b.is_ascii_digit())
        || !decimal.bytes().all(|b| b.is_ascii_digit())
        || (s.contains('.') && decimal.is_empty()) {
        return Err("cpus no válido".into());
    }
    let entera = entera.parse::<u64>().map_err(|_| "cpus no válido")?;
    let decimal = decimal.trim_end_matches('0');
    if entera > 1 || decimal.len() > 2 {
        return Err("cpus sólo admite centésimas de un núcleo".into());
    }
    let frac = match decimal.len() {
        0 => 0,
        1 => decimal.parse::<u64>().map_err(|_| "cpus no válido")? * 10,
        _ => decimal.parse::<u64>().map_err(|_| "cpus no válido")?,
    };
    let pct = entera * 100 + frac;
    if pct > 100 {
        return Err("cpus superior a un núcleo no soportado".into());
    }
    Ok(pct)
}

/// Only limits that the existing runtime can actually enforce are accepted.
fn limites_deploy(c: &Campo) -> Result<(Option<u64>, Option<u64>, Option<u32>), String> {
    let mut memoria = None;
    let mut cpu = None;
    let mut replicas = None;
    for deploy in c.mapa()? {
        if deploy.clave == "replicas" {
            replicas = Some(escalado::cantidad(&deploy.texto()?)?);
            continue;
        }
        if deploy.clave != "resources" {
            return Err(deploy.desconocido());
        }
        for resources in deploy.mapa()? {
            if resources.clave != "limits" {
                return Err(resources.desconocido());
            }
            for limit in resources.mapa()? {
                match limit.clave {
                    "memory" => memoria = Some(memoria_mib(&limit.texto()?)?),
                    "cpus" => cpu = Some(cpus_pct(&limit.texto()?)?),
                    _ => return Err(limit.desconocido()),
                }
            }
        }
    }
    Ok((memoria, cpu, replicas))
}

/// Normalize the supported long syntax to the same validated short syntax.
fn montaje(s: &str) -> Result<(&str, bool), String> {
    if !s.starts_with('/') { return crate::modo_volumen(s); }
    let spec = s.strip_suffix(":ro").ok_or("bind requiere :ro")?;
    let (src, dst) = spec.split_once(':').ok_or("bind sin destino")?;
    crate::bind::Bind::validar(src, dst, true)?;
    Ok((spec, true))
}

fn entrada_volumen(entrada: Elemento) -> Result<String, String> {
    let Elemento::Mapa(campos) = entrada else {
        return match entrada { Elemento::Texto(s) => Ok(s), _ => unreachable!() };
    };
    let (mut tipo, mut origen, mut destino) = (None, None, None);
    let mut ro = false;
    for (clave, valor) in campos {
        match clave.as_str() {
            "type" => tipo = Some(valor),
            "source" => origen = Some(valor),
            "target" => destino = Some(valor),
            "read_only" => ro = valor.parse::<bool>().map_err(|_| "volumes.read_only requiere true o false")?,
            _ => return Err(format!("volumes: opción no soportada «{clave}»")),
        }
    }
    let origen = origen.ok_or("volumes: falta source")?;
    let destino = destino.ok_or("volumes: falta target")?;
    match tipo.as_deref() {
        Some("volume") => nombre_valido(&origen)?,
        Some("bind") if ro => { crate::bind::Bind::validar(&origen, &destino, true)?; }
        _ => return Err("volumes requiere volume o bind de solo lectura".into()),
    }
    // A long-form target is a path, not a short-form access-mode suffix.
    if destino.contains([':', '|']) {
        return Err("volumes: target no válido".into());
    }
    Ok(format!("{origen}:{destino}{}", if ro { ":ro" } else { "" }))
}

fn entrada_puerto(entrada: Elemento) -> Result<String, String> {
    let Elemento::Mapa(campos) = entrada else {
        return match entrada { Elemento::Texto(s) => Ok(s), _ => unreachable!() };
    };
    let (mut publicado, mut destino) = (None, None);
    let mut protocolo = String::from("tcp");
    for (clave, valor) in campos {
        match clave.as_str() {
            "published" => publicado = Some(valor),
            "target" => destino = Some(valor),
            "protocol" if matches!(valor.as_str(), "tcp" | "udp") => protocolo = valor,
            _ => return Err(format!("ports: opción no soportada «{clave}»")),
        }
    }
    let publicado = publicado.ok_or("ports: falta published fijo")?;
    let destino = destino.ok_or("ports: falta target")?;
    let (host, cont) = crate::parsear_publicar(&format!("{publicado}:{destino}"))?;
    Ok(format!("{host}:{cont}/{protocolo}"))
}

struct ArchivoEnv {
    ruta: String,
    requerido: bool,
    raw: bool,
}

fn archivo_env(elemento: Elemento) -> Result<ArchivoEnv, String> {
    let (mut ruta, mut requerido, mut raw) = (None, true, false);
    match elemento {
        Elemento::Texto(s) => ruta = Some(s),
        Elemento::Mapa(campos) => {
            for (k, v) in campos {
                match k.as_str() {
                    "path" => ruta = Some(v),
                    "required" => requerido = v.parse().map_err(|_| "env_file.required requiere true o false")?,
                    "format" if v == "raw" => raw = true,
                    _ => return Err(format!("env_file: opción no soportada «{k}»")),
                }
            }
        }
    }
    let ruta = ruta.ok_or("env_file: falta path")?;
    if ruta.is_empty() || ruta.contains(['\n', '\r', '\0', '\t']) {
        return Err("ruta env_file no válida".into());
    }
    Ok(ArchivoEnv { ruta, requerido, raw })
}

fn servicio(
    c: &Campo,
    proyecto: &str,
    volumenes: &[Volumen],
    redes: &[&str],
    variables: &yaml::Variables,
    leer_env: &mut impl FnMut(&str) -> Result<Option<String>, String>,
) -> Result<Servicio, String> {
    nombre_valido(c.clave)?;
    let mut s = Servicio {
        nombre: c.clave.into(),
        contenedor: format!("{proyecto}-{}", c.clave),
        imagen: String::new(),
        build: None,
        comando: Vec::new(),
        entorno: Vec::new(),
        cwd: String::new(),
        depende: Vec::new(),
        esperar_salud: Vec::new(),
        esperar_exito: Vec::new(),
        reiniciar: false,
        salud: None,
        redes: Vec::new(),
        volumenes: Vec::new(),
        tcp: Vec::new(),
        udp: Vec::new(),
        red: Red::Propia,
        mem_mib: 0,
        cpu_pct: 0,
        disco_mib: 0,
        politica: restart::Politica::No,
        volumenes_ro: Vec::new(),
        entorno_unset: Vec::new(),
        replicas: None,
        replica: 1,
        binds: Vec::new(),
        archivos_ro: Vec::new(),
        entrypoint: None,
        nombre_explicito: false,
        v12_storage: None,
        v12_mounts: Vec::new(),
    };
    let mut memoria_definida = false;
    let mut cpu_definida = false;
    let mut disk_opt=None;
    let mut storage_opt_seen=false;
    let mut v12_mounts_seen=false;
    let mut deploy = (None, None, None);
    let mut archivos_env = Vec::new();
    for campo in c.mapa()? {
        match campo.clave {
            "container_name" => {
                s.contenedor = campo.texto()?;
                s.nombre_explicito = true;
            }
            "image" => {
                s.imagen = campo.texto()?;
                crate::image_ref::ImageRef::parse(&s.imagen)?;
            }
            "build" => s.build = Some(build(&campo)?),
            "entrypoint" if campo.hijos.is_empty() && matches!(campo.valor, "" | "null" | "~" | "Null" | "NULL") => (),
            "entrypoint" => {
                let args = if campo.es_lista() { campo.lista()? } else {
                    let prog = campo.texto()?;
                    if prog.contains(char::is_whitespace) { return Err("usa una lista para entrypoint con argumentos".into()); }
                    if prog.is_empty() { Vec::new() } else { vec![prog] }
                };
                if args.first().is_some_and(String::is_empty) { return Err("entrypoint sin programa".into()); }
                s.entrypoint = Some(args);
            }
            "command" if campo.hijos.is_empty() && matches!(campo.valor, "" | "null" | "~" | "Null" | "NULL") => (),
            "command" => {
                s.comando = if campo.es_lista() {
                    campo.lista()?
                } else {
                    vec!["/bin/sosh".into(), "-c".into(), campo.texto()?]
                };
                if s.comando.first().is_none_or(String::is_empty) {
                    return Err("command sin programa".into());
                }
            }
            // Selection is performed before service materialization.
            "profiles" | "secrets" | "configs" => (),
            "environment" => (s.entorno, s.entorno_unset) = entorno(&campo, variables)?,
            "env_file" => {
                let elementos = if campo.es_lista() {
                    campo.lista_mixta()?
                } else {
                    vec![Elemento::Texto(campo.texto()?)]
                };
                archivos_env = elementos.into_iter().map(archivo_env).collect::<Result<Vec<_>, _>>()?;
            }
            "working_dir" => {
                s.cwd = campo.texto()?;
                if !crate::ruta_absoluta_simple(&s.cwd) {
                    return Err("working_dir debe ser una ruta absoluta normalizada".into());
                }
            }
            "restart" => {
                s.politica = restart::Politica::parse(&campo.texto()?)?;
                s.reiniciar = s.politica != restart::Politica::No;
            }
            "healthcheck" => s.salud = Some(salud(&campo)?),
            "depends_on" if campo.es_lista() => s.depende = campo.lista()?,
            "depends_on" => {
                for dep in campo.mapa()? {
                    let condiciones = dep.mapa()?;
                    if condiciones.len() != 1 || condiciones[0].clave != "condition" {
                        return Err("depends_on requiere condition".into());
                    }
                    match condiciones[0].texto()?.as_str() {
                        "service_completed_successfully" => s.esperar_exito.push(dep.clave.into()),
                        "service_started" => (),
                        "service_healthy" => s.esperar_salud.push(dep.clave.into()),
                        _ => return Err("condition desconocida".into()),
                    }
                    s.depende.push(dep.clave.into());
                }
            }
            "networks" => {
                for n in redes_servicio(&campo)? {
                    if n != "default" && !redes.contains(&n.as_str()) {
                        return Err(format!("red sin declarar «{n}»"));
                    }
                    s.redes.push(format!("{proyecto}:{n}"));
                }
            }
            "volumes" => {
                for entrada in campo.lista_mixta()? {
                    let entrada = entrada_volumen(entrada)?;
                    let (spec, ro) = montaje(&entrada)?;
                    let (clave, ruta) = spec.split_once(':').ok_or("volumes requiere NOMBRE:/ruta")?;
                    if clave.starts_with('/') {
                        s.binds.push(crate::bind::Bind::validar(clave, ruta, ro)?);
                        continue;
                    }
                    let vol = volumenes
                        .iter()
                        .find(|v| v.clave == clave)
                        .ok_or_else(|| format!("volumen «{clave}» sin declarar en volumes"))?;
                    agregar_volumen(&mut s.volumenes, &format!("{}:{ruta}", vol.nombre))?;
                    if ro { s.volumenes_ro.push(vol.nombre.clone()); }
                }
            }
            "ports" => {
                for entrada in campo.lista_mixta()? {
                    let entrada = entrada_puerto(entrada)?;
                    if let Some(par) = entrada.strip_suffix("/udp") {
                        agregar_publicacion(&mut s.udp, par)?;
                    } else {
                        agregar_publicacion(
                            &mut s.tcp,
                            entrada.strip_suffix("/tcp").unwrap_or(&entrada),
                        )?;
                    }
                }
            }
            "network_mode" => {
                s.red = Red::parse(&campo.texto()?)
                    .ok_or("network_mode requiere propia o compartida")?
            }
            "deploy" => deploy = limites_deploy(&campo)?,
            "scale" => s.replicas = Some(escalado::cantidad(&campo.texto()?)?),
            "mem_limit" | "mem_mib" => {
                if memoria_definida {
                    return Err("mem_limit y mem_mib son excluyentes".into());
                }
                memoria_definida = true;
                s.mem_mib = if campo.clave == "mem_limit" {
                    memoria_mib(&campo.texto()?)?
                } else {
                    numero(&campo)?
                };
            }
            "cpus" | "cpu_pct" => {
                if cpu_definida {
                    return Err("cpus y cpu_pct son excluyentes".into());
                }
                cpu_definida = true;
                s.cpu_pct = if campo.clave == "cpus" {
                    cpus_pct(&campo.texto()?)?
                } else {
                    numero(&campo)?
                };
            }
            "disco_mib" | "x-soso-disco-mib" => {
                if disk_opt.is_some(){return Err("cuota de disco repetida".into());}
                disk_opt=Some(numero(&campo)?);
                s.disco_mib=disk_opt.unwrap();
            }
            "x-soso-v12-mounts" => {
                if v12_mounts_seen {return Err("x-soso-v12-mounts repetido".into());}
                v12_mounts_seen=true;
                for spec in campo.lista()? {crate::agregar_v12_mount(&mut s.v12_mounts,&spec)?;}
            }
            "storage_opt" => {
                if storage_opt_seen {return Err("storage_opt repetido".into());}
                storage_opt_seen=true;
                for option in campo.mapa()? {
                    crate::aplicar_storage_opt(&mut disk_opt,&mut s.v12_storage,option.clave,&option.texto()?)?;
                }
                s.disco_mib=disk_opt.unwrap_or(0);
            }
            k if k.starts_with("x-") && !k.starts_with("x-soso-") => (),
            _ => return Err(campo.desconocido()),
        }
    }
    if !archivos_env.is_empty() {
        let mut valores = Vec::new();
        let mut unset = Vec::new();
        for archivo in archivos_env {
            match leer_env(&archivo.ruta)? {
                Some(texto) => yaml::env_file(&texto, variables, &mut valores, &mut unset, archivo.raw)?,
                None if !archivo.requerido => (),
                None => return Err(format!("env_file: archivo requerido inexistente: {}", archivo.ruta)),
            }
        }
        // Explicit environment wins independently of YAML declaration order.
        for par in &s.entorno {
            let (k, v) = par.split_once('=').ok_or("environment requiere CLAVE=VALOR")?;
            unset.retain(|nombre| nombre != k);
            yaml::poner_variable(&mut valores, k, v.into());
        }
        for k in &s.entorno_unset {
            valores.retain(|(nombre, _)| nombre != k);
            if !unset.contains(k) { unset.push(k.clone()); }
        }
        s.entorno_unset = unset;
        s.entorno = valores.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
    }
    if let Some(n) = deploy.2 {
        if s.replicas.is_some_and(|m| m != n) {
            return Err("scale contradice deploy.replicas".into());
        }
        s.replicas = Some(n);
    }
    if let Some(memoria) = deploy.0 {
        if memoria_definida && s.mem_mib != memoria {
            return Err("deploy.resources.limits.memory contradice el límite de memoria del servicio".into());
        }
        s.mem_mib = memoria;
    }
    if let Some(cpu) = deploy.1 {
        if cpu_definida && s.cpu_pct != cpu {
            return Err("deploy.resources.limits.cpus contradice el límite de CPU del servicio".into());
        }
        s.cpu_pct = cpu;
    }
    nombre_valido(&s.contenedor)?;
    if s.imagen.is_empty() {
        if s.build.is_none() {
            return Err("falta image o build".into());
        }
        s.imagen = s.contenedor.clone();
    }
    if s.imagen == "minima" && s.build.is_some() {
        return Err("minima es una base reservada".into());
    }
    if s.red != Red::Propia && (!s.tcp.is_empty() || !s.udp.is_empty()) {
        return Err("ports necesita network_mode propia".into());
    }
    if s.red == Red::Propia && s.redes.is_empty() {
        s.redes.push(format!("{proyecto}:default"));
    } else if s.red != Red::Propia && !s.redes.is_empty() {
        return Err("networks requiere red propia".into());
    }
    if s.cpu_pct > 100 {
        return Err("cpu_pct fuera de 0-100".into());
    }
    if s.entrypoint.as_ref().is_some_and(Vec::is_empty) && s.comando.is_empty() {
        return Err("entrypoint vacío requiere command explícito".into());
    }
    if !s.v12_mounts.is_empty() && (s.imagen=="minima" || s.disco_mib!=0 || !s.volumenes.is_empty() || !s.binds.is_empty() || !s.archivos_ro.is_empty()) {
        return Err("montajes v12 requieren imagen con capas y excluyen cuota lógica global y exportaciones legacy".into());
    }
    if s.v12_storage.is_some() && (s.imagen=="minima" || !s.binds.is_empty() || !s.archivos_ro.is_empty() || s.volumenes.iter().any(|(n,_)|!s.volumenes_ro.contains(n))) {
        return Err("cuota v12 requiere imagen con capas y excluye exportaciones y volúmenes escribibles".into());
    }
    crate::bind::validar_conjunto(&s.binds, &s.volumenes)?;
    Ok(s)
}

fn ordenar(mut pendientes: Vec<Servicio>) -> Result<Vec<Servicio>, String> {
    let mut nombres = Vec::new();
    let mut ips = Vec::new();
    let mut puertos = Vec::new();
    for s in &pendientes {
        if nombres.contains(&&s.contenedor) {
            return Err(format!("contenedor duplicado «{}»", s.contenedor));
        }
        nombres.push(&s.contenedor);
        if s.red == Red::Propia {
            let ip = ip_de_red(&s.contenedor);
            if ips.contains(&ip) {
                return Err(format!(
                    "subred repetida, cambia container_name de «{}»",
                    s.nombre
                ));
            }
            ips.push(ip);
        }
        for (protocolo, lista) in [("tcp", &s.tcp), ("udp", &s.udp)] {
            for &(host, _) in lista {
                if puertos.contains(&(protocolo, host)) {
                    return Err(format!("puerto del host repetido {host}/{protocolo}"));
                }
                puertos.push((protocolo, host));
            }
        }
        for dep in &s.depende {
            // The project lock serializes startup and supervisor retries.
            // A completion barrier may only wait for a one-shot job.
            if s.esperar_exito.contains(dep)
                && pendientes.iter().any(|otro| otro.nombre == *dep && otro.reiniciar)
            {
                return Err(format!("«{dep}» requiere restart: no para esperar su salida"));
            }
            if s.esperar_salud.contains(dep)
                && !pendientes
                    .iter()
                    .any(|otro| otro.nombre == *dep && otro.salud.is_some())
            {
                return Err(format!("«{dep}» necesita healthcheck"));
            }
            if !pendientes.iter().any(|otro| otro.nombre == *dep) {
                return Err(format!("«{}» depende de «{dep}», que no existe", s.nombre));
            }
        }
    }
    let mut orden: Vec<Servicio> = Vec::new();
    while !pendientes.is_empty() {
        let i = pendientes
            .iter()
            .position(|s| {
                s.depende
                    .iter()
                    .all(|d| orden.iter().any(|otro| otro.nombre == *d))
            })
            .ok_or_else(|| {
                format!(
                    "ciclo en depends_on entre servicios pendientes de «{}»",
                    pendientes[0].nombre
                )
            })?;
        orden.push(pendientes.remove(i));
    }
    Ok(orden)
}

/// Merge an ordered set of Compose documents before validating the project.
/// Unsupported merge operations fail explicitly instead of dropping entries.
pub fn parsear_archivos(
    textos: &[&str],
    directorio: &str,
    proyecto: Option<&str>,
    dotenv: &str,
    entorno: &str,
) -> Result<Proyecto, String> {
    parsear_archivos_con_env_file(textos, directorio, proyecto, dotenv, entorno, |_| {
        Err("env_file requiere un lector de archivos".into())
    })
}

/// Resolve env_file through an explicit caller-supplied reader (no I/O in core).
/// Only Ok(None) denotes a missing file; permission and I/O errors must be Err.
pub fn parsear_archivos_con_env_file(
    textos: &[&str],
    directorio: &str,
    proyecto: Option<&str>,
    dotenv: &str,
    entorno: &str,
    leer_env: impl FnMut(&str) -> Result<Option<String>, String>,
) -> Result<Proyecto, String> {
    parsear_archivos_seleccionados(textos, directorio, proyecto, dotenv, entorno, &[], &[], leer_env)
}

/// COMPOSE_PROFILES follows the same project .env/host precedence as
/// interpolation; explicit CLI profiles replace the default list.
pub fn perfiles_entorno(dotenv: &str, entorno: &str) -> Result<Vec<String>, String> {
    let vars = yaml::variables(dotenv, entorno)?;
    let valor = vars.iter().rev().find(|(k, _)| k == "COMPOSE_PROFILES")
        .map(|(_, v)| v.as_str()).unwrap_or("");
    Ok(valor.split(',').map(str::trim).filter(|v| !v.is_empty()).map(String::from).collect())
}

/// Select active profiles, or explicitly targeted services plus dependencies.
/// Inactive service env_file entries are not read.
#[allow(clippy::too_many_arguments)]
pub fn parsear_archivos_seleccionados(
    textos: &[&str],
    directorio: &str,
    proyecto: Option<&str>,
    dotenv: &str,
    entorno: &str,
    perfiles: &[&str],
    objetivos: &[&str],
    leer_env: impl FnMut(&str) -> Result<Option<String>, String>,
) -> Result<Proyecto, String> {
    parsear_seleccion(textos, directorio, proyecto, dotenv, entorno, perfiles,
        Seleccion::ConDependencias(objetivos), leer_env)
}

#[derive(Clone, Copy)]
pub enum Seleccion<'a> {
    ConDependencias(&'a [&'a str]),
    Solo(&'a str),
}

#[allow(clippy::too_many_arguments)]
pub fn parsear_seleccion(
    textos: &[&str],
    directorio: &str,
    proyecto: Option<&str>,
    dotenv: &str,
    entorno: &str,
    perfiles: &[&str],
    seleccion: Seleccion<'_>,
    mut leer_env: impl FnMut(&str) -> Result<Option<String>, String>,
) -> Result<Proyecto, String> {
    match textos {
        [] => Err("falta un archivo Compose".into()),
        [texto] => parsear_impl(texto, directorio, proyecto, dotenv, entorno, perfiles, seleccion, &mut leer_env),
        _ => {
            let unido = overlay::combinar(textos, dotenv, entorno)?;
            // Overlay values are already quoted, but env_file values still
            // need the original project interpolation variables.
            parsear_impl(&unido, directorio, proyecto, dotenv, entorno, perfiles, seleccion, &mut leer_env)
        }
    }
}

/// El nombre explícito (-p) prevalece sobre name y el directorio del fichero.
pub fn parsear(texto: &str, directorio: &str, proyecto: Option<&str>) -> Result<Proyecto, String> {
    parsear_con_entorno(texto, directorio, proyecto, "", "")
}

pub fn parsear_con_entorno(
    texto: &str,
    directorio: &str,
    proyecto: Option<&str>,
    dotenv: &str,
    entorno: &str,
) -> Result<Proyecto, String> {
    parsear_impl(texto, directorio, proyecto, dotenv, entorno, &[], Seleccion::ConDependencias(&[]), &mut |_| {
        Err("env_file requiere un lector de archivos".into())
    })
}

#[allow(clippy::too_many_arguments)]
fn parsear_impl(
    texto: &str,
    directorio: &str,
    proyecto: Option<&str>,
    dotenv: &str,
    entorno: &str,
    perfiles: &[&str],
    alcance: Seleccion<'_>,
    leer_env: &mut impl FnMut(&str) -> Result<Option<String>, String>,
) -> Result<Proyecto, String> {
    let variables = yaml::variables(dotenv, entorno)?;
    let expandido = yaml::expandir_anclas(texto)?;
    let lineas = yaml::lineas(&expandido, &variables)?;
    let mut redes = Vec::new();
    let campos = yaml::mapa(&lineas)?;
    let mut nombre = String::from(directorio);
    let mut servicios = None;
    let mut declaraciones = Vec::new();
    for c in &campos {
        match c.clave {
            "name" => nombre = c.texto()?,
            "services" => servicios = Some(c.mapa()?),
            "networks" => {
                for red in c.mapa()? {
                    nombre_valido(red.clave)?;
                    if !red.mapa()?.is_empty() {
                        return Err("declara cada red con {}".into());
                    }
                    redes.push(red.clave);
                }
            }
            "volumes" => declaraciones = c.mapa()?,
            "secrets" | "configs" => (),
            "version" => {
                c.texto()?;
            }
            k if k.starts_with("x-") && !k.starts_with("x-soso-") => (),
            _ => return Err(c.desconocido()),
        }
    }
    if let Some(p) = proyecto {
        nombre = p.into();
    }
    nombre_valido(&nombre).map_err(|e| format!("proyecto: {e} (usa -p)"))?;
    let mut volumenes = Vec::new();
    for v in declaraciones {
        nombre_valido(v.clave)?;
        let mut externo = false;
        let mut nombre_real = None;
        let mut driver = None;
        for campo in v.mapa()? {
            match campo.clave {
                "external" => externo = campo.texto()?.parse()
                    .map_err(|_| "external requiere true o false")?,
                "name" => nombre_real = Some(campo.texto()?),
                "driver" => driver = Some(campo.texto()?),
                _ => return Err(campo.desconocido()),
            }
        }
        if let Some(d) = driver {
            if externo || d != "local" {
                return Err("driver sólo admite local en volúmenes gestionados".into());
            }
        }
        let real = nombre_real.unwrap_or_else(|| {
            if externo {
                v.clave.into()
            } else {
                format!("{nombre}-{}", v.clave)
            }
        });
        nombre_valido(&real)?;
        if volumenes.iter().any(|v: &Volumen| v.nombre == real) {
            return Err(format!("volumen duplicado «{real}»"));
        }
        volumenes.push(Volumen {
            clave: v.clave.into(),
            nombre: real,
            externo,
        });
    }
    let servicios = servicios.ok_or("falta services")?;
    if servicios.is_empty() {
        return Err("services está vacío".into());
    }
    let plan = recursos::desde_campos(&campos)?;
    let solo = matches!(alcance, Seleccion::Solo(_));
    let seleccion = perfiles::seleccionar(&servicios, perfiles, alcance)?;
    let parcial = solo || seleccion.len() != servicios.len();
    let mut lista = Vec::new();
    for c in seleccion {
        let mut s = servicio(&c, &nombre, &volumenes, &redes, &variables, leer_env)
            .map_err(|e| format!("servicio «{}»: {e}", c.clave))?;
        // This one-off has no startup barriers. Its omitted dependencies
        // must never reach service materialization or the env_file reader.
        if solo {
            s.depende.clear();
            s.esperar_salud.clear();
            s.esperar_exito.clear();
        }
        for g in plan.grants.iter().filter(|g| g.servicio == s.nombre) {
            if g.modo != 0o444 { return Err("el sistema clásico sólo admite mode 0444".into()); }
            let r = plan.recursos.iter().find(|r| r.tipo == g.tipo && r.nombre == g.recurso)
                .ok_or("recurso no declarado")?;
            s.archivos_ro.push((r.archivo.trim_start_matches("./").into(), g.destino.clone()));
        }
        lista.push(s);
    }
    if lista.is_empty() {
        return Err("no hay servicios activos; selecciona un perfil".into());
    }
    // Do not create/check volumes used exclusively by inactive services.
    // Preserve historical behavior for a complete unfiltered project.
    if parcial {
        volumenes.retain(|v| lista.iter().any(|s| s.volumenes.iter().any(|(n, _)| n == &v.nombre)));
    }
    let mut declarados = Vec::new();
    for campo in &servicios {
        for c in campo.mapa()? {
            if c.clave == "profiles" { declarados.extend(c.lista()?); }
        }
    }
    declarados.sort();
    declarados.dedup();
    Ok(Proyecto {
        perfiles: declarados,
        nombre,
        servicios: ordenar(lista)?,
        volumenes,
    })
}

/// Locate the last N lines without loading the complete stream. Ignore a
/// terminating newline only at the actual end, never at a block boundary.
pub fn inicio_log<E>(fin: i64, mut lineas: usize, mut leer: impl FnMut(i64, &mut [u8]) -> Result<(), E>) -> Result<i64, E> {
    if lineas == 0 { return Ok(fin); }
    let mut bloque = [0u8; 4096];
    let mut pos = fin;
    while pos > 0 {
        let n = pos.min(bloque.len() as i64) as usize;
        pos -= n as i64;
        leer(pos, &mut bloque[..n])?;
        for i in (0..n).rev() {
            if bloque[i] == b'\n' && pos + (i as i64) < fin - 1 {
                lineas -= 1;
                if lineas == 0 { return Ok(pos + i as i64 + 1); }
            }
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cola_de_log_por_bloques() {
        let cola = |datos: &[u8], n| inicio_log(datos.len() as i64, n, |pos, buf| {
            let i = pos as usize;
            buf.copy_from_slice(&datos[i..i + buf.len()]);
            Ok::<(), ()>(())
        }).unwrap();
        assert_eq!(cola(b"", 2), 0);
        assert_eq!(cola(b"a\nb", 0), 3);
        assert_eq!(cola(b"a\nb", 1), 2);
        assert_eq!(cola(b"a\nb\n", 1), 2);
        assert_eq!(cola(b"a\n\n", 1), 2);
        assert_eq!(cola(b"a\nb\n", 3), 0);
        let mut largo = alloc::vec![b'x'; 4098];
        largo[1] = b'\n';
        assert_eq!(cola(&largo, 1), 2);
        assert!(inicio_log(1, 1, |_, _| Err(())).is_err());
    }

    #[test]
    fn env_file_orden_precedencia_y_aislamiento() {
        let base = "services:\n  app:\n    image: minima\n    environment:\n      MODE: explicit\n      EMPTY: ''\n    env_file: base.env\n  other:\n    image: minima\n";
        let overlay = "services:\n  app:\n    env_file: [prod.env, final.env]\n";
        let mut vistos = Vec::new();
        let p = parsear_archivos_con_env_file(&[base, overlay], "demo", None, "GLOBAL=project\n", "PRIVATE=host\n", |ruta| {
            vistos.push(String::from(ruta));
            Ok(Some(match ruta {
                "base.env" => "MODE=base\nA=one\nEMPTY=nonempty\nLITERAL='$GLOBAL'\n",
                "prod.env" => "MODE=prod\nA=two\nB=$A-$GLOBAL\n",
                "final.env" => "EMPTY=still-nonempty\nC=\"a # b\"\n",
                _ => return Err("archivo inexistente".into()),
            }.into()))
        }).unwrap();
        assert_eq!(vistos, ["base.env", "prod.env", "final.env"]);
        assert_eq!(p.servicios[0].entorno, ["MODE=explicit", "A=two", "EMPTY=", "LITERAL=$GLOBAL", "B=two-project", "C=a # b"]);
        assert!(p.servicios[1].entorno.is_empty());
    }

    #[test]
    fn environment_unset_y_passthrough_sin_fugas() {
        let base = "services:\n  app:\n    image: minima\n    env_file: [one.env, two.env]\n    environment:\n      INHERIT:\n      DROP: null\n      EMPTY: ''\n      RESTORE: final\n  other:\n    image: minima\n";
        let overlay = "services:\n  app:\n    environment: [EXTRA, MISSING, EMPTY=]\n";
        let p = parsear_archivos_con_env_file(&[base, overlay], "demo", None, "INHERIT=project\n", "INHERIT=host\nEXTRA=explicit\nPRIVATE=not-exported\n", |ruta| {
            Ok(Some(match ruta {
                "one.env" => "OLD=value\nDROP=from-file\nRESTORE=from-file\n",
                "two.env" => "OLD\nRESTORE\nFILE_EMPTY=\n",
                _ => return Err("unexpected file".into()),
            }.into()))
        }).unwrap();
        let s = &p.servicios[0];
        for v in ["INHERIT=host", "EXTRA=explicit", "EMPTY=", "RESTORE=final", "FILE_EMPTY="] {
            assert!(s.entorno.iter().any(|e| e == v), "{v}");
        }
        assert!(s.entorno_unset.iter().any(|k| k == "OLD"));
        assert!(s.entorno_unset.iter().any(|k| k == "DROP"));
        assert!(s.entorno_unset.iter().any(|k| k == "MISSING"));
        assert!(!s.entorno_unset.iter().any(|k| k == "RESTORE"));
        assert!(!s.entorno.iter().any(|v| v.starts_with("PRIVATE=")));
        assert!(p.servicios[1].entorno.is_empty());
    }

    #[test]
    fn env_file_largo_raw_y_opcional() {
        let yaml = "services:\n  app:\n    image: minima\n    env_file:\n      - path: absent.env\n        required: false\n      - path: raw.env\n        format: raw\n      - last.env\n";
        let p = parsear_archivos_con_env_file(&[yaml], "demo", None, "", "SECRET=host\n", |ruta| {
            match ruta {
                "absent.env" => Ok(None),
                "raw.env" => Ok(Some("RAW=\"\x24SECRET\" # kept\nEMPTY=\nSPACES=  keep  \n".into())),
                "last.env" => Ok(Some("OTHER=normal # ignored\n".into())),
                _ => Err("unexpected file".into()),
            }
        }).unwrap();
        assert_eq!(p.servicios[0].entorno, ["RAW=\"\x24SECRET\" # kept", "EMPTY=", "SPACES=  keep  ", "OTHER=normal"]);
        assert!(parsear_archivos_con_env_file(&[yaml], "demo", None, "", "", |_| Err("permission denied".into())).is_err());
        let required = yaml.replace("required: false", "required: true");
        assert!(parsear_archivos_con_env_file(&[&required], "demo", None, "", "", |_| Ok(None)).is_err());
        for malformed in [yaml.replace("format: raw", "format: other"), yaml.replace("required: false", "required: maybe"), yaml.replace("path: raw.env", "unknown: raw.env")] {
            assert!(parsear_archivos_con_env_file(&[&malformed], "demo", None, "", "", |_| Ok(None)).is_err());
        }
    }

    #[test]
    fn env_file_falla_sin_divulgar_valores() {
        let yaml = "services:\n  app:\n    image: minima\n    env_file: secret.env\n";
        assert!(parsear(yaml, "demo", None).is_err());
        assert!(parsear_archivos_con_env_file(&[yaml], "demo", None, "", "", |_| Err("archivo inexistente".into())).is_err());
        for texto in ["SOCKER=secret", "BAD KEY", "A=${MISSING:?secret}", "A=\"secret", "A=\"secret\\nnewline\""] {
            let error = parsear_archivos_con_env_file(&[yaml], "demo", None, "", "", |_| Ok(Some(texto.into()))).err().unwrap();
            assert!(!error.contains("secret"), "{error}");
        }
    }

    #[test]
    fn compose_referencias_oci() {
        for imagen in ["nginx:alpine", "docker.io/library/postgres:17",
                       "ghcr.io/team/app:v2", "localhost:5000/app:RC_1"] {
            let yaml = format!("services:\n  app:\n    image: {imagen}\n");
            let p = parsear(&yaml, "demo", None).unwrap();
            assert_eq!(p.servicios[0].imagen, imagen);
        }
        let digest = format!("alpine@sha256:{}", "a".repeat(64));
        let yaml = format!("services:\n  app:\n    image: {digest}\n");
        assert_eq!(parsear(&yaml, "demo", None).unwrap().servicios[0].imagen, digest);
        for imagen in ["../alpine", "/bin", "foo:bad:tag", "host:0/repo", "foo@sha256:123"] {
            let yaml = format!("services:\n  app:\n    image: {imagen}\n");
            assert!(parsear(&yaml, "demo", None).is_err(), "{imagen}");
        }
    }

    #[test]
    fn volumen_compose_nombre_externo_y_rw() {
        let yaml = r#"services:
  app:
    image: minima
    volumes:
      - datos:/datos:rw
      - compartido:/externo
volumes:
  datos:
    name: volumen-datos
    driver: local
  compartido:
    external: true
    name: volumen-existente
"#;
        let p = parsear(yaml, "demo", None).unwrap();
        assert_eq!(p.volumenes[0].nombre, "volumen-datos");
        assert!(!p.volumenes[0].externo);
        assert_eq!(p.volumenes[1].nombre, "volumen-existente");
        assert!(p.volumenes[1].externo);
        assert_eq!(p.servicios[0].volumenes[0].0, "volumen-datos");
        let ro = parsear(&yaml.replace(":rw", ":ro"), "demo", None).unwrap();
        assert_eq!(ro.servicios[0].volumenes_ro, ["volumen-datos"]);
        assert!(p.servicios[0].volumenes_ro.is_empty());
        for (de, a) in [
            ("datos:/datos", "./datos:/datos"),
            ("driver: local", "driver: nfs"),
            ("name: volumen-existente", "name: ../otro"),
            ("name: volumen-existente", "name: volumen-datos"),
            ("external: true", "external: true\n    driver: local"),
        ] {
            assert!(parsear(&yaml.replace(de, a), "demo", None).is_err(), "{a}");
        }
    }

    #[test]
    fn compose_sintaxis_larga_volumenes_y_puertos() {
        let yaml = r#"services:
  app:
    image: minima
    volumes:
      - type: volume
        source: datos
        target: /datos
        read_only: false
      - extra:/extra
    ports:
      - target: 80
        published: "8080"
      - "8443:443"
      - protocol: udp
        target: 53
        published: "${DNS:-5353}"
volumes:
  datos: {}
  extra: {}
"#;
        let p = parsear(yaml, "demo", None).unwrap();
        let s = &p.servicios[0];
        assert_eq!(s.tcp, [(8080, 80), (8443, 443)]);
        assert_eq!(s.udp, [(5353, 53)]);
        assert_eq!(s.volumenes, [
            (String::from("demo-datos"), String::from("/datos")),
            (String::from("demo-extra"), String::from("/extra")),
        ]);
        let ro = parsear(&yaml.replace("read_only: false", "read_only: true"), "demo", None).unwrap();
        assert_eq!(ro.servicios[0].volumenes_ro, ["demo-datos"]);
        let sin_sangria = yaml.replace("      - ", "    - ")
            .replace("        ", "      ");
        assert!(parsear(&sin_sangria, "demo", None).is_ok());
        for (de, a) in [
            ("type: volume", "type: bind"),
            ("source: datos", "source: ../datos"),
            ("target: /datos", "target: /datos:rw"),
            ("target: /datos", "target: /extra/sub"),
            ("read_only: false", "read_only: maybe"),
            ("read_only: false", "volume:\n          nocopy: true"),
            ("published: \"8080\"", "published: \"8080-8081\""),
            ("published: \"8080\"", "published: 8443"),
            ("published: \"8080\"", "published: 0"),
            ("published: \"8080\"", "host_ip: 127.0.0.1"),
            ("published: \"8080\"", "published: 8080\n        host_ip: 127.0.0.1"),
            ("published: \"8080\"", "published: 8080\n        target: 81"),
            ("protocol: udp", "protocol: sctp"),
        ] {
            assert!(parsear(&yaml.replace(de, a), "demo", None).is_err(), "{a}");
        }
    }

    #[test]
    fn deploy_limits_equivalentes_y_estrictos() {
        let yaml = "services:\n  app:\n    image: minima\n    deploy:\n      resources:\n        limits:\n          cpus: '0.50'\n          memory: 256M\n";
        let p = parsear(yaml, "demo", None).unwrap();
        assert_eq!((p.servicios[0].mem_mib, p.servicios[0].cpu_pct), (256, 50));
        for duplicado in [
            "    mem_limit: 256m\n    cpus: 0.5\n",
            "    mem_mib: 256\n    cpu_pct: 50\n",
        ] {
            assert!(parsear(&format!("{yaml}{duplicado}"), "demo", None).is_ok());
            let antes = yaml.replace("    deploy:", &format!("{duplicado}    deploy:"));
            assert!(parsear(&antes, "demo", None).is_ok());
        }
        for campo in [
            "    mem_limit: 128m\n", "    cpus: 0.25\n", "    mem_mib: 0\n",
            "    cpu_pct: 0\n", "          pids: 20\n",
            "        reservations:\n          memory: 64m\n",
            "      replicas: -1\n",
            "      replicas: 65\n",
        ] {
            assert!(parsear(&format!("{yaml}{campo}"), "demo", None).is_err(), "{campo}");
        }
        for (de, a) in [
            ("256M", "7"), ("256M", "9999999999999999999g"),
            ("'0.50'", "0.001"), ("'0.50'", "2"), ("'0.50'", "-1"),
        ] {
            assert!(parsear(&yaml.replace(de, a), "demo", None).is_err(), "{a}");
        }
        let solo_cpu = yaml.replace("          memory: 256M\n", "");
        let p = parsear(&format!("{solo_cpu}    mem_limit: 128m\n"), "demo", None).unwrap();
        assert_eq!((p.servicios[0].mem_mib, p.servicios[0].cpu_pct), (128, 50));
    }

    #[test]
    fn limites_estandar_compose_sin_redondeos() {
        let yaml = "services:\n  app:\n    image: minima\n    mem_limit: 256m\n    cpus: '0.50'\n";
        let p = parsear(yaml, "demo", None).unwrap();
        assert_eq!((p.servicios[0].mem_mib, p.servicios[0].cpu_pct), (256, 50));
        for (de, a) in [
            ("256m", "7"), ("256m", "9999999999999999999g"),
            ("'0.50'", "0.001"), ("'0.50'", "1.01"),
            ("'0.50'", "-0.5"), ("'0.50'", "1e-2"),
        ] {
            assert!(parsear(&yaml.replace(de, a), "demo", None).is_err(), "{a}");
        }
        assert!(parsear(&format!("{yaml}    mem_mib: 0\n"), "demo", None).is_err());
        assert!(parsear(&format!("{yaml}    cpu_pct: 0\n"), "demo", None).is_err());
        assert_eq!(memoria_mib("1g"), Ok(1024));
        assert_eq!(cpus_pct("1.000"), Ok(100));
        assert_eq!(cpus_pct("0.01"), Ok(1));
    }

    #[test]
    fn yaml_listas_sin_sangria_y_recursos_null() {
        let yaml = r#"services:
  app:
    image: minima
    ports:
    - "8080:80"
    - "5353:53/udp"
    environment:
    - MODE=prod
    volumes:
    - datos:/datos
    networks:
    - privada
networks:
  privada: null
volumes:
  datos: ~
"#;
        let p = parsear(yaml, "demo", None).unwrap();
        let s = &p.servicios[0];
        assert_eq!(s.tcp, [(8080, 80)]);
        assert_eq!(s.udp, [(5353, 53)]);
        assert_eq!(s.entorno, ["MODE=prod"]);
        assert_eq!(s.redes, ["demo:privada"]);
        assert_eq!(s.volumenes, [(String::from("demo-datos"), String::from("/datos"))]);
        assert!(parsear(&yaml.replace("privada: null", "privada: false"), "demo", None).is_err());
        assert!(parsear(&yaml.replace("    - MODE=prod", "    - privileged: true"), "demo", None).is_err());
    }

    #[test]
    fn docker_compose_build_y_extensiones() {
        let yaml = r#"x-documentation: portable
services:
  app:
    build: .
    x-note: example
    x-soso-disco-mib: 32
  worker:
    build:
      context: ./worker
      dockerfile: Worker.Dockerfile
"#;
        let p = parsear(yaml, "demo", None).unwrap();
        assert_eq!(p.servicios[0].build.as_ref().unwrap().fichero, "Dockerfile");
        assert_eq!(p.servicios[0].disco_mib, 32);
        assert_eq!(p.servicios[1].build.as_ref().unwrap().fichero, "Worker.Dockerfile");
        assert!(parsear(&yaml.replace("x-note: example", "privileged: true"), "demo", None).is_err());
        assert!(parsear(&yaml.replace("x-note: example", "x-soso-unknown: true"), "demo", None).is_err());
        assert!(parsear(&yaml.replace("Worker.Dockerfile", "../Dockerfile"), "demo", None).is_err());
    }

    #[test]
    fn orden_salud_red_y_proyecto() {
        let yaml = r#"name: base
services:
  cliente:
    image: minima
    depends_on:
      api:
        condition: service_healthy
    networks: [a, b]
  api:
    image: minima
    restart: always
    networks: [a]
    healthcheck:
      test: [CMD-SHELL, "cat /listo"]
      retries: 4
      start_period: 1m
      timeout: 500ms
      interval: 2s
networks:
  a: {}
  b: {}"#;
        let p = parsear(yaml, "dir", Some("otro")).unwrap();
        let api = &p.servicios[0];
        assert_eq!(api.nombre, "api");
        assert!(api.reiniciar);
        assert_eq!(api.redes, ["otro:a"]);
        let h = api.salud.as_ref().unwrap();
        assert_eq!(h.comando, ["/bin/sosh", "-c", "cat /listo"]);
        assert_eq!(
            (h.intervalo, h.timeout, h.inicio, h.intentos),
            (2000, 500, 60000, 4)
        );
        assert_eq!(p.servicios[1].esperar_salud, ["api"]);
        for (de, a) in [
            ("always", "maybe"),
            ("500ms", "0ms"),
            ("1m", "25h"),
            ("retries: 4", "retries: 0"),
            ("[a, b]", "[a, c]"),
            ("[a, b]", "[a, a]"),
            ("CMD-SHELL", "otro"),
            ("condition: service_healthy", "condition: otro"),
        ] {
            assert!(parsear(&yaml.replace(de, a), "dir", None).is_err(), "{a}");
        }
    }

    #[test]
    fn no_inyecta_yaml() {
        let yaml = r#"services:
  app:
    image: minima
    command: [echo, "${A}", '${A}', "$$${A}", "$${A}"]"#;
        let p = parsear_con_entorno(yaml, "p", None, "A='a, b # c'", "").unwrap();
        assert_eq!(
            p.servicios[0].comando,
            ["echo", "a, b # c", "${A}", "$a, b # c", "${A}"]
        );
        assert_eq!(p.servicios[0].redes, ["p:default"]);
        assert!(parsear_con_entorno(yaml, "p", None, "sin_asignar", "").is_err());
    }

    #[test]
    fn rechaza_conflictos() {
        for opcion in [
            "depends_on: [app]",
            "depends_on: [otro]",
            "image: extra",
            "volumes: [v:/datos]",
            "ports: [123:80, 123:81]",
            "network_mode: compartida\n    networks: [default]",
            "depends_on:\n      app:\n        condition: service_healthy",
        ] {
            let yaml = format!("services:\n  app:\n    image: minima\n    {opcion}");
            assert!(parsear(&yaml, "p", None).is_err(), "{opcion}");
        }
    }
}

#[cfg(test)]
mod v12_storage_tests {
    use super::*;
    #[test]
    fn compose_storage_is_explicit_and_fail_closed() {
        let yaml="services:\n  app:\n    image: alpine\n    storage_opt:\n      soso.metadata-leaves: '2'\n      size: 10G\n";
        let p=parsear(yaml,"demo",None).unwrap();
        assert_eq!(p.servicios[0].v12_storage,Some((None,None,None,Some(2))));
        assert_eq!(p.servicios[0].disco_mib,10240);
        assert!(parsear(&yaml.replace("alpine","minima"),"demo",None).is_err());
        assert!(parsear(&yaml.replace("'2'","'-2'"),"demo",None).is_err());
        assert!(parsear(&(String::from(yaml)+"      size: 1G\n"),"demo",None).is_err());
        assert!(parsear(&yaml.replace("soso.metadata-leaves","unknown"),"demo",None).is_err());
    }
}

#[cfg(test)]
mod v12_compose_mount_tests {
    use super::*;
    #[test]
    fn encrypted_storage_declarations_fail_closed_before_launch(){
        let base="services:\n  app:\n    image: alpine\n";
        for suffix in [
            "    x-soso-encrypted-mounts:\n      - '/data|catalog-id'\n",
            "    x-soso-v12-encrypted-mounts:\n      - '/data|catalog-id'\n",
            "    x-soso-v12-mounts:\n      - '/data|encrypted:catalog-id|/lower'\n",
            "    storage_opt:\n      soso.encrypted: 'true'\n",
            "    storage_opt:\n      soso.physical-reserve: '32'\n",
        ]{
            assert!(parsear(&format!("{base}{suffix}"),"demo",None).is_err());
        }
        let plain=format!("{base}    x-soso-v12-mounts:\n      - '/data|/upper|/lower'\n");
        assert!(parsear(&plain,"demo",None).is_ok());
    }

    #[test]
    fn layered_mounts_parse_and_reject_conflicts() {
        let yaml="services:\n  app:\n    image: alpine\n    x-soso-v12-mounts:\n      - '/data|/upper|/lower'\n      - '/cache|/u2|/l2'\n";
        let p=parsear(yaml,"demo",None).unwrap();
        assert_eq!(p.servicios[0].v12_mounts.len(),2);
        assert!(parsear(&yaml.replace("/cache|","/data|"),"demo",None).is_err());
        assert!(parsear(&yaml.replace("/cache|","/../cache|"),"demo",None).is_err());
        assert!(parsear(&yaml.replace("/cache|","/.socker-ocultos|"),"demo",None).is_err());
        assert!(parsear(&yaml.replace("/cache|","/data/log|"),"demo",None).is_ok());
        // A second declaration is invalid even when the first is empty.
        let empty="services:\n  app:\n    image: alpine\n    x-soso-v12-mounts: []\n";
        assert!(parsear(empty,"demo",None).is_ok());
        assert!(parsear(&(String::from(empty)+"    x-soso-v12-mounts:\n      - '/data|/u|/l'\n"),"demo",None).is_err());
        assert!(parsear(&(String::from(yaml)+"    x-soso-v12-mounts: []\n"),"demo",None).is_err());
        assert!(parsear(&yaml.replace("alpine","minima"),"demo",None).is_err());
        assert!(parsear(&(String::from(yaml)+"    x-soso-disco-mib: 1\n"),"demo",None).is_err());
    }
}

#[cfg(test)]
mod v12_launch_tests {
    use super::*;
    use crate::{Base,Manifiesto};
    #[test]
    fn launch_requires_exact_storage_and_mounts() {
        let yaml="services:\n  app:\n    image: alpine\n    storage_opt:\n      soso.data-blocks: '0'\n      soso.metadata-items: '32'\n    x-soso-v12-mounts:\n      - '/data|/upper|/lower'\n";
        let p=parsear(yaml,"demo",None).unwrap();
        let s=&p.servicios[0];
        let mut m=Manifiesto::nuevo(&s.contenedor,Base::Vacia);
        m.capas.push("/image".into());
        assert!(validar_almacenamiento_v12(s,&m,Some("/image")).is_err());
        m.set_v12_storage(s.v12_storage).unwrap();
        m.set_v12_mounts(&s.v12_mounts).unwrap();
        assert!(validar_almacenamiento_v12(s,&m,Some("/image")).is_ok());
        assert!(validar_almacenamiento_v12(s,&m,Some("/other")).is_err());
        m.set_v12_storage(None).unwrap();
        assert!(validar_almacenamiento_v12(s,&m,Some("/image")).is_err());
        m.set_v12_storage(s.v12_storage).unwrap();
        m.set_v12_mounts(&["/data|/other|/lower".into()]).unwrap();
        assert!(validar_almacenamiento_v12(s,&m,Some("/image")).is_err());
        m.set_v12_mounts(&s.v12_mounts).unwrap();
        m.set_v12_mounts(&[]).unwrap();
        assert!(validar_almacenamiento_v12(s,&m,Some("/image")).is_err());
    }
}
