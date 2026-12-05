//! Adaptadores PHY → trait `Device` de smoltcp (virtio-net, e1000e o rtl8169).

#[cfg(feature = "drv-e1000e")]
use crate::drivers::e1000e;
#[cfg(feature = "drv-rtl8169")]
use crate::drivers::rtl8169;
#[cfg(feature = "drv-virtio-net")]
use crate::drivers::virtio_net::{BUF_LEN, NET};
use smoltcp::phy::{Checksum, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant;
#[cfg(feature = "drv-virtio-net")]
use virtio_drivers::device::net::RxBuffer;

#[cfg(feature = "drv-virtio-net")]
pub struct SmolDev;

#[cfg(feature = "drv-virtio-net")]
pub struct SmolRx(RxBuffer);
#[cfg(feature = "drv-virtio-net")]
pub struct SmolTx;

#[cfg(feature = "drv-virtio-net")]
impl Device for SmolDev {
    type RxToken<'a> = SmolRx;
    type TxToken<'a> = SmolTx;

    fn receive(&mut self, _ts: Instant) -> Option<(SmolRx, SmolTx)> {
        let mut nic = NET.get()?.lock();
        match nic.receive() {
            Ok(buf) => Some((SmolRx(buf), SmolTx)),
            Err(_) => None,
        }
    }

    fn transmit(&mut self, _ts: Instant) -> Option<SmolTx> {
        let nic = NET.get()?.lock();
        if nic.can_send() {
            Some(SmolTx)
        } else {
            None
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        virtio_caps()
    }
}

#[cfg(feature = "drv-virtio-net")]
impl RxToken for SmolRx {
    fn consume<R, F>(mut self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        let r = f(self.0.packet_mut());
        if let Some(nic) = NET.get() {
            nic.lock().recycle_rx_buffer(self.0).ok();
        }
        r
    }
}

#[cfg(feature = "drv-virtio-net")]
impl TxToken for SmolTx {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut nic = NET.get().expect("tx sin nic").lock();
        let mut tx = nic.new_tx_buffer(len.min(BUF_LEN));
        let r = f(tx.packet_mut());
        nic.send(tx).ok();
        r
    }
}

// ---- lx-wifi (Intel AX211 vía lxdde) ----

#[cfg(feature = "lxdde")]
pub struct LxWifiDev;

static ULTIMA_TRAMA_DIR: core::sync::atomic::AtomicU8 =
    core::sync::atomic::AtomicU8::new(0);
static ULTIMA_TRAMA_PTR: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static ULTIMA_TRAMA_LEN: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

#[cfg(feature = "lxdde")]
fn anotar_trama(dir: u8, ptr: u64, len: usize) {
    ULTIMA_TRAMA_PTR.store(ptr, core::sync::atomic::Ordering::Relaxed);
    ULTIMA_TRAMA_LEN.store(len as u64, core::sync::atomic::Ordering::Relaxed);
    ULTIMA_TRAMA_DIR.store(dir, core::sync::atomic::Ordering::Relaxed);
}

/// Última trama entregada a smoltcp: `(R|T, ptr, len)`. `dir == 0` si no hubo.
pub fn ultima_trama() -> (u8, u64, u64) {
    (
        ULTIMA_TRAMA_DIR.load(core::sync::atomic::Ordering::Relaxed),
        ULTIMA_TRAMA_PTR.load(core::sync::atomic::Ordering::Relaxed),
        ULTIMA_TRAMA_LEN.load(core::sync::atomic::Ordering::Relaxed),
    )
}

/// Tramas que smoltcp dio por enviadas y el driver rechazó: `TxToken` no
/// tiene forma de devolver el error.
#[cfg(feature = "lxdde")]
static WIFI_TX_ERR: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

#[cfg(feature = "lxdde")]
pub fn wifi_tx_errores() -> u64 {
    WIFI_TX_ERR.load(core::sync::atomic::Ordering::Relaxed)
}

#[cfg(feature = "lxdde")]
pub struct LxWifiRx {
    buf: [u8; 2048],
    len: usize,
}

#[cfg(feature = "lxdde")]
pub struct LxWifiTx;

#[cfg(feature = "lxdde")]
impl Device for LxWifiDev {
    type RxToken<'a> = LxWifiRx;
    type TxToken<'a> = LxWifiTx;

    fn receive(&mut self, _ts: Instant) -> Option<(LxWifiRx, LxWifiTx)> {
        crate::lxdde::poll();
        let mut buf = [0u8; 2048];
        let len = crate::lxdde::wifi_receive(&mut buf)?;
        Some((LxWifiRx { buf, len }, LxWifiTx))
    }

    fn transmit(&mut self, _ts: Instant) -> Option<LxWifiTx> {
        if crate::lxdde::wifi_can_send() {
            Some(LxWifiTx)
        } else {
            None
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        wifi_caps()
    }
}

#[cfg(feature = "lxdde")]
impl RxToken for LxWifiRx {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        let frame = &self.buf[..self.len];
        anotar_trama(b'R', frame.as_ptr() as u64, frame.len());
        let r = f(frame);
        crate::mm::heap::vigilar_huecos("rx-consumido");
        r
    }
}

#[cfg(feature = "lxdde")]
impl TxToken for LxWifiTx {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = [0u8; 2048];
        let n = len.min(buf.len());
        let frame = &mut buf[..n];
        anotar_trama(b'T', frame.as_ptr() as u64, frame.len());
        let r = f(frame);
        if crate::lxdde::wifi_send(&buf[..n]).is_err() {
            WIFI_TX_ERR.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        crate::mm::heap::vigilar_huecos("tx-consumido");
        r
    }
}

// ---- lx-e1000e (driver Linux vía lxdde) ----

#[cfg(feature = "lxdde")]
pub struct LxE1000Dev;

#[cfg(feature = "lxdde")]
pub struct LxE1000Rx {
    buf: [u8; 2048],
    len: usize,
}

#[cfg(feature = "lxdde")]
pub struct LxE1000Tx;

#[cfg(feature = "lxdde")]
impl Device for LxE1000Dev {
    type RxToken<'a> = LxE1000Rx;
    type TxToken<'a> = LxE1000Tx;

    fn receive(&mut self, _ts: Instant) -> Option<(LxE1000Rx, LxE1000Tx)> {
        crate::lxdde::poll_rx();
        let mut buf = [0u8; 2048];
        let len = crate::lxdde::e1000e_receive(&mut buf)?;
        Some((LxE1000Rx { buf, len }, LxE1000Tx))
    }

    fn transmit(&mut self, _ts: Instant) -> Option<LxE1000Tx> {
        if crate::lxdde::e1000e_can_send() {
            Some(LxE1000Tx)
        } else {
            None
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        e1000_caps()
    }
}

#[cfg(feature = "lxdde")]
impl RxToken for LxE1000Rx {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.buf[..self.len])
    }
}

