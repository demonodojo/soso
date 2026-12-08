//! Puente Rust ↔ driver Intel AX211 (lxdde/iwlwifi).

use core::ffi::{c_char, c_int};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const MAX_SCAN: usize = 32;
const SSID_MAX: usize = 32;

/// Espejo de `struct iwl_ax211_bss` (lxdde/ports/iwlwifi/iwl_internal.h).
/// El driver copia el array con memcpy: mismo orden y mismo tamaño.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LxWifiBss {
    pub ssid: [u8; SSID_MAX + 1],
    pub bssid: [u8; 6],
    pub rssi: i8,
    pub channel: u8,
    pub open: u8,
    /// RSN IE presente en el beacon.
    pub rsn: u8,
    /// Ofrece AKM PSK (WPA2-Personal).
    pub akm_psk: u8,
    /// Cifrado por pares y de grupo CCMP-128.
    pub ccmp: u8,
    pub band24: u8,
    /// MCS que recibe el AP (HT Capabilities, rx_mask[0] y [1]); 0 sin HT.
    pub ht_mcs: [u8; 2],
    pub ht_cap: u8,
    /// WMM anunciado (QoS): sin él la asociación no es HT.
    pub wmm: u8,
}

unsafe extern "C" {
    fn lx_iwlwifi_init_module() -> c_int;
    fn lx_iwlwifi_start_module() -> c_int;
    fn lx_iwlwifi_fw_alive() -> c_int;
    fn lx_iwlwifi_probed() -> c_int;
    fn lx_iwlwifi_fw_phase() -> *const c_char;
    fn lx_iwlwifi_scan(out: *mut LxWifiBss, max: c_int, count: *mut c_int) -> c_int;
    fn lx_iwlwifi_get_scan_results(out: *mut LxWifiBss, max: c_int, count: *mut c_int) -> c_int;
    fn lx_iwlwifi_connect_open(ssid: *const c_char) -> c_int;
    fn lx_iwlwifi_connect_wpa2(ssid: *const c_char, psk: *const u8) -> c_int;
    fn lx_iwlwifi_install_key(key: *const u8, key_idx: c_int) -> c_int;
    fn lx_iwlwifi_install_gtk(key: *const u8, key_idx: c_int, rsc: *const u8) -> c_int;
    fn lx_iwlwifi_connected() -> c_int;
    fn lx_iwlwifi_authorized() -> c_int;
    fn lx_iwlwifi_set_authorized(authorized: c_int);
    fn lx_iwlwifi_rsn_ie(out: *mut u8, max: c_int) -> c_int;
    fn lx_iwlwifi_rx(buf: *mut u8, buflen: c_int) -> c_int;
    fn lx_iwlwifi_rx_eapol(buf: *mut u8, buflen: c_int) -> c_int;
    fn lx_iwlwifi_tx(buf: *const u8, len: c_int) -> c_int;
    fn lx_iwlwifi_can_send() -> c_int;
    fn lx_iwlwifi_mac(mac: *mut u8) -> c_int;
    fn lx_iwlwifi_bssid(bssid: *mut u8) -> c_int;
    fn lx_iwlwifi_poll();
    fn lx_iwlwifi_irq_top() -> u32;
    fn lx_iwlwifi_enable_runtime_ints();
    fn lx_iwlwifi_check_health(now_ms: u64);
    fn lx_iwlwifi_counters(out: *mut LxIwlContadores);
    fn lx_iwlwifi_reset_link();
}

const IWL_PCI_IDS: &[u16] = &[0x7f70, 0x51f0, 0x54f0, 0x2723, 0x24fd];

static IRQ_PENDIENTE: AtomicBool = AtomicBool::new(false);
static IRQ_COUNT: AtomicU64 = AtomicU64::new(0);

/// Espejo de `struct lx_iwl_counters` (lxdde/ports/iwlwifi/iwlwifi_lx.c).
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct LxIwlContadores {
    pub tx_full_drop: u32,
    pub rxq_full_drop: u32,
    pub eapolq_full_drop: u32,
    pub rx_multi_rb: u32,
    pub rx_trunc_drop: u32,
    pub rx_vid_drop: u32,
    pub rx_data_drop: u32,
    pub rx_data_ok: u32,
    pub cmd_backpressure: u32,
    pub link_lost: u32,
    pub link_lost_cause: u32,
    pub link_lost_reason: u32,
    pub ba_sessions: u32,
    pub ba_declined: u32,
    pub rx_dup_drop: u32,
    pub rx_oldsn_drop: u32,
    pub ba_timeout_rel: u32,
}

