//! socker: contenedores de soso (`docs/PLAN-CONTENEDORES.md`).
//!
//! Reglas puras, sin E/S: manifiesto `SOCKER v1` (C0/C1), `SOCKER v2` (C2,
//! con `capa=`) y `SOCKER v3` (C7, con `red=propia` y `publicar=`), nombres
//! válidos y el layout en disco. Compartido entre `/bin/socker` (invitado) y
//! las pruebas de host.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub mod compose;
pub mod bind;
pub mod image_ref;
pub mod registry;
pub mod oci_manifest;
pub mod oci_layer;
pub mod oci_tar;
pub mod oci_tree;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Primera línea del manifiesto v1 (C0/C1, sin capas).
pub const MAGIC: &str = "SOCKER v1";
/// Primera línea del manifiesto v2 (C2): añade `capa=` repetible. Se lee
/// también v1 (sin capas) para no romper contenedores ya creados.
pub const MAGIC2: &str = "SOCKER v2";
/// Primera línea del manifiesto v3 (C7): añade `red=propia` y `publicar=`.
/// v1 y v2 se siguen leyendo y, sin red propia, se siguen escribiendo.
pub const MAGIC3: &str = "SOCKER v3";
/// v4 requires a reader aware of read-only volume declarations.
pub const MAGIC4: &str = "SOCKER v4";
pub const MAGIC5: &str = "SOCKER v5";
/// Red del contenedor. `Compartida` es la de C3–C6: la NIC y la IP del host,
/// con bucle local propio y, si hay `ip=`, una dirección alias en la misma
/// subred. `Propia` (C7) le da una subred virtual suya, fuera de la LAN.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Red {
    Compartida,
    Propia,
}

impl Red {
    pub fn parse(s: &str) -> Option<Red> {
        match s {
            "compartida" | "host" => Some(Red::Compartida),
            "propia" | "virtual" | "aislada" => Some(Red::Propia),
            _ => None,
        }
    }
    pub fn como_texto(&self) -> &'static str {
        match self {
            Red::Compartida => "compartida",
            Red::Propia => "propia",
        }
    }
}
/// Donde viven los contenedores: uno por subdirectorio.
pub const DIR_CONTENEDORES: &str = "/var/contenedores";
/// Donde viven las imágenes C2: árboles de solo lectura compartidos.
pub const DIR_IMAGENES: &str = "/var/imagenes";
/// Volúmenes persistentes gestionados por socker, separados de los contenedores.
pub const DIR_VOLUMENES: &str = "/var/volumenes";
pub fn volumen(nombre: &str) -> String { format!("{DIR_VOLUMENES}/{nombre}") }
pub fn datos_volumen(nombre: &str) -> String { format!("{}/{}/datos", DIR_VOLUMENES, nombre) }

/// Decode only named mounts; bind mounts and unknown options fail closed.
pub fn modo_volumen(spec: &str) -> Result<(&str, bool), String> {
    let (base, ro) = if let Some(base) = spec.strip_suffix(":ro") {
        (base, true)
    } else {
        (spec.strip_suffix(":rw").unwrap_or(spec), false)
    };
    let (nombre, destino) = base.split_once(':').ok_or("se esperaba NOMBRE:/ruta[:ro|rw]")?;
    nombre_valido(nombre)?;
    if destino.contains([':', '|']) || destino.trim() != destino {
        return Err("destino de montaje no válido".into());
    }
    Ok((base, ro))
}

/// Misma validación para la CLI, el manifiesto y Compose.
pub fn agregar_volumen(volumenes: &mut Vec<(String, String)>, v: &str) -> Result<(), String> {
    let (nombre, destino) = v.split_once(':').ok_or("se esperaba NOMBRE:/ruta")?;
    nombre_valido(nombre)?;
    capa_valida(destino)?;
    if destino == "/" || destino == "/models" || destino.starts_with("/models/") {
        return Err(format!("destino de volumen no válido: «{destino}»"));
    }
    if volumenes.iter().any(|(n, d)| {
        n == nombre || d == destino || destino.starts_with(&format!("{d}/"))
            || d.starts_with(&format!("{destino}/"))
    }) {
        return Err(format!("volumen repetido o destinos solapados: «{v}»"));
    }
    volumenes.push((nombre.into(), destino.into()));
    Ok(())
}
/// Código de salida de los errores del propio socker (como `docker run`): no
/// se confunde con el de un programa de dentro, que va de 0 a 255 pero en la
/// práctica usa 0, 1, 2, 127 y 128+señal.
pub const CODIGO_ERROR: u8 = 125;
/// Programa por defecto si el manifiesto no dice otro.
pub const COMANDO_POR_DEFECTO: &str = "/bin/sosh";
/// Entorno por defecto dentro del contenedor.
pub const ENTORNO_POR_DEFECTO: [&str; 2] = ["HOME=/", "PATH=/bin:/sbin"];

/// Binarios que copia la base `minima`: la shell y las coreutils. Son ELF
/// estáticos, así que no hace falta `/lib`. Lo que falte en el sistema se
/// salta sin error (una imagen de pruebas puede no traer alguno).
pub const BASE_MINIMA: &[&str] = &[
    "sosh", "ls", "cat", "echo", "mkdir", "rm", "cp", "mv", "grep", "find", "head", "tail",
    "wc", "stat", "diff", "hexdump", "ps", "kill", "uname", "log", "socker-prueba",
];

/// Ruta del contenedor y de sus partes.
pub fn dir(nombre: &str) -> String {
    format!("{DIR_CONTENEDORES}/{nombre}")
}
pub fn manifiesto(nombre: &str) -> String {
    format!("{DIR_CONTENEDORES}/{nombre}/contenedor.txt")
}
pub fn raiz(nombre: &str) -> String {
    format!("{DIR_CONTENEDORES}/{nombre}/rootfs")
}
pub fn estado(nombre: &str) -> String {
    format!("{DIR_CONTENEDORES}/{nombre}/estado")
}
pub fn fichero_pid(nombre: &str) -> String {
    format!("{DIR_CONTENEDORES}/{nombre}/estado/pid")
}
pub fn fichero_log(nombre: &str) -> String {
    format!("{DIR_CONTENEDORES}/{nombre}/estado/log")
}

/// Un nombre es un componente de ruta corto y sin sorpresas: letras ASCII,
/// dígitos, `-`, `_` y `.`, sin empezar por `.` ni `-`.
pub fn nombre_valido(nombre: &str) -> Result<(), String> {
    if nombre.is_empty() || nombre.len() > 64 {
        return Err("el nombre debe tener entre 1 y 64 caracteres".into());
    }
    let primero = nombre.as_bytes()[0];
    if primero == b'.' || primero == b'-' {
        return Err(format!("el nombre «{nombre}» no puede empezar por «.» ni «-»"));
    }
    if let Some(c) = nombre
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
    {
        return Err(format!("carácter no válido en el nombre: «{c}»"));
    }
    Ok(())
}

/// Valida una ruta de capa C2 del manifiesto: absoluta, normalizada (sin
/// componentes `.`/`..` ni vacíos), sin `/` final salvo la propia `/`, y sin
/// saltos de línea. La existencia como directorio la comprueba quien la usa
/// (en el host no se puede; el kernel revalida al lanzar).
pub fn capa_valida(ruta: &str) -> Result<String, String> {
    if ruta.is_empty() || !ruta.starts_with('/') {
        return Err(format!("capa debe ser una ruta absoluta: «{ruta}»"));
    }
    if ruta.contains('\n') || ruta.contains('\r') {
        return Err(format!("capa con salto de línea: «{ruta}»"));
    }
    if ruta.len() > 1 && ruta.ends_with('/') {
        return Err(format!("capa sin barra final: «{ruta}»"));
    }
    if ruta == "/" {
        return Ok(ruta.to_string());
    }
    for comp in ruta[1..].split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return Err(format!("capa no normalizada: «{ruta}»"));
        }
    }
    Ok(ruta.to_string())
}

/// Parsea una IPv4 con puntos (`a.b.c.d`) y la valida para `ip=` (C5):
/// usable como dirección propia — ni la no especificada, ni loopback, ni
/// multicast/reservada, ni el broadcast. Que esté en la subred de la
/// interfaz lo comprueba el kernel al registrarla (con la interfaz manda
/// la prefijo del host).
pub fn parsear_ip(texto: &str) -> Result<[u8; 4], String> {
    let mut ip = [0u8; 4];
    let mut partes = texto.split('.');
    for slot in ip.iter_mut() {
        let Some(p) = partes.next() else {
            return Err(format!("ip no vale (faltan octetos): «{texto}»"));
        };
        if p.is_empty() || p.len() > 3 || (p.len() > 1 && p.starts_with('0')) {
            return Err(format!("ip no vale (octeto «{p}»): «{texto}»"));
        }
        *slot = p
            .parse()
            .map_err(|_| format!("ip no vale (octeto «{p}»): «{texto}»"))?;
    }
    if partes.next().is_some() {
        return Err(format!("ip no vale (sobran octetos): «{texto}»"));
    }
    if ip == [0; 4] || ip[0] == 127 || ip[0] >= 224 || ip == [255; 4] {
        return Err(format!("ip no usable como dirección propia: «{texto}»"));
    }
    Ok(ip)
}

/// `a.b.c.d` de una IPv4, para el manifiesto y el bloque de raíz.
pub fn texto_ip(ip: [u8; 4]) -> String {
    format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3])
}

