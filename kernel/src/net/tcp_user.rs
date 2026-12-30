//! Sockets TCP de userspace sobre smoltcp.

use crate::arch::pit;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use smoltcp::iface::{Interface, SocketHandle};
use smoltcp::socket::tcp;
use smoltcp::wire::{IpAddress, IpEndpoint, IpListenEndpoint, Ipv4Address};

/// Entradas TCP de userspace en todo el sistema. Una conexión loopback ocupa
/// **dos** (cliente y servidor): con 8 sólo cabían 4 conexiones locales. Cada
/// entrada en uso reserva `TCP_BUF_RX + TCP_BUF_TX` del montón del kernel; las
/// libres, nada.
pub const MAX_USER_TCP: usize = 512;
const MAX_CONTAINER_TCP: usize = 288;
const MAX_OUTGOING_TCP: usize = 32;
const MAX_HALF_OPEN: usize = 16;
const TCP_SERVER_RX: usize = 64 * 1024;
const TCP_SERVER_TX: usize = 64 * 1024;
/// NET1: established and half-open connections share this per-listener limit.
/// The ABI remains unchanged until configurable backlog support is added.
pub const DEFAULT_BACKLOG: usize = soso_abi::TCP_BACKLOG_DEFAULT as usize;
const SYN_TIMEOUT_MS: u64 = 15_000;

/// Descriptores que apuntan a cada slot (`dup`, `try_clone`). Va **fuera** del
/// candado de la red: `dup2` corre con `PROCS` cogido y pedir aquí la red
/// reabriría el abrazo mortal red/procesos. Se pone a 1 al ocupar el slot y
/// `net::tcp_close` sólo libera el socket cuando baja a 0.
pub static REFERENCIAS: [core::sync::atomic::AtomicU32; MAX_USER_TCP] =
    [const { core::sync::atomic::AtomicU32::new(0) }; MAX_USER_TCP];

fn primera_referencia(slot: usize) {
    REFERENCIAS[slot].store(1, core::sync::atomic::Ordering::Release);
}
/// Búfer de recepción de una conexión TCP: es también la ventana que se anuncia
/// (con escala, RFC 7323, si pasa de 64 KiB). Con 64 KiB y 30 ms de ida y vuelta
/// —una descarga de GitHub o de Hugging Face— el techo eran ~2 MB/s, fuera cual
/// fuera la línea; con 1 MiB son ~33 MB/s.
pub const TCP_BUF_RX: usize = 1024 * 1024;
/// Búfer de envío: lo que puede ir en vuelo sin confirmar al subir.
pub const TCP_BUF_TX: usize = 256 * 1024;
/// Los sockets de los slots loopback no llevan datos (van por `loopback.rs`):
/// sólo hace falta que existan.
const TCP_BUF_LOOPBACK: usize = 4096;

