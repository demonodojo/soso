//! `ssh`: entra en otra máquina, o lanza una orden en ella.
//!
//! El protocolo está en `soso-ssh-core`; aquí, la red, la terminal y los
//! ficheros:
//!
//! - `/etc/ssh_id` (sólo root) y `/etc/ssh_id.pub`: la identidad.
//! - `/etc/ssh_conocidos`: la clave que enseñó cada servidor.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use libsoso::{abi, errno_str, senal, sys};
use soso_ssh_core::claves::{Identidad, Publica, huella, MLDSA65};
use soso_ssh_core::conocidos::{self, Veredicto};
use soso_ssh_core::orden::{self, Conexion, Escape, Orden};
use soso_ssh_core::sesion::{Sesion, Usuario};

libsoso::entry!(main);

const IDENTIDAD: &str = "/etc/ssh_id";
const CONOCIDOS: &str = "/etc/ssh_conocidos";
/// Lo que devuelve `ssh` cuando el fallo es suyo y no de la orden.
const FALLO: u8 = 255;
const TOPE_FICHERO: usize = 1 << 20;

fn decir(s: &str) { let _ = sys::write_all(2, s.as_bytes()); }

fn main(args: &[String]) -> u8 {
    let r = match orden::leer(args) {
        Ok(Orden::Ayuda) => { decir(&format!("{}\n", orden::USO)); return 0; }
        Ok(Orden::CrearClave) => crear_clave(),
        Ok(Orden::VerClave) => leer_identidad(IDENTIDAD).and_then(|i| match i {
            Some(i) => ensenar(&i),
            None => Err("esta máquina no tiene clave; créala con `ssh --crear-clave`".into()),
        }),
        Ok(Orden::Autorizar(f)) => autorizar(&f),
        Ok(Orden::Olvidar { maquina, puerto }) => olvidar(&maquina, puerto),
        Ok(Orden::Conectar(c)) => conectar(&c),
        Err(e) => { decir(&format!("ssh: {e}\n{}\n", orden::USO)); return FALLO; }
    };
    r.unwrap_or_else(|e| { decir(&format!("ssh: {e}\n")); FALLO })
}

// --- Ficheros --------------------------------------------------------------

/// `None` si no existe. Uno que no se puede leer entero es un error: tomar
/// media lista de conocidos por buena escondería un cambio de clave.
fn leer_fichero(ruta: &str) -> Result<Option<Vec<u8>>, String> {
    let fd = sys::open(ruta, abi::O_RDONLY);
    if fd == -abi::ENOENT { return Ok(None); }
    if fd < 0 { return Err(format!("no puedo leer {ruta}: {}", errno_str(fd))); }
    let (mut out, mut buf) = (Vec::new(), vec![0; 4096]);
    let r = loop {
        match sys::read(fd as u64, &mut buf) {
            0 => break Ok(Some(out)),
            n if n < 0 => break Err(format!("no puedo leer {ruta}: {}", errno_str(n))),
            n => out.extend_from_slice(&buf[..n as usize]),
        }
        if out.len() > TOPE_FICHERO { break Err(format!("{ruta} es demasiado grande")); }
    };
    sys::close(fd as u64);
    r
}

fn leer_texto(ruta: &str) -> Result<Option<String>, String> {
    leer_fichero(ruta)?.map(|b| String::from_utf8(b).map_err(|_| format!("{ruta} no es texto"))).transpose()
}