/// Dirección de la subred virtual de un contenedor (C7), derivada de su
/// **nombre**: estable entre `socker run` y `socker run` (el pid de la
/// semilla cambia en cada lanzamiento y con él cambiaría la dirección).
/// `10.<hash alto>.<hash bajo>.2/30`, con la puerta en `.1`; 10/8 es privado
/// y no choca con la LAN. Dos nombres que coincidan en el hash de 16 bits
/// chocan: el kernel rechaza la segunda subred con `EADDRINUSE`.
pub fn ip_de_red(nombre: &str) -> [u8; 4] {
    // FNV-1a de 32 bits, recortado a 16: barato y sin dependencias.
    let mut h: u32 = 0x811c_9dc5;
    for b in nombre.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    [10, (h >> 8) as u8, h as u8, 2]
}

/// Parsea `puerto:puerto` de `publicar=` (C7). Los dos extremos son puertos
/// TCP 1–65535: el de fuera (el del host) y el de dentro del contenedor.
pub fn parsear_publicar(texto: &str) -> Result<(u16, u16), String> {
    let Some((a, b)) = texto.split_once(':') else {
        return Err(format!("publicar espera HOST:CONTENEDOR, no «{texto}»"));
    };
    let puerto = |v: &str, cual: &str| -> Result<u16, String> {
        let p: u16 = v
            .parse()
            .map_err(|_| format!("publicar: {cual} no es un puerto: «{v}»"))?;
        if p == 0 {
            return Err(format!("publicar: {cual} no puede ser 0"));
        }
        Ok(p)
    };
    Ok((puerto(a, "el puerto de fuera")?, puerto(b, "el de dentro")?))
}

/// Añade un mapeo TCP con un puerto único en cada extremo.
pub fn agregar_publicacion(puertos: &mut Vec<(u16, u16)>, texto: &str) -> Result<(), String> {
    let (host, cont) = parsear_publicar(texto)?;
    if puertos.iter().any(|&(h, c)| h == host || c == cont) {
        return Err(format!("publicar: el mapeo {host}:{cont} repite un puerto"));
    }
    puertos.push((host, cont));
    Ok(())
}

/// De qué se llena la raíz al crear el contenedor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Base {
    /// `BASE_MINIMA` copiada de `/bin` del sistema, más un `/etc` vacío.
    Minima,
    /// Árbol vacío: lo llena quien lo crea (p. ej. `socker cp`).
    Vacia,
}

/// Instrucción del dialecto Sockerfile (un stage, sin compatibilidad OCI).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstruccionBuild {
    From(String),
    Copy { origen: String, destino: String },
    Run(String),
    Env { clave: String, valor: String },
    Workdir(String),
    Cmd(Vec<String>),
}

/// Analiza el dialecto documentado de Sockerfile. `RUN` conserva su shell form;
/// `CMD` admite JSON array o shell form (`/bin/sosh -c`).
pub fn parsear_sockerfile(texto: &str) -> Result<Vec<InstruccionBuild>, String> {
    let mut salida = Vec::new();
    let mut hay_from = false;
    for (n, linea) in texto.lines().enumerate() {
        let linea = linea.trim();
        if linea.is_empty() || linea.starts_with('#') {
            continue;
        }
        let (op, resto) = linea.split_once(char::is_whitespace)
            .map(|(a, b)| (a.to_ascii_uppercase(), b.trim()))
            .unwrap_or_else(|| (linea.to_ascii_uppercase(), ""));
        if resto.is_empty() {
            return Err(format!("línea {}: falta el argumento de {op}", n + 1));
        }
        if !hay_from && op != "FROM" {
            return Err(format!("línea {}: la primera instrucción debe ser FROM", n + 1));
        }
        let instruccion = match op.as_str() {
            "FROM" => {
                if hay_from || resto.split_whitespace().count() != 1 {
                    return Err(format!("línea {}: se admite un solo FROM <imagen>", n + 1));
                }
                hay_from = true;
                InstruccionBuild::From(resto.into())
            }
            "COPY" => {
                let mut partes = resto.split_whitespace();
                let origen = partes.next().ok_or_else(|| format!("línea {}: COPY sin origen", n + 1))?;
                let destino = partes.next().ok_or_else(|| format!("línea {}: COPY sin destino", n + 1))?;
                if partes.next().is_some() || origen.starts_with('/')
                    || origen.split('/').any(|p| p == "..")
                    || !ruta_absoluta_simple(destino)
                {
                    return Err(format!("línea {}: COPY requiere origen del contexto y destino absoluto normalizado", n + 1));
                }
                InstruccionBuild::Copy { origen: origen.into(), destino: destino.into() }
            }
            "RUN" => InstruccionBuild::Run(resto.into()),
            "ENV" => {
                let (clave, valor) = resto.split_once('=').ok_or_else(|| {
                    format!("línea {}: ENV requiere CLAVE=VALOR", n + 1)
                })?;
                if !clave_valida(clave) {
                    return Err(format!("línea {}: clave ENV no válida: «{clave}»", n + 1));
                }
                InstruccionBuild::Env { clave: clave.into(), valor: valor.into() }
            }
            "WORKDIR" => {
                if !ruta_absoluta_simple(resto) {
                    return Err(format!("línea {}: WORKDIR debe ser absoluta y normalizada", n + 1));
                }
                InstruccionBuild::Workdir(resto.into())
            }
            "CMD" => InstruccionBuild::Cmd(parsear_cmd(resto).map_err(|e| format!("línea {}: {e}", n + 1))?),
            _ => return Err(format!("línea {}: instrucción Sockerfile desconocida: «{op}»", n + 1)),
        };
        salida.push(instruccion);
    }
    if !hay_from {
        return Err("falta FROM <imagen>".into());
    }
    Ok(salida)
}

fn clave_valida(s: &str) -> bool {
    !s.is_empty() && s.bytes().enumerate().all(|(i, b)| {
        b.is_ascii_alphanumeric() || b == b'_' || i > 0 && b == b'-'
    })
}

fn ruta_absoluta_simple(s: &str) -> bool {
    s == "/" || s.starts_with('/') && !s.ends_with('/') && !s.contains("//")
        && s.split('/').skip(1).all(|p| !p.is_empty() && p != "." && p != "..")
}

fn parsear_cmd(s: &str) -> Result<Vec<String>, String> {
    if !s.starts_with('[') {
        return Ok(alloc::vec![String::from("/bin/sosh"), String::from("-c"), s.into()]);
    }
    let args = lista_json(s)?;
    if args.first().is_none_or(String::is_empty) {
        return Err("CMD JSON vacío".into());
    }
    Ok(args)
}

/// Cadenas JSON para CMD y los escalares con comillas dobles de Compose.
fn lista_json(s: &str) -> Result<Vec<String>, String> {
    let bytes = s.as_bytes();
    let mut i = 1;
    let mut args = Vec::new();
    loop {
        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) { i += 1; }
        if bytes.get(i) == Some(&b']') {
            i += 1;
            break;
        }
        if bytes.get(i) != Some(&b'"') { return Err("CMD JSON requiere una lista de cadenas".into()); }
        i += 1;
        let mut arg = String::new();
        let mut cerrado = false;
        while let Some(&b) = bytes.get(i) {
            i += 1;
            match b {
                b'"' => { cerrado = true; break; }
                b'\\' => {
                    let Some(&esc) = bytes.get(i) else { return Err("escape incompleto en CMD".into()) };
                    i += 1;
                    match esc {
                        b'"' => arg.push('"'), b'\\' => arg.push('\\'), b'/' => arg.push('/'),
                        b'b' => arg.push('\u{8}'), b'f' => arg.push('\u{c}'),
                        b'n' => arg.push('\n'), b'r' => arg.push('\r'), b't' => arg.push('\t'),
                        b'u' => {
                            let hi = leer_hex4(bytes, &mut i).ok_or("escape unicode incompleto en CMD")? as u32;
                            let code = if (0xd800..=0xdbff).contains(&hi) {
                                if bytes.get(i..i + 2) != Some(b"\\u") { return Err("par sustituto inválido en CMD".into()); }
                                i += 2;
                                let lo = leer_hex4(bytes, &mut i).ok_or("par sustituto incompleto en CMD")? as u32;
                                if !(0xdc00..=0xdfff).contains(&lo) { return Err("par sustituto inválido en CMD".into()); }
                                0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00)
                            } else if (0xdc00..=0xdfff).contains(&hi) {
                                return Err("sustituto aislado en CMD".into());
                            } else { hi };
                            arg.push(char::from_u32(code).ok_or("escape unicode inválido en CMD")?);
                        }
                        _ => return Err("escape JSON no admitido en CMD".into()),
                    }
                }
                0..=0x1f => return Err("carácter de control en CMD".into()),
                _ => {
                    let inicio = i - 1;
                    let ch = s[inicio..].chars().next().ok_or("UTF-8 inválido en CMD")?;
                    arg.push(ch);
                    i = inicio + ch.len_utf8();
                }
            }
        }
        if !cerrado { return Err("cadena CMD sin cerrar".into()); }
        args.push(arg);
        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) { i += 1; }
        match bytes.get(i) {
            Some(b',') => {
                i += 1;
                while bytes.get(i).is_some_and(u8::is_ascii_whitespace) { i += 1; }
                if bytes.get(i) == Some(&b']') { return Err("coma final no válida en CMD".into()); }
            }
            Some(b']') => { i += 1; break; }
            _ => return Err("se esperaba «,» o «]» en CMD".into()),
        }
    }
    if !s.as_bytes()[i..].iter().all(u8::is_ascii_whitespace) {
        return Err("CMD JSON vacío o con contenido sobrante".into());
    }
    Ok(args)
}

