//! `std::net` en soso: TCP sobre los syscalls del kernel (IPv4).
//!
//! | std                         | kernel                                    |
//! |-----------------------------|-------------------------------------------|
//! | `TcpStream::connect[_timeout]` | `SYS_TCP_CONNECT(&SockAddr, plazo_ms)` |
//! | `TcpListener::bind`         | `SYS_TCP_LISTEN(puerto)` (0 = efímero)    |
//! | `accept`                    | `SYS_TCP_ACCEPT(fd, 0)`                   |
//! | `local_addr`, `peer_addr`   | `SYS_TCP_ADDRS(fd, &[SockAddr; 2])`       |
//! | lectura / escritura         | `SYS_READ[_TIMEOUT]`, `SYS_WRITE[_TIMEOUT]` |
//! | `lookup_host`               | `SYS_DNS_RESOLVE` (una IPv4)              |
//! | `UdpSocket`                 | `SYS_UDP_BIND`, `SYS_UDP_SEND_TO`, `SYS_UDP_RECV_FROM` |
//!
//! Lo que el kernel no tiene se contesta `Unsupported` en vez de fingir:
//! IPv6, multicast y `peek`. `try_clone` usa `SYS_DUP`, que
//! cuenta las copias de cada socket; el modo no bloqueante mira antes con
//! `SYS_ESPERAR` (plazo 0) y escribe con `SYS_WRITE_TIMEOUT` (plazo 0).

use crate::fmt;
use crate::io::{self, BorrowedCursor, IoSlice, IoSliceMut};
use crate::net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, SocketAddrV4, ToSocketAddrs};
use crate::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::sys::unsupported;
use crate::time::Duration;

/// soso-rt no tiene `syscall2`: el tercer argumento a cero no lo mira nadie.
unsafe fn sc2(n: u64, a1: u64, a2: u64) -> i64 {
    unsafe { soso_rt::syscall3(n, a1, a2, 0) }
}

fn res(r: i64) -> io::Result<u64> {
    if r < 0 { Err(io::Error::from_raw_os_error((-r) as i32)) } else { Ok(r as u64) }
}

fn sin_ipv6() -> io::Error {
    io::const_error!(io::ErrorKind::Unsupported, "soso: sólo hay IPv4")
}

fn a_abi(addr: &SocketAddr) -> io::Result<soso_rt::SockAddr> {
    match addr {
        SocketAddr::V4(v4) => {
            Ok(soso_rt::SockAddr { addr: v4.ip().octets(), port: v4.port(), _pad: 0 })
        }
        SocketAddr::V6(_) => Err(sin_ipv6()),
    }
}

fn de_abi(a: &soso_rt::SockAddr) -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(a.addr), a.port))
}

/// Milisegundos de un plazo; `0` significa «sin plazo», así que un plazo
/// positivo menor de 1 ms se redondea a 1. `Some(0)` es un error, como en Unix.
fn a_ms(d: Option<Duration>) -> io::Result<u64> {
    match d {
        None => Ok(0),
        Some(d) if d.is_zero() => Err(io::const_error!(
            io::ErrorKind::InvalidInput,
            "cannot set a 0 duration timeout",
        )),
        Some(d) => Ok(u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(1)),
    }
}

fn de_ms(ms: u64) -> Option<Duration> {
    if ms == 0 { None } else { Some(Duration::from_millis(ms)) }
}

fn direcciones(fd: u64) -> io::Result<[soso_rt::SockAddr; 2]> {
    let mut out = [soso_rt::SockAddr { addr: [0; 4], port: 0, _pad: 0 }; 2];
    res(unsafe {
        sc2(soso_rt::SYS_TCP_ADDRS, fd, out.as_mut_ptr().expose_provenance() as u64)
    })?;
    Ok(out)
}

/// ¿Leer (o aceptar) en `fd` volvería sin dormir? `SYS_ESPERAR` con plazo 0
/// sólo mira: listo = datos, fin de flujo o conexión pendiente.
fn listo(fd: u64) -> io::Result<bool> {
    let mut entrada = [fd as u32];
    let r = res(unsafe {
        soso_rt::syscall3(soso_rt::SYS_ESPERAR, entrada.as_mut_ptr().expose_provenance() as u64, 1, 0)
    })?;
    Ok(r > 0)
}

fn bloquearia() -> io::Error {
    io::Error::from_raw_os_error(soso_rt::EAGAIN as i32)
}

