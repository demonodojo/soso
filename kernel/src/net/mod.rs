//! Pila de red: smoltcp sobre e1000e, virtio-net, rtl8169 o WiFi Intel (AX211/AX200).
//! DHCP al arrancar en backends cableados; en WiFi sólo tras asociación.
//! Fallback 10.0.2.x únicamente en QEMU (virtio/e1000e).

pub(crate) mod device;
pub mod dns;
mod loopback;
mod ping;
pub mod ssh;
mod tcp_user;
mod memory;
pub(crate) use memory::reserved_pages as reserved_buffer_pages;
pub(crate) use memory::Refusal;
#[cfg(feature="v12-test-root")]
pub(crate) fn buffer_budget_diagnostic()->Result<(),&'static str>{
    memory::diagnostic()?;
    loopback::budget_diagnostic()
}
mod udp_user;
#[cfg(feature = "lxdde")]
pub mod wifi_wpa;

use crate::arch::pit;
use crate::{klogln, println};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use device::NicDev;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::socket::{dhcpv4, tcp};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{DhcpRepr, EthernetAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address, Ipv4Cidr};
use soso_red_core::RedEstatica;
use spin::{Mutex, Once};

#[cfg(feature = "drv-e1000e")]
use crate::drivers::e1000e;
#[cfg(feature = "drv-e1000e")]
use device::E1000Dev;
#[cfg(feature = "drv-rtl8169")]
use crate::drivers::rtl8169;
#[cfg(feature = "drv-virtio-net")]
use crate::drivers::virtio_net;

pub const ECHO_PORT: u16 = 7;
const ECHO_SOCKETS: usize = 4;
const DHCP_TIMEOUT: Duration = Duration::from_secs(8);
const FALLBACK_GW: Ipv4Address = Ipv4Address::new(10, 0, 2, 2);

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackendKind {
    Wired,
    Wifi,
    /// Sin NIC: la pila existe sólo para el loopback de usuario.
    Ninguno,
}

/// MAC administrada localmente para la pila sin NIC. Nunca sale a un cable.
const MAC_SIN_NIC: [u8; 6] = [0x02, 0x50, 0x53, 0x4f, 0x53, 0x4f];

struct NetStack {
    iface: Interface,
    sockets: SocketSet<'static>,
    echo: Vec<SocketHandle>,
    ssh: Vec<SocketHandle>,
    /// `None` sólo con dirección fija: un socket DHCP vivo seguiría mandando
    /// DISCOVER (ver [`parar_dhcp`]).
    dhcp: Option<SocketHandle>,
    configured: bool,
    dhcp_enabled: bool,
    dhcp_started: Instant,
    dev: NicDev,
    mac: [u8; 6],
    backend: BackendKind,
    /// Dirección de `/etc/red.conf`. `None` es DHCP.
    estatica: Option<RedEstatica>,
    /// El usuario eligió WiFi con `wifi connect`: el cable con enlace no la
    /// sustituye hasta `ip medio auto` o hasta que la WiFi caiga.
    pref_wifi: bool,
    /// Servidores DNS que anunció el DHCP. Sin esto había que adivinarlos, y
    /// lo que se adivinaba era el de QEMU.
    ///
    /// Array fijo, **no** un `Vec`: esto se rellena desde `poll_dhcp`, que
    /// corre también desde el tick del temporizador —o sea, desde una
    /// interrupción—. Reservar memoria ahí dentro puede pillar al asignador a
    /// medias y dejar su lista de bloques corrupta; se paga mucho después, con
    /// un page fault dentro de `talc` que no se parece en nada a su causa.
    dns: [Option<smoltcp::wire::Ipv4Address>; 3],
    /// Fin de lease según la última concesión DHCP (opción 51).
    dhcp_expires_at: Option<Instant>,
    /// Dirección QEMU 10.0.2.x por timeout DHCP; no confundir con un lease real.
    respaldo: bool,
    user_tcp: tcp_user::TcpTable,
    user_udp: udp_user::UdpTable,
    redes_contenedor: Vec<RedContenedor>,
}

/// Cada semilla registra su pertenencia. Los descendientes comparten
/// la referencia fuerte, y la red sólo observa si sigue viva.
struct RedContenedor {
    servicio: String,
    redes: Vec<String>,
    ip: [u8; 4],
    nombre: String,
    propio: bool,
    semilla: u64,
    vida: alloc::sync::Weak<()>,
}

static mut DHCP_RX_BUF: [u8; 1500] = [0u8; 1500];

fn dhcp_rx_slice() -> &'static mut [u8] {
    // SAFETY: un solo socket DHCP usa este búfer; `preparar_socket_dhcp` no
    // mantiene referencias cruzadas entre sockets distintos.
    unsafe {
        core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(DHCP_RX_BUF).cast(), 1500)
    }
}

fn preparar_socket_dhcp(s: &mut dhcpv4::Socket) {
    s.set_receive_packet_buffer(dhcp_rx_slice());
}

fn nuevo_socket_dhcp() -> dhcpv4::Socket<'static> {
    let mut s = dhcpv4::Socket::new();
    preparar_socket_dhcp(&mut s);
    s
}

use crate::arch::percpu::{TrackedMutex, LOCK_NET};
static NET: Once<TrackedMutex<NetStack>> = Once::new();
static LOCK_PERDIDO: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// `/etc/red.conf` tal como estaba al arrancar. Se lee una vez en [`init`]: la
/// pila se monta (y se rehace al aparecer una NIC) desde `poll`, que corre en
/// el tick y no toca ficheros.
static ESTATICA_ARRANQUE: Once<Option<RedEstatica>> = Once::new();

/// Lee `/etc/red.conf`. Ausente o `modo=dhcp` es DHCP; un fichero que no vale
/// se cuenta y se trata como DHCP, para no dejar la máquina sin red por un
/// error de tecleo.
fn leer_red_conf() -> Option<RedEstatica> {
    let ino = crate::vfs::resolve(soso_red_core::RED_CONF).ok()?;
    let datos = crate::vfs::read_file(ino).ok()?;
    let texto = core::str::from_utf8(&datos).unwrap_or("");
    match soso_red_core::parsear_red_conf(texto) {
        Ok(estatica) => estatica,
        Err(e) => {
            klogln!("net: {} no vale ({}); uso DHCP", soso_red_core::RED_CONF, e.texto());
            None
        }
    }
}

fn guardar_red_conf(texto: &str) -> bool {
    if crate::fs::FS.get().is_none() {
        return false;
    }
    let Ok(etc) = crate::vfs::resolve("/etc") else {
        return false;
    };
    crate::vfs::create_file(etc, "red.conf", texto.as_bytes(), crate::time::wall_secs()).is_ok()
}

fn now() -> Instant {
    Instant::from_millis(pit::uptime_ms() as i64)
}

/// Ethernet nativa o lxdde presente, con o sin enlace, y el nombre para el log.
/// Sin virtio: ése sólo existe en QEMU, donde no compite con ningún WiFi.
/// Es muda; quien elige la NIC es quien lo cuenta.
fn sondear_cable_nativo() -> Option<([u8; 6], NicDev, &'static str)> {
    #[cfg(feature = "lxdde")]
    if crate::lxdde::e1000e_present() {
        let mac = crate::lxdde::e1000e_mac()?;
        return Some((mac, NicDev::LxE1000e(device::LxE1000Dev), "lx-e1000e"));
    }
    #[cfg(feature = "drv-e1000e")]
    if e1000e::present() {
        let mac = e1000e::mac()?;
        return Some((mac, NicDev::E1000e(E1000Dev), "e1000e"));
    }
    #[cfg(feature = "drv-rtl8169")]
    if rtl8169::present() {
        let mac = rtl8169::mac()?;
        return Some((mac, NicDev::Rtl8169(device::Rtl8169Dev), "rtl8169"));
    }
    None
}

/// MAC de la WiFi viva; con `asociada`, sólo si además está asociada.
#[cfg(feature = "lxdde")]
fn sondear_wifi(asociada: bool) -> Option<[u8; 6]> {
    if crate::lxdde::wifi_present()
        && crate::lxdde::wifi_alive()
        && (!asociada || crate::lxdde::wifi_connected())
    {
        crate::lxdde::wifi_mac()
    } else {
        None
    }
}

#[cfg(not(feature = "lxdde"))]
fn sondear_wifi(_asociada: bool) -> Option<[u8; 6]> {
    None
}

fn backend_wifi(mac: [u8; 6]) -> Option<([u8; 6], NicDev, BackendKind)> {
    #[cfg(feature = "lxdde")]
    {
        klogln!("net: backend lx-wifi (Intel AX211/AX200)");
        Some((mac, NicDev::LxWifi(device::LxWifiDev), BackendKind::Wifi))
    }
    #[cfg(not(feature = "lxdde"))]
    {
        let _ = mac;
        None
    }
}

/// Orden: cable con enlace, WiFi asociada, cable sin enlace (el DHCP arranca
/// al subirlo), WiFi viva y virtio. El cable con enlace gana a una WiFi que
/// ya está asociada; la WiFi sólo gana por elección explícita
/// (`NetStack::pref_wifi`), que no existe todavía cuando se monta la pila.
fn net_backend() -> Option<([u8; 6], NicDev, BackendKind)> {
    let cable = sondear_cable_nativo();
    let cable_con_enlace = cable.as_ref().is_some_and(|(_, dev, _)| dev.carrier());
    if !cable_con_enlace {
        if let Some(mac) = sondear_wifi(true) {
            return backend_wifi(mac);
        }
    }
    if let Some((mac, dev, nombre)) = cable {
        klogln!("net: backend {nombre}");
        return Some((mac, dev, BackendKind::Wired));
    }
    if let Some(mac) = sondear_wifi(false) {
        return backend_wifi(mac);
    }
    #[cfg(feature = "drv-virtio-net")]
    if let Some(mac) = virtio_net::init() {
        klogln!("net: backend virtio-net");
        return Some((mac, NicDev::Virtio(device::SmolDev), BackendKind::Wired));
    }
    None
}

fn random_seed() -> Option<u64> {
    crate::entropy::word().ok()
}

/// Registra el alias (C5) o la subred virtual (C7) de una semilla.
// A duplicate service alias is allowed only for distinct canonical Compose
// replicas of the same project and identical private-network membership.
// The host already has ContainerAdmin authority to register these identities;
// arbitrary duplicate aliases remain rejected.
fn indice_alias_compose(nombre: &str, proyecto: &str, servicio: &str) -> Option<u32> {
    if servicio.is_empty() || proyecto.is_empty() { return None; }
    let resto = nombre.strip_prefix(proyecto)?.strip_prefix('-')?.strip_prefix(servicio)?;
    if resto.is_empty() { return Some(1); }
    let n = resto.strip_prefix('-')?;
    if n.starts_with('0') || !n.bytes().all(|b| b.is_ascii_digit()) { return None; }
    let n = n.parse::<u32>().ok()?;
    (2..=64).contains(&n).then_some(n)
}

fn replicas_mismo_servicio(red: &RedContenedor, nombre: &str, propio: bool, servicio: &str, redes: &[String]) -> bool {
    if !propio || !red.propio || servicio != red.servicio || redes.is_empty()
        || redes.len() != red.redes.len() || !redes.iter().all(|r| red.redes.contains(r))
        || !red.redes.iter().all(|r| redes.contains(r)) {
        return false;
    }
    let Some((proyecto, _)) = redes[0].split_once(':') else { return false; };
    if !redes.iter().all(|r| r.split_once(':').is_some_and(|(p, _)| p == proyecto)) { return false; }
    matches!((indice_alias_compose(&red.nombre, proyecto, servicio), indice_alias_compose(nombre, proyecto, servicio)), (Some(a), Some(b)) if a != b)
}

static TURNO_DNS_COMPOSE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

pub fn registrar_red_contenedor(
    ip: [u8; 4],
    semilla: u64,
    nombre: &str,
    propio: bool,
    vida: &alloc::sync::Arc<()>,
    servicio: &str,
    redes: &[String],
) -> Result<(), i64> {
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    let mut n = net.lock();
    retirar_redes_extintas(&mut n);
    for red in &n.redes_contenedor {
        let misma_ip = red.ip == ip;
        let mismo_nombre = !nombre.is_empty() && red.nombre == nombre;
        let misma_red = misma_ip && red.nombre == nombre && red.propio == propio;
        let alias_repetido = red.servicio == servicio && redes.iter().any(|r| red.redes.contains(r));
        if (alias_repetido && !replicas_mismo_servicio(red, nombre, propio, servicio, redes))
            || (misma_ip || mismo_nombre) && (!misma_red || !red.redes.is_empty() || !redes.is_empty()) {
            return Err(-soso_abi::EADDRINUSE);
        }
    }
    n.redes_contenedor.push(RedContenedor {
        servicio: String::from(servicio),
        redes: redes.to_vec(),
        ip,
        nombre: String::from(nombre),
        propio,
        semilla,
        vida: alloc::sync::Arc::downgrade(vida),
    });
    if !propio {
        aplicar_alias_contenedores(&mut n);
    }
    Ok(())
}

// C15: TCP, UDP y DNS consultan la misma pertenencia, identificada por la
// semilla del emisor. El puerto publicado se alcanza por la IP del host.
fn visible(redes: &[RedContenedor], origen: u64, destino: &RedContenedor) -> bool {
    destino.redes.is_empty() || redes.iter().any(|r| r.semilla == origen
        && r.redes.iter().any(|nombre| destino.redes.contains(nombre)))
}