fn leer_hex4(bytes: &[u8], i: &mut usize) -> Option<u16> {
    let mut valor = 0u16;
    for _ in 0..4 {
        let b = *bytes.get(*i)?;
        *i += 1;
        valor = (valor << 4) | match b {
            b'0'..=b'9' => (b - b'0') as u16,
            b'a'..=b'f' => (b - b'a' + 10) as u16,
            b'A'..=b'F' => (b - b'A' + 10) as u16,
            _ => return None,
        };
    }
    Some(valor)
}

impl Base {
    pub fn parse(s: &str) -> Option<Base> {
        match s {
            "minima" | "mínima" | "sistema" => Some(Base::Minima),
            "vacia" | "vacía" | "scratch" => Some(Base::Vacia),
            _ => None,
        }
    }
    pub fn como_texto(&self) -> &'static str {
        match self {
            Base::Minima => "minima",
            Base::Vacia => "vacia",
        }
    }
}

/// Manifiesto `SOCKER v1`/`v2` (`contenedor.txt`), `clave=valor` como `paquete.txt`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifiesto {
    pub nombre: String,
    pub base: Base,
    /// Programa y argumentos por defecto (`comando=` y `arg=` repetible).
    pub comando: String,
    pub args: Vec<String>,
    /// `KEY=VAL` (`env=` repetible). Vacío = `ENTORNO_POR_DEFECTO`.
    pub env: Vec<String>,
    /// Tope de memoria en MiB (`mem_mib=`; 0 = sin tope, fase C1).
    pub mem_mib: u64,
    /// Cuota de CPU como porcentaje de una ventana (`cpu_pct=`; 0 = sin
    /// cuota, fase C1). 100 = todo el core.
    pub cpu_pct: u64,
    /// Cuota de disco en MiB (`disco_mib=`; 0 = sin cuota, fase C4): lo que
    /// puede ocupar la capa de escritura. Al superarla, el kernel responde
    /// `ENOSPC` a las escrituras dentro del contenedor.
    pub disco_mib: u64,
    /// Dirección IPv4 propia del contenedor (`ip=`; 0.0.0.0 = sin IP propia,
    /// fase C5): la red es compartida con el host pero los `listen`/`bind` de
    /// dentro van forzados a esta dirección, así que dos contenedores pueden
    /// escuchar el mismo puerto en IPs distintas a la vez.
    pub ip: [u8; 4],
    /// Capas de solo lectura bajo la raíz escribible (C2, `capa=` repetible),
    /// de abajo arriba: rutas reales normalizadas (absolutas, sin `.`/`..`,
    /// sin `/` final). Vacía = sin capas, como en C0/C1. La raíz de escritura
    /// sigue siendo `rootfs/` del contenedor.
    pub capas: Vec<String>,
    /// Experimental SosoFS v12 mount specifications, never legacy binds.
    v12_mounts: Vec<String>,
    v12_storage: Option<V12Storage>,
    binds: Vec<(String,String,bool)>,
    /// Red del contenedor (`red=`, C7). `Propia` = subred virtual suya con
    /// la puerta en el kernel; sin alias en la interfaz del host.
    pub red: Red,
    /// Puertos TCP publicados (`publicar=HOST:CONT` repetible, C7): el host
    /// escucha en `HOST` sobre su IP y entrega al `CONT` del contenedor.
    pub publicar: Vec<(u16, u16)>,
    pub publicar_udp: Vec<(u16, u16)>,
    /// Volúmenes persistentes gestionados por socker: (nombre, montaje virtual).
    pub volumenes: Vec<(String, String)>,
    /// Read-only subset, indexed by volume name; all mounts remain in volumenes.
    volumenes_ro: Vec<String>,
}

/// Validate exactly the literal fields accepted by the experimental kernel.
pub fn agregar_v12_mount(mounts:&mut Vec<String>,spec:&str)->Result<(),String> {
    let mut fields=Vec::new();
    for field in spec.split('|'){
        fields.try_reserve(1).map_err(|_|String::from("sin memoria para montaje v12"))?;
        fields.push(field);
    }
    if fields.len()<3 ||
        fields.iter().any(|p|!p.starts_with('/') || *p=="/" || p.len()>4096 ||
            p[1..].split('/').any(|c|c.is_empty() || c=="." || c==".." || c.len()>255 ||
                c.contains(['\0','\r','\n','\t']))) {
        return Err("montaje v12 inválido: DEST|UPPER|LOWER[|LOWER...]".into());
    }
    // Mirror OverlayMountTable's reserved component and byte-length
    // limits on virtual destinations. Physical root identity and DAC
    // remain exclusively the kernel's responsibility.
    if fields[0][1..].split('/').any(|c|c==".socker-ocultos" || c.len()>255) {
        return Err("destino v12 reservado o demasiado largo".into());
    }
    if mounts.iter().any(|m|m.split('|').next()==Some(fields[0])) {
        return Err("destino v12 repetido".into());
    }
    let mut owned=String::new();
    owned.try_reserve_exact(spec.len()).map_err(|_|String::from("sin memoria para montaje v12"))?;
    owned.push_str(spec);
    mounts.try_reserve(1).map_err(|_|String::from("sin memoria para montaje v12"))?;
    mounts.push(owned);
    Ok(())
}
fn validar_v12_mounts(mounts:&[String],layers:&[String],quota:u64,volumes:&[(String,String)],binds:&[(String,String,bool)])->Result<(),String> {
    // Compose already excludes legacy exports with explicitly layered mounts.
    // Keep that boundary independent of destination spelling and mutation order.
    if !mounts.is_empty() && (layers.is_empty() || quota!=0 || !volumes.is_empty() || !binds.is_empty()) {
        return Err("montajes v12 requieren capas de raíz, sin cuota global ni volúmenes o binds legacy".into());
    }
    Ok(())
}

/// Independent driver options; absent fields are unlimited.
pub type V12Storage = (Option<u64>,Option<u64>,Option<u64>,Option<u64>);
pub fn parse_v12_storage(spec:&str)->Result<V12Storage,String> {
    let fields:Vec<&str>=spec.split('|').collect();
    if !(2..=4).contains(&fields.len()) {return Err("v12_storage inválido".into());}
    let mut limits=[None;4];
    for (i,v) in fields.iter().enumerate() {
        if *v!="-" {limits[i]=Some(storage_number(v)?);}
    }
    if limits.iter().all(Option::is_none) {return Err("v12_storage vacío".into());}
    Ok((limits[0],limits[1],limits[2],limits[3]))
}
fn storage_number(s:&str)->Result<u64,String> {
    if s.is_empty() || !s.bytes().all(|b|b.is_ascii_digit()) {return Err("límite inválido".into());}
    s.parse().map_err(|_|"límite fuera de rango".into())
}
pub fn format_v12_storage((a,b,c,d):V12Storage)->String {
    let field=|v:Option<u64>|v.map(|n|format!("{n}")).unwrap_or_else(||String::from("-"));
    format!("{}|{}|{}|{}",field(a),field(b),field(c),field(d))
}
/// Standard Docker driver option interface. Reject unsupported and repeated keys.
pub fn aplicar_storage_opt(disk:&mut Option<u64>,storage:&mut Option<V12Storage>,key:&str,value:&str)->Result<(),String> {
    if key=="size" {
        if disk.is_some(){return Err("storage_opt size repetido".into());}
        let lower=value.to_ascii_lowercase();
        let (number,mult)=if let Some(v)=lower.strip_suffix("gb").or_else(||lower.strip_suffix('g')) {(v,1024)}
            else if let Some(v)=lower.strip_suffix("mb").or_else(||lower.strip_suffix('m')) {(v,1)}
            else {return Err("size requiere MiB o GiB enteros (M/G)".into());};
        let mib=storage_number(number)?.checked_mul(mult).filter(|n|*n>0 && *n<=u64::MAX/(1024*1024)).ok_or("size fuera de rango")?;
        *disk=Some(mib);return Ok(());
    }
    let mut limits=storage.unwrap_or((None,None,None,None));
    let slot=match key {
        "soso.data-blocks"=>&mut limits.0,
        "soso.metadata-items"=>&mut limits.1,
        "soso.cow-blocks"=>&mut limits.2,
        "soso.metadata-leaves"=>&mut limits.3,
        _=>return Err(format!("storage_opt no soportado: {key}")),
    };
    if slot.is_some(){return Err(format!("storage_opt repetido: {key}"));}
    *slot=Some(storage_number(value)?);
    *storage=Some(limits);Ok(())
}

fn validar_v12_storage(storage:Option<V12Storage>,layers:&[String],volumes:&[(String,String)],ro:&[String],binds:&[(String,String,bool)])->Result<(),String> {
    if storage.is_some_and(|v|v==(None,None,None,None)) {return Err("cuota vacía".into());}
    if storage.is_some() && (layers.is_empty() || volumes.iter().any(|(n,_)|!ro.contains(n)) || binds.iter().any(|(_,_,ro)|!*ro)) {
        return Err("cuota v12 requiere capas y excluye volúmenes compartidos escribibles".into());
    }
    Ok(())
}

impl Manifiesto {
    pub fn nuevo(nombre: &str, base: Base) -> Manifiesto {
        Manifiesto {
            nombre: nombre.into(),
            base,
            comando: COMANDO_POR_DEFECTO.into(),
            args: Vec::new(),
            env: ENTORNO_POR_DEFECTO.iter().map(|s| s.to_string()).collect(),
            mem_mib: 0,
            cpu_pct: 0,
            disco_mib: 0,
            ip: [0; 4],
            capas: Vec::new(),
            v12_mounts: Vec::new(),
            v12_storage: None,
            binds: Vec::new(),
            red: Red::Compartida,
            publicar: Vec::new(),
            publicar_udp: Vec::new(),
            volumenes: Vec::new(),
            volumenes_ro: Vec::new(),
        }
    }

