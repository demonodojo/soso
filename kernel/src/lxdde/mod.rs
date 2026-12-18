//! Capa DDE (Driver Development Environment) — emulación lx_emul para drivers Linux.

mod completion;
mod dma;
mod drm;
mod fiber;
mod firmware;
// El port nouveau sólo se enlaza en perfiles que lo compilan; sin él, un doble
// con la misma superficie evita que el kernel referencie sus símbolos (la
// Steam Deck usa lxdde para el WiFi y no tiene nada de NVIDIA).
#[cfg(feature = "lxdde-nouveau")]
mod gpu;
#[cfg(not(feature = "lxdde-nouveau"))]
#[path = "gpu_ausente.rs"]
mod gpu;
mod irq;
mod mem;
mod net;
mod pci;
mod printk;
mod timer;
mod workqueue;
#[cfg(feature = "lxdde")]
// Igual que el módulo GPU: los símbolos `lx_iwlwifi_*` sólo existen si su port
// se enlaza.
#[cfg(feature = "lxdde-iwlwifi")]
pub mod wifi;
#[cfg(not(feature = "lxdde-iwlwifi"))]
#[path = "wifi_ausente.rs"]
pub mod wifi;

use spin::Mutex;

static POLL_LOCK: Mutex<()> = Mutex::new(());

unsafe extern "C" {
    fn lx_spike_run();
    fn lx_testdrv_run();
    fn lx_e1000e_init_module() -> i32;
}

// Igual que nouveau e iwlwifi: estos símbolos sólo existen si el port se enlaza.
// El perfil live no trae ath11k; referenciarlos igual hace fallar el enlace.
#[cfg(feature = "lxdde-ath11k")]
unsafe extern "C" {
    fn lx_ath11k_init_module() -> i32;
    fn lx_ath11k_start() -> i32;
    fn lx_ath11k_phase() -> *const core::ffi::c_char;
    fn lx_ath11k_alive() -> i32;
}

/// Puertos lxdde activos (compile-time vía `SOSO_LXDDE_MODE`, coma-separado).
#[derive(Clone, Copy, Default)]
pub struct LxddeModes {
    pub spike: bool,
    pub testdrv: bool,
    pub e1000e: bool,
    pub nouveau: bool,
    pub iwlwifi: bool,
    /// WiFi Qualcomm WCN6855 (Steam Deck OLED). Fase W1: sólo transporte MHI.
    pub ath11k: bool,
}

impl LxddeModes {
    pub fn from_env() -> Self {
        let s = option_env!("SOSO_LXDDE_MODE").unwrap_or("");
        Self {
            spike: s.contains("spike"),
            testdrv: s.contains("testdrv"),
            e1000e: s.contains("e1000e"),
            nouveau: s.contains("nouveau"),
            iwlwifi: s.contains("iwlwifi"),
            ath11k: s.contains("ath11k"),
        }
    }

    pub fn is_off(self) -> bool {
        !self.spike
            && !self.testdrv
            && !self.e1000e
            && !self.nouveau
            && !self.iwlwifi
            && !self.ath11k
    }
}

/// Inicializa la capa lx_emul.
pub fn init(modes: LxddeModes) {
    if modes.is_off() {
        return;
    }
    fiber::init();
    timer::init();
    workqueue::init();
    irq::init();
    firmware::init();
    drm::init();
    net::init();

    unsafe {
        if modes.spike {
            fiber::spawn_main(|| lx_spike_run());
        }
        if modes.testdrv {
            fiber::spawn_main(|| lx_testdrv_run());
        }
        if modes.e1000e {
            let _ = lx_e1000e_init_module();
        }
        if modes.nouveau {
            let rc = gpu::init_module();
            if rc != 0 {
                crate::println!("lxdde: nouveau init rc={rc} phase={}", gpu::gsp_phase());
            } else {
                crate::klogln!("lxdde: nouveau init rc={rc} phase={}", gpu::gsp_phase());
            }
            crate::drivers::fatlog::flush_checkpoint();
        }
        if modes.iwlwifi {
            let rc = wifi::init();
            if rc != 0 {
                crate::println!("lxdde: iwlwifi register rc={rc}");
            } else {
                crate::klogln!("lxdde: iwlwifi register rc={rc}");
            }
            crate::drivers::fatlog::flush_checkpoint();
        }
        #[cfg(feature = "lxdde-ath11k")]
        if modes.ath11k {
            let rc = lx_ath11k_init_module();
            if rc != 0 {
                crate::println!("lxdde: ath11k register rc={rc}");
            } else {
                crate::klogln!("lxdde: ath11k register rc={rc}");
            }
        }
    }

    pci::init();

    if modes.iwlwifi {
        let rc = wifi::start_firmware();
        if rc != 0 {
            crate::println!(
                "lxdde: iwlwifi start rc={rc} phase={} alive={}",
                wifi::phase(),
                wifi::alive()
            );
        } else {
            crate::klogln!(
                "lxdde: iwlwifi start rc={rc} phase={} alive={}",
                wifi::phase(),
                wifi::alive()
            );
            wifi::arm_irqs();
        }
        crate::drivers::fatlog::flush_checkpoint();
    }

    // El transporte MHI necesita el bus ya enumerado: va después de pci::init.
    #[cfg(feature = "lxdde-ath11k")]
    if modes.ath11k {
        let rc = unsafe { lx_ath11k_start() };
        let fase = unsafe { core::ffi::CStr::from_ptr(lx_ath11k_phase()) };
        if rc != 0 {
            crate::println!(
                "lxdde: ath11k start rc={rc} fase={} alive={}",
                fase.to_str().unwrap_or("?"),
                unsafe { lx_ath11k_alive() }
            );
        } else {
            crate::klogln!(
                "lxdde: ath11k start rc={rc} fase={} alive={}",
                fase.to_str().unwrap_or("?"),
                unsafe { lx_ath11k_alive() }
            );
        }
    }

    if modes.spike || modes.testdrv {
        poll();
    }
}

