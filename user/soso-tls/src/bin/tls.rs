//! `tls HOST[:PUERTO] [--pq] [-q]` — pega la entrada y la salida estándar a
//! una conexión TLS abierta por el servicio `soso-tls` (intercambio de claves
//! post-cuántico `X25519MLKEM768` si el servidor lo habla).
//!
//! Lo que llega por la entrada sale cifrado hacia el servidor; lo que el
//! servidor contesta va a la salida. Al acabar la entrada se sigue esperando
//! la respuesta hasta que el servidor cierre. Antes de los datos, a la salida
//! de error: la versión, el grupo y la suite negociados (salvo con `-q`).
//!
//! `--pq` exige el grupo post-cuántico: con un servidor que no lo hable,
//! la conexión falla. Sale con 0 si todo fue bien, 1 si no, 2 si el uso no.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use libsoso::{abi, sys, thread};

libsoso::entry!(main);

const USO: &str = "uso: tls HOST[:PUERTO] [--pq] [-q]";

fn decir(s: &str) {
    let _ = sys::write_all(2, s.as_bytes());
}

static mut SOCKET: u64 = 0;

/// Hilo: la entrada estándar hacia el socket; al acabar, cierra la escritura.
extern "C" fn entrada(_: u64) -> ! {
    let fd = unsafe { SOCKET };
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = sys::read(0, &mut buf);
        if n <= 0 || sys::write_all(fd, &buf[..n as usize]).is_err() {
            break;
        }
    }
    let _ = sys::tcp_shutdown(fd);
    sys::exit(0)
}

fn main(args: &[String]) -> u8 {
    let mut destino = None;
    let mut pq = false;
    let mut callado = false;
    for a in args {
        match a.as_str() {
            "--pq" => pq = true,
            "-q" => callado = true,
            "-h" | "--ayuda" | "--help" => {
                decir(&format!("{USO}\n"));
                return 0;
            }
            d if destino.is_none() && !d.starts_with('-') => destino = Some(d),
            _ => {
                decir(&format!("{USO}\n"));
                return 2;
            }
        }
    }
    let Some(destino) = destino else {
        decir(&format!("{USO}\n"));
        return 2;
    };
    let sa = abi::SockAddr { addr: [127, 0, 0, 1], port: soso_tls::PUERTO, _pad: 0 };
    let fd = sys::tcp_connect(&sa, 5_000);
    if fd < 0 {
        decir(&format!(
            "tls: el servicio soso-tls no contesta en 127.0.0.1:{} ({})\n",
            soso_tls::PUERTO,
            libsoso::errno_str(fd)
        ));
        return 1;
    }
    let fd = fd as u64;
    let pet = if pq { format!("{destino} pq\n") } else { format!("{destino}\n") };
    if sys::write_all(fd, pet.as_bytes()).is_err() {
        decir("tls: no pude hablar con soso-tls\n");
        return 1;
    }
    // La respuesta del servicio, byte a byte hasta el salto de línea: lo que
    // venga detrás ya son datos del servidor.
    let mut linea = Vec::new();
    let mut b = [0u8; 1];
    loop {
        if sys::read_timeout(fd, &mut b, 60_000) != 1 {
            decir("tls: soso-tls cerró sin contestar\n");
            return 1;
        }
        if b[0] == b'\n' {
            break;
        }
        linea.push(b[0]);
    }
    let linea = String::from_utf8_lossy(&linea);
    if let Some(m) = linea.strip_prefix("ERR ") {
        decir(&format!("tls: {destino}: {m}\n"));
        return 1;
    }
    if !callado {
        decir(&format!("tls: {destino}: {}\n", linea.strip_prefix("OK ").unwrap_or(&linea)));
    }
    unsafe { SOCKET = fd };
    if let Err(e) = thread::spawn(entrada, 0) {
        decir(&format!("tls: no pude crear el hilo de entrada ({e})\n"));
        return 1;
    }
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let n = sys::read(fd, &mut buf);
        if n <= 0 {
            break;
        }
        if sys::write_all(1, &buf[..n as usize]).is_err() {
            break;
        }
    }
    0
}