    /// Append a validated mount, preserving the existing unique-name and
    /// non-overlapping-target policy across writable and read-only mounts.
    pub fn agregar_montaje(&mut self, spec: &str, solo_lectura: bool) -> Result<(), String> {
        // Validate the candidate before publishing any part of the change.
        // Shared writable volumes are not yet accounted for by v12 quotas.
        let mut volumes = self.volumenes.clone();
        let mut ro = self.volumenes_ro.clone();
        agregar_volumen(&mut volumes, spec)?;
        if solo_lectura {
            ro.push(volumes.last().unwrap().0.clone());
        }
        validar_binds(&self.binds, &volumes)?;
        validar_v12_mounts(&self.v12_mounts, &self.capas, self.disco_mib, &volumes, &self.binds)?;
        validar_v12_storage(self.v12_storage, &self.capas, &volumes, &ro, &self.binds)?;
        self.volumenes = volumes;
        self.volumenes_ro = ro;
        Ok(())
    }

    pub fn binds(&self)->&[(String,String,bool)] {&self.binds}
    pub fn set_binds(&mut self,binds:&[(String,String,bool)])->Result<(),String> {
        let mut checked=Vec::new();
        for (source,target,ro) in binds {agregar_bind(&mut checked,source,target,*ro)?;}
        validar_binds(&checked,&self.volumenes)?;
        validar_v12_mounts(&self.v12_mounts,&self.capas,self.disco_mib,&self.volumenes,&checked)?;
        validar_v12_storage(self.v12_storage,&self.capas,&self.volumenes,&self.volumenes_ro,&checked)?;
        self.binds=checked;
        Ok(())
    }
    pub fn v12_mounts(&self)->&[String] { &self.v12_mounts }
    pub fn set_v12_mounts(&mut self,specs:&[String])->Result<(),String> {
        let mut mounts=Vec::new();
        for spec in specs {agregar_v12_mount(&mut mounts,spec)?;}
        validar_v12_mounts(&mounts,&self.capas,self.disco_mib,&self.volumenes,&self.binds)?;
        self.v12_mounts=mounts;
        Ok(())
    }
    pub fn v12_storage(&self)->Option<V12Storage> {self.v12_storage}
    pub fn set_v12_storage(&mut self,storage:Option<V12Storage>)->Result<(),String> {
        validar_v12_storage(storage,&self.capas,&self.volumenes,&self.volumenes_ro,&self.binds)?;
        self.v12_storage=storage;
        Ok(())
    }
    pub fn validar_v12(&self)->Result<(),String> {
        validar_v12_storage(self.v12_storage,&self.capas,&self.volumenes,&self.volumenes_ro,&self.binds)?;
        validar_binds(&self.binds,&self.volumenes)?;
        validar_v12_mounts(&self.v12_mounts,&self.capas,self.disco_mib,&self.volumenes,&self.binds)
    }

    pub fn volumen_solo_lectura(&self, nombre: &str) -> bool {
        self.volumenes_ro.iter().any(|n| n == nombre)
    }

    pub fn tiene_volumenes_ro(&self) -> bool {
        !self.volumenes_ro.is_empty()
    }

    /// Puerto del host publicado hacia `cont` (C7), si lo hay.
    pub fn puerto_publicado(&self, cont: u16) -> Option<u16> {
        self.publicar.iter().find(|(_, c)| *c == cont).map(|(h, _)| *h)
    }

    pub fn parse(texto: &str) -> Result<Manifiesto, String> {
        let mut lineas = texto.lines();
        let cabecera = lineas.next().map(str::trim);
        match cabecera {
            Some(MAGIC) | Some(MAGIC2) | Some(MAGIC3) | Some(MAGIC4) | Some(MAGIC5) => {}
            Some(otra) => {
                return Err(format!(
                    "cabecera desconocida: «{otra}» (se esperaba «{MAGIC}», «{MAGIC2}», «{MAGIC3}» o «{MAGIC4}»)"
                ))
            }
            None => return Err("manifiesto vacío".into()),
        }
        let mut nombre = None;
        let mut base = Base::Minima;
        let mut comando = None;
        let mut args = Vec::new();
        let mut env = Vec::new();
        let mut mem_mib = 0u64;
        let mut cpu_pct = 0u64;
        let mut disco_mib = 0u64;
        let mut ip = [0u8; 4];
        let mut capas: Vec<String> = Vec::new();
        let mut v12_mounts = Vec::new();
        let mut v12_storage = None;
        let mut binds = Vec::new();
        let mut red = Red::Compartida;
        let mut publicar: Vec<(u16, u16)> = Vec::new();
        let mut publicar_udp: Vec<(u16, u16)> = Vec::new();
        let mut volumenes: Vec<(String, String)> = Vec::new();
        let mut volumenes_ro = Vec::new();
        for (n, linea) in lineas.enumerate() {
            let linea = linea.trim();
            if linea.is_empty() || linea.starts_with('#') {
                continue;
            }
            let Some((k, v)) = linea.split_once('=') else {
                return Err(format!("línea {}: falta «=»: «{linea}»", n + 2));
            };
            match k {
                "nombre" => {
                    nombre_valido(v)?;
                    nombre = Some(v.to_string());
                }
                "base" => {
                    base = Base::parse(v).ok_or_else(|| format!("base desconocida: «{v}»"))?;
                }
                "comando" => {
                    if !v.starts_with('/') {
                        return Err(format!("comando debe ser una ruta absoluta: «{v}»"));
                    }
                    comando = Some(v.to_string());
                }
                "arg" => args.push(v.to_string()),
                "env" => {
                    if !v.contains('=') {
                        return Err(format!("env sin «=»: «{v}»"));
                    }
                    env.push(v.to_string());
                }
                "mem_mib" => {
                    mem_mib = v.parse().map_err(|_| format!("mem_mib no es un número: «{v}»"))?;
                }
                "cpu_pct" => {
                    cpu_pct = v.parse().map_err(|_| format!("cpu_pct no es un número: «{v}»"))?;
                    if cpu_pct > 100 {
                        return Err(format!("cpu_pct fuera de rango (0-100): «{v}»"));
                    }
                }
                "disco_mib" => {
                    disco_mib = v.parse().map_err(|_| format!("disco_mib no es un número: «{v}»"))?;
                }
                "ip" => {
                    ip = parsear_ip(v)?;
                }
                "capa" => {
                    capas.push(capa_valida(v)?);
                }
                "bind" | "bind_ro" => {
                    if cabecera!=Some(MAGIC5){return Err("bind requiere SOCKER v5".into());}
                    let (source,target)=v.split_once('|').ok_or("bind inválido")?;
                    agregar_bind(&mut binds,source,target,k=="bind_ro")?;
                }
                "v12_storage" => {
                    if cabecera != Some(MAGIC5) || v12_storage.is_some() {return Err("v12_storage requiere SOCKER v5 y no puede repetirse".into());}
                    v12_storage=Some(parse_v12_storage(v)?);
                }
                "v12_mount" => {
                    if cabecera != Some(MAGIC5) {return Err("v12_mount requiere SOCKER v5".into());}
                    agregar_v12_mount(&mut v12_mounts,v)?;
                }
                "red" => {
                    red = Red::parse(v).ok_or_else(|| format!("red desconocida: «{v}»"))?;
                }
                "publicar" => agregar_publicacion(&mut publicar, v)?,
                "publicar_udp" => agregar_publicacion(&mut publicar_udp, v)?,
                "volumen" => agregar_volumen(&mut volumenes, v)?,
                "volumen_ro" => {
                    if cabecera != Some(MAGIC4) && cabecera != Some(MAGIC5) {
                        return Err("volumen_ro requiere un manifiesto SOCKER v4".into());
                    }
                    agregar_volumen(&mut volumenes, v)?;
                    volumenes_ro.push(volumenes.last().unwrap().0.clone());
                }
                // Never ignore security requests even on older manifest versions.
                "encrypted_mount" | "v12_encrypted_mount" | "physical_reserve" | "custody_key" => {
                    return Err("cifrado o reserva física todavía no soportados".into());
                }
                // A security-sensitive format must reject unknown fields.
                _ if cabecera == Some(MAGIC4) || cabecera == Some(MAGIC5) => return Err(format!("clave no admitida en v4: {k}")),
                // Claves de fases posteriores: se ignoran para que un
                // manifiesto nuevo no rompa un socker viejo.
                _ => {}
            }
        }
        let nombre = nombre.ok_or("falta «nombre=»")?;
        if red == Red::Propia && ip != [0; 4] {
            return Err("red=propia y ip= se excluyen: la subred la da el kernel".into());
        }
        if (!publicar.is_empty() || !publicar_udp.is_empty()) && red != Red::Propia {
            return Err("publicar= necesita red=propia".into());
        }
        if env.is_empty() {
            env = ENTORNO_POR_DEFECTO.iter().map(|s| s.to_string()).collect();
        }
        validar_v12_mounts(&v12_mounts,&capas,disco_mib,&volumenes,&binds)?;
        validar_binds(&binds,&volumenes)?;
        validar_v12_storage(v12_storage,&capas,&volumenes,&volumenes_ro,&binds)?;
        Ok(Manifiesto {
            nombre,
            base,
            comando: comando.unwrap_or_else(|| COMANDO_POR_DEFECTO.into()),
            args,
            env,
            mem_mib,
            cpu_pct,
            disco_mib,
            ip,
            capas,
            v12_mounts,
            v12_storage,
            binds,
            red,
            publicar,
            publicar_udp,
            volumenes,
            volumenes_ro,
        })
    }