impl LxIwlContadores {
    /// Lo que se ha perdido por el camino; `rx_data_ok` y `rx_multi_rb` no cuentan.
    pub fn perdidas(&self) -> [u32; 7] {
        [
            self.tx_full_drop,
            self.rxq_full_drop,
            self.eapolq_full_drop,
            self.rx_trunc_drop,
            self.rx_vid_drop,
            self.rx_data_drop,
            self.cmd_backpressure,
        ]
    }

    /// `IWL_LINK_LOST_*` de iwl_ax211.h.
    pub fn causa_caida(&self) -> &'static str {
        match self.link_lost_cause {
            1 => "DEAUTH del AP",
            2 => "DISASSOC del AP",
            3 => "beacons perdidos",
            4 => "firmware caído",
            5 => "cola TX atascada",
            6 => "RX parado",
            _ => "sin aviso del AP",
        }
    }

    /// Reason code 802.11 de la última DEAUTH/DISASSOC.
    pub fn motivo(&self) -> u32 {
        self.link_lost_reason
    }
}

static ULTIMO_WIFI_POLL_MS: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static ULTIMO_MANTENER_MS: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static POLL_TRY_FAIL: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static SONDEO_GAP_MAX_MS: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
static SONDEO_FAILS_AL_AVISO: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
static SONDEO_RESUMEN_DESDE_MS: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static SONDEO_EVENTOS_EN_VENTANA: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
static SONDEO_MAX_EN_VENTANA: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
const SONDEO_RESUMEN_MS: u64 = 30_000;