#[cfg(feature = "lxdde")]
impl TxToken for LxE1000Tx {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = [0u8; 2048];
        let n = len.min(buf.len());
        let r = f(&mut buf[..n]);
        let _ = crate::lxdde::e1000e_send(&buf[..n]);
        r
    }
}

// ---- e1000e nativo ----

#[cfg(feature = "drv-e1000e")]
pub struct E1000Dev;

#[cfg(feature = "drv-e1000e")]
pub struct E1000Rx {
    buf: [u8; 2048],
    len: usize,
}

#[cfg(feature = "drv-e1000e")]
pub struct E1000Tx;

#[cfg(feature = "drv-e1000e")]
impl Device for E1000Dev {
    type RxToken<'a> = E1000Rx;
    type TxToken<'a> = E1000Tx;

    fn receive(&mut self, _ts: Instant) -> Option<(E1000Rx, E1000Tx)> {
        let mut buf = [0u8; 2048];
        let len = e1000e::receive(&mut buf)?;
        Some((E1000Rx { buf, len }, E1000Tx))
    }

    fn transmit(&mut self, _ts: Instant) -> Option<E1000Tx> {
        if e1000e::can_send() {
            Some(E1000Tx)
        } else {
            None
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        e1000_caps()
    }
}

#[cfg(feature = "drv-e1000e")]
impl RxToken for E1000Rx {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.buf[..self.len])
    }
}

