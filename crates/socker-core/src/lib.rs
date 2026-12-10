//! socker: contenedores de soso (`docs/PLAN-CONTENEDORES.md`).
//!
//! Reglas puras, sin E/S: manifiesto `SOCKER v1` (C0/C1) y `SOCKER v2` (C2,
//! con `capa=`), nombres válidos y el layout en disco. Compartido entre
//! `/bin/socker` (invitado) y las pruebas de host.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Primera línea del manifiesto v1 (C0/C1, sin capas).
pub const MAGIC: &str = "SOCKER v1";
/// Primera línea del manifiesto v2 (C2): añade `capa=` repetible. Se lee
/// también v1 (sin capas) para no romper contenedores ya creados.
pub const MAGIC2: &str = "SOCKER v2";
/// Donde viven los contenedores: uno por subdirectorio.
pub const DIR_CONTENEDORES: &str = "/var/contenedores";
/// Donde viven las imágenes C2: árboles de solo lectura compartidos.
pub const DIR_IMAGENES: &str = "/var/imagenes";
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

/// De qué se llena la raíz al crear el contenedor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Base {
    /// `BASE_MINIMA` copiada de `/bin` del sistema, más un `/etc` vacío.
    Minima,
    /// Árbol vacío: lo llena quien lo crea (p. ej. `socker cp`).
    Vacia,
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
        }
    }

    pub fn parse(texto: &str) -> Result<Manifiesto, String> {
        let mut lineas = texto.lines();
        match lineas.next().map(str::trim) {
            Some(MAGIC) | Some(MAGIC2) => {}
            Some(otra) => {
                return Err(format!(
                    "cabecera desconocida: «{otra}» (se esperaba «{MAGIC}» o «{MAGIC2}»)"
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
                // Claves de fases posteriores: se ignoran para que un
                // manifiesto nuevo no rompa un socker viejo.
                _ => {}
            }
        }
        let nombre = nombre.ok_or("falta «nombre=»")?;
        if env.is_empty() {
            env = ENTORNO_POR_DEFECTO.iter().map(|s| s.to_string()).collect();
        }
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
        })
    }

    pub fn a_texto(&self) -> String {
        // v2 solo si hay capas: sin ellas el manifiesto sigue siendo el v1
        // de C0/C1, byte a byte, y un socker viejo lo sigue leyendo.
        let magia = if self.capas.is_empty() { MAGIC } else { MAGIC2 };
        let mut s = format!(
            "{magia}\nnombre={}\nbase={}\ncomando={}\n",
            self.nombre,
            self.base.como_texto(),
            self.comando
        );
        for c in &self.capas {
            s.push_str(&format!("capa={c}\n"));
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
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn nombres() {
        assert!(nombre_valido("demo-1_a.b").is_ok());
        for malo in ["", ".", "..", ".oculto", "-x", "a/b", "a b", "ñ"] {
            assert!(nombre_valido(malo).is_err(), "{malo}");
        }
        assert!(nombre_valido(&"a".repeat(65)).is_err());
    }
}
