//! La línea de órdenes de `ssh`.

use alloc::string::{String, ToString};

pub const USO: &str = "\
uso: ssh [-p PUERTO] [-l USUARIO] [-i IDENTIDAD] [-t|-T] [-v] [--aceptar-nueva] [USUARIO@]MAQUINA [ORDEN...]
     ssh --crear-clave            crea la identidad de esta máquina y enseña sus claves públicas
     ssh --ver-clave              las vuelve a enseñar
     ssh --autorizar FICHERO      deja entrar en esta máquina con la clave pública de ese fichero
     ssh --olvidar MAQUINA [-p PUERTO]";

#[derive(Debug, PartialEq, Eq)]
pub enum Orden {
    Ayuda,
    CrearClave,
    VerClave,
    Autorizar(String),
    Olvidar { maquina: String, puerto: u16 },
    Conectar(Conexion),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Conexion {
    pub maquina: String,
    pub puerto: u16,
    pub usuario: String,
    pub identidad: Option<String>,
    /// `None` = terminal sólo si la entrada lo es y no hay orden.
    pub terminal: Option<bool>,
    pub detalles: bool,
    pub aceptar_nueva: bool,
    pub orden: Option<String>,
}

pub fn leer(args: &[String]) -> Result<Orden, String> {
    let mut c = Conexion {
        maquina: String::new(), puerto: 22, usuario: "soso".into(), identidad: None,
        terminal: None, detalles: false, aceptar_nueva: false, orden: None,
    };
    let mut accion = None;
    let mut it = args.iter().map(String::as_str);
    while let Some(a) = it.next() {
        let mut valor = || it.next().map(String::from).ok_or_else(|| alloc::format!("falta el valor de {a}"));
        match a {
            "-h" | "--help" | "--ayuda" => return Ok(Orden::Ayuda),
            "-p" => c.puerto = valor()?.parse().ok().filter(|&p| p != 0).ok_or("puerto no válido")?,
            "-l" => c.usuario = valor()?,
            "-i" => c.identidad = Some(valor()?),
            "-t" => c.terminal = Some(true),
            "-T" => c.terminal = Some(false),
            "-v" => c.detalles = true,
            "--aceptar-nueva" => c.aceptar_nueva = true,
            "--crear-clave" => accion = Some(Orden::CrearClave),
            "--ver-clave" => accion = Some(Orden::VerClave),
            "--autorizar" => accion = Some(Orden::Autorizar(valor()?)),
            "--olvidar" => accion = Some(Orden::Olvidar { maquina: valor()?, puerto: 0 }),
            _ if a.starts_with('-') => return Err(alloc::format!("no conozco la opción {a}")),
            _ if accion.is_some() => return Err(alloc::format!("sobra «{a}»")),
            _ => {
                let (u, m) = a.rsplit_once('@').map_or((None, a), |(u, m)| (Some(u), m));
                if m.is_empty() || u == Some("") { return Err("falta la máquina o el usuario".into()); }
                c.maquina = m.to_string();
                if let Some(u) = u { c.usuario = u.into(); }
                // Desde aquí todo es la orden, también lo que empiece por «-».
                let resto = it.collect::<alloc::vec::Vec<_>>().join(" ");
                c.orden = (!resto.is_empty()).then_some(resto);
                return Ok(Orden::Conectar(c));
            }
        }
    }
    match accion {
        Some(Orden::Olvidar { maquina, .. }) => Ok(Orden::Olvidar { maquina, puerto: c.puerto }),
        Some(a) => Ok(a),
        None => Err("falta la máquina".into()),
    }
}

/// `~.` al principio de una línea corta la sesión, aunque el otro lado no
/// conteste; `~~` manda una tilde.
pub struct Escape { principio: bool, tilde: bool }

impl Default for Escape {
    fn default() -> Self { Self { principio: true, tilde: false } }
}

impl Escape {
    /// Lo que hay que mandar, y si se ha pedido cortar.
    pub fn filtrar(&mut self, datos: &[u8]) -> (alloc::vec::Vec<u8>, bool) {
        let mut out = alloc::vec::Vec::with_capacity(datos.len() + 1);
        for &b in datos {
            if core::mem::take(&mut self.tilde) {
                match b {
                    b'.' => return (out, true),
                    b'~' => { out.push(b); self.principio = false; continue; }
                    _ => out.push(b'~'),
                }
            } else if b == b'~' && self.principio {
                self.tilde = true;
                continue;
            }
            out.push(b);
            self.principio = matches!(b, b'\r' | b'\n');
        }
        (out, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn o(l: &str) -> Result<Orden, String> { leer(&l.split(' ').map(String::from).collect::<Vec<_>>()) }

    #[test]
    fn conexiones() {
        let Orden::Conectar(c) = o("-v -p 2222 -l otro ana@casa ls -l /bin").unwrap() else { panic!() };
        assert_eq!((c.maquina.as_str(), c.puerto, c.usuario.as_str(), c.orden.as_deref(), c.detalles), ("casa", 2222, "ana", Some("ls -l /bin"), true));
        let Orden::Conectar(c) = o("casa").unwrap() else { panic!() };
        assert_eq!((c.usuario.as_str(), c.puerto, c.orden, c.terminal), ("soso", 22, None, None));
        assert_eq!(o("--olvidar casa -p 7"), Ok(Orden::Olvidar { maquina: "casa".into(), puerto: 7 }));
        assert_eq!(o("--autorizar /tmp/x"), Ok(Orden::Autorizar("/tmp/x".into())));
        for malo in ["-p", "-p 0 casa", "-p 70000 casa", "-z casa", "@casa", "ana@", "-v", "--crear-clave casa"] { assert!(o(malo).is_err(), "{malo}"); }
    }

    #[test]
    fn escape() {
        let mut e = Escape::default();
        assert_eq!(e.filtrar(b"~~a~.\r~"), (b"~a~.\r".to_vec(), false));
        assert_eq!(e.filtrar(b"x\n~.y"), (b"~x\n".to_vec(), true));
        assert_eq!(Escape::default().filtrar(b"~."), (vec![], true));
    }
}