    pub fn a_texto(&self) -> String {
        // v3 solo si hay red propia o puertos publicados; v2 si sólo hay
        // capas; si no, el v1 de C0/C1 byte a byte. Un socker viejo ignora
        // las claves que no conoce.
        let magia = if !self.v12_mounts.is_empty() || !self.binds.is_empty() || self.v12_storage.is_some() {
            MAGIC5
        } else if self.tiene_volumenes_ro() {
            MAGIC4
        } else if self.red == Red::Propia || !self.publicar.is_empty() {
            MAGIC3
        } else if self.capas.is_empty() {
            MAGIC
        } else {
            MAGIC2
        };
        let mut s = format!(
            "{magia}\nnombre={}\nbase={}\ncomando={}\n",
            self.nombre,
            self.base.como_texto(),
            self.comando
        );
        for c in &self.capas {
            s.push_str(&format!("capa={c}\n"));
        }
        for (source,target,ro) in &self.binds {
            let key=if *ro {"bind_ro"}else{"bind"};
            s.push_str(&format!("{key}={source}|{target}\n"));
        }
        if let Some(storage)=self.v12_storage {
            s.push_str(&format!("v12_storage={}\n",format_v12_storage(storage)));
        }
        for mount in &self.v12_mounts {
            s.push_str(&format!("v12_mount={mount}\n"));
        }
        for a in &self.args {
            s.push_str(&format!("arg={a}\n"));
        }
        for e in &self.env {
            s.push_str(&format!("env={e}\n"));
        }
        if self.mem_mib != 0 {
            s.push_str(&format!("mem_mib={}\n", self.mem_mib));
        }
        if self.cpu_pct != 0 {
            s.push_str(&format!("cpu_pct={}\n", self.cpu_pct));
        }
        if self.disco_mib != 0 {
            s.push_str(&format!("disco_mib={}\n", self.disco_mib));
        }
        if self.ip != [0; 4] {
            s.push_str(&format!("ip={}\n", texto_ip(self.ip)));
        }
        if self.red == Red::Propia {
            s.push_str("red=propia\n");
        }
        for (host, cont) in &self.publicar {
            s.push_str(&format!("publicar={host}:{cont}\n"));
        }
        for (host, cont) in &self.publicar_udp {
            s.push_str(&format!("publicar_udp={host}:{cont}\n"));
        }
        for (nombre, destino) in &self.volumenes {
            let clave = if self.volumen_solo_lectura(nombre) { "volumen_ro" } else { "volumen" };
            s.push_str(&format!("{clave}={nombre}:{destino}\n"));
        }
        s
    }
}


