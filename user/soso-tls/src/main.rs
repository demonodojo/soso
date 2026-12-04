//! `soso-tls` — conexiones TLS con intercambio de claves post-cuántico para
//! cualquier programa de soso.
//!
//! Sin argumentos es el servicio: escucha en `127.0.0.1:7443` y por cada
//! conexión lanza `soso-tls --tunel` con el socket en su fd 0. El protocolo
//! está en `lib.rs`. Sólo atiende conexiones de la propia máquina: si una
//! llega de fuera, se cierra sin leerla.
//!
//! `soso-tls --tunel` lee la línea de petición, abre el TCP, hace el handshake
//! y mueve bytes en los dos sentidos hasta que el servidor cierre.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use libsoso::{abi, logln, println, sys};
use soso_abi::SockAddr;
use soso_http::TcpTransport;
use soso_http::tunel::{Estado, Opciones, Tunel};

libsoso::entry!(main);

/// Fd del programa local en el proceso del túnel.
const LOCAL: u64 = 0;
/// Plazo para conectar con el servidor remoto.
const PLAZO_CONEXION_MS: u64 = 15_000;

fn main(args: &[String]) -> u8 {
    match args.first().map(|s| s.as_str()) {
        None => servicio(),
        Some("--tunel") => tunel(),
        _ => {
            println!("uso: soso-tls            (el servicio, en 127.0.0.1:{})", soso_tls::PUERTO);
            println!("     tls HOST[:PUERTO]   (cliente; ver `tls --ayuda`)");
            2
        }
    }
}

fn servicio() -> u8 {
    let l = sys::tcp_listen(soso_tls::PUERTO);
    if l < 0 {
        println!("soso-tls: no puedo escuchar en :{} ({})", soso_tls::PUERTO, libsoso::errno_str(l));
        return 1;
    }
    let l = l as u64;
    logln!("soso-tls: escuchando en 127.0.0.1:{}", soso_tls::PUERTO);
    loop {
        // Recoger los túneles que acabaron (si no, quedan zombis).
        while let Ok(Some(_)) = sys::waitpid(-1, abi::WNOHANG) {}
        let c = sys::tcp_accept(l, 5_000);
        if c < 0 {
            continue;
        }
        let c = c as u64;
        match sys::tcp_addrs(c) {
            Ok([_, remota]) if remota.addr[0] == 127 => {}
            Ok([_, remota]) => {
                let a = remota.addr;
                logln!("soso-tls: rechazo una conexión de {}.{}.{}.{}", a[0], a[1], a[2], a[3]);
                let _ = sys::close(c);
                continue;
            }
            Err(e) => {
                logln!("soso-tls: sin dirección del par ({e}); la cierro");
                let _ = sys::close(c);
                continue;
            }
        }
        let pid = sys::spawn_io_full(
            "/bin/soso-tls",
            &["/bin/soso-tls", "--tunel"],
            &[],
            [c, abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_KERNEL_LOG],
        );
        if pid < 0 {
            let _ = sys::write_all(c, format!("ERR no pude lanzar el túnel ({pid})\n").as_bytes());
        }
        let _ = sys::close(c);
    }
}

struct Net;

impl TcpTransport for Net {
    fn dns_resolve(&self, host: &str, out: &mut [u8; 4]) -> Result<(), i64> {
        sys::dns_resolve(host, out)
    }
    fn tcp_connect(&self, addr: SockAddr, timeout_ms: u64) -> Result<u64, i64> {
        let fd = sys::tcp_connect(&addr, timeout_ms);
        if fd < 0 { Err(fd) } else { Ok(fd as u64) }
    }
    fn read_timeout(&self, fd: u64, buf: &mut [u8], timeout_ms: u64) -> i64 {
        sys::read_timeout(fd, buf, timeout_ms)
    }
    fn write_all(&self, fd: u64, data: &[u8]) -> Result<(), i64> {
        sys::write_all(fd, data)
    }
    fn close(&self, fd: u64) {
        let _ = sys::close(fd);
    }
}

fn reloj() -> Option<u64> {
    let mut ts = abi::Timespec::default();
    if sys::clock_gettime(abi::CLOCK_REALTIME, &mut ts) != 0 {
        return None;
    }
    Some(ts.tv_sec as u64)
}

/// La primera línea del programa local (hasta 512 bytes y 10 s).
fn leer_linea() -> Option<String> {
    let mut linea = Vec::new();
    let mut b = [0u8; 1];
    while linea.len() < 512 {
        if sys::read_timeout(LOCAL, &mut b, 10_000) != 1 {
            return None;
        }
        if b[0] == b'\n' {
            return String::from_utf8(linea).ok();
        }
        linea.push(b[0]);
    }
    None
}

fn parse_ip(s: &str) -> Option<[u8; 4]> {
    let mut oct = [0u8; 4];
    let mut n = 0;
    for p in s.split('.') {
        if n >= 4 {
            return None;
        }
        oct[n] = p.parse().ok()?;
        n += 1;
    }
    (n == 4).then_some(oct)
}

fn error(motivo: &str) -> u8 {
    let _ = sys::write_all(LOCAL, format!("ERR {motivo}\n").as_bytes());
    let _ = sys::close(LOCAL);
    1
}

