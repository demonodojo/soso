//! `redmon` — vigila la red: una línea por segundo con lo que pasa por la
//! tarjeta.
//!
//! Pensado para diagnosticar una red lenta en placa: se deja corriendo en una
//! sesión SSH mientras otra baja algo (`bajar`, `soso-pkg`). Cada línea:
//!
//! ```text
//!   t   rx KB/s  tramas  tx KB/s  tramas  perd  hueco  ráfaga  [wifi: ok cola malas txllena]
//! ```
//!
//! - `perd`: tramas que la tarjeta tiró en ese segundo por cola llena (`-` si
//!   la tarjeta no lo cuenta). Si sube, la ráfaga es mayor que su cola.
//! - `hueco`: el mayor tiempo sin sondear la pila de red en ese segundo. Con
//!   decenas de ms, las tramas esperan en la tarjeta aunque la red vaya bien.
//! - En WiFi, los contadores del driver: tramas buenas, tiradas por cola de
//!   recepción llena, malas (truncadas, de otra VIF, sin cifrar…) y envíos con
//!   la cola llena.
//!
//! Uso: `redmon [-n SEGUNDOS] [-i MS]`. Sin `-n`, hasta Ctrl-C. Al acabar
//! imprime el total y la media.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use libsoso::{abi, errno_str, println, sys};

libsoso::entry!(main);

const USO: &str = "uso: redmon [-n SEGUNDOS] [-i MS]";

fn ahora_ms() -> u64 {
    let mut t = abi::Timespec::default();
    if sys::clock_gettime(abi::CLOCK_MONOTONIC, &mut t) < 0 {
        return 0;
    }
    t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000
}

/// KB/s de `bytes` en `ms`.
fn kbs(bytes: u64, ms: u64) -> u64 {
    bytes * 1000 / 1024 / ms.max(1)
}

fn main(args: &[String]) -> u8 {
    let mut segundos: Option<u64> = None;
    let mut intervalo = 1000u64;
    let mut i = 0;
    while i < args.len() {
        let v = args.get(i + 1).and_then(|s| s.parse::<u64>().ok());
        match (args[i].as_str(), v) {
            ("-n", Some(n)) if n > 0 => segundos = Some(n),
            ("-i", Some(ms)) if (100..=60_000).contains(&ms) => intervalo = ms,
            _ => {
                println!("{USO}");
                return 2;
            }
        }
        i += 2;
    }
    let primero = match sys::net_contadores() {
        Ok(c) => c,
        Err(e) => {
            println!("redmon: no puedo leer los contadores de red: {}", errno_str(e));
            return 1;
        }
    };
    let wifi = primero.es_wifi != 0;
    println!(
        "    t  rx KB/s  tramas  tx KB/s  tramas  perd  hueco  ráfaga{}",
        if wifi { "   wifi: ok  cola  malas  txllena" } else { "" }
    );
    let t0 = ahora_ms();
    let mut antes = primero;
    let mut t_antes = t0;
    let mut vueltas = 0u64;
    let mut hueco_max_total = 0u64;
    loop {
        let _ = sys::sleep_ms(intervalo);
        let Ok(c) = sys::net_contadores() else { break };
        let t = ahora_ms();
        let ms = t.saturating_sub(t_antes);
        let perd = if c.rx_perdidas == u64::MAX {
            String::from("-")
        } else {
            format!("{}", c.rx_perdidas.saturating_sub(antes.rx_perdidas))
        };
        let hueco = if c.hueco_sondeo_max_us >= 10_000 {
            format!("{}ms", c.hueco_sondeo_max_us / 1000)
        } else {
            format!("{}µs", c.hueco_sondeo_max_us)
        };
        hueco_max_total = hueco_max_total.max(c.hueco_sondeo_max_us);
        let extra = if wifi {
            format!(
                "   {:>8} {:>5} {:>6} {:>8}",
                c.wifi_rx_ok.saturating_sub(antes.wifi_rx_ok),
                c.wifi_rxq_llena.saturating_sub(antes.wifi_rxq_llena),
                c.wifi_rx_malas.saturating_sub(antes.wifi_rx_malas),
                c.wifi_tx_cola_llena.saturating_sub(antes.wifi_tx_cola_llena)
            )
        } else {
            String::new()
        };
        println!(
            "{:>5} {:>8} {:>7} {:>8} {:>7} {:>5} {:>6} {:>7}{extra}",
            (t - t0) / 1000,
            kbs(c.rx_bytes.saturating_sub(antes.rx_bytes), ms),
            c.rx_tramas.saturating_sub(antes.rx_tramas),
            kbs(c.tx_bytes.saturating_sub(antes.tx_bytes), ms),
            c.tx_tramas.saturating_sub(antes.tx_tramas),
            perd,
            hueco,
            c.rafaga
        );
        antes = c;
        t_antes = t;
        vueltas += 1;
        if segundos.is_some_and(|n| t - t0 >= n * 1000) {
            break;
        }
    }
    let ms = t_antes.saturating_sub(t0);
    println!(
        "redmon: {vueltas} muestras en {} s: rx {} KB/s de media ({} tramas), tx {} KB/s ({} tramas), hueco de sondeo máximo {} ms",
        ms / 1000,
        kbs(antes.rx_bytes.saturating_sub(primero.rx_bytes), ms),
        antes.rx_tramas.saturating_sub(primero.rx_tramas),
        kbs(antes.tx_bytes.saturating_sub(primero.tx_bytes), ms),
        antes.tx_tramas.saturating_sub(primero.tx_tramas),
        hueco_max_total / 1000
    );
    0
}