#[cfg(feature = "drv-e1000e")]
impl TxToken for E1000Tx {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = [0u8; 2048];
        let n = len.min(buf.len());
        let r = f(&mut buf[..n]);
        let _ = e1000e::send(&buf[..n]);
        r
    }
}

/// Backend de red elegido en `net::init`.
///
/// `Ninguno` no es un hueco: la pila se monta igual sin NIC para que exista la
/// tabla TCP de usuario, y con ella el loopback de `127.0.0.1` (askd). Sin esto,
/// `tcp_listen` devolvía EIO en una máquina sin driver de red y `ask` no
/// levantaba nunca (placa real, 2026-08-31).
pub enum NicDev {
    Ninguno,
    #[cfg(feature = "drv-virtio-net")]
    Virtio(SmolDev),
    #[cfg(feature = "drv-e1000e")]
    E1000e(E1000Dev),
    #[cfg(feature = "drv-rtl8169")]
    Rtl8169(Rtl8169Dev),
    #[cfg(feature = "lxdde")]
    LxE1000e(LxE1000Dev),
    #[cfg(feature = "lxdde")]
    LxWifi(LxWifiDev),
}

impl NicDev {
    /// ¿Tiene enlace? Cable con carrier, WiFi autorizada. Lo que el driver no
    /// sabe decir (virtio, el puerto lxdde del e1000e) cuenta como arriba.
    pub fn carrier(&self) -> bool {
        match self {
            NicDev::Ninguno => false,
            #[cfg(feature = "drv-virtio-net")]
            NicDev::Virtio(_) => true,
            #[cfg(feature = "drv-e1000e")]
            NicDev::E1000e(_) => crate::drivers::e1000e::link_up(),
            #[cfg(feature = "drv-rtl8169")]
            NicDev::Rtl8169(_) => crate::drivers::rtl8169::link_up(),
            #[cfg(feature = "lxdde")]
            NicDev::LxE1000e(_) => true,
            #[cfg(feature = "lxdde")]
            NicDev::LxWifi(_) => crate::lxdde::wifi_authorized(),
        }
    }

    /// Fallback 10.0.2.x solo en NICs de QEMU (virtio/e1000e). El Realtek de placa
    /// espera DHCP de verdad, como el WiFi.
    pub fn fallback_slirp(&self) -> bool {
        match self {
            #[cfg(feature = "drv-virtio-net")]
            NicDev::Virtio(_) => true,
            #[cfg(feature = "drv-e1000e")]
            NicDev::E1000e(_) => crate::drivers::e1000e::is_qemu_emulated(),
            #[cfg(feature = "lxdde")]
            NicDev::LxE1000e(_) => true,
            _ => false,
        }
    }
}

impl Device for NicDev {
    type RxToken<'a> = NicRx;
    type TxToken<'a> = NicTx;

    fn receive(&mut self, ts: Instant) -> Option<(NicRx, NicTx)> {
        match self {
            NicDev::Ninguno => None,
            #[cfg(feature = "drv-virtio-net")]
            NicDev::Virtio(d) => d.receive(ts).map(|(r, t)| (NicRx::Virtio(r), NicTx::Virtio(t))),
            #[cfg(feature = "drv-e1000e")]
            NicDev::E1000e(d) => d.receive(ts).map(|(r, t)| (NicRx::E1000e(r), NicTx::E1000e(t))),
            #[cfg(feature = "drv-rtl8169")]
            NicDev::Rtl8169(d) => d.receive(ts).map(|(r, t)| (NicRx::Rtl8169(r), NicTx::Rtl8169(t))),
            #[cfg(feature = "lxdde")]
            NicDev::LxE1000e(d) => d.receive(ts).map(|(r, t)| (NicRx::LxE1000e(r), NicTx::LxE1000e(t))),
            #[cfg(feature = "lxdde")]
            NicDev::LxWifi(d) => d.receive(ts).map(|(r, t)| (NicRx::LxWifi(r), NicTx::LxWifi(t))),
        }
    }