fn dup(fd: u64) -> io::Result<u64> {
    res(unsafe { soso_rt::syscall1(soso_rt::SYS_DUP, fd) })
}

fn cerrar(fd: u64) {
    let _ = unsafe { soso_rt::syscall1(soso_rt::SYS_CLOSE, fd) };
}

// ---------------------------------------------------------------------------
// TcpStream
// ---------------------------------------------------------------------------

pub struct TcpStream {
    fd: u64,
    lectura_ms: AtomicU64,
    escritura_ms: AtomicU64,
    no_bloqueante: AtomicBool,
}

impl TcpStream {
    fn de_fd(fd: u64) -> TcpStream {
        TcpStream {
            fd,
            lectura_ms: AtomicU64::new(0),
            escritura_ms: AtomicU64::new(0),
            no_bloqueante: AtomicBool::new(false),
        }
    }

    fn conectar(addr: &SocketAddr, plazo_ms: u64) -> io::Result<TcpStream> {
        let sa = a_abi(addr)?;
        let r = unsafe {
            sc2(
                soso_rt::SYS_TCP_CONNECT,
                (&raw const sa).expose_provenance() as u64,
                plazo_ms,
            )
        };
        Ok(TcpStream::de_fd(res(r)?))
    }

    pub fn connect<A: ToSocketAddrs>(addr: A) -> io::Result<TcpStream> {
        super::each_addr(addr, |a| TcpStream::conectar(a, 0))
    }

    pub fn connect_timeout(addr: &SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
        let ms = a_ms(Some(timeout))?;
        // El kernel avisa del plazo vencido con EAGAIN; std promete TimedOut.
        TcpStream::conectar(addr, ms).map_err(|e| {
            if e.kind() == io::ErrorKind::WouldBlock {
                io::const_error!(io::ErrorKind::TimedOut, "connection timed out")
            } else {
                e
            }
        })
    }

