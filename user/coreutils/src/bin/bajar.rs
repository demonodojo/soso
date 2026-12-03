//! `bajar` — mide la velocidad de bajada TCP con un GET por HTTP.
//!
//! Existe para diagnosticar en placa una red lenta sin herramientas del host:
//! en QEMU la bajada iba a 80 KB/s porque la tarjeta declaraba ráfagas de un
//! paquete y la ventana TCP quedaba en un segmento (2026-12-03). Con `ip
//! rafaga N` se puede cambiar y volver a medir sin recompilar.
//!
//! Uso: `bajar http://host[:puerto]/ruta [--veces N]`
//!      `bajar --subir host:puerto [--mb N] [--veces N]`
//!
//! Sólo HTTP: el TLS mediría el cifrado, no la red. Cualquier fichero grande
//! servido por HTTP vale (p. ej. `python3 -m http.server` en otra máquina).
//! `--subir` mide el otro sentido: manda N MB (16 por defecto) a un puerto
//! TCP que se los trague (`scripts/medir-red.sh` levanta uno; también vale
//! `nc -l PUERTO > /dev/null`). Tras cada medida, lo que contó la tarjeta:
//! tramas, pérdidas y, en WiFi, los descartes del driver.
//! Sale con 0 si todo fue bien, 1 si no.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use libsoso::{abi, errno_str, println, sys};

libsoso::entry!(main);

const USO: &str = "uso: bajar http://host[:puerto]/ruta [--veces N]\n     bajar --subir host:puerto [--mb N] [--veces N]";
/// Sin datos durante este tiempo, se da por cortada.
const PLAZO_MS: u64 = 15_000;

struct Url<'a> {
    host: &'a str,
    puerto: u16,
    ruta: &'a str,
}

fn partir_url(url: &str) -> Option<Url<'_>> {
    let resto = url.strip_prefix("http://")?;
    let (autoridad, ruta) = match resto.find('/') {
        Some(i) => (&resto[..i], &resto[i..]),
        None => (resto, "/"),
    };
    let (host, puerto) = match autoridad.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().ok()?),
        None => (autoridad, 80),
    };
    (!host.is_empty()).then_some(Url { host, puerto, ruta })
}

fn parse_ip(s: &str) -> Option<[u8; 4]> {
    let mut oct = [0u8; 4];
    let mut n = 0;
    for parte in s.split('.') {
        if n >= 4 {
            return None;
        }
        oct[n] = parte.parse().ok()?;
        n += 1;
    }
    (n == 4).then_some(oct)
}

fn main(args: &[String]) -> u8 {
    let mut url = None;
    let mut veces = 1u32;
    let mut subir: Option<&str> = None;
    let mut mb = 16u64;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--veces" => {
                veces = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(0);
                i += 2;
            }
            "--subir" => {
                subir = args.get(i + 1).map(|s| s.as_str());
                i += 2;
            }
            "--mb" => {
                mb = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(0);
                i += 2;
            }
            u if url.is_none() => {
                url = Some(u);
                i += 1;
            }
            _ => {
                println!("{USO}");
                return 2;
            }
        }
    }
    if let Some(destino) = subir {
        return cmd_subir(destino, mb, veces);
    }
    let Some(url) = url else {
        println!("{USO}");
        return 2;
    };
    if url.starts_with("https://") {
        println!("bajar: sólo http:// (el TLS mediría el cifrado, no la red)");
        return 2;
    }
    let (Some(u), 1..=100) = (partir_url(url), veces) else {
        println!("{USO}");
        return 2;
    };
    let ip = match parse_ip(u.host) {
        Some(ip) => ip,
        None => {
            let mut ip = [0u8; 4];
            if let Err(e) = sys::dns_resolve(u.host, &mut ip) {
                println!("bajar: {}: {}", u.host, errno_str(e));
                return 1;
            }
            ip
        }
    };
    let rafaga = match sys::net_rafaga() {
        Ok((_, en_uso)) => format!("ráfaga {en_uso}"),
        Err(_) => String::from("ráfaga desconocida (kernel anterior)"),
    };
    println!(
        "bajar: {}.{}.{}.{}:{}{} ({rafaga})",
        ip[0], ip[1], ip[2], ip[3], u.puerto, u.ruta
    );
    let mut mejor = 0u64;
    let mut mayor = 0u64;
    for _ in 0..veces {
        let antes = sys::net_contadores().ok();
        match una(&u, ip) {
            Ok((bytes, ms)) => {
                let kbs = bytes * 1000 / 1024 / ms.max(1);
                println!("bajar: {bytes} B en {ms} ms → {kbs} KB/s");
                informar_tarjeta(antes);
                mejor = mejor.max(kbs);
                mayor = mayor.max(bytes);
            }
            Err(m) => {
                println!("bajar: {m}");
                return 1;
            }
        }
    }
    if mayor < 1024 * 1024 {
        println!("bajar: con menos de 1 MiB la medida no vale; usa un fichero más grande");
    } else if mejor < 300 {
        if let Ok((_, en_uso)) = sys::net_rafaga()
            && (1..=2).contains(&en_uso)
        {
            println!(
                "bajar: lento con ráfaga {en_uso}: la ventana TCP es de un segmento o dos. \
                 Prueba `ip rafaga 16` y vuelve a medir."
            );
        }
    }
    0
}