fn ip_de_nombre_contenedor(nombre: &str, origen: u64) -> Result<Option<[u8; 4]>, i64> {
    let Some(net) = NET.get() else { return Ok(None) };
    let mut n = net.lock();
    retirar_redes_extintas(&mut n);
    let mut oculto = false;
    // Un alias de la red local tiene prioridad sobre los nombres globales.
    for alias in [true, false] {
        for red in &n.redes_contenedor {
            if nombre == if alias { &red.servicio } else { &red.nombre } {
                if visible(&n.redes_contenedor, origen, red) {
                    if !alias { return Ok(Some(red.ip)); }
                    // Select only visible replicas in the first matching
                    // service group. Never mix projects, even if a trusted
                    // host has attached one caller to several projects.
                    let candidatos = || n.redes_contenedor.iter().filter(|otro| {
                        visible(&n.redes_contenedor, origen, otro)
                            && (otro.semilla == red.semilla
                                || replicas_mismo_servicio(red, &otro.nombre, otro.propio, &otro.servicio, &otro.redes))
                    });
                    let cantidad = candidatos().count();
                    if cantidad <= 1 { return Ok(Some(red.ip)); }
                    let turno = TURNO_DNS_COMPOSE.fetch_add(1, core::sync::atomic::Ordering::Relaxed) % cantidad;
                    return Ok(candidatos().nth(turno).map(|r| r.ip));
                }
                oculto = true;
            }
        }
    }
    // No remitir nombres privados conocidos al resolver externo.
    if oculto { Err(-soso_abi::ENOENT) } else { Ok(None) }
}

/// Dirección de la subred virtual que le toca a un contenedor (C7), derivada
/// del pid de su semilla: `10.<pid alto>.<pid medio>.<x>/30`, con `.2` para
/// el contenedor y `.1` para la puerta (el host). Los tres octetos que llevan
/// el pid escalonados 14/6/4 bits hacen la asignación inyectiva para pids por
/// debajo de 4 M. Se usa si el cliente no envía una dirección. El registro
/// comprueba colisiones y mantiene esta dirección fuera de la interfaz.
pub fn ip_de_red(pid: u64) -> [u8; 4] {
    [
        10,
        ((pid >> 14) & 0xff) as u8,
        ((pid >> 6) & 0xff) as u8,
        ((((pid & 0x0f) as u8) << 2) | 2),
    ]
}

/// Puerta de la subred de un contenedor (C7): dentro de su mismo /30.
pub fn gw_de_red(ip: [u8; 4]) -> [u8; 4] {
    [ip[0], ip[1], ip[2], (ip[3] & 0xfc) | 1]
}

/// Quedan como máximo el IPv4 principal y los alias de redes vivas.
fn retirar_redes_extintas(n: &mut NetStack) {
    let anteriores = n.redes_contenedor.len();
    n.redes_contenedor.retain(|red| red.vida.strong_count() > 0);
    if n.redes_contenedor.len() == anteriores {
        return;
    }
    let principal = ipv4_en_iface(&n.iface);
    let redes = &n.redes_contenedor;
    n.iface.update_ip_addrs(|addrs| addrs.retain(|cidr| {
        let IpCidr::Ipv4(v4) = *cidr;
        Some(v4) == principal || redes.iter().any(|red| {
            !red.propio && v4.address().octets() == red.ip
        })
    }));
    aplicar_alias_contenedores(n);
}

/// Aplica los alias de contenedor que quepan en la subred de ahora.
/// Si la interfaz aún no tiene IP, no hace nada: `poll` lo reintenta al
/// configurarse (la dirección del host puede llegar por DHCP después).
fn aplicar_alias_contenedores(n: &mut NetStack) {
    aplicar_alias_en(&mut n.iface, &n.redes_contenedor);
}

fn aplicar_alias_en(iface: &mut Interface, redes: &[RedContenedor]) {
    let Some(host) = ipv4_en_iface(iface) else { return };
    let prefijo = host.prefix_len();
    for red in redes.iter().filter(|red| !red.propio) {
        let ip = red.ip;
        let cidr = Ipv4Cidr::new(Ipv4Address::from(ip), prefijo);
        // La de host no se duplica: si coinciden, el contenedor comparte.
        if ip == host.address().octets() {
            continue;
        }
        let puesto = iface
            .ip_addrs()
            .iter()
            .any(|c| c.address() == IpAddress::Ipv4(Ipv4Address::from(ip)));
        if !puesto {
            iface.update_ip_addrs(|a| {
                let _ = a.push(IpCidr::Ipv4(cidr));
            });
        }
    }
}

/// Quita los alias de contenedor de la interfaz (al rehacerla o al
/// perder la IP): `set_ipv4_addr` ya limpia todo lo demás.
fn quitar_alias_contenedores(n: &mut NetStack) {
    let host = ipv4_en_iface(&n.iface).map(|c| c.address().octets()).unwrap_or([0; 4]);
    let conts: Vec<[u8; 4]> = n.redes_contenedor.iter().filter(|r| !r.propio).map(|r| r.ip).collect();
    for ip in conts {
        if ip == host {
            continue;
        }
        n.iface.update_ip_addrs(|a| {
            a.retain(|c| c.address() != IpAddress::Ipv4(Ipv4Address::from(ip)));
        });
    }
}

fn set_ipv4_addr(iface: &mut Interface, cidr: Ipv4Cidr) {
    iface.update_ip_addrs(|addrs| {
        addrs.clear();
        addrs.push(IpCidr::Ipv4(cidr)).unwrap();
    });
}

fn apply_static_fallback(iface: &mut Interface, mac: [u8; 6]) {
    let addr = tcp_user::fallback_addr_from_mac(mac);
    set_ipv4_addr(iface, Ipv4Cidr::new(addr, 24));
    iface.routes_mut().remove_default_ipv4_route();
    iface
        .routes_mut()
        .add_default_ipv4_route(FALLBACK_GW)
        .unwrap();
}

fn clear_ipv4_config(iface: &mut Interface) {
    // (los alias de contenedor se limpian en `quitar_alias_contenedores`,
    // que necesita `NetStack`, no sólo la interfaz)
    iface.update_ip_addrs(|addrs| addrs.clear());
    iface.routes_mut().remove_default_ipv4_route();
}

fn close_tcp_services(
    sockets: &mut SocketSet<'static>,
    echo: &[SocketHandle],
    ssh: &[SocketHandle],
) {
    for &h in echo {
        let s = sockets.get_mut::<tcp::Socket>(h);
        if s.is_open() {
            s.close();
        }
    }
    for &h in ssh {
        let s = sockets.get_mut::<tcp::Socket>(h);
        if s.is_open() {
            s.close();
        }
    }
}

fn attach_stack(mac: [u8; 6], mut dev: NicDev, backend: BackendKind, dhcp_now: bool) {
    let Some(seed) = random_seed() else {
        klogln!("net: no trusted entropy; refusing to attach network stack");
        return;
    };
    let mut config = Config::new(EthernetAddress(mac).into());
    config.random_seed = seed;
    let iface = Interface::new(config, &mut dev, now());
    informar_rafaga(&dev);

    let mut sockets = SocketSet::new(Vec::new());
    let dhcp = Some(sockets.add(nuevo_socket_dhcp()));
    let echo = (0..ECHO_SOCKETS)
        .map(|_| {
            sockets.add(tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; 8192]),
                tcp::SocketBuffer::new(vec![0; 8192]),
            ))
        })
        .collect();
    let ssh = (0..ssh::SSH_SESSIONS)
        .map(|_| {
            sockets.add(tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; 16384]),
                tcp::SocketBuffer::new(vec![0; 16384]),
            ))
        })
        .collect();

    if backend == BackendKind::Ninguno {
        println!("net: sin NIC — pila sólo para loopback (127.0.0.1)");
    } else {
        klogln!(
            "net: dhcp… (mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x})",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        );
    }
    if !ssh::init() { return; }
    let estatica = ESTATICA_ARRANQUE.get().copied().flatten();
    let dhcp_started = if dhcp_now { now() } else { Instant::from_millis(0) };
    NET.call_once(|| {
        TrackedMutex::new(NetStack {
            dns: [None; 3],
            iface,
            sockets,
            echo,
            ssh,
            dhcp,
            configured: false,
            dhcp_enabled: dhcp_now,
            dhcp_started,
            dev,
            mac,
            backend,
            estatica,
            pref_wifi: false,
            dhcp_expires_at: None,
            respaldo: false,
            user_tcp: tcp_user::TcpTable::new(),
            user_udp: udp_user::UdpTable::new(),
            redes_contenedor: Vec::new(),
        }, LOCK_NET)
    });
    // Sólo con enlace usable: una WiFi aún sin autorizar la recibirá en
    // `on_wifi_connected`, y sin NIC no hay a qué ponérsela.
    if let (Some(e), true, Some(net)) = (estatica, dhcp_now && backend != BackendKind::Ninguno, NET.get()) {
        aplicar_estatica(&mut net.lock(), e);
    }
}

fn dhcp_lease_expires(config: &dhcpv4::Config<'_>, now: Instant) -> Option<Instant> {
    let packet = config.packet.as_ref()?;
    let repr = DhcpRepr::parse(packet).ok()?;
    let secs = repr.lease_duration? as u64;
    Some(now + Duration::from_secs(secs))
}

fn dhcp_deconfig_motivo(now: Instant, expires_at: Option<Instant>) -> &'static str {
    match expires_at {
        Some(exp) if now >= exp => "lease expirado",
        Some(exp) if now + Duration::from_secs(30) >= exp => {
            "renovación fallida (cerca del fin de lease)"
        }
        Some(_) => "NAK o retirada del servidor",
        None => "configuración retirada",
    }
}