/// Desde un #PF en kernel: dice si algún `lx_kmalloc` vivo perdió el centinela.
pub fn avisar_kmalloc_en_pf() {
    mem::avisar_desbordados_en_pf();
}

/// Bomba cooperativa: timers, workqueues, fibras e IRQ threads.
pub fn poll() {
    if crate::arch::percpu::cpu_index() != 0 {
        return;
    }
    let Some(_g) = POLL_LOCK.try_lock() else {
        #[cfg(feature = "lxdde")]
        crate::lxdde::wifi::poll_lock_fallo();
        return;
    };
    // Barrido de centinelas, espaciado: recorrerlos en cada vuelta costaría más
    // que el trabajo útil. Uno cada 256 bombeos basta para que un desbordamiento
    // salte en milisegundos en vez de horas —cuando se libere el bloque— y con
    // el culpable todavía identificable.
    {
        static VUELTAS: core::sync::atomic::AtomicU32 =
            core::sync::atomic::AtomicU32::new(0);
        if VUELTAS.fetch_add(1, core::sync::atomic::Ordering::Relaxed) % 256 == 0 {
            let _ = mem::barrer_centinelas();
        }
    }
    timer::tick();
    workqueue::poll();
    irq::poll();
    net::poll_rx();
    #[cfg(feature = "lxdde")]
    wifi::poll();
}

pub fn e1000e_present() -> bool {
    net::lx_netdev_registered()
}

pub fn e1000e_mac() -> Option<[u8; 6]> {
    net::lx_netdev_mac()
}

pub fn e1000e_receive(buf: &mut [u8]) -> Option<usize> {
    net::lx_receive(buf)
}

pub fn e1000e_send(data: &[u8]) -> Result<(), ()> {
    net::lx_send(data)
}

pub fn e1000e_can_send() -> bool {
    net::lx_can_send()
}

pub fn gsp_ready() -> bool {
    gpu::gsp_ready()
}

pub fn gsp_phase() -> &'static str {
    gpu::gsp_phase()
}

pub fn nouveau_vram_total() -> u64 {
    gpu::vram_total()
}

pub fn nouveau_gpu_name() -> &'static str {
    gpu::gpu_name()
}

pub fn device_vram_free() -> u64 {
    gpu::device_vram_free()
}

pub fn device_vram_pool_free() -> u64 {
    gpu::device_vram_pool_free()
}

pub fn device_g6_pt_free() -> u32 {
    gpu::device_g6_pt_free()
}

pub fn device_bufs_ready() -> bool {
    gpu::device_bufs_ready()
}

pub fn device_buf_alloc(size: u64) -> Result<u64, ()> {
    gpu::device_buf_alloc(size)
}

pub fn device_buf_upload_at(va: u64, offset: u64, data: &[u8]) -> Result<(), ()> {
    gpu::device_buf_upload_at(va, offset, data)
}

/// # Safety
/// Ver `gpu::device_buf_download_rect`.
pub unsafe fn device_buf_download_rect(
    va: u64,
    offset: u64,
    src_pitch: u32,
    dst: *mut u8,
    dst_pitch: u32,
    line_bytes: u32,
    lines: u32,
) -> Result<(), ()> {
    unsafe { gpu::device_buf_download_rect(va, offset, src_pitch, dst, dst_pitch, line_bytes, lines) }
}

