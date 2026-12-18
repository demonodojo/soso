//! Driver GPU: NVIDIA (L6) + Intel iGPU fallback.

use crate::drivers::{nvidia_compute, nvidia_probe, pci};
use crate::{klogln, println};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use soso_abi::{self as abi, GpuInfo};
use spin::{Mutex, Once};

/// Cuántas subidas a VRAM fueron por DMA del CE y cuántas por rebote.
///
/// POR QUÉ EXISTEN: el camino sin copias (`subir_por_dma`) se escribió el
/// 2026-08-17 y **no se disparaba nunca con los pesos de un modelo**. El payload
/// de un shard `.som` empieza en el byte 64 (`SHARD_PAYLOAD_OFF`), la syscall
/// recibía por tanto un puntero con `%4096 == 64`, y la primera comprobación de
/// `subir_por_dma` lo rechazaba. Desde fuera no se veía nada: el rebote da el
/// mismo resultado, sólo cuesta una copia entera del tensor por la CPU. Sin un
/// contador, el único síntoma es «va lento».
static SUBIDAS_DMA: AtomicU32 = AtomicU32::new(0);
static SUBIDAS_REBOTE: AtomicU32 = AtomicU32::new(0);
static BYTES_REBOTE: AtomicU64 = AtomicU64::new(0);

const VENDOR_INTEL: u16 = 0x8086;
const VENDOR_NVIDIA: u16 = 0x10de;
const GPU_VENDOR_NVIDIA: u8 = 2;
const GPU_VENDOR_INTEL: u8 = 1;
/// Dispositivo de mentira que calcula en la CPU del kernel. NO es un atajo para
/// producción: existe porque sin él todo el camino de syscalls GPU (alloc, map,
/// submit, read) no se ejecuta ni una vez en QEMU, y el primer sitio donde se
/// probaría sería la tarjeta real — donde un fallo de fontanería es
/// indistinguible de un fallo de la GPU. Se enciende a petición (`SOFTG`).
const GPU_VENDOR_SOFT: u8 = 3;

/// Búfer del dispositivo: heap (soft/Intel/fallback) o VRAM residente (G6).
enum GpuStorage {
    Heap {
        words: alloc::vec::Vec<u32>,
        len: usize,
    },
    #[cfg_attr(not(feature = "lxdde"), allow(dead_code))]
    Device {
        va: u64,
        len: usize,
    },
}

struct GpuBuffer {
    storage: GpuStorage,
}

impl GpuBuffer {
    fn heap(bytes: usize) -> Self {
        Self {
            storage: GpuStorage::Heap {
                words: alloc::vec![0u32; bytes.div_ceil(4)],
                len: bytes,
            },
        }
    }

    #[cfg_attr(not(feature = "lxdde"), allow(dead_code))]
    fn device(va: u64, bytes: usize) -> Self {
        Self {
            storage: GpuStorage::Device { va, len: bytes },
        }
    }

    fn len(&self) -> usize {
        match &self.storage {
            GpuStorage::Heap { len, .. } | GpuStorage::Device { len, .. } => *len,
        }
    }

    fn device_va(&self) -> Option<u64> {
        match &self.storage {
            GpuStorage::Device { va, .. } => Some(*va),
            GpuStorage::Heap { .. } => None,
        }
    }

    fn bytes(&self) -> Option<&[u8]> {
        match &self.storage {
            GpuStorage::Heap { words, len } => Some(unsafe {
                core::slice::from_raw_parts(words.as_ptr().cast::<u8>(), *len)
            }),
            GpuStorage::Device { .. } => None,
        }
    }

    fn bytes_mut(&mut self) -> Option<&mut [u8]> {
        match &mut self.storage {
            GpuStorage::Heap { words, len } => Some(unsafe {
                core::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), *len)
            }),
            GpuStorage::Device { .. } => None,
        }
    }

    fn f32s(&self, elems: usize) -> Option<&[f32]> {
        match &self.storage {
            GpuStorage::Heap { words, len } => {
                if elems * 4 > *len {
                    return None;
                }
                Some(unsafe {
                    core::slice::from_raw_parts(words.as_ptr().cast::<f32>(), elems)
                })
            }
            GpuStorage::Device { .. } => None,
        }
    }
}

struct GpuState {
    present: bool,
    vendor: u8,
    /// `submit` calcula de verdad sobre este dispositivo. Ver `abi::GpuInfo`.
    compute: bool,
    name: [u8; 32],
    vram_total: u64,
    vram_used: u64,
    buffers: Vec<Option<GpuBuffer>>,
    owners: Vec<u64>,
    /// El grafo de decode del driver (uno para todo el sistema): quién lo construye y qué búferes usa.
    grafo: Grafo,
}

/// Estado del grafo de decode (`GRAFE`/`GRAFA`/`GRAFC`/`GRAFL`). Los lanzamientos llevan VAs de GPU
/// escritas una vez: si uno de sus búferes se libera (o muere su dueño), el grafo deja de lanzarse,
/// porque escribiría en lo que la VRAM le dé después a otro.
#[derive(Default)]
struct Grafo {
    /// 0 = ninguno, 1 = construyéndose, 2 = cerrado (se puede lanzar).
    estado: u8,
    dueno: u64,
    handles: Vec<u64>,
}

static GPU: Once<Mutex<GpuState>> = Once::new();

/// Espacios de direcciones que tienen o han tenido búferes de GPU. Candado hoja:
/// dentro no se toma ningún otro.
static DUENOS: Mutex<Vec<u64>> = Mutex::new(Vec::new());
/// Espacios ya muertos con búferes que nadie ha liberado. Candado hoja.
static MUERTOS: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// Lo llama `AddrSpaceInner::drop` al desaparecer un espacio de direcciones.
///
/// Sin esto, un proceso que moría (o salía) dejaba todos sus búferes de GPU
/// reservados para siempre: cada `ask` sube cientos de tensores y, tras uno o
/// dos, la tabla de 512 entradas de G6 quedaba llena; todo `alloc` daba ENOMEM,
/// el matvec de prueba caía a la CPU y `ask` decía «probe matvec sin GPU».
///
/// No libera aquí: el `drop` puede ocurrir con `PROCS` tomado, y `alloc` toma
/// `PROCS` (vía `current_space_id`) con el candado de la GPU: liberar aquí sería
/// un abrazo mortal. Sólo se apunta; lo recoge la siguiente llamada a la GPU.
pub fn espacio_muerto(id: u64) {
    let mut d = DUENOS.lock();
    if let Some(i) = d.iter().position(|&x| x == id) {
        d.swap_remove(i);
        drop(d);
        MUERTOS.lock().push(id);
    }
}

/// Libera los búferes de los espacios ya muertos. Con el candado de la GPU.
fn recoger_muertos(g: &mut GpuState) {
    let muertos: Vec<u64> = core::mem::take(&mut *MUERTOS.lock());
    if muertos.is_empty() {
        return;
    }
    if muertos.contains(&g.grafo.dueno) {
        g.grafo = Grafo::default();
    }
    let mut n = 0usize;
    let mut bytes = 0u64;
    for h in 0..g.buffers.len() {
        if !muertos.contains(&g.owners[h]) {
            continue;
        }
        let Some(buf) = g.buffers[h].take() else {
            continue;
        };
        let len = buf.len() as u64;
        if let Some(va) = buf.device_va() {
            #[cfg(feature = "lxdde")]
            {
                let _ = crate::lxdde::device_buf_free(va);
            }
            #[cfg(not(feature = "lxdde"))]
            let _ = va;
        }
        g.vram_used = g.vram_used.saturating_sub(len);
        n += 1;
        bytes += len;
    }
    if n > 0 {
        klogln!(
            "gpu: liberados {n} búferes ({} MiB) de {} proceso(s) terminado(s)",
            bytes >> 20,
            muertos.len()
        );
    }
}

fn require_buffer_owner(g: &GpuState, handle: u64) -> Result<(), i64> {
    let h = handle as usize;
    let want = crate::task::current_space_id().ok_or(abi::EINVAL)?;
    let got = *g.owners.get(h).ok_or(abi::EINVAL)?;
    if got != want {
        return Err(abi::EINVAL);
    }
    Ok(())
}

fn nvidia_vram() -> u64 {
    #[cfg(feature = "lxdde")]
    {
        return crate::lxdde::nouveau_vram_total();
    }
    #[cfg(not(feature = "lxdde"))]
    0
}

pub fn init() {
    let devs = pci::devices();
    let nvidia = devs
        .iter()
        .find(|d| d.vendor_id == VENDOR_NVIDIA && d.class == 0x03);
    let intel = devs
        .iter()
        .find(|d| d.vendor_id == VENDOR_INTEL && d.class == 0x03);

    let state = if nvidia.is_some() || nvidia_probe::present() {
        let mut name = [0u8; 32];
        #[cfg(feature = "lxdde")]
        {
            let rm = crate::lxdde::nouveau_gpu_name();
            if !rm.is_empty() {
                let n = core::cmp::min(rm.len(), name.len() - 1);
                name[..n].copy_from_slice(&rm.as_bytes()[..n]);
            }
        }
        if name[0] == 0 {
            let label = b"NVIDIA (soso/lxdde)";
            name[..label.len()].copy_from_slice(label);
        }
        let vram = nvidia_vram();
        // El estado del pool va en la línea de arranque a propósito: queda en la
        // consola y en `SOSOLOG.TXT` sin que nadie tenga que lanzar una
        // inferencia para descubrir que el offload no tenía dónde subir nada.
        println!(
            "gpu: NVIDIA detectada (chipset {:?}, GSP={}, pool VRAM={})",
            nvidia_probe::chipset_id(),
            gsp_label(),
            if pool_vram_listo() { "sí" } else { "no" }
        );
        GpuState {
            present: true,
            vendor: GPU_VENDOR_NVIDIA,
            // La capa C siempre deja un resultado: con canal y QMD lo calcula la
            // GPU, y si no, su bucle de CPU. En los dos casos el búfer sale
            // bueno, que es lo que este bit promete.
            compute: true,
            name,
            vram_total: vram,
            vram_used: 0,
            buffers: Vec::new(),
            owners: Vec::new(),
            grafo: Grafo::default(),
        }
    } else if let Some(gpu) = intel {
        if gpu.bar0 != 0 && gpu.bar0_size > 0 {
            crate::mm::ensure_mmio_mapped(gpu.bar0, gpu.bar0_size);
        }
        let vram = gpu.bar0_size.max(64 * 1024 * 1024).min(512 * 1024 * 1024);
        let mut name = [0u8; 32];
        let label = b"Intel iGPU (soso)";
        name[..label.len()].copy_from_slice(label);
        println!("gpu: Intel detectada, VRAM estimada {} MiB", vram / (1024 * 1024));
        GpuState {
            present: true,
            vendor: GPU_VENDOR_INTEL,
            // Se le pueden dar búferes, pero no hay quien lance nada en ella.
            compute: false,
            name,
            vram_total: vram,
            vram_used: 0,
            buffers: Vec::new(),
            owners: Vec::new(),
            grafo: Grafo::default(),
        }
    } else {
        println!("gpu: sin GPU; modo CPU");
        GpuState {
            present: false,
            vendor: 0,
            compute: false,
            name: [0; 32],
            vram_total: 0,
            vram_used: 0,
            buffers: Vec::new(),
            owners: Vec::new(),
            grafo: Grafo::default(),
        }
    };
    GPU.call_once(|| Mutex::new(state));
}

/// Deja la GPU en un estado en el que se la puede quitar de debajo.
///
/// Se llama desde `SYS_HALT`, antes de que el proceso desaparezca. Con la
/// tarjeta por VFIO, el host la resetea en cuanto se cierra QEMU, y hacer eso
/// sobre un GSP vivo colgó la máquina entera el 2026-07-25 — sin dejar ni traza
/// de panic, porque fue un lockup, no un `panic()`. Ver `gsp_fini.h`.
///
/// Inocuo si no hay GPU NVIDIA o si nunca se llegó a inicializar: en QEMU sin
/// passthrough no imprime nada ni entra en la capa C.
///
/// En placa (sin hypervisor) no se toca el GSP: el fini ha dado panic en el
/// GOP del ROG y aquí no hay vfio-pci que resetee la función al `hlt`.
pub fn shutdown() {
    let Some(g) = GPU.get() else {
        return;
    };
    let is_nvidia = {
        let s = g.lock();
        s.present && s.vendor == GPU_VENDOR_NVIDIA
    };
    if !is_nvidia {
        return;
    }
    if !crate::qemu::bajo_hypervisor() {
        crate::klogln!("gpu: GSP se deja (placa; no hay reset VFIO)");
        return;
    }
    if gsp_fini() {
        crate::klogln!("gpu: GSP apagado, la tarjeta se puede soltar");
    }
}

/// Apagado ordenado de GSP-RM. Sin `lxdde` no hay GSP que apagar, así que la
/// respuesta honesta es "no se hizo nada" y no un éxito de mentira.
fn gsp_fini() -> bool {
    #[cfg(feature = "lxdde")]
    {
        return crate::lxdde::gsp_fini();
    }
    #[cfg(not(feature = "lxdde"))]
    false
}

/// El pool de la línea de arranque, sin `GpuState` todavía construido.
fn pool_vram_listo() -> bool {
    #[cfg(feature = "lxdde")]
    {
        return crate::lxdde::device_bufs_ready();
    }
    #[cfg(not(feature = "lxdde"))]
    false
}

fn gsp_label() -> &'static str {
    #[cfg(feature = "lxdde")]
    {
        return crate::lxdde::gsp_phase();
    }
    #[cfg(not(feature = "lxdde"))]
    "off"
}

/// ¿`GPU_ALLOC_VRAM` puede darle a este dispositivo memoria que él lea?
///
/// AVERÍA (2026-08-17): esto miraba `gsp_ready()`, que es cierto ya con el GSP
/// arrancado —y hasta con `booted_soft`—. Pero el pool de VRAM lo monta
/// `gsp_buf_init`, al final de la cadena RM → VMM → canal/CE (FMC en Blackwell,
/// booter en Ampere). Si esa cadena no llega, `alloc` pedía al pool, recibía 0 y
/// **caía en silencio a un búfer del heap del kernel**: `gpu_map` contestaba OK
/// y `MATVF`, al no ver `device_va`, multiplicaba con el bucle de CPU del kernel.
/// Todo decía «offload» y no había ni un byte en la tarjeta.
/// Ahora se pregunta por el pool, que es la pregunta de verdad.
fn device_bufs_available(g: &GpuState) -> bool {
    g.vendor == GPU_VENDOR_NVIDIA && g.compute && {
        #[cfg(feature = "lxdde")]
        {
            crate::lxdde::device_bufs_ready()
        }
        #[cfg(not(feature = "lxdde"))]
        {
            false
        }
    }
}

/// Lo que ve userspace en `GpuInfo::vram_bufs`. El de software dice 1: su heap
/// ES su VRAM y su bucle de CPU es exactamente lo que promete `compute`.
fn vram_bufs_usables(g: &GpuState) -> bool {
    match g.vendor {
        GPU_VENDOR_SOFT => g.present,
        GPU_VENDOR_NVIDIA => device_bufs_available(g),
        _ => false,
    }
}