/// Shared guest-side limits; untrusted transports need not have used the
/// host OCI converter. Check all records before making filesystem changes.
pub const OCI_LINK_BYTES_MAX: usize = 16 * 1024 * 1024;
pub const OCI_LINK_MAX: usize = 16_384;
pub fn parse_oci_link_manifest(bytes: &[u8], duros: bool)
    -> Result<alloc::collections::BTreeMap<String,String>, String>
{
    if bytes.len() > OCI_LINK_BYTES_MAX { return Err("link manifest too large".into()); }
    let txt=core::str::from_utf8(bytes).map_err(|_|"invalid link manifest")?;
    let mut lines=txt.lines();
    if lines.next()!=Some(if duros{"SOCKER-HARDLINKS v1"}else{"SOCKER-LINKS v1"}){return Err("invalid link manifest version".into())}
    fn unhex(s:&str)->Result<String,String>{
        if s.len()%2!=0{return Err("invalid hex".into())}
        let mut b=Vec::new();
        for p in s.as_bytes().chunks_exact(2){
            let h=|v:u8|match v{b'0'..=b'9'=>Some(v-b'0'),b'a'..=b'f'=>Some(v-b'a'+10),_=>None};
            b.push(h(p[0]).ok_or("invalid hex")?*16+h(p[1]).ok_or("invalid hex")?);
        }
        String::from_utf8(b).map_err(|_|"invalid UTF-8".into())
    }
    let mut entries:alloc::collections::BTreeMap<String,String>=alloc::collections::BTreeMap::new();
    for line in lines{
        if entries.len() >= OCI_LINK_MAX { return Err("too many link records".into()); }
        if line.len() > (256 + 4096) * 2 + 1 { return Err("link record too long".into()); }
        let (p,t)=line.split_once(' ').ok_or("invalid link record")?;
        let p=unhex(p)?;let t=unhex(t)?;
        if p.is_empty() || p.len()>256 || t.is_empty() || t.len()>4096 || t.contains('\0') ||
           p.split('/').any(|c|c.is_empty()||c=="."||c==".."||c==".socker-ocultos"||c.chars().any(|v|v.is_control())) ||
           p=="models" || p.starts_with("models/") {return Err("unsafe link record".into())}
        if duros && (t.len()>256 || t.split('/').any(|c|c.is_empty()||c=="."||c==".."||c==".socker-ocultos"||c.chars().any(|v|v.is_control())) || t=="models" || t.starts_with("models/")){return Err("unsafe hard link target".into())}
        if entries.insert(p,t).is_some(){return Err("duplicate link record".into())}
    }
    // Only component prefixes can be ancestors. Bounded by path length,
    // rather than comparing every pair of records.
    for p in entries.keys() {
        for (i, _) in p.match_indices('/') {
            if entries.contains_key(&p[..i]) {
                return Err("link ancestor in manifest".into());
            }
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod v12_mount_tests {
    use super::*;
    #[test]
    fn manifest_mounts_roundtrip_and_fail_closed() {
        let mut m=Manifiesto::nuevo("demo",Base::Vacia);
        m.capas.push("/images/base".into());
        m.set_v12_mounts(&["/data|/upper|/lower".into()]).unwrap();
        let text=m.a_texto();
        assert!(text.starts_with(MAGIC5));
        assert_eq!(Manifiesto::parse(&text).unwrap(),m);
        assert!(Manifiesto::parse(&text.replace(MAGIC5,MAGIC4)).is_err());
        assert!(Manifiesto::parse(&(text.clone()+"v12_mount=/data|/u|/l\n")).is_err());
        assert!(Manifiesto::parse(&(text+"disco_mib=1\n")).is_err());
        assert!(m.set_v12_mounts(&["/data/../x|/u|/l".into()]).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn oci_link_manifest_bounds_and_ancestors() {
        let good = b"SOCKER-LINKS v1\n61 2f62696e\n6162 61\n";
        assert_eq!(parse_oci_link_manifest(good, false).unwrap().len(), 2);
        for bad in [
            &b"SOCKER-LINKS v1\n61 62\n612f62 63\n"[..],
            &b"SOCKER-LINKS v1\n61 62\n61 63\n"[..],
            &b"SOCKER-LINKS v1\n2e2e2f61 62\n"[..],
            &b"SOCKER-LINKS v1\n61 00\n"[..],
            &b"SOCKER-LINKS v2\n61 62\n"[..],
        ] { assert!(parse_oci_link_manifest(bad, false).is_err()); }
        assert!(parse_oci_link_manifest(b"SOCKER-HARDLINKS v1\n61 2e2e2f62\n", true).is_err());
        let mut many = String::from("SOCKER-LINKS v1\n");
        for i in 0..=OCI_LINK_MAX {
            for b in alloc::format!("entry{i}").bytes() { many.push_str(&alloc::format!("{b:02x}")); }
            many.push_str(" 61\n");
        }
        assert!(parse_oci_link_manifest(many.as_bytes(), false).is_err());
    }

    #[test]
    fn sockerfile_dialecto_basico() {
        let b = parsear_sockerfile("# base\nFROM minima\nWORKDIR /app\nCOPY src /app/src\nENV SALUDO=hola mundo\nRUN mkdir /cache\nCMD [\"/bin/echo\", \"hola mundo\"]\n").unwrap();
        assert_eq!(b, vec![
            InstruccionBuild::From("minima".into()),
            InstruccionBuild::Workdir("/app".into()),
            InstruccionBuild::Copy { origen: "src".into(), destino: "/app/src".into() },
            InstruccionBuild::Env { clave: "SALUDO".into(), valor: "hola mundo".into() },
            InstruccionBuild::Run("mkdir /cache".into()),
            InstruccionBuild::Cmd(vec!["/bin/echo".into(), "hola mundo".into()]),
        ]);
        assert_eq!(parsear_sockerfile("FROM minima\nCMD echo hola\n").unwrap().last(), Some(&InstruccionBuild::Cmd(vec!["/bin/sosh".into(), "-c".into(), "echo hola".into()])));
        assert_eq!(parsear_sockerfile("FROM minima\nCMD [\"/bin/echo\",\"caf\\u00e9\"]\n").unwrap().last(), Some(&InstruccionBuild::Cmd(vec!["/bin/echo".into(), "café".into()])));
    }

    #[test]
    fn sockerfile_rechaza_rutas_y_formas_ambiguas() {
        for texto in [
            "RUN echo antes de FROM\nFROM minima\n",
            "FROM minima\nCOPY ../secreto /app\n",
            "FROM minima\nCOPY a /app/../escape\n",
            "FROM minima\nENV MAL\n",
            "FROM minima\nCMD []\n",
            "FROM minima\nCMD [\"/bin/echo\",]\n",
            "FROM minima\nADD a /app\n",
            "FROM minima\nFROM minima\n",
        ] {
            assert!(parsear_sockerfile(texto).is_err(), "{texto}");
        }
    }

    #[test]
    fn modos_volumen_nominales() {
        assert_eq!(modo_volumen("data:/app:ro").unwrap(), ("data:/app", true));
        assert_eq!(modo_volumen("data:/app:rw").unwrap(), ("data:/app", false));
        assert_eq!(modo_volumen("data:/app").unwrap(), ("data:/app", false));
        for v in ["/host:/app:ro", "data:/app:shared", "data:/app:ro:rw", "data:/a|b"] {
            assert!(modo_volumen(v).is_err());
        }
    }

    #[test]
    fn phase_b_encryption_declarations_cannot_downgrade_to_legacy_mounts(){
        let mut m=Manifiesto::nuevo("demo",Base::Vacia);
        m.capas.push("/images/base".into());
        let serialized=m.a_texto();
        assert_eq!(Manifiesto::parse(&serialized).unwrap(),m);
        for declaration in ["encrypted_mount=/data|catalog-id", "v12_encrypted_mount=/data|catalog-id",
            "v12_mount=/data|encrypted:catalog-id|/lower"]{
            let candidate=format!("{serialized}{declaration}\n");
            assert!(Manifiesto::parse(&candidate).is_err());
        }
        let mut disk=None;
        let mut storage=None;
        for key in ["soso.encrypted","soso.physical-reserve","soso.custody-key"]{
            assert!(aplicar_storage_opt(&mut disk,&mut storage,key,"1").is_err());
            assert_eq!(disk,None);assert_eq!(storage,None);
        }
        let long="a".repeat(256);
        assert!(m.set_v12_mounts(&[format!("/data|/{long}|/lower")]).is_err());
        assert_eq!(m.a_texto(),serialized);
    }

    #[test]
    fn v12_mount_parser_accepts_more_than_old_mount_and_layer_caps(){
        let mut mounts=Vec::new();
        for i in 0..70{
            let mut spec=format!("/mount-{i}|/upper-{i}");
            for j in 0..12{spec.push_str(&format!("|/lower-{i}-{j}"));}
            agregar_v12_mount(&mut mounts,&spec).unwrap();
        }
        assert_eq!(mounts.len(),70);
        assert!(agregar_v12_mount(&mut mounts,"/mount-0|/u|/l").is_err());
        assert!(agregar_v12_mount(&mut mounts,"/bad/../x|/u|/l").is_err());
        assert_eq!(mounts.len(),70);
    }

    #[test]
    fn phase_b_storage_admission_is_order_independent_and_atomic() {
        let limits = Some((Some(8), Some(32), Some(16), Some(2)));
        let mut m = Manifiesto::nuevo("demo", Base::Vacia);
        m.capas.push("/images/base".into());
        m.set_v12_storage(limits).unwrap();
        let before = m.clone();
        assert!(m.agregar_montaje("data:/data", false).is_err());
        assert_eq!(m, before);
        assert!(m.set_binds(&[("/host/data".into(), "/data".into(), false)]).is_err());
        assert_eq!(m, before);
        // Positive controls: existing read-only paths retain their mode.
        m.agregar_montaje("config:/config", true).unwrap();
        m.set_binds(&[("/host/config".into(), "/extra".into(), true)]).unwrap();
        assert!(m.validar_v12().is_ok());
        assert_eq!(Manifiesto::parse(&m.a_texto()).unwrap(), m);
        let before = m.clone();
        assert!(m.agregar_montaje("other:/extra/sub", true).is_err());
        assert_eq!(m, before);

        let mut reverse = Manifiesto::nuevo("demo", Base::Vacia);
        reverse.capas.push("/images/base".into());
        reverse.agregar_montaje("data:/data", false).unwrap();
        let before = reverse.clone();
        assert!(reverse.set_v12_storage(limits).is_err());
        assert_eq!(reverse, before);
        let mut reverse = Manifiesto::nuevo("demo", Base::Vacia);
        reverse.capas.push("/images/base".into());
        reverse.set_binds(&[("/host/data".into(), "/data".into(), false)]).unwrap();
        let before = reverse.clone();
        assert!(reverse.set_v12_storage(limits).is_err());
        assert_eq!(reverse, before);
    }

    #[test]
    fn phase_b_layered_mounts_and_legacy_binds_fail_closed_in_both_orders() {
        let specs=["/data|/upper|/lower".into()];
        let mut m=Manifiesto::nuevo("demo",Base::Vacia);
        m.capas.push("/images/base".into());
        m.set_v12_mounts(&specs).unwrap();
        let before=m.clone();
        for ro in [false,true] {
            for target in ["/data","/data/nested","/unrelated"] {
                assert!(m.set_binds(&[("/host/data".into(),target.into(),ro)]).is_err());
                assert_eq!(m,before);
            }
        }
        let text=m.a_texto();
        assert!(Manifiesto::parse(&(text.clone()+"bind_ro=/host/data|/unrelated\n")).is_err());
        assert!(Manifiesto::parse(&(text+"bind=/host/data|/data\n")).is_err());
        m.set_v12_mounts(&[]).unwrap();
        m.set_binds(&[("/host/data".into(),"/unrelated".into(),true)]).unwrap();
        let before=m.clone();
        assert!(m.set_v12_mounts(&specs).is_err());
        assert_eq!(m,before);
        assert_eq!(Manifiesto::parse(&m.a_texto()).unwrap(),m);
        m.set_binds(&[]).unwrap();
        // Nested explicit mounts are supported, and names are matched on
        // component boundaries, not simple prefixes.
        m.set_v12_mounts(&["/data|/u|/l".into(),"/data/log|/u2|/l2".into(),
            "/database|/u3|/l3".into()]).unwrap();
        assert_eq!(Manifiesto::parse(&m.a_texto()).unwrap(),m);
        let before=m.clone();
        for bad in ["/data/.socker-ocultos|/u|/l".into(),
            format!("/{}|/u|/l","a".repeat(256))] {
            assert!(m.set_v12_mounts(&[bad]).is_err());
            assert_eq!(m,before);
        }
    }

    #[test]
    fn phase_b_layered_mounts_cannot_gain_legacy_volumes_after_admission() {
        let mut m = Manifiesto::nuevo("demo", Base::Vacia);
        m.capas.push("/images/base".into());
        m.set_v12_mounts(&["/data|/upper|/lower".into()]).unwrap();
        let before = m.clone();
        assert!(m.agregar_montaje("legacy:/other", true).is_err());
        assert!(m.agregar_montaje("legacy:/other", false).is_err());
        assert_eq!(m, before);
        assert_eq!(Manifiesto::parse(&m.a_texto()).unwrap(), m);
    }

    #[test]
    fn manifiesto_ro_preserva_modo_y_rechaza_degradacion() {
        let mut m = Manifiesto::nuevo("demo", Base::Minima);
        m.agregar_montaje("rw:/data", false).unwrap();
        let legacy = m.a_texto();
        assert!(legacy.starts_with("SOCKER v1\n"));
        assert!(legacy.contains("volumen=rw:/data\n"));
        m.agregar_montaje("ro:/config", true).unwrap();
        let t = m.a_texto();
        assert!(t.starts_with("SOCKER v4\n"));
        assert!(t.contains("volumen_ro=ro:/config\n"));
        let p = Manifiesto::parse(&t).unwrap();
        assert_eq!(p, m);
        assert!(p.volumen_solo_lectura("ro"));
        assert!(!p.volumen_solo_lectura("rw"));
        for bad in [
            t.replace("SOCKER v4", "SOCKER v3"),
            format!("{t}volumen=ro:/alias\n"),
            format!("{t}volumen=other:/config/nested\n"),
            format!("{t}volumen_readonly=other:/tmp\n"),
        ] {
            assert!(Manifiesto::parse(&bad).is_err());
        }
        assert_eq!(Manifiesto::parse(&legacy).unwrap().a_texto(), legacy);
    }

    #[test]
    fn ida_y_vuelta() {
        let mut m = Manifiesto::nuevo("demo", Base::Minima);
        m.args.push("-c".into());
        let t = m.a_texto();
        assert_eq!(Manifiesto::parse(&t).unwrap(), m);
    }

    #[test]
    fn por_defecto() {
        let m = Manifiesto::parse("SOCKER v1\nnombre=x\n").unwrap();
        assert_eq!(m.comando, COMANDO_POR_DEFECTO);
        assert_eq!(m.base, Base::Minima);
        assert_eq!(m.env.len(), 2);
    }

    #[test]
    fn rechaza() {
        assert!(Manifiesto::parse("").is_err());
        assert!(Manifiesto::parse("SOSOCTR v1\nnombre=x\n").is_err());
        assert!(Manifiesto::parse("SOCKER v1\n").is_err());
        assert!(Manifiesto::parse("SOCKER v1\nnombre=a/b\n").is_err());
        assert!(Manifiesto::parse("SOCKER v1\nnombre=x\ncomando=bin/sosh\n").is_err());
        assert!(Manifiesto::parse("SOCKER v1\nnombre=x\nbase=ubuntu\n").is_err());
        assert!(Manifiesto::parse("SOCKER v1\nnombre=x\nsin igual\n").is_err());
    }

    #[test]
    fn claves_futuras_se_ignoran() {
        let m = Manifiesto::parse("SOCKER v1\nnombre=x\nclave_futura=1\n").unwrap();
        assert_eq!(m.nombre, "x");
        assert_eq!(m.mem_mib, 0);
        assert_eq!(m.cpu_pct, 0);
        assert!(m.capas.is_empty());
    }

    #[test]
    fn capas_c2() {
        let mut m = Manifiesto::nuevo("demo", Base::Minima);
        m.capas.push("/var/imagenes/base".into());
        m.capas.push("/var/imagenes/extra".into());
        let t = m.a_texto();
        assert!(t.starts_with("SOCKER v2\n"), "{t}");
        assert!(t.contains("capa=/var/imagenes/base\n"), "{t}");
        assert_eq!(Manifiesto::parse(&t).unwrap(), m);
        // Orden: el manifiesto guarda abajo→arriba tal cual llega.
        let leido = Manifiesto::parse("SOCKER v2\nnombre=x\ncapa=/a\ncapa=/b/c\n").unwrap();
        assert_eq!(leido.capas, alloc::vec!["/a".to_string(), "/b/c".to_string()]);
        // Sin capas sigue siendo v1 byte a byte (C0/C1 intacto).
        let sin = Manifiesto::nuevo("demo", Base::Minima).a_texto();
        assert!(sin.starts_with("SOCKER v1\n"), "{sin}");
        // v1 sin capa= se sigue leyendo.
        let viejo = Manifiesto::parse("SOCKER v1\nnombre=x\n").unwrap();
        assert!(viejo.capas.is_empty());
        for mala in [
            "SOCKER v2\nnombre=x\ncapa=relativa\n",
            "SOCKER v2\nnombre=x\ncapa=/a/../b\n",
            "SOCKER v2\nnombre=x\ncapa=/a//b\n",
            "SOCKER v2\nnombre=x\ncapa=/a/\n",
            "SOCKER v2\nnombre=x\ncapa=\n",
        ] {
            assert!(Manifiesto::parse(mala).is_err(), "{mala}");
        }
        assert!(capa_valida("/").is_ok());
        assert!(capa_valida("/a/./b").is_err());
    }

    #[test]
    fn topes_c1() {
        let mut m = Manifiesto::nuevo("demo", Base::Minima);
        m.mem_mib = 256;
        m.cpu_pct = 50;
        let t = m.a_texto();
        assert!(t.contains("mem_mib=256\n"), "{t}");
        assert!(t.contains("cpu_pct=50\n"), "{t}");
        assert_eq!(Manifiesto::parse(&t).unwrap(), m);
        // Sin topes no se escriben las claves (manifiesto v1 de C0 intacto).
        let sin = Manifiesto::nuevo("demo", Base::Minima).a_texto();
        assert!(!sin.contains("mem_mib"), "{sin}");
        assert!(!sin.contains("cpu_pct"), "{sin}");
        assert!(Manifiesto::parse("SOCKER v1\nnombre=x\nmem_mib=abc\n").is_err());
        assert!(Manifiesto::parse("SOCKER v1\nnombre=x\ncpu_pct=101\n").is_err());
        assert!(Manifiesto::parse("SOCKER v1\nnombre=x\ncpu_pct=-1\n").is_err());
    }

    #[test]
    fn disco_c4() {
        let mut m = Manifiesto::nuevo("demo", Base::Minima);
        m.disco_mib = 512;
        let t = m.a_texto();
        assert!(t.contains("disco_mib=512\n"), "{t}");
        assert_eq!(Manifiesto::parse(&t).unwrap(), m);
        // Sin cuota no se escribe la clave (manifiesto anterior intacto).
        let sin = Manifiesto::nuevo("demo", Base::Minima).a_texto();
        assert!(!sin.contains("disco_mib"), "{sin}");
        assert!(Manifiesto::parse("SOCKER v1\nnombre=x\ndisco_mib=abc\n").is_err());
        assert!(Manifiesto::parse("SOCKER v1\nnombre=x\ndisco_mib=-1\n").is_err());
    }

    #[test]
    fn ip_c5() {
        let mut m = Manifiesto::nuevo("demo", Base::Minima);
        m.ip = [10, 0, 2, 16];
        let t = m.a_texto();
        assert!(t.contains("ip=10.0.2.16\n"), "{t}");
        assert_eq!(Manifiesto::parse(&t).unwrap(), m);
        // Sin IP propia no se escribe la clave (manifiesto anterior intacto).
        let sin = Manifiesto::nuevo("demo", Base::Minima).a_texto();
        assert!(!sin.contains("ip="), "{sin}");
        assert_eq!(parsear_ip("192.168.1.20").unwrap(), [192, 168, 1, 20]);
        assert_eq!(texto_ip([10, 0, 2, 16]), "10.0.2.16");
        for mala in [
            "SOCKER v1\nnombre=x\nip=abc\n",
            "SOCKER v1\nnombre=x\nip=10.0.2\n",
            "SOCKER v1\nnombre=x\nip=10.0.2.16.1\n",
            "SOCKER v1\nnombre=x\nip=10.0.2.256\n",
            "SOCKER v1\nnombre=x\nip=010.0.2.16\n",
            "SOCKER v1\nnombre=x\nip=0.0.0.0\n",
            "SOCKER v1\nnombre=x\nip=127.0.0.1\n",
            "SOCKER v1\nnombre=x\nip=224.0.0.1\n",
            "SOCKER v1\nnombre=x\nip=255.255.255.255\n",
            "SOCKER v1\nnombre=x\nip=\n",
        ] {
            assert!(Manifiesto::parse(mala).is_err(), "{mala}");
        }
    }

    #[test]
    fn red_propia_c7() {
        let mut m = Manifiesto::nuevo("demo", Base::Minima);
        m.red = Red::Propia;
        m.publicar.push((8080, 80));
        m.publicar_udp.push((5353, 53));
        let t = m.a_texto();
        assert!(t.starts_with("SOCKER v3\n"), "{t}");
        assert!(t.contains("red=propia\n"), "{t}");
        assert!(t.contains("publicar=8080:80\n"), "{t}");
        assert!(t.contains("publicar_udp=5353:53\n"), "{t}");
        assert_eq!(Manifiesto::parse(&t).unwrap(), m);
        assert_eq!(m.puerto_publicado(80), Some(8080));
        assert_eq!(m.puerto_publicado(81), None);
        // Sin red propia ni publicación, el manifiesto no cambia de versión.
        let mut capas = Manifiesto::nuevo("demo", Base::Minima);
        capas.capas.push("/var/imagenes/base".into());
        assert!(capas.a_texto().starts_with("SOCKER v2\n"));
        assert_eq!(capas.red, Red::Compartida);
        // Se lee explícitamente `red=compartida` y los alias v3.
        let leido = Manifiesto::parse("SOCKER v3\nnombre=x\nred=compartida\n").unwrap();
        assert_eq!(leido.red, Red::Compartida);
        assert_eq!(Red::parse("virtual"), Some(Red::Propia));
        // Reglas cruzadas.
        for mala in [
            "SOCKER v3\nnombre=x\nred=rara\n",
            "SOCKER v3\nnombre=x\nred=propia\nip=10.0.2.16\n",
            "SOCKER v3\nnombre=x\nip=10.0.2.16\npublicar=8080:80\n",
            "SOCKER v3\nnombre=x\nred=propia\npublicar=8080\n",
            "SOCKER v3\nnombre=x\nred=propia\npublicar=0:80\n",
            "SOCKER v3\nnombre=x\nred=propia\npublicar=8080:0\n",
            "SOCKER v3\nnombre=x\nred=propia\npublicar=8080:80\npublicar=8080:81\n",
            "SOCKER v3\nnombre=x\nred=propia\npublicar=8080:80\npublicar=8081:80\n",
            "SOCKER v3\nnombre=x\npublicar_udp=5353:53\n",
            "SOCKER v3\nnombre=x\nred=propia\npublicar_udp=0:53\n",
            "SOCKER v3\nnombre=x\nred=propia\npublicar_udp=5353:0\n",
        ] {
            assert!(Manifiesto::parse(mala).is_err(), "{mala}");
        }
        assert_eq!(parsear_publicar("8080:80").unwrap(), (8080, 80));
        // La subred virtual sale del nombre y es estable; dos nombres
        // distintos no comparten dirección (salvo choque de hash).
        let a = ip_de_red("propuno");
        assert_eq!(a, ip_de_red("propuno"));
        assert_eq!(a[0], 10);
        assert_eq!(a[3] & 3, 2);
        assert_ne!(a, ip_de_red("propdos"));
    }

    #[test]
    fn nombres() {
        assert!(nombre_valido("demo-1_a.b").is_ok());
        for malo in ["", ".", "..", ".oculto", "-x", "a/b", "a b", "ñ"] {
            assert!(nombre_valido(malo).is_err(), "{malo}");
        }
        assert!(nombre_valido(&"a".repeat(65)).is_err());
    }

    #[test]
    fn compose_interpolacion_env() {
        let yaml = "name: demo\nservices:\n  app:\n    image: ${IMG}\n    environment:\n      TEXTO: \"${MENSAJE:-hola}\"\n";
        let p = compose::parsear_con_entorno(yaml, "demo", None, "IMG=minima\n", "IMG=otra\n")
            .unwrap();
        assert_eq!(p.servicios[0].imagen, "otra");
        assert_eq!(p.servicios[0].entorno, ["TEXTO=hola"]);
        assert!(compose::parsear(yaml, "demo", None).is_err());
    }
}


/// Normaliza las opciones Docker que tienen una equivalencia nativa exacta.
/// No modifica el nombre ni los argumentos del programa; el resto de
/// opciones se valida en el parser nativo. No concede permisos adicionales.
pub fn normalizar_opciones_docker(args: &[&str]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut it = args.iter().copied();
    while let Some(arg) = it.next() {
        if !arg.starts_with('-') || arg == "--" {
            out.push(arg.into());
            out.extend(it.map(String::from));
            break;
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (arg, None),
        };
        let destino = match flag {
            "--workdir" | "-w" | "--cwd" => "--cwd",
            "--volume" | "-v" | "--volumen" => "--volumen",
            "--publish" | "-p" | "--publicar" => "--publicar",
            "--memory" | "-m" => "--memory",
            "--env" | "-e" => "--env",
            "--mem" | "--cpu" | "--disco" | "--base" | "--imagen" | "--ip"
            | "--red" | "--publicar-udp" | "--name" | "--mount" => flag,
            _ => {
                // El parser existente rechazará las opciones no admitidas.
                out.push(arg.into());
                continue;
            }
        };
        let value = inline.or_else(|| it.next()).ok_or_else(|| format!("{flag} necesita un valor"))?;
        match destino {
            "--mount" => {
                out.push("--volumen".into());
                out.push(docker_volume_mount(value)?);
            }
            "--memory" => {
                out.push("--mem".into());
                out.push(memoria_docker_mib(value)?.to_string());
            }
            "--publicar" => {
                let (port, proto) = value.split_once('/').unwrap_or((value, "tcp"));
                match proto {
                    "tcp" => out.push("--publicar".into()),
                    "udp" => out.push("--publicar-udp".into()),
                    _ => return Err(format!("protocolo no soportado: {proto}")),
                }
                out.push(port.into());
            }
            _ => {
                out.push(destino.into());
                out.push(value.into());
            }
        }
    }
    Ok(out)
}

/// Normalize Docker's structured named-volume syntax to the existing
/// mode-aware volume representation. Never silently reinterpret a bind
/// as a named volume or discard unsupported mount options.
pub fn agregar_bind(binds:&mut Vec<(String,String,bool)>,source:&str,target:&str,ro:bool)->Result<(),String> {
    for p in [source,target] {
        capa_valida(p)?;
        if p=="/" || p.contains(['|',':','\0','\t']) || p.trim()!=p {
            return Err("ruta bind inválida".into());
        }
    }
    if target=="/models" || target.starts_with("/models/") ||
        binds.iter().any(|(_,t,_)|t==target || target.starts_with(&format!("{t}/")) ||
            t.starts_with(&format!("{target}/"))) {
        return Err("destino bind reservado o solapado".into());
    }
    binds.push((source.into(),target.into(),ro));
    Ok(())
}
fn validar_binds(binds:&[(String,String,bool)],volumes:&[(String,String)])->Result<(),String> {
    if binds.iter().any(|(_,t,_)|volumes.iter().any(|(_,v)|v==t ||
        v.starts_with(&format!("{t}/")) || t.starts_with(&format!("{v}/")))) {
        return Err("destinos bind y volumen solapados".into());
    }
    Ok(())
}
pub fn docker_bind_short(value:&str)->Result<(String,String,bool),String> {
    let (base,ro)=if let Some(v)=value.strip_suffix(":ro"){(v,true)}
        else{(value.strip_suffix(":rw").unwrap_or(value),false)};
    let (source,target)=base.split_once(':').ok_or("bind requiere origen:destino")?;
    let mut out=Vec::new();
    agregar_bind(&mut out,source,target,ro)?;
    Ok(out.pop().unwrap())
}
pub fn docker_volume_mount(value:&str)->Result<String,String> {
    let mut kind=None;
    let mut source=None;
    let mut target=None;
    let mut read_only=None;
    for field in value.split(',') {
        let (key,val)=field.split_once('=').unwrap_or((field,""));
        match key {
            "type" if kind.is_none() && !val.is_empty()=>kind=Some(val),
            "source"|"src" if source.is_none() && !val.is_empty()=>source=Some(val),
            "target"|"dst"|"destination" if target.is_none() && !val.is_empty()=>target=Some(val),
            "readonly"|"ro" if read_only.is_none()=>{
                read_only=Some(match val {
                    ""|"true"|"1"=>true,
                    "false"|"0"=>false,
                    _=>return Err("readonly inválido".into()),
                });
            }
            _=>return Err(format!("opción de --mount no admitida o repetida: {key}")),
        }
    }
    let kind=kind.unwrap_or("volume");
    if !matches!(kind,"volume"|"bind") {
        return Err("tipo de --mount todavía no soportado".into());
    }
    let source=source.ok_or("--mount requiere source para un volumen con nombre")?;
    let target=target.ok_or("--mount requiere target")?;
    let spec=format!("{source}:{target}{}",if read_only.unwrap_or(false){":ro"}else{""});
    if kind=="bind" {docker_bind_short(&spec)?;}
    else {let (base,_)=modo_volumen(&spec)?; agregar_volumen(&mut Vec::new(),base)?;}
    Ok(spec)
}

/// Docker expresa memoria en bytes (sufijos binarios); Socker en MiB.
/// Rechazar límites no representables en vez de redondearlos o ignorarlos.
fn memoria_docker_mib(value: &str) -> Result<u64, String> {
    let n = value.bytes().take_while(|b| b.is_ascii_digit()).count();
    let cantidad = value[..n].parse::<u64>().map_err(|_| format!("memoria no válida: {value}"))?;
    let unidad = value[n..].to_ascii_lowercase();
    let factor = match unidad.as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1024,
        "m" | "mb" => 1024 * 1024,
        "g" | "gb" => 1024 * 1024 * 1024,
        _ => return Err(format!("unidad de memoria no soportada: {value}")),
    };
    let bytes = cantidad.checked_mul(factor).ok_or("límite de memoria desbordado")?;
    if bytes == 0 {
        return Ok(0);
    }
    if bytes < 6 * 1024 * 1024 || bytes % (1024 * 1024) != 0 {
        return Err("memoria: se necesitan al menos 6 MiB y un múltiplo entero de MiB".into());
    }
    Ok(bytes / (1024 * 1024))
}

#[cfg(test)]
mod docker_cli_tests {
    use super::*;

    #[test]
    fn standard_mount_volume_normalization() {
        assert_eq!(docker_volume_mount("type=volume,source=datos,target=/data").unwrap(),"datos:/data");
        assert_eq!(docker_volume_mount("type=volume,src=datos,dst=/data,readonly").unwrap(),"datos:/data:ro");
        assert_eq!(normalizar_opciones_docker(&["--mount=type=volume,source=datos,target=/data","alpine"]).unwrap(),
            ["--volumen","datos:/data","alpine"]);
        assert_eq!(docker_volume_mount("type=bind,source=/host,target=/data,readonly").unwrap(),"/host:/data:ro");
        assert!(docker_volume_mount("type=bind,source=host,target=/data").is_err());
        assert!(docker_volume_mount("source=a,src=b,target=/data").is_err());
        assert!(docker_volume_mount("source=a,target=/data,volume-nocopy").is_err());
        assert!(docker_volume_mount("source=a,target=/data/../bad").is_err());
    }

    #[test]
    fn aliases_y_argumentos_del_programa() {
        let args = ["--memory=512m", "-v", "datos:/app", "--workdir=/app",
            "--env", "A=B=C", "--red", "propia", "-p", "53:53/udp", "demo",
            "--", "echo", "--memory=1g"];
        assert_eq!(normalizar_opciones_docker(&args).unwrap(), [
            "--mem", "512", "--volumen", "datos:/app", "--cwd", "/app",
            "--env", "A=B=C", "--red", "propia", "--publicar-udp", "53:53",
            "demo", "--", "echo", "--memory=1g"]);
    }

    #[test]
    fn nombre_docker_en_forma_larga() {
        assert_eq!(normalizar_opciones_docker(&["--name=demo", "base", "--name=x"]).unwrap(), ["--name", "demo", "base", "--name=x"]);
    }

    #[test]
    fn memoria_unidades_y_rechazos() {
        assert_eq!(memoria_docker_mib("1g"), Ok(1024));
        assert_eq!(memoria_docker_mib("6291456"), Ok(6));
        assert_eq!(memoria_docker_mib("0"), Ok(0));
        for value in ["1", "5m", "7.5m", "18446744073709551615g", "7x", ""] {
            assert!(memoria_docker_mib(value).is_err(), "{value}");
        }
        assert!(normalizar_opciones_docker(&["--memory"]).is_err());
        assert!(normalizar_opciones_docker(&["-p", "1:2/sctp", "demo"]).is_err());
    }

    #[test]
    fn conserva_opciones_nativas_y_no_traga_opciones_desconocidas() {
        let args = ["--mem", "64", "--imagen", "base", "--privileged", "demo"];
        assert_eq!(normalizar_opciones_docker(&args).unwrap(), args);
        assert_eq!(normalizar_opciones_docker(&["demo", "--volume=x"]).unwrap(),
            ["demo", "--volume=x"]);
    }
}

#[cfg(test)]
mod v12_storage_tests {
    use super::*;
    #[test]
    fn storage_roundtrip_and_fail_closed() {
        let mut m=Manifiesto::nuevo("demo",Base::Vacia);
        assert!(m.set_v12_storage(Some((Some(0),Some(3),None,None))).is_err());
        m.capas.push("/lower".into());
        m.set_v12_storage(Some((Some(0),Some(3),None,None))).unwrap();
        let text=m.a_texto();
        assert_eq!(Manifiesto::parse(&text).unwrap().v12_storage(),Some((Some(0),Some(3),None,None)));
        assert!(Manifiesto::parse(&(text.clone()+"v12_storage=2|3\n")).is_err());
        assert!(Manifiesto::parse(&(text+"volumen=data:/data\n")).is_err());
        m.set_v12_storage(Some((Some(0),Some(3),Some(0),None))).unwrap();
        assert_eq!(Manifiesto::parse(&m.a_texto()).unwrap().v12_storage(),Some((Some(0),Some(3),Some(0),None)));
        m.set_v12_storage(Some((Some(0),Some(3),Some(8),Some(1)))).unwrap();
        assert_eq!(Manifiesto::parse(&m.a_texto()).unwrap().v12_storage(),Some((Some(0),Some(3),Some(8),Some(1))));
        assert!(m.set_v12_storage(Some((None,None,None,Some(1)))).is_ok());
        for bad in ["1","1|","1|2|3|4|5","1|2|3|","1|2|","+1|3","18446744073709551616|1"] {
            assert!(parse_v12_storage(bad).is_err());
        }
    }
}