/// Llamado desde [`super::net::wifi_wpa::mantener`].
pub fn poll_lock_fallo() {
    POLL_TRY_FAIL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

pub fn registrar_mantener() {
    let now = crate::arch::pit::uptime_ms();
    vigilar_sondeo_gaps(now, false);
    ULTIMO_MANTENER_MS.store(now, core::sync::atomic::Ordering::Relaxed);
}

/// ¿Hace más de `limite_ms` que no corre `mantener` en la BSP?
pub fn mantener_atrasado(limite_ms: u64) -> bool {
    let last = ULTIMO_MANTENER_MS.load(core::sync::atomic::Ordering::Relaxed);
    if last == 0 {
        return false;
    }
    crate::arch::pit::uptime_ms().saturating_sub(last) > limite_ms
}

fn causa_parada_sondeo(fails_ahora: u32, fails_al_inicio: u32) -> (&'static str, u64) {
    if fails_ahora > fails_al_inicio {
        return ("transporte iwlwifi ocupado", 0);
    }
    let fat = crate::drivers::fatlog::ultima_escritura_reciente_ms().unwrap_or(0);
    let logfs = crate::drivers::logfs::ultimo_pasada_ms();
    let ms = fat.max(logfs);
    if ms >= 200 {
        return ("volcado del log", ms);
    }
    ("planificador BSP", 0)
}

fn vigilar_sondeo_gaps(now: u64, es_poll_wifi: bool) {
    const LIMITE: u64 = 500;
    let (prev, label) = if es_poll_wifi {
        (
            ULTIMO_WIFI_POLL_MS.swap(now, core::sync::atomic::Ordering::Relaxed),
            "wifi::poll",
        )
    } else {
        (
            ULTIMO_MANTENER_MS.load(core::sync::atomic::Ordering::Relaxed),
            "mantener",
        )
    };
    if prev == 0 {
        return;
    }
    let gap = now.saturating_sub(prev);
    if gap <= LIMITE {
        return;
    }
    let prev_max = SONDEO_GAP_MAX_MS.load(core::sync::atomic::Ordering::Relaxed);
    if gap > prev_max as u64 {
        SONDEO_GAP_MAX_MS.store(gap as u32, core::sync::atomic::Ordering::Relaxed);
    }

    let fails_al_inicio = SONDEO_FAILS_AL_AVISO.load(core::sync::atomic::Ordering::Relaxed);
    let fails = POLL_TRY_FAIL.load(core::sync::atomic::Ordering::Relaxed);
    let ventana_desde = SONDEO_RESUMEN_DESDE_MS.load(core::sync::atomic::Ordering::Relaxed);
    if ventana_desde == 0 {
        SONDEO_RESUMEN_DESDE_MS.store(now, core::sync::atomic::Ordering::Relaxed);
        SONDEO_EVENTOS_EN_VENTANA.store(1, core::sync::atomic::Ordering::Relaxed);
        SONDEO_MAX_EN_VENTANA.store(gap as u32, core::sync::atomic::Ordering::Relaxed);
        SONDEO_FAILS_AL_AVISO.store(fails, core::sync::atomic::Ordering::Relaxed);
        let pid = crate::arch::percpu::current_pid();
        let (causa, extra) = causa_parada_sondeo(fails, fails_al_inicio);
        if extra > 0 {
            crate::klogln!(
                "wifi: sondeo parado {gap} ms ({label}, pid={pid}, causa={causa} ~{extra} ms)"
            );
        } else {
            crate::klogln!(
                "wifi: sondeo parado {gap} ms ({label}, pid={pid}, causa={causa})"
            );
        }
        return;
    }

    let n = SONDEO_EVENTOS_EN_VENTANA.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
    let mut max_v = SONDEO_MAX_EN_VENTANA.load(core::sync::atomic::Ordering::Relaxed);
    while (gap as u32) > max_v {
        match SONDEO_MAX_EN_VENTANA.compare_exchange_weak(
            max_v,
            gap as u32,
            core::sync::atomic::Ordering::Relaxed,
            core::sync::atomic::Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(v) => max_v = v,
        }
    }

    if now.saturating_sub(ventana_desde) < SONDEO_RESUMEN_MS {
        return;
    }

    let max_gap = SONDEO_MAX_EN_VENTANA.load(core::sync::atomic::Ordering::Relaxed);
    let (causa, extra) = causa_parada_sondeo(fails, fails_al_inicio);
    if extra > 0 {
        crate::klogln!(
            "wifi: sondeo parado {n} veces en {SONDEO_RESUMEN_MS} ms (max {max_gap} ms, causa={causa} ~{extra} ms)"
        );
    } else {
        crate::klogln!(
            "wifi: sondeo parado {n} veces en {SONDEO_RESUMEN_MS} ms (max {max_gap} ms, causa={causa})"
        );
    }
    SONDEO_RESUMEN_DESDE_MS.store(now, core::sync::atomic::Ordering::Relaxed);
    SONDEO_EVENTOS_EN_VENTANA.store(0, core::sync::atomic::Ordering::Relaxed);
    SONDEO_MAX_EN_VENTANA.store(0, core::sync::atomic::Ordering::Relaxed);
    SONDEO_FAILS_AL_AVISO.store(fails, core::sync::atomic::Ordering::Relaxed);
}

/// Una línea en el log cuando cambia alguna pérdida, como mucho cada 10 s.
/// `wifi status` no las lleva: `WifiStatus` es ABI fija y un kernel nuevo
/// con un `sosh` viejo (flash `--only kernel`) escribiría fuera del búfer.
pub fn vigilar_contadores(tx_err: u64) {
    const INTERVALO_MS: u64 = 10_000;
    static ULTIMA: spin::Mutex<([u32; 7], u64, u64)> = spin::Mutex::new(([0; 7], 0, 0));
    let ahora = crate::arch::pit::uptime_ms();
    let Some(mut u) = ULTIMA.try_lock() else {
        return;
    };
    if ahora.saturating_sub(u.2) < INTERVALO_MS {
        return;
    }
    let c = contadores();
    let perdidas = c.perdidas();
    if perdidas == u.0 && tx_err == u.1 {
        return;
    }
    *u = (perdidas, tx_err, ahora);
    let sondeo_max = SONDEO_GAP_MAX_MS.load(core::sync::atomic::Ordering::Relaxed);
    crate::klogln!(
        "wifi: pérdidas tx_cola_llena={} tx_err={tx_err} rxq_llena={} eapolq_llena={} \
         rx_truncado={} rx_vid={} rx_datos_mal={} hcmd_lleno={} (rx_ok={} rb_multi={} caídas={} \
         sondeo_max={sondeo_max} ms; block_ack={}/{} rechazadas, rx_dup={} reorden_tiradas={} reorden_huecos={})",
        c.tx_full_drop,
        c.rxq_full_drop,
        c.eapolq_full_drop,
        c.rx_trunc_drop,
        c.rx_vid_drop,
        c.rx_data_drop,
        c.cmd_backpressure,
        c.rx_data_ok,
        c.rx_multi_rb,
        c.link_lost,
        c.ba_sessions,
        c.ba_declined,
        c.rx_dup_drop,
        c.rx_oldsn_drop,
        c.ba_timeout_rel
    );
}

/// Mismo tamaño que `struct iwl_ax211_bss`, que se copia con memcpy sobre este
/// array. El driver tiene el assert simétrico.
const _: () = assert!(core::mem::size_of::<LxWifiBss>() == 50);

static mut WIFI_REGISTERED: bool = false;

/// Propietario único del transporte iwlwifi (R4).
///
/// El anillo de comandos, el drenaje RX y el sondeo comparten estado en
/// `g_iwl`: sin este candado un `scan` desde una syscall en otro core podía
/// reservar el mismo slot que el drenaje de `poll()` estaba liberando. El
/// driver C rechaza además la reentrada (`in_trans`), que es lo que se puede
/// comprobar en el banco host; esto es la exclusión real entre cores.
static TRANS_LOCK: spin::Mutex<()> = spin::Mutex::new(());

pub fn init() -> i32 {
    let rc = unsafe { lx_iwlwifi_init_module() };
    if rc == 0 {
        unsafe { WIFI_REGISTERED = true; }
    }
    rc
}

pub fn start_firmware() -> i32 {
    if unsafe { !WIFI_REGISTERED } {
        return -1;
    }
    let _g = TRANS_LOCK.lock();
    unsafe { lx_iwlwifi_start_module() }
}

/// MSI-X (o INTx) tras ALIVE. El sondeo periódico sigue como red de seguridad.
pub fn arm_irqs() {
    if !wifi_present() || !alive() {
        return;
    }
    unsafe { lx_iwlwifi_enable_runtime_ints() };
    let Some(dev) = crate::drivers::pci::devices().iter().find(|d| {
        d.vendor_id == 0x8086 && IWL_PCI_IDS.contains(&d.device_id)
    }) else {
        crate::klogln!("wifi: sin BDF iwl para MSI");
        return;
    };
    let Some(vec) = crate::arch::irq::allocate(iwl_irq) else {
        crate::klogln!("wifi: sin vector IRQ libre");
        return;
    };
    if let Some(msix) = crate::drivers::pci::find_msix(dev.bus, dev.device, dev.function) {
        if crate::drivers::pci::msix_setup(
            &msix,
            0,
            vec,
            crate::drivers::pci::msix_default_dest(),
        )
        .is_ok()
        {
            crate::println!("wifi: MSI-X vector={vec:#x}");
            return;
        }
    }
    let line = crate::drivers::pci::read8(dev.bus, dev.device, dev.function, 0x3c);
    let pin = crate::drivers::pci::read8(dev.bus, dev.device, dev.function, 0x3d);
    if pin != 0
        && crate::arch::ioapic::route_isa(line, vec, crate::drivers::pci::msix_default_dest())
            .is_ok()
    {
        crate::println!("wifi: INTx IRQ{line} vector={vec:#x}");
    } else {
        crate::klogln!("wifi: sin MSI-X ni INTx; solo sondeo");
    }
}

fn iwl_irq() {
    let _ = unsafe { lx_iwlwifi_irq_top() };
    IRQ_COUNT.fetch_add(1, Ordering::Relaxed);
    marcar_trabajo_pendiente();
}

pub fn marcar_trabajo_pendiente() {
    IRQ_PENDIENTE.store(true, Ordering::Release);
    crate::net::marcar_trabajo_pendiente();
}

pub fn tomar_trabajo_pendiente() -> bool {
    IRQ_PENDIENTE.swap(false, Ordering::AcqRel)
}

#[allow(dead_code)]
pub fn irq_count() -> u64 {
    IRQ_COUNT.load(Ordering::Relaxed)
}

pub fn poll() {
    if !wifi_present() {
        return;
    }
    // El sondeo cede si otro camino ya es el propietario: volverá al próximo
    // tick en vez de girar detrás de un scan de varios segundos.
    let Some(_g) = TRANS_LOCK.try_lock() else {
        POLL_TRY_FAIL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        return;
    };
    let now = crate::arch::pit::uptime_ms();
    vigilar_sondeo_gaps(now, true);
    ULTIMO_WIFI_POLL_MS.store(now, core::sync::atomic::Ordering::Relaxed);
    unsafe { lx_iwlwifi_poll() };
}

/// Firmware caído o cola de datos atascada: el driver tira el enlace y
/// `wifi_wpa` reconecta. Cede, como [`poll`], si el transporte está ocupado.
pub fn vigilar_salud() {
    let Some(_g) = TRANS_LOCK.try_lock() else {
        return;
    };
    unsafe { lx_iwlwifi_check_health(crate::arch::pit::uptime_ms()) };
}

pub fn wifi_present() -> bool {
    unsafe { lx_iwlwifi_probed() != 0 }
}

pub fn alive() -> bool {
    unsafe { lx_iwlwifi_fw_alive() != 0 }
}

pub fn phase() -> &'static str {
    unsafe {
        let p = lx_iwlwifi_fw_phase();
        if p.is_null() {
            return "?";
        }
        core::ffi::CStr::from_ptr(p).to_str().unwrap_or("?")
    }
}