fn vram_free_bytes(g: &GpuState) -> u64 {
    if device_bufs_available(g) {
        #[cfg(feature = "lxdde")]
        {
            return crate::lxdde::device_vram_free();
        }
    }
    g.vram_total.saturating_sub(g.vram_used)
}

pub fn info() -> GpuInfo {
    let g = gpu().lock();
    let mut phase = [0u8; 16];
    // Sólo la NVIDIA tiene fases de bring-up. Rellenarlo también para el
    // dispositivo de software o la iGPU sería decirle a userspace que un `rm_ce`
    // habla de un dispositivo que no ha visto un GSP en su vida.
    if g.vendor == GPU_VENDOR_NVIDIA {
        let label = gsp_label().as_bytes();
        // Se trunca en vez de fallar: es un dato de diagnóstico, y el nombre más
        // largo de la tabla (`booted_soft`, 11) cabe de sobra en 15 + NUL.
        let n = core::cmp::min(label.len(), phase.len() - 1);
        phase[..n].copy_from_slice(&label[..n]);
    }
    let gfx3d = if g.vendor == GPU_VENDOR_NVIDIA {
        #[cfg(feature = "lxdde")]
        {
            crate::lxdde::gfx3d_ready() as u8
        }
        #[cfg(not(feature = "lxdde"))]
        {
            0
        }
    } else {
        0
    };
    let pad = super::scanout::info_pad(gfx3d);
    GpuInfo {
        present: g.present as u8,
        vendor: g.vendor,
        compute: g.compute as u8,
        vram_bufs: vram_bufs_usables(&g) as u8,
        _pad: pad,
        vram_total: g.vram_total,
        vram_free: vram_free_bytes(&g),
        name: g.name,
        phase,
        uploads_dma: SUBIDAS_DMA.load(Ordering::Relaxed),
        uploads_bounce: SUBIDAS_REBOTE.load(Ordering::Relaxed),
        bounce_bytes: BYTES_REBOTE.load(Ordering::Relaxed),
        vram_pool_free: vram_pool_free_bytes(&g),
        g6_pt_free: g6_pt_free(&g) as u16,
        quant_caps: quant_caps(&g),
        _pad_budget: [0; 5],
    }
}

/// `GPU_QUANT_IQ`: el de software descuantiza cualquier tipo de `sosomodel::dequant`;
/// la NVIDIA, sólo con el kernel `matvec_iq` y sus tablas ya en VRAM.
fn quant_caps(g: &GpuState) -> u8 {
    if !g.present || !g.compute {
        return 0;
    }
    if g.vendor == GPU_VENDOR_SOFT {
        return abi::GPU_QUANT_IQ | abi::GPU_QUANT_Q6K;
    }
    // El juego de `matvec_iq` sólo carga entero (`iq_ok`), y el Q6_K va en él.
    #[cfg(feature = "lxdde")]
    if g.vendor == GPU_VENDOR_NVIDIA && crate::lxdde::matvec_iq_ready() {
        return abi::GPU_QUANT_IQ | abi::GPU_QUANT_Q6K;
    }
    0
}

fn vram_pool_free_bytes(g: &GpuState) -> u64 {
    if device_bufs_available(g) {
        #[cfg(feature = "lxdde")]
        {
            return crate::lxdde::device_vram_pool_free();
        }
    }
    g.vram_total.saturating_sub(g.vram_used)
}

fn g6_pt_free(g: &GpuState) -> u32 {
    if device_bufs_available(g) {
        #[cfg(feature = "lxdde")]
        {
            return crate::lxdde::device_g6_pt_free();
        }
    }
    0
}

fn gpu() -> &'static Mutex<GpuState> {
    GPU.get().expect("gpu no inicializada")
}

/// Una vez por arranque, no por tensor: son cientos de reservas por inferencia y
/// llenar la serie con la misma línea taparía lo que venga después.
fn aviso_sin_pool() {
    use core::sync::atomic::{AtomicBool, Ordering};
    static DICHO: AtomicBool = AtomicBool::new(false);
    if !DICHO.swap(true, Ordering::Relaxed) {
        klogln!(
            "gpu: GPU_ALLOC_VRAM sin pool (fase={}) — el cómputo se queda en CPU",
            gsp_label()
        );
    }
}

pub fn alloc(size: u64, domain: u64) -> Result<u64, i64> {
    if size == 0 {
        return Err(abi::EINVAL);
    }
    // Antes del candado de la GPU: `current_space_id` toma `PROCS`.
    let owner = crate::task::current_space_id().unwrap_or(0);
    let mut g = gpu().lock();
    if !g.present {
        return Err(abi::ENOSYS);
    }
    recoger_muertos(&mut g);
    if g.vram_used + size > g.vram_total {
        return Err(abi::ENOMEM);
    }
    let handle = g.buffers.len() as u64;
    let want_vram = domain == abi::GPU_ALLOC_VRAM;
    // VRAM pedida a la NVIDIA: o sale del pool o **falla**. El heap del kernel no
    // vale como VRAM (ver `device_bufs_available`), y el llamante sabe qué hacer
    // con un error: `soso-llm` lo cuenta como «no cabe» y calcula esa capa en CPU.
    let buf = if want_vram && g.vendor == GPU_VENDOR_NVIDIA {
        #[cfg(feature = "lxdde")]
        {
            if !device_bufs_available(&g) {
                aviso_sin_pool();
                return Err(abi::ENOTSUP);
            }
            match crate::lxdde::device_buf_alloc(size) {
                Ok(va) => GpuBuffer::device(va, size as usize),
                // Pool lleno o sin slots: es ENOMEM de verdad, no un sitio donde
                // improvisar con memoria del kernel.
                Err(()) => return Err(abi::ENOMEM),
            }
        }
        #[cfg(not(feature = "lxdde"))]
        {
            aviso_sin_pool();
            return Err(abi::ENOTSUP);
        }
    } else {
        GpuBuffer::heap(size as usize)
    };
    g.buffers.push(Some(buf));
    g.owners.push(owner);
    g.vram_used += size;
    drop(g);
    if owner != 0 {
        let mut d = DUENOS.lock();
        if !d.contains(&owner) {
            d.push(owner);
        }
    }
    Ok(handle)
}

/// Libera un búfer del dispositivo y devuelve su tamaño a la cuenta de VRAM.
///
/// Faltaba, y sin esto no hay forma de tener pesos residentes: quien quisiera
/// cachear matrices en el dispositivo sólo podía ir dejando búferes muertos hasta
/// agotar la VRAM contada, y entonces `alloc` empieza a devolver ENOMEM sin que
/// nada haya hecho nada mal.
pub fn free(handle: u64) -> Result<u64, i64> {
    let mut g = gpu().lock();
    if !g.present {
        return Err(abi::ENOSYS);
    }
    require_buffer_owner(&g, handle)?;
    let slot = g.buffers.get_mut(handle as usize).ok_or(abi::EINVAL)?;
    let buf = slot.as_ref().ok_or(abi::EINVAL)?;
    let bytes = buf.len() as u64;
    if let Some(va) = buf.device_va() {
        #[cfg(feature = "lxdde")]
        {
            let _ = crate::lxdde::device_buf_free(va);
        }
        #[cfg(not(feature = "lxdde"))]
        let _ = va;
    }
    *slot = None;
    g.vram_used = g.vram_used.saturating_sub(bytes);
    if g.grafo.handles.contains(&handle) {
        g.grafo = Grafo::default();
    }
    Ok(bytes)
}

/// Bytes del búfer de `handle`. Para que la syscall pueda rechazar un `len`
/// imposible antes de materializar páginas de usuario; el driver lo vuelve a
/// comprobar con el candado tomado.
pub fn buffer_len(handle: u64) -> Result<u64, i64> {
    let g = gpu().lock();
    require_buffer_owner(&g, handle)?;
    g.buffers
        .get(handle as usize)
        .and_then(|b| b.as_ref())
        .map(|b| b.len() as u64)
        .ok_or(abi::EINVAL)
}

pub fn map_to_user(handle: u64, user_ptr: u64, len: u64, off: u64) -> Result<u64, i64> {
    let g = gpu().lock();
    require_buffer_owner(&g, handle)?;
    let buf = g
        .buffers
        .get(handle as usize)
        .and_then(|b| b.as_ref())
        .ok_or(abi::EINVAL)?;
    // EINVAL, no recorte. Pedir más de lo que hay en el búfer es un error del
    // llamante, y contestarle con los bytes que había dejaba al userspace con
    // media matriz y ninguna pista: el `min()` de antes convertía un handle
    // equivocado o un búfer que se quedó pequeño en un resultado creíble.
    if off.checked_add(len).is_none_or(|fin| fin > buf.len() as u64) {
        return Err(abi::EINVAL);
    }
    if let Some(va) = buf.device_va() {
        // VRAM: se baja por el CE a un trozo del kernel y de ahí al proceso. La
        // batería `soso-gpu-prueba` lo necesita para releer lo subido y el RT
        // del clear 3D; antes era ENOSYS y no había forma de mirar la VRAM.
        drop(g);
        return bajar_de_vram(va, off, user_ptr, len as usize);
    }
    let (o, n) = (off as usize, len as usize);
    crate::task::with_current(|p| {
        let space = p.space.as_ref().ok_or(abi::EFAULT)?;
        space.write_user(user_ptr, &buf.bytes().ok_or(abi::EFAULT)?[o..o + n]).ok_or(abi::EFAULT)?;
        Ok(0)
    })
}

#[cfg(feature = "lxdde")]
fn bajar_de_vram(va: u64, desde: u64, user_ptr: u64, n: usize) -> Result<u64, i64> {
    // El driver baja desde la VA base del búfer y con el desplazamiento alineado a
    // página: se empieza en la página de `desde` y se descarta lo que sobra.
    let inicio = desde & !4095;
    let mut salto = (desde - inicio) as usize;
    let total = salto + n;
    let mut tmp = alloc::vec![0u8; core::cmp::min(total, TROZO_SUBIDA)];
    let (mut off, mut hecho) = (0usize, 0usize);
    while off < total {
        let c = core::cmp::min(TROZO_SUBIDA, total - off);
        crate::lxdde::device_buf_download_at(va, inicio + off as u64, &mut tmp[..c])
            .map_err(|()| gpu_eio(line!()))?;
        let util = &tmp[salto..c];
        crate::task::with_current(|p| {
            let space = p.space.as_ref().ok_or(abi::EFAULT)?;
            space
                .write_user(user_ptr + hecho as u64, util)
                .ok_or(abi::EFAULT)
        })?;
        hecho += util.len();
        salto = 0;
        off += c;
    }
    Ok(0)
}

#[cfg(not(feature = "lxdde"))]
fn bajar_de_vram(_va: u64, _desde: u64, _user_ptr: u64, _n: usize) -> Result<u64, i64> {
    Err(abi::ENOSYS)
}

/// Trozo del rebote entre el proceso y la VRAM. Múltiplo del rebote de 1 MiB de
/// `gsp_buf.h`, que es la unidad real de la copia del CE.
#[cfg(feature = "lxdde")]
const TROZO_SUBIDA: usize = 2 * 1024 * 1024;

/// Copia `n` bytes del proceso a la VA del dispositivo en trozos de
/// `TROZO_SUBIDA`.
///
/// AVERÍA (2026-08-17): esto reservaba `vec![0u8; n]` —el tensor ENTERO— antes de
/// llamar a la capa C. Con TinyLlama son 44 MiB de heap del kernel por subida, y
/// el heap son 512 MiB como mucho: pedirlos contiguos en cada peso es una avería
/// esperando. No hacía falta ni entonces: la capa C ya trocea contra su rebote de
/// 1 MiB, sólo le faltaba aceptar un offset dentro del búfer.
#[cfg(feature = "lxdde")]
fn subir_por_trozos(va: u64, user_ptr: u64, n: usize) -> Result<u64, i64> {
    subir_por_trozos_at(va, 0, user_ptr, n)
}

#[cfg(feature = "lxdde")]
fn subir_por_trozos_at(va: u64, dev_off: u64, user_ptr: u64, n: usize) -> Result<u64, i64> {
    // Primero sin copias: el CE lee directamente de las páginas del proceso y
    // esto no toca un solo byte.
    match subir_por_dma_at(va, dev_off, user_ptr, n) {
        Ok(()) => {
            SUBIDAS_DMA.fetch_add(1, Ordering::Relaxed);
            return Ok(0);
        }
        Err(Motivo::DmaIncierto) => return Err(gpu_eio(line!())),
        Err(motivo) => aviso_rebote(motivo, user_ptr, n),
    }
    SUBIDAS_REBOTE.fetch_add(1, Ordering::Relaxed);
    BYTES_REBOTE.fetch_add(n as u64, Ordering::Relaxed);
    let mut tmp = alloc::vec![0u8; core::cmp::min(n, TROZO_SUBIDA)];
    let mut off = 0usize;
    while off < n {
        let c = core::cmp::min(TROZO_SUBIDA, n - off);
        crate::task::with_current(|p| -> Result<u64, i64> {
            let space = p.space.as_ref().ok_or(abi::EFAULT)?;
            space
                .read_user(user_ptr + off as u64, &mut tmp[..c])
                .ok_or(abi::EFAULT)?;
            Ok(0)
        })?;
        crate::lxdde::device_buf_upload_at(va, dev_off + off as u64, &tmp[..c])
            .map_err(|_| gpu_eio(line!()))?;
        off += c;
    }
    Ok(0)
}

/// Lote de la subida por DMA. Es `G6_SRC_MAX` de `gsp_buf.h` menos una página: la
/// ventana tiene que alojar además el `lead_in` del origen desalineado.
#[cfg(feature = "lxdde")]
const LOTE_DMA: usize = 16 * 1024 * 1024 - 4096;

/// Bytes que el CE toca con encoding boa0b5 (rabo < 4 KiB = una línea de página).
#[cfg(feature = "lxdde")]
fn ce_io_bytes(n: usize) -> usize {
    let lines = n.div_ceil(4096);
    if lines == 1 && n < 4096 {
        4096
    } else {
        lines * 4096
    }
}

/// Por qué no se pudo subir sin copia. Eran cuatro causas distintas devolviendo
/// el mismo `Err(())`, y la que estuvo activa tres meses —el origen en `+64`— no
/// se distinguía de un CE roto.
#[cfg(feature = "lxdde")]
#[derive(Clone, Copy)]
enum Motivo {
    Vacio,
    SinEspacio,
    PhysPages,
    CapaC,
    DmaIncierto,
}

/// Una línea de serie la primera vez y sólo la primera: son cientos de subidas
/// por inferencia. Mismo criterio que `aviso_sin_pool`.
#[cfg(feature = "lxdde")]
fn aviso_rebote(motivo: Motivo, user_ptr: u64, n: usize) {
    use core::sync::atomic::AtomicBool;
    static DICHO: AtomicBool = AtomicBool::new(false);
    if DICHO.swap(true, Ordering::Relaxed) {
        return;
    }
    let que = match motivo {
        Motivo::Vacio => "longitud cero",
        Motivo::SinEspacio => "el proceso no tiene espacio de direcciones",
        Motivo::PhysPages => "páginas del origen sin materializar",
        Motivo::CapaC => "el CE rechazó el lote",
        Motivo::DmaIncierto => "DMA sin confirmación de finalización",
    };
    klogln!(
        "gpu: subida a VRAM por rebote — {} (origen en +{}, {} B). El camino DMA sin copia NO se está usando",
        que,
        user_ptr % 4096,
        n
    );
}

