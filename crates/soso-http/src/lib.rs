//! Cliente HTTP/1.1 + TLS mínimo para userspace soso (HTTPS GET y POST).

#![no_std]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use rustls::client::UnbufferedClientConnection;
use rustls::pki_types::ServerName;
use rustls::time_provider::TimeProvider;
use rustls::unbuffered::ConnectionState;
use rustls::{ClientConfig, RootCertStore};
use rustls::pki_types::UnixTime;
use soso_abi::SockAddr;

#[cfg(feature = "pq")]
mod pq;
pub mod tunel;

/// Respuesta HTTP simplificada.
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Respuesta con cabeceras (p. ej. `Content-Encoding` para gzip).
pub struct FullResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Transporte TCP (DNS + connect + read/write).
pub trait TcpTransport {
    fn dns_resolve(&self, host: &str, out: &mut [u8; 4]) -> Result<(), i64>;
    fn tcp_connect(&self, addr: SockAddr, timeout_ms: u64) -> Result<u64, i64>;
    fn read_timeout(&self, fd: u64, buf: &mut [u8], timeout_ms: u64) -> i64;
    fn write_all(&self, fd: u64, data: &[u8]) -> Result<(), i64>;
    fn close(&self, fd: u64);
    /// Traza de red opcional (userspace la manda al canal de log, no a la consola).
    fn log_red(&self, _msg: &str) {}
}

type WallClockFn = fn() -> Option<u64>;

static WALL_CLOCK: AtomicU64 = AtomicU64::new(0);

/// Instala una fuente de epoch UTC (segundos). `f` debe devolver `None` si el
/// reloj del guest no es utilizable.
pub fn set_wall_clock(f: WallClockFn) {
    WALL_CLOCK.store(f as usize as u64, Ordering::Release);
}

fn map_transport_err(e: i64, other: HttpError) -> HttpError {
    if e == -(soso_abi::EINTR as i64) {
        HttpError::Interrupted
    } else {
        other
    }
}

fn wall_clock_secs() -> Option<u64> {
    let ptr = WALL_CLOCK.load(Ordering::Acquire);
    if ptr == 0 {
        return None;
    }
    let f: WallClockFn = unsafe { core::mem::transmute(ptr as usize) };
    f()
}

#[derive(Debug, Clone, Copy)]
struct GuestTimeProvider;