pub fn device_buf_upload_rect(
    va: u64,
    offset: u64,
    dst_pitch: u32,
    data: &[u8],
    line_bytes: u32,
) -> Result<(), ()> {
    gpu::device_buf_upload_rect(va, offset, dst_pitch, data, line_bytes)
}

pub fn device_buf_download_at(va: u64, offset: u64, out: &mut [u8]) -> Result<(), ()> {
    gpu::device_buf_download_at(va, offset, out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaUploadError {
    Rejected,
    Uncertain,
}

pub fn device_buf_upload_dma(
    va: u64,
    offset: u64,
    phys: &[u64],
    src_off: u32,
    size: u64,
) -> Result<(), DmaUploadError> {
    gpu::device_buf_upload_dma(va, offset, phys, src_off, size)
}

pub fn device_buf_download_dma(
    src_va: u64,
    src_offset: u64,
    phys: &[u64],
    dst_off: u32,
    size: u64,
) -> Result<(), ()> {
    gpu::device_buf_download_dma(src_va, src_offset, phys, dst_off, size)
}

pub fn device_buf_free(va: u64) -> Result<(), ()> {
    gpu::device_buf_free(va)
}

pub fn gsp_fini() -> bool {
    gpu::gsp_fini()
}

pub fn wifi_tomar_irq_pendiente() -> bool {
    wifi::tomar_trabajo_pendiente()
}

pub fn wifi_poll_soft() {
    wifi::poll();
}

pub fn wifi_present() -> bool {
    wifi::wifi_present()
}

pub fn wifi_alive() -> bool {
    wifi::alive()
}

pub fn wifi_mac() -> Option<[u8; 6]> {
    wifi::mac()
}

pub fn wifi_bssid() -> Option<[u8; 6]> {
    wifi::bssid()
}

pub fn wifi_connected() -> bool {
    wifi::connected()
}

/// Enlace autorizado: asociada y, en red protegida, con el 4-way terminado.
/// Es lo que debe mirar la red antes de pedir DHCP.
pub fn wifi_authorized() -> bool {
    wifi::authorized()
}

pub fn wifi_receive(buf: &mut [u8]) -> Option<usize> {
    wifi::receive(buf)
}

pub fn wifi_receive_eapol(buf: &mut [u8]) -> Option<usize> {
    wifi::receive_eapol(buf)
}

pub fn wifi_send(data: &[u8]) -> Result<(), ()> {
    wifi::send(data)
}

pub fn wifi_can_send() -> bool {
    wifi::can_send()
}

/// Rangos DMA iwlwifi y pool DMA del kernel frente a CR2 / puntero almacenado.
pub fn informar_dma_en_pf(valor: u64) {
    crate::drivers::dma::informar_valor_dma(valor);
    wifi::informar_dma_valor(valor);
}

pub fn wifi_scan() -> i32 {
    wifi::scan()
}

pub fn wifi_scan_results() -> alloc::vec::Vec<(alloc::string::String, i8, u8, bool)> {
    wifi::scan_results()
}

pub fn wifi_phase() -> &'static str {
    wifi::phase()
}

pub fn poll_rx() {
    net::poll_rx();
}

pub fn notify_boot0(boot0: u32, device_id: u16) {
    gpu::notify_boot0(boot0, device_id);
}

pub fn submit_saxpy(a: f32, x: &[f32], y: &mut [f32]) -> Result<bool, ()> {
    gpu::submit_saxpy(a, x, y)
}

pub fn submit_matvec_f32(
    w: &[f32],
    rows: usize,
    cols: usize,
    x: &[f32],
    y: &mut [f32],
) -> Result<bool, ()> {
    gpu::submit_matvec_f32(w, rows, cols, x, y)
}

pub fn submit_matvec_resident(
    w_va: u64,
    rows: usize,
    cols: usize,
    x: &[f32],
    y: &mut [f32],
) -> Result<bool, ()> {
    gpu::submit_matvec_resident(w_va, rows, cols, x, y)
}

pub fn submit_matvec_q_resident(
    w_va: u64,
    dtype: u8,
    rows: usize,
    cols: usize,
    x: &[f32],
    y: &mut [f32],
) -> Result<bool, ()> {
    gpu::submit_matvec_q_resident(w_va, dtype, rows, cols, x, y)
}

pub fn grafo(op: u32, a: u32, b: u32, c: u32, params: &[u64], out: &mut u64) -> Result<i32, ()> {
    gpu::grafo(op, a, b, c, params, out)
}

pub fn grafo_io_va() -> u64 {
    gpu::grafo_io_va()
}

pub fn submit_gdn_paso(estado_va: u64, entrada: &[f32], n_k: usize, n_v: usize, d: usize, salida: &mut [f32]) -> Result<bool, ()> {
    gpu::submit_gdn_paso(estado_va, entrada, n_k, n_v, d, salida)
}

pub fn submit_matvec_multi(
    w_va: &[u64],
    dtypes: &[u32],
    rows: &[u32],
    cols: usize,
    x: &[f32],
    y: &mut [f32],
) -> Result<bool, ()> {
    gpu::submit_matvec_multi(w_va, dtypes, rows, cols, x, y)
}

pub fn submit_matmul_q_resident(
    w_va: u64,
    dtype: u8,
    rows: usize,
    cols: usize,
    n: usize,
    x: &[f32],
    y: &mut [f32],
) -> Result<bool, ()> {
    gpu::submit_matmul_q_resident(w_va, dtype, rows, cols, n, x, y)
}

pub fn submit_matmul_resident(
    w_va: u64,
    rows: usize,
    cols: usize,
    n: usize,
    x: &[f32],
    y: &mut [f32],
) -> Result<bool, ()> {
    gpu::submit_matmul_resident(w_va, rows, cols, n, x, y)
}

pub fn submit_gprim(
    rt_va: u64,
    pitch_px: u32,
    w: u32,
    h: u32,
    fmt: u32,
    prims: &[u8],
    psf: &[u8],
    cells: &[u8],
) -> Result<bool, ()> {
    gpu::submit_gprim(rt_va, pitch_px, w, h, fmt, prims, psf, cells)
}

pub fn submit_softmax_rows(x: &mut [f32], rows: usize, cols: usize) -> Result<bool, ()> {
    gpu::submit_softmax_rows(x, rows, cols)
}

pub fn submit_layernorm_rows(
    x: &mut [f32],
    weight: &[f32],
    bias: &[f32],
    rows: usize,
    cols: usize,
    eps: f32,
) -> Result<bool, ()> {
    gpu::submit_layernorm_rows(x, weight, bias, rows, cols, eps)
}

pub fn submit_rmsnorm_rows(
    x: &mut [f32],
    weight: &[f32],
    rows: usize,
    cols: usize,
    eps: f32,
) -> Result<bool, ()> {
    gpu::submit_rmsnorm_rows(x, weight, rows, cols, eps)
}

pub fn wait_fence(sem_slot: u32) -> Result<(), ()> {
    gpu::wait_fence(sem_slot)
}

pub fn batch_begin() {
    gpu::batch_begin();
}

pub fn batch_end() {
    gpu::batch_end();
}

pub fn enqueue_matvec_resident(
    w_va: u64,
    rows: usize,
    cols: usize,
    x: &[f32],
    y_va: u64,
    sem_slot: u32,
) -> Result<(), ()> {
    gpu::enqueue_matvec_resident(w_va, rows, cols, x, y_va, sem_slot)
}

pub fn enqueue_matvec_q_resident(
    w_va: u64,
    dtype: u8,
    rows: usize,
    cols: usize,
    x: &[f32],
    y_va: u64,
    sem_slot: u32,
) -> Result<(), ()> {
    gpu::enqueue_matvec_q_resident(w_va, dtype, rows, cols, x, y_va, sem_slot)
}

pub fn gfx3d_ready() -> bool {
    gpu::gfx3d_ready()
}

pub fn matvec_iq_ready() -> bool {
    gpu::matvec_iq_ready()
}

/// F8 NVDisplay: head + modo listos (N4+).
pub fn nvdisp_ready() -> bool {
    gpu::nvdisp_ready()
}

pub fn nvdisp_present(
    rt_va: u64,
    pitch: u32,
    pres_x: u32,
    pres_y: u32,
    pres_w: u32,
    pres_h: u32,
    full_frame: bool,
) -> Result<(), ()> {
    gpu::nvdisp_present(rt_va, pitch, pres_x, pres_y, pres_w, pres_h, full_frame)
}

pub fn submit_3d_clear(
    rt_va: u64,
    width: u32,
    height: u32,
    pitch: u32,
    rgba: u32,
) -> Result<bool, ()> {
    gpu::submit_3d_clear(rt_va, width, height, pitch, rgba)
}

pub fn submit_rt_fill(rt_va: u64, width: u32, height: u32, pitch: u32, rgba: u32) -> Result<(), ()> {
    gpu::submit_rt_fill(rt_va, width, height, pitch, rgba)
}

pub fn submit_3d_blit_tex(
    rt_va: u64,
    rt_pitch: u32,
    dx: u32,
    dy: u32,
    tex_va: u64,
    tex_pitch: u32,
    width: u32,
    height: u32,
) -> Result<bool, ()> {
    gpu::submit_3d_blit_tex(rt_va, rt_pitch, dx, dy, tex_va, tex_pitch, width, height)
}