/// Sube sin copiar: el CE lee de las páginas del propio proceso.
///
/// `Err(())` es «por aquí no» y el llamante rebota; ninguno de los caminos de
/// salida deja el búfer a medias de forma que el rebote no pueda arreglar
/// (reescribe los mismos bytes).
///
/// **El origen NO tiene que estar alineado a página**, y eso es el arreglo del
/// 2026-08-17 (segunda tanda): lo que se mapea es la ventana, y el CE lee de
/// `G6_SRC_VA + lead_in`. Mientras aquí se exigió `user_ptr % 4096 == 0`, este
/// camino **no se ejecutó ni una vez con pesos de un modelo**: el payload de un
/// shard `.som` empieza en el byte 64, así que todo tensor mapeado llega en +64 y
/// se iba al rebote sin decirlo. `lead_in` es el mismo en todos los lotes porque
/// el destino avanza en múltiplos de página, y con él el origen.
///
/// Lo que sí se comprueba aquí porque es de este lado: las páginas **fijadas**
/// mientras el CE lee. Son mmap RO de pesos, o sea justo las que `mm::reclaim`
/// desaloja bajo presión, y otro core puede devolver sus frames al asignador en
/// mitad del DMA.
#[cfg(feature = "lxdde")]
fn subir_por_dma_at(va: u64, dev_off: u64, user_ptr: u64, n: usize) -> Result<(), Motivo> {
    if n == 0 {
        return Err(Motivo::Vacio);
    }
    let lead_in = (user_ptr % 4096) as usize;
    let base = user_ptr - lead_in as u64;
    // El espacio se clona una vez (es un `Arc`) en vez de reentrar en
    // `with_current` por lote: cada entrada toma `PROCS`, y con los cores ociosos
    // sondeando ese candado no es gratis.
    let space = crate::task::with_current(|p| p.space.clone()).ok_or(Motivo::SinEspacio)?;
    // Capacidad de `phys`: el CE puede tocar `ce_io_bytes(c)` bytes desde
    // `lead_in`, no sólo `c` (rabo < 4 KiB = una línea de página entera).
    let tope = core::cmp::min(
        (lead_in + ce_io_bytes(n)).div_ceil(4096),
        LOTE_DMA / 4096 + 2,
    );
    let mut phys = alloc::vec![0u64; tope];
    let mut off = 0usize;
    while off < n {
        // Los lotes van en múltiplos de página; el rabo que no llega a página va
        // solo, en su propia copia de una línea (lo que el CE sí tiene probado).
        let resto = n - off;
        let c = if resto > LOTE_DMA {
            LOTE_DMA
        } else if resto > 4096 {
            resto & !0xfff
        } else {
            resto
        };
        // La ventana empieza en la página que contiene al origen del lote. El CE
        // lee `ce_io_bytes(c)` desde `G6_SRC_VA + lead_in`, no sólo `c` bytes.
        let paginas = (lead_in + ce_io_bytes(c)).div_ceil(4096);
        let ventana = (paginas * 4096) as u64;
        let ini = base + off as u64;
        let pin = crate::mm::reclaim::DmaPinGuard::new(&space, ini, ventana)
            .ok_or(Motivo::PhysPages)?;
        let r = space
            .phys_pages(ini, ventana, &mut phys[..paginas])
            .ok_or(Motivo::PhysPages)
            .and_then(|k| {
                if k != paginas {
                    return Err(Motivo::PhysPages);
                }
                crate::lxdde::device_buf_upload_dma(
                    va,
                    dev_off + off as u64,
                    &phys[..paginas],
                    lead_in as u32,
                    c as u64,
                )
                .map_err(|error| match error {
                    crate::lxdde::DmaUploadError::Rejected => Motivo::CapaC,
                    crate::lxdde::DmaUploadError::Uncertain => Motivo::DmaIncierto,
                })
            });
        if matches!(r, Err(Motivo::DmaIncierto)) {
            // Native completion is uncertain. Keep the source pinned and
            // never retry through the bounce path until quiescence is proven.
            core::mem::forget(pin);
            return Err(Motivo::DmaIncierto);
        }
        drop(pin);
        r?;
        off += c;
    }
    Ok(())
}

/// Trozo máximo de una presentación CE (mismo criterio que la subida DMA).
#[cfg(feature = "lxdde")]
const LOTE_PRESENT: usize = 16 * 1024 * 1024 - 4096;

/// CE: RT en VRAM → shadow del GOP (sysmem del kernel).
#[cfg(feature = "lxdde")]
fn descargar_vram_a_shadow(rt_va: u64, dst_virt: u64, size: usize) -> Result<(), i64> {
    descargar_vram_a_shadow_at(rt_va, 0, dst_virt, size)
}

#[cfg(feature = "lxdde")]
fn descargar_vram_a_shadow_at(
    rt_va: u64,
    rt_dev_off: u64,
    dst_virt: u64,
    size: usize,
) -> Result<(), i64> {
    if rt_va == 0 || size == 0 {
        return Err(abi::EINVAL);
    }
    let mut off = 0usize;
    while off < size {
        let resto = size - off;
        let c = if resto > LOTE_PRESENT {
            LOTE_PRESENT
        } else if resto > 4096 {
            resto & !0xfff
        } else {
            resto
        };
        if c == 0 {
            return Err(abi::EINVAL);
        }
        if off > 0 && (off & 0xfff) != 0 {
            return Err(abi::EINVAL);
        }
        let chunk_virt = dst_virt + off as u64;
        let dst_off = (chunk_virt & 0xfff) as u32;
        let page_base = chunk_virt & !0xfff;
        let paginas = (dst_off as u64 + ce_io_bytes(c) as u64 + 4095) / 4096;
        if paginas == 0 || paginas > 4098 {
            return Err(abi::EINVAL);
        }
        let mut phys = alloc::vec![0u64; paginas as usize];
        for (i, slot) in phys.iter_mut().enumerate() {
            *slot = crate::mm::virt_to_phys(page_base + (i as u64) * 4096).ok_or_else(|| gpu_eio(line!()))?;
        }
        crate::lxdde::device_buf_download_dma(
            rt_va,
            rt_dev_off + off as u64,
            &phys,
            dst_off,
            c as u64,
        )
        .map_err(|_| gpu_eio(line!()))?;
        off += c;
    }
    Ok(())
}

#[cfg(feature = "lxdde")]
fn upload_compositor_rect_from_user(
    tex_va: u64,
    src_ptr: u64,
    pitch: u32,
    dx: u32,
    dy: u32,
    rw: u32,
    rh: u32,
) -> Result<(), i64> {
    if rw == 0 || rh == 0 || pitch == 0 {
        return Err(abi::EINVAL);
    }
    // Fila a fila por `subir_por_trozos_at` exigía destino alineado a página
    // (casi ninguna fila lo está: «offset de subida sin alinear», EIO en la ROG
    // con 0.3.84) y costaba una copia con espera por fila. Ahora las filas se
    // empaquetan aquí y un blit 2D del CE las coloca, un lote por tramo.
    let row_bytes = (rw as u64).checked_mul(4).ok_or(abi::EINVAL)?;
    if row_bytes > pitch as u64 {
        return Err(abi::EINVAL);
    }
    let dx_bytes = (dx as u64).checked_mul(4).ok_or(abi::EINVAL)?;
    let filas_por_lote = core::cmp::max(1, (TROZO_SUBIDA as u64 / row_bytes) as u32);
    let mut tmp = alloc::vec![0u8; (row_bytes * filas_por_lote.min(rh) as u64) as usize];
    let mut row = 0u32;
    while row < rh {
        let n = core::cmp::min(filas_por_lote, rh - row);
        let primera = (dy as u64 + row as u64)
            .checked_mul(pitch as u64)
            .and_then(|p| p.checked_add(dx_bytes))
            .ok_or(abi::EINVAL)?;
        crate::task::with_current(|p| -> Result<(), i64> {
            let space = p.space.as_ref().ok_or(abi::EFAULT)?;
            for k in 0..n as u64 {
                let o = (k * row_bytes) as usize;
                space
                    .read_user(src_ptr + primera + k * pitch as u64, &mut tmp[o..o + row_bytes as usize])
                    .ok_or(abi::EFAULT)?;
            }
            Ok(())
        })?;
        crate::lxdde::device_buf_upload_rect(
            tex_va,
            primera,
            pitch,
            &tmp[..(n as u64 * row_bytes) as usize],
            row_bytes as u32,
        )
        .map_err(|_| gpu_eio(line!()))?;
        row += n;
    }
    Ok(())
}

/// Tope del tramo que se baja a CPU para mezclar un quad: el puntero son unas
/// pocas decenas de KiB. Algo mayor se copia opaco en vez de parar la escena.
const MEZCLA_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// ¿Se puede mezclar en CPU este quad? Los tramos de páginas del RT y de la
/// textura deben caber en sus búferes (los huecos de VRAM van redondeados a
/// página, así que redondear la capacidad pedida hacia arriba es seguro).
#[allow(clippy::too_many_arguments)]
fn mezcla_cabe(
    dx: u32,
    dy: u32,
    pitch: u32,
    rt_cap: u64,
    sx: u32,
    sy: u32,
    tex_pitch: u32,
    tex_cap: u64,
    w: u32,
    h: u32,
) -> bool {
    use soso_wm_proto::gscen::tramo_paginas;
    let pag = |n: u64| n.saturating_add(0xfff) & !0xfff;
    match (tramo_paginas(dx, dy, w, h, pitch), tramo_paginas(sx, sy, w, h, tex_pitch)) {
        (Some((r0, r1)), Some((t0, t1))) => {
            r1 <= pag(rt_cap)
                && t1 <= pag(tex_cap)
                && r1 - r0 <= MEZCLA_MAX_BYTES
                && t1 - t0 <= MEZCLA_MAX_BYTES
        }
        _ => false,
    }
}

/// Búfer del kernel alineado a página: destino de las bajadas del CE, que van por
/// páginas físicas enteras.
#[cfg(feature = "lxdde")]
struct BufPaginas {
    ptr: *mut u8,
    len: usize,
}

#[cfg(feature = "lxdde")]
impl BufPaginas {
    fn nuevo(len: usize) -> Result<Self, i64> {
        let layout = core::alloc::Layout::from_size_align(len, 4096).map_err(|_| abi::EINVAL)?;
        let ptr = unsafe { alloc::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(abi::ENOMEM);
        }
        Ok(Self { ptr, len })
    }

