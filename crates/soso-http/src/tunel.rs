//! Un canal TLS de cliente sobre un fd TCP ya conectado, para mover bytes
//! arbitrarios en los dos sentidos (no sólo una petición HTTP).
//!
//! Es lo que usa el servicio `soso-tls`: el programa local habla en claro por
//! loopback y el servicio cifra hacia fuera. El cifrado es el de
//! [`https_get`](crate::https_get) y compañía: TLS 1.3 (o 1.2) con el grupo
//! híbrido post-cuántico `X25519MLKEM768` el primero de la lista, y
//! verificación de certificados con las raíces de webpki más las que se pasen.
//!
//! No bloquea por su cuenta salvo en [`Tunel::conectar`] (el handshake): quien
//! lo usa espera con `SYS_ESPERAR` a que el fd tenga datos, los lee y se los da
//! a [`Tunel::recibido`]; para mandar, [`Tunel::enviar`].

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use rustls::client::UnbufferedClientConnection;
use rustls::pki_types::ServerName;
use rustls::unbuffered::{ConnectionState, EncodeError, EncryptError};

use crate::{HttpError, TcpTransport, client_config_con};

/// Cómo se abre el canal.
#[derive(Default)]
pub struct Opciones {
    /// Ofrecer sólo `X25519MLKEM768`. Un servidor que no lo hable no completa
    /// el handshake (en vez de caer a un intercambio clásico sin avisar).
    pub solo_pq: bool,
    /// Raíces de confianza añadidas a las de webpki (certificados DER).
    pub raices_extra: Vec<Vec<u8>>,
    /// Plazo de cada lectura durante el handshake.
    pub plazo_ms: u64,
}

/// Un canal TLS abierto.
pub struct Tunel {
    conn: UnbufferedClientConnection,
    fd: u64,
    entrante: Vec<u8>,
    salida: Vec<u8>,
    cerrado_par: bool,
}

fn tls(e: impl core::fmt::Display) -> HttpError {
    HttpError::Tls(format!("{e}"))
}

/// Lo que ha pasado al procesar lo recibido.
#[derive(Debug, PartialEq, Eq)]
pub enum Estado {
    /// Sigue abierto.
    Abierto,
    /// El servidor cerró su sentido (`close_notify` o TCP).
    CerradoPorElPar,
}

impl Tunel {
    /// Hace el handshake con `host` sobre `fd` (ya conectado). `host` es el
    /// nombre que se valida en el certificado (y va en el SNI); puede ser una IP.
    pub fn conectar<T: TcpTransport>(
        t: &T,
        fd: u64,
        host: &str,
        op: &Opciones,
    ) -> Result<Tunel, HttpError> {
        let config = client_config_con(op.solo_pq, &op.raices_extra)?;
        let name = ServerName::try_from(host.to_string()).map_err(tls)?;
        let conn = UnbufferedClientConnection::new(config, name).map_err(tls)?;
        let mut tun = Tunel {
            conn,
            fd,
            entrante: Vec::new(),
            salida: vec![0u8; 18 * 1024],
            cerrado_par: false,
        };
        let plazo = if op.plazo_ms == 0 { 30_000 } else { op.plazo_ms };
        let mut buf = [0u8; 16 * 1024];
        loop {
            let st = tun.conn.process_tls_records(&mut tun.entrante);
            let discard = st.discard;
            let mut leer = false;
            match st.state.map_err(tls)? {
                ConnectionState::EncodeTlsData(mut enc) => {
                    let n = loop {
                        match enc.encode(&mut tun.salida) {
                            Ok(n) => break n,
                            Err(EncodeError::InsufficientSize(i)) => tun.salida.resize(i.required_size, 0),
                            Err(e) => return Err(tls(e)),
                        }
                    };
                    t.write_all(fd, &tun.salida[..n]).map_err(|_| HttpError::Io("escribir el handshake TLS"))?;
                }
                ConnectionState::TransmitTlsData(tx) => tx.done(),
                ConnectionState::BlockedHandshake => leer = true,
                ConnectionState::WriteTraffic(_) => {
                    if discard > 0 {
                        tun.entrante.drain(..discard);
                    }
                    return Ok(tun);
                }
                ConnectionState::PeerClosed | ConnectionState::Closed => {
                    return Err(HttpError::Io("el servidor cerró durante el handshake TLS"));
                }
                _ => leer = true,
            }
            if discard > 0 {
                tun.entrante.drain(..discard);
            }
            if leer {
                let n = t.read_timeout(fd, &mut buf, plazo);
                if n == -(soso_abi::EINTR as i64) {
                    return Err(HttpError::Interrupted);
                }
                if n == 0 {
                    return Err(HttpError::Io("el par cerró TCP antes de completar el handshake TLS"));
                }
                if n < 0 {
                    return Err(HttpError::Io("plazo agotado o lectura fallida en el handshake TLS"));
                }
                tun.entrante.extend_from_slice(&buf[..n as usize]);
            }
        }
    }