impl TimeProvider for GuestTimeProvider {
    fn current_time(&self) -> Option<UnixTime> {
        wall_clock_secs().map(|s| UnixTime::since_unix_epoch(Duration::from_secs(s)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    /// Syscall interrumpida (Ctrl-C / SIGINT en el grupo en primer plano).
    Interrupted,
    Parse,
    /// Cabecera HTTP incompleta o ilegible (detalle para traza en consola).
    ParseDetail(alloc::string::String),
    /// Fallo de TLS **con el motivo que dio rustls**. Sin él, «TLS» a secas no
    /// distingue un certificado rechazado de una alerta del servidor o de un
    /// reloj mal puesto, y desde el guest no hay forma de averiguarlo.
    Tls(alloc::string::String),
    /// Fallo de E/S **con el punto donde ocurrió**. «descarga HTTP» a secas no
    /// distingue un `write` cortado de un servidor que deja de mandar bytes a
    /// mitad del handshake, y son averías distintas. Es `&'static str`: no
    /// reserva, así que vale en cualquier camino de error.
    Io(&'static str),
    Dns,
    /// Reloj del guest ausente o fuera de rango para validar certificados.
    Clock,
}

fn client_config() -> Result<Arc<ClientConfig>, HttpError> {
    client_config_con(false, &[])
}

/// Configuración del cliente TLS: el proveedor de siempre (con el grupo
/// híbrido post-cuántico delante si está `pq`), las raíces de webpki y, además,
/// las de `raices_extra` (certificados DER). Con `solo_pq` sólo se ofrece
/// `X25519MLKEM768`: un servidor que no lo hable no completa el handshake.
fn client_config_con(solo_pq: bool, raices_extra: &[Vec<u8>]) -> Result<Arc<ClientConfig>, HttpError> {
    let secs = wall_clock_secs().ok_or(HttpError::Clock)?;
    // Rechazar epoch claramente inválida (RTC sin inicializar o fija antigua).
    if secs < 1_000_000_000 {
        return Err(HttpError::Clock);
    }
    #[cfg(feature = "crypto-ring")]
    let base = rustls::crypto::ring::default_provider();
    #[cfg(all(feature = "crypto-rust", not(feature = "crypto-ring")))]
    let base = rustls_rustcrypto::provider();
    #[cfg(feature = "pq")]
    #[allow(unused_mut)]
    let mut provider = pq::enhanced_provider(base);
    #[cfg(not(feature = "pq"))]
    #[allow(unused_mut)]
    let mut provider = base;
    #[cfg(not(any(feature = "crypto-ring", feature = "crypto-rust")))]
    compile_error!("soso-http: activa `crypto-ring` o `crypto-rust`");
    if solo_pq {
        #[cfg(feature = "pq")]
        {
            provider.kx_groups = alloc::vec![pq::X25519MLKEM768];
        }
        #[cfg(not(feature = "pq"))]
        return Err(HttpError::Tls("compilado sin `pq`: no hay grupo post-cuántico".to_string()));
    }
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for der in raices_extra {
        roots
            .add(rustls::pki_types::CertificateDer::from(der.clone()))
            .map_err(|e| HttpError::Tls(alloc::format!("raíz extra rechazada: {e}")))?;
    }
    Ok(Arc::new(
        ClientConfig::builder_with_details(Arc::new(provider), Arc::new(GuestTimeProvider))
            .with_safe_default_protocol_versions()
            .map_err(|e| HttpError::Tls(alloc::format!("{e}")))?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

struct FdGuard<'a, T: TcpTransport> {
    transport: &'a T,
    fd: u64,
    closed: bool,
}

impl<'a, T: TcpTransport> FdGuard<'a, T> {
    fn new(transport: &'a T, fd: u64) -> Self {
        Self {
            transport,
            fd,
            closed: false,
        }
    }

    fn disarm(&mut self) {
        self.closed = true;
    }
}

impl<'a, T: TcpTransport> Drop for FdGuard<'a, T> {
    fn drop(&mut self) {
        if !self.closed {
            self.transport.close(self.fd);
        }
    }
}

struct TlsSession<'a, T: TcpTransport> {
    conn: UnbufferedClientConnection,
    fd: u64,
    transport: &'a T,
    incoming: Vec<u8>,
    outgoing_pending: Vec<u8>,
}

impl<'a, T: TcpTransport> TlsSession<'a, T> {
    fn new(transport: &'a T, fd: u64, host: &str, config: Arc<ClientConfig>) -> Result<Self, HttpError> {
        let name = ServerName::try_from(host.to_string()).map_err(|e| HttpError::Tls(alloc::format!("{e}")))?;
        let conn = UnbufferedClientConnection::new(config, name).map_err(|e| HttpError::Tls(alloc::format!("{e}")))?;
        Ok(Self {
            conn,
            fd,
            transport,
            incoming: Vec::new(),
            outgoing_pending: Vec::new(),
        })
    }

    fn flush_pending(&mut self) -> Result<(), HttpError> {
        if !self.outgoing_pending.is_empty() {
            self.transport
                .write_all(self.fd, &self.outgoing_pending)
                .map_err(map_tls_write_err)?;
            self.outgoing_pending.clear();
        }
        Ok(())
    }

    fn read_more(&mut self, timeout_ms: u64) -> Result<(), HttpError> {
        // Un registro TLS entero (16 KiB) por lectura, no 4 KiB.
        let mut buf = [0u8; 16 * 1024];
        let n = self.transport.read_timeout(self.fd, &mut buf, timeout_ms);
        if n == -(soso_abi::EINTR as i64) {
            return Err(HttpError::Interrupted);
        }
        if n > 0 {
            self.incoming.extend_from_slice(&buf[..n as usize]);
            return Ok(());
        }
        if n == 0 {
            return Err(HttpError::Io(
                "el par cerró TCP antes de completar el handshake TLS",
            ));
        }
        if n == -(soso_abi::EAGAIN as i64) {
            return Err(HttpError::Io(
                "plazo agotado esperando bytes del handshake TLS",
            ));
        }
        Err(HttpError::Io("lectura TLS falló durante el handshake"))
    }

    /// Tras el handshake: más bytes del cuerpo. `Ok(true)` = llegaron datos;
    /// `Ok(false)` = cierre TCP (fin de respuesta con `Connection: close`).
    /// Un plazo (`EAGAIN`) es error: no confundirlo con EOF.
    fn read_more_body(&mut self, timeout_ms: u64) -> Result<bool, HttpError> {
        // Un registro TLS entero (16 KiB) por lectura, no 4 KiB.
        let mut buf = [0u8; 16 * 1024];
        let n = self.transport.read_timeout(self.fd, &mut buf, timeout_ms);
        match classify_body_transport_read(n)? {
            Some(()) => {
                self.incoming.extend_from_slice(&buf[..n as usize]);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn handshake(&mut self) -> Result<(), HttpError> {
        let mut out_buf = [0u8; 8192];
        loop {
            let discard = {
                let mut scratch = self.incoming.as_mut_slice();
                let status = self.conn.process_tls_records(&mut scratch);
                let discard = status.discard;
                match status.state {
                    // Un error aquí **es** un error de TLS (certificado,
                    // versión, alerta), no «faltan bytes»: tratarlo como lo
                    // segundo lo convertía en un `Io` mudo al cerrar el par.
                    Err(e) => return Err(HttpError::Tls(alloc::format!("{e}"))),
                    Ok(state) => match state {
                        ConnectionState::EncodeTlsData(mut enc) => {
                            let n = enc.encode(&mut out_buf).map_err(|e| HttpError::Tls(alloc::format!("{e}")))?;
                            drop(enc);
                            self.outgoing_pending.extend_from_slice(&out_buf[..n]);
                            self.flush_pending()?;
                        }
                        ConnectionState::TransmitTlsData(tx) => {
                            tx.done();
                        }
                        ConnectionState::BlockedHandshake => {
                            self.read_more(30_000)?;
                        }
                        ConnectionState::WriteTraffic(_) => return Ok(()),
                        ConnectionState::ReadTraffic(_)
                        | ConnectionState::PeerClosed
                        | ConnectionState::Closed => return Ok(()),
                        _ => {}
                    },
                }
                discard
            };
            if discard > 0 {
                self.incoming.drain(..discard);
            }
        }
    }

    fn write(&mut self, data: &[u8]) -> Result<(), HttpError> {
        let mut out_buf = [0u8; 8192];
        let mut off = 0;
        while off < data.len() {
            let discard = {
                let mut scratch = self.incoming.as_mut_slice();
                let status = self.conn.process_tls_records(&mut scratch);
                let discard = status.discard;
                match status.state {
                    Err(_) => {
                        let _ = self.read_more(30_000);
                    }
                    Ok(state) => match state {
                        ConnectionState::WriteTraffic(mut wt) => {
                            let n = wt
                                .encrypt(&data[off..], &mut out_buf)
                                .map_err(|e| HttpError::Tls(alloc::format!("{e}")))?;
                            drop(wt);
                            self.outgoing_pending.extend_from_slice(&out_buf[..n]);
                            self.flush_pending()?;
                            off = data.len();
                        }
                        ConnectionState::EncodeTlsData(mut enc) => {
                            let n = enc.encode(&mut out_buf).map_err(|e| HttpError::Tls(alloc::format!("{e}")))?;
                            drop(enc);
                            self.outgoing_pending.extend_from_slice(&out_buf[..n]);
                            self.flush_pending()?;
                        }
                        ConnectionState::TransmitTlsData(tx) => {
                            tx.done();
                        }
                        ConnectionState::BlockedHandshake => {
                            self.read_more(30_000)?;
                        }
                        _ => {}
                    },
                }
                discard
            };
            if discard > 0 {
                self.incoming.drain(..discard);
            }
        }
        Ok(())
    }

    fn read_plain_to<S: BodySink>(
        &mut self,
        stream: &mut HttpStreamState,
        sink: &mut S,
        timeout_ms: u64,
    ) -> Result<(), HttpError> {
        let mut out_buf = [0u8; 8192];
        loop {
            let discard = {
                let mut scratch = self.incoming.as_mut_slice();
                let status = self.conn.process_tls_records(&mut scratch);
                let discard = status.discard;
                match status.state {
                    Err(_) => {
                        if !self.read_more_body(timeout_ms)? {
                            return Ok(());
                        }
                    }
                    Ok(state) => match state {
                        ConnectionState::ReadTraffic(mut rt) => {
                            while let Some(rec) = rt.next_record() {
                                let rec = rec.map_err(|e| HttpError::Tls(alloc::format!("{e}")))?;
                                stream.feed(rec.payload, sink)?;
                            }
                            drop(rt);
                        }
                        ConnectionState::PeerClosed | ConnectionState::Closed => return Ok(()),
                        ConnectionState::EncodeTlsData(mut enc) => {
                            let n = enc.encode(&mut out_buf).map_err(|e| HttpError::Tls(alloc::format!("{e}")))?;
                            drop(enc);
                            self.outgoing_pending.extend_from_slice(&out_buf[..n]);
                            self.flush_pending()?;
                        }
                        ConnectionState::TransmitTlsData(tx) => {
                            tx.done();
                        }
                        ConnectionState::BlockedHandshake => {
                            if !self.read_more_body(timeout_ms)? {
                                return Ok(());
                            }
                        }
                        ConnectionState::WriteTraffic(_) => {
                            // `WriteTraffic` post-handshake significa «no queda
                            // nada por procesar de lo ya recibido», no «no hay
                            // nada que hacer»: hay que pedir más bytes. Dejarlo
                            // en `{}` era un bucle vivo que no leía nunca — el
                            // cliente se quedaba girando justo después de mandar
                            // la petición, sin traza ninguna y sin vencer plazo,
                            // que es lo más parecido a un cuelgue del kernel que
                            // puede hacer un proceso (2026-09-20).
                            if !self.read_more_body(timeout_ms)? {
                                return Ok(());
                            }
                        }
                        _ => {}
                    },
                }
                discard
            };
            if discard > 0 {
                self.incoming.drain(..discard);
            }
        }
    }
}

/// Destino del cuerpo HTTP: en RAM (respuestas pequeñas) o disco (descargas grandes).
pub trait BodySink {
    /// Called once per response, before any body bytes are delivered.
    fn response_head(&mut self, _status: u16, _headers: &[(String, String)]) -> Result<(), HttpError> {
        Ok(())
    }
    fn write_body(&mut self, chunk: &[u8]) -> Result<(), HttpError>;
}

struct VecSink<'a>(&'a mut Vec<u8>);

impl BodySink for VecSink<'_> {
    fn write_body(&mut self, chunk: &[u8]) -> Result<(), HttpError> {
        self.0.extend_from_slice(chunk);
        Ok(())
    }
}

const MAX_HTTP_HEADER: usize = 16 * 1024;

const BODY_READ_TIMEOUT_MSG: &str = "plazo agotado esperando bytes del cuerpo HTTP";
const BODY_INCOMPLETE_MSG: &str = "cuerpo HTTP incompleto (Content-Length)";

/// Interpretación de `read_timeout` mientras se lee el cuerpo HTTP.
/// `Ok(Some)` = llegaron datos; `Ok(None)` = cierre TCP. Un plazo es error.
fn classify_body_transport_read(n: i64) -> Result<Option<()>, HttpError> {
    if n == -(soso_abi::EINTR as i64) {
        return Err(HttpError::Interrupted);
    }
    if n > 0 {
        return Ok(Some(()));
    }
    if n == 0 {
        return Ok(None);
    }
    if n == -(soso_abi::EAGAIN as i64) {
        return Err(HttpError::Io(BODY_READ_TIMEOUT_MSG));
    }
    Err(HttpError::Io("lectura TLS falló esperando el cuerpo HTTP"))
}

/// Acumula cabeceras HTTP y vuelca el cuerpo al sink en cuanto llega.
struct HttpStreamState {
    header_buf: Vec<u8>,
    headers_done: bool,
    discard_body: bool,
    status: Option<u16>,
    headers: Vec<(String, String)>,
    content_length: Option<usize>,
    body_received: usize,
}

impl HttpStreamState {
    fn new() -> Self {
        Self {
            header_buf: Vec::new(),
            headers_done: false,
            discard_body: false,
            status: None,
            headers: Vec::new(),
            content_length: None,
            body_received: 0,
        }
    }

    fn feed<S: BodySink>(&mut self, chunk: &[u8], sink: &mut S) -> Result<(), HttpError> {
        if !self.headers_done {
            self.header_buf.extend_from_slice(chunk);
            let Some(sep) = self
                .header_buf
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
            else {
                if self.header_buf.len() > MAX_HTTP_HEADER {
                    return Err(HttpError::Parse);
                }
                return Ok(());
            };
            if sep > MAX_HTTP_HEADER {
                return Err(HttpError::Parse);
            }
            let (status, headers) = parse_response_head(&self.header_buf[..sep])?;
            sink.response_head(status, &headers)?;
            self.status = Some(status);
            self.headers = headers.clone();
            self.discard_body = (300..400).contains(&status);
            if !self.discard_body {
                if let Some(cl) = header_value(&headers, "content-length") {
                    self.content_length = cl.parse().ok();
                }
            }
            self.headers_done = true;
            let body = self.header_buf[sep + 4..].to_vec();
            self.header_buf.clear();
            if !self.discard_body && !body.is_empty() {
                self.body_received += body.len();
                sink.write_body(&body)?;
            }
            return Ok(());
        }
        if !self.discard_body {
            self.body_received = self.body_received.checked_add(chunk.len()).ok_or(HttpError::Parse)?;
            sink.write_body(chunk)?;
        }
        Ok(())
    }

    fn finish(self) -> Result<(u16, Vec<(String, String)>), HttpError> {
        if let Some(status) = self.status {
            if !self.discard_body {
                if let Some(expected) = self.content_length {
                    if self.body_received != expected {
                        return Err(HttpError::Io(BODY_INCOMPLETE_MSG));
                    }
                }
            }
            return Ok((status, self.headers));
        }
        if !self.header_buf.is_empty() {
            let sep = self
                .header_buf
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or_else(|| {
                    HttpError::ParseDetail(parse_head_diag(self.header_buf.len(), &self.header_buf))
                })?;
            let (status, headers) = parse_response_head(&self.header_buf[..sep])?;
            return Ok((status, headers));
        }
        Err(HttpError::ParseDetail(alloc::string::String::from(
            "vacío (0 bytes de cabecera HTTP en claro)",
        )))
    }
}

fn parse_head_diag(len: usize, buf: &[u8]) -> alloc::string::String {
    let preview_len = buf.len().min(120);
    let preview = core::str::from_utf8(&buf[..preview_len]).unwrap_or("(no UTF-8)");
    alloc::format!("cabecera {len} B sin \\r\\n\\r\\n; inicio: {preview:?}")
}

/// GET HTTPS con redirects (hasta 8). `auth` opcional: token Bearer HF.
pub fn https_get<T: TcpTransport>(
    transport: &T,
    url: &str,
    auth: Option<&str>,
) -> Result<Response, HttpError> {
    let FullResponse { status, headers: _, body } = https_get_full(transport, url, auth)?;
    Ok(Response { status, body })
}

/// POST HTTPS con cuerpo JSON (u otro). **No sigue redirects** — el token no
/// debe reenviarse a otro origen.
pub fn https_post_full<T: TcpTransport>(
    transport: &T,
    url: &str,
    auth: Option<&str>,
    body: &[u8],
) -> Result<FullResponse, HttpError> {
    https_post_full_typed(transport, url, auth, body, "application/json")
}

/// POST HTTPS con `Content-Type` explícito (p. ej. formularios urlencoded).
pub fn https_post_full_typed<T: TcpTransport>(
    transport: &T,
    url: &str,
    auth: Option<&str>,
    body: &[u8],
    content_type: &str,
) -> Result<FullResponse, HttpError> {
    let (scheme, _, _, _) = parse_url(url)?;
    if scheme != "https" {
        return Err(HttpError::Parse);
    }
    https_post_once(transport, url, auth, body, content_type, 120_000)
}

/// POST HTTPS; devuelve sólo estado y cuerpo de respuesta.
pub fn https_post<T: TcpTransport>(
    transport: &T,
    url: &str,
    auth: Option<&str>,
    body: &[u8],
) -> Result<Response, HttpError> {
    let FullResponse { status, headers: _, body } = https_post_full(transport, url, auth, body)?;
    Ok(Response { status, body })
}

/// GET HTTPS con cabeceras de respuesta (redirects incluidos).
pub fn https_get_full<T: TcpTransport>(
    transport: &T,
    url: &str,
    auth: Option<&str>,
) -> Result<FullResponse, HttpError> {
    let mut body = Vec::new();
    let (status, headers) = https_request(
        transport,
        url,
        auth,
        HttpReqKind::Web,
        &mut VecSink(&mut body),
        60_000,
    )?;
    Ok(FullResponse {
        status,
        headers,
        body,
    })
}

/// User-Agent del navegador: con el formato habitual (`Mozilla/5.0 (compatible; …)`)
/// porque hay servidores que responden 403 a una petición sin User-Agent.
pub const WEB_USER_AGENT: &str = "Mozilla/5.0 (compatible; soso-web/0.3; +https://github.com/demonodojo/soso)";

/// GET de página para el navegador: como `build_get` más User-Agent y Accept.
fn build_get_web(host: &str, path: &str, auth: Option<&str>) -> String {
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    let _ = write!(req, "User-Agent: {WEB_USER_AGENT}\r\n");
    req.push_str("Accept: text/html,application/xhtml+xml,text/css,image/png,*/*;q=0.8\r\n");
    req.push_str("Accept-Encoding: identity\r\n");
    if let Some(tok) = auth {
        let _ = write!(req, "Authorization: Bearer {tok}\r\n");
    }
    req.push_str("\r\n");
    req
}

fn build_get(host: &str, path: &str, auth: Option<&str>) -> String {
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    req.push_str("Accept-Encoding: identity\r\n");
    if let Some(tok) = auth {
        let _ = write!(req, "Authorization: Bearer {tok}\r\n");
    }
    req.push_str("\r\n");
    req
}

fn build_post_headers(
    host: &str,
    path: &str,
    auth: Option<&str>,
    content_len: usize,
    content_type: &str,
) -> String {
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Type: {content_type}\r\nContent-Length: {content_len}\r\nAccept-Encoding: identity\r\n"
    );
    if content_type == "application/json" {
        req.push_str("Accept: application/vnd.github+json\r\nUser-Agent: soso-notifybug\r\n");
    } else {
        let _ = write!(req, "User-Agent: {WEB_USER_AGENT}\r\n");
    }
    if let Some(tok) = auth {
        let _ = write!(req, "Authorization: Bearer {tok}\r\n");
    }
    req.push_str("\r\n");
    req
}

fn build_get_range(host: &str, path: &str, auth: Option<&str>, start: u64, end: u64) -> String {
    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nRange: bytes={start}-{end}\r\n"
    );
    req.push_str("Accept-Encoding: identity\r\n");
    if let Some(tok) = auth {
        let _ = write!(req, "Authorization: Bearer {tok}\r\n");
    }
    req.push_str("\r\n");
    req
}

fn build_registry_get(host: &str, path: &str, auth: Option<&str>, accept: &str) -> String {
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nAccept: {accept}\r\nAccept-Encoding: identity\r\nUser-Agent: socker\r\n");
    if let Some(token) = auth {
        let _ = write!(req, "Authorization: Bearer {token}\r\n");
    }
    req.push_str("\r\n");
    req
}

fn valid_registry_request(url: &str, auth: Option<&str>, accept: &str) -> Result<(), HttpError> {
    let (_, host, port, path) = parse_url(url)?;
    if host.is_empty() || port == 0 || !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        || path.bytes().any(|b| b <= 32 || b >= 127 || b == b'#')
        || accept.is_empty() || accept.len() > 1024
        || !accept.bytes().all(|b| (32..127).contains(&b))
        || auth.is_some_and(|s| s.is_empty() || s.len() > 16384
            || !s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'+' | b'/' | b'='))) {
        return Err(HttpError::Parse);
    }
    Ok(())
}

struct BoundedSink {
    body: Vec<u8>,
    max: usize,
}

impl BodySink for BoundedSink {
    fn write_body(&mut self, data: &[u8]) -> Result<(), HttpError> {
        if data.len() > self.max.saturating_sub(self.body.len()) {
            return Err(HttpError::Io("registry response exceeds limit"));
        }
        self.body.extend_from_slice(data);
        Ok(())
    }
}

/// Registry metadata GET: caller supplies Accept and explicitly handles
/// redirects. A bounded body prevents unbounded allocation from peers.
pub fn https_registry_get<T: TcpTransport>(
    transport: &T, url: &str, auth: Option<&str>, accept: &str, max_body: usize,
) -> Result<FullResponse, HttpError> {
    valid_registry_request(url, auth, accept)?;
    let mut sink = BoundedSink { body: Vec::new(), max: max_body };
    let (status, headers) = https_request(transport, url, auth,
        HttpReqKind::Registry { accept: accept.to_string() }, &mut sink, 60_000)?;
    Ok(FullResponse { status, headers, body: sink.body })
}

/// Stream a registry blob without buffering its contents. Only successful
/// identity responses with an exact Content-Length are delivered to the sink.
/// Redirects and authentication failures return headers, never body bytes.
/// Chunked blobs are intentionally rejected until streaming dechunking exists.
pub fn https_registry_blob<T: TcpTransport, S: BodySink>(
    transport: &T, url: &str, auth: Option<&str>, expected: u64, sink: &mut S,
) -> Result<(u16, Vec<(String, String)>), HttpError> {
    let accept = "application/octet-stream";
    valid_registry_request(url, auth, accept)?;
    let mut stream = RegistryBlobSink { inner: sink, expected, received: 0, success: false, discarded: 0 };
    let (status, headers) = https_request(transport, url, auth,
        HttpReqKind::Registry { accept: accept.to_string() }, &mut stream, 60_000)?;
    if status == 200 && (!stream.success || stream.received != expected) {
        return Err(HttpError::Io(BODY_INCOMPLETE_MSG));
    }
    Ok((status, headers))
}

struct RegistryBlobSink<'a, S: BodySink> {
    inner: &'a mut S,
    expected: u64,
    received: u64,
    success: bool,
    discarded: usize,
}

impl<S: BodySink> BodySink for RegistryBlobSink<'_, S> {
    fn response_head(&mut self, status: u16, headers: &[(String, String)]) -> Result<(), HttpError> {
        self.success = status == 200;
        if !self.success {
            return Ok(());
        }
        let mut length = None;
        let mut encoding = false;
        for (k, v) in headers {
            match k.as_str() {
                "content-length" => {
                    if length.is_some() || v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(HttpError::Parse);
                    }
                    length = Some(v.parse::<u64>().map_err(|_| HttpError::Parse)?);
                }
                "transfer-encoding" => return Err(HttpError::Parse),
                "content-encoding" => {
                    if encoding || !v.eq_ignore_ascii_case("identity") {
                        return Err(HttpError::Parse);
                    }
                    encoding = true;
                }
                _ => {}
            }
        }
        if length != Some(self.expected) {
            return Err(HttpError::Io("registry blob content length mismatch"));
        }
        self.inner.response_head(status, headers)
    }
    fn write_body(&mut self, chunk: &[u8]) -> Result<(), HttpError> {
        if !self.success {
            self.discarded = self.discarded.checked_add(chunk.len()).ok_or(HttpError::Parse)?;
            if self.discarded > 64 * 1024 {
                return Err(HttpError::Io("registry error body exceeds limit"));
            }
            return Ok(());
        }
        let next = self.received.checked_add(chunk.len() as u64).ok_or(HttpError::Parse)?;
        if next > self.expected {
            return Err(HttpError::Io("registry blob exceeds expected size"));
        }
        self.inner.write_body(chunk)?;
        self.received = next;
        Ok(())
    }
}