/// Rango de puertos locales para conexiones salientes.
const PUERTO_EFIMERO_MIN: u16 = 49152;
const PUERTOS_EFIMEROS: u32 = 65536 - PUERTO_EFIMERO_MIN as u32;
static SIGUIENTE_EFIMERO: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// Puerto local para un `connect` saliente.
///
/// **No puede salir del índice de slot.** Al cerrar una conexión el slot se
/// libera y se reutiliza de inmediato, así que con `49152 + slot` la conexión
/// siguiente al mismo destino repetía la **cuádrupla entera**: el par todavía
/// la tiene en `TIME_WAIT` y descarta el SYN. El `connect` vencía a los 30 s
/// con `EAGAIN` y sin una sola pista de por qué.
///
/// No se ve con una conexión sola —por eso pasaba la fase `saliente`—: hace
/// falta una **segunda** conexión al mismo host, que es exactamente lo que
/// provoca cualquier redirección HTTP (2026-09-20).
pub(super) fn puerto_efimero() -> u16 {
    let n = SIGUIENTE_EFIMERO.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    PUERTO_EFIMERO_MIN + (n % PUERTOS_EFIMEROS) as u16
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TcpRole {
    Listening,
    Connecting,
    Connected,
}

pub struct UserTcp {
    pub handle: SocketHandle,
    pub role: TcpRole,
    pub port: u16,
    /// IP a la que ligar el `listen` de smoltcp (C5): la propia del
    /// contenedor dueño si la tiene, o 0.0.0.0 (todas). En `poll_entry`
    /// se usa igual para rearmar la escucha.
    pub bind_ip: [u8; 4],
    /// Puerto externo cuando no coincide con `port` (C7): un contenedor con
    /// red propia escucha dentro en `port` y publica `host:puerto` fuera. 0 =
    /// el mismo `port`.
    pub puerto_ext: u16,
    /// IP de la subred propia del contenedor del listener (C7, 0 = ninguna).
    /// El `connect` a esa dirección encuentra al dueño sin depender del id de
    /// contenedor, que cambia en cada `socker run`.
    pub red_ip: [u8; 4],
    /// El listener no tiene socket de smoltcp: sólo existe en la subred
    /// virtual del contenedor (C7). `poll_entry` no lo rearma.
    pub solo_local: bool,
    /// Contenedor dueño (socker C3): 0 = el sistema. El bucle local es de
    /// cada contenedor: `find_listener` sólo empareja dentro del mismo.
    pub contenedor: u64,
    pub remote: Option<IpEndpoint>,
    pub closed: bool,
    pub connect_started: bool,
    /// Último estado visto de la conexión, para contar sólo los cambios: sin
    /// esto la traza escupiría una línea por vuelta del planificador.
    pub ultimo_estado: tcp::State,
    /// Conexión 127.0.0.1 (sin smoltcp).
    pub loopback: bool,
    pub loop_pair: Option<usize>,
    pub loop_side: super::loopback::LoopSide,
    /// Listener loopback: no pasa a Connected al aceptar.
    pub loop_listener: bool,
    /// Ready children, in completion order, including local connections.
    pub pending: VecDeque<usize>,
    pub backlog: usize,
    /// Large buffers are reserved for outbound streams.
    large_buffers: bool,
    buffer_charge: super::memory::Charge,
    /// External handshakes not yet eligible for accept (slot, deadline).
    half_open: Vec<(usize, u64)>,
}

impl UserTcp {
    /// Puerto externo de una entrada (C7): `puerto_ext` si lo publica, o el
    /// propio `port`.
    pub fn puerto_externo(&self) -> u16 {
        if self.puerto_ext != 0 { self.puerto_ext } else { self.port }
    }
}

pub struct TcpTable {
    pub entries: Vec<Option<UserTcp>>,
    /// Sockets cerrados que **todavía tienen datos por enviar**. Ver `free`.
    cerrando: Vec<(SocketHandle, u64, u64, bool, super::memory::Charge)>,
}

/// Cuánto se espera a que un socket cerrado termine de vaciarse antes de
/// tirarlo igualmente. Un par que no asiente no puede retener memoria del
/// kernel para siempre.
const DRENAJE_MAX_MS: u64 = 3_000;

impl TcpTable {
    pub fn new() -> Self {
        Self {
            entries: (0..MAX_USER_TCP).map(|_| None).collect(),
            cerrando: Vec::new(),
        }
    }

    /// Count live and draining sockets against the same budgets.
    pub fn can_allocate(&self, contenedor: u64, count: usize) -> bool {
        let used = self.entries.iter().flatten().count() + self.cerrando.len();
        if used.saturating_add(count) > MAX_USER_TCP { return false; }
        if contenedor == 0 { return true; }
        let owned = self.entries.iter().flatten().filter(|e| e.contenedor == contenedor).count()
            + self.cerrando.iter().filter(|e| e.2 == contenedor).count();
        owned.saturating_add(count) <= MAX_CONTAINER_TCP
    }

    fn can_allocate_large(&self) -> bool {
        self.entries.iter().flatten().filter(|e| e.large_buffers).count()
            + self.cerrando.iter().filter(|e| e.3).count() < MAX_OUTGOING_TCP
    }

    pub fn alloc(
        &mut self,
        sockets: &mut smoltcp::iface::SocketSet<'static>,
        role: TcpRole,
        port: u16,
        remote: Option<IpEndpoint>,
        contenedor: u64,
    ) -> Result<usize, i64> {
        self.alloc_ip(sockets, role, port, remote, contenedor, [0; 4])
    }

    pub fn alloc_ip(
        &mut self,
        sockets: &mut smoltcp::iface::SocketSet<'static>,
        role: TcpRole,
        port: u16,
        remote: Option<IpEndpoint>,
        contenedor: u64,
        bind_ip: [u8; 4],
    ) -> Result<usize, i64> {
        let large = role != TcpRole::Listening;
        if !self.can_allocate(contenedor, 1) || (large && !self.can_allocate_large()) { return Err(-soso_abi::EMFILE); }
        let slot = self.entries.iter().position(|e| e.is_none()).ok_or(-soso_abi::EMFILE)?;
        crate::mm::heap::punto("tcp-buf");
        let (socket,buffer_charge)=nuevo_socket(large,contenedor)?;
        let handle = sockets.add(socket);
        primera_referencia(slot);
        self.entries[slot] = Some(UserTcp {
            handle,
            role,
            port,
            bind_ip,
            puerto_ext: 0,
            red_ip: [0; 4],
            solo_local: false,
            contenedor,
            remote,
            closed: false,
            connect_started: false,
            ultimo_estado: tcp::State::Closed,
            loopback: false,
            loop_pair: None,
            loop_side: super::loopback::LoopSide::Client,
            loop_listener: false,
            pending: VecDeque::new(),
            backlog: DEFAULT_BACKLOG,
            large_buffers: large,
            buffer_charge,
            half_open: Vec::new(),
        });
        Ok(slot)
    }

    /// Slot loopback sin socket smoltcp (127.0.0.1).
    pub fn alloc_loopback(
        &mut self,
        sockets: &mut smoltcp::iface::SocketSet<'static>,
        role: TcpRole,
        pair_id: usize,
        side: super::loopback::LoopSide,
        contenedor: u64,
    ) -> Result<usize, i64> {
        if !self.can_allocate(contenedor, 1) { return Err(-soso_abi::EMFILE); }
        let slot = self.entries.iter().position(|e| e.is_none()).ok_or(-soso_abi::EMFILE)?;
        let (socket,buffer_charge)=socket_with_buffers(TCP_BUF_LOOPBACK,TCP_BUF_LOOPBACK,contenedor)?;
        let handle = sockets.add(socket);
        primera_referencia(slot);
        self.entries[slot] = Some(UserTcp {
            handle,
            role,
            port: 0,
            bind_ip: [0; 4],
            puerto_ext: 0,
            red_ip: [0; 4],
            solo_local: false,
            contenedor,
            remote: None,
            closed: false,
            connect_started: false,
            ultimo_estado: tcp::State::Closed,
            loopback: true,
            loop_pair: Some(pair_id),
            loop_side: side,
            loop_listener: false,
            pending: VecDeque::new(),
            backlog: DEFAULT_BACKLOG,
            large_buffers: false,
            buffer_charge,
            half_open: Vec::new(),
        });
        Ok(slot)
    }

    pub fn free(&mut self, sockets: &mut smoltcp::iface::SocketSet<'static>, slot: usize) {
        if let Some(entry) = self.entries[slot].take() {
            // Una conexión local aún no aceptada pertenece al listener.
            // Liberarla antes de reutilizar su índice evita entregar tráfico
            // del servicio anterior a otro contenedor tras un reinicio.
            if entry.loop_listener {
                for pendiente in entry.pending.iter().copied().chain(entry.half_open.iter().map(|&(slot, _)| slot)) {
                    self.discard_pending(sockets, pendiente);
                }
            }
            if entry.loopback {
                if let (Some(pair), side) = (entry.loop_pair, entry.loop_side) {
                    super::loopback::close_side(pair, side);
                }
            } else {
                let s = sockets.get_mut::<tcp::Socket>(entry.handle);
                if s.is_open() {
                    s.close();
                }
            }
            // `alloc_loopback` también mete un socket smoltcp (no se usa para
            // copiar, pero ocupa 128 KiB). Sin quitarlo, cada `ask` fugaba uno
            // y a la octava conexión `tcp_listen`/`connect` morían con EMFILE.
            //
            // Pero quitarlo **aquí** tira lo que el usuario acaba de escribir y
            // aún no ha salido por el cable: el servidor HTTP del guest
            // contestaba y el cliente veía «empty reply», porque `close()` sólo
            // pide el FIN y es smoltcp quien vacía el búfer en los siguientes
            // `poll`. El socket pasa a la cola de drenaje y se quita cuando ha
            // terminado —o a los `DRENAJE_MAX_MS`, para que un par mudo no
            // retenga memoria—.
            if entry.loopback {
                sockets.remove(entry.handle);
            } else {
                let plazo = pit::uptime_ms().saturating_add(DRENAJE_MAX_MS);
                self.cerrando.push((entry.handle, plazo, entry.contenedor, entry.large_buffers,entry.buffer_charge));
            }
        }
    }

    /// Un hijo sin descriptor aún pertenece exclusivamente al listener.
    /// No hay datos de respuesta que drenar; abortar también el handshake.
    fn discard_pending(&mut self, sockets: &mut smoltcp::iface::SocketSet<'static>, slot: usize) {
        REFERENCIAS[slot].store(0, core::sync::atomic::Ordering::Release);
        if let Some(entry) = self.entries[slot].as_ref() {
            if !entry.loopback {
                sockets.get_mut::<tcp::Socket>(entry.handle).abort();
            }
        }
        self.free(sockets, slot);
    }

    /// La escucha activa puede haber recibido un SYN antes de poder trasladarlo
    /// a un slot hijo. También cuenta contra el límite, incluso sin slot libre.
    pub fn backlog_full(&self, sockets: &smoltcp::iface::SocketSet<'static>, slot: usize) -> bool {
        let Some(e) = self.entries.get(slot).and_then(|e| e.as_ref()) else { return true };
        let active = !e.solo_local && (
            sockets.get::<tcp::Socket>(e.handle).state() == tcp::State::SynReceived
            || tiene_conexion(sockets, e.handle)
        );
        e.pending.len() + e.half_open.len() + usize::from(active) >= e.backlog
    }

    /// Ejecutar con el candado de red tomado, antes de admitir el próximo
    /// paquete. Un SYN consume un hijo, no el descriptor del listener.
    pub fn advance_listeners(&mut self, sockets: &mut smoltcp::iface::SocketSet<'static>, configured: bool) {
        for slot in 0..self.entries.len() {
            if self.entries[slot].as_ref().is_some_and(|e| e.loop_listener && !e.closed) {
                self.advance_listener(sockets, slot, configured);
            }
        }
    }

    pub fn advance_listener(&mut self, sockets: &mut smoltcp::iface::SocketSet<'static>, slot: usize, configured: bool) {
        let now = pit::uptime_ms();
        // Los hijos establecidos se encolan en el orden de finalización del
        // handshake; un SYN que no termina nunca no bloquea a los demás.
        let mut i = 0;
        while i < self.entries[slot].as_ref().unwrap().half_open.len() {
            let (child, deadline) = self.entries[slot].as_ref().unwrap().half_open[i];
            let state = sockets.get::<tcp::Socket>(self.entries[child].as_ref().unwrap().handle).state();
            if state == tcp::State::SynReceived && now < deadline {
                i += 1;
                continue;
            }
            self.entries[slot].as_mut().unwrap().half_open.remove(i);
            let handle = self.entries[child].as_ref().unwrap().handle;
            if tiene_conexion(sockets, handle) {
                self.entries[slot].as_mut().unwrap().pending.push_back(child);
            } else {
                self.discard_pending(sockets, child);
            }
        }
        // Un RST de un cliente externo que aún no tiene fd no debe llenar
        // permanentemente el backlog. CloseWait conserva la petición.
        let mut i = 0;
        while i < self.entries[slot].as_ref().unwrap().pending.len() {
            let child = self.entries[slot].as_ref().unwrap().pending[i];
            let e = self.entries[child].as_ref().unwrap();
            if e.loopback || tiene_conexion(sockets, e.handle) {
                i += 1;
            } else {
                self.entries[slot].as_mut().unwrap().pending.remove(i);
                self.discard_pending(sockets, child);
            }
        }
        let e = self.entries[slot].as_ref().unwrap();
        if e.solo_local || !configured {
            return;
        }
        let state = sockets.get::<tcp::Socket>(e.handle).state();
        let occupied = e.pending.len() + e.half_open.len();
        if state == tcp::State::SynReceived || tiene_conexion(sockets, e.handle) {
            if occupied < e.backlog {
                if let Ok(child) = ceder_establecida(self, sockets, slot) {
                    let listener = self.entries[slot].as_mut().unwrap();
                    if state == tcp::State::SynReceived {
                        listener.half_open.push((child, now.saturating_add(SYN_TIMEOUT_MS)));
                    } else {
                        listener.pending.push_back(child);
                    }
                }
            }
        }
        let owner = self.entries[slot].as_ref().unwrap().contenedor;
        let free_slot = self.can_allocate(owner, 1);
        let e = self.entries[slot].as_mut().unwrap();
        let state = sockets.get::<tcp::Socket>(e.handle).state();
        if e.pending.len() + e.half_open.len() >= e.backlog || e.half_open.len() >= MAX_HALF_OPEN || !free_slot {
            // No aceptar otro SYN si no hay recursos para su hijo.
            if state == tcp::State::Listen {
                sockets.get_mut::<tcp::Socket>(e.handle).abort();
            }
        } else if matches!(state, tcp::State::Closed | tcp::State::TimeWait) {
            if state == tcp::State::TimeWait {
                sockets.get_mut::<tcp::Socket>(e.handle).abort();
            }
            let _ = listen_start(sockets, e);
        }
    }

    /// Quita los sockets ya drenados. Se llama desde `net::poll`.
    pub fn purgar_cerrados(&mut self, sockets: &mut smoltcp::iface::SocketSet<'static>) {
        let ahora = pit::uptime_ms();
        self.cerrando.retain(|entry| {
            let (handle,plazo)=(entry.0,entry.1);
            let s = sockets.get::<tcp::Socket>(handle);
            // `Closed`/`TimeWait` = el otro extremo ya asintió lo que había.
            let terminado = matches!(s.state(), tcp::State::Closed | tcp::State::TimeWait);
            if terminado || ahora >= plazo {
                // Retain the charge until the real socket is removed.
                sockets.remove(handle);
                return false;
            }
            true
        });
    }

    /// Slot en escucha sobre `port` **dentro del contenedor dado**, si
    /// existe (socker C3). Compiten los de smoltcp y los de bucle local: dos
    /// contenedores pueden escuchar el mismo puerto en su 127.0.0.1, pero
    /// hacia la NIC sigue habiendo un solo socket de escucha por puerto, así
    /// que el segundo `listen` externo lo notará en smoltcp (ver `tcp_listen`).
    pub fn find_listener(&self, port: u16, contenedor: u64) -> Option<usize> {
        self.entries.iter().enumerate().find_map(|(i, e)| {
            let e = e.as_ref()?;
            if e.role == TcpRole::Listening
                && e.port == port
                && e.contenedor == contenedor
                && !e.closed
            {
                Some(i)
            } else {
                None
            }
        })
    }

    /// Listener que escucha en `ip:puerto` (C5/C6): un `listen` con IP
    /// propia guarda esa IP en `bind_ip`, así que el destino por dirección
    /// encuentra a su dueño sin depender del id de contenedor guardado en
    /// la tabla de alias (que un relanzamiento posterior reemplazaría).
    /// En la IP del host también se admite su listener en 0.0.0.0.
    pub fn find_listener_ip(
        &self,
        ip: [u8; 4],
        port: u16,
        es_host: bool,
    ) -> Option<(usize, u64)> {
        let mut respaldo: Option<(usize, u64)> = None;
        for (i, e) in self.entries.iter().enumerate() {
            let Some(e) = e.as_ref() else { continue };
            if !e.loop_listener || e.closed || e.solo_local {
                continue;
            }
            // El puerto externo: el de dentro, o el publicado (C7).
            if e.puerto_externo() != port {
                continue;
            }
            if e.bind_ip == ip {
                return Some((i, e.contenedor));
            }
            if es_host && e.contenedor == 0 && e.bind_ip == [0; 4] && respaldo.is_none() {
                respaldo = Some((i, e.contenedor));
            }
        }
        respaldo
    }

    /// Listener de la subred propia de `ip` en el puerto de **dentro** (C7),
    /// aunque además esté publicado en la IP del host. Así un contenedor
    /// alcanza a su servidor por su dirección sin que importe que el `socker
    /// run` de ahora tenga otro id de contenedor que el de antes.
    pub fn find_listener_red(&self, ip: [u8; 4], port: u16) -> Option<(usize, u64)> {
        self.entries.iter().enumerate().find_map(|(i, e)| {
            let e = e.as_ref()?;
            (e.loop_listener && !e.closed && e.red_ip == ip && e.port == port)
                .then_some((i, e.contenedor))
        })
    }
}

/// Entrega al usuario una conexión **externa** ya establecida sobre el socket
/// del listener, y deja el listener escuchando otra vez.
///
/// Hasta 2026-09-23 esto no existía: `tcp_listen` marcaba todo listener como
/// `loop_listener` y `accept` sólo miraba pares de loopback, así que un
/// servidor de userspace era inalcanzable desde fuera del guest —el SYN
/// llegaba, smoltcp lo establecía y nadie lo recogía nunca—. El eco y SSH no
/// lo delataban porque son servidores del kernel, no de userspace.
///
/// El socket establecido **se cede** al slot nuevo y el listener recibe uno
/// recién creado: sin eso, la primera petición dejaría el puerto sin escucha y
/// la segunda moriría, que con HTTP es siempre.
pub fn ceder_establecida(
    table: &mut TcpTable,
    sockets: &mut smoltcp::iface::SocketSet<'static>,
    listener_slot: usize,
) -> Result<usize, i64> {
    let (handle, port, contenedor) = {
        let e = table
            .entries
            .get(listener_slot)
            .and_then(|e| e.as_ref())
            .ok_or(-soso_abi::EBADF)?;
        (e.handle, e.port, e.contenedor)
    };
    if !table.can_allocate(contenedor, 1) { return Err(-soso_abi::EMFILE); }
    let nuevo = table
        .entries
        .iter()
        .position(|e| e.is_none())
        .ok_or(-soso_abi::EMFILE)?;
    let (remote, estado) = {
        let s = sockets.get::<tcp::Socket>(handle);
        (s.remote_endpoint(), s.state())
    };

    // Trasladar el socket conserva tanto el handshake como los buffers.
    // El relevo se arma sólo cuando el backlog tiene sitio.
    let (replacement,charge)=nuevo_socket(false,contenedor)?;
    let relevo = sockets.add(replacement);
    let buffer_charge=core::mem::replace(&mut table.entries[listener_slot].as_mut().unwrap().buffer_charge,charge);

    primera_referencia(nuevo);
    table.entries[nuevo] = Some(UserTcp {
        handle,
        role: TcpRole::Connected,
        port,
        bind_ip: [0; 4],
        puerto_ext: 0,
        red_ip: [0; 4],
        solo_local: false,
        // Hereda el contenedor del listener (es su misma escucha).
        contenedor,
        remote,
        closed: false,
        connect_started: false,
        ultimo_estado: estado,
        loopback: false,
        loop_pair: None,
        loop_side: super::loopback::LoopSide::Client,
        loop_listener: false,
        pending: VecDeque::new(),
            backlog: DEFAULT_BACKLOG,
            large_buffers: false,
        buffer_charge,
        half_open: Vec::new(),
    });

    if let Some(l) = table.entries[listener_slot].as_mut() {
        l.handle = relevo;
        // `poll_entry` pasa un listener a `Connected` en cuanto su socket se
        // establece; al cederlo hay que devolverlo a `Listening` o dejaría de
        // rearmar la escucha.
        l.role = TcpRole::Listening;
        l.ultimo_estado = tcp::State::Closed;
        // advance_listener rearma el relevo si queda capacidad.
    }
    Ok(nuevo)
}

pub fn listen_start(
    sockets: &mut smoltcp::iface::SocketSet<'static>,
    entry: &mut UserTcp,
) -> Result<(), ()> {
    let s = sockets.get_mut::<tcp::Socket>(entry.handle);
    if !s.is_open() {
        s.listen(endpoint_escucha(entry)).map_err(|_| ())?;
    }
    Ok(())
}

/// Endpoint de escucha de una entrada: su `bind_ip` (C5, o la del host en un
/// puerto publicado de C7) y el puerto externo (`puerto_ext`, C7), que sin
/// publicar es el propio `port`.
fn endpoint_escucha(entry: &UserTcp) -> IpListenEndpoint {
    let puerto = entry.puerto_externo();
    if entry.bind_ip == [0; 4] {
        IpListenEndpoint::from(puerto)
    } else {
        IpListenEndpoint::from((IpAddress::Ipv4(Ipv4Address::from(entry.bind_ip)), puerto))
    }
}

/// Reexporta los estados de smoltcp para que `net::mod` no tenga que importar
/// el crate entero sólo para nombrarlos.
pub use smoltcp::socket::tcp::State as EstadoSmoltcp;

/// ¿Hay una conexión entrante que entregar al usuario en este listener?
///
/// **No basta con `Established`.** Un cliente que manda su petición y cierra
/// —un sondeo con plazo corto, `curl` con `--max-time`, cualquier cosa detrás
/// de slirp— deja el socket en `CloseWait` antes de que el `accept` del
/// proceso llegue a mirarlo, y con la condición estrecha la conexión se perdía
/// **y** el listener se quedaba clavado en `CloseWait`: la primera petición
/// mataba el puerto para siempre. La petición ya está en el búfer de
/// recepción; se puede leer y contestar igual.
pub fn tiene_conexion(sockets: &smoltcp::iface::SocketSet<'static>, handle: SocketHandle) -> bool {
    matches!(
        sockets.get::<tcp::Socket>(handle).state(),
        tcp::State::Established
            | tcp::State::CloseWait
            | tcp::State::FinWait1
            | tcp::State::FinWait2
            | tcp::State::Closing
            | tcp::State::LastAck
    )
}

pub fn try_read_loopback(
    entry: &UserTcp,
    space: &crate::task::addrspace::AddrSpace,
    buf: u64,
    len: u64,
) -> Result<u64, i64> {
    if entry.role != TcpRole::Connected {
        return Err(-soso_abi::ENOTCONN);
    }
    let pair = entry.loop_pair.ok_or(-soso_abi::ENOTCONN)?;
    super::loopback::try_read(pair, entry.loop_side, space, buf, len)
}

pub fn try_write_loopback(
    entry: &UserTcp,
    space: &crate::task::addrspace::AddrSpace,
    buf: u64,
    len: u64,
) -> Result<u64, i64> {
    if entry.role != TcpRole::Connected {
        return Err(-soso_abi::ENOTCONN);
    }
    let pair = entry.loop_pair.ok_or(-soso_abi::ENOTCONN)?;
    super::loopback::try_write(pair, entry.loop_side, space, buf, len)
}

pub fn try_read(
    sockets: &mut smoltcp::iface::SocketSet<'static>,
    handle: SocketHandle,
    role: TcpRole,
    space: &crate::task::addrspace::AddrSpace,
    buf: u64,
    len: u64,
) -> Result<u64, i64> {
    if role != TcpRole::Connected {
        return Err(-soso_abi::ENOTCONN);
    }
    let s = sockets.get_mut::<tcp::Socket>(handle);
    if !s.can_recv() {
        if matches!(s.state(), tcp::State::CloseWait | tcp::State::Closed) {
            return Ok(0);
        }
        return Ok(0);
    }
    let dst_len = len as usize;
    if dst_len == 0 {
        return Ok(0);
    }
    // Todo lo que quepa en una llamada, no 4 KiB: con 4 KiB una ventana de
    // 64 KiB costaba 16 syscalls, cada una con el candado de la red.
    let mut tmp = [0u8; 4096];
    let mut hecho = 0usize;
    while hecho < dst_len {
        let chunk = (dst_len - hecho).min(tmp.len());
        let n = s.recv_slice(&mut tmp[..chunk]).unwrap_or(0);
        if n == 0 {
            break;
        }
        if let Err(e) = crate::task::uaccess::copy_to_space(space, buf + hecho as u64, &tmp[..n]) {
            // Lo ya sacado del socket se ha copiado; si no hay nada, el error.
            if hecho == 0 {
                return Err(e);
            }
            break;
        }
        hecho += n;
    }
    Ok(hecho as u64)
}

pub fn try_write(
    sockets: &mut smoltcp::iface::SocketSet<'static>,
    handle: SocketHandle,
    role: TcpRole,
    space: &crate::task::addrspace::AddrSpace,
    buf: u64,
    len: u64,
) -> Result<u64, i64> {
    if role != TcpRole::Connected {
        return Err(-soso_abi::ENOTCONN);
    }
    let s = sockets.get_mut::<tcp::Socket>(handle);
    if !s.can_send() {
        return Ok(0);
    }
    let src_len = len as usize;
    if src_len == 0 {
        return Ok(0);
    }
    let mut tmp = [0u8; 4096];
    let mut hecho = 0usize;
    while hecho < src_len && s.can_send() {
        let chunk = (src_len - hecho).min(tmp.len()).min(s.send_capacity() - s.send_queue());
        if chunk == 0 {
            break;
        }
        if let Err(e) = crate::task::uaccess::copy_from_space(space, buf + hecho as u64, &mut tmp[..chunk]) {
            if hecho == 0 {
                return Err(e);
            }
            break;
        }
        let n = s.send_slice(&tmp[..chunk]).unwrap_or(0);
        hecho += n;
        if n < chunk {
            break;
        }
    }
    Ok(hecho as u64)
}

/// Socket TCP para una conexión hacia fuera (o su listener).
fn socket_with_buffers(rx:usize,tx:usize,owner:u64)
    ->Result<(tcp::Socket<'static>,super::memory::Charge),i64>{
    fn buffer(size: usize) -> Result<Vec<u8>, i64> {
        let mut data = Vec::new();
        data.try_reserve_exact(size).map_err(|_| -soso_abi::ENOMEM)?;
        data.resize(size, 0);
        Ok(data)
    }
    let mut charge=super::memory::Charge::new(owner,rx.checked_add(tx).ok_or(-soso_abi::ENOMEM)?).map_err(|e|e.code())?;
    let rx=buffer(rx)?;let tx=buffer(tx)?;
    let bytes=rx.capacity().checked_add(tx.capacity()).ok_or(-soso_abi::ENOMEM)?;
    charge.cover(bytes).map_err(|e|e.code())?;
    Ok((tcp::Socket::new(tcp::SocketBuffer::new(rx),tcp::SocketBuffer::new(tx)),charge))
}
fn nuevo_socket(large:bool,owner:u64)->Result<(tcp::Socket<'static>,super::memory::Charge),i64>{
    let (rx,tx)=if large{(TCP_BUF_RX,TCP_BUF_TX)}else{(TCP_SERVER_RX,TCP_SERVER_TX)};
    socket_with_buffers(rx,tx,owner)
}

pub fn poll_entry(
    iface: &mut Interface,
    sockets: &mut smoltcp::iface::SocketSet<'static>,
    slot: usize,
    entry: &mut UserTcp,
    configured: bool,
) {
    if entry.closed || entry.loopback || entry.solo_local {
        return;
    }
    if !configured {
        return;
    }
    match entry.role {
        TcpRole::Listening => {
            let s = sockets.get_mut::<tcp::Socket>(entry.handle);
            if entry.puerto_ext != 0 {
                let Some(smoltcp::wire::IpCidr::Ipv4(cidr)) = iface.ip_addrs().first().copied() else {
                    return;
                };
                let ip = cidr.address().octets();
                if entry.bind_ip != ip {
                    if s.state() == tcp::State::Listen {
                        s.abort();
                    }
                    entry.bind_ip = ip;
                }
            }
            // El listener nunca cambia de rol: el hijo conserva el socket.
            // advance_listener se ocupa de la cola y del rearme.
            entry.ultimo_estado = s.state();
        }
        TcpRole::Connecting => {
            if !entry.connect_started {
                if let Some(remote) = entry.remote {
                    let local_port = puerto_efimero();
                    let local_ip = iface
                        .ip_addrs()
                        .iter()
                        .find_map(|cidr| match cidr.address() {
                            IpAddress::Ipv4(v4) => Some(v4),
                        })
                        .unwrap_or(Ipv4Address::UNSPECIFIED);
                    let local = IpListenEndpoint::from((
                        IpAddress::Ipv4(local_ip),
                        local_port,
                    ));
                    let s = sockets.get_mut::<tcp::Socket>(entry.handle);
                    let cx = iface.context();
                    // Un `connect` que el propio smoltcp rechaza sí se dice: no
                    // hay otra forma de enterarse desde fuera.
                    match s.connect(cx, remote, local) {
                        Ok(()) => entry.connect_started = true,
                        Err(e) => crate::klogln!("tcp: connect rechazado ({e:?}) slot {slot}"),
                    }
                }
            } else {
                let s = sockets.get::<tcp::Socket>(entry.handle);
                let estado = s.state();
                entry.ultimo_estado = estado;
                if estado == tcp::State::Established {
                    entry.role = TcpRole::Connected;
                } else if matches!(estado, tcp::State::Closed | tcp::State::TimeWait) {
                    entry.closed = true;
                }
            }
        }
        TcpRole::Connected => {
            let s = sockets.get_mut::<tcp::Socket>(entry.handle);
            // **No** se cierra por estar en `CloseWait`. El medio cierre del
            // cliente (`shutdown(Write)` tras mandar la petición) es corriente
            // en HTTP y sólo dice «no mando más», no «no quiero respuesta».
            // Cerrando aquí, la aplicación escribía su respuesta sobre un
            // socket ya cerrado y el cliente recibía cero bytes: era el
            // «empty reply from server» del servidor del guest. El socket lo
            // cierra su dueño, y `free` lo drena.
            if matches!(s.state(), tcp::State::Closed | tcp::State::TimeWait) {
                entry.closed = true;
            }
        }
    }
}

pub fn endpoint_from_abi(addr: &soso_abi::SockAddr) -> IpEndpoint {
    IpEndpoint::new(
        IpAddress::Ipv4(Ipv4Address::new(
            addr.addr[0],
            addr.addr[1],
            addr.addr[2],
            addr.addr[3],
        )),
        addr.port,
    )
}

pub fn fallback_addr_from_mac(mac: [u8; 6]) -> Ipv4Address {
    let last = mac[5];
    if last == 0x15 {
        Ipv4Address::new(10, 0, 2, 15)
    } else {
        Ipv4Address::new(10, 0, 2, last)
    }
}

#[allow(dead_code)]
pub fn uptime_ms() -> u64 {
    pit::uptime_ms()
}