    /// Grupo de intercambio de claves negociado (p. ej. `X25519MLKEM768`).
    pub fn grupo(&self) -> String {
        match self.conn.negotiated_key_exchange_group() {
            Some(g) => format!("{:?}", g.name()),
            None => "?".to_string(),
        }
    }

    /// Suite de cifrado negociada (p. ej. `TLS13_AES_256_GCM_SHA384`).
    pub fn suite(&self) -> String {
        match self.conn.negotiated_cipher_suite() {
            Some(s) => format!("{:?}", s.suite()),
            None => "?".to_string(),
        }
    }

    /// Versión de TLS negociada (p. ej. `TLSv1_3`).
    pub fn version(&self) -> String {
        match self.conn.protocol_version() {
            Some(v) => format!("{v:?}"),
            None => "?".to_string(),
        }
    }

    /// `true` si el grupo negociado es post-cuántico (híbrido con ML-KEM).
    pub fn es_post_cuantico(&self) -> bool {
        self.grupo().contains("MLKEM")
    }

    /// Procesa todo lo pendiente: deja en `plano` el texto descifrado y manda
    /// por el fd lo que la conexión necesite (respuestas de control y, si hay,
    /// `datos` cifrados).
    fn bombear<T: TcpTransport>(
        &mut self,
        t: &T,
        mut datos: Option<&[u8]>,
        plano: &mut Vec<u8>,
    ) -> Result<Estado, HttpError> {
        loop {
            let st = self.conn.process_tls_records(&mut self.entrante);
            let discard = st.discard;
            let mut fin: Option<Estado> = None;
            match st.state.map_err(tls)? {
                ConnectionState::ReadTraffic(mut rt) => {
                    while let Some(rec) = rt.next_record() {
                        plano.extend_from_slice(rec.map_err(tls)?.payload);
                    }
                }
                ConnectionState::EncodeTlsData(mut enc) => {
                    let n = loop {
                        match enc.encode(&mut self.salida) {
                            Ok(n) => break n,
                            Err(EncodeError::InsufficientSize(i)) => self.salida.resize(i.required_size, 0),
                            Err(e) => return Err(tls(e)),
                        }
                    };
                    t.write_all(self.fd, &self.salida[..n]).map_err(|_| HttpError::Io("escribir hacia el servidor TLS"))?;
                }
                ConnectionState::TransmitTlsData(tx) => tx.done(),
                ConnectionState::WriteTraffic(mut wt) => match datos.take() {
                    Some(d) => {
                        for trozo in d.chunks(16 * 1024) {
                            let n = loop {
                                match wt.encrypt(trozo, &mut self.salida) {
                                    Ok(n) => break n,
                                    Err(EncryptError::InsufficientSize(i)) => {
                                        self.salida.resize(i.required_size, 0)
                                    }
                                    Err(e) => return Err(tls(e)),
                                }
                            };
                            t.write_all(self.fd, &self.salida[..n])
                                .map_err(|_| HttpError::Io("escribir hacia el servidor TLS"))?;
                        }
                    }
                    None => fin = Some(Estado::Abierto),
                },
                ConnectionState::PeerClosed => {
                    self.cerrado_par = true;
                }
                ConnectionState::Closed => fin = Some(Estado::CerradoPorElPar),
                // Faltan bytes para el registro siguiente.
                ConnectionState::BlockedHandshake => fin = Some(Estado::Abierto),
                _ => fin = Some(Estado::Abierto),
            }
            if discard > 0 {
                self.entrante.drain(..discard);
            }
            if let Some(e) = fin {
                if datos.is_some() && e == Estado::Abierto {
                    // Se pidió mandar y la conexión no llegó a admitirlo.
                    return Err(HttpError::Io("la conexión TLS no admite datos ahora"));
                }
                if self.cerrado_par {
                    return Ok(Estado::CerradoPorElPar);
                }
                return Ok(e);
            }
        }
    }