/// Decode bounded registry metadata with strict HTTP framing. No content
/// compression is accepted: the request explicitly asks for identity.
pub fn registry_body(response: FullResponse, max: usize) -> Result<Vec<u8>, HttpError> {
    let unique = |key: &str| -> Result<Option<&str>, HttpError> {
        let mut values = response.headers.iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str());
        let first = values.next();
        if values.next().is_some() { return Err(HttpError::Parse); }
        Ok(first)
    };
    if unique("content-encoding")?.is_some_and(|v| !v.eq_ignore_ascii_case("identity")) {
        return Err(HttpError::Parse);
    }
    let transfer = unique("transfer-encoding")?;
    let length = unique("content-length")?;
    if let Some(transfer) = transfer {
        if length.is_some() || !transfer.eq_ignore_ascii_case("chunked") {
            return Err(HttpError::Parse);
        }
        return registry_dechunk(&response.body, max);
    }
    if let Some(n) = length {
        if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit())
            || n.parse::<usize>().ok() != Some(response.body.len()) {
            return Err(HttpError::Parse);
        }
    }
    if response.body.len() > max {
        return Err(HttpError::Io("registry response exceeds limit"));
    }
    Ok(response.body)
}

fn registry_dechunk(mut body: &[u8], max: usize) -> Result<Vec<u8>, HttpError> {
    let mut out = Vec::new();
    let mut count = 0usize;
    loop {
        count += 1;
        if count > 65_536 { return Err(HttpError::Parse); }
        let end = body.windows(2).position(|w| w == b"\r\n").ok_or(HttpError::Parse)?;
        if end > 1024 { return Err(HttpError::Parse); }
        let size = core::str::from_utf8(&body[..end]).map_err(|_| HttpError::Parse)?;
        // Extensions and trailers are intentionally unsupported here.
        if size.is_empty() || !size.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(HttpError::Parse);
        }
        let size = usize::from_str_radix(size, 16).map_err(|_| HttpError::Parse)?;
        body = &body[end + 2..];
        if size == 0 {
            if body != b"\r\n" { return Err(HttpError::Parse); }
            return Ok(out);
        }
        if size > max.saturating_sub(out.len()) {
            return Err(HttpError::Io("registry response exceeds limit"));
        }
        let bytes = body.get(..size).ok_or(HttpError::Parse)?;
        let tail = body.get(size..).ok_or(HttpError::Parse)?;
        body = tail.strip_prefix(b"\r\n").ok_or(HttpError::Parse)?;
        out.extend_from_slice(bytes);
    }
}

