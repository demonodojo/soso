//! Sockets UDP de userspace: smoltcp para la red y una cola propia para
//! 127.0.0.1 (y la IP de la interfaz), que smoltcp no se entrega a sí mismo.
//!
//! Todo vive dentro de `NetStack`, bajo el candado de la red. Quien pregunta
//! desde el planificador (con `PROCS` cogido) usa `try_lock` y trata «ocupado»
//! como «todavía nada», igual que TCP: ver el abrazo mortal red/procesos.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use smoltcp::iface::SocketHandle;
use smoltcp::socket::udp;
use smoltcp::wire::{IpAddress, IpEndpoint, IpListenEndpoint, Ipv4Address};

/// Sockets UDP de userspace en todo el sistema.
pub const MAX_USER_UDP: usize = 32;
const MAX_CONTAINER_UDP: usize = 8;
// UDP is lossy: the local receive queue must bound bytes as well as packets.
const LOCAL_QUEUE_BYTES: usize = 256 * 1024;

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
    /// `None` = ligado a 127.0.0.1 o a una IP de subred propia (C7): sólo
    /// recibe lo local.
    pub handle: Option<SocketHandle>,
    /// Socket de salida NAT (C7): sólo para un socket local de contenedor con
    /// red propia. Sale ligado a un puerto efímero de la IP del host y sus
    /// respuestas se vuelcan en `cola`, para que el usuario las vea como si
    /// vinieran de la red.
    pub nat: Option<(SocketHandle, u16)>,
    /// Listener externo de una publicación UDP y último peer recibido.
    pub publicado: Option<(SocketHandle, u16, Option<IpEndpoint>)>,
    pub red_propia: bool,
    pub ip: [u8; 4],
    pub puerto: u16,
    /// Contenedor dueño (socker C3): 0 = el sistema. La entrega local
    /// (127.x y la IP de la interfaz) sólo cruza dentro del mismo.
    pub contenedor: u64,
    /// Datagramas locales pendientes: (remitente, datos).
    pub(super) cola: VecDeque<(soso_abi::SockAddr, Vec<u8>, super::memory::Charge)>,
    _queue_slots: super::memory::Charge,
    _handle_charge: Option<super::memory::Charge>,
    nat_charge: Option<super::memory::Charge>,
    pub(super) publication_charge: Option<super::memory::Charge>,
}

impl UserUdp {
    // Drop on a genuine queue/budget limit as UDP permits, but a busy
    // accounting lock must not consume the datagram.
    fn enqueue(&mut self, origen:soso_abi::SockAddr, datos:&[u8])->Result<(),i64>{
        use super::memory::{Charge,Refusal,BUSY};
        if self.cola.len()>=PAQUETES{return Ok(());}
        let used:usize=self.cola.iter().map(|(_,data,_)|data.capacity()).sum();
        if datos.len()>LOCAL_QUEUE_BYTES.saturating_sub(used){return Ok(());}
        let mut charge=match Charge::new(self.contenedor,datos.len()){
            Ok(c)=>c,Err(Refusal::Busy)=>return Err(BUSY),Err(Refusal::NoMemory)=>return Ok(()),
        };
        let mut copy=Vec::new();
        if copy.try_reserve_exact(datos.len()).is_err() ||
            copy.capacity()>LOCAL_QUEUE_BYTES.saturating_sub(used){return Ok(());}
        match charge.cover(copy.capacity()){
            Ok(())=>{},Err(Refusal::Busy)=>return Err(BUSY),Err(Refusal::NoMemory)=>return Ok(()),
        }
        copy.extend_from_slice(datos);
        self.cola.push_back((origen,copy,charge));Ok(())
    }
}