/// Entero o nada: se escribe aparte y se cambia de nombre. Los permisos se
/// ponen antes que el contenido.
fn guardar(ruta: &str, datos: &[u8], modo: u32) -> Result<(), String> {
    let fallo = |e: i64| format!("no puedo escribir {ruta}: {}{}", errno_str(e),
        if e == -abi::EPERM || e == -abi::EACCES { " (hace falta ser administrador)" } else { "" });
    let aparte = format!("{ruta}.nuevo");
    let _ = sys::unlink(&aparte);
    let fd = sys::open(&aparte, abi::O_WRONLY | abi::O_CREAT | abi::O_EXCL);
    if fd < 0 { return Err(fallo(fd)); }
    let fd = fd as u64;
    let modo = match sys::chmod(&aparte, (modo & 0o7777) as u16) {
        e if e < 0 && e != -abi::ENOSYS => Err(e),
        _ => Ok(()),
    };
    let r = modo.and_then(|_| sys::write_all(fd, datos))
        .and_then(|_| match sys::fsync(fd) { e if e < 0 => Err(e), _ => Ok(()) });
    let cierre = sys::close(fd);
    let r = r.and(if cierre < 0 { Err(cierre) } else { Ok(()) })
        .and_then(|_| match sys::rename(&aparte, ruta) { e if e < 0 => Err(e), _ => Ok(()) });
    r.map_err(|e| { let _ = sys::unlink(&aparte); fallo(e) })
}

// --- Claves ----------------------------------------------------------------

fn leer_identidad(ruta: &str) -> Result<Option<Identidad>, String> {
    let Some(t) = leer_texto(ruta)? else { return Ok(None) };
    Identidad::leer(&t).map(Some).ok_or_else(|| format!("{ruta} no es una clave de `ssh --crear-clave`"))
}

fn ensenar(id: &Identidad) -> Result<u8, String> {
    for p in id.publicas() {
        sys::write_all(1, format!("{}\n", p.linea()).as_bytes()).map_err(|e| errno_str(e))?;
        decir(&format!("  {} {}\n", p.tipo, huella(&p.cable())));
    }
    Ok(0)
}

fn crear_clave() -> Result<u8, String> {
    // Si ya hay algo ahí, aunque no se entienda, no se pisa.
    if leer_fichero(IDENTIDAD)?.is_some() {
        return Err(format!("ya hay una clave en {IDENTIDAD}; se ve con `ssh --ver-clave`"));
    }
    let mut azar = [0; 64];
    if sys::getrandom(&mut azar) != 64 { return Err("el sistema no me da números al azar".into()); }
    let id = Identidad::nueva(&azar);
    guardar(IDENTIDAD, id.escribir().as_bytes(), 0o600)?;
    let publicas: String = id.publicas().iter().map(|p| format!("{}\n", p.linea())).collect();
    guardar(&format!("{IDENTIDAD}.pub"), publicas.as_bytes(), 0o644)?;
    decir(&format!("Clave creada. Lleva {IDENTIDAD}.pub a la otra máquina: en un soso, `ssh --autorizar FICHERO`;\nen otro sistema, la línea que entienda va en ~/.ssh/authorized_keys.\n"));
    ensenar(&id)
}

fn autorizar(fichero: &str) -> Result<u8, String> {
    let texto = leer_texto(fichero)?.ok_or_else(|| format!("no existe {fichero}"))?;
    let claves: Vec<Publica> = texto.lines().filter_map(Publica::leer).collect();
    if claves.is_empty() { return Err(format!("en {fichero} no hay ninguna clave ssh-mldsa-65 ni ssh-ed25519")); }
    for k in claves {
        let (ruta, largo) = if k.tipo == MLDSA65 { ("/etc/authorized_mldsa", k.cruda.len()) } else { ("/etc/authorized_key", k.cruda.len()) };
        let mut dentro = leer_fichero(ruta)?.unwrap_or_default();
        if dentro.len() % largo != 0 { return Err(format!("{ruta} está estropeado: no lo toco")); }
        if dentro.chunks(largo).any(|c| c == k.cruda) {
            decir(&format!("Ya podía entrar: {} {}\n", k.tipo, huella(&k.cable())));
            continue;
        }
        if dentro.len() / largo >= abi::SSH_MAX_AUTORIZADAS { return Err(format!("{ruta} ya tiene {} claves, que es el máximo", abi::SSH_MAX_AUTORIZADAS)); }
        dentro.extend_from_slice(&k.cruda);
        guardar(ruta, &dentro, 0o644)?;
        decir(&format!("Podrá entrar desde el próximo arranque: {} {}\n", k.tipo, huella(&k.cable())));
    }
    Ok(0)
}