/// Reintento de sondeo mientras no hay pila: `poll()` entra aquí en cada vuelta
/// del bucle ocioso y del tick, y sondear el bus a esa cadencia no aporta nada.
const RESONDEO_MS: u64 = 1000;
static ULTIMO_SONDEO: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// ¿Hay ya una NIC de verdad detrás de la pila? (la pila de loopback no cuenta)
static NIC_REAL: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Intenta enganchar una NIC de verdad (WiFi ALIVE incluido).
/// Limitada en frecuencia: para forzar el intento, `attach_now()`.
pub fn try_attach() {
    if NIC_REAL.load(core::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let ahora = pit::uptime_ms();
    let ultimo = ULTIMO_SONDEO.load(core::sync::atomic::Ordering::Relaxed);
    if ultimo != 0 && ahora.saturating_sub(ultimo) < RESONDEO_MS {
        return;
    }
    ULTIMO_SONDEO.store(ahora.max(1), core::sync::atomic::Ordering::Relaxed);
    attach_now();
}

/// Sondeo inmediato, sin esperar al reintento (arranque y asociación WiFi).
///
/// Si no hay NIC monta igualmente la pila con backend `Ninguno`: el TCP de
/// usuario vive dentro de `NetStack`, así que sin ella `tcp_listen` falla y el
/// loopback —o sea, `ask`— no existe. Si más tarde aparece una NIC de verdad
/// (el WiFi que asocia tarde), se sustituye el dispositivo **en sitio**, sin
/// tirar los sockets: el askd que ya estaba escuchando sigue escuchando.
pub fn attach_now() {
    if NIC_REAL.load(core::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let Some((mac, dev, backend)) = net_backend() else {
        if NET.get().is_none() {
            attach_stack(MAC_SIN_NIC, NicDev::Ninguno, BackendKind::Ninguno, false);
        }
        return;
    };
    let dhcp_now = backend == BackendKind::Wired
        || (backend == BackendKind::Wifi && wifi_link_up());
    NIC_REAL.store(true, core::sync::atomic::Ordering::Relaxed);
    match NET.get() {
        None => attach_stack(mac, dev, backend, dhcp_now),
        Some(net) => sustituir_nic(net, mac, dev, backend, dhcp_now),
    }
}

/// Cambia el dispositivo de una pila ya montada (era `Ninguno`) por una NIC real.
fn sustituir_nic(
    net: &TrackedMutex<NetStack>,
    mac: [u8; 6],
    dev: NicDev,
    backend: BackendKind,
    dhcp_now: bool,
) {
    let mut n = net.lock();
    cambiar_dispositivo(&mut n, mac, dev, backend);
    n.configured = false;
    clear_ipv4_config(&mut n.iface);
    match n.estatica {
        Some(e) if dhcp_now => aplicar_estatica(&mut n, e),
        _ => {
            arrancar_dhcp(&mut n);
            n.dhcp_enabled = dhcp_now;
        }
    }
    klogln!(
        "net: NIC encontrada tras arrancar sin ella (mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x})",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    );
}

/// Pone otro dispositivo bajo la pila. La IP no se toca: quien lo llama la
/// reinicia con [`reiniciar_ip`] (o la suelta con [`soltar_ip`]).
fn cambiar_dispositivo(n: &mut NetStack, mac: [u8; 6], dev: NicDev, backend: BackendKind) {
    n.dev = dev;
    n.mac = mac;
    n.backend = backend;
    n.iface.set_hardware_addr(EthernetAddress(mac).into());
    // Lo rebajado por pérdidas era de la tarjeta anterior.
    device::RAFAGA_AJUSTADA.store(0, core::sync::atomic::Ordering::Relaxed);
    PERDIDAS_VISTAS.store(u64::MAX, core::sync::atomic::Ordering::Relaxed);
    // La ráfaga (y con ella la ventana TCP) es de la tarjeta nueva, no de la
    // que se montó al arrancar: sin esto, una pila montada sobre el WiFi
    // (ráfaga 1) seguía anunciando un segmento después de pasar al cable.
    rehacer_interfaz(n);
    NIC_REAL.store(true, core::sync::atomic::Ordering::Relaxed);
}

/// Segmento TCP sobre ethernet: 1514 − 14 − 20 − 20.
const MSS_ETH: usize = 1460;

/// Ventana TCP máxima que anunciaremos con esta ráfaga (0 = sin límite): la
/// recorta smoltcp a ráfaga × MSS, y el búfer del socket a 64 KiB.
/// Ventana TCP máxima que se anuncia. smoltcp recorta a `ráfaga × MSS` el
/// campo de 16 bits **ya escalado** (desplazado `log2(búfer) - 16`), así que el
/// recorte, si muerde, se multiplica por la escala.
fn ventana_max(rafaga: usize) -> usize {
    let tope = tcp_user::TCP_BUF_RX;
    let escala = (tope.trailing_zeros() as usize).saturating_sub(16);
    if rafaga == 0 { tope } else { ((rafaga * MSS_ETH).min(65535) << escala).min(tope) }
}

/// Deja en el registro (SOSOLOG en el USB) la ráfaga y la ventana de la
/// tarjeta en uso: una ventana de pocos KB explica una red lenta (2026-12-03:
/// 80 KB/s en QEMU con ráfaga 1).
fn informar_rafaga(dev: &NicDev) {
    use core::sync::atomic::Ordering::Relaxed;
    let efectiva = dev.rafaga_en_uso();
    let origen = if device::RAFAGA_FORZADA.load(Relaxed) != 0 {
        " (forzada con ip rafaga)"
    } else if device::RAFAGA_AJUSTADA.load(Relaxed) != 0 {
        " (rebajada por pérdidas)"
    } else {
        ""
    };
    klogln!(
        "net: {}: ráfaga {efectiva}{origen} → ventana TCP máx {} B",
        dev.nombre(),
        ventana_max(efectiva)
    );
}

/// Rehace la `Interface` de smoltcp con las capacidades actuales del
/// dispositivo, conservando direcciones y rutas. Los sockets viven en el
/// `SocketSet` y no se tocan; sólo se pierde la caché ARP.
fn rehacer_interfaz(n: &mut NetStack) {
    let Some(seed) = random_seed() else {
        klogln!("net: no trusted entropy; retaining current interface");
        return;
    };
    let mut config = Config::new(n.iface.hardware_addr());
    config.random_seed = seed;
    // Los alias de contenedor (C5) no se copian como parte de la configuración
    // del host: se quitan antes de copiar y se reaplican al final.
    quitar_alias_contenedores(n);
    let mut nueva = Interface::new(config, &mut n.dev, now());
    let addrs: Vec<IpCidr> = n.iface.ip_addrs().to_vec();
    nueva.update_ip_addrs(|a| {
        for c in addrs {
            let _ = a.push(c);
        }
    });
    let mut rutas = Vec::new();
    n.iface.routes_mut().update(|v| rutas.extend(v.iter().copied()));
    nueva.routes_mut().update(|v| {
        for r in rutas {
            let _ = v.push(r);
        }
    });
    n.iface = nueva;
    aplicar_alias_contenedores(n);
    informar_rafaga(&n.dev);
}

/// Pérdidas de recepción de la tarjeta vistas en la última comprobación
/// (`u64::MAX` = aún ninguna: la primera lectura sólo fija la base).
static PERDIDAS_VISTAS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(u64::MAX);
static ULTIMA_VIGILANCIA_MS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Pérdidas en un segundo a partir de las cuales se rebaja: una suelta es
/// normal en WiFi, y rebajar por cada una llevaría la ráfaga a 1 con el
/// tiempo — justo la red lenta que esto quiere evitar.
const PERDIDAS_PARA_REBAJAR: u64 = 3;
/// Sin pérdidas durante este tiempo, una ráfaga rebajada se vuelve a doblar.
const SUBIR_TRAS_MS: u64 = 60_000;
static ULTIMA_PERDIDA_MS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Red de seguridad de la ráfaga: si la tarjeta pierde tramas en recepción,
/// el otro extremo manda más de lo que cabe en su cola; se parte la ráfaga
/// por la mitad (y con ella la ventana TCP) y se anota. Tras un minuto sin
/// pérdidas se dobla otra vez, hasta la del driver. Una vez por segundo. No
/// toca una ráfaga fijada con `ip rafaga N`.
fn vigilar_perdidas(n: &mut NetStack) {
    use core::sync::atomic::Ordering::Relaxed;
    let ahora = pit::uptime_ms();
    if ahora.saturating_sub(ULTIMA_VIGILANCIA_MS.load(Relaxed)) < 1000 {
        return;
    }
    ULTIMA_VIGILANCIA_MS.store(ahora, Relaxed);
    let Some(total) = n.dev.perdidas_rx() else { return };
    let antes = PERDIDAS_VISTAS.swap(total, Relaxed);
    if antes == u64::MAX {
        return;
    }
    let forzada = device::RAFAGA_FORZADA.load(Relaxed) != 0;
    let actual = n.dev.rafaga_en_uso();
    let perdidas = total.saturating_sub(antes);
    if perdidas == 0 {
        let ajustada = device::RAFAGA_AJUSTADA.load(Relaxed);
        if ajustada != 0 && !forzada && ahora.saturating_sub(ULTIMA_PERDIDA_MS.load(Relaxed)) >= SUBIR_TRAS_MS {
            let driver = n.dev.rafaga_del_driver();
            let nueva = ajustada * 2;
            klogln!("net: {}: un minuto sin pérdidas; ráfaga {ajustada} → {}", n.dev.nombre(), nueva.min(driver));
            device::RAFAGA_AJUSTADA.store(if nueva >= driver { 0 } else { nueva }, Relaxed);
            ULTIMA_PERDIDA_MS.store(ahora, Relaxed);
            rehacer_interfaz(n);
        }
        return;
    }
    ULTIMA_PERDIDA_MS.store(ahora, Relaxed);
    if perdidas < PERDIDAS_PARA_REBAJAR || forzada || actual <= 1 {
        klogln!("net: {}: {perdidas} tramas perdidas en recepción (ráfaga {actual})", n.dev.nombre());
        return;
    }
    let nueva = (actual / 2).max(1);
    klogln!(
        "net: {}: {perdidas} tramas perdidas en recepción; ráfaga {actual} → {nueva}",
        n.dev.nombre()
    );
    device::RAFAGA_AJUSTADA.store(nueva, Relaxed);
    rehacer_interfaz(n);
}

static SONDEOS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static ULTIMO_SONDEO_NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static HUECO_MAX_NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Cuenta una vuelta de `poll` y el hueco desde la anterior: si la pila se
/// sondea poco, las tramas esperan en la tarjeta aunque la red vaya bien.
fn anotar_sondeo() {
    use core::sync::atomic::Ordering::Relaxed;
    SONDEOS.fetch_add(1, Relaxed);
    let ahora = crate::arch::tsc::now_ns();
    let antes = ULTIMO_SONDEO_NS.swap(ahora, Relaxed);
    if antes != 0 {
        HUECO_MAX_NS.fetch_max(ahora.saturating_sub(antes), Relaxed);
    }
}

/// `NETCFG_CONTADORES`. Pone a cero el hueco máximo: cada lectura cuenta el
/// suyo.
pub fn contadores() -> soso_abi::NetContadores {
    use core::sync::atomic::Ordering::Relaxed;
    let mut c = soso_abi::NetContadores {
        rx_tramas: device::RX_TRAMAS.load(Relaxed),
        rx_bytes: device::RX_BYTES.load(Relaxed),
        tx_tramas: device::TX_TRAMAS.load(Relaxed),
        tx_bytes: device::TX_BYTES.load(Relaxed),
        rx_perdidas: u64::MAX,
        sondeos: SONDEOS.load(Relaxed),
        hueco_sondeo_max_us: HUECO_MAX_NS.swap(0, Relaxed) / 1000,
        ..Default::default()
    };
    if let Some(net) = NET.get() {
        let n = net.lock();
        c.rafaga = n.dev.rafaga_en_uso() as u32;
        if let Some(p) = n.dev.perdidas_rx() {
            c.rx_perdidas = p;
        }
        #[cfg(feature = "lxdde")]
        if matches!(n.dev, NicDev::LxWifi(_)) {
            c.es_wifi = 1;
        }
    }
    #[cfg(feature = "lxdde-iwlwifi")]
    if c.es_wifi != 0 {
        let w = crate::lxdde::wifi::contadores();
        c.wifi_rx_ok = w.rx_data_ok as u64;
        c.wifi_rxq_llena = w.rxq_full_drop as u64;
        c.wifi_rx_malas = (w.rx_trunc_drop + w.rx_vid_drop + w.rx_data_drop) as u64;
        c.wifi_tx_cola_llena = w.tx_full_drop as u64;
        c.wifi_sondeo_max_ms = crate::lxdde::wifi::sondeo_max_ms();
    }
    c
}

/// `(ráfaga del driver, ráfaga en uso)` de la tarjeta actual.
pub fn rafaga() -> Result<(usize, usize), i64> {
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    let n = net.lock();
    Ok((n.dev.rafaga_del_driver(), n.dev.rafaga_en_uso()))
}

/// `ip rafaga N` (0 = la del driver). Rehace la interfaz para que valga ya.
pub fn fijar_rafaga(rafaga: usize) -> Result<(), i64> {
    if rafaga > 1024 {
        return Err(-soso_abi::EINVAL);
    }
    device::RAFAGA_FORZADA.store(rafaga, core::sync::atomic::Ordering::Relaxed);
    // `auto` también olvida lo rebajado por pérdidas: vuelve a la del driver.
    device::RAFAGA_AJUSTADA.store(0, core::sync::atomic::Ordering::Relaxed);
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    rehacer_interfaz(&mut net.lock());
    Ok(())
}

/// Empieza (o reempieza) la búsqueda de lease. El socket DHCP vuelve a existir
/// si una dirección fija lo había retirado.
fn arrancar_dhcp(n: &mut NetStack) {
    match n.dhcp {
        Some(h) => {
            let s = n.sockets.get_mut::<dhcpv4::Socket>(h);
            s.reset();
            preparar_socket_dhcp(s);
        }
        None => n.dhcp = Some(n.sockets.add(nuevo_socket_dhcp())),
    }
    n.dhcp_enabled = true;
    n.dhcp_started = now();
    n.respaldo = false;
}

/// Con dirección fija nadie debe pedir lease: un socket DHCP vivo seguiría
/// mandando DISCOVER a la red de quien eligió no usarlo.
fn parar_dhcp(n: &mut NetStack) {
    if let Some(h) = n.dhcp.take() {
        n.sockets.remove(h);
    }
    n.dhcp_enabled = false;
    n.dhcp_expires_at = None;
}

fn aplicar_estatica(n: &mut NetStack, e: RedEstatica) {
    parar_dhcp(n);
    let addr = Ipv4Address::from(e.addr);
    set_ipv4_addr(&mut n.iface, Ipv4Cidr::new(addr, e.prefijo));
    n.iface.routes_mut().remove_default_ipv4_route();
    if let Some(gw) = e.gw {
        let _ = n.iface.routes_mut().add_default_ipv4_route(Ipv4Address::from(gw));
    }
    n.dns = [None; 3];
    n.dns[0] = e.dns.map(Ipv4Address::from);
    n.configured = true;
    // Los alias de contenedor (C5) vuelven con la dirección fija.
    aplicar_alias_contenedores(n);
    println!("net: ip estática {addr}/{}", e.prefijo);
}

/// La IP de ahora ya no vale (otro medio, enlace nuevo): se suelta, se cierran
/// los servicios que escuchaban en ella y se empieza de nuevo, con la dirección
/// fija si la hay y con DHCP si no.
fn reiniciar_ip(n: &mut NetStack) {
    n.configured = false;
    n.dhcp_expires_at = None;
    n.respaldo = false;
    clear_ipv4_config(&mut n.iface);
    close_tcp_services(&mut n.sockets, &n.echo, &n.ssh);
    match n.estatica {
        Some(e) => aplicar_estatica(n, e),
        None => arrancar_dhcp(n),
    }
}

/// Sin enlace no hay IP: ni dirección ni DHCP hasta que vuelva.
fn soltar_ip(n: &mut NetStack) {
    n.configured = false;
    n.dhcp_enabled = false;
    n.dhcp_expires_at = None;
    n.respaldo = false;
    clear_ipv4_config(&mut n.iface);
    close_tcp_services(&mut n.sockets, &n.echo, &n.ssh);
    if let Some(h) = n.dhcp {
        n.sockets.get_mut::<dhcpv4::Socket>(h).reset();
    }
}

#[cfg(feature = "lxdde")]
fn wifi_link_up() -> bool {
    // Autorizada, no sólo asociada: con WPA2 a medias el AP tira todo lo que
    // salga y DHCP se queda reintentando contra un enlace que no transporta.
    crate::lxdde::wifi_authorized()
}

#[cfg(not(feature = "lxdde"))]
fn wifi_link_up() -> bool {
    false
}

/// MAC de la WiFi si tiene enlace utilizable.
#[cfg(feature = "lxdde")]
fn wifi_autorizada() -> Option<[u8; 6]> {
    if crate::lxdde::wifi_authorized() {
        crate::lxdde::wifi_mac()
    } else {
        None
    }
}

/// Tras subir el enlace Ethernet: reinicia la IP. Si la pila estaba en WiFi por
/// elección de nadie (preferencia `auto`, sin dirección fija), el cable con
/// enlace la recupera.
#[cfg(any(feature = "drv-rtl8169", feature = "drv-e1000e"))]
pub fn on_wired_link_up() {
    let Some(net) = NET.get() else {
        return;
    };
    let mut n = net.lock();
    if n.backend == BackendKind::Wired {
        reiniciar_ip(&mut n);
        if n.estatica.is_some() {
            klogln!("net: enlace ethernet UP — ip estática");
        } else {
            klogln!("net: enlace ethernet UP — solicitando DHCP…");
        }
        return;
    }
    if n.backend != BackendKind::Wifi || n.pref_wifi || n.estatica.is_some() {
        return;
    }
    let Some((mac, dev, nombre)) = sondear_cable_nativo() else {
        return;
    };
    if !dev.carrier() {
        return;
    }
    cambiar_dispositivo(&mut n, mac, dev, BackendKind::Wired);
    reiniciar_ip(&mut n);
    klogln!("net: cable con enlace — vuelvo a ethernet ({nombre})");
}

/// Se soltó el cable: sin IP hasta que vuelva, igual que cuando cae el WiFi.
/// Con dirección fija se conserva (lo que se eligió no depende del cable) y
/// una WiFi ya autorizada recoge la red.
#[cfg(any(feature = "drv-rtl8169", feature = "drv-e1000e"))]
pub fn on_wired_link_down() {
    let Some(net) = NET.get() else {
        return;
    };
    let mut n = net.lock();
    if n.backend != BackendKind::Wired {
        return;
    }
    if n.estatica.is_some() {
        klogln!("net: enlace ethernet DOWN — conservo la ip estática");
        return;
    }
    soltar_ip(&mut n);
    println!("net: enlace ethernet DOWN — sin IP hasta que vuelva el cable");
    #[cfg(feature = "lxdde")]
    if let Some(mac) = wifi_autorizada() {
        cambiar_dispositivo(&mut n, mac, NicDev::LxWifi(device::LxWifiDev), BackendKind::Wifi);
        reiniciar_ip(&mut n);
        klogln!("net: sin cable — uso la WiFi autorizada");
    }
}

pub fn init() {
    // Una sola vez y aquí: `poll` y `try_attach` corren en el tick y no leen
    // ficheros. El sistema de ficheros ya está montado en este punto del arranque.
    ESTATICA_ARRANQUE.call_once(leer_red_conf);
    attach_now();
}

/// Tras asociar WiFi: sustituye ethernet por LxWifi si hace falta y pide DHCP.
/// Con el cable con enlace y sin elección del usuario, sigue en ethernet.
#[cfg(feature = "lxdde")]
pub fn on_wifi_connected() {
    wifi_conectada(false);
}

/// `wifi connect` / `wifi setup`: el usuario pidió esta red, así que la WiFi
/// manda aunque el cable tenga enlace, hasta `ip medio auto` o hasta que caiga.
#[cfg(feature = "lxdde")]
pub fn on_wifi_connected_explicito() {
    wifi_conectada(true);
}

#[cfg(feature = "lxdde")]
fn wifi_conectada(explicito: bool) {
    let Some(net) = NET.get() else {
        attach_now();
        return;
    };
    let mut n = net.lock();
    if explicito {
        n.pref_wifi = true;
    }
    if crate::lxdde::wifi_authorized() {
        let Some(mac) = crate::lxdde::wifi_mac() else {
            return;
        };
        if n.backend == BackendKind::Wired && !n.pref_wifi && n.dev.carrier() {
            klogln!("net: wifi autorizada; sigo en ethernet (el cable tiene enlace)");
            return;
        }
        if n.backend != BackendKind::Wifi || n.mac != mac {
            cambiar_dispositivo(&mut n, mac, NicDev::LxWifi(device::LxWifiDev), BackendKind::Wifi);
            klogln!("net: backend lx-wifi (Intel AX211/AX200)");
        }
    } else if n.backend != BackendKind::Wifi {
        drop(n);
        attach_now();
        let Some(net) = NET.get() else {
            return;
        };
        n = net.lock();
        if n.backend != BackendKind::Wifi {
            return;
        }
    }
    reiniciar_ip(&mut n);
    if n.estatica.is_some() {
        klogln!("net: wifi asociada — ip estática");
    } else {
        klogln!("net: wifi asociada — solicitando DHCP…");
    }
}

/// El enlace WiFi cayó: sin IP ni DHCP hasta que `wifi_wpa` reconecte y llame
/// a [`on_wifi_connected`]; lo mismo que un `dhcp perdido`. Si el cable tiene
/// enlace, la pila vuelve a él y la preferencia por WiFi se suelta: el
/// reintento de `wifi_wpa` no debe quitarle otra vez la sesión. Con dirección
/// fija se conserva. Devuelve `false` si el candado estaba tomado (DNS lo
/// retiene mientras espera): se reintenta.
#[cfg(feature = "lxdde")]
pub fn on_wifi_lost() -> bool {
    let Some(net) = NET.get() else {
        return true;
    };
    let Some(mut n) = net.try_lock() else {
        return false;
    };
    if n.backend != BackendKind::Wifi {
        return true;
    }
    if n.estatica.is_some() {
        klogln!("net: wifi caída — conservo la ip estática");
        return true;
    }
    soltar_ip(&mut n);
    println!("net: wifi caída — sin IP hasta reconectar");
    if let Some((mac, dev, nombre)) = sondear_cable_nativo()
        && dev.carrier()
    {
        n.pref_wifi = false;
        cambiar_dispositivo(&mut n, mac, dev, BackendKind::Wired);
        reiniciar_ip(&mut n);
        klogln!("net: cable con enlace — vuelvo a ethernet ({nombre})");
    }
    true
}

fn ipv4_en_iface(iface: &Interface) -> Option<Ipv4Cidr> {
    iface
        .ip_addrs()
        .first()
        .and_then(|c| match c {
            IpCidr::Ipv4(v) => Some(*v),
        })
}

fn dns_cambiaron(
    actual: &[Option<smoltcp::wire::Ipv4Address>; 3],
    nuevos: &[Ipv4Address],
) -> bool {
    let mut vistos = [None; 3];
    for (i, s) in nuevos.iter().take(3).enumerate() {
        vistos[i] = Some(*s);
    }
    vistos != *actual
}

fn poll_dhcp(
    iface: &mut Interface,
    sockets: &mut SocketSet<'static>,
    echo: &[SocketHandle],
    ssh: &[SocketHandle],
    dhcp: SocketHandle,
    configured: &mut bool,
    dns: &mut [Option<smoltcp::wire::Ipv4Address>; 3],
    dhcp_expires_at: &mut Option<Instant>,
    respaldo: &mut bool,
) {
    let event = sockets.get_mut::<dhcpv4::Socket>(dhcp).poll();
    match event {
        None => {}
        Some(dhcpv4::Event::Configured(config)) => {
            *dhcp_expires_at = dhcp_lease_expires(&config, now());
            *respaldo = false;
            let prev = ipv4_en_iface(iface);
            let cambio_ip = prev != Some(config.address) || !*configured;
            if cambio_ip {
                set_ipv4_addr(iface, config.address);
                iface.routes_mut().remove_default_ipv4_route();
                if let Some(router) = config.router {
                    iface.routes_mut().add_default_ipv4_route(router).unwrap();
                    println!(
                        "net: dhcp {}/{} gw {}",
                        config.address.address(),
                        config.address.prefix_len(),
                        router
                    );
                } else {
                    println!(
                        "net: dhcp {}/{}",
                        config.address.address(),
                        config.address.prefix_len()
                    );
                }
            }
            if !config.dns_servers.is_empty() && dns_cambiaron(dns, &config.dns_servers) {
                *dns = [None; 3];
                for (hueco, servidor) in dns.iter_mut().zip(config.dns_servers.iter()) {
                    *hueco = Some(*servidor);
                    klogln!("net: dns {servidor}");
                }
            }
            *configured = true;
        }
        Some(dhcpv4::Event::Deconfigured) => {
            if !*configured {
                return;
            }
            let motivo = dhcp_deconfig_motivo(now(), *dhcp_expires_at);
            println!("net: dhcp perdido ({motivo})");
            *dhcp_expires_at = None;
            *respaldo = false;
            clear_ipv4_config(iface);
            close_tcp_services(sockets, echo, ssh);
            *configured = false;
        }
    }
}

fn try_static_fallback(
    iface: &mut Interface,
    mac: [u8; 6],
    backend: BackendKind,
    dev: &NicDev,
    dhcp_started: Instant,
    configured: &mut bool,
    respaldo: &mut bool,
) {
    if backend == BackendKind::Wifi || !dev.fallback_slirp() {
        return;
    }
    if *configured || now() < dhcp_started + DHCP_TIMEOUT {
        return;
    }
    apply_static_fallback(iface, mac);
    *configured = true;
    *respaldo = true;
    let addr = tcp_user::fallback_addr_from_mac(mac);
    println!("net: sin dhcp, ip estática {addr}/24");
}

fn poll_tcp_services(
    sockets: &mut SocketSet<'static>,
    echo: &[SocketHandle],
    ssh: &[SocketHandle],
    configured: bool,
) {
    if !configured {
        return;
    }
    let ssh_estados: alloc::vec::Vec<_> = ssh
        .iter()
        .enumerate()
        .map(|(slot, &h)| (slot, sockets.get::<tcp::Socket>(h).state()))
        .collect();
    let listener = ssh::elegir_listener(&ssh_estados);
    for (slot, &h) in ssh.iter().enumerate() {
        let escuchar = listener == Some(slot);
        ssh::poll(slot, sockets.get_mut::<tcp::Socket>(h), escuchar);
    }
    for &h in echo {
        let s = sockets.get_mut::<tcp::Socket>(h);
        if !s.is_open() {
            s.listen(ECHO_PORT).ok();
            continue;
        }
        let mut buf = [0u8; 1024];
        while s.can_recv() && s.can_send() {
            let leidos = s.recv_slice(&mut buf).unwrap_or(0);
            if leidos == 0 {
                break;
            }
            s.send_slice(&buf[..leidos]).ok();
        }
        if s.state() == tcp::State::CloseWait && !s.can_recv() {
            s.close();
        }
    }
}

static TRABAJO_PENDIENTE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

pub fn marcar_trabajo_pendiente() {
    TRABAJO_PENDIENTE.store(true, core::sync::atomic::Ordering::Release);
}

pub fn trabajo_pendiente() -> bool {
    TRABAJO_PENDIENTE.swap(false, core::sync::atomic::Ordering::AcqRel)
}

pub fn poll() {
    debug_assert!(
        !crate::arch::irq::en_irq_dura(),
        "net::poll() desde IRQ dura: reentraría en PROCS/RX/TX/heap"
    );
    let vigilar = crate::mm::heap::vigilando();
    if vigilar {
        crate::mm::heap::punto("poll-entra");
    }
    try_attach();
    #[cfg(feature = "drv-rtl8169")]
    match rtl8169::poll_link() {
        Some(true) => on_wired_link_up(),
        Some(false) => on_wired_link_down(),
        None => {}
    }
    #[cfg(feature = "drv-e1000e")]
    match e1000e::poll_link() {
        Some(true) => on_wired_link_up(),
        Some(false) => on_wired_link_down(),
        None => {}
    }
    if vigilar {
        crate::mm::heap::punto("poll-nicho");
    }
    let Some(net) = NET.get() else { return };
    let Some(mut n) = net.try_lock() else {
        // Quien se lleva el candado y no lo suelta deja la pila sin sondear: ni
        // avanza una conexión ni vencen los plazos. Se cuenta de vez en cuando
        // para no ahogar la consola.
        let fallos = LOCK_PERDIDO.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
        if fallos == 1 || fallos.is_multiple_of(1000) {
            crate::klogln!("net: poll sin candado ({fallos} veces)");
        }
        return;
    };
    TRABAJO_PENDIENTE.store(false, core::sync::atomic::Ordering::Relaxed);
    anotar_sondeo();
    retirar_redes_extintas(&mut n);
    let NetStack {
        iface,
        sockets,
        echo,
        ssh,
        dhcp,
        configured,
        dhcp_enabled,
        dhcp_started,
        dev,
        mac,
        backend,
        dns,
        dhcp_expires_at,
        respaldo,
        user_tcp,
        user_udp,
        redes_contenedor,
        ..
    } = &mut *n;

    poll_with_backlog(iface, dev, sockets, user_tcp, *configured);
    if vigilar {
        crate::mm::heap::punto("poll-rx");
    }
    if let (true, Some(dhcp)) = (*dhcp_enabled, *dhcp) {
        poll_dhcp(
            iface,
            sockets,
            echo,
            ssh,
            dhcp,
            configured,
            dns,
            dhcp_expires_at,
            respaldo,
        );
        try_static_fallback(
            iface,
            *mac,
            *backend,
            dev,
            *dhcp_started,
            configured,
            respaldo,
        );
        // Alias de contenedor (C5) con la IP ya fijada (lease, rescate o
        // fija): se reaplican si faltan (es idempotente).
        if *configured {
            aplicar_alias_en(iface, redes_contenedor);
        }
    }
    poll_tcp_services(sockets, echo, ssh, *configured);
    poll_user_tcp(iface, sockets, user_tcp, *configured);
    // Respuestas que llegaron al NAT de UDP (C7): pasan a la cola del socket
    // local del contenedor antes de que le pregunte nadie.
    user_udp.drenar_nat(sockets);
    poll_with_backlog(iface, dev, sockets, user_tcp, *configured);
    // Después del último `poll`: lo que quedara por enviar ya salió.
    user_tcp.purgar_cerrados(sockets);
    vigilar_perdidas(&mut n);
    if vigilar {
        crate::mm::heap::punto("poll-sale");
    }
}

// smoltcp::poll consumes all ingress packets before returning. Move each
// new handshake to a child before it can refuse the next SYN in the batch.
fn poll_with_backlog(
    iface: &mut Interface,
    dev: &mut NicDev,
    sockets: &mut SocketSet<'static>,
    user_tcp: &mut tcp_user::TcpTable,
    configured: bool,
) {
    use smoltcp::iface::{PollIngressSingleResult, PollResult};
    let timestamp = now();
    iface.poll_maintenance(timestamp);
    user_tcp.advance_listeners(sockets, configured);
    loop {
        match iface.poll_ingress_single(timestamp, dev, sockets) {
            PollIngressSingleResult::None => break,
            PollIngressSingleResult::PacketProcessed => {},
            PollIngressSingleResult::SocketStateChanged => user_tcp.advance_listeners(sockets, configured),
        }
    }
    while iface.poll_egress(timestamp, dev, sockets) != PollResult::None {}
    user_tcp.advance_listeners(sockets, configured);
}

fn poll_user_tcp(
    iface: &mut Interface,
    sockets: &mut SocketSet<'static>,
    user_tcp: &mut tcp_user::TcpTable,
    configured: bool,
) {
    for slot in 0..user_tcp.entries.len() {
        if let Some(entry) = user_tcp.entries[slot].as_mut() {
            tcp_user::poll_entry(iface, sockets, slot, entry, configured);
        }
    }
}

/// What a full table or budget returns, without hiding a busy accounting.
fn or_busy(code: i64, other: i64) -> i64 {
    if code == memory::BUSY { code } else { other }
}

pub fn tcp_listen(port: u16, backlog: usize) -> Result<usize, i64> {
    memory::retry_busy(|| tcp_listen_once(port, backlog))
}

fn tcp_listen_once(port: u16, backlog: usize) -> Result<usize, i64> {
    // El contenedor se lee antes del candado de red (orden PROCS → red).
    let contenedor = crate::task::current_contenedor();
    // IP propia (C5): el listen va forzado a ella; sin IP propia, todas.
    let bind_ip = crate::task::current_ip();
    // Red propia (C7): lo que se publica escucha hacia fuera en la IP del
    // host; el resto queda sólo en la subred virtual (bucle local).
    let red_propia = crate::task::current_red_propia();
    let publicados = crate::task::current_publicados();
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    let mut n = net.lock();
    let iface_ip = ip_interfaz(&n);
    let NetStack {
        sockets,
        user_tcp,
        ..
    } = &mut *n;
    // `port == 0`: un efímero libre, como `bind(…:0)` en Unix. Se busca entre
    // los listeners y las conexiones: el rango es el mismo de los `connect`.
    let port = if port == 0 {
        let mut elegido = None;
        for _ in 0..1024 {
            let p = tcp_user::puerto_efimero();
            let ocupado = user_tcp
                .entries
                .iter()
                .flatten()
                .any(|e| e.port == p);
            if !ocupado {
                elegido = Some(p);
                break;
            }
        }
        elegido.ok_or(-soso_abi::EADDRINUSE)?
    } else {
        port
    };
    // En uso sólo si ya escucha **este** contenedor: otro puede escuchar el
    // mismo puerto en su bucle local (su `listen` de smoltcp fallará y
    // quedará sólo-loopback; ver `listen_start` más abajo).
    if user_tcp.find_listener(port, contenedor).is_some() {
        return Err(-soso_abi::EADDRINUSE);
    }
    // Resolución del puerto externo (C7). Con red propia y un mapeo
    // `publicar=host:dentro`, el listener de smoltcp va a la IP del host y al
    // puerto de fuera; sin mapeo, sólo existe dentro de la subred virtual
    // (nada de smoltcp: si escuchara en la IP privada no habría ruta).
    let puerto_ext = if red_propia {
        publicados.iter().find(|(_, c)| *c == port).map_or(0, |&(h, _)| h)
    } else {
        0
    };
    let solo_local = red_propia && puerto_ext == 0;
    let ext_bind = if puerto_ext != 0 { iface_ip } else { bind_ip };
    let puerto_escucha = if puerto_ext != 0 { puerto_ext } else { port };
    let choca = user_tcp.entries.iter().flatten().any(|e| {
        if !e.loop_listener || e.closed {
            return false;
        }
        let mismo_interno = red_propia && e.red_ip == bind_ip && e.port == port;
        let mismo_externo = !solo_local
            && !e.solo_local
            && (puerto_ext != 0 || e.puerto_ext != 0)
            && (e.bind_ip == ext_bind || e.bind_ip == [0; 4] || ext_bind == [0; 4])
            && e.puerto_externo() == puerto_escucha;
        mismo_interno || mismo_externo
    });
    if choca || puerto_ext != 0 && matches!(puerto_ext, ECHO_PORT | ssh::SSH_PORT) {
        return Err(-soso_abi::EADDRINUSE);
    }
    let slot = user_tcp
        .alloc_ip(sockets, tcp_user::TcpRole::Listening, port, None, contenedor, ext_bind)
        .map_err(|e| or_busy(e, -soso_abi::EMFILE))?;
    if let Some(entry) = user_tcp.entries[slot].as_mut() {
        entry.loop_listener = true;
        entry.backlog = backlog;
        entry.puerto_ext = puerto_ext;
        entry.solo_local = solo_local;
        entry.red_ip = if red_propia { bind_ip } else { [0; 4] };
        // El accept de userspace es loopback (127.0.0.1); smoltcp listen es
        // opcional. Sin IP (NicDev::Ninguno) puede fallar, y si abortáramos
        // aquí el askd no levantaba nunca en placa sin driver de red.
        let r = if solo_local || puerto_ext != 0 && iface_ip == [0; 4] {
            Ok(())
        } else {
            tcp_user::listen_start(sockets, entry)
        };
        crate::klogln!(
            "tcp: listen puerto {port} slot {slot} ext={puerto_ext} local={} smoltcp={}",
            if solo_local { "sí" } else { "no" },
            if r.is_ok() { "ok" } else { "no" }
        );
    }
    Ok(slot)
}

pub fn tcp_connect(remote: soso_abi::SockAddr) -> Result<usize, i64> {
    memory::retry_busy(|| tcp_connect_once(remote))
}

fn tcp_connect_once(remote: soso_abi::SockAddr) -> Result<usize, i64> {
    if loopback::is_loopback_addr(&remote.addr) {
        return tcp_connect_loopback(remote.port);
    }
    let contenedor = crate::task::current_contenedor();
    let ip_llamante = crate::task::current_ip();
    let red_llamante = crate::task::current_red_propia();
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    let mut n = net.lock();
    // Destinos que viven **dentro del kernel**: IP alias de un contenedor
    // (C5), subred propia de uno (C7), la puerta de esa subred (el host) y la
    // propia IP del host (smoltcp no se entrega a sí mismo). Se resuelven con
    // el bucle local de usuario, sin sacar un paquete. Todo bajo el mismo
    // candado: con `try_lock` la búsqueda fallaba cuando `poll` lo tenía y el
    // `connect` se iba al cable a un destino que no existe (C7).
    let host_ip = ip_interfaz(&n);
    retirar_redes_extintas(&mut n);
    let listener = if let Some(red) = n.redes_contenedor.iter().find(|r| r.ip == remote.addr) {
        if !visible(&n.redes_contenedor, contenedor, red) {
            return Err(-soso_abi::ENETUNREACH);
        }
        Some(if red.propio {
            n.user_tcp.find_listener_red(remote.addr, remote.port)
        } else {
            n.user_tcp.find_listener_ip(remote.addr, remote.port, false)
        })
    } else if host_ip != [0; 4] && remote.addr == host_ip {
        Some(n.user_tcp.find_listener_ip(remote.addr, remote.port, true))
    } else if red_llamante && ip_llamante != [0; 4] && remote.addr == gw_de_red(ip_llamante) {
        Some(n.user_tcp.find_listener(remote.port, 0).map(|slot| (slot, 0)))
    } else {
        None
    };
    if let Some(listener) = listener {
        let (slot, destino) = listener.ok_or(-soso_abi::ECONNREFUSED)?;
        let origen = if ip_llamante == [0; 4] { host_ip } else { ip_llamante };
        return tcp_connect_a(&mut n, remote, slot, destino, contenedor, origen);
    }
    // La vigilancia del heap (soso-pf-red) sigue la red de verdad: ni el
    // loopback ni los destinos dentro del kernel (contenedores, su puerta, la
    // IP del host). Bajo TCG sus auditorías en cada `net::poll` se comían el
    // tick entero y ningún proceso avanzaba. Dura `VIGILAR_MS` desde el
    // último DNS o connect. Es un atómico: no toca el candado de red.
    crate::mm::heap::vigilar();
    let NetStack {
        sockets,
        user_tcp,
        ..
    } = &mut *n;
    let ep = tcp_user::endpoint_from_abi(&remote);
    let slot = user_tcp
        .alloc(
            sockets,
            tcp_user::TcpRole::Connecting,
            0,
            Some(ep),
            contenedor,
        )
        .map_err(|e| or_busy(e, -soso_abi::EMFILE))?;
    Ok(slot)
}

/// Conecta al listener interno ya identificado, con el candado de red tomado.
fn tcp_connect_a(
    n: &mut NetStack,
    remote: soso_abi::SockAddr,
    listener_slot: usize,
    cont_destino: u64,
    cont_origen: u64,
    origen_ip: [u8; 4],
) -> Result<usize, i64> {
    // El mismo límite se aplica a conexiones locales y de la NIC.
    if n.user_tcp.backlog_full(&n.sockets, listener_slot) {
        return Err(-soso_abi::EAGAIN);
    }
    // Reserva ambos slots antes de crear el par para evitar altas parciales.
    if n.user_tcp.entries.iter().filter(|e| e.is_none()).take(2).count() < 2
        || !n.user_tcp.can_allocate(cont_origen, 2)
        || !n.user_tcp.can_allocate(cont_destino, if cont_origen == cont_destino { 2 } else { 1 }) {
        return Err(-soso_abi::EMFILE);
    }
    let pair_id = loopback::alloc_pair(cont_origen,cont_destino)?;
    let client_slot = match {
        let NetStack { sockets, user_tcp, .. } = &mut *n;
        user_tcp.alloc_loopback(sockets,tcp_user::TcpRole::Connected,pair_id,
            loopback::LoopSide::Client,cont_origen)
    }{
        Ok(slot)=>slot,
        Err(e)=>{
            loopback::close_side(pair_id,loopback::LoopSide::Client);
            loopback::close_side(pair_id,loopback::LoopSide::Server);
            return Err(or_busy(e, -soso_abi::ENOMEM));
        }
    };
    let server_slot = match {
        let NetStack { sockets, user_tcp, .. } = &mut *n;
        user_tcp.alloc_loopback(sockets,tcp_user::TcpRole::Connected,pair_id,
            loopback::LoopSide::Server,cont_destino)
    }{
        Ok(slot)=>slot,
        Err(e)=>{
            tcp_user::REFERENCIAS[client_slot].store(0,core::sync::atomic::Ordering::Release);
            let NetStack { sockets, user_tcp, .. } = &mut *n;
            user_tcp.free(sockets,client_slot);
            loopback::close_side(pair_id,loopback::LoopSide::Server);
            return Err(or_busy(e, -soso_abi::ENOMEM));
        }
    };
    let efimero = tcp_user::puerto_efimero();
    let cli_ep = IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::from(remote.addr)), remote.port);
    let ser_ep = IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::from(origen_ip)), efimero);
    let listener = n.user_tcp.entries[listener_slot].as_ref().unwrap();
    let puerto_interno = listener.port;
    let ip_interna = if listener.red_ip != [0; 4] && remote.addr[0] != 127 {
        listener.red_ip
    } else {
        remote.addr
    };
    if let Some(e) = n.user_tcp.entries[client_slot].as_mut() {
        e.port = efimero;
        e.bind_ip = origen_ip;
        e.remote = Some(cli_ep);
    }
    if let Some(e) = n.user_tcp.entries[server_slot].as_mut() {
        e.port = puerto_interno;
        e.bind_ip = ip_interna;
        e.remote = Some(ser_ep);
    }
    n.user_tcp.entries[listener_slot].as_mut().unwrap().pending.push_back(server_slot);
    loopback::bind_client_pid(pair_id, crate::task::current_pid());
    Ok(client_slot)
}