enum HttpReqKind {
    Full,
    /// Como `Full`, con las cabeceras de un navegador (`https_get_full`).
    Web,
    Range { start: u64, end: u64 },
    Registry { accept: String },
}

impl HttpReqKind {
    fn build(&self, host: &str, path: &str, auth: Option<&str>) -> String {
        match self {
            Self::Full => build_get(host, path, auth),
            Self::Web => build_get_web(host, path, auth),
            Self::Range { start, end } => build_get_range(host, path, auth, *start, *end),
            Self::Registry { accept } => build_registry_get(host, path, auth, accept),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AuthOrigin {
    host: String,
    port: u16,
}

/// El `write` TCP del ClientHello vence igual que la lectura del handshake.
/// Sin esto, `EAGAIN` se veía como un fallo de transporte genérico y no se
/// reintentaba la conexión.
fn map_tls_write_err(e: i64) -> HttpError {
    if e == -(soso_abi::EAGAIN as i64) {
        HttpError::Io("plazo agotado escribiendo el handshake TLS")
    } else {
        map_transport_err(e, HttpError::Io("write_all del transporte"))
    }
}

fn tls_handshake_io_retryable(err: &HttpError) -> bool {
    matches!(
        err,
        HttpError::Io(
            "plazo agotado esperando bytes del handshake TLS"
                | "plazo agotado escribiendo el handshake TLS"
                | "el par cerró TCP antes de completar el handshake TLS"
                | "lectura TLS falló durante el handshake"
        )
    )
}

fn auth_for_origin<'a>(
    auth: Option<&'a str>,
    host: &str,
    port: u16,
    origin: Option<&AuthOrigin>,
) -> Option<&'a str> {
    let Some(tok) = auth else {
        return None;
    };
    let Some(orig) = origin else {
        return Some(tok);
    };
    if orig.host == host && orig.port == port {
        Some(tok)
    } else {
        None
    }
}

fn https_post_once<T: TcpTransport>(
    transport: &T,
    url: &str,
    auth: Option<&str>,
    body: &[u8],
    content_type: &str,
    read_timeout_ms: u64,
) -> Result<FullResponse, HttpError> {
    let config = client_config()?;
    let (scheme, host, port, path) = parse_url(url)?;
    if scheme != "https" {
        return Err(HttpError::Parse);
    }
    let mut ip = [0u8; 4];
    transport
        .dns_resolve(host, &mut ip)
        .map_err(|e| map_transport_err(e, HttpError::Dns))?;
    let mut session_fd = transport
        .tcp_connect(
            SockAddr {
                addr: ip,
                port,
                _pad: 0,
            },
            30_000,
        )
        .map_err(|e| map_transport_err(e, HttpError::Io("tcp_connect")))?;
    let mut guard = FdGuard::new(transport, session_fd);
    let mut tls = TlsSession::new(transport, session_fd, host, config.clone())?;
    if let Err(e) = tls.handshake() {
        if tls_handshake_io_retryable(&e) {
            if let HttpError::Io(msg) = &e {
                transport.log_red(msg);
            }
            drop(tls);
            transport.close(session_fd);
            session_fd = transport
                .tcp_connect(
                    SockAddr {
                        addr: ip,
                        port,
                        _pad: 0,
                    },
                    30_000,
                )
                .map_err(|e| map_transport_err(e, HttpError::Io("tcp_connect (reintento TLS)")))?;
            guard = FdGuard::new(transport, session_fd);
            tls = TlsSession::new(transport, session_fd, host, config)?;
            tls.handshake()?;
        } else {
            return Err(e);
        }
    }
    let head = build_post_headers(host, &path, auth, body.len(), content_type);
    tls.write(head.as_bytes())?;
    if !body.is_empty() {
        tls.write(body)?;
    }
    let mut resp_body = Vec::new();
    let mut stream = HttpStreamState::new();
    tls.read_plain_to(&mut stream, &mut VecSink(&mut resp_body), read_timeout_ms)?;
    guard.disarm();
    drop(guard);
    transport.close(session_fd);
    let (status, headers) = stream.finish()?;
    if (300..400).contains(&status) {
        return Err(HttpError::Parse);
    }
    Ok(FullResponse {
        status,
        headers,
        body: resp_body,
    })
}

fn https_request<T: TcpTransport, S: BodySink>(
    transport: &T,
    url: &str,
    auth: Option<&str>,
    kind: HttpReqKind,
    sink: &mut S,
    read_timeout_ms: u64,
) -> Result<(u16, Vec<(String, String)>), HttpError> {
    let config = client_config()?;
    let mut current = url.to_string();
    let mut auth_origin: Option<AuthOrigin> = None;
    if auth.is_some() {
        let (_, host, port, _) = parse_url(&current)?;
        auth_origin = Some(AuthOrigin {
            host: host.to_string(),
            port,
        });
    }
    for _ in 0..8 {
        let (scheme, host, port, path) = parse_url(&current)?;
        if scheme != "https" {
            return Err(HttpError::Parse);
        }
        let redirect_auth = auth_for_origin(auth, host, port, auth_origin.as_ref());
        let mut ip = [0u8; 4];
        transport
            .dns_resolve(host, &mut ip)
            .map_err(|e| map_transport_err(e, HttpError::Dns))?;
        let mut session_fd = transport
            .tcp_connect(
                SockAddr {
                    addr: ip,
                    port,
                    _pad: 0,
                },
                30_000,
            )
            .map_err(|e| map_transport_err(e, HttpError::Io("tcp_connect")))?;
        let mut guard = FdGuard::new(transport, session_fd);
        let mut tls = TlsSession::new(transport, session_fd, host, config.clone())?;
        if let Err(e) = tls.handshake() {
            if tls_handshake_io_retryable(&e) {
                if let HttpError::Io(msg) = &e {
                    transport.log_red(msg);
                }
                drop(tls);
                transport.close(session_fd);
                session_fd = transport
                    .tcp_connect(
                        SockAddr {
                            addr: ip,
                            port,
                            _pad: 0,
                        },
                        30_000,
                    )
                    .map_err(|e| map_transport_err(e, HttpError::Io("tcp_connect (reintento TLS)")))?;
                guard.disarm();
                guard = FdGuard::new(transport, session_fd);
                tls = TlsSession::new(transport, session_fd, host, config.clone())?;
                tls.handshake()?;
            } else {
                return Err(e);
            }
        }
        let authority = if port == 443 { host.to_string() } else { format!("{host}:{port}") };
        let req = kind.build(&authority, &path, redirect_auth);
        tls.write(req.as_bytes())?;
        let mut stream = HttpStreamState::new();
        tls.read_plain_to(&mut stream, sink, read_timeout_ms)?;
        guard.disarm();
        drop(guard);
        transport.close(session_fd);
        let (status, headers) = stream.finish()?;
        if (300..400).contains(&status) && !matches!(&kind, HttpReqKind::Registry { .. }) {
            if let Some(loc) = header_value(&headers, "location") {
                current = resolve_redirect(&current, loc);
                // The original credential scope never changes on redirect.
                // A registry may redirect blob requests to a different CDN.
                continue;
            }
        }
        return Ok((status, headers));
    }
    Err(HttpError::Parse)
}

/// GET HTTPS volcando el cuerpo a `sink` (p. ej. fichero). Sigue redirects (hasta 8).
pub fn https_download<T: TcpTransport, S: BodySink>(
    transport: &T,
    url: &str,
    auth: Option<&str>,
    sink: &mut S,
) -> Result<(u16, Vec<(String, String)>), HttpError> {
    let (scheme, _, _, _) = parse_url(url)?;
    if scheme != "https" {
        return Err(HttpError::Parse);
    }
    https_request(
        transport,
        url,
        auth,
        HttpReqKind::Full,
        sink,
        60_000,
    )
}

/// GET HTTPS con cabecera `Range: bytes=start-end` (respuesta en RAM).
/// Como `https_get_range`, pero devolviendo también las cabeceras: quien pide
/// un tramo necesita `Content-Range` para saber si le han dado **ese** tramo.
pub fn https_get_range_full<T: TcpTransport>(
    transport: &T,
    url: &str,
    auth: Option<&str>,
    start: u64,
    end: u64,
) -> Result<FullResponse, HttpError> {
    let (scheme, _, _, _) = parse_url(url)?;
    if scheme != "https" {
        return Err(HttpError::Parse);
    }
    let mut body = Vec::new();
    let (status, headers) = https_request(
        transport,
        url,
        auth,
        HttpReqKind::Range { start, end },
        &mut VecSink(&mut body),
        120_000,
    )?;
    Ok(FullResponse {
        status,
        headers,
        body,
    })
}

pub fn https_get_range<T: TcpTransport>(
    transport: &T,
    url: &str,
    auth: Option<&str>,
    start: u64,
    end: u64,
) -> Result<(u16, Vec<u8>), HttpError> {
    let (scheme, _, _, _) = parse_url(url)?;
    if scheme != "https" {
        return Err(HttpError::Parse);
    }
    let mut body = Vec::new();
    let (status, _) = https_request(
        transport,
        url,
        auth,
        HttpReqKind::Range { start, end },
        &mut VecSink(&mut body),
        120_000,
    )?;
    Ok((status, body))
}

fn parse_url(url: &str) -> Result<(&str, &str, u16, String), HttpError> {
    let rest = url.strip_prefix("https://").ok_or(HttpError::Parse)?;
    let (host_port, path) = match rest.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (rest, String::from("/")),
    };
    if let Some((host, port)) = host_port.rsplit_once(':') {
        let port: u16 = port.parse().map_err(|_| HttpError::Parse)?;
        Ok(("https", host, port, path))
    } else {
        Ok(("https", host_port, 443, path))
    }
}