    pub fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.lectura_ms.store(a_ms(t)?, Ordering::Relaxed);
        Ok(())
    }

    pub fn set_write_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.escritura_ms.store(a_ms(t)?, Ordering::Relaxed);
        Ok(())
    }

    pub fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(de_ms(self.lectura_ms.load(Ordering::Relaxed)))
    }

    pub fn write_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(de_ms(self.escritura_ms.load(Ordering::Relaxed)))
    }

    pub fn peek(&self, _: &mut [u8]) -> io::Result<usize> {
        unsupported()
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if self.no_bloqueante.load(Ordering::Relaxed) && !buf.is_empty() && !listo(self.fd)? {
            return Err(bloquearia());
        }
        let ptr = buf.as_mut_ptr().expose_provenance() as u64;
        let len = buf.len() as u64;
        let ms = self.lectura_ms.load(Ordering::Relaxed);
        let r = unsafe {
            if ms == 0 {
                soso_rt::syscall3(soso_rt::SYS_READ, self.fd, ptr, len)
            } else {
                soso_rt::syscall4(soso_rt::SYS_READ_TIMEOUT, self.fd, ptr, len, ms)
            }
        };
        res(r).map(|n| n as usize)
    }

    pub fn read_buf(&self, cursor: BorrowedCursor<'_, u8>) -> io::Result<()> {
        crate::io::default_read_buf(|buf| self.read(buf), cursor)
    }

    pub fn read_vectored(&self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {
        crate::io::default_read_vectored(|b| self.read(b), bufs)
    }

    pub fn is_read_vectored(&self) -> bool {
        false
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        let ptr = buf.as_ptr().expose_provenance() as u64;
        let len = buf.len() as u64;
        // No bloqueante: plazo 0 = escribir lo que quepa o EAGAIN, sin dormir.
        if self.no_bloqueante.load(Ordering::Relaxed) {
            let r = unsafe { soso_rt::syscall4(soso_rt::SYS_WRITE_TIMEOUT, self.fd, ptr, len, 0) };
            return res(r).map(|n| n as usize);
        }
        let ms = self.escritura_ms.load(Ordering::Relaxed);
        if ms != 0 {
            let r = unsafe {
                soso_rt::syscall4(soso_rt::SYS_WRITE_TIMEOUT, self.fd, ptr, len, ms)
            };
            return res(r).map(|n| n as usize);
        }
        // Sin plazo: el `write` del kernel se rinde a los 30 s sin progreso con
        // EAGAIN; std promete bloquear, así que se insiste.
        loop {
            let r = unsafe { soso_rt::syscall3(soso_rt::SYS_WRITE, self.fd, ptr, len) };
            if r == -soso_rt::EAGAIN {
                continue;
            }
            return res(r).map(|n| n as usize);
        }
    }

    pub fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        crate::io::default_write_vectored(|b| self.write(b), bufs)
    }

    pub fn is_write_vectored(&self) -> bool {
        false
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(de_abi(&direcciones(self.fd)?[1]))
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        Ok(de_abi(&direcciones(self.fd)?[0]))
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match how {
            // Dejar de leer no necesita al kernel: lo que llegue se descarta
            // al cerrar.
            Shutdown::Read => Ok(()),
            Shutdown::Write | Shutdown::Both => {
                res(unsafe { soso_rt::syscall1(soso_rt::SYS_TCP_SHUTDOWN, self.fd) }).map(|_| ())
            }
        }
    }

    /// `SYS_DUP`: el kernel cuenta las copias de un socket, así que cerrar una
    /// no corta la conexión de las demás. Los plazos van por objeto (no por
    /// socket como en Unix): la copia se lleva los que hubiera.
    pub fn duplicate(&self) -> io::Result<TcpStream> {
        let fd = dup(self.fd)?;
        Ok(TcpStream {
            fd,
            lectura_ms: AtomicU64::new(self.lectura_ms.load(Ordering::Relaxed)),
            escritura_ms: AtomicU64::new(self.escritura_ms.load(Ordering::Relaxed)),
            no_bloqueante: AtomicBool::new(self.no_bloqueante.load(Ordering::Relaxed)),
        })
    }

    pub fn set_linger(&self, _: Option<Duration>) -> io::Result<()> {
        unsupported()
    }

    pub fn linger(&self) -> io::Result<Option<Duration>> {
        Ok(None)
    }

    pub fn set_keepalive(&self, _: bool) -> io::Result<()> {
        unsupported()
    }

    pub fn keepalive(&self) -> io::Result<bool> {
        Ok(false)
    }

    /// smoltcp no aplica Nagle a lo que ya está en el búfer de envío: pedir
    /// `nodelay` no cambia nada, y negarse rompería a quien sólo lo activa.
    pub fn set_nodelay(&self, _: bool) -> io::Result<()> {
        Ok(())
    }

    pub fn nodelay(&self) -> io::Result<bool> {
        Ok(true)
    }

    pub fn set_ttl(&self, _: u32) -> io::Result<()> {
        unsupported()
    }

    pub fn ttl(&self) -> io::Result<u32> {
        Ok(64)
    }

    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        Ok(None)
    }

    /// Por objeto, no por socket como en Unix: una copia de `try_clone` se
    /// lleva el modo que tuviera en ese momento.
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.no_bloqueante.store(nonblocking, Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for TcpStream {
    fn drop(&mut self) {
        cerrar(self.fd);
    }
}

impl fmt::Debug for TcpStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("TcpStream");
        if let Ok([local, remota]) = direcciones(self.fd) {
            d.field("addr", &de_abi(&local)).field("peer", &de_abi(&remota));
        }
        d.field("fd", &self.fd).finish()
    }
}

// ---------------------------------------------------------------------------
// TcpListener
// ---------------------------------------------------------------------------

pub struct TcpListener {
    fd: u64,
    no_bloqueante: AtomicBool,
    /// La IP pedida en `bind`: el kernel escucha en todas, pero `local_addr`
    /// tiene que devolver lo que se pidió (`127.0.0.1`, `0.0.0.0`…).
    ip: Ipv4Addr,
    puerto: u16,
}

impl TcpListener {
    pub fn bind<A: ToSocketAddrs>(addr: A) -> io::Result<TcpListener> {
        super::each_addr(addr, |a| {
            let SocketAddr::V4(v4) = a else { return Err(sin_ipv6()) };
            let fd = res(unsafe {
                soso_rt::syscall1(soso_rt::SYS_TCP_LISTEN, v4.port() as u64)
            })?;
            // Con el puerto 0 lo elige el kernel: hay que preguntárselo.
            let puerto = match direcciones(fd) {
                Ok([local, _]) => local.port,
                Err(e) => {
                    cerrar(fd);
                    return Err(e);
                }
            };
            Ok(TcpListener { fd, no_bloqueante: AtomicBool::new(false), ip: *v4.ip(), puerto })
        })
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        Ok(SocketAddr::V4(SocketAddrV4::new(self.ip, self.puerto)))
    }