fn tcp_connect_loopback(port: u16) -> Result<usize, i64> {
    // El contenedor se lee antes del candado de red (orden PROCS → red):
    // sólo empareja con un listener del mismo contenedor (socker C3).
    let contenedor = crate::task::current_contenedor();
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    let mut n = net.lock();
    let listener_slot = n
        .user_tcp
        .find_listener(port, contenedor)
        .ok_or(-soso_abi::ECONNREFUSED)?;
    let local = soso_abi::SockAddr { addr: [127, 0, 0, 1], port, _pad: 0 };
    tcp_connect_a(&mut n, local, listener_slot, contenedor, contenedor, local.addr)
}

/// `[local, remota]` de un slot TCP (`SYS_TCP_ADDRS`). Para los sockets de
/// smoltcp manda lo que diga el socket (la IP local sólo se conoce una vez
/// conectado); el listener sin conexión da la IP de la interfaz y su puerto.
pub fn tcp_addrs(slot: usize) -> Result<[soso_abi::SockAddr; 2], i64> {
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    let n = net.lock();
    let e = n
        .user_tcp
        .entries
        .get(slot)
        .and_then(|e| e.as_ref())
        .ok_or(-soso_abi::EBADF)?;
    let abi = |ep: IpEndpoint| soso_abi::SockAddr {
        addr: match ep.addr {
            IpAddress::Ipv4(v4) => v4.octets(),
        },
        port: ep.port,
        _pad: 0,
    };
    let cero = soso_abi::SockAddr { addr: [0; 4], port: 0, _pad: 0 };
    if e.loopback {
        let mut local = cero;
        // Un listener de subred propia (C7) se anuncia con su dirección, no
        // con 127.0.0.1; los del bucle local siguen dando 127.0.0.1.
        local.addr = if e.bind_ip != [0; 4] { e.bind_ip } else { [127, 0, 0, 1] };
        local.port = e.port;
        return Ok([local, e.remote.map(abi).unwrap_or(cero)]);
    }
    let s = n.sockets.get::<tcp::Socket>(e.handle);
    let ip_iface = n
        .iface
        .ip_addrs()
        .iter()
        .find_map(|c| match c.address() {
            IpAddress::Ipv4(v4) => Some(v4.octets()),
        })
        .unwrap_or([0; 4]);
    let local = match s.local_endpoint() {
        Some(ep) => abi(ep),
        // Listener sin IP propia en el socket: si el dueño tiene IP de
        // contenedor (C5), esa es su dirección local.
        None => soso_abi::SockAddr {
            addr: if e.bind_ip != [0; 4] { e.bind_ip } else { ip_iface },
            port: e.port,
            _pad: 0,
        },
    };
    let remota = s.remote_endpoint().or(e.remote).map(abi).unwrap_or(cero);
    Ok([local, remota])
}