    fn transmit(&mut self, ts: Instant) -> Option<NicTx> {
        match self {
            NicDev::Ninguno => None,
            #[cfg(feature = "drv-virtio-net")]
            NicDev::Virtio(d) => d.transmit(ts).map(NicTx::Virtio),
            #[cfg(feature = "drv-e1000e")]
            NicDev::E1000e(d) => d.transmit(ts).map(NicTx::E1000e),
            #[cfg(feature = "drv-rtl8169")]
            NicDev::Rtl8169(d) => d.transmit(ts).map(NicTx::Rtl8169),
            #[cfg(feature = "lxdde")]
            NicDev::LxE1000e(d) => d.transmit(ts).map(NicTx::LxE1000e),
            #[cfg(feature = "lxdde")]
            NicDev::LxWifi(d) => d.transmit(ts).map(NicTx::LxWifi),
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = self.caps_del_driver();
        let r = self.rafaga_en_uso();
        caps.max_burst_size = if r == 0 { None } else { Some(r) };
        caps
    }
}

/// Ráfaga rebajada sola por pérdidas de recepción (`net::vigilar_perdidas`);
/// 0 = ninguna. Se olvida al cambiar de tarjeta y con `ip rafaga auto`.
pub static RAFAGA_AJUSTADA: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Ráfaga fijada con `ip rafaga N` (`SYS_NETCFG`/`NETCFG_RAFAGA`); 0 = la que
/// declara el driver. smoltcp recorta la ventana TCP que anunciamos a
/// ráfaga × MSS, así que esto decide cuánto puede tener el otro en vuelo.
/// **Sólo se aplica al rehacer la `Interface`** (`net::rehacer_interfaz`):
/// smoltcp copia las capacidades al crearla y no las vuelve a leer.
pub static RAFAGA_FORZADA: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

impl NicDev {
    /// Nombre para el registro.
    pub fn nombre(&self) -> &'static str {
        match self {
            NicDev::Ninguno => "ninguna",
            #[cfg(feature = "drv-virtio-net")]
            NicDev::Virtio(_) => "virtio-net",
            #[cfg(feature = "drv-e1000e")]
            NicDev::E1000e(_) => "e1000e",
            #[cfg(feature = "drv-rtl8169")]
            NicDev::Rtl8169(_) => "rtl8169",
            #[cfg(feature = "lxdde")]
            NicDev::LxE1000e(_) => "lx-e1000e",
            #[cfg(feature = "lxdde")]
            NicDev::LxWifi(_) => "lx-wifi",
        }
    }

    /// Ráfaga que declara el driver (0 = sin límite).
    pub fn rafaga_del_driver(&self) -> usize {
        self.caps_del_driver().max_burst_size.unwrap_or(0)
    }

    /// La que manda: la de `ip rafaga`, si no la rebajada por pérdidas, si no
    /// la del driver.
    pub fn rafaga_en_uso(&self) -> usize {
        use core::sync::atomic::Ordering::Relaxed;
        let forzada = RAFAGA_FORZADA.load(Relaxed);
        let ajustada = RAFAGA_AJUSTADA.load(Relaxed);
        if forzada != 0 {
            forzada
        } else if ajustada != 0 {
            ajustada
        } else {
            self.rafaga_del_driver()
        }
    }

    /// Tramas perdidas en recepción desde el arranque, si la tarjeta lo sabe.
    /// virtio-net no pierde (QEMU retiene); rtl8169 no tiene contador leído.
    pub fn perdidas_rx(&self) -> Option<u64> {
        match self {
            #[cfg(feature = "drv-e1000e")]
            NicDev::E1000e(_) => e1000e::perdidas_rx(),
            #[cfg(feature = "lxdde")]
            NicDev::LxWifi(_) => Some(crate::lxdde::wifi::perdidas_rx()),
            _ => None,
        }
    }