    /// Bytes cifrados recién leídos del fd: deja el texto en claro en `plano`.
    pub fn recibido<T: TcpTransport>(
        &mut self,
        t: &T,
        cifrado: &[u8],
        plano: &mut Vec<u8>,
    ) -> Result<Estado, HttpError> {
        self.entrante.extend_from_slice(cifrado);
        self.bombear(t, None, plano)
    }

    /// Cifra y manda `datos`. Lo que hubiera pendiente de leer y salga ahora
    /// queda en `plano`.
    pub fn enviar<T: TcpTransport>(
        &mut self,
        t: &T,
        datos: &[u8],
        plano: &mut Vec<u8>,
    ) -> Result<Estado, HttpError> {
        if datos.is_empty() {
            return Ok(Estado::Abierto);
        }
        self.bombear(t, Some(datos), plano)
    }

    /// Manda `close_notify` (best effort).
    pub fn cerrar<T: TcpTransport>(&mut self, t: &T) {
        let mut plano = Vec::new();
        loop {
            let st = self.conn.process_tls_records(&mut self.entrante);
            let discard = st.discard;
            let seguir = match st.state {
                Ok(ConnectionState::ReadTraffic(mut rt)) => {
                    while let Some(Ok(r)) = rt.next_record() {
                        plano.extend_from_slice(r.payload);
                    }
                    true
                }
                Ok(ConnectionState::WriteTraffic(mut wt)) => {
                    if let Ok(n) = wt.queue_close_notify(&mut self.salida) {
                        let _ = t.write_all(self.fd, &self.salida[..n]);
                    }
                    false
                }
                _ => false,
            };
            if discard > 0 {
                self.entrante.drain(..discard);
            }
            if !seguir {
                return;
            }
        }
    }
}

#[cfg(all(test, feature = "std", feature = "pq"))]
mod tests {
    extern crate std;

    use super::*;
    use alloc::sync::Arc;
    use core::cell::RefCell;
    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use rustls::{ServerConfig, ServerConnection, StreamOwned};
    use soso_abi::SockAddr;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct Tcp(RefCell<TcpStream>);

    impl TcpTransport for Tcp {
        fn dns_resolve(&self, _: &str, _: &mut [u8; 4]) -> Result<(), i64> {
            Err(-1)
        }
        fn tcp_connect(&self, _: SockAddr, _: u64) -> Result<u64, i64> {
            Err(-1)
        }
        fn read_timeout(&self, _: u64, buf: &mut [u8], ms: u64) -> i64 {
            let mut s = self.0.borrow_mut();
            s.set_read_timeout(Some(Duration::from_millis(ms.max(1)))).unwrap();
            match s.read(buf) {
                Ok(n) => n as i64,
                Err(_) => -11,
            }
        }
        fn write_all(&self, _: u64, data: &[u8]) -> Result<(), i64> {
            self.0.borrow_mut().write_all(data).map_err(|_| -5)
        }
        fn close(&self, _: u64) {}
    }

    fn reloj() -> Option<u64> {
        Some(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs())
    }

    fn base() -> CryptoProvider {
        rustls::crypto::ring::default_provider()
    }