pub fn mac() -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    if unsafe { lx_iwlwifi_mac(mac.as_mut_ptr()) } != 0 {
        return None;
    }
    Some(mac)
}

pub fn bssid() -> Option<[u8; 6]> {
    let mut bssid = [0u8; 6];
    if unsafe { lx_iwlwifi_bssid(bssid.as_mut_ptr()) } != 0 {
        return None;
    }
    Some(bssid)
}

/// Asociación 802.11 establecida. **No** implica que el enlace sirva para IP:
/// en WPA2 hace falta además el 4-way, que es lo que dice [`authorized`].
pub fn connected() -> bool {
    unsafe { lx_iwlwifi_connected() != 0 }
}

/// Enlace utilizable: asociada y, si la red es protegida, con claves puestas.
pub fn authorized() -> bool {
    unsafe { lx_iwlwifi_authorized() != 0 }
}

/// La marca el supplicant al terminar el 4-way.
pub fn set_authorized(authorized: bool) {
    unsafe { lx_iwlwifi_set_authorized(authorized as c_int) }
}

/// RSN IE que el driver anunció en la Association Request, para repetirlo en M2.
pub fn rsn_ie() -> Option<alloc::vec::Vec<u8>> {
    let mut buf = [0u8; 64];
    let n = {
        let _g = TRANS_LOCK.lock();
        unsafe { lx_iwlwifi_rsn_ie(buf.as_mut_ptr(), buf.len() as c_int) }
    };
    if n <= 0 {
        return None;
    }
    Some(buf[..n as usize].to_vec())
}