    fn caps_del_driver(&self) -> DeviceCapabilities {
        match self {
            NicDev::Ninguno => eth_caps(),
            #[cfg(feature = "drv-virtio-net")]
            NicDev::Virtio(_) => virtio_caps(),
            #[cfg(feature = "drv-e1000e")]
            NicDev::E1000e(_) => e1000_caps(),
            #[cfg(feature = "drv-rtl8169")]
            NicDev::Rtl8169(_) => e1000_caps(),
            #[cfg(feature = "lxdde")]
            NicDev::LxE1000e(_) => e1000_caps(),
            #[cfg(feature = "lxdde")]
            NicDev::LxWifi(_) => wifi_caps(),
        }
    }
}

pub enum NicRx {
    #[cfg(feature = "drv-virtio-net")]
    Virtio(SmolRx),
    #[cfg(feature = "drv-e1000e")]
    E1000e(E1000Rx),
    #[cfg(feature = "drv-rtl8169")]
    Rtl8169(Rtl8169Rx),
    #[cfg(feature = "lxdde")]
    LxE1000e(LxE1000Rx),
    #[cfg(feature = "lxdde")]
    LxWifi(LxWifiRx),
}

pub enum NicTx {
    #[cfg(feature = "drv-virtio-net")]
    Virtio(SmolTx),
    #[cfg(feature = "drv-e1000e")]
    E1000e(E1000Tx),
    #[cfg(feature = "drv-rtl8169")]
    Rtl8169(Rtl8169Tx),
    #[cfg(feature = "lxdde")]
    LxE1000e(LxE1000Tx),
    #[cfg(feature = "lxdde")]
    LxWifi(LxWifiTx),
}

/// Tramas y bytes que han pasado por la tarjeta (`NETCFG_CONTADORES`).
pub static RX_TRAMAS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static RX_BYTES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static TX_TRAMAS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static TX_BYTES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

impl RxToken for NicRx {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        use core::sync::atomic::Ordering::Relaxed;
        let f = |b: &[u8]| {
            RX_TRAMAS.fetch_add(1, Relaxed);
            RX_BYTES.fetch_add(b.len() as u64, Relaxed);
            f(b)
        };
        match self {
            #[cfg(feature = "drv-virtio-net")]
            NicRx::Virtio(t) => t.consume(f),
            #[cfg(feature = "drv-e1000e")]
            NicRx::E1000e(t) => t.consume(f),
            #[cfg(feature = "drv-rtl8169")]
            NicRx::Rtl8169(t) => t.consume(f),
            #[cfg(feature = "lxdde")]
            NicRx::LxE1000e(t) => t.consume(f),
            #[cfg(feature = "lxdde")]
            NicRx::LxWifi(t) => t.consume(f),
        }
    }
}

impl TxToken for NicTx {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        use core::sync::atomic::Ordering::Relaxed;
        TX_TRAMAS.fetch_add(1, Relaxed);
        TX_BYTES.fetch_add(len as u64, Relaxed);
        match self {
            #[cfg(feature = "drv-virtio-net")]
            NicTx::Virtio(t) => t.consume(len, f),
            #[cfg(feature = "drv-e1000e")]
            NicTx::E1000e(t) => t.consume(len, f),
            #[cfg(feature = "drv-rtl8169")]
            NicTx::Rtl8169(t) => t.consume(len, f),
            #[cfg(feature = "lxdde")]
            NicTx::LxE1000e(t) => t.consume(len, f),
            #[cfg(feature = "lxdde")]
            NicTx::LxWifi(t) => t.consume(len, f),
        }
    }
}

fn eth_caps() -> DeviceCapabilities {
    let mut caps = DeviceCapabilities::default();
    caps.medium = Medium::Ethernet;
    caps.max_transmission_unit = 1514;
    caps.max_burst_size = Some(1);
    caps.checksum.ipv4 = Checksum::Both;
    caps.checksum.tcp = Checksum::Both;
    caps.checksum.icmpv4 = Checksum::Both;
    #[cfg(feature = "drv-virtio-net")]
    let _ = BUF_LEN;
    caps
}