    pub fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        if self.no_bloqueante.load(Ordering::Relaxed) && !listo(self.fd)? {
            return Err(bloquearia());
        }
        let fd = res(unsafe { sc2(soso_rt::SYS_TCP_ACCEPT, self.fd, 0) })?;
        let s = TcpStream::de_fd(fd);
        let remota = s.peer_addr()?;
        Ok((s, remota))
    }

    pub fn duplicate(&self) -> io::Result<TcpListener> {
        Ok(TcpListener {
            fd: dup(self.fd)?,
            no_bloqueante: AtomicBool::new(self.no_bloqueante.load(Ordering::Relaxed)),
            ip: self.ip,
            puerto: self.puerto,
        })
    }

    pub fn set_ttl(&self, _: u32) -> io::Result<()> {
        unsupported()
    }

    pub fn ttl(&self) -> io::Result<u32> {
        Ok(64)
    }

    pub fn set_only_v6(&self, _: bool) -> io::Result<()> {
        unsupported()
    }

    pub fn only_v6(&self) -> io::Result<bool> {
        Ok(false)
    }

    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        Ok(None)
    }

    /// Por objeto, no por socket como en Unix: una copia de `try_clone` se
    /// lleva el modo que tuviera en ese momento.
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.no_bloqueante.store(nonblocking, Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for TcpListener {
    fn drop(&mut self) {
        cerrar(self.fd);
    }
}

impl fmt::Debug for TcpListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpListener")
            .field("addr", &SocketAddrV4::new(self.ip, self.puerto))
            .field("fd", &self.fd)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// UdpSocket: SYS_UDP_BIND / SYS_UDP_SEND_TO / SYS_UDP_RECV_FROM.
// ---------------------------------------------------------------------------

/// Par de `connect` empaquetado: bit 48 = hay par, luego IPv4 y puerto. Va en
/// un atómico porque `connect` toma `&self`.
const HAY_PAR: u64 = 1 << 48;

fn empaquetar(a: &soso_rt::SockAddr) -> u64 {
    HAY_PAR | (u32::from_be_bytes(a.addr) as u64) << 16 | a.port as u64
}

fn desempaquetar(v: u64) -> Option<soso_rt::SockAddr> {
    (v & HAY_PAR != 0).then(|| soso_rt::SockAddr {
        addr: ((v >> 16) as u32).to_be_bytes(),
        port: v as u16,
        _pad: 0,
    })
}

pub struct UdpSocket {
    fd: u64,
    lectura_ms: AtomicU64,
    escritura_ms: AtomicU64,
    no_bloqueante: AtomicBool,
    par: AtomicU64,
    difusion: AtomicBool,
    ttl: AtomicU64,
}

impl UdpSocket {
    fn nuevo(fd: u64) -> UdpSocket {
        UdpSocket {
            fd,
            lectura_ms: AtomicU64::new(0),
            escritura_ms: AtomicU64::new(0),
            no_bloqueante: AtomicBool::new(false),
            par: AtomicU64::new(0),
            difusion: AtomicBool::new(false),
            ttl: AtomicU64::new(64),
        }
    }

    pub fn bind<A: ToSocketAddrs>(addr: A) -> io::Result<UdpSocket> {
        super::each_addr(addr, |a| {
            let local = a_abi(&a)?;
            let fd = res(unsafe {
                soso_rt::syscall1(soso_rt::SYS_UDP_BIND, (&raw const local).expose_provenance() as u64)
            })?;
            Ok(UdpSocket::nuevo(fd))
        })
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        desempaquetar(self.par.load(Ordering::Relaxed))
            .map(|a| de_abi(&a))
            .ok_or(io::const_error!(io::ErrorKind::NotConnected, "socket UDP sin connect"))
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        Ok(de_abi(&direcciones(self.fd)?[0]))
    }

    /// Un datagrama, con el plazo que toque: no bloqueante = 0, sin plazo =
    /// `u64::MAX`. Conectado, descarta lo que no venga del par (como Unix).
    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let ms = if self.no_bloqueante.load(Ordering::Relaxed) {
            0
        } else {
            match self.lectura_ms.load(Ordering::Relaxed) {
                0 => u64::MAX,
                ms => ms,
            }
        };
        let fin = (ms != 0 && ms != u64::MAX)
            .then(|| crate::time::Instant::now() + Duration::from_millis(ms));
        loop {
            let plazo = match fin {
                None => ms,
                Some(fin) => {
                    let quedan = fin.saturating_duration_since(crate::time::Instant::now());
                    if quedan.is_zero() {
                        return Err(bloquearia());
                    }
                    (quedan.as_millis() as u64).max(1)
                }
            };
            let mut io = soso_rt::UdpRecv { origen: soso_rt::SockAddr::default(), plazo_ms: plazo };
            let n = res(unsafe {
                soso_rt::syscall4(
                    soso_rt::SYS_UDP_RECV_FROM,
                    self.fd,
                    buf.as_mut_ptr().expose_provenance() as u64,
                    buf.len() as u64,
                    (&raw mut io).expose_provenance() as u64,
                )
            })?;
            if let Some(par) = desempaquetar(self.par.load(Ordering::Relaxed)) {
                if par.addr != io.origen.addr || par.port != io.origen.port {
                    continue;
                }
            }
            return Ok((n as usize, de_abi(&io.origen)));
        }
    }

    pub fn peek_from(&self, _: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        unsupported()
    }

    pub fn send_to(&self, buf: &[u8], dst: &SocketAddr) -> io::Result<usize> {
        let destino = a_abi(dst)?;
        res(unsafe {
            soso_rt::syscall4(
                soso_rt::SYS_UDP_SEND_TO,
                self.fd,
                buf.as_ptr().expose_provenance() as u64,
                buf.len() as u64,
                (&raw const destino).expose_provenance() as u64,
            )
        })
        .map(|n| n as usize)
    }

    pub fn duplicate(&self) -> io::Result<UdpSocket> {
        let copia = UdpSocket::nuevo(dup(self.fd)?);
        copia.lectura_ms.store(self.lectura_ms.load(Ordering::Relaxed), Ordering::Relaxed);
        copia.escritura_ms.store(self.escritura_ms.load(Ordering::Relaxed), Ordering::Relaxed);
        copia.no_bloqueante.store(self.no_bloqueante.load(Ordering::Relaxed), Ordering::Relaxed);
        copia.par.store(self.par.load(Ordering::Relaxed), Ordering::Relaxed);
        copia.difusion.store(self.difusion.load(Ordering::Relaxed), Ordering::Relaxed);
        copia.ttl.store(self.ttl.load(Ordering::Relaxed), Ordering::Relaxed);
        Ok(copia)
    }

    pub fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        self.lectura_ms.store(a_ms(d)?, Ordering::Relaxed);
        Ok(())
    }

    /// Se guarda pero no se usa: enviar nunca duerme (cola llena = `EAGAIN`).
    pub fn set_write_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        self.escritura_ms.store(a_ms(d)?, Ordering::Relaxed);
        Ok(())
    }

    pub fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(de_ms(self.lectura_ms.load(Ordering::Relaxed)))
    }

    pub fn write_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(de_ms(self.escritura_ms.load(Ordering::Relaxed)))
    }

    pub fn set_broadcast(&self, b: bool) -> io::Result<()> {
        self.difusion.store(b, Ordering::Relaxed);
        Ok(())
    }

    pub fn broadcast(&self) -> io::Result<bool> {
        Ok(self.difusion.load(Ordering::Relaxed))
    }

    pub fn set_multicast_loop_v4(&self, _: bool) -> io::Result<()> {
        unsupported()
    }

    pub fn multicast_loop_v4(&self) -> io::Result<bool> {
        unsupported()
    }

    pub fn set_multicast_ttl_v4(&self, _: u32) -> io::Result<()> {
        unsupported()
    }

    pub fn multicast_ttl_v4(&self) -> io::Result<u32> {
        unsupported()
    }

    pub fn set_multicast_loop_v6(&self, _: bool) -> io::Result<()> {
        Err(sin_ipv6())
    }

    pub fn multicast_loop_v6(&self) -> io::Result<bool> {
        Err(sin_ipv6())
    }

    pub fn join_multicast_v4(&self, _: &Ipv4Addr, _: &Ipv4Addr) -> io::Result<()> {
        unsupported()
    }

    pub fn join_multicast_v6(&self, _: &Ipv6Addr, _: u32) -> io::Result<()> {
        Err(sin_ipv6())
    }

    pub fn leave_multicast_v4(&self, _: &Ipv4Addr, _: &Ipv4Addr) -> io::Result<()> {
        unsupported()
    }

    pub fn leave_multicast_v6(&self, _: &Ipv6Addr, _: u32) -> io::Result<()> {
        Err(sin_ipv6())
    }

    /// Se guarda pero no se aplica: smoltcp usa su TTL por defecto (64).
    pub fn set_ttl(&self, ttl: u32) -> io::Result<()> {
        self.ttl.store(ttl as u64, Ordering::Relaxed);
        Ok(())
    }

    pub fn ttl(&self) -> io::Result<u32> {
        Ok(self.ttl.load(Ordering::Relaxed) as u32)
    }

    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        Ok(None)
    }

    pub fn set_nonblocking(&self, b: bool) -> io::Result<()> {
        self.no_bloqueante.store(b, Ordering::Relaxed);
        Ok(())
    }

    pub fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        if self.par.load(Ordering::Relaxed) & HAY_PAR == 0 {
            return Err(io::const_error!(io::ErrorKind::NotConnected, "socket UDP sin connect"));
        }
        self.recv_from(buf).map(|(n, _)| n)
    }

    pub fn peek(&self, _: &mut [u8]) -> io::Result<usize> {
        unsupported()
    }

    pub fn send(&self, buf: &[u8]) -> io::Result<usize> {
        let par = self.peer_addr()?;
        self.send_to(buf, &par)
    }

    pub fn connect<A: ToSocketAddrs>(&self, addr: A) -> io::Result<()> {
        super::each_addr(addr, |a| {
            self.par.store(empaquetar(&a_abi(&a)?), Ordering::Relaxed);
            Ok(())
        })
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        cerrar(self.fd);
    }
}