fn parse_response_head(head: &[u8]) -> Result<(u16, Vec<(String, String)>), HttpError> {
    let head = core::str::from_utf8(head).map_err(|_| HttpError::Parse)?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or(HttpError::Parse)?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or(HttpError::Parse)?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    Ok((status, headers))
}

#[cfg(test)]
fn parse_response(raw: &[u8]) -> Result<(u16, Vec<(String, String)>, Vec<u8>), HttpError> {
    let sep = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or(HttpError::Parse)?;
    let (status, headers) = parse_response_head(&raw[..sep])?;
    let body = raw[sep + 4..].to_vec();
    Ok((status, headers, body))
}

pub fn header_value<'a>(headers: &'a [(String, String)], key: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn resolve_redirect(base: &str, loc: &str) -> String {
    if loc.starts_with("https://") {
        loc.to_string()
    } else if loc.starts_with('/') {
        let host = base
            .strip_prefix("https://")
            .and_then(|r| r.split('/').next())
            .unwrap_or("huggingface.co");
        format!("https://{host}{loc}")
    } else {
        loc.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

    struct MockTransport {
        closes: AtomicU32,
    }

    impl MockTransport {
        fn new() -> Self {
            Self {
                closes: AtomicU32::new(0),
            }
        }
    }

    impl TcpTransport for MockTransport {
        fn dns_resolve(&self, _host: &str, out: &mut [u8; 4]) -> Result<(), i64> {
            out.copy_from_slice(&[127, 0, 0, 1]);
            Ok(())
        }

        fn tcp_connect(&self, _addr: SockAddr, _timeout_ms: u64) -> Result<u64, i64> {
            Ok(1)
        }

        fn read_timeout(&self, _fd: u64, _buf: &mut [u8], _timeout_ms: u64) -> i64 {
            0
        }

        fn write_all(&self, _fd: u64, _data: &[u8]) -> Result<(), i64> {
            Ok(())
        }

        fn close(&self, _fd: u64) {
            self.closes.fetch_add(1, AtomicOrdering::SeqCst);
        }
    }

    fn test_wall_clock() -> Option<u64> {
        Some(1_735_689_600)
    }

    /// `WALL_CLOCK` es global: los tests que lo cambian no pueden correr en
    /// paralelo entre sí (fallaba ~1/6 en `cargo xtask check`). Crate no_std:
    /// candado de giro sobre un atómico.
    static CLOCK_LOCK: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

    struct ClockGuard;

    impl ClockGuard {
        fn lock() -> Self {
            while CLOCK_LOCK
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                core::hint::spin_loop();
            }
            ClockGuard
        }
    }

    impl Drop for ClockGuard {
        fn drop(&mut self) {
            CLOCK_LOCK.store(false, Ordering::Release);
        }
    }

    #[test]
    fn parse_url_simple() {
        let (_, host, port, path) = parse_url("https://huggingface.co/api/models/x/tree/main").unwrap();
        assert_eq!(host, "huggingface.co");
        assert_eq!(port, 443);
        assert!(path.starts_with("/api/"));
    }

    #[test]
    fn parse_response_ok() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        let (st, _, body) = parse_response(raw).unwrap();
        assert_eq!(st, 200);
        assert_eq!(body, b"hello");
    }

    #[test]
    fn http_stream_state_chunks() {
        let mut stream = HttpStreamState::new();
        let mut out = Vec::new();
        stream.feed(b"HTTP/1.1 200 OK\r\n", &mut VecSink(&mut out)).unwrap();
        assert!(out.is_empty());
        stream
            .feed(b"Content-Length: 5\r\n\r\nhel", &mut VecSink(&mut out))
            .unwrap();
        assert_eq!(out, b"hel");
        stream.feed(b"lo", &mut VecSink(&mut out)).unwrap();
        assert_eq!(out, b"hello");
        let (st, _) = stream.finish().unwrap();
        assert_eq!(st, 200);
    }

    #[test]
    fn http_stream_discards_redirect_body() {
        let mut stream = HttpStreamState::new();
        let mut out = Vec::new();
        stream
            .feed(
                b"HTTP/1.1 302 Found\r\nLocation: https://x/y\r\n\r\nignored",
                &mut VecSink(&mut out),
            )
            .unwrap();
        stream.feed(b"more", &mut VecSink(&mut out)).unwrap();
        assert!(out.is_empty());
        let (st, headers) = stream.finish().unwrap();
        assert_eq!(st, 302);
        assert_eq!(header_value(&headers, "location"), Some("https://x/y"));
    }

    #[test]
    fn registry_blob_stream_checks_head_before_writing() {
        let mut out = Vec::new();
        let mut inner = VecSink(&mut out);
        let mut sink = RegistryBlobSink { inner: &mut inner, expected: 5, received: 0,
            success: false, discarded: 0 };
        let mut stream = HttpStreamState::new();
        stream.feed(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhe", &mut sink).unwrap();
        stream.feed(b"llo", &mut sink).unwrap();
        assert_eq!(stream.finish().unwrap().0, 200);
        assert_eq!(sink.received, 5);
        assert!(sink.write_body(b"x").is_err());
        assert_eq!(out, b"hello");
        for header in ["Content-Length: 6", "Content-Length: 5\r\nContent-Length: 5",
                       "Transfer-Encoding: chunked", "Content-Length: 5\r\nContent-Encoding: gzip"] {
            let mut out = Vec::new();
            let mut inner = VecSink(&mut out);
            let mut sink = RegistryBlobSink { inner: &mut inner, expected: 5, received: 0,
                success: false, discarded: 0 };
            let mut stream = HttpStreamState::new();
            let resp = format!("HTTP/1.1 200 OK\r\n{header}\r\n\r\nhello");
            assert!(stream.feed(resp.as_bytes(), &mut sink).is_err());
            assert!(out.is_empty());
        }
    }

    #[test]
    fn registry_blob_does_not_stream_error_or_redirect_bodies() {
        for status in [401, 403, 307] {
            let mut out = Vec::new();
            let mut inner = VecSink(&mut out);
            let mut sink = RegistryBlobSink { inner: &mut inner, expected: 5, received: 0,
                success: false, discarded: 0 };
            let mut stream = HttpStreamState::new();
            let resp = format!("HTTP/1.1 {status} Error\r\nContent-Length: 5\r\n\r\nerror");
            stream.feed(resp.as_bytes(), &mut sink).unwrap();
            assert_eq!(stream.finish().unwrap().0, status);
            assert_eq!(sink.received, 0);
            assert!(out.is_empty());
        }
    }

    #[test]
    fn registry_body_rejects_ambiguous_or_incomplete_framing() {
        let response = |headers: &[(&str, &str)], body: &[u8]| FullResponse {
            status: 200,
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: body.to_vec(),
        };
        let chunked = [("transfer-encoding", "chunked")];
        assert_eq!(registry_body(response(&chunked, b"2\r\nab\r\n1\r\nc\r\n0\r\n\r\n"), 3).unwrap(), b"abc");
        for bad in [b"3\r\nab".as_slice(), b"2\r\nab\r\n", b"2\nab\n0\n\n",
                    b"0\r\n\r\nextra", b"2;x=y\r\nab\r\n0\r\n\r\n",
                    b"0\r\nx: y\r\n\r\n"] {
            assert!(registry_body(response(&chunked, bad), 32).is_err());
        }
        assert!(registry_body(response(&chunked, b"4\r\nabcd\r\n0\r\n\r\n"), 3).is_err());
        for headers in [
            alloc::vec![("transfer-encoding", "chunked"), ("content-length", "0")],
            alloc::vec![("content-length", "3"), ("content-length", "3")],
            alloc::vec![("content-length", "5")],
            alloc::vec![("content-encoding", "gzip")],
            alloc::vec![("transfer-encoding", "gzip, chunked")],
        ] {
            assert!(registry_body(response(&headers, b"abc"), 32).is_err());
        }
        assert_eq!(registry_body(response(&[("content-length", "3")], b"abc"), 3).unwrap(), b"abc");
    }

    #[test]
    fn registry_request_headers_and_bounds() {
        let url = "https://registry.example:5000/v2/team/app/manifests/latest";
        assert!(valid_registry_request(url, Some("abc.def"), "application/json").is_ok());
        let req = build_registry_get("registry.example:5000", "/v2/", Some("abc.def"), "application/json");
        assert!(req.contains("Host: registry.example:5000\r\n"));
        assert!(req.contains("Accept: application/json\r\n"));
        assert!(req.contains("Authorization: Bearer abc.def\r\n"));
        for bad in ["http://registry.example/v2/", "https://user@registry.example/v2/",
                    "https://registry.example/v2/\r\nX: y", "https://registry.example:0/v2/"] {
            assert!(valid_registry_request(bad, None, "application/json").is_err());
        }
        assert!(valid_registry_request(url, Some("x\r\nY: z"), "application/json").is_err());
        assert!(valid_registry_request(url, None, "x\r\nY: z").is_err());
        let mut sink = BoundedSink { body: Vec::new(), max: 3 };
        sink.write_body(b"ab").unwrap();
        assert!(sink.write_body(b"cd").is_err());
        assert_eq!(sink.body, b"ab");
    }

    #[test]
    fn build_get_range_header() {
        let req = build_get_range("huggingface.co", "/f.gguf", Some("tok"), 100, 199);
        assert!(req.contains("Range: bytes=100-199"));
        assert!(req.contains("Authorization: Bearer tok"));
        assert!(req.starts_with("GET /f.gguf HTTP/1.1"));
    }

    #[test]
    fn build_post_headers_github() {
        let req = build_post_headers(
            "api.github.com",
            "/repos/demonodojo/soso/issues",
            Some("ghp_test"),
            42,
            "application/json",
        );
        assert!(req.starts_with("POST /repos/demonodojo/soso/issues HTTP/1.1"));
        assert!(!req.starts_with("GET "));
        assert!(req.contains("Content-Length: 42"));
        assert!(req.contains("User-Agent: soso-notifybug"));
        assert!(req.contains("Authorization: Bearer ghp_test"));
        assert!(req.ends_with("\r\n\r\n"));
    }

    #[test]
    fn build_get_web_lleva_user_agent() {
        let req = build_get_web("ex.com", "/a", None);
        assert!(req.starts_with("GET /a HTTP/1.1\r\nHost: ex.com\r\n"));
        assert!(req.contains("User-Agent: Mozilla/5.0 (compatible; soso-web"));
        assert!(req.contains("Accept: text/html"));
        assert!(req.ends_with("\r\n\r\n"));
    }

    #[test]
    fn build_post_headers_form() {
        let req = build_post_headers("ex.com", "/q", None, 9, "application/x-www-form-urlencoded");
        assert!(req.contains("Content-Type: application/x-www-form-urlencoded"));
        assert!(req.contains("User-Agent: Mozilla/5.0 (compatible; soso-web"));
        assert!(!req.contains("notifybug"));
    }

    #[test]
    fn mock_transport_dns_and_connect() {
        let t = MockTransport::new();
        let mut ip = [0u8; 4];
        t.dns_resolve("example.com", &mut ip).unwrap();
        assert_eq!(ip, [127, 0, 0, 1]);
        assert_eq!(t.tcp_connect(SockAddr { addr: ip, port: 443, _pad: 0 }, 1000).unwrap(), 1);
    }

    #[test]
    fn auth_stays_on_same_origin_redirect() {
        let hf = AuthOrigin {
            host: String::from("huggingface.co"),
            port: 443,
        };
        assert_eq!(
            auth_for_origin(Some("tok"), "huggingface.co", 443, Some(&hf)),
            Some("tok")
        );
        assert_eq!(
            auth_for_origin(Some("tok"), "evil.example", 443, Some(&hf)),
            None
        );
    }

    #[test]
    fn fd_guard_closes_once() {
        let t = MockTransport::new();
        {
            let mut g = FdGuard::new(&t, 7);
            g.disarm();
        }
        assert_eq!(t.closes.load(AtomicOrdering::SeqCst), 0);
        {
            let _g = FdGuard::new(&t, 7);
        }
        assert_eq!(t.closes.load(AtomicOrdering::SeqCst), 1);
    }

    #[test]
    fn client_config_requires_wall_clock() {
        let _g = ClockGuard::lock();
        WALL_CLOCK.store(0, Ordering::Release);
        assert_eq!(client_config().unwrap_err(), HttpError::Clock);
        set_wall_clock(test_wall_clock);
        assert!(client_config().is_ok());
    }

    #[test]
    fn client_config_rejects_stale_epoch() {
        fn stale() -> Option<u64> {
            Some(1)
        }
        let _g = ClockGuard::lock();
        set_wall_clock(stale);
        assert_eq!(client_config().unwrap_err(), HttpError::Clock);
        set_wall_clock(test_wall_clock);
    }

    #[test]
    fn handshake_write_timeout_is_retryable() {
        let err = map_tls_write_err(-(soso_abi::EAGAIN as i64));
        assert!(tls_handshake_io_retryable(&err));
        assert!(!tls_handshake_io_retryable(&HttpError::Io(
            "write_all del transporte"
        )));
    }

    #[test]
    fn body_read_timeout_is_error_not_eof() {
        assert_eq!(
            classify_body_transport_read(-(soso_abi::EAGAIN as i64)),
            Err(HttpError::Io(BODY_READ_TIMEOUT_MSG))
        );
        assert_eq!(classify_body_transport_read(0), Ok(None));
        assert_eq!(classify_body_transport_read(128), Ok(Some(())));
    }

    #[test]
    fn finish_rejects_short_content_length() {
        let mut stream = HttpStreamState::new();
        let mut out = Vec::new();
        stream
            .feed(
                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello",
                &mut VecSink(&mut out),
            )
            .unwrap();
        assert_eq!(out, b"hello");
        assert_eq!(
            stream.finish().unwrap_err(),
            HttpError::Io(BODY_INCOMPLETE_MSG)
        );
    }

    #[test]
    fn finish_accepts_full_content_length() {
        let mut stream = HttpStreamState::new();
        let mut out = Vec::new();
        stream
            .feed(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello", &mut VecSink(&mut out))
            .unwrap();
        let (st, _) = stream.finish().unwrap();
        assert_eq!(st, 200);
        assert_eq!(out, b"hello");
    }
}