    fn bytes(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

#[cfg(feature = "lxdde")]
impl Drop for BufPaginas {
    fn drop(&mut self) {
        if let Ok(layout) = core::alloc::Layout::from_size_align(self.len, 4096) {
            unsafe { alloc::alloc::dealloc(self.ptr, layout) };
        }
    }
}

/// Mezcla con alfa un quad sobre el RT. El CE sólo copia, así que se baja el
/// tramo de páginas del RT y el de la textura, se mezcla en CPU
/// (`gscen::mezclar_fila`) y se sube el tramo del RT. Las copias del CE de los
/// quads anteriores son síncronas: el RT ya tiene lo que va debajo.
#[cfg(feature = "lxdde")]
#[allow(clippy::too_many_arguments)]
fn mezclar_quad_cpu(
    rt_va: u64,
    pitch: u32,
    dx: u32,
    dy: u32,
    tex_va: u64,
    tex_pitch: u32,
    sx: u32,
    sy: u32,
    w: u32,
    h: u32,
) -> Result<(), i64> {
    use soso_wm_proto::gscen::{mezclar_fila, tramo_paginas};
    let (r0, r1) = tramo_paginas(dx, dy, w, h, pitch).ok_or(abi::EINVAL)?;
    let (t0, t1) = tramo_paginas(sx, sy, w, h, tex_pitch).ok_or(abi::EINVAL)?;
    let mut rt = BufPaginas::nuevo((r1 - r0) as usize)?;
    let mut tx = BufPaginas::nuevo((t1 - t0) as usize)?;
    descargar_vram_a_shadow_at(rt_va, r0, rt.ptr as u64, rt.len)?;
    descargar_vram_a_shadow_at(tex_va, t0, tx.ptr as u64, tx.len)?;
    let fila = w as usize * 4;
    {
        let src = tx.bytes();
        let dst = rt.bytes();
        for row in 0..h as u64 {
            let ro = ((u64::from(dy) + row) * u64::from(pitch) + u64::from(dx) * 4 - r0) as usize;
            let to = ((u64::from(sy) + row) * u64::from(tex_pitch) + u64::from(sx) * 4 - t0) as usize;
            mezclar_fila(&mut dst[ro..ro + fila], &src[to..to + fila]);
        }
    }
    crate::lxdde::device_buf_upload_at(rt_va, r0, rt.bytes()).map_err(|_| gpu_eio(line!()))
}

#[cfg(feature = "lxdde")]
fn descargar_rt_rect_a_shadow(
    rt_va: u64,
    shadow_virt: u64,
    pitch: u32,
    dx: u32,
    dy: u32,
    rw: u32,
    rh: u32,
) -> Result<(), i64> {
    if rw == 0 || rh == 0 || pitch == 0 {
        return Err(abi::EINVAL);
    }
    // Un blit 2D del CE por tramo y no una bajada DMA por fila: la DMA exige el
    // origen alineado a página, y una fila de un present parcial está en
    // `y*pitch + x*4` (casi nunca alineada). Así fallaba con EIO todo present
    // que no fuera la pantalla entera y el WM daba al compositor por muerto.
    let row_bytes = (rw as u64).checked_mul(4).ok_or(abi::EINVAL)?;
    if row_bytes > pitch as u64 {
        return Err(abi::EINVAL);
    }
    let byte_off = (dy as u64)
        .checked_mul(pitch as u64)
        .and_then(|p| p.checked_add((dx as u64).checked_mul(4)?))
        .ok_or(abi::EINVAL)?;
    // SAFETY: el shadow del framebuffer cubre la pantalla con este mismo pitch
    // y el rectángulo ya viene recortado a ella.
    unsafe {
        crate::lxdde::device_buf_download_rect(
            rt_va,
            byte_off,
            pitch,
            (shadow_virt + byte_off) as *mut u8,
            pitch,
            row_bytes as u32,
            rh,
        )
    }
    .map_err(|()| gpu_eio(line!()))
}

#[cfg(feature = "lxdde")]
fn present_compositor_scanout(
    rt_va: u64,
    pitch: u32,
    frame_bytes: usize,
    pres_x: u32,
    pres_y: u32,
    pres_w: u32,
    pres_h: u32,
    full_pres: bool,
) -> Result<u64, i64> {
    match super::scanout::effective_backend()? {
        super::scanout::ScanoutBackend::Gop => {
            if full_pres {
                return crate::drivers::fb::present_shadow_after(frame_bytes, |_ptr, virt| {
                    descargar_vram_a_shadow(rt_va, virt, frame_bytes).map_err(|_| ())?;
                    Ok(())
                })
                .map(|()| submit_bits(true))
                .map_err(|_| gpu_eio(line!()));
            }
            return crate::drivers::fb::present_shadow_rect_after(
                pres_x,
                pres_y,
                pres_w,
                pres_h,
                |_ptr, virt| {
                    descargar_rt_rect_a_shadow(
                        rt_va, virt, pitch, pres_x, pres_y, pres_w, pres_h,
                    )
                    .map_err(|_| ())?;
                    Ok(())
                },
            )
            .map(|()| submit_bits(true))
            .map_err(|_| gpu_eio(line!()));
        }
        super::scanout::ScanoutBackend::Nvdisp => {
            if !crate::lxdde::nvdisp_ready() {
                return Err(abi::ENOTSUP);
            }
            crate::lxdde::nvdisp_present(
                rt_va, pitch, pres_x, pres_y, pres_w, pres_h, full_pres,
            )
            .map_err(|_| gpu_eio(line!()))?;
            Ok(submit_bits(true))
        }
    }
}

/// Sube `len` bytes del proceso al búfer. **Devuelve 0**, no la cuenta de bytes.
///
/// Lo devolvía, y su hermana `map_to_user` (gpu_read) devolvía 0: la asimetría no
/// estaba escrita en ninguna parte y ningún llamante usaba el número —`soso-llm`
/// sólo mira el signo—, pero `init test` comparaba con 0 y llevaba en rojo desde
/// entonces, tapado por un timeout del arnés que se comía el paso entero. Si algún
/// día hace falta la cuenta, que sea en las DOS y escrito aquí.
pub fn upload_from_user(handle: u64, user_ptr: u64, len: u64) -> Result<u64, i64> {
    let mut g = gpu().lock();
    require_buffer_owner(&g, handle)?;
    let slot = g
        .buffers
        .get_mut(handle as usize)
        .and_then(|b| b.as_mut())
        .ok_or(abi::EINVAL)?;
    // Igual que en la lectura: subir 16 MiB a un búfer de 4 y que la syscall
    // conteste 0 es la peor variante posible. El caso real que esto caza es el de
    // un búfer reservado para la primera capa y reutilizado para una más grande.
    if len > slot.len() as u64 {
        return Err(abi::EINVAL);
    }
    let n = len as usize;
    if let Some(va) = slot.device_va() {
        drop(g);
        #[cfg(feature = "lxdde")]
        {
            return subir_por_trozos(va, user_ptr, n);
        }
        #[cfg(not(feature = "lxdde"))]
        {
            let _ = va;
            return Err(abi::ENOSYS);
        }
    }
    crate::task::with_current(|p| -> Result<u64, i64> {
        let space = p.space.as_ref().ok_or(abi::EFAULT)?;
        space
            .read_user(user_ptr, &mut slot.bytes_mut().ok_or(abi::EFAULT)?[..n])
            .ok_or(abi::EFAULT)?;
        Ok(0)
    })?;
    Ok(0)
}

/// Enciende el dispositivo software de pruebas (`SOFTG`). Nunca pisa hardware
/// real: si ya hay GPU, contesta EBUSY en vez de tapar la de verdad.
fn enable_soft() -> Result<u64, i64> {
    let mut g = gpu().lock();
    if g.present && g.vendor != GPU_VENDOR_SOFT {
        return Err(abi::EBUSY);
    }
    if g.present && g.vendor == GPU_VENDOR_SOFT {
        return Ok(0);
    }
    let mut name = [0u8; 32];
    let label = b"soft (CPU del kernel, pruebas)";
    name[..label.len()].copy_from_slice(label);
    g.present = true;
    g.vendor = GPU_VENDOR_SOFT;
    g.compute = true;
    g.name = name;
    g.vram_total = 256 * 1024 * 1024;
    g.vram_used = 0;
    g.buffers.clear();
    klogln!("gpu: dispositivo software activado (cómputo en CPU, para pruebas)");
    Ok(0)
}

/// Lo apaga y suelta sus búferes. El test que lo encendió lo deja como estaba:
/// dejarlo puesto haría que el siguiente proceso del mismo arranque viera una
/// GPU que no existe.
fn disable_soft() -> Result<u64, i64> {
    let mut g = gpu().lock();
    if !g.present || g.vendor != GPU_VENDOR_SOFT {
        return Err(abi::EINVAL);
    }
    g.present = false;
    g.vendor = 0;
    g.compute = false;
    g.name = [0; 32];
    g.vram_total = 0;
    g.vram_used = 0;
    g.buffers.clear();
    klogln!("gpu: dispositivo software apagado");
    Ok(0)
}

fn soft_expf(x: f32) -> f32 {
    let mut y = 1.0f32 + x / 256.0;
    y *= y;
    y *= y;
    y *= y;
    y *= y;
    y *= y;
    y *= y;
    y *= y;
    y *= y;
    y
}

fn soft_sqrtf(x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    let mut g = x;
    for _ in 0..8 {
        g = 0.5 * (g + x / g);
    }
    g
}

/// Filas por lanzamiento de MATVQ: el staging de `y` del driver (G6_RES_Y_BYTES / 4).
const MATVQ_MAX_FILAS: usize = 32768;

/// Comandos GPU (userspace):
/// - `b"SAXPY"` + f32 a + u64 x_handle + u64 y_handle + u32 n
/// - `b"MATVF"` + u64 w_handle + u32 rows + u32 cols + u64 x_handle + u64 y_handle
/// - `b"MATVQ"` + lo mismo + u8 dtype — la matriz está en el búfer **cuantizada**
///   (`sosomodel::layout::DTYPE_Q4_K`/`Q8_0`/`MXFP4`) y se multiplica sin
///   expandirla. Es lo que permite subir los bytes del shard tal cual: 8× menos
///   tráfico y 8× menos VRAM que el plano f32.
/// - `b"MATVN"` + u16 n + u32 cols + u64 x + n × (u8 dtype + u64 w + u32 rows + u64 y) —
///   varios matvec con la misma `x` y una espera; dtype 0 = f32. Todo o nada.
/// - `b"GDNPS"` + u64 estado + u32 n_k + u32 n_v + u32 d + u64 entrada + u64 salida — un
///   paso de la recurrencia GDN (gdn_paso.cu) con el estado `n_v·d·d` f32 residente en
///   `estado`; `entrada` = q·k·v·decay·beta, `salida` = `n_v·d`.
/// - `b"GRAFE"` — empieza el grafo de decode (vacía el anterior). ENOTSUP sin driver nativo con los
///   kernels del decode.
/// - `b"GRAFA"` + u16 n + n × (u8 tipo + u8 id + u8 np + u8 0 + u32 gx + u32 gy + np × (u8 etiqueta + u64
///   valor + u32 desplazamiento)) — añade lanzamientos. Tipo 0 = kernel (`id` = `GSP_GK_*`), 1 = matvec
///   (`id` = dtype de soso, 0 = f32; parámetros w, x, y, filas, columnas), 2 = matvec con `x` ya
///   cuantizada (int8[cols] + f32[cols/32]), 3 = matmul MMQ del prefill (w, x cuantizada de `ntok`
///   tokens seguidos, y = ntok × filas, filas, columnas, ntok). Etiqueta 0 = inmediato, 1 =
///   búfer (VA + desplazamiento), 2 = ventana de E/S del grafo (+ desplazamiento).
/// - `b"GRAFC"` — cierra el grafo (el último lanzamiento señaliza).
/// - `b"GRAFL"` + u32 n_in + u64 out_ptr + u32 out_off + u32 out_len + n_in bytes — copia la entrada
///   al principio de la ventana de E/S, lanza el grafo entero, espera y copia `out_len` bytes desde
///   `out_off` de la ventana a `out_ptr` del proceso.
/// - `b"MATMQ"` + u64 w + u32 rows + u32 cols + u32 n + u64 x + u64 y + u8 dtype —
///   `n` vectores (x e y seguidos por vector) contra la matriz cuantizada: el prefill.
/// - `b"GFINI"` — apaga GSP-RM y deja la tarjeta sin DMA (irreversible)
/// - `b"GCLR3"` + u64 rt_handle + u32 w + u32 h + u32 pitch + u32 rgba (A8B8G8R8)
/// - `b"GQUAD"` + u64 rt_handle + u64 tex_handle + u32 dx + u32 dy + u32 w + u32 h
///   + u32 rt_pitch + u32 tex_pitch — textura A8B8G8R8 → RT (F2, CE pitched blit)
/// - `b"GPRES"` + u64 rt_handle + u32 w + u32 h + u32 pitch — CE VRAM→shadow GOP (F1)
/// - `b"GNVD"` + mismo layout que `GPRES` — scanout NVDisplay (F8; N0 devuelve ENOTSUP)
/// - `b"GUPRC"` (41 B) — sube un rectángulo de un búfer de usuario a textura VRAM.
/// - `b"GSCEN"` — rt, fb, rect de present, flags, n×quad (tex, dest, tamaño);
///   blitea en orden y presenta el daño (compositor por superficies).
/// - `b"GPRIM"` — escena de primitivas 2D del escritorio (GSCEN v2; layout en
///   `soso_wm_proto::gprim`): cabecera de 48 B, n×64 B de primitivas, `u32 psf_len` + fuente PSF2
///   (relleno a 4) y `u32 ncells` + celdas de 12 B. La ejecuta el kernel SASS `gprim` por el
///   canal de cómputo sobre el RT de VRAM y presenta el rectángulo dañado (salvo
///   `FLAG_NO_PRESENT`). Sin GPU capaz devuelve `ENOTSUP`: el compositor dibuja en CPU.
/// - `b"GFRAM"` — compositor (61 B): rt, tex, src_ptr, fb_w, fb_h, pitch, dx, dy,
///   rw, rh, rgba — sube sólo el rectángulo sucio, clear completo sólo si rw×rh
///   cubre el framebuffer entero; blit y present parciales en caso contrario.
///   Layout legacy de 53 B (src_len + w/h de pantalla) sigue siendo aceptado, y
///   uno de 65 B con `u32 flags` (`gfram::FLAG_NO_PRESENT`). `GSCEN` y `GPRIM` también
///   aceptan `FLAG_NO_PRESENT` (bit 1): la batería de la GPU pinta y lee sin tocar la
///   pantalla del WM.
/// - `b"SOFTG"` / `b"SOFTX"` — enciende/apaga el dispositivo software de pruebas
///
/// El valor de vuelta de SAXPY/MATVF/MATVQ lleva `abi::GPU_SUBMIT_ON_GPU` (lo hizo
/// el silicio) y `abi::GPU_SUBMIT_COMPUTED` (el resultado está en el búfer). Ver el
/// comentario de esas constantes: son dos preguntas distintas.
/// Qué comprobación de `GSCEN` rechazó el comando: con sólo EINVAL, «el
/// compositor no presenta» no dice cuál de la docena de validaciones falla.
fn gpu_eio(linea: u32) -> i64 {
    use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, Relaxed) < 20 {
        crate::klogln!("gpu: EIO en drivers/gpu.rs:{linea}");
    }
    abi::EIO
}

/// Qué comprobación de `GSCEN` rechazó el comando.
fn gscen_inval(linea: u32) -> i64 {
    use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, Relaxed) < 20 {
        crate::klogln!("gpu: GSCEN rechazado en drivers/gpu.rs:{linea}");
    }
    abi::EINVAL
}