impl fmt::Debug for UdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UdpSocket").field("fd", &self.fd).finish()
    }
}

// ---------------------------------------------------------------------------
// Resolución de nombres
// ---------------------------------------------------------------------------

/// Como mucho una dirección: el resolutor del kernel devuelve un registro A.
pub struct LookupHost(Option<SocketAddr>);

impl Iterator for LookupHost {
    type Item = SocketAddr;
    fn next(&mut self) -> Option<SocketAddr> {
        self.0.take()
    }
}

pub fn lookup_host(host: &str, port: u16) -> io::Result<LookupHost> {
    // `ToSocketAddrs` ya resolvió las IP literales; «localhost» no pasa por
    // DNS en ningún sistema y aquí tampoco hay /etc/hosts.
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(LookupHost(Some(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)))));
    }
    let mut ip = [0u8; 4];
    res(unsafe {
        soso_rt::syscall3(
            soso_rt::SYS_DNS_RESOLVE,
            host.as_ptr().expose_provenance() as u64,
            host.len() as u64,
            ip.as_mut_ptr().expose_provenance() as u64,
        )
    })?;
    Ok(LookupHost(Some(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(ip), port)))))
}

// ---------------------------------------------------------------------------
// Descriptores en bruto, para `std::os::soso::io` (lo usa el selector de mio).
// ---------------------------------------------------------------------------