/// virtio-net: la ventana TCP que anunciamos cabe en la cola de recepción.
///
/// Con `eth_caps` (ráfaga de 1) smoltcp recortaba la ventana a **un segmento**
/// (~2,9 KB con la escala), y el emisor mandaba uno, esperaba el ACK del
/// siguiente `poll` y así: 80 KB/s de bajada en QEMU con KVM (2026-12-03,
/// medido con `SOSO_QEMU_PCAP`). Si la ráfaga desbordara la cola, QEMU retiene
/// los paquetes hasta que reponemos búferes: no se pierden.
#[cfg(feature = "drv-virtio-net")]
fn virtio_caps() -> DeviceCapabilities {
    let mut caps = eth_caps();
    caps.max_burst_size = Some(crate::drivers::virtio_net::QUEUE_SIZE);
    caps
}

/// 45 × 1460 B ya no cabe en el campo de ventana de 16 bits: con ella smoltcp
/// no recorta y la ventana es el búfer entero (ver `e1000_caps`).
#[cfg(feature = "lxdde")]
const RAFAGA_VENTANA_LLENA: usize = 45;

/// WiFi iwlwifi: las tramas esperan en el anillo de recepción del firmware
/// (`IWL_RX_QUEUE_SIZE` = 256 búferes, lxdde/ports/iwlwifi/iwl_internal.h)
/// hasta que smoltcp las pide, así que caben las 45 de una ventana llena.
/// Con `eth_caps` (ráfaga 1) la ventana era de un segmento: ~100 KB/s.
#[cfg(feature = "lxdde")]
fn wifi_caps() -> DeviceCapabilities {
    let mut caps = eth_caps();
    caps.max_burst_size = Some(RAFAGA_VENTANA_LLENA);
    caps
}

/// e1000e y rtl8169 (anillos de 256 tramas) y el e1000e de Linux (256 por
/// defecto). Ojo: smoltcp recorta a ráfaga × MSS el campo de ventana **ya
/// escalado**; con ≥ 45 no recorta nada y la ventana es el búfer entero (1 MiB).
/// Con 16 la ventana era de 23 KB: 0,8 MB/s a 30 ms de ida y vuelta.
fn e1000_caps() -> DeviceCapabilities {
    let mut caps = eth_caps();
    caps.max_burst_size = Some(64);
    caps
}

// ---- rtl8169 nativo (Linux r8169) ----

#[cfg(feature = "drv-rtl8169")]
pub struct Rtl8169Dev;

#[cfg(feature = "drv-rtl8169")]
pub struct Rtl8169Rx {
    buf: [u8; 2048],
    len: usize,
}

#[cfg(feature = "drv-rtl8169")]
pub struct Rtl8169Tx;

#[cfg(feature = "drv-rtl8169")]
impl Device for Rtl8169Dev {
    type RxToken<'a> = Rtl8169Rx;
    type TxToken<'a> = Rtl8169Tx;

    fn receive(&mut self, _ts: Instant) -> Option<(Rtl8169Rx, Rtl8169Tx)> {
        let mut buf = [0u8; 2048];
        let len = rtl8169::receive(&mut buf)?;
        Some((Rtl8169Rx { buf, len }, Rtl8169Tx))
    }

    fn transmit(&mut self, _ts: Instant) -> Option<Rtl8169Tx> {
        if rtl8169::can_send() {
            Some(Rtl8169Tx)
        } else {
            None
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        e1000_caps()
    }
}

#[cfg(feature = "drv-rtl8169")]
impl RxToken for Rtl8169Rx {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.buf[..self.len])
    }
}

#[cfg(feature = "drv-rtl8169")]
impl TxToken for Rtl8169Tx {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = [0u8; 2048];
        let n = len.min(buf.len());
        let r = f(&mut buf[..n]);
        let _ = rtl8169::send(&buf[..n]);
        r
    }
}
