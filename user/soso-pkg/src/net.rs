//! HTTPS para índice y paquetes.

use alloc::format;
use alloc::vec::Vec;
use libsoso::{logln, sys};

use crate::progreso::{self, Linea};
use soso_abi::SockAddr;
use soso_http::TcpTransport;

struct Net;

fn guest_wall_clock() -> Option<u64> {
    let mut ts = soso_abi::Timespec::default();
    if sys::clock_gettime(soso_abi::CLOCK_REALTIME, &mut ts) != 0 {
        return None;
    }
    let secs = ts.tv_sec as u64;
    if secs < 1_000_000_000 {
        None
    } else {
        Some(secs)
    }
}

fn ensure_wall_clock() {
    static INSTALLED: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);
    if !INSTALLED.swap(true, core::sync::atomic::Ordering::AcqRel) {
        soso_http::set_wall_clock(guest_wall_clock);
    }
}

impl TcpTransport for Net {
    fn dns_resolve(&self, host: &str, out: &mut [u8; 4]) -> Result<(), i64> {
        sys::dns_resolve(host, out)
    }

    fn tcp_connect(&self, addr: SockAddr, timeout_ms: u64) -> Result<u64, i64> {
        let fd = sys::tcp_connect(&addr, timeout_ms);
        if fd < 0 {
            Err(fd)
        } else {
            Ok(fd as u64)
        }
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

fn map_http_err(e: soso_http::HttpError) -> &'static str {
    match e {
        soso_http::HttpError::Interrupted => "interrumpido",
        soso_http::HttpError::Clock => "reloj",
        soso_http::HttpError::Dns => "DNS",
        soso_http::HttpError::Tls(motivo) => {
            logln!("  red: TLS — {motivo}");
            "TLS"
        }
        soso_http::HttpError::Parse => "HTTP",
        soso_http::HttpError::ParseDetail(d) => {
            logln!("  red: HTTP — {d}");
            "HTTP"
        }
        soso_http::HttpError::Io(donde) => {
            logln!("  red: E/S — {donde}");
            "red"
        }
    }
}

pub fn https_get(url: &str) -> Result<Vec<u8>, &'static str> {
    ensure_wall_clock();
    let resp = soso_http::https_get(&Net, url, None).map_err(map_http_err)?;
    if resp.status != 200 {
        return Err("HTTP != 200");
    }
    Ok(resp.body)
}

/// Va guardando el cuerpo y pintando cuánto lleva.
struct Progreso<'a> {
    buf: Vec<u8>,
    linea: &'a mut Linea,
    etiqueta: &'a str,
    esperado: u64,
    t0: i64,
}

impl soso_http::BodySink for Progreso<'_> {
    fn write_body(&mut self, chunk: &[u8]) -> Result<(), soso_http::HttpError> {
        self.buf.extend_from_slice(chunk);
        let n = self.buf.len() as u64;
        let ms = sys::uptime_ms() - self.t0;
        let texto = if self.esperado > 0 {
            format!(
                "  {}: {} de {} ({} %) {}",
                self.etiqueta,
                progreso::tam(n),
                progreso::tam(self.esperado),
                n * 100 / self.esperado,
                progreso::velocidad(n, ms)
            )
        } else {
            format!("  {}: {} {}", self.etiqueta, progreso::tam(n), progreso::velocidad(n, ms))
        };
        self.linea.poner(&texto);
        Ok(())
    }
}

/// Como [`https_get`], pero enseñando en `linea` lo que lleva bajado de
/// `esperado` bytes (0 = desconocido). Reserva la memoria de una vez: un
/// paquete de 40 MB crecía a base de copias.
pub fn https_get_progreso(
    url: &str,
    etiqueta: &str,
    esperado: u64,
    linea: &mut Linea,
) -> Result<Vec<u8>, &'static str> {
    ensure_wall_clock();
    let mut sink = Progreso {
        buf: Vec::with_capacity(esperado as usize),
        linea,
        etiqueta,
        esperado,
        t0: sys::uptime_ms(),
    };
    sink.linea.poner(&format!("  {etiqueta}: conectando…"));
    let r = soso_http::https_download(&Net, url, None, &mut sink);
    let (status, _) = match r {
        Ok(x) => x,
        Err(e) => {
            sink.linea.quitar();
            return Err(map_http_err(e));
        }
    };
    if status != 200 {
        sink.linea.quitar();
        return Err("HTTP != 200");
    }
    Ok(sink.buf)
}