/// Lo que contó la tarjeta desde `antes`: tramas en cada sentido, tamaño medio
/// de las recibidas, pérdidas y, en WiFi, los descartes del driver.
fn informar_tarjeta(antes: Option<abi::NetContadores>) {
    let (Some(a), Ok(c)) = (antes, sys::net_contadores()) else {
        return;
    };
    let rx = c.rx_tramas.saturating_sub(a.rx_tramas);
    let media = c.rx_bytes.saturating_sub(a.rx_bytes) / rx.max(1);
    let perd = if c.rx_perdidas == u64::MAX {
        String::from("no las cuenta")
    } else {
        format!("{}", c.rx_perdidas.saturating_sub(a.rx_perdidas))
    };
    println!(
        "  tarjeta: rx {rx} tramas (media {media} B), tx {} tramas, perdidas {perd}, ráfaga {}",
        c.tx_tramas.saturating_sub(a.tx_tramas),
        c.rafaga
    );
    if c.es_wifi != 0 {
        println!(
            "  wifi: rx bien {}, cola llena {}, malas {}, envío con cola llena {}, sondeo máx {} ms",
            c.wifi_rx_ok.saturating_sub(a.wifi_rx_ok),
            c.wifi_rxq_llena.saturating_sub(a.wifi_rxq_llena),
            c.wifi_rx_malas.saturating_sub(a.wifi_rx_malas),
            c.wifi_tx_cola_llena.saturating_sub(a.wifi_tx_cola_llena),
            c.wifi_sondeo_max_ms
        );
    }
}

/// `--subir host:puerto`: manda `mb` MiB y mide hasta que el último byte sale
/// y el otro extremo cierra (o se cierra la escritura).
fn cmd_subir(destino: &str, mb: u64, veces: u32) -> u8 {
    let Some((host, puerto)) = destino.rsplit_once(':') else {
        println!("{USO}");
        return 2;
    };
    let (Ok(puerto), 1..=4096, 1..=100) = (puerto.parse::<u16>(), mb, veces) else {
        println!("{USO}");
        return 2;
    };
    let ip = match parse_ip(host) {
        Some(ip) => ip,
        None => {
            let mut ip = [0u8; 4];
            if let Err(e) = sys::dns_resolve(host, &mut ip) {
                println!("bajar: {host}: {}", errno_str(e));
                return 1;
            }
            ip
        }
    };
    println!("bajar: subiendo {mb} MiB a {}.{}.{}.{}:{puerto}", ip[0], ip[1], ip[2], ip[3]);
    let trozo = vec![0x5au8; 64 * 1024];
    for _ in 0..veces {
        let antes = sys::net_contadores().ok();
        let sa = abi::SockAddr { addr: ip, port: puerto, _pad: 0 };
        let fd = sys::tcp_connect(&sa, 10_000);
        if fd < 0 {
            println!("bajar: no conecta: {}", errno_str(fd));
            return 1;
        }
        let fd = fd as u64;
        let total = mb * 1024 * 1024;
        let t0 = ahora_ms();
        let mut enviado = 0u64;
        while enviado < total {
            let n = (total - enviado).min(trozo.len() as u64) as usize;
            if let Err(e) = sys::write_all(fd, &trozo[..n]) {
                let _ = sys::close(fd);
                println!("bajar: cortada tras {enviado} B: {}", errno_str(e));
                return 1;
            }
            enviado += n as u64;
        }
        // Cerrar la escritura y esperar el cierre del otro lado: así el
        // tiempo incluye lo que aún estaba en el búfer del socket.
        let _ = sys::tcp_shutdown(fd);
        let mut basura = [0u8; 512];
        while sys::read_timeout(fd, &mut basura, PLAZO_MS) > 0 {}
        let ms = ahora_ms().saturating_sub(t0);
        let _ = sys::close(fd);
        println!("bajar: {enviado} B subidos en {ms} ms → {} KB/s", enviado * 1000 / 1024 / ms.max(1));
        informar_tarjeta(antes);
    }
    0
}

/// Un GET: bytes recibidos (cabeceras incluidas) y milisegundos desde que se
/// pidió hasta el cierre.
fn una(u: &Url<'_>, ip: [u8; 4]) -> Result<(u64, u64), String> {
    let sa = abi::SockAddr { addr: ip, port: u.puerto, _pad: 0 };
    let fd = sys::tcp_connect(&sa, 10_000);
    if fd < 0 {
        return Err(format!("no conecta: {}", errno_str(fd)));
    }
    let fd = fd as u64;
    let peticion = format!(
        "GET {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: soso-bajar\r\nConnection: close\r\n\r\n",
        u.ruta, u.host
    );
    let t0 = ahora_ms();
    if let Err(e) = sys::write_all(fd, peticion.as_bytes()) {
        let _ = sys::close(fd);
        return Err(format!("no pude pedir: {}", errno_str(e)));
    }
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    let mut primera = true;
    loop {
        let n = sys::read_timeout(fd, &mut buf, PLAZO_MS);
        if n == 0 {
            break;
        }
        if n < 0 {
            let _ = sys::close(fd);
            return Err(format!("cortada tras {total} B: {}", errno_str(n)));
        }
        if primera {
            primera = false;
            let cab = &buf[..(n as usize).min(64)];
            let linea = cab.split(|b| *b == b'\r').next().unwrap_or(cab);
            if !linea.windows(4).any(|w| w == b" 200") {
                println!(
                    "bajar: aviso, el servidor contesta «{}»",
                    core::str::from_utf8(linea).unwrap_or("?")
                );
            }
        }
        total += n as u64;
    }
    let ms = ahora_ms().saturating_sub(t0);
    let _ = sys::close(fd);
    Ok((total, ms))
}

fn ahora_ms() -> u64 {
    let mut t = abi::Timespec::default();
    if sys::clock_gettime(abi::CLOCK_MONOTONIC, &mut t) < 0 {
        return 0;
    }
    t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000
}
