//! socker: contenedores de soso (`docs/PLAN-CONTENEDORES.md`).
//!
//! Reglas puras, sin E/S: manifiesto `SOCKER v1`, nombres válidos y el layout
//! en disco. Compartido entre `/bin/socker` (invitado) y las pruebas de host.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Primera línea del manifiesto.
pub const MAGIC: &str = "SOCKER v1";
/// Donde viven los contenedores: uno por subdirectorio.
pub const DIR_CONTENEDORES: &str = "/var/contenedores";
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

/// Manifiesto `SOCKER v1` (`contenedor.txt`), `clave=valor` como `paquete.txt`.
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
        }
    }

    pub fn parse(texto: &str) -> Result<Manifiesto, String> {
        let mut lineas = texto.lines();
        match lineas.next().map(str::trim) {
            Some(MAGIC) => {}
            Some(otra) => return Err(format!("cabecera desconocida: «{otra}» (se esperaba «{MAGIC}»)")),
            None => return Err("manifiesto vacío".into()),
        }
        let mut nombre = None;
        let mut base = Base::Minima;
        let mut comando = None;
        let mut args = Vec::new();
        let mut env = Vec::new();
        let mut mem_mib = 0u64;
        let mut cpu_pct = 0u64;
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
                // Claves de fases posteriores (p. ej. `capa` de C2): se
                // ignoran para que un manifiesto nuevo no rompa un socker viejo.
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
        })
    }

    pub fn a_texto(&self) -> String {
        let mut s = format!(
            "{MAGIC}\nnombre={}\nbase={}\ncomando={}\n",
            self.nombre,
            self.base.como_texto(),
            self.comando
        );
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
        let m = Manifiesto::parse("SOCKER v1\nnombre=x\ncapa=base\n").unwrap();
        assert_eq!(m.nombre, "x");
        assert_eq!(m.mem_mib, 0);
        assert_eq!(m.cpu_pct, 0);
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
    fn nombres() {
        assert!(nombre_valido("demo-1_a.b").is_ok());
        for malo in ["", ".", "..", ".oculto", "-x", "a/b", "a b", "ñ"] {
            assert!(nombre_valido(malo).is_err(), "{malo}");
        }
        assert!(nombre_valido(&"a".repeat(65)).is_err());
    }
}
