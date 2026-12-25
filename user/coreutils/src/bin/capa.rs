//! capa: «sudo de capacidades». Lanza **un** programa con capacidades extra.
//!
//!     capa SystemUpdate -- /bin/soso-update aplicar --local /tmp/r
//!
//! Pide las capacidades al kernel para el siguiente spawn y lanza el programa
//! con la misma entrada y salida. El kernel sólo las concede si ese ELF exacto
//! figura en su política compilada; si no, el spawn falla con «permiso
//! denegado» y no se ejecuta nada. Los hijos del programa no heredan las
//! capacidades. Diseño: docs/PLAN-CAPACIDADES-SSH.md.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use libsoso::{abi, println, sys};

libsoso::entry!(main);

fn uso() -> u8 {
    println!("uso: capa <Capacidad[,Capacidad…]> [--] <programa> [argumentos…]");
    println!("capacidades: {}", abi::CAP_NOMBRES.iter().map(|(n, _)| *n)
        .filter(|n| *n != "SecurityAdmin").collect::<Vec<_>>().join(", "));
    2
}

fn main(args: &[String]) -> u8 {
    // `args` no incluye el nombre del programa (como en kill o halt).
    let mut resto = args.iter();
    let Some(lista) = resto.next() else { return uso() };
    let Some(mascara) = abi::cap_mascara(lista) else {
        println!("capa: capacidad desconocida en «{lista}»");
        return uso();
    };
    let mut programa: Vec<&str> = resto.map(|s| s.as_str()).collect();
    if programa.first() == Some(&"--") { programa.remove(0); }
    let Some(&nombre) = programa.first() else { return uso() };
    // Sin búsqueda en PATH: el kernel decide por el binario exacto, y una
    // ruta explícita deja claro cuál es.
    let ruta = if nombre.contains('/') { String::from(nombre) } else { format!("/bin/{nombre}") };

    let r = sys::cap_request(mascara);
    if r < 0 {
        println!("capa: el kernel rechazó la petición (errno {})", -r);
        return 1;
    }
    let pid = sys::spawn_io_full(&ruta, &programa, &[], [0, 1, 2, abi::FD_KERNEL_LOG]);
    if pid < 0 {
        if pid == -(abi::EACCES as i64) {
            println!("capa: permiso denegado: {ruta} no tiene autorizadas esas capacidades");
            if ruta == "/bin/soso-update" {
                println!("  este soso-update no va firmado ni es el de este kernel; prueba: soso-pkg actualizar soso-update");
            }
        } else {
            println!("capa: no pude lanzar {ruta} (errno {})", -pid);
        }
        return 1;
    }
    loop {
        match sys::waitpid(pid, 0) {
            Ok(Some((_, tipo, codigo))) if tipo == abi::WAIT_EXIT => return codigo,
            Ok(_) => continue,
            Err(e) => {
                println!("capa: espera fallida (errno {})", -e);
                return 1;
            }
        }
    }
}