fn olvidar(maquina: &str, puerto: u16) -> Result<u8, String> {
    let resto = conocidos::olvidar(&leer_texto(CONOCIDOS)?.unwrap_or_default(), maquina, puerto)
        .ok_or_else(|| format!("no conocía a {maquina}, puerto {puerto}"))?;
    guardar(CONOCIDOS, resto.as_bytes(), 0o644)?;
    Ok(0)
}

// --- Preguntas -------------------------------------------------------------

/// Una línea del teclado; `None` si no hay nadie o la cancelan.
fn preguntar(que: &str, secreta: bool) -> Option<String> {
    if !sys::isatty(0) { return None; }
    decir(que);
    let mut linea = Vec::new();
    let fin = loop {
        let mut b = [0];
        if sys::read(0, &mut b) != 1 { break None; }
        match b[0] {
            b'\r' | b'\n' => break String::from_utf8(core::mem::take(&mut linea)).ok(),
            4 => break None,
            8 | 127 => {
                // Se borra el carácter entero, no uno de sus bytes.
                while let Some(b) = linea.pop() { if b & 0xc0 != 0x80 { if !secreta { decir("\x08 \x08"); } break; } }
            }
            b if b >= 32 && linea.len() < 1024 => {
                linea.push(b);
                if !secreta { let _ = sys::write_all(2, &[b]); }
            }
            _ => {}
        }
    };
    decir("\n");
    fin
}

struct Teclado<'a> { con: &'a Conexion, conocidos: String, apuntar: bool }

impl Usuario for Teclado<'_> {
    fn fiarse(&mut self, tipo: &str, cable: &[u8]) -> bool {
        let Conexion { maquina, puerto, .. } = self.con;
        match conocidos::mirar(&self.conocidos, maquina, *puerto, tipo, cable) {
            Veredicto::Conocida => true,
            Veredicto::Distinta => {
                decir(&format!("ssh: ¡OJO! La clave de {maquina} (puerto {puerto}) NO es la de siempre.\n\
                    Puede que hayan reinstalado esa máquina, o que alguien se esté haciendo pasar por ella.\n\
                    La que enseña ahora: {tipo} {}\n\
                    Si sabes por qué ha cambiado: ssh --olvidar {maquina} -p {puerto}\n", huella(cable)));
                false
            }
            Veredicto::Nueva => {
                decir(&format!("Primera vez que entro en {maquina} (puerto {puerto}). Su clave:\n  {tipo} {}\n", huella(cable)));
                if !self.con.aceptar_nueva && !sys::isatty(0) {
                    decir("ssh: no tengo a quién preguntar; si te fías, --aceptar-nueva\n");
                }
                self.apuntar = self.con.aceptar_nueva
                    || preguntar("¿Es la suya? (si/no) ", false).is_some_and(|r| matches!(r.trim(), "si" | "sí" | "Si" | "Sí" | "SI" | "SÍ"));
                self.apuntar
            }
        }
    }

    fn contrasena(&mut self, intento: u32) -> Option<String> {
        if intento > 1 { decir("No es esa.\n"); }
        preguntar(&format!("Contraseña de {}@{}: ", self.con.usuario, self.con.maquina), true)
    }

    fn aviso(&mut self, texto: &str) {
        // Lo manda alguien que aún no ha dejado entrar: sin órdenes a la terminal.
        decir(&texto.chars().filter(|c| !c.is_control() || *c == '\n').collect::<String>());
    }
}

// --- La conexión -----------------------------------------------------------