pub fn submit(cmd: &[u8]) -> Result<u64, i64> {
    // Antes del candado y antes de `present`: encender el dispositivo de pruebas
    // es justo lo que se pide cuando NO hay ninguno.
    if cmd.len() >= 5 && &cmd[..5] == b"SOFTG" {
        return enable_soft();
    }
    if cmd.len() >= 5 && &cmd[..5] == b"SOFTX" {
        return disable_soft();
    }
    let mut g = gpu().lock();
    if !g.present {
        return Err(abi::ENOSYS);
    }
    if !g.compute {
        // Intel: acepta búferes, no ejecuta. Se contesta 0 —ni ON_GPU ni
        // COMPUTED— para que el llamante calcule él y no se crea el búfer.
        return Ok(0);
    }
    let soft = g.vendor == GPU_VENDOR_SOFT;
    if g.vendor != GPU_VENDOR_NVIDIA && !soft {
        return Ok(0);
    }
    // Antes que nada: apagar no necesita buffers ni handles, y tiene que poder
    // ejecutarse aunque el resto del estado esté hecho un desastre.
    if cmd.len() >= 5 && &cmd[..5] == b"GFINI" {
        drop(g);
        return Ok(gsp_fini() as u64);
    }
    if cmd.len() >= 5 && &cmd[..5] == b"GCLR3" && cmd.len() >= 29 {
        let rt_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let w = u32::from_le_bytes(cmd[13..17].try_into().unwrap_or([0; 4]));
        let h = u32::from_le_bytes(cmd[17..21].try_into().unwrap_or([0; 4]));
        let pitch = u32::from_le_bytes(cmd[21..25].try_into().unwrap_or([0; 4]));
        let rgba = u32::from_le_bytes(cmd[25..29].try_into().unwrap_or([0; 4]));
        let rt_va = g
            .buffers
            .get(rt_h as usize)
            .and_then(|b| b.as_ref())
            .and_then(|b| b.device_va());
        drop(g);
        #[cfg(not(feature = "lxdde"))]
        let _ = (w, h, pitch, rgba, rt_va);
        #[cfg(feature = "lxdde")]
        {
            if !crate::lxdde::gfx3d_ready() {
                return Err(abi::ENOTSUP);
            }
            if let Some(va) = rt_va {
                return crate::lxdde::submit_3d_clear(va, w, h, pitch, rgba)
                    .map(|on_gpu| submit_bits(on_gpu))
                    .map_err(|_| gpu_eio(line!()));
            }
        }
        return Err(abi::EINVAL);
    }
    if cmd.len() >= 5 && &cmd[..5] == b"GQUAD" && cmd.len() >= 49 {
        let rt_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let tex_h = u64::from_le_bytes(cmd[13..21].try_into().unwrap_or([0; 8]));
        let dx = u32::from_le_bytes(cmd[21..25].try_into().unwrap_or([0; 4]));
        let dy = u32::from_le_bytes(cmd[25..29].try_into().unwrap_or([0; 4]));
        let w = u32::from_le_bytes(cmd[29..33].try_into().unwrap_or([0; 4]));
        let h = u32::from_le_bytes(cmd[33..37].try_into().unwrap_or([0; 4]));
        let rt_pitch = u32::from_le_bytes(cmd[37..41].try_into().unwrap_or([0; 4]));
        let tex_pitch = u32::from_le_bytes(cmd[41..45].try_into().unwrap_or([0; 4]));
        let rt_va = g
            .buffers
            .get(rt_h as usize)
            .and_then(|b| b.as_ref())
            .and_then(|b| b.device_va());
        let tex_va = g
            .buffers
            .get(tex_h as usize)
            .and_then(|b| b.as_ref())
            .and_then(|b| b.device_va());
        drop(g);
        #[cfg(not(feature = "lxdde"))]
        let _ = (dx, dy, w, h, rt_pitch, tex_pitch, rt_va, tex_va);
        #[cfg(feature = "lxdde")]
        {
            if !crate::lxdde::gfx3d_ready() {
                return Err(abi::ENOTSUP);
            }
            if let (Some(rt), Some(tex)) = (rt_va, tex_va) {
                return crate::lxdde::submit_3d_blit_tex(rt, rt_pitch, dx, dy, tex, tex_pitch, w, h)
                    .map(|on_gpu| submit_bits(on_gpu))
                    .map_err(|_| gpu_eio(line!()));
            }
        }
        return Err(abi::EINVAL);
    }
    if cmd.len() >= 5 && &cmd[..5] == b"GPRES" && cmd.len() >= 25 {
        let rt_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let w = u32::from_le_bytes(cmd[13..17].try_into().unwrap_or([0; 4]));
        let h = u32::from_le_bytes(cmd[17..21].try_into().unwrap_or([0; 4]));
        let pitch = u32::from_le_bytes(cmd[21..25].try_into().unwrap_or([0; 4]));
        let frame_bytes = (pitch as u64)
            .checked_mul(h as u64)
            .ok_or(abi::EINVAL)?;
        if w == 0 || h == 0 || pitch == 0 || frame_bytes == 0 {
            return Err(abi::EINVAL);
        }
        let (rt_va, cap) = {
            let buf = g
                .buffers
                .get(rt_h as usize)
                .and_then(|b| b.as_ref())
                .ok_or(abi::EINVAL)?;
            (buf.device_va().ok_or(abi::EINVAL)?, buf.len() as u64)
        };
        if frame_bytes > cap {
            return Err(abi::EINVAL);
        }
        drop(g);
        #[cfg(feature = "lxdde")]
        {
            if !crate::lxdde::gfx3d_ready() {
                return Err(abi::ENOTSUP);
            }
            return crate::drivers::fb::present_shadow_after(frame_bytes as usize, |_ptr, virt| {
                descargar_vram_a_shadow(rt_va, virt, frame_bytes as usize).map_err(|_| ())?;
                Ok(())
            })
            .map(|()| submit_bits(true))
            .map_err(|_| gpu_eio(line!()));
        }
        #[cfg(not(feature = "lxdde"))]
        {
            let _ = (rt_va, w, h, pitch, frame_bytes);
            return Err(abi::ENOSYS);
        }
    }
    if cmd.len() >= 25 && cmd[..4] == *b"GNVD" {
        let rt_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let w = u32::from_le_bytes(cmd[13..17].try_into().unwrap_or([0; 4]));
        let h = u32::from_le_bytes(cmd[17..21].try_into().unwrap_or([0; 4]));
        let pitch = u32::from_le_bytes(cmd[21..25].try_into().unwrap_or([0; 4]));
        let frame_bytes = (pitch as u64)
            .checked_mul(h as u64)
            .ok_or(abi::EINVAL)?;
        if w == 0 || h == 0 || pitch == 0 || frame_bytes == 0 {
            return Err(abi::EINVAL);
        }
        let (rt_va, cap) = {
            let buf = g
                .buffers
                .get(rt_h as usize)
                .and_then(|b| b.as_ref())
                .ok_or(abi::EINVAL)?;
            (buf.device_va().ok_or(abi::EINVAL)?, buf.len() as u64)
        };
        if frame_bytes > cap {
            return Err(abi::EINVAL);
        }
        drop(g);
        #[cfg(feature = "lxdde")]
        {
            match super::scanout::effective_backend()? {
                super::scanout::ScanoutBackend::Nvdisp => {}
                super::scanout::ScanoutBackend::Gop => return Err(abi::ENOTSUP),
            }
            if !crate::lxdde::nvdisp_ready() {
                return Err(abi::ENOTSUP);
            }
            crate::lxdde::nvdisp_present(rt_va, pitch, 0, 0, w, h, true)
                .map_err(|_| gpu_eio(line!()))?;
            return Ok(submit_bits(true));
        }
        #[cfg(not(feature = "lxdde"))]
        {
            let _ = (rt_va, w, h, pitch, frame_bytes);
            return Err(abi::ENOSYS);
        }
    }
    if cmd.len() >= 5 && &cmd[..5] == b"GUPRC" && cmd.len() >= 41 {
        let tex_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let src_ptr = u64::from_le_bytes(cmd[13..21].try_into().unwrap_or([0; 8]));
        let pitch = u32::from_le_bytes(cmd[21..25].try_into().unwrap_or([0; 4]));
        let dx = u32::from_le_bytes(cmd[25..29].try_into().unwrap_or([0; 4]));
        let dy = u32::from_le_bytes(cmd[29..33].try_into().unwrap_or([0; 4]));
        let rw = u32::from_le_bytes(cmd[33..37].try_into().unwrap_or([0; 4]));
        let rh = u32::from_le_bytes(cmd[37..41].try_into().unwrap_or([0; 4]));
        if pitch == 0 || rw == 0 || rh == 0 {
            return Err(abi::EINVAL);
        }
        let tex_va = g
            .buffers
            .get(tex_h as usize)
            .and_then(|b| b.as_ref())
            .and_then(|b| b.device_va())
            .ok_or(abi::EINVAL)?;
        drop(g);
        #[cfg(feature = "lxdde")]
        {
            if !crate::lxdde::gfx3d_ready() {
                return Err(abi::ENOTSUP);
            }
            upload_compositor_rect_from_user(tex_va, src_ptr, pitch, dx, dy, rw, rh)
                .map_err(|_| gpu_eio(line!()))?;
            return Ok(submit_bits(true));
        }
        #[cfg(not(feature = "lxdde"))]
        {
            let _ = (tex_va, src_ptr, pitch, dx, dy, rw, rh);
            return Err(abi::ENOSYS);
        }
    }
    if cmd.len() >= 5 && &cmd[..5] == b"GPRIM" && cmd.len() >= 48 {
        const GPRIM_HDR: usize = 48;
        const GPRIM_PRIM: usize = 64;
        const GPRIM_MAX: usize = 32;
        let u32_at = |o: usize| u32::from_le_bytes(cmd[o..o + 4].try_into().unwrap_or([0; 4]));
        let rt_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let fb_w = u32_at(13);
        let fb_h = u32_at(17);
        let pitch = u32_at(21);
        let flags = u32_at(25);
        let n = u16::from_le_bytes(cmd[29..31].try_into().unwrap_or([0; 2])) as usize;
        let fmt = cmd[31] as u32;
        let (pres_x, pres_y, pres_w, pres_h) = (u32_at(32), u32_at(36), u32_at(40), u32_at(44));
        if n == 0
            || n > GPRIM_MAX
            || fb_w == 0
            || fb_h == 0
            || pitch < fb_w.saturating_mul(4)
            || pitch % 4 != 0
            || fmt > 1
            || (flags & 2 == 0 && (pres_w == 0 || pres_h == 0))
        {
            return Err(abi::EINVAL);
        }
        let prims_end = GPRIM_HDR + n * GPRIM_PRIM;
        if cmd.len() < prims_end + 4 {
            return Err(abi::EINVAL);
        }
        let psf_len = u32_at(prims_end) as usize;
        let psf_start = prims_end + 4;
        let cells_hdr = psf_start
            .checked_add((psf_len + 3) & !3)
            .ok_or(abi::EINVAL)?;
        if cmd.len() < cells_hdr + 4 {
            return Err(abi::EINVAL);
        }
        let ncells = u32_at(cells_hdr) as usize;
        let cells_start = cells_hdr + 4;
        let cells_end = ncells
            .checked_mul(12)
            .and_then(|b| cells_start.checked_add(b))
            .ok_or(abi::EINVAL)?;
        if cmd.len() < cells_end {
            return Err(abi::EINVAL);
        }
        let frame_bytes = (pitch as u64)
            .checked_mul(fb_h as u64)
            .ok_or(abi::EINVAL)?;
        let rt = g
            .buffers
            .get(rt_h as usize)
            .and_then(|b| b.as_ref())
            .ok_or(abi::EINVAL)?;
        let rt_va = rt.device_va().ok_or(abi::EINVAL)?;
        if frame_bytes > rt.len() as u64 {
            return Err(abi::EINVAL);
        }
        drop(g);
        #[cfg(feature = "lxdde")]
        {
            let ran = crate::lxdde::submit_gprim(
                rt_va,
                pitch / 4,
                fb_w,
                fb_h,
                fmt,
                &cmd[GPRIM_HDR..prims_end],
                &cmd[psf_start..psf_start + psf_len],
                &cmd[cells_start..cells_end],
            );
            if ran != Ok(true) {
                return Err(abi::ENOTSUP);
            }
            if flags & 2 != 0 {
                return Ok(submit_bits(true));
            }
            let full_pres = pres_x == 0 && pres_y == 0 && pres_w == fb_w && pres_h == fb_h;
            return present_compositor_scanout(
                rt_va,
                pitch,
                frame_bytes as usize,
                pres_x,
                pres_y,
                pres_w,
                pres_h,
                full_pres,
            );
        }
        #[cfg(not(feature = "lxdde"))]
        {
            let _ = (rt_va, frame_bytes, pres_x, pres_y, pres_w, pres_h, fmt, cells_start, psf_start);
            return Err(abi::ENOSYS);
        }
    }
    if cmd.len() >= 5 && &cmd[..5] == b"GSCEN" && cmd.len() >= 53 {
        const GSCEN_HDR: usize = 53;
        const GSCEN_QUAD: usize = 36;
        let rt_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let fb_w = u32::from_le_bytes(cmd[13..17].try_into().unwrap_or([0; 4]));
        let fb_h = u32::from_le_bytes(cmd[17..21].try_into().unwrap_or([0; 4]));
        let pitch = u32::from_le_bytes(cmd[21..25].try_into().unwrap_or([0; 4]));
        let pres_x = u32::from_le_bytes(cmd[25..29].try_into().unwrap_or([0; 4]));
        let pres_y = u32::from_le_bytes(cmd[29..33].try_into().unwrap_or([0; 4]));
        let pres_w = u32::from_le_bytes(cmd[33..37].try_into().unwrap_or([0; 4]));
        let pres_h = u32::from_le_bytes(cmd[37..41].try_into().unwrap_or([0; 4]));
        let flags = u32::from_le_bytes(cmd[41..45].try_into().unwrap_or([0; 4]));
        let rgba = u32::from_le_bytes(cmd[45..49].try_into().unwrap_or([0; 4]));
        let n = u16::from_le_bytes(cmd[49..51].try_into().unwrap_or([0; 2])) as usize;
        if n > 19 || fb_w == 0 || fb_h == 0 || pitch == 0 || pres_w == 0 || pres_h == 0 {
            return Err(gscen_inval(line!()));
        }
        let need = GSCEN_HDR + n * GSCEN_QUAD;
        if cmd.len() < need {
            return Err(gscen_inval(line!()));
        }
        let frame_bytes = (pitch as u64)
            .checked_mul(fb_h as u64)
            .ok_or_else(|| gscen_inval(line!()))?;
        let rt_va = g
            .buffers
            .get(rt_h as usize)
            .and_then(|b| b.as_ref())
            .and_then(|b| b.device_va())
            .ok_or_else(|| gscen_inval(line!()))?;
        let cap = g
            .buffers
            .get(rt_h as usize)
            .and_then(|b| b.as_ref())
            .map(|b| b.len() as u64)
            .ok_or_else(|| gscen_inval(line!()))?;
        if frame_bytes > cap {
            return Err(gscen_inval(line!()));
        }
        let mut quads = alloc::vec![];
        let mut mezclas = alloc::vec![];
        for i in 0..n {
            let off = GSCEN_HDR + i * GSCEN_QUAD;
            let tex_h = u64::from_le_bytes(cmd[off..off + 8].try_into().unwrap_or([0; 8]));
            let dx = u32::from_le_bytes(cmd[off + 8..off + 12].try_into().unwrap_or([0; 4]));
            let dy = u32::from_le_bytes(cmd[off + 12..off + 16].try_into().unwrap_or([0; 4]));
            let w = u32::from_le_bytes(cmd[off + 16..off + 20].try_into().unwrap_or([0; 4]));
            let h = u32::from_le_bytes(cmd[off + 20..off + 24].try_into().unwrap_or([0; 4]));
            let tex_pitch = u32::from_le_bytes(cmd[off + 24..off + 28].try_into().unwrap_or([0; 4]));
            let sx = u32::from_le_bytes(cmd[off + 28..off + 32].try_into().unwrap_or([0; 4]));
            let sy = u32::from_le_bytes(cmd[off + 32..off + 36].try_into().unwrap_or([0; 4]));
            let tex_va = g
                .buffers
                .get(tex_h as usize)
                .and_then(|b| b.as_ref())
                .and_then(|b| b.device_va())
                .ok_or_else(|| gscen_inval(line!()))?;
            if w == 0 || h == 0 || tex_pitch == 0 {
                return Err(gscen_inval(line!()));
            }
            let src_off = (sy as u64)
                .checked_mul(tex_pitch as u64)
                .and_then(|p| p.checked_add((sx as u64).checked_mul(4)?))
                .ok_or_else(|| gscen_inval(line!()))?;
            let tex_src = tex_va.checked_add(src_off).ok_or_else(|| gscen_inval(line!()))?;
            // Mezcla con alfa (el puntero): sólo si el tramo de páginas que toca
            // cabe en los dos búferes; si no, se copia opaco como antes.
            let mezcla = if soso_wm_proto::gscen::quad_blend(flags, i) {
                let tex_cap = g
                    .buffers
                    .get(tex_h as usize)
                    .and_then(|b| b.as_ref())
                    .map(|b| b.len() as u64)
                    .unwrap_or(0);
                mezcla_cabe(dx, dy, pitch, cap, sx, sy, tex_pitch, tex_cap, w, h)
            } else {
                false
            };
            quads.push((tex_src, dx, dy, w, h, tex_pitch));
            mezclas.push((mezcla, tex_va, sx, sy));
        }
        drop(g);
        #[cfg(feature = "lxdde")]
        {
            if !crate::lxdde::gfx3d_ready() {
                return Err(abi::ENOTSUP);
            }
            // Con el CE: el CLEAR_SURFACE 3D de pantalla completa dejaba GR
            // parado en la ROG y el escritorio esperaba 5 s por frame.
            if flags & 1 != 0 {
                crate::lxdde::submit_rt_fill(rt_va, fb_w, fb_h, pitch, rgba)
                    .map_err(|_| gpu_eio(line!()))?;
            }
            for ((tex_src, dx, dy, w, h, tex_pitch), (mezcla, tex_va, sx, sy)) in
                quads.into_iter().zip(mezclas)
            {
                if mezcla {
                    mezclar_quad_cpu(rt_va, pitch, dx, dy, tex_va, tex_pitch, sx, sy, w, h)?;
                } else {
                    crate::lxdde::submit_3d_blit_tex(rt_va, pitch, dx, dy, tex_src, tex_pitch, w, h)
                        .map_err(|_| gpu_eio(line!()))?;
                }
            }
            if flags & soso_wm_proto::gscen::FLAG_NO_PRESENT != 0 {
                return Ok(submit_bits(true));
            }
            let full_pres =
                pres_x == 0 && pres_y == 0 && pres_w == fb_w && pres_h == fb_h;
            return present_compositor_scanout(
                rt_va,
                pitch,
                frame_bytes as usize,
                pres_x,
                pres_y,
                pres_w,
                pres_h,
                full_pres,
            );
        }
        #[cfg(not(feature = "lxdde"))]
        {
            let _ = (rt_va, frame_bytes, flags, rgba, n, pres_x, pres_y, quads, mezclas);
            return Err(abi::ENOSYS);
        }
    }
    if cmd.len() >= 5 && &cmd[..5] == b"GFRAM" && cmd.len() >= 53 {
        let rt_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let tex_h = u64::from_le_bytes(cmd[13..21].try_into().unwrap_or([0; 8]));
        let src_ptr = u64::from_le_bytes(cmd[21..29].try_into().unwrap_or([0; 8]));
        let gfram_flags = if cmd.len() >= soso_wm_proto::gfram::LEN_FLAGS {
            u32::from_le_bytes(cmd[61..65].try_into().unwrap_or([0; 4]))
        } else {
            0
        };
        let (fb_w, fb_h, pitch, dx, dy, rw, rh, rgba, legacy_src_len) =
            if cmd.len() >= 61 {
                let fb_w = u32::from_le_bytes(cmd[29..33].try_into().unwrap_or([0; 4]));
                let fb_h = u32::from_le_bytes(cmd[33..37].try_into().unwrap_or([0; 4]));
                let pitch = u32::from_le_bytes(cmd[37..41].try_into().unwrap_or([0; 4]));
                let dx = u32::from_le_bytes(cmd[41..45].try_into().unwrap_or([0; 4]));
                let dy = u32::from_le_bytes(cmd[45..49].try_into().unwrap_or([0; 4]));
                let rw = u32::from_le_bytes(cmd[49..53].try_into().unwrap_or([0; 4]));
                let rh = u32::from_le_bytes(cmd[53..57].try_into().unwrap_or([0; 4]));
                let rgba = u32::from_le_bytes(cmd[57..61].try_into().unwrap_or([0; 4]));
                (fb_w, fb_h, pitch, dx, dy, rw, rh, rgba, None)
            } else {
                let src_len = u64::from_le_bytes(cmd[29..37].try_into().unwrap_or([0; 8]));
                let fb_w = u32::from_le_bytes(cmd[37..41].try_into().unwrap_or([0; 4]));
                let fb_h = u32::from_le_bytes(cmd[41..45].try_into().unwrap_or([0; 4]));
                let pitch = u32::from_le_bytes(cmd[45..49].try_into().unwrap_or([0; 4]));
                let rgba = u32::from_le_bytes(cmd[49..53].try_into().unwrap_or([0; 4]));
                if fb_w == 0 || fb_h == 0 || pitch == 0 || src_len == 0 {
                    return Err(abi::EINVAL);
                }
                let frame_bytes = (pitch as u64)
                    .checked_mul(fb_h as u64)
                    .ok_or(abi::EINVAL)?;
                if src_len > frame_bytes {
                    return Err(abi::EINVAL);
                }
                (
                    fb_w,
                    fb_h,
                    pitch,
                    0,
                    0,
                    fb_w,
                    fb_h,
                    rgba,
                    Some(src_len),
                )
            };
        let frame_bytes = (pitch as u64)
            .checked_mul(fb_h as u64)
            .ok_or(abi::EINVAL)?;
        if fb_w == 0 || fb_h == 0 || pitch == 0 || frame_bytes == 0 || rw == 0 || rh == 0 {
            return Err(abi::EINVAL);
        }
        if dx >= fb_w || dy >= fb_h {
            return Err(abi::EINVAL);
        }
        if dx.saturating_add(rw) > fb_w || dy.saturating_add(rh) > fb_h {
            return Err(abi::EINVAL);
        }
        let (rt_va, tex_va, cap) = {
            let rt_buf = g
                .buffers
                .get(rt_h as usize)
                .and_then(|b| b.as_ref())
                .ok_or(abi::EINVAL)?;
            let tex_buf = g
                .buffers
                .get(tex_h as usize)
                .and_then(|b| b.as_ref())
                .ok_or(abi::EINVAL)?;
            (
                rt_buf.device_va().ok_or(abi::EINVAL)?,
                tex_buf.device_va().ok_or(abi::EINVAL)?,
                rt_buf.len() as u64,
            )
        };
        if frame_bytes > cap {
            return Err(abi::EINVAL);
        }
        drop(g);
        #[cfg(not(feature = "lxdde"))]
        {
            let _ = (
                rt_va,
                tex_va,
                src_ptr,
                fb_w,
                fb_h,
                pitch,
                dx,
                dy,
                rw,
                rh,
                rgba,
                frame_bytes,
                legacy_src_len,
                gfram_flags,
            );
            return Err(abi::ENOSYS);
        }
        #[cfg(feature = "lxdde")]
        {
            let full_damage = dx == 0 && dy == 0 && rw == fb_w && rh == fb_h;
            if !crate::lxdde::gfx3d_ready() {
                return Err(abi::ENOTSUP);
            }
            if let Some(src_len) = legacy_src_len {
                upload_from_user(tex_h, src_ptr, src_len).map_err(|_| gpu_eio(line!()))?;
            } else {
                upload_compositor_rect_from_user(tex_va, src_ptr, pitch, dx, dy, rw, rh)
                    .map_err(|_| gpu_eio(line!()))?;
            }
            if full_damage {
                crate::lxdde::submit_rt_fill(rt_va, fb_w, fb_h, pitch, rgba)
                    .map_err(|_| gpu_eio(line!()))?;
            }
            // La textura es una copia del frame entero (mismo pitch): el rectángulo
            // sucio está en (dx, dy) también en ella. Hasta 2026-12-08 se copiaba
            // desde su origen y un daño parcial ponía la esquina de arriba a la
            // izquierda del frame en su sitio (lo destapó la batería de la GPU).
            let tex_rect = tex_va + dy as u64 * pitch as u64 + dx as u64 * 4;
            crate::lxdde::submit_3d_blit_tex(rt_va, pitch, dx, dy, tex_rect, pitch, rw, rh)
                .map_err(|_| gpu_eio(line!()))?;
            if gfram_flags & soso_wm_proto::gfram::FLAG_NO_PRESENT != 0 {
                return Ok(submit_bits(true));
            }
            return present_compositor_scanout(
                rt_va,
                pitch,
                frame_bytes as usize,
                dx,
                dy,
                rw,
                rh,
                full_damage,
            );
        }
    }
    if cmd.len() >= 5 && &cmd[..5] == b"SAXPY" && cmd.len() >= 29 {
        let a = f32::from_le_bytes(cmd[5..9].try_into().unwrap_or([0; 4]));
        let x_h = u64::from_le_bytes(cmd[9..17].try_into().unwrap_or([0; 8]));
        let y_h = u64::from_le_bytes(cmd[17..25].try_into().unwrap_or([0; 8]));
        let n = u32::from_le_bytes(cmd[25..29].try_into().unwrap_or([0; 4])) as usize;
        let x = read_f32_vec(&g, x_h, n)?;
        let mut y = read_f32_vec(&g, y_h, n)?;
        drop(g);
        let on_gpu = if soft {
            for i in 0..n {
                y[i] = a * x[i] + y[i];
            }
            false
        } else {
            nvidia_compute::submit_saxpy(a, &x, &mut y).map_err(|_| gpu_eio(line!()))?
        };
        write_f32_buffer(&mut gpu().lock(), y_h, &y)?;
        return Ok(submit_bits(on_gpu) | y[0].to_bits() as u64);
    }
    if cmd.len() >= 5 && &cmd[..5] == b"MATVF" && cmd.len() >= 37 {
        let w_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let rows = u32::from_le_bytes(cmd[13..17].try_into().unwrap_or([0; 4])) as usize;
        let cols = u32::from_le_bytes(cmd[17..21].try_into().unwrap_or([0; 4])) as usize;
        let x_h = u64::from_le_bytes(cmd[21..29].try_into().unwrap_or([0; 8]));
        let y_h = u64::from_le_bytes(cmd[29..37].try_into().unwrap_or([0; 8]));
        // `x` e `y` se copian (son vectores); la MATRIZ no. Antes se copiaba
        // entera a un `Vec<f32>` en cada llamada —16 MiB por matvec en un modelo
        // de verdad, y por token—, que es exactamente el coste que el offload
        // viene a evitar.
        let x = read_f32_vec(&g, x_h, cols)?;
        let mut y = read_f32_vec(&g, y_h, rows)?;
        let w_va = g
            .buffers
            .get(w_h as usize)
            .and_then(|b| b.as_ref())
            .and_then(|b| b.device_va());
        let on_gpu = if soft {
            let w = f32_view(&g, w_h, rows * cols)?;
            for r in 0..rows {
                let mut sum = 0.0f32;
                for c in 0..cols {
                    sum += w[r * cols + c] * x[c];
                }
                y[r] = sum;
            }
            false
        } else if let Some(va) = w_va {
            match nvidia_compute::submit_matvec_resident(va, rows, cols, &x, &mut y) {
                Ok(true) => true,
                _ => {
                    drop(g);
                    return Ok(0);
                }
            }
        } else {
            let w = f32_view(&g, w_h, rows * cols)?;
            nvidia_compute::submit_matvec_f32(w, rows, cols, &x, &mut y)
                .map_err(|_| gpu_eio(line!()))?
        };
        drop(g);
        write_f32_buffer(&mut gpu().lock(), y_h, &y)?;
        return Ok(submit_bits(on_gpu));
    }
    if cmd.len() >= 5 && &cmd[..5] == b"MATVQ" && cmd.len() >= 38 {
        let w_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let rows = u32::from_le_bytes(cmd[13..17].try_into().unwrap_or([0; 4])) as usize;
        let cols = u32::from_le_bytes(cmd[17..21].try_into().unwrap_or([0; 4])) as usize;
        let x_h = u64::from_le_bytes(cmd[21..29].try_into().unwrap_or([0; 8]));
        let y_h = u64::from_le_bytes(cmd[29..37].try_into().unwrap_or([0; 8]));
        let dtype = cmd[37];
        // TODOS los guardias, aquí y antes de lanzar nada: en VRAM la GPU no
        // comprueba una sola cosa, así que un dtype equivocado o un `cols` que no
        // sea número entero de bloques leería la fila del tensor de al lado y
        // devolvería un vector perfectamente creíble. Este es el único sitio del
        // sistema donde se puede acotar.
        let Some(row_bytes) = sosomodel::dequant::row_bytes(dtype, cols) else {
            // Dtype no soportado o `cols` que no cuadra: no es un error del
            // llamante, es «esto lo haces tú» — se calcula en CPU.
            return Ok(0);
        };
        let total = rows.checked_mul(row_bytes).ok_or(abi::EINVAL)?;
        let cap = g
            .buffers
            .get(w_h as usize)
            .and_then(|b| b.as_ref())
            .ok_or(abi::EINVAL)?
            .len();
        if total > cap {
            return Err(abi::EINVAL);
        }
        let x = read_f32_vec(&g, x_h, cols)?;
        let mut y = read_f32_vec(&g, y_h, rows)?;
        let w_va = g
            .buffers
            .get(w_h as usize)
            .and_then(|b| b.as_ref())
            .and_then(|b| b.device_va());
        let on_gpu = if soft {
            // El dispositivo software descuantiza fila a fila con un scratch de
            // `cols`, no el tensor entero: es la referencia numérica del kernel
            // SASS y comparten implementación (`sosomodel::dequant`), que es lo que
            // impide que las dos versiones divieran sin que nada se ponga rojo.
            let w = g
                .buffers
                .get(w_h as usize)
                .and_then(|b| b.as_ref())
                .and_then(|b| b.bytes())
                .ok_or(abi::EINVAL)?;
            let mut scratch = alloc::vec![0f32; cols];
            for r in 0..rows {
                let fila = &w[r * row_bytes..(r + 1) * row_bytes];
                y[r] = sosomodel::dequant::matvec_row(dtype, fila, cols, &x, &mut scratch)
                    .ok_or(abi::EINVAL)?;
            }
            false
        } else if let Some(va) = w_va {
            // El driver baja `y` por un staging de MATVQ_MAX_FILAS filas: una cabeza de
            // logits (248 320 filas en Qwen3.6) se lanza por tramos sobre la misma
            // matriz residente. Sin esto se calculaba en CPU en cada token (~54 ms).
            let mut todo = true;
            let mut r0 = 0usize;
            while r0 < rows {
                let r1 = (r0 + MATVQ_MAX_FILAS).min(rows);
                let off = (r0 * row_bytes) as u64;
                match nvidia_compute::submit_matvec_q_resident(va + off, dtype, r1 - r0, cols, &x, &mut y[r0..r1]) {
                    Ok(true) => {}
                    _ => {
                        todo = false;
                        break;
                    }
                }
                r0 = r1;
            }
            if !todo {
                drop(g);
                return Ok(0);
            }
            true
        } else {
            // Asimétrico con MATVF a propósito: sin `device_va` la matriz está en
            // el heap del kernel, y descuantizarla con el bucle escalar de aquí es
            // estrictamente peor que el matvec fusionado con AVX2 que userspace ya
            // tiene sobre el shard mapeado. Que lo haga él.
            drop(g);
            return Ok(0);
        };
        drop(g);
        write_f32_buffer(&mut gpu().lock(), y_h, &y)?;
        return Ok(submit_bits(on_gpu));
    }
    if cmd.len() >= 5 && matches!(&cmd[..5], b"GRAFE" | b"GRAFA" | b"GRAFC" | b"GRAFL") {
        return grafo_cmd(g, soft, cmd);
    }
    if cmd.len() >= 5 && &cmd[..5] == b"GDNPS" && cmd.len() >= 41 {
        // Un paso de la recurrencia GDN con el estado residente. El estado no viaja:
        // vive en `estado` entre tokens y sólo lo leen o escriben este comando,
        // `gpu_map` y `gpu_read`.
        let est_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let n_k = u32::from_le_bytes(cmd[13..17].try_into().unwrap_or([0; 4])) as usize;
        let n_v = u32::from_le_bytes(cmd[17..21].try_into().unwrap_or([0; 4])) as usize;
        let d = u32::from_le_bytes(cmd[21..25].try_into().unwrap_or([0; 4])) as usize;
        let ent_h = u64::from_le_bytes(cmd[25..33].try_into().unwrap_or([0; 8]));
        let sal_h = u64::from_le_bytes(cmd[33..41].try_into().unwrap_or([0; 8]));
        if n_k == 0 || n_v == 0 || d == 0 || n_v % n_k != 0 || d > 256 || n_v > 4096 {
            return Err(abi::EINVAL);
        }
        let n_est = n_v * d * d;
        let n_ent = (2 * n_k + n_v) * d + 2 * n_v;
        require_buffer_owner(&g, est_h)?;
        let buf = g.buffers.get(est_h as usize).and_then(|b| b.as_ref()).ok_or(abi::EINVAL)?;
        if n_est * 4 > buf.len() {
            return Err(abi::EINVAL);
        }
        let est_va = buf.device_va();
        let ent = read_f32_vec(&g, ent_h, n_ent)?;
        let _ = f32_view(&g, sal_h, n_v * d)?;
        let mut sal = alloc::vec![0f32; n_v * d];
        let on_gpu = if soft {
            // La misma cuenta que `gdn_step` de soso-llm-core, en el mismo orden:
            // el dispositivo software da el resultado de la CPU bit a bit.
            let mut s = read_f32_vec(&g, est_h, n_est)?;
            let qk = n_k * d;
            for vh in 0..n_v {
                let kh = vh % n_k;
                let q = &ent[kh * d..(kh + 1) * d];
                let k = &ent[qk + kh * d..qk + (kh + 1) * d];
                let v = &ent[2 * qk + vh * d..2 * qk + (vh + 1) * d];
                let gg = ent[2 * qk + n_v * d + vh];
                let beta = ent[2 * qk + n_v * d + n_v + vh];
                let st = &mut s[vh * d * d..(vh + 1) * d * d];
                let o = &mut sal[vh * d..(vh + 1) * d];
                let mut delta = alloc::vec![0f32; d];
                for i in 0..d {
                    let ki = k[i];
                    let fila = &st[i * d..(i + 1) * d];
                    for j in 0..d {
                        delta[j] += fila[j] * ki;
                    }
                }
                for j in 0..d {
                    delta[j] = (v[j] - gg * delta[j]) * beta;
                }
                o.fill(0.0);
                for i in 0..d {
                    let ki = k[i];
                    let qi = q[i];
                    let fila = &mut st[i * d..(i + 1) * d];
                    for j in 0..d {
                        let ns = gg * fila[j] + ki * delta[j];
                        fila[j] = ns;
                        o[j] += ns * qi;
                    }
                }
            }
            drop(g);
            write_f32_buffer(&mut gpu().lock(), est_h, &s)?;
            false
        } else if let Some(va) = est_va {
            drop(g);
            match nvidia_compute::submit_gdn_paso(va, &ent, n_k, n_v, d, &mut sal) {
                Ok(true) => true,
                _ => return Ok(0),
            }
        } else {
            drop(g);
            return Ok(0);
        };
        write_f32_buffer(&mut gpu().lock(), sal_h, &sal)?;
        return Ok(submit_bits(on_gpu));
    }
    if cmd.len() >= 5 && &cmd[..5] == b"MATVN" && cmd.len() >= 19 {
        // Varios matvec con la misma `x`, una sola espera (decode). Todo o nada: si
        // una entrada no puede ir, COMPUTED=0 y userspace las hace una a una. Un
        // `y` a medias aquí sería un vector creíble del token anterior.
        let n = u16::from_le_bytes(cmd[5..7].try_into().unwrap_or([0; 2])) as usize;
        let cols = u32::from_le_bytes(cmd[7..11].try_into().unwrap_or([0; 4])) as usize;
        let x_h = u64::from_le_bytes(cmd[11..19].try_into().unwrap_or([0; 8]));
        const ENTRADA: usize = 21;
        if n == 0 || n > 16 || cmd.len() < 19 + n * ENTRADA {
            return Err(abi::EINVAL);
        }
        let x = read_f32_vec(&g, x_h, cols)?;
        let mut w_vas = alloc::vec::Vec::with_capacity(n);
        let mut dtypes = alloc::vec::Vec::with_capacity(n);
        let mut filas = alloc::vec::Vec::with_capacity(n);
        let mut ys = alloc::vec::Vec::with_capacity(n);
        let mut whs = alloc::vec::Vec::with_capacity(n);
        for i in 0..n {
            let o = 19 + i * ENTRADA;
            let dtype = cmd[o];
            let w_h = u64::from_le_bytes(cmd[o + 1..o + 9].try_into().unwrap_or([0; 8]));
            let rows = u32::from_le_bytes(cmd[o + 9..o + 13].try_into().unwrap_or([0; 4])) as usize;
            let y_h = u64::from_le_bytes(cmd[o + 13..o + 21].try_into().unwrap_or([0; 8]));
            let row_bytes = if dtype == 0 {
                cols.checked_mul(4).ok_or(abi::EINVAL)?
            } else {
                let Some(rb) = sosomodel::dequant::row_bytes(dtype, cols) else {
                    return Ok(0);
                };
                rb
            };
            let total = rows.checked_mul(row_bytes).ok_or(abi::EINVAL)?;
            let buf = g.buffers.get(w_h as usize).and_then(|b| b.as_ref()).ok_or(abi::EINVAL)?;
            if total > buf.len() {
                return Err(abi::EINVAL);
            }
            // Que el `y` exista y quepa, antes de lanzar nada.
            let _ = f32_view(&g, y_h, rows)?;
            w_vas.push(buf.device_va());
            dtypes.push(dtype as u32);
            filas.push(rows as u32);
            ys.push(y_h);
            whs.push((w_h, row_bytes));
        }
        let total: usize = filas.iter().map(|&r| r as usize).sum();
        let mut y = alloc::vec![0f32; total];
        let on_gpu = if soft {
            let mut scratch = alloc::vec![0f32; cols];
            let mut off = 0usize;
            for i in 0..n {
                let (w_h, row_bytes) = whs[i];
                let rows = filas[i] as usize;
                let w = g
                    .buffers
                    .get(w_h as usize)
                    .and_then(|b| b.as_ref())
                    .and_then(|b| b.bytes())
                    .ok_or(abi::EINVAL)?;
                for r in 0..rows {
                    let fila = &w[r * row_bytes..(r + 1) * row_bytes];
                    y[off + r] = if dtypes[i] == 0 {
                        fila.chunks_exact(4)
                            .zip(x.iter())
                            .map(|(b, xv)| f32::from_le_bytes([b[0], b[1], b[2], b[3]]) * xv)
                            .sum()
                    } else {
                        sosomodel::dequant::matvec_row(dtypes[i] as u8, fila, cols, &x, &mut scratch)
                            .ok_or(abi::EINVAL)?
                    };
                }
                off += rows;
            }
            false
        } else if w_vas.iter().all(|v| v.is_some()) {
            let vas: alloc::vec::Vec<u64> = w_vas.iter().map(|v| v.unwrap_or(0)).collect();
            match nvidia_compute::submit_matvec_multi(&vas, &dtypes, &filas, cols, &x, &mut y) {
                Ok(true) => true,
                _ => {
                    drop(g);
                    return Ok(0);
                }
            }
        } else {
            drop(g);
            return Ok(0);
        };
        drop(g);
        let mut gg = gpu().lock();
        let mut off = 0usize;
        for i in 0..n {
            let rows = filas[i] as usize;
            write_f32_buffer(&mut gg, ys[i], &y[off..off + rows])?;
            off += rows;
        }
        return Ok(submit_bits(on_gpu));
    }
    if cmd.len() >= 5 && &cmd[..5] == b"MATMQ" && cmd.len() >= 42 {
        // MATMF con la matriz cuantizada (u8 dtype al final): `n` vectores contra la
        // misma matriz residente, que el kernel decodifica una vez por tanda. Es el
        // prefill; los guardias son los de MATVQ.
        let w_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let rows = u32::from_le_bytes(cmd[13..17].try_into().unwrap_or([0; 4])) as usize;
        let cols = u32::from_le_bytes(cmd[17..21].try_into().unwrap_or([0; 4])) as usize;
        let n = u32::from_le_bytes(cmd[21..25].try_into().unwrap_or([0; 4])) as usize;
        let x_h = u64::from_le_bytes(cmd[25..33].try_into().unwrap_or([0; 8]));
        let y_h = u64::from_le_bytes(cmd[33..41].try_into().unwrap_or([0; 8]));
        let dtype = cmd[41];
        let Some(row_bytes) = sosomodel::dequant::row_bytes(dtype, cols) else {
            return Ok(0);
        };
        let total = rows.checked_mul(row_bytes).ok_or(abi::EINVAL)?;
        let cap = g
            .buffers
            .get(w_h as usize)
            .and_then(|b| b.as_ref())
            .ok_or(abi::EINVAL)?
            .len();
        if total > cap || n == 0 {
            return Err(abi::EINVAL);
        }
        let x = read_f32_vec(&g, x_h, cols.checked_mul(n).ok_or(abi::EINVAL)?)?;
        let mut y = read_f32_vec(&g, y_h, rows.checked_mul(n).ok_or(abi::EINVAL)?)?;
        let w_va = g
            .buffers
            .get(w_h as usize)
            .and_then(|b| b.as_ref())
            .and_then(|b| b.device_va());
        let on_gpu = if soft {
            let w = g
                .buffers
                .get(w_h as usize)
                .and_then(|b| b.as_ref())
                .and_then(|b| b.bytes())
                .ok_or(abi::EINVAL)?;
            let mut scratch = alloc::vec![0f32; cols];
            for t in 0..n {
                let xt = &x[t * cols..(t + 1) * cols];
                for r in 0..rows {
                    let fila = &w[r * row_bytes..(r + 1) * row_bytes];
                    y[t * rows + r] = sosomodel::dequant::matvec_row(dtype, fila, cols, xt, &mut scratch)
                        .ok_or(abi::EINVAL)?;
                }
            }
            false
        } else if let Some(va) = w_va {
            match nvidia_compute::submit_matmul_q_resident(va, dtype, rows, cols, n, &x, &mut y) {
                Ok(true) => true,
                _ => {
                    drop(g);
                    return Ok(0);
                }
            }
        } else {
            drop(g);
            return Ok(0);
        };
        drop(g);
        write_f32_buffer(&mut gpu().lock(), y_h, &y)?;
        return Ok(submit_bits(on_gpu));
    }
    if cmd.len() >= 5 && &cmd[..5] == b"MATMF" && cmd.len() >= 41 {
        let w_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let rows = u32::from_le_bytes(cmd[13..17].try_into().unwrap_or([0; 4])) as usize;
        let cols = u32::from_le_bytes(cmd[17..21].try_into().unwrap_or([0; 4])) as usize;
        let n = u32::from_le_bytes(cmd[21..25].try_into().unwrap_or([0; 4])) as usize;
        let x_h = u64::from_le_bytes(cmd[25..33].try_into().unwrap_or([0; 8]));
        let y_h = u64::from_le_bytes(cmd[33..41].try_into().unwrap_or([0; 8]));
        let x = read_f32_vec(&g, x_h, cols * n)?;
        let mut y = read_f32_vec(&g, y_h, rows * n)?;
        let w_va = g
            .buffers
            .get(w_h as usize)
            .and_then(|b| b.as_ref())
            .and_then(|b| b.device_va());
        let on_gpu = if soft {
            false
        } else if let Some(va) = w_va {
            match nvidia_compute::submit_matmul_resident(va, rows, cols, n, &x, &mut y) {
                Ok(true) => true,
                _ => {
                    drop(g);
                    return Ok(0);
                }
            }
        } else {
            drop(g);
            return Ok(0);
        };
        drop(g);
        write_f32_buffer(&mut gpu().lock(), y_h, &y)?;
        return Ok(submit_bits(on_gpu));
    }
    if cmd.len() >= 5 && &cmd[..5] == b"SOFTM" && cmd.len() >= 21 {
        let x_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let rows = u32::from_le_bytes(cmd[13..17].try_into().unwrap_or([0; 4])) as usize;
        let cols = u32::from_le_bytes(cmd[17..21].try_into().unwrap_or([0; 4])) as usize;
        let mut x = read_f32_vec(&g, x_h, rows * cols)?;
        let on_gpu = if soft {
            for row in x.chunks_mut(cols) {
                let max = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                let mut sum = 0.0f32;
                for v in row.iter_mut() {
                    *v = soft_expf(*v - max);
                    sum += *v;
                }
                if sum > 0.0 {
                    for v in row.iter_mut() {
                        *v /= sum;
                    }
                }
            }
            false
        } else {
            nvidia_compute::submit_softmax_rows(&mut x, rows, cols).unwrap_or(false)
        };
        drop(g);
        write_f32_buffer(&mut gpu().lock(), x_h, &x)?;
        return Ok(submit_bits(on_gpu));
    }
    if cmd.len() >= 5 && &cmd[..5] == b"RMSNR" && cmd.len() >= 33 {
        let x_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let w_h = u64::from_le_bytes(cmd[13..21].try_into().unwrap_or([0; 8]));
        let rows = u32::from_le_bytes(cmd[21..25].try_into().unwrap_or([0; 4])) as usize;
        let cols = u32::from_le_bytes(cmd[25..29].try_into().unwrap_or([0; 4])) as usize;
        let eps = f32::from_le_bytes(cmd[29..33].try_into().unwrap_or([0; 4]));
        let mut x = read_f32_vec(&g, x_h, rows * cols)?;
        let weight = read_f32_vec(&g, w_h, cols)?;
        let on_gpu = if soft {
            false
        } else {
            nvidia_compute::submit_rmsnorm_rows(&mut x, &weight, rows, cols, eps)
                .unwrap_or(false)
        };
        if !on_gpu {
            for row in x.chunks_mut(cols) {
                let n = cols as f32;
                let var = row.iter().map(|v| v * v).sum::<f32>() / n;
                let scale = 1.0 / soft_sqrtf(var + eps);
                for (xi, w) in row.iter_mut().zip(weight.iter()) {
                    *xi = *xi * scale * w;
                }
            }
        }
        drop(g);
        write_f32_buffer(&mut gpu().lock(), x_h, &x)?;
        return Ok(submit_bits(on_gpu));
    }
    if cmd.len() >= 5 && &cmd[..5] == b"LNORM" && cmd.len() >= 45 {
        let x_h = u64::from_le_bytes(cmd[5..13].try_into().unwrap_or([0; 8]));
        let w_h = u64::from_le_bytes(cmd[13..21].try_into().unwrap_or([0; 8]));
        let b_h = u64::from_le_bytes(cmd[21..29].try_into().unwrap_or([0; 8]));
        let rows = u32::from_le_bytes(cmd[29..33].try_into().unwrap_or([0; 4])) as usize;
        let cols = u32::from_le_bytes(cmd[33..37].try_into().unwrap_or([0; 4])) as usize;
        let eps = f32::from_le_bytes(cmd[37..41].try_into().unwrap_or([0; 4]));
        let mut x = read_f32_vec(&g, x_h, rows * cols)?;
        let weight = read_f32_vec(&g, w_h, cols)?;
        let bias = read_f32_vec(&g, b_h, cols)?;
        let on_gpu = if soft {
            false
        } else {
            nvidia_compute::submit_layernorm_rows(&mut x, &weight, &bias, rows, cols, eps)
                .unwrap_or(false)
        };
        if !on_gpu {
            for row in x.chunks_mut(cols) {
                let n = cols as f32;
                let mean = row.iter().sum::<f32>() / n;
                let var = row.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / n;
                let scale = 1.0 / soft_sqrtf(var + eps);
                for (xi, (w, b)) in row.iter_mut().zip(weight.iter().zip(bias.iter())) {
                    *xi = (*xi - mean) * scale * w + b;
                }
            }
        }
        drop(g);
        write_f32_buffer(&mut gpu().lock(), x_h, &x)?;
        return Ok(submit_bits(on_gpu));
    }
    if cmd.len() >= 7 && &cmd[..5] == b"BATCH" {
        let n = u16::from_le_bytes(cmd[5..7].try_into().unwrap_or([0; 2])) as usize;
        let mut off = 7usize;
        let mut any_gpu = false;
        let mut enqueued = 0u32;
        if !soft {
            nvidia_compute::batch_begin();
        }
        // Cada entrada: u8 fmt + u64 w + u32 rows + u32 cols + u64 x + u64 y = 33 B
        // (`soso-gpu`, `matvec_batch`). Hasta 2026-12-08 se pedían 38 y la última
        // entrada de todos los lotes se saltaba sin error: su `y` se quedaba con lo
        // del token anterior (lo destapó el lote de la batería de la GPU).
        const BATCH_ENTRADA: usize = 33;
        for _ in 0..n {
            if off + BATCH_ENTRADA > cmd.len() {
                break;
            }
            let fmt = cmd[off];
            off += 1;
            let w_h = u64::from_le_bytes(cmd[off..off + 8].try_into().unwrap_or([0; 8]));
            off += 8;
            let rows = u32::from_le_bytes(cmd[off..off + 4].try_into().unwrap_or([0; 4])) as usize;
            off += 4;
            let cols = u32::from_le_bytes(cmd[off..off + 4].try_into().unwrap_or([0; 4])) as usize;
            off += 4;
            let x_h = u64::from_le_bytes(cmd[off..off + 8].try_into().unwrap_or([0; 8]));
            off += 8;
            let y_h = u64::from_le_bytes(cmd[off..off + 8].try_into().unwrap_or([0; 8]));
            off += 8;
            let x = read_f32_vec(&g, x_h, cols)?;
            let w_va = g
                .buffers
                .get(w_h as usize)
                .and_then(|b| b.as_ref())
                .and_then(|b| b.device_va());
            let y_va = g
                .buffers
                .get(y_h as usize)
                .and_then(|b| b.as_ref())
                .and_then(|b| b.device_va());
            let on_gpu = if soft {
                let mut y = read_f32_vec(&g, y_h, rows)?;
                let gpu_ok = if fmt == 0 {
                    w_va.is_some_and(|va| {
                        nvidia_compute::submit_matvec_resident(va, rows, cols, &x, &mut y)
                            .unwrap_or(false)
                    })
                } else {
                    w_va.is_some_and(|va| {
                        nvidia_compute::submit_matvec_q_resident(va, fmt, rows, cols, &x, &mut y)
                            .unwrap_or(false)
                    })
                };
                if gpu_ok {
                    write_f32_buffer(&mut g, y_h, &y)?;
                }
                gpu_ok
            } else if let (Some(w_va), Some(y_va)) = (w_va, y_va) {
                let sem = enqueued;
                let ok = if fmt == 0 {
                    nvidia_compute::enqueue_matvec_resident(w_va, rows, cols, &x, y_va, sem)
                        .unwrap_or(false)
                } else {
                    nvidia_compute::enqueue_matvec_q_resident(w_va, fmt, rows, cols, &x, y_va, sem)
                        .unwrap_or(false)
                };
                if ok {
                    enqueued = enqueued.saturating_add(1);
                }
                ok
            } else {
                false
            };
            any_gpu |= on_gpu;
        }
        drop(g);
        if !soft {
            nvidia_compute::batch_end();
            for sem in 0..enqueued {
                let _ = nvidia_compute::wait_fence(sem);
            }
        }
        return Ok(submit_bits(any_gpu));
    }
    // Legacy: SAXPY con datos embebidos (tests)
    if cmd.len() >= 8 && &cmd[..5] == b"SAXPY" {
        let a = f32::from_le_bytes(cmd[5..9].try_into().unwrap_or([0; 4]));
        let x = [1.0f32, 2.0, 3.0];
        let mut y = [0.0f32; 3];
        if nvidia_compute::submit_saxpy(a, &x, &mut y).is_ok() {
            return Ok(y[0].to_bits() as u64);
        }
    }
    Ok(0)
}