pub fn scan_results() -> alloc::vec::Vec<(alloc::string::String, i8, u8, bool)> {
    let mut out = [LxWifiBss {
        ssid: [0; SSID_MAX + 1],
        bssid: [0; 6],
        rssi: 0,
        channel: 0,
        open: 0,
        rsn: 0,
        akm_psk: 0,
        ccmp: 0,
        band24: 0,
        ht_mcs: [0; 2],
        ht_cap: 0,
        wmm: 0,
    }; MAX_SCAN];
    let mut count = 0i32;
    let rc = {
        let _g = TRANS_LOCK.lock();
        unsafe { lx_iwlwifi_get_scan_results(out.as_mut_ptr(), MAX_SCAN as c_int, &mut count) }
    };
    if rc != 0 || count <= 0 {
        return alloc::vec::Vec::new();
    }
    let mut v = alloc::vec::Vec::new();
    for b in &out[..count as usize] {
        let n = b.ssid.iter().position(|&c| c == 0).unwrap_or(SSID_MAX);
        let ssid = alloc::string::String::from_utf8_lossy(&b.ssid[..n]).into_owned();
        v.push((ssid, b.rssi, b.channel, b.open != 0));
    }
    v
}

pub fn scan() -> i32 {
    let _g = TRANS_LOCK.lock();
    unsafe { lx_iwlwifi_scan(core::ptr::null_mut(), 0, core::ptr::null_mut()) }
}

pub fn connect_open(ssid: &str) -> i32 {
    let mut buf = [0u8; SSID_MAX + 1];
    let bytes = ssid.as_bytes();
    let n = bytes.len().min(SSID_MAX);
    buf[..n].copy_from_slice(&bytes[..n]);
    let _g = TRANS_LOCK.lock();
    unsafe { lx_iwlwifi_connect_open(buf.as_ptr() as *const c_char) }
}

pub fn connect_wpa2(ssid: &str, psk: &[u8; 32]) -> i32 {
    let mut buf = [0u8; SSID_MAX + 1];
    let bytes = ssid.as_bytes();
    let n = bytes.len().min(SSID_MAX);
    buf[..n].copy_from_slice(&bytes[..n]);
    let _g = TRANS_LOCK.lock();
    unsafe { lx_iwlwifi_connect_wpa2(buf.as_ptr() as *const c_char, psk.as_ptr()) }
}

pub fn install_key(key: &[u8; 16], key_idx: i32) -> i32 {
    let _g = TRANS_LOCK.lock();
    unsafe { lx_iwlwifi_install_key(key.as_ptr(), key_idx) }
}