/// Apunta `pid` como servidor del par loopback del slot (lado servidor). La
/// aceptación que resuelve el planificador para un proceso bloqueado en
/// `accept` no corre en ese proceso.
pub fn tcp_loopback_fijar_servidor(slot: usize, pid: u64) {
    let Some(net) = NET.get() else { return };
    let pair = {
        let n = net.lock();
        n.user_tcp
            .entries
            .get(slot)
            .and_then(|e| e.as_ref())
            .filter(|e| e.loopback)
            .and_then(|e| e.loop_pair)
    };
    if let Some(pair_id) = pair {
        loopback::bind_server_pid(pair_id, pid);
    }
}

pub fn tcp_peer_pid(slot: usize) -> Result<u64, i64> {
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    let n = net.lock();
    let entry = n
        .user_tcp
        .entries
        .get(slot)
        .and_then(|e| e.as_ref())
        .ok_or(-soso_abi::EBADF)?;
    if !entry.loopback {
        return Err(-soso_abi::ENOTCONN);
    }
    let pair = entry.loop_pair.ok_or(-soso_abi::ENOTCONN)?;
    let peer = loopback::peer_pid(pair, entry.loop_side);
    if peer == 0 {
        return Err(-soso_abi::EAGAIN);
    }
    Ok(peer)
}