/// Espera a que termine un QMD encolado de forma asíncrona.
pub fn wait_fence(sem_slot: u64) -> Result<u64, i64> {
    let g = gpu().lock();
    if !g.present || !g.compute {
        return Err(abi::ENOSYS);
    }
    if g.vendor != GPU_VENDOR_NVIDIA && g.vendor != GPU_VENDOR_SOFT {
        return Err(abi::ENOSYS);
    }
    drop(g);
    if nvidia_compute::wait_fence(sem_slot as u32).is_ok() {
        Ok(0)
    } else {
        Err(abi::EIO)
    }
}

/// `COMPUTED` va siempre que hemos escrito el búfer; `ON_GPU` sólo si lo hizo la
/// tarjeta. Ponerlos juntos en una función evita que un camino se olvide de uno.
/// Los comandos del grafo de decode (ver la lista de comandos de `submit`). El dispositivo software no
/// tiene grafo: ENOTSUP, y userspace sigue con el decode capa a capa.
fn grafo_cmd(mut g: spin::MutexGuard<'_, GpuState>, soft: bool, cmd: &[u8]) -> Result<u64, i64> {
    const IO_MAX: usize = 0x4c0000;
    if soft || g.vendor != GPU_VENDOR_NVIDIA {
        return Err(abi::ENOTSUP);
    }
    let yo = crate::task::current_space_id().ok_or(abi::EINVAL)?;
    let rd32 = |o: usize| -> Result<u32, i64> {
        Ok(u32::from_le_bytes(cmd.get(o..o + 4).ok_or(abi::EINVAL)?.try_into().map_err(|_| abi::EINVAL)?))
    };
    let rd64 = |o: usize| -> Result<u64, i64> {
        Ok(u64::from_le_bytes(cmd.get(o..o + 8).ok_or(abi::EINVAL)?.try_into().map_err(|_| abi::EINVAL)?))
    };
    let mut nada = 0u64;
    match &cmd[..5] {
        b"GRAFE" => {
            g.grafo = Grafo::default();
            drop(g);
            nvidia_compute::grafo(0, 0, 0, 0, &[], &mut nada).map_err(|()| abi::ENOTSUP)?;
            let mut g = gpu().lock();
            g.grafo = Grafo { estado: 1, dueno: yo, handles: Vec::new() };
            Ok(submit_bits(true))
        }
        b"GRAFA" => {
            if g.grafo.estado != 1 || g.grafo.dueno != yo || cmd.len() < 7 {
                return Err(abi::EINVAL);
            }
            let n = u16::from_le_bytes([cmd[5], cmd[6]]) as usize;
            let mut o = 7usize;
            for _ in 0..n {
                let tipo = *cmd.get(o).ok_or(abi::EINVAL)?;
                let id = cmd[o + 1] as u32;
                let np = *cmd.get(o + 2).ok_or(abi::EINVAL)? as usize;
                let gx = rd32(o + 4)?;
                let gy = rd32(o + 8)?;
                o += 12;
                if np > 24 {
                    return Err(abi::EINVAL);
                }
                let mut p = [0u64; 24];
                // Bytes que hay detrás de cada parámetro que apunta a memoria (para acotar el matvec).
                let mut cap = [usize::MAX; 24];
                for (i, pi) in p.iter_mut().enumerate().take(np) {
                    let etq = *cmd.get(o).ok_or(abi::EINVAL)?;
                    let val = rd64(o + 1)?;
                    let off = rd32(o + 9)? as usize;
                    o += 13;
                    *pi = match etq {
                        0 => val,
                        1 => {
                            require_buffer_owner(&g, val)?;
                            let buf = g.buffers.get(val as usize).and_then(|b| b.as_ref()).ok_or(abi::EINVAL)?;
                            let va = buf.device_va().ok_or(abi::EINVAL)?;
                            if off > buf.len() {
                                return Err(abi::EINVAL);
                            }
                            cap[i] = buf.len() - off;
                            if !g.grafo.handles.contains(&val) {
                                g.grafo.handles.push(val);
                            }
                            va + off as u64
                        }
                        2 => {
                            if off >= IO_MAX {
                                return Err(abi::EINVAL);
                            }
                            cap[i] = IO_MAX - off;
                            nvidia_compute::grafo_io_va() + off as u64
                        }
                        _ => return Err(abi::EINVAL),
                    };
                }
                let r = if tipo == 1 || tipo == 2 {
                    // matvec: w, x, y, filas, columnas — que la matriz, `x` e `y` quepan en lo que apuntan.
                    // Tipo 2: `x` ya cuantizada (int8[cols] y una escala f32 por cada 32), sólo cuantizados.
                    if np != 5 || (tipo == 2 && id == 0) {
                        return Err(abi::EINVAL);
                    }
                    let (filas, cols) = (p[3] as usize, p[4] as usize);
                    let rb = if id == 0 {
                        cols.checked_mul(4).ok_or(abi::EINVAL)?
                    } else {
                        sosomodel::dequant::row_bytes(id as u8, cols).ok_or(abi::EINVAL)?
                    };
                    let x_bytes = if tipo == 2 { cols + cols / 32 * 4 } else { cols * 4 };
                    if filas.checked_mul(rb).ok_or(abi::EINVAL)? > cap[0] || x_bytes > cap[1] || filas * 4 > cap[2] {
                        return Err(abi::EINVAL);
                    }
                    let a = if tipo == 2 { id | 0x100 } else { id };
                    nvidia_compute::grafo(2, a, 0, 0, &p[..5], &mut nada)
                } else if tipo == 3 {
                    // matmul MMQ (prefill): w, x cuantizada de `ntok` tokens, y, filas, columnas, ntok.
                    if np != 6 || id == 0 {
                        return Err(abi::EINVAL);
                    }
                    let (filas, cols, ntok) = (p[3] as usize, p[4] as usize, p[5] as usize);
                    let rb = sosomodel::dequant::row_bytes(id as u8, cols).ok_or(abi::EINVAL)?;
                    let x_bytes = ntok.checked_mul(cols + cols / 32 * 4).ok_or(abi::EINVAL)?;
                    let y_bytes = ntok.checked_mul(filas).and_then(|v| v.checked_mul(4)).ok_or(abi::EINVAL)?;
                    if ntok == 0 || filas.checked_mul(rb).ok_or(abi::EINVAL)? > cap[0] || x_bytes > cap[1] || y_bytes > cap[2] {
                        return Err(abi::EINVAL);
                    }
                    nvidia_compute::grafo(2, id | 0x200, 0, 0, &p[..6], &mut nada)
                } else if tipo == 0 {
                    nvidia_compute::grafo(1, id, gx, gy, &p[..np], &mut nada)
                } else {
                    return Err(abi::EINVAL);
                };
                if r.is_err() {
                    g.grafo = Grafo::default();
                    return Err(abi::EIO);
                }
            }
            Ok(submit_bits(true))
        }
        b"GRAFC" => {
            if g.grafo.estado != 1 || g.grafo.dueno != yo {
                return Err(abi::EINVAL);
            }
            if nvidia_compute::grafo(3, 0, 0, 0, &[], &mut nada).is_err() {
                g.grafo = Grafo::default();
                return Err(abi::EIO);
            }
            g.grafo.estado = 2;
            Ok(submit_bits(true))
        }
        _ => {
            // GRAFL
            if g.grafo.estado != 2 || g.grafo.dueno != yo {
                return Err(abi::EINVAL);
            }
            let n_in = rd32(5)? as usize;
            let out_ptr = rd64(9)?;
            let out_off = rd32(17)? as usize;
            let out_len = rd32(21)? as usize;
            let entrada = cmd.get(25..25 + n_in).ok_or(abi::EINVAL)?;
            if n_in > IO_MAX || out_off.checked_add(out_len).is_none_or(|f| f > IO_MAX) {
                return Err(abi::EINVAL);
            }
            let mut io = 0u64;
            let tam = nvidia_compute::grafo(5, 0, 0, 0, &[], &mut io).map_err(|()| abi::EIO)? as usize;
            if io == 0 || tam < IO_MAX {
                return Err(abi::EIO);
            }
            // SAFETY: la ventana de E/S es memoria del driver, mapeada en el kernel, de `tam` bytes; sólo se toca con el
            // candado de la GPU, que tenemos.
            let ventana = unsafe { core::slice::from_raw_parts_mut(io as *mut u8, tam) };
            ventana[..n_in].copy_from_slice(entrada);
            if nvidia_compute::grafo(4, n_in as u32, out_off as u32, out_len as u32, &[], &mut nada).is_err() {
                // El token no salió: el estado (GDN, KV) puede haber avanzado a medias. Quien llama lo da por perdido.
                g.grafo = Grafo::default();
                return Err(abi::EIO);
            }
            crate::task::with_current(|p| {
                let space = p.space.as_ref().ok_or(abi::EFAULT)?;
                space.write_user(out_ptr, &ventana[out_off..out_off + out_len]).ok_or(abi::EFAULT)
            })?;
            Ok(submit_bits(true))
        }
    }
}