fn direccion(maquina: &str) -> Result<[u8; 4], String> {
    let partes: Vec<Option<u8>> = maquina.split('.').map(|p| p.parse().ok()).collect();
    if let [Some(a), Some(b), Some(c), Some(d)] = partes[..] { return Ok([a, b, c, d]); }
    let mut ip = [0; 4];
    sys::dns_resolve(maquina, &mut ip).map_err(|e| format!("no encuentro {maquina}: {}", errno_str(e)))?;
    Ok(ip)
}

fn conectar(con: &Conexion) -> Result<u8, String> {
    let id = leer_identidad(con.identidad.as_deref().unwrap_or(IDENTIDAD))?;
    if let (None, Some(f)) = (&id, &con.identidad) { return Err(format!("no existe {f}")); }
    let mut quien = Teclado { con, conocidos: leer_texto(CONOCIDOS)?.unwrap_or_default(), apuntar: false };
    let es_tty = sys::isatty(0);
    let terminal = con.terminal.unwrap_or(es_tty && con.orden.is_none()).then(tamano);
    let addr = abi::SockAddr { addr: direccion(&con.maquina)?, port: con.puerto, _pad: 0 };
    let red = sys::tcp_connect(&addr, 15_000);
    if red < 0 { return Err(format!("{} (puerto {}) no contesta: {}", con.maquina, con.puerto, errno_str(red))); }
    let claves = id.as_ref().map(Identidad::claves).unwrap_or_default();
    let sin_clave = claves.is_empty();
    let sesion = Sesion::nueva(&con.usuario, claves, con.orden.clone(), terminal);
    let r = mover(sesion, red as u64, &mut quien, terminal);
    sys::close(red as u64);
    if sin_clave && r.is_err() { decir("ssh: esta máquina no tiene clave propia; `ssh --crear-clave` la crea\n"); }
    r
}

fn tamano() -> (u32, u32) {
    match sys::tty_size() { (0, _) | (_, 0) => (80, 24), t => t }
}