/// Clave de grupo: va al firmware con el bit multicast y su contador de
/// recepción, no como una segunda clave de pares.
pub fn install_gtk(key: &[u8; 16], key_idx: i32, rsc: &[u8; 8]) -> i32 {
    let _g = TRANS_LOCK.lock();
    unsafe { lx_iwlwifi_install_gtk(key.as_ptr(), key_idx, rsc.as_ptr()) }
}

pub fn receive(buf: &mut [u8]) -> Option<usize> {
    let _g = TRANS_LOCK.lock();
    let n = unsafe { lx_iwlwifi_rx(buf.as_mut_ptr(), buf.len() as c_int) };
    if n > 0 {
        Some(n as usize)
    } else {
        None
    }
}

/// Cola propia de EAPOL. Va aparte de [`receive`] para que smoltcp no se lleve
/// M1/M3 mientras la autenticación está en curso.
pub fn receive_eapol(buf: &mut [u8]) -> Option<usize> {
    let _g = TRANS_LOCK.lock();
    let n = unsafe { lx_iwlwifi_rx_eapol(buf.as_mut_ptr(), buf.len() as c_int) };
    if n > 0 {
        Some(n as usize)
    } else {
        None
    }
}

pub fn send(data: &[u8]) -> Result<(), ()> {
    let _g = TRANS_LOCK.lock();
    let rc = unsafe { lx_iwlwifi_tx(data.as_ptr(), data.len() as c_int) };
    if rc >= 0 {
        Ok(())
    } else {
        Err(())
    }
}

pub fn can_send() -> bool {
    connected() && unsafe { lx_iwlwifi_can_send() != 0 }
}

/// Como [`receive_eapol`], pero cede si otro camino tiene el transporte: se
/// llama desde el scheduler y no puede quedarse detrás de un scan.
pub fn try_receive_eapol(buf: &mut [u8]) -> Option<usize> {
    let _g = TRANS_LOCK.try_lock()?;
    let n = unsafe { lx_iwlwifi_rx_eapol(buf.as_mut_ptr(), buf.len() as c_int) };
    (n > 0).then_some(n as usize)
}

/// Tramas IP recibidas que el driver tuvo que tirar porque smoltcp no las
/// recogía a tiempo (`rxq_full_drop`). Señal para bajar la ráfaga
/// (`net::vigilar_perdidas`).
pub fn perdidas_rx() -> u64 {
    contadores().rxq_full_drop as u64
}

/// Mayor hueco entre sondeos del driver desde el arranque (ms).
pub fn sondeo_max_ms() -> u64 {
    SONDEO_GAP_MAX_MS.load(core::sync::atomic::Ordering::Relaxed) as u64
}

/// Lectura sin candado: son contadores de 32 bits que sólo crecen.
pub fn contadores() -> LxIwlContadores {
    let mut c = LxIwlContadores::default();
    unsafe { lx_iwlwifi_counters(&mut c) };
    c
}

/// El próximo scan o connect rearranca el firmware desde cero.
pub fn reset_link() {
    let _g = TRANS_LOCK.lock();
    unsafe { lx_iwlwifi_reset_link() }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct LxIwlDmaRange {
    pa: u64,
    len: u64,
}

unsafe extern "C" {
    fn lx_iwlwifi_dma_ranges(out: *mut LxIwlDmaRange, max: c_int) -> c_int;
}

const DMA_RANGES_MAX: usize = 16;

/// Compara `valor` (CR2 o `next` almacenado) con los anillos DMA del port iwlwifi.
pub fn informar_dma_valor(valor: u64) {
    if valor == 0 {
        return;
    }
    let mut buf = [LxIwlDmaRange { pa: 0, len: 0 }; DMA_RANGES_MAX];
    let n = unsafe { lx_iwlwifi_dma_ranges(buf.as_mut_ptr(), DMA_RANGES_MAX as c_int) };
    if n <= 0 {
        return;
    }
    let page = valor & !0xfff;
    for i in 0..n as usize {
        let r = &buf[i];
        if r.pa == 0 || r.len == 0 {
            continue;
        }
        let fin = r.pa + r.len;
        if (valor >= r.pa && valor < fin) || (page >= r.pa && page < fin) {
            crate::klogln!(
                "lxdde: valor {valor:#x} cae en iwlwifi DMA pa={:#x} len={:#x}",
                r.pa,
                r.len
            );
        }
    }
}