fn submit_bits(on_gpu: bool) -> u64 {
    abi::GPU_SUBMIT_COMPUTED | if on_gpu { abi::GPU_SUBMIT_ON_GPU } else { 0 }
}

/// Vista `&[f32]` de un búfer, sin copia. Es lo que se usa para la matriz.
fn f32_view(g: &GpuState, handle: u64, elems: usize) -> Result<&[f32], i64> {
    require_buffer_owner(g, handle)?;
    g.buffers
        .get(handle as usize)
        .and_then(|b| b.as_ref())
        .ok_or(abi::EINVAL)?
        .f32s(elems)
        .ok_or(abi::EINVAL)
}

/// Copia de un búfer a un `Vec<f32>`. Sólo para los VECTORES (x, y): son de
/// `rows`/`cols` elementos, no de `rows*cols`, y el destino tiene que ser
/// `&mut` mientras la matriz sigue prestada del mismo `Vec` de búferes.
fn read_f32_vec(g: &GpuState, handle: u64, elems: usize) -> Result<Vec<f32>, i64> {
    Ok(f32_view(g, handle, elems)?.to_vec())
}

fn write_f32_buffer(g: &mut GpuState, handle: u64, data: &[f32]) -> Result<(), i64> {
    require_buffer_owner(g, handle)?;
    let slot = g
        .buffers
        .get_mut(handle as usize)
        .and_then(|b| b.as_mut())
        .ok_or(abi::EINVAL)?;
    let bytes = data.len() * 4;
    if slot.len() < bytes {
        return Err(abi::EINVAL);
    }
    let buf = slot.bytes_mut().ok_or(abi::EINVAL)?;
    buf[..bytes].copy_from_slice(unsafe {
        core::slice::from_raw_parts(data.as_ptr().cast::<u8>(), bytes)
    });
    Ok(())
}
