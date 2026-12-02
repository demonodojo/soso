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
//!
//! Lo que el kernel no tiene se contesta `Unsupported` en vez de fingir:
//! UDP, IPv6, `peek` y `shutdown(Write)`. `try_clone` usa `SYS_DUP`, que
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
            Shutdown::Write | Shutdown::Both => unsupported(),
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
// UdpSocket: el kernel no tiene UDP para userspace.
// ---------------------------------------------------------------------------

pub struct UdpSocket(!);

impl UdpSocket {
    pub fn bind<A: ToSocketAddrs>(_: A) -> io::Result<UdpSocket> {
        unsupported()
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.0
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        self.0
    }

    pub fn recv_from(&self, _: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.0
    }

    pub fn peek_from(&self, _: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.0
    }

    pub fn send_to(&self, _: &[u8], _: &SocketAddr) -> io::Result<usize> {
        self.0
    }

    pub fn duplicate(&self) -> io::Result<UdpSocket> {
        self.0
    }

    pub fn set_read_timeout(&self, _: Option<Duration>) -> io::Result<()> {
        self.0
    }

    pub fn set_write_timeout(&self, _: Option<Duration>) -> io::Result<()> {
        self.0
    }

    pub fn read_timeout(&self) -> io::Result<Option<Duration>> {
        self.0
    }

    pub fn write_timeout(&self) -> io::Result<Option<Duration>> {
        self.0
    }

    pub fn set_broadcast(&self, _: bool) -> io::Result<()> {
        self.0
    }

    pub fn broadcast(&self) -> io::Result<bool> {
        self.0
    }

    pub fn set_multicast_loop_v4(&self, _: bool) -> io::Result<()> {
        self.0
    }

    pub fn multicast_loop_v4(&self) -> io::Result<bool> {
        self.0
    }

    pub fn set_multicast_ttl_v4(&self, _: u32) -> io::Result<()> {
        self.0
    }

    pub fn multicast_ttl_v4(&self) -> io::Result<u32> {
        self.0
    }

    pub fn set_multicast_loop_v6(&self, _: bool) -> io::Result<()> {
        self.0
    }

    pub fn multicast_loop_v6(&self) -> io::Result<bool> {
        self.0
    }

    pub fn join_multicast_v4(&self, _: &Ipv4Addr, _: &Ipv4Addr) -> io::Result<()> {
        self.0
    }

    pub fn join_multicast_v6(&self, _: &Ipv6Addr, _: u32) -> io::Result<()> {
        self.0
    }

    pub fn leave_multicast_v4(&self, _: &Ipv4Addr, _: &Ipv4Addr) -> io::Result<()> {
        self.0
    }

    pub fn leave_multicast_v6(&self, _: &Ipv6Addr, _: u32) -> io::Result<()> {
        self.0
    }

    pub fn set_ttl(&self, _: u32) -> io::Result<()> {
        self.0
    }

    pub fn ttl(&self) -> io::Result<u32> {
        self.0
    }

    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        self.0
    }

    pub fn set_nonblocking(&self, _: bool) -> io::Result<()> {
        self.0
    }

    pub fn recv(&self, _: &mut [u8]) -> io::Result<usize> {
        self.0
    }

    pub fn peek(&self, _: &mut [u8]) -> io::Result<usize> {
        self.0
    }

    pub fn send(&self, _: &[u8]) -> io::Result<usize> {
        self.0
    }

    pub fn connect<A: ToSocketAddrs>(&self, _: A) -> io::Result<()> {
        self.0
    }
}

impl fmt::Debug for UdpSocket {
    fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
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