/// Acepta el primer hijo listo, sin cambiar el descriptor de escucha.
fn tcp_accept_locked(n: &mut NetStack, listener_slot: usize, pid: u64) -> Result<usize, i64> {
    let entry = n.user_tcp.entries.get(listener_slot).and_then(|e| e.as_ref()).ok_or(-soso_abi::EBADF)?;
    if !entry.loop_listener || entry.closed {
        return Err(-soso_abi::EINVAL);
    }
    let NetStack { sockets, user_tcp, configured, .. } = n;
    user_tcp.advance_listener(sockets, listener_slot, *configured);
    let slot = user_tcp.entries[listener_slot].as_mut().unwrap().pending.pop_front().ok_or(-soso_abi::EAGAIN)?;
    if let Some(pair) = user_tcp.entries[slot].as_ref().and_then(|e| e.loop_pair) {
        loopback::bind_server_pid(pair, pid);
    }
    // Al sacar un hijo vuelve a haber hueco; rearma sin esperar otro accept.
    user_tcp.advance_listener(sockets, listener_slot, *configured);
    Ok(slot)
}

pub fn tcp_accept(listener_slot: usize) -> Result<usize, i64> {
    let pid = crate::task::current_pid();
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    tcp_accept_locked(&mut net.lock(), listener_slot, pid)
}

pub fn tcp_try_read(
    slot: usize,
    space: &crate::task::addrspace::AddrSpace,
    buf: u64,
    len: u64,
) -> Result<u64, i64> {
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    // Ver la nota de `tcp_is_connected`. «Cero bytes» es una respuesta que el
    // llamante ya sabe tratar: vuelve a dormirse y se reintenta.
    let Some(mut n) = net.try_lock() else { return Ok(0) };
    let entry = n
        .user_tcp
        .entries
        .get(slot)
        .and_then(|e| e.as_ref())
        .ok_or(-soso_abi::EBADF)?;
    if entry.closed {
        return Ok(0);
    }
    if entry.loopback {
        return tcp_user::try_read_loopback(entry, space, buf, len);
    }
    let handle = entry.handle;
    let role = entry.role;
    tcp_user::try_read(&mut n.sockets, handle, role, space, buf, len)
}

pub fn tcp_try_write(
    slot: usize,
    space: &crate::task::addrspace::AddrSpace,
    buf: u64,
    len: u64,
) -> Result<u64, i64> {
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    // Ver la nota de `tcp_is_connected`.
    let Some(mut n) = net.try_lock() else { return Ok(0) };
    let entry = n
        .user_tcp
        .entries
        .get(slot)
        .and_then(|e| e.as_ref())
        .ok_or(-soso_abi::EBADF)?;
    if entry.closed {
        return Err(-soso_abi::EPIPE);
    }
    if entry.loopback {
        return tcp_user::try_write_loopback(entry, space, buf, len);
    }
    let handle = entry.handle;
    let role = entry.role;
    tcp_user::try_write(&mut n.sockets, handle, role, space, buf, len)
}

/// Un descriptor más apunta a `slot` (`SYS_DUP`, `SYS_DUP2`). Sin candados.
pub fn tcp_ref(slot: usize) {
    if let Some(r) = tcp_user::REFERENCIAS.get(slot) {
        r.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
    }
}

/// Cierra un descriptor TCP; el socket sólo se libera con el último.
pub fn tcp_close(slot: usize) {
    if let Some(r) = tcp_user::REFERENCIAS.get(slot) {
        // Si ya estaba a 0 (no debería) se cierra igual: mejor que filtrarlo.
        let antes = r
            .fetch_update(
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
                |n| Some(n.saturating_sub(1)),
            )
            .unwrap_or(0);
        if antes > 1 {
            return;
        }
    }
    if let Some(net) = NET.get() {
        let mut n = net.lock();
        let NetStack {
            sockets,
            user_tcp,
            ..
        } = &mut *n;
        user_tcp.free(sockets, slot);
    }
}

/// **Nunca `lock()` bloqueante aquí.** Estas funciones las llama el planificador
/// con el candado de **procesos** tomado, mientras el servicio SSH —que corre
/// bajo el candado de **red**— llama a `task::exists`, `spawn_console` y
/// compañía, que toman el de procesos. Los dos órdenes juntos son un abrazo
/// mortal con dos cores: uno tiene red y quiere procesos, el otro al revés.
/// Nadie sale, la pila deja de sondearse y ningún plazo vence.
///
/// Contestar «todavía no» cuando el candado está ocupado es seguro: quien
/// pregunta vuelve a intentarlo en la vuelta siguiente del planificador.
/// Lo que se sabe de un socket después de intentar mirar la red.
///
/// `Ocupado` **no es un estado del socket**: es «la red estaba tomada y no se ha
/// podido mirar». Tiene que ir aparte porque no todas las preguntas admiten la
/// misma respuesta por defecto. Quien espera a que una conexión se establezca
/// puede tratar «no lo sé» como «todavía no» sin perder nada; quien va a
/// devolverle **EOF** a un proceso, no: eso es una respuesta definitiva y
/// equivocarse cuesta la conexión entera.
///
/// Con `tcp_is_connected` devolviendo `false` en ese caso —como hizo entre el
/// arreglo del abrazo mortal y el 2026-09-20—, la primera lectura después del
/// ClientHello volvía con **0 bytes en 0 ms**, `soso-http` lo leía como «el par
/// dejó de mandar» y el handshake TLS moría siempre contra un servidor real. En
/// bucle local no salía: el eco contesta antes de que haga falta preguntar.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EstadoTcp {
    Conectado,
    Cerrado,
    Ocupado,
}

pub fn tcp_estado(slot: usize) -> EstadoTcp {
    let Some(net) = NET.get() else {
        return EstadoTcp::Cerrado;
    };
    let Some(n) = net.try_lock() else {
        return EstadoTcp::Ocupado;
    };
    let Some(entry) = n.user_tcp.entries.get(slot).and_then(|e| e.as_ref()) else {
        return EstadoTcp::Cerrado;
    };
    if entry.role != tcp_user::TcpRole::Connected || entry.closed {
        return EstadoTcp::Cerrado;
    }
    if entry.loopback {
        let Some(pair) = entry.loop_pair else {
            return EstadoTcp::Cerrado;
        };
        // Sin esto, el cierre del par (askd muerto) dejaba al cliente
        // «conectado» para siempre: `try_read` devolvía 0, `tcp_is_connected`
        // seguía en true y `read_timeout` bloqueaba otra vez → EAGAIN eterno
        // (sosh giraba en `copiar_respuesta_ask`, 2026-08-31).
        if loopback::peer_closed(pair, entry.loop_side) && !loopback::has_unread(pair, entry.loop_side)
        {
            return EstadoTcp::Cerrado;
        }
        return EstadoTcp::Conectado;
    }
    // Mismo criterio para smoltcp: el par mandó su FIN y no queda nada por
    // leer, así que las lecturas deben dar EOF. Esto **no** cierra nuestro
    // lado —`entry.closed` sigue en false y `tcp_try_write` sigue escribiendo—
    // porque el medio cierre (`shutdown(Write)` del cliente HTTP tras mandar
    // la petición) dice «no mando más», no «no quiero respuesta». Antes lo
    // cerraba `poll_entry` y la respuesta del servidor caía en un socket
    // muerto: el cliente veía cero bytes.
    let handle = entry.handle;
    let s = n.sockets.get::<tcp::Socket>(handle);
    if !s.can_recv()
        && matches!(
            s.state(),
            tcp_user::EstadoSmoltcp::CloseWait
                | tcp_user::EstadoSmoltcp::LastAck
                | tcp_user::EstadoSmoltcp::Closing
                | tcp_user::EstadoSmoltcp::Closed
                | tcp_user::EstadoSmoltcp::TimeWait
        )
    {
        return EstadoTcp::Cerrado;
    }
    EstadoTcp::Conectado
}

/// `true` sólo si **consta** que está conectado. Un `false` puede ser «no lo sé».
pub fn tcp_is_connected(slot: usize) -> bool {
    tcp_estado(slot) == EstadoTcp::Conectado
}

/// `true` sólo si **consta** que está cerrado. Es la pregunta que hay que hacer
/// antes de devolverle EOF a un proceso; `!tcp_is_connected` no vale.
pub fn tcp_cerrado_seguro(slot: usize) -> bool {
    tcp_estado(slot) == EstadoTcp::Cerrado
}

#[allow(dead_code)]
pub fn tcp_is_connecting(slot: usize) -> bool {
    let Some(net) = NET.get() else { return false };
    let n = net.lock();
    let Some(entry) = n.user_tcp.entries.get(slot).and_then(|e| e.as_ref()) else {
        return false;
    };
    entry.role == tcp_user::TcpRole::Connecting && !entry.closed
}

pub fn tcp_connect_failed(slot: usize) -> bool {
    let Some(net) = NET.get() else { return false };
    // Ver la nota de `tcp_is_connected`: aquí tampoco se espera por la red.
    let Some(n) = net.try_lock() else { return false };
    let Some(entry) = n.user_tcp.entries.get(slot).and_then(|e| e.as_ref()) else {
        return false;
    };
    entry.role == tcp_user::TcpRole::Connecting && entry.closed
}

/// Resultado de accept al despertar un waiter: `None` = mismo fd; `Some(slot)` = fd nuevo.
pub fn tcp_accept_wake(listener_slot: usize, pid: u64) -> Result<Option<usize>, i64> {
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    // Puede correr con PROCS tomado: no esperar por el candado de red.
    let Some(mut n) = net.try_lock() else { return Err(-soso_abi::EAGAIN) };
    tcp_accept_locked(&mut n, listener_slot, pid).map(Some)
}

pub use ping::ping;

