//! Sockets UDP de userspace: smoltcp para la red y una cola propia para
//! 127.0.0.1 (y la IP de la interfaz), que smoltcp no se entrega a sí mismo.
//!
//! Todo vive dentro de `NetStack`, bajo el candado de la red. Quien pregunta
//! desde el planificador (con `PROCS` cogido) usa `try_lock` y trata «ocupado»
//! como «todavía nada», igual que TCP: ver el abrazo mortal red/procesos.

use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use smoltcp::iface::SocketHandle;
use smoltcp::socket::udp;

/// Sockets UDP de userspace en todo el sistema.
pub const MAX_USER_UDP: usize = 32;

/// Descriptores por slot (`dup`, `try_clone`), fuera del candado de la red
/// por lo mismo que los de TCP.
pub static REFERENCIAS: [AtomicU32; MAX_USER_UDP] = [const { AtomicU32::new(0) }; MAX_USER_UDP];

/// Datagramas en espera por socket. Igual para la cola local que para la de
/// smoltcp; lo que no quepa se pierde, que es lo que promete UDP.
const PAQUETES: usize = 64;
/// Bytes de la cola de recepción de smoltcp.
const RX_BYTES: usize = 64 * 1024;
/// Bytes de la cola de envío de smoltcp.
const TX_BYTES: usize = 16 * 1024;
/// Tope de un datagrama hacia fuera: smoltcp no fragmenta (MTU 1500 − 28).
pub const MAX_RED: usize = 1472;
/// Tope de un datagrama local: el de IPv4.
pub const MAX_LOCAL: usize = 65_507;

pub struct UserUdp {
    /// `None` = ligado a 127.0.0.1: sólo recibe lo local.
    pub handle: Option<SocketHandle>,
    pub ip: [u8; 4],
    pub puerto: u16,
    /// Contenedor dueño (socker C3): 0 = el sistema. La entrega local
    /// (127.x y la IP de la interfaz) sólo cruza dentro del mismo.
    pub contenedor: u64,
    /// Datagramas locales pendientes: (remitente, datos).
    pub cola: VecDeque<(soso_abi::SockAddr, Vec<u8>)>,
}

pub struct UdpTable {
    pub entries: Vec<Option<UserUdp>>,
    siguiente_efimero: u16,
}

impl UdpTable {
    pub fn new() -> Self {
        Self { entries: (0..MAX_USER_UDP).map(|_| None).collect(), siguiente_efimero: 0 }
    }

    /// ¿Hay un ligado a `puerto` **en este contenedor**? Para el bucle
    /// local basta mirarlo aquí: cada contenedor ve su propio 127.0.0.1.
    /// Hacia la NIC manda smoltcp, que sí tiene un solo socket por puerto
    /// (ver `bind`).
    fn puerto_ocupado_en(&self, puerto: u16, contenedor: u64) -> bool {
        self.entries
            .iter()
            .flatten()
            .any(|e| e.puerto == puerto && e.contenedor == contenedor)
    }

    fn puerto_ocupado(&self, puerto: u16) -> bool {
        self.entries.iter().flatten().any(|e| e.puerto == puerto)
    }

    /// Puerto libre del rango efímero. Se salta el 49152, que es el del DNS
    /// del kernel (`dns::resolve_a`).
    fn efimero(&mut self) -> Option<u16> {
        for _ in 0..16_384u32 {
            self.siguiente_efimero = self.siguiente_efimero.wrapping_add(1) % 16_383;
            let p = 49_153 + self.siguiente_efimero;
            if !self.puerto_ocupado(p) {
                return Some(p);
            }
        }
        None
    }

    /// Ocupa un slot ligado a `ip:puerto` (`puerto` 0 = uno efímero).
    pub fn bind(
        &mut self,
        sockets: &mut smoltcp::iface::SocketSet<'static>,
        ip: [u8; 4],
        puerto: u16,
        contenedor: u64,
    ) -> Result<usize, i64> {
        let slot = self.entries.iter().position(|e| e.is_none()).ok_or(-soso_abi::EMFILE)?;
        // En bucle local el puerto sólo compite dentro del contenedor
        // (socker C3); hacia fuera (0.0.0.0 o la IP de la interfaz) la
        // unicidad es global y la refuerza el `bind` de smoltcp más abajo.
        let ocupado = if ip[0] == 127 {
            self.puerto_ocupado_en(puerto, contenedor)
        } else {
            self.puerto_ocupado(puerto)
        };
        let puerto = if puerto == 0 {
            self.efimero().ok_or(-soso_abi::EADDRINUSE)?
        } else if ocupado || puerto == 49_152 {
            return Err(-soso_abi::EADDRINUSE);
        } else {
            puerto
        };
        let handle = if ip[0] == 127 {
            None
        } else {
            let rx = udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; PAQUETES], vec![0u8; RX_BYTES]);
            let tx = udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; PAQUETES], vec![0u8; TX_BYTES]);
            let h = sockets.add(udp::Socket::new(rx, tx));
            if sockets.get_mut::<udp::Socket>(h).bind(puerto).is_err() {
                sockets.remove(h);
                return Err(-soso_abi::EADDRINUSE);
            }
            Some(h)
        };
        REFERENCIAS[slot].store(1, Ordering::Release);
        self.entries[slot] =
            Some(UserUdp { handle, ip, puerto, contenedor, cola: VecDeque::new() });
        Ok(slot)
    }

    pub fn free(&mut self, sockets: &mut smoltcp::iface::SocketSet<'static>, slot: usize) {
        if let Some(e) = self.entries.get_mut(slot).and_then(|e| e.take()) {
            if let Some(h) = e.handle {
                sockets.remove(h);
            }
        }
    }

    /// Entrega local: al socket ligado a `destino.port` que acepte esa IP
    /// **y sea del mismo contenedor** que el remitente (socker C3).
    /// Devuelve `false` si no hay nadie (el datagrama se pierde).
    pub fn entregar(
        &mut self,
        destino: soso_abi::SockAddr,
        origen: soso_abi::SockAddr,
        datos: &[u8],
        contenedor_remitente: u64,
    ) -> bool {
        let a_loopback = destino.addr[0] == 127;
        let Some(e) = self.entries.iter_mut().flatten().find(|e| {
            e.puerto == destino.port
                && e.contenedor == contenedor_remitente
                && (e.ip == [0; 4] || e.ip == destino.addr || (a_loopback && e.ip[0] == 127))
        }) else {
            return false;
        };
        if e.cola.len() < PAQUETES {
            e.cola.push_back((origen, datos.to_vec()));
        }
        true
    }
}

/// ¿Hay algo que leer en `e`?
pub fn legible(e: &UserUdp, sockets: &smoltcp::iface::SocketSet<'static>) -> bool {
    !e.cola.is_empty() || e.handle.is_some_and(|h| sockets.get::<udp::Socket>(h).can_recv())
}