    /// Servidor de eco en un hilo; devuelve el puerto y el certificado (DER).
    fn servidor(provider: CryptoProvider) -> (u16, Vec<u8>) {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let der = cert.cert.der().to_vec();
        let key = PrivateKeyDer::try_from(cert.key_pair.serialize_der()).unwrap();
        let config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![CertificateDer::from(der.clone())], key)
            .unwrap();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let puerto = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let conn = ServerConnection::new(Arc::new(config)).unwrap();
            let mut tls = StreamOwned::new(conn, s);
            let mut buf = [0u8; 4096];
            loop {
                match tls.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if &buf[..n] == b"fin" {
                            tls.conn.send_close_notify();
                            let _ = tls.flush();
                            break;
                        }
                        // Respuesta grande: varios registros TLS.
                        let mut r = Vec::new();
                        for _ in 0..5000 {
                            r.extend_from_slice(&buf[..n]);
                        }
                        tls.write_all(&r).unwrap();
                    }
                }
            }
        });
        (puerto, der)
    }

    fn abrir(puerto: u16, der: Vec<u8>, solo_pq: bool) -> (Tcp, Result<Tunel, HttpError>) {
        crate::set_wall_clock(reloj);
        let t = Tcp(RefCell::new(TcpStream::connect(("127.0.0.1", puerto)).unwrap()));
        let op = Opciones { solo_pq, raices_extra: vec![der], plazo_ms: 5000 };
        let r = Tunel::conectar(&t, 3, "127.0.0.1", &op);
        (t, r)
    }

    #[test]
    fn eco_con_grupo_post_cuantico() {
        let (puerto, der) = servidor(crate::pq::enhanced_provider(base()));
        let (t, r) = abrir(puerto, der, true);
        let mut tun = r.expect("handshake");
        assert_eq!(tun.grupo(), "X25519MLKEM768");
        assert!(tun.es_post_cuantico());
        assert_eq!(tun.version(), "TLSv1_3");
        let mut plano = Vec::new();
        assert_eq!(tun.enviar(&t, b"hola", &mut plano).unwrap(), Estado::Abierto);
        let mut buf = [0u8; 4096];
        while plano.len() < 4 * 5000 {
            let n = t.read_timeout(3, &mut buf, 5000);
            assert!(n > 0, "lectura {n} con {} bytes", plano.len());
            assert_eq!(tun.recibido(&t, &buf[..n as usize], &mut plano).unwrap(), Estado::Abierto);
        }
        assert_eq!(plano.len(), 4 * 5000);
        assert!(plano.chunks(4).all(|c| c == b"hola"));
        // El servidor cierra con close_notify: hay que verlo.
        plano.clear();
        tun.enviar(&t, b"fin", &mut plano).unwrap();
        let mut estado = Estado::Abierto;
        while estado == Estado::Abierto {
            let n = t.read_timeout(3, &mut buf, 5000);
            if n <= 0 {
                break;
            }
            estado = tun.recibido(&t, &buf[..n as usize], &mut plano).unwrap();
        }
        assert_eq!(estado, Estado::CerradoPorElPar);
    }

    #[test]
    fn solo_pq_falla_con_servidor_clasico() {
        let (puerto, der) = servidor(base());
        let (_t, r) = abrir(puerto, der.clone(), true);
        assert!(matches!(r, Err(HttpError::Tls(_))), "{:?}", r.err());
        // Sin `solo_pq` cae a X25519 y lo dice.
        let (puerto, der) = servidor(base());
        let (_t, r) = abrir(puerto, der, false);
        let tun = r.expect("handshake clásico");
        assert_eq!(tun.grupo(), "X25519");
        assert!(!tun.es_post_cuantico());
    }

    #[test]
    fn certificado_desconocido_se_rechaza() {
        let (puerto, _der) = servidor(crate::pq::enhanced_provider(base()));
        let otro = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let (_t, r) = abrir(puerto, otro.cert.der().to_vec(), false);
        match r {
            Err(HttpError::Tls(m)) => assert!(m.contains("certificate") || m.contains("Unknown"), "{m}"),
            otro => panic!("esperaba error de certificado: {:?}", otro.err()),
        }
    }
}
