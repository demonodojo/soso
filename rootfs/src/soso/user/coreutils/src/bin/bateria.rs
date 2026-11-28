//! `bateria` — estado de la batería y del cargador (ACPI).
//!
//! Lo cuenta el kernel ejecutando los métodos `_BST`/`_BIF`/`_PSR` de la placa
//! (`SYS_BATERIA`). La primera llamada tras arrancar tarda un poco: carga las
//! tablas ACPI en el intérprete.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use libsoso::{abi, errno_str, println, sys};

libsoso::entry!(main);

fn main(args: &[String]) -> u8 {
    // `--iniciar`: sólo carga las tablas, sin escribir nada. Lo lanza el
    // escritorio al arrancar para no quedarse él esperando.
    let callado = match args {
        [] => false,
        [a] if a == "--iniciar" => true,
        _ => {
            println!("uso: bateria");
            return 2;
        }
    };
    let mut b = abi::Bateria::default();
    let rc = sys::bateria(&mut b);
    if callado {
        return if rc < 0 { 1 } else { 0 };
    }
    if rc < 0 {
        println!("bateria: {}", errno_str(rc));
        return 1;
    }
    let f = b.flags;
    if f & (abi::BAT_PRESENTE | abi::BAT_RED_CONOCIDA) == 0 {
        println!("sin batería (o la placa no la declara en ACPI)");
        return 0;
    }
    let red = if f & abi::BAT_RED_CONOCIDA == 0 {
        "cargador: no se sabe"
    } else if f & abi::BAT_EN_RED != 0 {
        "enchufado"
    } else {
        "a batería"
    };
    if f & abi::BAT_PRESENTE == 0 {
        println!("sin batería; {red}");
        return 0;
    }
    let estado = if f & abi::BAT_CARGANDO != 0 {
        "cargando"
    } else if f & abi::BAT_DESCARGANDO != 0 {
        "descargando"
    } else {
        "sin cargar ni descargar"
    };
    let n = |v: u32| v != abi::BAT_DESCONOCIDO;
    if n(b.porcentaje) {
        println!("{} %  {estado}, {red}", b.porcentaje);
    } else {
        println!("¿? %  {estado}, {red}");
    }
    if n(b.minutos) {
        let que = if f & abi::BAT_CARGANDO != 0 { "para llenarse" } else { "de batería" };
        println!("quedan {} h {:02} min {que}", b.minutos / 60, b.minutos % 60);
    }
    if n(b.tasa_mw) && b.tasa_mw > 0 {
        println!("potencia: {}.{} W", b.tasa_mw / 1000, b.tasa_mw % 1000 / 100);
    }
    if n(b.restante_mwh) && n(b.llena_mwh) {
        println!("carga: {:.1} de {:.1} Wh", b.restante_mwh as f32 / 1000.0, b.llena_mwh as f32 / 1000.0);
    }
    if n(b.llena_mwh) && n(b.diseno_mwh) && b.diseno_mwh > 0 {
        println!("salud: {} % de la capacidad de fábrica", b.llena_mwh as u64 * 100 / b.diseno_mwh as u64);
    }
    if n(b.voltaje_mv) {
        println!("voltaje: {}.{:02} V", b.voltaje_mv / 1000, b.voltaje_mv % 1000 / 10);
    }
    if f & abi::BAT_CRITICA != 0 {
        println!("¡batería en nivel crítico!");
    }
    0
}