/// Foto de la IPv4 de la NIC activa. La pila sin adaptador no cuenta como presente.
///
/// Para un proceso con IP propia (C5) la dirección devuelta es la suya:
/// dentro del contenedor esa es «su» IP, aunque la interfaz sea la del
/// host con alias. El resto (MAC, backend, gateway) es el del host.
pub fn info() -> soso_abi::NetInfo {
    let propia = crate::task::current_ip();
    let red_propia = crate::task::current_red_propia();
    let mut out = soso_abi::NetInfo::default();
    let Some(net) = NET.get() else {
        return out;
    };
    let n = net.lock();
    out.mac = n.mac;
    out.backend = match n.backend {
        BackendKind::Ninguno => soso_abi::NET_BACKEND_NONE,
        BackendKind::Wired => soso_abi::NET_BACKEND_WIRED,
        BackendKind::Wifi => soso_abi::NET_BACKEND_WIFI,
    };
    if n.backend != BackendKind::Ninguno {
        out.flags |= soso_abi::NET_FLAG_PRESENT;
    }
    if n.configured {
        out.flags |= soso_abi::NET_FLAG_CONFIGURED;
    }
    if let Some(IpCidr::Ipv4(v4)) = n.iface.ip_addrs().first().copied() {
        out.addr = v4.address().octets();
        out.prefix_len = v4.prefix_len();
    }
    // IP propia del llamante (C5): si la tiene, es la suya la que se enseña.
    if propia != [0; 4] {
        out.addr = propia;
    }
    if let Some(route) = n.iface.routes().get_default_ipv4_route() {
        let IpAddress::Ipv4(gw) = route.via_router;
        out.gateway = gw.octets();
    }
    // Red propia (C7): la dirección es suya y la puerta es el kernel en su
    // mismo /30; el gateway de la NIC no significa nada para él.
    if red_propia && propia != [0; 4] {
        out.gateway = gw_de_red(propia);
        out.prefix_len = 30;
    }
    out
}

/// Lo que `info` no cuenta: por qué hay o no dirección, de dónde viene, cuánto
/// le queda al lease y a qué DNS se pregunta de verdad.
pub fn detalle() -> soso_abi::NetDetalle {
    let mut out = soso_abi::NetDetalle::default();
    let Some(net) = NET.get() else {
        return out;
    };
    let n = net.lock();
    let enlace = n.backend != BackendKind::Ninguno && n.dev.carrier();
    if enlace {
        out.flags |= soso_abi::NETDET_ENLACE;
    }
    if n.estatica.is_some() {
        out.flags |= soso_abi::NETDET_ESTATICA;
    }
    if n.pref_wifi {
        out.flags |= soso_abi::NETDET_PREF_WIFI;
    }
    out.motivo = if n.backend == BackendKind::Ninguno {
        soso_abi::NET_MOTIVO_SIN_ADAPTADOR
    } else if n.configured {
        if n.estatica.is_some() {
            soso_abi::NET_MOTIVO_ESTATICA
        } else if n.respaldo {
            soso_abi::NET_MOTIVO_RESPALDO
        } else {
            soso_abi::NET_MOTIVO_DHCP
        }
    } else if !enlace && n.backend == BackendKind::Wifi {
        soso_abi::NET_MOTIVO_WIFI_SIN_AUTORIZAR
    } else if !enlace {
        soso_abi::NET_MOTIVO_SIN_ENLACE
    } else {
        soso_abi::NET_MOTIVO_ESPERANDO_DHCP
    };
    if n.configured
        && n.estatica.is_none()
        && let Some(fin) = n.dhcp_expires_at
    {
        let resto_ms = (fin.total_millis() - now().total_millis()).max(0);
        out.flags |= soso_abi::NETDET_LEASE;
        out.lease_secs = u32::try_from(resto_ms / 1000).unwrap_or(u32::MAX);
    }
    for (hueco, servidor) in out.dns.iter_mut().zip(dns::servidores(&n.dns)) {
        *hueco = servidor.octets();
        out.dns_n += 1;
    }
    out
}

/// Texto de `ip` para una pila con dirección (misma redacción en `/bin/ip`).
fn origen_texto(det: &soso_abi::NetDetalle) -> alloc::string::String {
    match det.motivo {
        soso_abi::NET_MOTIVO_ESTATICA => "fija (/etc/red.conf)".into(),
        soso_abi::NET_MOTIVO_RESPALDO => "de respaldo (sin DHCP)".into(),
        _ if det.flags & soso_abi::NETDET_LEASE != 0 => {
            alloc::format!("DHCP, quedan {} s de lease", det.lease_secs)
        }
        _ => "DHCP".into(),
    }
}

/// Texto del comando `ip` (kshell). El binario de userspace imprime lo mismo.
pub fn print_info() {
    let info = info();
    if info.flags & soso_abi::NET_FLAG_PRESENT == 0 {
        println!("ip: sin adaptador de red");
        return;
    }
    let det = detalle();
    let medio = match info.backend {
        soso_abi::NET_BACKEND_WIFI => "wifi",
        _ => "ethernet",
    };
    if info.flags & soso_abi::NET_FLAG_CONFIGURED == 0 {
        match det.motivo {
            soso_abi::NET_MOTIVO_SIN_ENLACE => println!("ip: sin dirección ({medio} sin enlace)"),
            soso_abi::NET_MOTIVO_WIFI_SIN_AUTORIZAR => {
                println!("ip: sin dirección (wifi asociada, sin claves)")
            }
            _ => println!("ip: sin dirección (esperando DHCP)"),
        }
    } else if info.gateway != [0, 0, 0, 0] {
        println!(
            "ip: {}.{}.{}.{}/{} gw {}.{}.{}.{}",
            info.addr[0],
            info.addr[1],
            info.addr[2],
            info.addr[3],
            info.prefix_len,
            info.gateway[0],
            info.gateway[1],
            info.gateway[2],
            info.gateway[3]
        );
    } else {
        println!(
            "ip: {}.{}.{}.{}/{}",
            info.addr[0], info.addr[1], info.addr[2], info.addr[3], info.prefix_len
        );
    }
    println!(
        "  mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}  {medio}",
        info.mac[0], info.mac[1], info.mac[2], info.mac[3], info.mac[4], info.mac[5]
    );
    if info.flags & soso_abi::NET_FLAG_CONFIGURED != 0 {
        println!("  dirección {}", origen_texto(&det));
        if det.dns_n > 0 {
            let mut linea = alloc::string::String::from("  dns");
            for (i, d) in det.dns.iter().take(det.dns_n as usize).enumerate() {
                let coma = if i > 0 { "," } else { "" };
                linea.push_str(&alloc::format!("{coma} {}.{}.{}.{}", d[0], d[1], d[2], d[3]));
            }
            println!("{linea}");
        }
    }
    if det.flags & soso_abi::NETDET_PREF_WIFI != 0 {
        println!("  medio: wifi elegido con wifi connect (`ip medio auto` lo suelta)");
    }
}

/// ¿Se puede poner la IP ya? Cable siempre (el DHCP arranca al subir el
/// enlace); WiFi sólo autorizada.
fn enlace_usable(n: &NetStack) -> bool {
    n.backend == BackendKind::Wired || (n.backend == BackendKind::Wifi && wifi_link_up())
}

/// `ip estatica <a.b.c.d/p> [gw <ip>] [dns <ip>]`: guarda `/etc/red.conf` y
/// aplica la dirección. `-EINVAL` si la orden no vale; `-EIO` si no se pudo
/// guardar (entonces no se aplica nada: lo que se ve es lo que arrancará).
pub fn configurar_estatica(texto: &str) -> Result<(), i64> {
    let e = soso_red_core::parsear_orden(texto).map_err(|_| -soso_abi::EINVAL)?;
    if !guardar_red_conf(&soso_red_core::formatear_red_conf(&e)) {
        return Err(-soso_abi::EIO);
    }
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    let mut n = net.lock();
    n.estatica = Some(e);
    if enlace_usable(&n) {
        reiniciar_ip(&mut n);
    }
    Ok(())
}

/// `ip dhcp`: deja `/etc/red.conf` en `modo=dhcp` y vuelve a pedir lease.
pub fn configurar_dhcp() -> Result<(), i64> {
    if !guardar_red_conf(soso_red_core::RED_CONF_DHCP) {
        return Err(-soso_abi::EIO);
    }
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    let mut n = net.lock();
    n.estatica = None;
    n.dns = [None; 3];
    if enlace_usable(&n) {
        reiniciar_ip(&mut n);
    } else {
        // El socket DHCP vuelve a existir; arrancará con el enlace.
        arrancar_dhcp(&mut n);
        n.dhcp_enabled = false;
    }
    Ok(())
}

/// `ip medio auto`: suelta la preferencia por WiFi. Si el cable tiene enlace y
/// no hay dirección fija, la pila vuelve a él en el acto.
pub fn medio_auto() -> Result<(), i64> {
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    let mut n = net.lock();
    n.pref_wifi = false;
    if n.backend == BackendKind::Wifi
        && n.estatica.is_none()
        && let Some((mac, dev, nombre)) = sondear_cable_nativo()
        && dev.carrier()
    {
        cambiar_dispositivo(&mut n, mac, dev, BackendKind::Wired);
        reiniciar_ip(&mut n);
        println!("net: cable con enlace — vuelvo a ethernet ({nombre})");
    }
    Ok(())
}

/// Comando `ip` de la kernel-shell. El binario de userspace habla lo mismo por
/// `SYS_NETCFG`.
pub fn ip_cmd(args: &[&str]) {
    match args {
        [] => print_info(),
        ["estatica", resto @ ..] => {
            let texto = resto.join(" ");
            if let Err(e) = soso_red_core::parsear_orden(&texto) {
                println!("ip: {}", e.texto());
                return;
            }
            match configurar_estatica(&texto) {
                Ok(()) => print_info(),
                Err(e) => println!("ip: no pude guardar {} (errno {})", soso_red_core::RED_CONF, -e),
            }
        }
        ["dhcp"] => match configurar_dhcp() {
            Ok(()) => println!("ip: DHCP (guardado en {})", soso_red_core::RED_CONF),
            Err(e) => println!("ip: no pude guardar {} (errno {})", soso_red_core::RED_CONF, -e),
        },
        ["medio", "auto"] => {
            let _ = medio_auto();
            print_info();
        }
        _ => println!("uso: ip | ip estatica <a.b.c.d/p> [gw <ip>] [dns <ip>] | ip dhcp | ip medio auto"),
    }
}

/// Para `SYS_ESPERAR`: ¿un `read` (o un `accept`, si es un listener) del slot
/// volvería ya? Datos, fin de flujo o conexión pendiente. Un slot que no existe
/// cuenta como listo; con el candado de red ocupado, como no listo (se vuelve a
/// mirar en la pasada siguiente).
/// `shutdown(Write)`: manda fin de flujo y deja seguir leyendo. En smoltcp es
/// `close()` (FIN, la recepción sigue abierta); en loopback, la marca de fin.
pub fn tcp_shutdown_write(slot: usize) -> Result<(), i64> {
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    let mut n = net.lock();
    let NetStack { sockets, user_tcp, .. } = &mut *n;
    let e = user_tcp.entries.get(slot).and_then(|e| e.as_ref()).ok_or(-soso_abi::EBADF)?;
    if e.role != tcp_user::TcpRole::Connected || e.loop_listener {
        return Err(-soso_abi::ENOTCONN);
    }
    if e.loopback {
        if let Some(pair) = e.loop_pair {
            loopback::fin_side(pair, e.loop_side);
        }
        return Ok(());
    }
    sockets.get_mut::<tcp::Socket>(e.handle).close();
    Ok(())
}

/// ¿Escribir en `slot` volvería sin dormir? Conectando todavía, no: es lo que
/// espera un `connect` no bloqueante. Cerrado o fallido, sí (daría error).
pub fn tcp_escribible(slot: usize) -> bool {
    let Some(net) = NET.get() else { return true };
    let Some(n) = net.try_lock() else { return false };
    let Some(entry) = n.user_tcp.entries.get(slot).and_then(|e| e.as_ref()) else {
        return true;
    };
    if entry.closed {
        return true;
    }
    if entry.loop_listener || entry.role == tcp_user::TcpRole::Listening {
        return false;
    }
    if entry.loopback {
        return match entry.loop_pair {
            Some(pair) => loopback::escribible(pair, entry.loop_side),
            None => true,
        };
    }
    let s = n.sockets.get::<tcp::Socket>(entry.handle);
    match s.state() {
        tcp::State::SynSent | tcp::State::SynReceived => false,
        _ => s.can_send() || !s.may_send(),
    }
}

pub fn tcp_legible(slot: usize) -> bool {
    let Some(net) = NET.get() else { return true };
    let Some(n) = net.try_lock() else { return false };
    let Some(entry) = n.user_tcp.entries.get(slot).and_then(|e| e.as_ref()) else {
        return true;
    };
    if entry.closed {
        return true;
    }
    if entry.loop_listener || entry.role == tcp_user::TcpRole::Listening {
        return !entry.pending.is_empty()
            || tcp_user::tiene_conexion(&n.sockets, entry.handle);
    }
    if entry.loopback {
        return match entry.loop_pair {
            Some(pair) => loopback::legible(pair, entry.loop_side),
            None => true,
        };
    }
    let s = n.sockets.get::<tcp::Socket>(entry.handle);
    s.can_recv() || !s.may_recv()
}

pub fn tcp_listener_ready(slot: usize) -> bool {
    let Some(net) = NET.get() else { return false };
    // Ver la nota de `tcp_is_connected`.
    let Some(n) = net.try_lock() else { return false };
    let Some(entry) = n.user_tcp.entries.get(slot).and_then(|e| e.as_ref()) else {
        return false;
    };
    // Loopback **o** conexión externa establecida: un listener de userspace
    // sirve a las dos (T54). Un slot puramente de loopback no tiene socket
    // smoltcp en uso; `tiene_conexion` no lo toma por una conexión real.
    entry.loop_listener && !entry.closed && (!entry.pending.is_empty()
        || tcp_user::tiene_conexion(&n.sockets, entry.handle))
}