impl TcpStream {
    pub fn fd(&self) -> u64 {
        self.fd
    }

    pub fn into_fd(self) -> u64 {
        let fd = self.fd;
        crate::mem::forget(self);
        fd
    }

    pub fn from_fd(fd: u64) -> TcpStream {
        TcpStream::de_fd(fd)
    }
}

impl TcpListener {
    pub fn fd(&self) -> u64 {
        self.fd
    }

    pub fn into_fd(self) -> u64 {
        let fd = self.fd;
        crate::mem::forget(self);
        fd
    }

    /// La dirección se pregunta al kernel; si no contesta, queda a ceros.
    pub fn from_fd(fd: u64) -> TcpListener {
        let local = direcciones(fd).map(|d| d[0]).unwrap_or_default();
        TcpListener {
            fd,
            no_bloqueante: AtomicBool::new(false),
            ip: Ipv4Addr::from(local.addr),
            puerto: local.port,
        }
    }
}

impl UdpSocket {
    pub fn fd(&self) -> u64 {
        self.fd
    }

    pub fn into_fd(self) -> u64 {
        let fd = self.fd;
        crate::mem::forget(self);
        fd
    }

    pub fn from_fd(fd: u64) -> UdpSocket {
        UdpSocket::nuevo(fd)
    }
}