/// Lleva y trae hasta que se acabe. Sólo duerme cuando no queda nada por hacer.
fn mover(mut s: Sesion, red: u64, quien: &mut Teclado, mut terminal: Option<(u32, u32)>) -> Result<u8, String> {
    let texto = |e: soso_ssh_core::sesion::Fallo| format!("{e}");
    let mut buf = vec![0; 32 * 1024];
    // Lo recibido que la sesión aún no ha podido coger.
    let (mut llegado, mut cerrada) = (Vec::new(), false);
    let (mut entrada_abierta, mut dentro, mut apuntada) = (true, false, false);
    let mut escape = Escape::default();
    // Lo tecleado que aún no cabe en el canal.
    let mut tecleado: Vec<u8> = Vec::new();
    loop {
        let mut quieto = true;
        s.avanzar(quien).map_err(texto)?;
        if !apuntada && let Some((tipo, clave)) = s.servidor() {
            apuntada = true;
            if quien.con.detalles { decir(&format!("ssh: servidor comprobado con {tipo} {}\n", huella(clave))); }
            if quien.apuntar {
                let l = conocidos::linea(&quien.con.maquina, quien.con.puerto, tipo, clave);
                // Otro `ssh` pudo apuntar algo mientras se contestaba.
                let r = leer_texto(CONOCIDOS).and_then(|t| guardar(CONOCIDOS, (t.unwrap_or_default() + &l).as_bytes(), 0o644));
                if let Err(e) = r { decir(&format!("ssh: aviso: {e}; la próxima vez volveré a preguntar\n")); }
            }
        }
        if !dentro && let Some(como) = s.entrada_con() {
            dentro = true;
            if quien.con.detalles { decir(&format!("ssh: dentro con {como}\n")); }
            if terminal.is_some() {
                // Las teclas de control son para el otro lado.
                for sig in [senal::SIGINT, senal::SIGQUIT, senal::SIGTSTP, senal::SIGWINCH] { let _ = senal::capturar(sig); }
            }
        }
        while let Some((n, error)) = s.leer(&mut buf).map_err(texto)? {
            quieto = false;
            if sys::write_all(if error { 2 } else { 1 }, &buf[..n]).is_err() { return Err("no puedo escribir la salida".into()); }
        }
        if let Some(r) = s.terminada() { return r.map_err(texto); }

        if terminal.is_some() {
            for (sig, tecla) in [(senal::SIGINT, 3), (senal::SIGQUIT, 28), (senal::SIGTSTP, 26)] {
                if senal::tomar(sig) { tecleado.push(tecla); }
            }
            if s.lanzada() && terminal != Some(tamano()) {
                terminal = Some(tamano());
                if let Some((c, f)) = terminal { s.tamano(c, f).map_err(texto)?; }
            }
        }
        let n = s.cabe().min(tecleado.len());
        if n > 0 {
            let n = s.escribir(&tecleado[..n]).map_err(texto)?;
            tecleado.drain(..n);
            quieto = false;
        }

        let sale = s.por_mandar();
        let mut espera_red = false;
        if !sale.is_empty() {
            match sys::write_timeout(red, sale, 0) {
                n if n > 0 => { s.mandados(n as usize); quieto = false; }
                e if e == 0 || e == -abi::EAGAIN || e == -abi::EINTR => espera_red = true,
                // Ya no nos lee, pero lo que dijo antes de colgar aún vale.
                _ => { let n = sale.len(); s.mandados(n); }
            }
        }
        if !llegado.is_empty() {
            let n = s.llega(&llegado).map_err(texto)?;
            llegado.drain(..n);
            if n > 0 { quieto = false; }
        } else if cerrada {
            // En la próxima vuelta, `avanzar` o `terminada` dirán cómo acabó.
            s.red_cerrada();
            continue;
        }
        if !quieto { continue; }

        let leer_red = llegado.is_empty() && !cerrada;
        let leer_teclas = entrada_abierta && s.lanzada() && tecleado.is_empty() && s.cabe() > 0;
        let mut lista = Vec::with_capacity(3);
        if leer_red { lista.push(red as u32); }
        if espera_red { lista.push(red as u32 | abi::ESPERAR_ESCRITURA); }
        if leer_teclas { lista.push(0); }
        if lista.is_empty() { return Err("la sesión se ha quedado parada".into()); }
        // La consola de serie o la de otro SSH no avisan al cambiar de tamaño.
        let plazo = if terminal.is_some() { 2_000 } else { u64::MAX };
        match sys::esperar(&mut lista, plazo) {
            Ok(0) => continue,
            Ok(_) => {}
            Err(e) if e == -abi::EINTR => continue,
            Err(e) => return Err(format!("no puedo esperar a la red: {}", errno_str(e))),
        }
        let listo = |q: u32| lista.contains(&(q | abi::ESPERAR_LISTO));
        if leer_red && listo(red as u32) {
            match sys::read(red, &mut buf) {
                0 => cerrada = true,
                n if n > 0 => llegado.extend_from_slice(&buf[..n as usize]),
                e if e == -abi::EINTR || e == -abi::EAGAIN => {}
                e => return Err(format!("se cortó la conexión: {}", errno_str(e))),
            }
        }
        if leer_teclas && listo(0) {
            let n = s.cabe().min(buf.len());
            match sys::read(0, &mut buf[..n]) {
                n if n > 0 => {
                    let datos = &buf[..n as usize];
                    if terminal.is_some() {
                        let (d, cortar) = escape.filtrar(datos);
                        if cortar { decir("\nssh: sesión cortada\n"); return Ok(FALLO); }
                        tecleado = d;
                    } else { tecleado = datos.to_vec(); }
                }
                e if e == -abi::EINTR || e == -abi::EAGAIN => {}
                _ => { entrada_abierta = false; s.fin_de_entrada().map_err(texto)?; }
            }
        }
    }
}