// ---- UDP de userspace ----

fn ip_interfaz(n: &NetStack) -> [u8; 4] {
    n.iface
        .ip_addrs()
        .iter()
        .find_map(|c| match c.address() {
            IpAddress::Ipv4(v4) => Some(v4.octets()),
        })
        .unwrap_or([0; 4])
}

/// `SYS_UDP_BIND`: ocupa un slot ligado a `local`.
pub fn udp_bind(local: soso_abi::SockAddr) -> Result<usize, i64> {
    memory::retry_busy(|| udp_bind_once(local))
}

fn udp_bind_once(local: soso_abi::SockAddr) -> Result<usize, i64> {
    let contenedor = crate::task::current_contenedor();
    // IP propia (C5): un bind a 0.0.0.0 dentro de un contenedor con IP va
    // forzado a esa dirección, como el `listen` de TCP.
    let ip_propia = crate::task::current_ip();
    let red_propia = crate::task::current_red_propia();
    let publicados_udp = crate::task::current_publicados_udp();
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    let mut n = net.lock();
    let propia = ip_interfaz(&n);
    retirar_redes_extintas(&mut n);
    let alias = n.redes_contenedor.iter().any(|r| !r.propio && r.ip == local.addr);
    if local.addr != [0; 4] && local.addr[0] != 127 {
        // A container with an assigned address may not bind a host or
        // another container's alias. Shared-network containers may bind
        // the host address, but never someone else's registered alias.
        let valida = if contenedor != 0 && ip_propia != [0; 4] {
            local.addr == ip_propia
        } else if contenedor != 0 {
            local.addr == propia
        } else {
            local.addr == propia || alias
        };
        if !valida {
            return Err(-soso_abi::EADDRNOTAVAIL);
        }
    }
    let addr_efectiva = if local.addr == [0; 4] && ip_propia != [0; 4] {
        ip_propia
    } else {
        local.addr
    };
    // Con red propia, un socket sobre su IP no se asoma al cable: sólo vive en
    // la subred virtual y sale por el NAT de `udp_send_to`.
    let solo_local = red_propia && addr_efectiva == ip_propia;
    let NetStack { sockets, user_udp, .. } = &mut *n;
    let publication = if solo_local {
        publicados_udp.iter().find(|(_, cont_port)| *cont_port == local.port).map(|&(host, _)| host)
    } else { None };
    if publication.is_some_and(|port| user_udp.puerto_externo_ocupado(port)) {
        return Err(-soso_abi::EADDRINUSE);
    }
    let slot = user_udp.bind(sockets, addr_efectiva, local.port, contenedor, solo_local)?;
    if solo_local {
        if let Some(host_port) = publication {
            let (socket,charge)=match udp_user::socket_with_buffers(contenedor){
                Ok(value)=>value,
                Err(e)=>{
                    udp_user::REFERENCIAS[slot].store(0,core::sync::atomic::Ordering::Release);
                    user_udp.free(sockets,slot);return Err(e);
                }
            };
            let h=sockets.add(socket);
            if sockets.get_mut::<smoltcp::socket::udp::Socket>(h).bind(host_port).is_err() {
                sockets.remove(h);
                udp_user::REFERENCIAS[slot].store(0,core::sync::atomic::Ordering::Release);
                user_udp.free(sockets, slot);
                return Err(-soso_abi::EADDRINUSE);
            }
            let e=user_udp.entries[slot].as_mut().unwrap();
            e.publicado=Some((h,host_port,None));
            e.publication_charge=Some(charge);
        }
    }
    Ok(slot)
}

/// Un descriptor más apunta a `slot`. Sin candados.
pub fn udp_ref(slot: usize) {
    if let Some(r) = udp_user::REFERENCIAS.get(slot) {
        r.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
    }
}

/// Cierra un descriptor UDP; el socket se libera con el último.
pub fn udp_close(slot: usize) {
    if let Some(r) = udp_user::REFERENCIAS.get(slot) {
        let antes = r
            .fetch_update(
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
                |n| Some(n.saturating_sub(1)),
            )
            .unwrap_or(0);
        if antes > 1 {
            return;
        }
    }
    if let Some(net) = NET.get() {
        let mut n = net.lock();
        let NetStack { sockets, user_udp, .. } = &mut *n;
        user_udp.free(sockets, slot);
    }
}

/// Dirección local de un socket UDP, tal como se ligó (`0.0.0.0` incluida).
pub fn udp_local(slot: usize) -> Result<soso_abi::SockAddr, i64> {
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    let n = net.lock();
    let e = n.user_udp.entries.get(slot).and_then(|e| e.as_ref()).ok_or(-soso_abi::EBADF)?;
    // For NIC-backed sockets report the real binding, not a second copy
    // of the requested identity. Local/NAT-only sockets keep their virtual IP.
    if let Some(h) = e.handle {
        let endpoint = n.sockets.get::<smoltcp::socket::udp::Socket>(h).endpoint();
        let addr = match endpoint.addr {
            Some(IpAddress::Ipv4(v4)) => v4.octets(),
            None => [0; 4],
        };
        return Ok(soso_abi::SockAddr { addr, port: endpoint.port, _pad: 0 });
    }
    Ok(soso_abi::SockAddr { addr: e.ip, port: e.puerto, _pad: 0 })
}

/// `SYS_UDP_SEND_TO`. Corre en la syscall (sin `PROCS`): coge la red.
pub fn udp_send_to(slot: usize, datos: &[u8], destino: soso_abi::SockAddr) -> Result<u64, i64> {
    memory::retry_busy(|| udp_send_once(slot, datos, destino))
}

fn udp_send_once(slot: usize, datos: &[u8], destino: soso_abi::SockAddr) -> Result<u64, i64> {
    if destino.port == 0 {
        return Err(-soso_abi::EINVAL);
    }
    // El contenedor del remitente se lee antes del candado de red: la
    // entrega local sólo cruza dentro del mismo contenedor (socker C3).
    // Es el del socket, no el del proceso que envía: un fd pasado a otro
    // contenedor seguiría entregando como su dueño.
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    {
        let mut n = net.lock();
        let propia = ip_interfaz(&n);
        retirar_redes_extintas(&mut n);
        let red_destino = n.redes_contenedor.iter().find(|r| r.ip == destino.addr);
        // En una IP alias, el UDP puede corresponder a cualquiera de las
        // semillas vivas que comparten esa dirección.
        if let Some(red) = red_destino {
            let emisor = n.user_udp.entries.get(slot).and_then(Option::as_ref).ok_or(-soso_abi::EBADF)?;
            if !visible(&n.redes_contenedor, emisor.contenedor, red) {
                return Err(-soso_abi::ENETUNREACH);
            }
        }
        let destino_privado = red_destino.is_some_and(|r| r.propio);
        let es_ip_contenedor = red_destino.is_some();
        let NetStack { sockets, user_udp, redes_contenedor: redes, .. } = &mut *n;
        let e = user_udp.entries.get(slot).and_then(|e| e.as_ref()).ok_or(-soso_abi::EBADF)?;
        let (handle, ip, puerto, contenedor, red_propia) =
            (e.handle, e.ip, e.puerto, e.contenedor, e.red_propia);
        if let Some((publicado, _, Some(peer))) = e.publicado {
            if destino.addr == match peer.addr { IpAddress::Ipv4(v4) => v4.octets() } && destino.port == peer.port {
                if datos.len() > udp_user::MAX_RED { return Err(-soso_abi::EMSGSIZE); }
                let ep = IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::from(match peer.addr { IpAddress::Ipv4(v4) => v4.octets() })), peer.port);
                match sockets.get_mut::<smoltcp::socket::udp::Socket>(publicado).send_slice(datos, ep) {
                    Ok(()) => { drop(n); poll(); return Ok(datos.len() as u64); }
                    Err(smoltcp::socket::udp::SendError::BufferFull) => return Err(-soso_abi::EAGAIN),
                    Err(smoltcp::socket::udp::SendError::Unaddressable) => return Err(-soso_abi::ENETUNREACH),
                }
            }
        }
        let es_host = propia != [0; 4] && destino.addr == propia;
        let es_puerta = red_propia && destino.addr == gw_de_red(ip);
        let local = destino.addr[0] == 127
            || es_host || es_puerta || es_ip_contenedor;
        if local {
            if datos.len() > udp_user::MAX_LOCAL {
                return Err(-soso_abi::EMSGSIZE);
            }
            // El remitente se ve con la IP por la que se le habló.
            let origen_ip = if destino.addr[0] == 127 {
                [127, 0, 0, 1]
            } else if ip == [0; 4] {
                // Sin IP ligada: la propia del contenedor remitente si la
                // tiene (C5), o la de la interfaz.
                // The live network registry already carries this identity.
                // Never take PROCS while holding NET (scheduler uses reverse order).
                let del_remitente = redes.iter()
                    .find(|r| r.semilla == contenedor).map(|r| r.ip);
                del_remitente.unwrap_or(propia)
            } else {
                ip
            };
            let origen = soso_abi::SockAddr { addr: origen_ip, port: puerto, _pad: 0 };
            // Hacia la IP alias (C5) o la subred propia (C7) de otro
            // contenedor la entrega no exige mismo contenedor: la IP destino
            // ya identifica al dueño. Al resto manda el filtro de C3.
            let acepta = |dueño, ligada: [u8; 4], privada| {
                if destino_privado {
                    return privada && ligada == destino.addr;
                }
                if es_ip_contenedor {
                    return ligada == destino.addr
                        && redes.iter().any(|r| r.ip == destino.addr && r.semilla == dueño);
                }
                let cont_entrega = if es_puerta || red_propia && es_host { 0 } else { contenedor };
                dueño == cont_entrega
                    && (ligada == [0; 4] || ligada == destino.addr
                        || destino.addr[0] == 127 && ligada[0] == 127)
            };
            user_udp.entregar(destino.port, origen, datos, acepta)?;
            return Ok(datos.len() as u64);
        }
        // Sin handle de smoltcp: 127.x, o la IP de una subred propia (C7).
        // Fuera de un contenedor con red propia no hay por dónde salir; dentro,
        // el primer envío crea el socket NAT del host.
        let h = match handle {
            Some(h) => h,
            None if red_propia => user_udp.asegurar_nat(sockets, slot)?,
            None => return Err(-soso_abi::ENETUNREACH),
        };
        if datos.len() > udp_user::MAX_RED {
            return Err(-soso_abi::EMSGSIZE);
        }
        let ep = IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::from(destino.addr)), destino.port);
        match sockets.get_mut::<smoltcp::socket::udp::Socket>(h).send_slice(datos, ep) {
            Ok(()) => {}
            Err(smoltcp::socket::udp::SendError::BufferFull) => return Err(-soso_abi::EAGAIN),
            Err(smoltcp::socket::udp::SendError::Unaddressable) => return Err(-soso_abi::ENETUNREACH),
        }
    }
    // Que salga ya, no en la próxima vuelta de quien sondee la red.
    poll();
    Ok(datos.len() as u64)
}

/// Un datagrama para `slot`, copiado a `buf` en `space`. `Ok(None)` = nada
/// todavía (o la red ocupada si `esperar_candado` es falso: el planificador
/// pregunta con `PROCS` cogido y no puede dormir en la red).
pub fn udp_try_recv(
    slot: usize,
    space: &crate::task::addrspace::AddrSpace,
    buf: u64,
    len: u64,
    origen_out: u64,
    esperar_candado: bool,
) -> Result<Option<u64>, i64> {
    let net = NET.get().ok_or(-soso_abi::EIO)?;
    let mut n = if esperar_candado {
        net.lock()
    } else {
        match net.try_lock() {
            Some(n) => n,
            None => return Ok(None),
        }
    };
    let NetStack { sockets, user_udp, .. } = &mut *n;
    let e = user_udp.entries.get_mut(slot).and_then(|e| e.as_mut()).ok_or(-soso_abi::EBADF)?;
    let copiar = |datos: &[u8], origen: soso_abi::SockAddr| -> Result<Option<u64>, i64> {
        let k = datos.len().min(len as usize);
        crate::task::uaccess::copy_to_space(space, buf, &datos[..k])?;
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&origen as *const soso_abi::SockAddr).cast::<u8>(),
                core::mem::size_of::<soso_abi::SockAddr>(),
            )
        };
        crate::task::uaccess::copy_to_space(space, origen_out, bytes)?;
        Ok(Some(k as u64))
    };
    if let Some((origen, datos, _charge)) = e.cola.pop_front() {
        return copiar(&datos, origen);
    }
    let Some(h) = e.handle else { return Ok(None) };
    let s = sockets.get_mut::<smoltcp::socket::udp::Socket>(h);
    match s.recv() {
        Ok((datos, meta)) => {
            let origen = soso_abi::SockAddr {
                addr: match meta.endpoint.addr {
                    IpAddress::Ipv4(v4) => v4.octets(),
                },
                port: meta.endpoint.port,
                _pad: 0,
            };
            copiar(datos, origen)
        }
        Err(_) => Ok(None),
    }
}

/// Para `SYS_ESPERAR` y el planificador: nunca bloquea en la red.
pub fn udp_legible(slot: usize) -> bool {
    let Some(net) = NET.get() else { return true };
    let Some(n) = net.try_lock() else { return false };
    match n.user_udp.entries.get(slot).and_then(|e| e.as_ref()) {
        Some(e) => udp_user::legible(e, &n.sockets),
        None => true,
    }
}