fn motivo(e: soso_http::HttpError) -> String {
    use soso_http::HttpError as E;
    match e {
        E::Tls(m) => format!("TLS: {m}"),
        E::Io(d) => String::from(d),
        E::Clock => String::from("el reloj no sirve para validar certificados"),
        E::Interrupted => String::from("interrumpido"),
        E::Dns => String::from("DNS"),
        E::Parse => String::from("respuesta ilegible"),
        E::ParseDetail(d) => d,
    }
}

fn raices_extra() -> Vec<Vec<u8>> {
    let fd = sys::open(soso_tls::RAICES, abi::O_RDONLY);
    if fd < 0 {
        return Vec::new();
    }
    let mut pem = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = sys::read(fd as u64, &mut buf);
        if n <= 0 {
            break;
        }
        pem.extend_from_slice(&buf[..n as usize]);
    }
    let _ = sys::close(fd as u64);
    match soso_tls::certificados_pem(&pem) {
        Ok(v) => v,
        Err(m) => {
            logln!("soso-tls: {}: {m}; no las uso", soso_tls::RAICES);
            Vec::new()
        }
    }
}

fn tunel() -> u8 {
    soso_http::set_wall_clock(reloj);
    let Some(linea) = leer_linea() else {
        return error("no llegó la línea HOST[:PUERTO][ pq]");
    };
    let pet = match soso_tls::leer_peticion(&linea) {
        Ok(p) => p,
        Err(m) => return error(m),
    };
    let ip = match parse_ip(&pet.host) {
        Some(ip) => ip,
        None => {
            let mut ip = [0u8; 4];
            if let Err(e) = sys::dns_resolve(&pet.host, &mut ip) {
                return error(&format!("DNS de {}: {}", pet.host, libsoso::errno_str(e)));
            }
            ip
        }
    };
    let sa = SockAddr { addr: ip, port: pet.puerto, _pad: 0 };
    let remoto = sys::tcp_connect(&sa, PLAZO_CONEXION_MS);
    if remoto < 0 {
        return error(&format!(
            "no conecta con {}.{}.{}.{}:{}: {}",
            ip[0], ip[1], ip[2], ip[3], pet.puerto, libsoso::errno_str(remoto)
        ));
    }
    let remoto = remoto as u64;
    let op = Opciones { solo_pq: pet.solo_pq, raices_extra: raices_extra(), plazo_ms: 30_000 };
    let mut tun = match Tunel::conectar(&Net, remoto, &pet.host, &op) {
        Ok(t) => t,
        Err(e) => {
            let _ = sys::close(remoto);
            return error(&motivo(e));
        }
    };
    let ok = format!("OK {} {} {}\n", tun.version(), tun.grupo(), tun.suite());
    logln!("soso-tls: {}:{} {}", pet.host, pet.puerto, ok.trim_end());
    if sys::write_all(LOCAL, ok.as_bytes()).is_err() {
        return 1;
    }
    let r = mover(&mut tun, remoto);
    let _ = sys::close(remoto);
    let _ = sys::close(LOCAL);
    match r {
        Ok(()) => 0,
        Err(m) => {
            logln!("soso-tls: {}:{}: {m}", pet.host, pet.puerto);
            1
        }
    }
}

/// Mueve bytes hasta que el servidor cierre o el programa local se vaya.
fn mover(tun: &mut Tunel, remoto: u64) -> Result<(), String> {
    let mut buf = vec![0u8; 32 * 1024];
    let mut plano = Vec::new();
    let mut local_abierto = true;
    loop {
        let mut lista = [remoto as u32, LOCAL as u32];
        let n = if local_abierto { 2 } else { 1 };
        sys::esperar(&mut lista[..n], u64::MAX).map_err(|e| format!("esperar: {e}"))?;
        if lista[0] & abi::ESPERAR_LISTO != 0 {
            let r = sys::read_timeout(remoto, &mut buf, 1_000);
            if r == 0 {
                return Ok(());
            }
            if r > 0 {
                let e = tun
                    .recibido(&Net, &buf[..r as usize], &mut plano)
                    .map_err(motivo)?;
                if !plano.is_empty() {
                    if sys::write_all(LOCAL, &plano).is_err() {
                        // El programa local ya no está.
                        tun.cerrar(&Net);
                        return Ok(());
                    }
                    plano.clear();
                }
                if e == Estado::CerradoPorElPar {
                    return Ok(());
                }
            } else if r != -(abi::EAGAIN as i64) {
                return Err(format!("leer del servidor: {}", libsoso::errno_str(r)));
            }
        }
        if local_abierto && lista[1] & abi::ESPERAR_LISTO != 0 {
            let r = sys::read_timeout(LOCAL, &mut buf, 1_000);
            if r > 0 {
                tun.enviar(&Net, &buf[..r as usize], &mut plano).map_err(motivo)?;
                if !plano.is_empty() {
                    let _ = sys::write_all(LOCAL, &plano);
                    plano.clear();
                }
            } else if r == 0 || r != -(abi::EAGAIN as i64) {
                // Fin de la petición: se sigue esperando la respuesta.
                local_abierto = false;
            }
        }
    }
}