/// Fallible buffers and their actual retained capacities, including
/// smoltcp's packet metadata. The token must outlive the socket.
pub(super) fn socket_with_buffers(owner:u64)
    ->Result<(udp::Socket<'static>,super::memory::Charge),i64>{
    fn alloc<T:Clone>(count:usize,value:T)->Result<Vec<T>,i64>{
        let mut v=Vec::new();
        v.try_reserve_exact(count).map_err(|_|-soso_abi::ENOMEM)?;
        v.resize(count,value);Ok(v)
    }
    let requested=PAQUETES.checked_mul(2)
        .and_then(|n|n.checked_mul(core::mem::size_of_val(&udp::PacketMetadata::EMPTY)))
        .and_then(|n|n.checked_add(RX_BYTES))
        .and_then(|n|n.checked_add(TX_BYTES)).ok_or(-soso_abi::ENOMEM)?;
    let mut charge=super::memory::Charge::new(owner,requested).map_err(|e|e.code())?;
    let rx_meta=alloc(PAQUETES,udp::PacketMetadata::EMPTY)?;
    let tx_meta=alloc(PAQUETES,udp::PacketMetadata::EMPTY)?;
    let rx=alloc(RX_BYTES,0u8)?;let tx=alloc(TX_BYTES,0u8)?;
    let bytes=rx_meta.capacity().checked_add(tx_meta.capacity())
        .and_then(|n|n.checked_mul(core::mem::size_of_val(&udp::PacketMetadata::EMPTY)))
        .and_then(|n|n.checked_add(rx.capacity()))
        .and_then(|n|n.checked_add(tx.capacity())).ok_or(-soso_abi::ENOMEM)?;
    charge.cover(bytes).map_err(|e|e.code())?;
    Ok((udp::Socket::new(udp::PacketBuffer::new(rx_meta,rx),
        udp::PacketBuffer::new(tx_meta,tx)),charge))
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
        self.entries.iter().flatten().any(|e| e.puerto == puerto || e.nat.is_some_and(|(_, p)| p == puerto)
            || e.publicado.is_some_and(|(_, p, _)| p == puerto))
    }

    /// The external port namespace includes ordinary sockets, NAT, published
    /// listeners and the kernel DNS socket. Call with NET held.
    pub fn puerto_externo_ocupado(&self, puerto: u16) -> bool {
        puerto == 49_152 || self.entries.iter().flatten().any(|e|
            (e.handle.is_some() && e.puerto == puerto)
            || e.nat.is_some_and(|(_, p)| p == puerto)
            || e.publicado.is_some_and(|(_, p, _)| p == puerto))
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
    /// `solo_local` (C7) deja el socket sin handle de smoltcp: vive sólo en la
    /// subred virtual del contenedor, y su salida va por el NAT de `asegurar_nat`.
    pub fn bind(
        &mut self,
        sockets: &mut smoltcp::iface::SocketSet<'static>,
        ip: [u8; 4],
        puerto: u16,
        contenedor: u64,
        solo_local: bool,
    ) -> Result<usize, i64> {
        if contenedor != 0 && self.entries.iter().flatten().filter(|e| e.contenedor == contenedor).count() >= MAX_CONTAINER_UDP {
            return Err(-soso_abi::EMFILE);
        }
        let slot = self.entries.iter().position(|e| e.is_none()).ok_or(-soso_abi::EMFILE)?;
        // En bucle local el puerto sólo compite dentro del contenedor
        // (socker C3); hacia fuera (0.0.0.0 o la IP de la interfaz) la
        // unicidad es global y la refuerza el `bind` de smoltcp más abajo.
        let ocupado = if ip[0] == 127 {
            self.puerto_ocupado_en(puerto, contenedor)
        } else if solo_local {
            self.entries.iter().flatten().any(|e| e.ip == ip && e.puerto == puerto)
        } else {
            self.puerto_externo_ocupado(puerto)
        };
        let puerto = if puerto == 0 {
            self.efimero().ok_or(-soso_abi::EADDRINUSE)?
        } else if ocupado || puerto == 49_152 {
            return Err(-soso_abi::EADDRINUSE);
        } else {
            puerto
        };
        let slot_size=core::mem::size_of::<(soso_abi::SockAddr,Vec<u8>,super::memory::Charge)>();
        let mut queue_slots=super::memory::Charge::new(contenedor,
            PAQUETES.checked_mul(slot_size).ok_or(-soso_abi::ENOMEM)?).map_err(|e|e.code())?;
        let mut cola=VecDeque::new();
        cola.try_reserve_exact(PAQUETES).map_err(|_|-soso_abi::ENOMEM)?;
        let slot_bytes=cola.capacity().checked_mul(slot_size).ok_or(-soso_abi::ENOMEM)?;
        queue_slots.cover(slot_bytes).map_err(|e|e.code())?;
        let (handle,handle_charge) = if ip[0] == 127 || solo_local {
            (None,None)
        } else {
            let (socket,charge)=socket_with_buffers(contenedor)?;
            let h = sockets.add(socket);
            // The authorised address must reach the NIC socket, not just
            // the userspace table. Wildcard binds alone may receive on all IPs.
            let endpoint = if ip == [0; 4] {
                IpListenEndpoint::from(puerto)
            } else {
                IpListenEndpoint::from((IpAddress::Ipv4(Ipv4Address::from(ip)), puerto))
            };
            if sockets.get_mut::<udp::Socket>(h).bind(endpoint).is_err() {
                sockets.remove(h);
                return Err(-soso_abi::EADDRINUSE);
            }
            (Some(h),Some(charge))
        };
        REFERENCIAS[slot].store(1, Ordering::Release);
        self.entries[slot] = Some(UserUdp {
            handle,
            nat: None,
            publicado: None,
            red_propia: solo_local,
            ip,
            puerto,
            contenedor,
            cola,
            _queue_slots:queue_slots,
            _handle_charge:handle_charge,
            nat_charge:None,
            publication_charge:None,
        });
        Ok(slot)
    }

    pub fn free(&mut self, sockets: &mut smoltcp::iface::SocketSet<'static>, slot: usize) {
        if let Some(e) = self.entries.get_mut(slot).and_then(|e| e.take()) {
            if let Some(h) = e.handle {
                sockets.remove(h);
            }
            if let Some((h, _)) = e.nat {
                sockets.remove(h);
            }
            if let Some((h, _, _)) = e.publicado {
                sockets.remove(h);
            }
        }
    }

    /// Socket de salida NAT de un socket local de contenedor (C7), creado al
    /// primer envío hacia fuera. Ligado a un puerto efímero de la IP del
    /// host: el otro extremo ve al host, no la subred virtual.
    pub fn asegurar_nat(
        &mut self,
        sockets: &mut smoltcp::iface::SocketSet<'static>,
        slot: usize,
    ) -> Result<SocketHandle, i64> {
        if let Some((h, _)) = self.entries.get(slot).and_then(|e| e.as_ref()).and_then(|e| e.nat) {
            return Ok(h);
        }
        let owner=self.entries.get(slot).and_then(|e| e.as_ref()).ok_or(-soso_abi::EBADF)?.contenedor;
        let puerto = self.efimero().ok_or(-soso_abi::EADDRINUSE)?;
        let (socket,charge)=socket_with_buffers(owner)?;
        let h = sockets.add(socket);
        if sockets.get_mut::<udp::Socket>(h).bind(puerto).is_err() {
            sockets.remove(h);
            return Err(-soso_abi::EADDRINUSE);
        }
        if let Some(e) = self.entries.get_mut(slot).and_then(|e| e.as_mut()) {
            e.nat = Some((h, puerto));
            e.nat_charge=Some(charge);
        }
        Ok(h)
    }

    /// Vuelca en `cola` lo que llegó al socket NAT (respuestas de fuera), con
    /// el remitente real para que `recv_from` lo devuelva tal cual.
    pub fn drenar_nat(&mut self, sockets: &mut smoltcp::iface::SocketSet<'static>) {
        for e in self.entries.iter_mut().flatten() {
            if let Some((h, _, _)) = e.publicado {
                let s = sockets.get_mut::<udp::Socket>(h);
                // Taken from smoltcp only once queued: if accounting is
                // busy it waits there for the next poll.
                while let Ok((datos, meta)) = s.peek() {
                    let meta = *meta;
                    if let Some((_, _, peer)) = e.publicado.as_mut() { *peer = Some(meta.endpoint); }
                    let origen = soso_abi::SockAddr {
                        addr: match meta.endpoint.addr { IpAddress::Ipv4(v4) => v4.octets() },
                        port: meta.endpoint.port,
                        _pad: 0,
                    };
                    if e.enqueue(origen, datos).is_err() { break; }
                    let _ = s.recv();
                }
            }
            let Some((h, _)) = e.nat else { continue };
            let s = sockets.get_mut::<udp::Socket>(h);
            while let Ok((datos, meta)) = s.peek() {
                let meta = *meta;
                let origen = soso_abi::SockAddr {
                    addr: match meta.endpoint.addr {
                        IpAddress::Ipv4(v4) => v4.octets(),
                    },
                    port: meta.endpoint.port,
                    _pad: 0,
                };
                if e.enqueue(origen, datos).is_err() { break; }
                let _ = s.recv();
            }
        }
    }

    /// Entrega al primer socket que acepte el puerto y la identidad del
    /// destino. Devuelve `false` si nadie escucha. Con `BUSY` no se ha
    /// entregado nada y quien envía lo repite.
    pub fn entregar(
        &mut self,
        puerto: u16,
        origen: soso_abi::SockAddr,
        datos: &[u8],
        acepta: impl Fn(u64, [u8; 4], bool) -> bool,
    ) -> Result<bool, i64> {
        let Some(e) = self.entries.iter_mut().flatten().find(|e| {
            e.puerto == puerto && acepta(e.contenedor, e.ip, e.red_propia)
        }) else {
            return Ok(false);
        };
        e.enqueue(origen, datos)?;
        Ok(true)
    }
}

/// ¿Hay algo que leer en `e`?
pub fn legible(e: &UserUdp, sockets: &smoltcp::iface::SocketSet<'static>) -> bool {
    !e.cola.is_empty() || e.handle.is_some_and(|h| sockets.get::<udp::Socket>(h).can_recv())
}
