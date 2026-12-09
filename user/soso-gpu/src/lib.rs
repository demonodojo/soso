//! Despacho GPU vía syscalls del kernel (G5).

#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use libsoso::sys;
use soso_abi as abi;
use soso_llm_core::gpu::{dtype_iq_gpu, dtype_ofrecible, GpuDispatch, GpuStats, MatvecOp};
use soso_llm_core::layer::TensorView;
use soso_llm_core::quant::{dequant_mxfp4, dequant_q4_k, dequant_q8_0};
use soso_llm_core::gemm::matvec_f32;
use soso_llm_core::sched::{tramo_idx, CostModel};
use sosomodel::dequant::row_bytes;
use sosomodel::layout::{DTYPE_F32, DTYPE_MXFP4, DTYPE_Q4_K, DTYPE_Q8_0};

/// Pesos ya residentes en el dispositivo, indexados por el nombre del tensor.
///
/// Por NOMBRE y no por dirección: los shards del modelo están mapeados y se
/// pueden desmapear, así que una dirección reutilizada por otro tensor devolvería
/// pesos ajenos con toda la pinta de estar bien. El nombre lo da el ejecutor de
/// capas, que es quien sabe cuál es.
struct Resident {
    key: String,
    bytes: u64,
    handle: u64,
    /// **Qué hay dentro del búfer**, que no es lo mismo que el dtype del tensor:
    /// un Q4_K con `cols` que no sea múltiplo de 256 se sube descuantizado y aquí
    /// pone `F32`.
    ///
    /// Sin este campo el fallo es mortal y mudo: subir bloques Q4_K en crudo y
    /// lanzar `MATVF` hace que el kernel lea nibbles como si fueran f32. Salen
    /// números finitos, sale texto plausible, y no hay ningún error. Por eso
    /// `matvec` despacha por esto y **nunca** vuelve a mirar `view.dtype`.
    fmt: Formato,
}

/// Lo que de verdad está en el búfer del dispositivo.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Formato {
    F32,
    Q4K,
    Q80,
    /// i-quants y Q5_K en crudo (`matvec_iq` del driver), con su dtype de soso.
    Iq(u8),
}

/// Tope de filas de un MATVN: el `y` de todas va seguido en 1 MiB del driver.
const MATVN_MAX_FILAS: usize = 262144;

/// Búfer de trabajo del que sí hace falta saber cuánto se reservó.
struct Scratch {
    handle: u64,
    bytes: u64,
}

impl Scratch {
    const NONE: Scratch = Scratch {
        handle: u64::MAX,
        bytes: 0,
    };
}

/// `SOSO_GPU_COMPARAR=1`: cada resultado que da la GPU se repite en CPU
/// (`matvec_view`) y se compara. Una línea por discrepancia (las 40 primeras) y
/// un resumen cada 500 operaciones. Es para la placa: «`ask` da texto
/// incoherente» no dice qué tensor ni qué kernel, y la batería sólo prueba
/// tamaños pequeños con pesos sintéticos.
mod decode;

mod comparar {
    use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering::Relaxed};
    use soso_llm_core::layer::{matvec_view, TensorView};

    static ESTADO: AtomicU8 = AtomicU8::new(0); // 0 = sin mirar, 1 = no, 2 = sí
    static OPS: AtomicU64 = AtomicU64::new(0);
    static MALAS: AtomicU64 = AtomicU64::new(0);
    static AVISOS: AtomicU32 = AtomicU32::new(0);
    /// Peor error relativo visto, en millonésimas.
    static PEOR: AtomicU64 = AtomicU64::new(0);

    /// Error relativo por encima del cual se avisa. MMVQ cuantiza `x` a int8: el
    /// error normal de un i-quant o un Q4_K ronda el 1 %; f32 debería dar ~0.
    const COTA: f64 = 0.05;

    pub fn activo() -> bool {
        match ESTADO.load(Relaxed) {
            1 => false,
            2 => true,
            _ => {
                let mut buf = [0u8; 8];
                let n = libsoso::sys::getenv("SOSO_GPU_COMPARAR", &mut buf);
                let si = n > 0 && buf[0] != b'0';
                ESTADO.store(if si { 2 } else { 1 }, Relaxed);
                if si {
                    libsoso::println!("gpu-cmp: comparando cada resultado de la GPU con la CPU (cota {COTA})");
                }
                si
            }
        }
    }

    /// Relee los pesos de la VRAM (`handle`) y los compara byte a byte con los del
    /// modelo: separa «el kernel calcula mal» de «lo que hay en la VRAM no es el
    /// tensor». Una vez por discrepancia avisada.
    pub fn pesos(key: &str, handle: u64, view: &TensorView<'_>) {
        let n = view.bytes.len();
        let mut leido = alloc::vec![0u8; n];
        let rc = libsoso::sys::gpu_read(handle, leido.as_mut_ptr() as u64, n as u64);
        if rc < 0 {
            libsoso::println!("gpu-cmp:   {key}: no pude releer los pesos de la VRAM (rc={rc})");
            return;
        }
        let mut distintos = 0usize;
        let mut primero = usize::MAX;
        let mut ultimo = 0usize;
        for (i, (a, b)) in leido.iter().zip(view.bytes.iter()).enumerate() {
            if a != b {
                distintos += 1;
                if primero == usize::MAX {
                    primero = i;
                }
                ultimo = i;
            }
        }
        if distintos == 0 {
            libsoso::println!("gpu-cmp:   {key}: los {n} bytes de la VRAM son los del modelo (el fallo es del cálculo)");
        } else {
            libsoso::println!(
                "gpu-cmp:   {key}: {distintos} de {n} bytes distintos en la VRAM, del {primero} al {ultimo} (puntero del modelo %4096 = {})",
                view.bytes.as_ptr() as usize % 4096
            );
        }
    }

    /// La operación comparada anterior: la que corrió en la GPU justo antes.
    static mut ULTIMA: alloc::string::String = alloc::string::String::new();

    /// `true` si la discrepancia se avisó (para que quien llama relea los pesos).
    pub fn una(que: &str, key: &str, view: &TensorView<'_>, rows: usize, cols: usize, x: &[f32], gpu: &[f32]) -> bool {
        let mut cpu = alloc::vec![0.0f32; rows];
        if matvec_view(view, rows, cols, x, &mut cpu).is_err() {
            return false;
        }
        let (mut num, mut den) = (0.0f64, 0.0f64);
        let mut fila_peor = 0usize;
        let mut dif_peor = 0.0f64;
        let mut no_finitos = 0usize;
        for (i, (&g, &c)) in gpu.iter().zip(cpu.iter()).enumerate() {
            if !g.is_finite() {
                no_finitos += 1;
                continue;
            }
            let d = (g as f64 - c as f64).abs();
            num += d * d;
            den += (c as f64) * (c as f64);
            if d > dif_peor {
                dif_peor = d;
                fila_peor = i;
            }
        }
        let rel = if den > 0.0 { libm_sqrt(num / den) } else { libm_sqrt(num) };
        let n = OPS.fetch_add(1, Relaxed) + 1;
        PEOR.fetch_max((rel * 1e6) as u64, Relaxed);
        let mut avisada = false;
        if rel > COTA || no_finitos > 0 {
            MALAS.fetch_add(1, Relaxed);
            if AVISOS.fetch_add(1, Relaxed) < 40 {
                avisada = true;
                emular_fila(key, view, cols, fila_peor, x);
                libsoso::println!(
                    "gpu-cmp: MAL {que} {key} dtype={} {rows}x{cols}: error rel {:.4}, no finitos {no_finitos}, peor fila {fila_peor} gpu={} cpu={}",
                    view.dtype,
                    rel,
                    gpu[fila_peor],
                    cpu[fila_peor]
                );
                #[allow(static_mut_refs)]
                let antes = unsafe { ULTIMA.clone() };
                libsoso::println!("gpu-cmp:   justo antes: {antes}");
            }
        }
        #[allow(static_mut_refs)]
        unsafe {
            ULTIMA = alloc::format!("{que} {key} dtype={} {rows}x{cols} (error rel {rel:.4})", view.dtype);
        }
        if n % 500 == 0 {
            resumen();
        }
        avisada
    }

    /// La fila peor, calculada en CPU como lo hace el kernel MMVQ: `x` a int8 con
    /// una escala por cada 32 valores (`a/127`) y los pesos descuantizados. Si da
    /// lo mismo que la GPU, el fallo es del algoritmo con estos datos; si da lo
    /// mismo que la CPU, es el hardware/lanzamiento. Y cómo es `x`.
    fn emular_fila(key: &str, view: &TensorView<'_>, cols: usize, fila: usize, x: &[f32]) {
        let Some(rb) = sosomodel::dequant::row_bytes(view.dtype, cols) else {
            return;
        };
        let Some(bytes) = view.bytes.get(fila * rb..(fila + 1) * rb) else {
            return;
        };
        let mut w = alloc::vec![0.0f32; cols];
        if sosomodel::dequant::dequant_iq_range(view.dtype, bytes, 0, &mut w).is_err() {
            return;
        }
        let (mut exacto, mut emulado) = (0.0f64, 0.0f64);
        let (mut xmax, mut xsum2) = (0.0f32, 0.0f64);
        let mut unidad_peor = (0usize, 0.0f32);
        for u in 0..cols / 32 {
            let xs = &x[u * 32..u * 32 + 32];
            let ws = &w[u * 32..u * 32 + 32];
            let a = xs.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            if a > unidad_peor.1 {
                unidad_peor = (u, a);
            }
            xmax = xmax.max(a);
            let id = if a > 0.0 { 127.0 / a } else { 0.0 };
            let mut s = 0.0f64;
            for j in 0..32 {
                exacto += ws[j] as f64 * xs[j] as f64;
                xsum2 += xs[j] as f64 * xs[j] as f64;
                let q = libm_round(xs[j] * id);
                s += q as f64 * ws[j] as f64;
            }
            emulado += s * (a / 127.0) as f64;
        }
        let rms = libm_sqrt(xsum2 / cols as f64);
        libsoso::println!(
            "gpu-cmp:   {key} fila {fila}: exacto {:.4}, emulando MMVQ {:.4}; x máx {:.3e} (unidad {}), rms {:.3e}",
            exacto,
            emulado,
            xmax,
            unidad_peor.0,
            rms
        );
    }

    fn libm_round(v: f32) -> f32 {
        if v >= 0.0 {
            (v + 0.5) as i32 as f32
        } else {
            (v - 0.5) as i32 as f32
        }
    }

    pub fn resumen() {
        if ESTADO.load(Relaxed) != 2 {
            return;
        }
        libsoso::println!(
            "gpu-cmp: {} operaciones comparadas, {} por encima de la cota, peor error rel {:.4}",
            OPS.load(Relaxed),
            MALAS.load(Relaxed),
            PEOR.load(Relaxed) as f64 / 1e6
        );
    }

    fn libm_sqrt(v: f64) -> f64 {
        // no_std: Newton basta para un diagnóstico.
        if v <= 0.0 {
            return 0.0;
        }
        let mut r = if v > 1.0 { v } else { 1.0 };
        for _ in 0..60 {
            r = 0.5 * (r + v / r);
        }
        r
    }
}

pub use comparar::resumen as gpu_comparar_resumen;

/// `SOSO_GPU_PERFIL=1`: tiempo de cada matvec por forma (dtype, filas, columnas),
/// partido en sus etapas: buscar los pesos residentes, subir `x`, la syscall de
/// lanzamiento (copia de `x` a VRAM + kernel + espera) y bajar `y`. Tabla al final.
mod perfil {
    use core::sync::atomic::{AtomicU8, Ordering::Relaxed};

    static ESTADO: AtomicU8 = AtomicU8::new(0);
    const MAX: usize = 64;
    /// (dtype, filas, columnas, llamadas, ciclos de cada etapa ×4)
    static mut TABLA: [(u8, u32, u32, u64, [u64; 4]); MAX] = [(0, 0, 0, 0, [0; 4]); MAX];
    static mut USADAS: usize = 0;
    /// Vectores multiplicados por entrada (en un matmul, `n` por llamada).
    static mut VECTORES: [u64; MAX] = [0; MAX];

    pub fn activo() -> bool {
        match ESTADO.load(Relaxed) {
            1 => false,
            2 => true,
            _ => {
                let mut buf = [0u8; 8];
                let n = libsoso::sys::getenv("SOSO_GPU_PERFIL", &mut buf);
                let si = n > 0 && buf[0] != b'0';
                ESTADO.store(if si { 2 } else { 1 }, Relaxed);
                si
            }
        }
    }

    /// `marcas`: ciclos al empezar y al acabar cada etapa (5 marcas, 4 etapas).
    #[allow(static_mut_refs)]
    pub fn anotar(dtype: u8, rows: usize, cols: usize, marcas: [u64; 5]) {
        anotar_n(dtype & 0x7f, rows, cols, 1, marcas);
    }

    /// Un matmul de `nv` vectores: entrada aparte (dtype con el bit 7) para no mezclar
    /// su tiempo por llamada con el del matvec.
    #[allow(static_mut_refs)]
    pub fn anotar_n(dtype: u8, rows: usize, cols: usize, nv: usize, marcas: [u64; 5]) {
        let dtype = if nv > 1 || dtype & 0x80 != 0 { dtype | 0x80 } else { dtype };
        unsafe {
            let n = USADAS;
            let i = match TABLA[..n].iter().position(|e| e.0 == dtype && e.1 == rows as u32 && e.2 == cols as u32) {
                Some(i) => i,
                None if n < MAX => {
                    TABLA[n] = (dtype, rows as u32, cols as u32, 0, [0; 4]);
                    USADAS = n + 1;
                    n
                }
                None => return,
            };
            VECTORES[i] += nv as u64;
            let e = &mut TABLA[i];
            e.3 += 1;
            for k in 0..4 {
                e.4[k] += marcas[k + 1].wrapping_sub(marcas[k]);
            }
        }
    }

    /// Lo que no fue a la GPU: (nombre sin «Lnn.», dtype, filas, columnas, motivo, veces).
    static mut RECHAZOS: alloc::vec::Vec<(alloc::string::String, u8, usize, usize, &'static str, u64)> = alloc::vec::Vec::new();

    #[allow(static_mut_refs)]
    pub fn rechazo(key: &str, dtype: u8, rows: usize, cols: usize, motivo: &'static str) {
        if !activo() {
            return;
        }
        let base = match key.find('.') {
            Some(i) if key.starts_with('L') => &key[i + 1..],
            _ => key,
        };
        unsafe {
            if let Some(e) = RECHAZOS.iter_mut().find(|e| e.0 == base && e.1 == dtype && e.2 == rows && e.3 == cols && e.4 == motivo) {
                e.5 += 1;
            } else {
                RECHAZOS.push((alloc::string::String::from(base), dtype, rows, cols, motivo, 1));
            }
        }
    }

    #[allow(static_mut_refs)]
    pub fn resumen() {
        if !activo() {
            return;
        }
        unsafe {
            for (k, d, r, c, m, n) in RECHAZOS.iter() {
                libsoso::println!("gpu-perfil: a CPU {k} dtype={d} {r}×{c}: {m} ({n} veces)");
            }
        }
        // ciclos → µs con la misma cuenta que `note_launch` (ns = ciclos·3/10).
        let us = |c: u64| c * 3 / 10 / 1000;
        unsafe {
            let mut total = [0u64; 4];
            libsoso::println!("gpu-perfil: dtype filas×cols llamadas | µs/llamada: pesos subir_x lanzar bajar_y | total ms | GB/s de pesos (mm = matmul, ×vectores)");
            for (i, e) in TABLA[..USADAS].iter().enumerate() {
                let (d0, r, c, n, s) = *e;
                let d = d0 & 0x7f;
                let mm = if d0 & 0x80 != 0 { alloc::format!(" mm×{}", VECTORES[i]) } else { alloc::string::String::new() };
                let tot: u64 = s.iter().sum();
                for k in 0..4 {
                    total[k] += s[k];
                }
                let bytes = sosomodel::dequant::row_bytes(d, c as usize).unwrap_or(c as usize * 4) as u64 * r as u64;
                let gbs = if s[2] > 0 { bytes * n * 1000 / (us(s[2]).max(1) * 1_000_000) } else { 0 };
                libsoso::println!(
                    "gpu-perfil: {d:>2} {r}×{c} {n}{mm} | {} {} {} {} | {} ms | {gbs}",
                    us(s[0]) / n.max(1),
                    us(s[1]) / n.max(1),
                    us(s[2]) / n.max(1),
                    us(s[3]) / n.max(1),
                    us(tot) / 1000
                );
            }
            libsoso::println!(
                "gpu-perfil: total ms — pesos {} subir_x {} lanzar {} bajar_y {}",
                us(total[0]) / 1000,
                us(total[1]) / 1000,
                us(total[2]) / 1000,
                us(total[3]) / 1000
            );
        }
    }
}

pub use perfil::resumen as gpu_perfil_resumen;
pub use perfil::activo as gpu_perfil_activo;

pub struct SysGpu {
    vram_free: u64,
    /// Nombre que dio el kernel. Se guarda para poder decir de qué dispositivo se
    /// habla: "GPU detectada" sobre el dispositivo software de pruebas sería
    /// mentira, y quien lea el log no tiene otra forma de saberlo.
    name: [u8; 32],
    /// Fase del bring-up del dispositivo (`rm_ce`, `rm_compute`…). Es lo que
    /// convierte un `on_gpu=0` en un diagnóstico: sin ella, saber dónde se quedó
    /// el silicio obliga a abrir el log de serie.
    phase: [u8; 16],
    on_gpu: bool,
    resident: Vec<Resident>,
    x: Scratch,
    y: Scratch,
    /// Búferes Y extra para lotes (q/k/v comparten X pero no Y).
    y_extra: Vec<Scratch>,
    uploads: usize,
    calls: usize,
    /// Tensores que no caben en el dispositivo y se quedan en CPU. Es una cifra
    /// del offload híbrido, no un error: sin verla, "va lento" no se distingue de
    /// "no está usando la GPU".
    sin_sitio: usize,
    /// Con VRAM suficiente para todo el modelo: no desalojar pesos residentes.
    pesos_fijos: bool,
    /// Último fallo duro del despacho (syscall, dimensiones…). No incluye el
    /// fallback a CPU por falta de VRAM.
    last_fail: Option<&'static str>,
    /// Tras un fallo de subida/submit (CE atascado, EIO…): no reintentar offload.
    /// Distinto de `sin_sitio`: eso es híbrido legítimo; esto es canal roto.
    offload_dead: bool,
    /// El kernel no sabe `MATMQ` (uno anterior a él): el prefill cuantizado vuelve a
    /// un matvec por token sin volver a preguntar.
    sin_matmq: bool,
    /// Lo mismo con `MATVN` (varios matvec de una `x`): el lote va uno a uno.
    sin_matvn: bool,
    /// Estados GDN residentes: (id del estado, handle, bytes). Ver `gdn_paso_residente`.
    gdn: Vec<(u64, u64, u64)>,
    /// Búferes de estados ya soltados (fin de generación), para el siguiente: (handle, bytes).
    gdn_libres: Vec<(u64, u64)>,
    /// Decode de un token entero en la GPU (el grafo del driver), si está preparado.
    dec: Option<decode::DecNativo>,
    /// Búferes de un grafo que se está preparando (para devolverlos si falla a medias).
    dec_parcial: Option<Vec<u64>>,
    /// Sin grafo: el kernel no tiene `GRAFE`, falló al prepararlo o `SOSO_DECODE_GPU=0`.
    sin_dec: bool,
    /// `GDNPS` no está (kernel viejo, sin `gdn_paso`) o `SOSO_GDN_GPU=0`: la recurrencia va en CPU.
    sin_gdn: bool,
    /// Ciclos gastados en descuantizar y en `gpu_map`, por separado.
    ///
    /// En ciclos y no en milisegundos porque el reloj de `SYS_UPTIME_MS` es el PIT
    /// y subcuenta durante el polling de disco: con él, mover trabajo de CPU a E/S
    /// (o al revés) cambia la cifra por razones que no son el cambio. Y separados
    /// porque son dos culpables muy distintos —el plano f32 en el heap y el camino
    /// a la VRAM— y hasta ahora no había forma de saber cuál dominaba.
    ciclos_dequant: u64,
    ciclos_map: u64,
    /// Tensores echados del dispositivo para hacer sitio. Era mudo: con desalojo en
    /// marcha, cada token resube matrices enteras y el aserto de la suite
    /// (`uploads < calls`) sigue en verde.
    evictions: usize,
    /// Subidas que fueron **en crudo** (bloques cuantizados, sin expandir a f32).
    ///
    /// Se cuenta porque el fallback es correcto y silencioso: si `row_bytes` dejara
    /// de aceptar un `cols`, todo seguiría dando los mismos tokens por el camino del
    /// plano f32 y se perderían el 8× de VRAM y de PCIe sin que nada se pusiera
    /// rojo. Es exactamente la forma del bug que costó tres meses en el camino DMA.
    crudas: usize,
    cost_model: CostModel,
    gpu_stats: GpuStats,
    last_ns: u64,
    /// `GPU_QUANT_IQ`: el dispositivo multiplica i-quants y Q5_K sin expandir. Sin
    /// él no se ofrecen: expandirlos a f32 ocuparía 8–10 veces su tamaño en VRAM.
    iq: bool,
    /// El dispositivo multiplica además el Q6_K reordenado (`GPU_QUANT_Q6K`).
    q6k: bool,
}

impl SysGpu {
    /// ¿Multiplica el dispositivo este dtype en crudo (i-quants, Q5_K y, si lo anuncia, el Q6_K reordenado)?
    fn iq_en_gpu(&self, dtype: u8) -> bool {
        self.iq && dtype_iq_gpu(dtype) && (dtype != sosomodel::layout::DTYPE_Q6_K || self.q6k)
    }

    /// Relee el presupuesto G6 del kernel (min pool, VA, tablas).
    fn sync_vram_budget(&mut self) {
        let mut info = abi::GpuInfo::default();
        if sys::gpu_info(&mut info) >= 0 {
            self.vram_free = info.vram_free;
        }
    }

    pub fn new() -> Option<Self> {
        let mut info = abi::GpuInfo::default();
        if sys::gpu_info(&mut info) < 0 || info.present == 0 {
            return None;
        }
        if info.compute == 0 {
            // Presente pero incapaz de lanzar nada (iGPU Intel hoy). Enganchar el
            // despacho aquí sólo añadiría copias.
            return None;
        }
        if info.vram_bufs == 0 {
            // Sabe calcular pero no tiene dónde ponerle los pesos: `GPU_ALLOC_VRAM`
            // va a fallar en cada tensor. Se dice UNA vez y con la fase, porque es
            // la pregunta que costó una noche: la placa Ampere arranca el GSP pero
            // no llega a canal ni CE, así que no hay pool. Sin esta línea, lo único
            // que se veía era «offload desactivado — subida de pesos», que suena a
            // avería de la subida y no a que no había destino.
            libsoso::println!(
                "soso-llm: GPU presente sin pool de VRAM (fase={}) — inferencia en CPU",
                libsoso::str_hasta_nul(&info.phase)
            );
            return None;
        }
        Some(Self {
            vram_free: info.vram_free,
            name: info.name,
            phase: info.phase,
            on_gpu: false,
            resident: Vec::new(),
            x: Scratch::NONE,
            y: Scratch::NONE,
            y_extra: Vec::new(),
            uploads: 0,
            calls: 0,
            sin_sitio: 0,
            pesos_fijos: false,
            last_fail: None,
            offload_dead: false,
            sin_matmq: false,
            sin_matvn: false,
            gdn: Vec::new(),
            gdn_libres: Vec::new(),
            dec: None,
            dec_parcial: None,
            sin_dec: {
                let mut buf = [0u8; 8];
                let n = sys::getenv("SOSO_DECODE_GPU", &mut buf);
                n > 0 && buf[0] == b'0'
            },
            sin_gdn: {
                let mut buf = [0u8; 8];
                let n = sys::getenv("SOSO_GDN_GPU", &mut buf);
                n > 0 && buf[0] == b'0'
            },
            ciclos_dequant: 0,
            ciclos_map: 0,
            evictions: 0,
            crudas: 0,
            cost_model: CostModel::default(),
            gpu_stats: GpuStats::default(),
            last_ns: 0,
            iq: info.quant_caps & abi::GPU_QUANT_IQ != 0,
            q6k: info.quant_caps & abi::GPU_QUANT_Q6K != 0,
        })
    }

    /// Calibra el modelo de coste con tres matvec sintéticos (~50 ms).
    pub fn calibrar(&mut self) {
        if self.offload_dead || !self.available() {
            return;
        }
        let shapes = [(384usize, 384usize), (1536, 384), (4096, 4096)];
        let mut gpu_fixed = 0f64;
        let mut gpu_mac = 0f64;
        let mut cpu_mac = 0f64;
        let mut n = 0u32;
        for &(rows, cols) in &shapes {
            let elems = rows * cols;
            let mut w = alloc::vec![0.01f32; elems];
            let x = alloc::vec![0.01f32; cols];
            let mut y_cpu = alloc::vec![0.0f32; rows];
            let mut y_gpu = alloc::vec![0.0f32; rows];
            for i in 0..w.len() {
                w[i] = (i as f32 * 0.001) % 0.1;
            }
            let v = TensorView {
                bytes: unsafe {
                    core::slice::from_raw_parts(w.as_ptr().cast::<u8>(), elems * 4)
                },
                dtype: DTYPE_F32,
                elems,
            };
            let t0 = libsoso::ciclos();
            matvec_f32(&w, rows, cols, &x, &mut y_cpu);
            let cpu_c = libsoso::ciclos().wrapping_sub(t0);
            cpu_mac += cpu_c as f64 / (rows * cols) as f64;
            let tg0 = libsoso::ciclos();
            let ok = self.matvec("_cal", &v, rows, cols, &x, &mut y_gpu).unwrap_or(false);
            let gpu_c = libsoso::ciclos().wrapping_sub(tg0);
            if ok {
                gpu_fixed += gpu_c as f64 * 0.3;
                gpu_mac += (gpu_c as f64 * 0.3) / (rows * cols) as f64;
                n += 1;
            }
        }
        if n > 0 {
            self.cost_model.gpu_fixed_ns = gpu_fixed / n as f64;
            self.cost_model.gpu_ns_per_mac = gpu_mac / n as f64;
            self.cost_model.cpu_ns_per_mac = cpu_mac / shapes.len() as f64 * 0.3;
        }
    }

    /// Nombre del dispositivo tal y como lo dio el kernel.
    pub fn device_name(&self) -> &str {
        libsoso::str_hasta_nul(&self.name)
    }

    /// Fase del bring-up tal y como la dio el kernel; vacía si el dispositivo no
    /// tiene fases.
    pub fn phase(&self) -> &str {
        libsoso::str_hasta_nul(&self.phase)
    }

    /// `true` si el último `matvec_f32` lo calculó de verdad el silicio de la GPU
    /// (y no el bucle de CPU del kernel ni el dispositivo software).
    pub fn last_on_gpu(&self) -> bool {
        self.on_gpu
    }

    pub fn stats(&self) -> (usize, usize, usize, usize) {
        (self.calls, self.uploads, self.resident.len(), self.sin_sitio)
    }

    pub fn gpu_stats(&self) -> GpuStats {
        self.gpu_stats
    }

    pub fn last_fail(&self) -> Option<&'static str> {
        self.last_fail
    }

    fn note_fail(&mut self, reason: &'static str) {
        self.last_fail = Some(reason);
    }

    /// Corta el offload: el canal CE/compute no responde. Sin esto, cada matvec
    /// reintenta `gpu_map` de pesos y el log de serie se llena (2026-07-30).
    fn kill_offload(&mut self, reason: &'static str) {
        self.note_fail(reason);
        if !self.offload_dead {
            self.offload_dead = true;
            libsoso::println!(
                "soso-llm: offload GPU desactivado — {} (resto de la inferencia en CPU)",
                reason
            );
        }
    }

    /// Tras una sonda fallida: no volver a encolar QMD (el canal puede estar en RC).
    pub fn disable_offload(&mut self, reason: &'static str) {
        self.kill_offload(reason);
    }

    /// Marca pesos como fijos: no desalojar residentes (modelo cabe en VRAM).
    pub fn fijar_pesos_residentes(&mut self) {
        self.pesos_fijos = true;
        libsoso::println!(
            "soso-llm: pesos GPU fijos — {} MiB libres, sin desalojo",
            self.vram_free >> 20
        );
    }

    /// Sube un tensor cuantizado (o f32) a VRAM si cabe y el offload sigue vivo.
    pub fn subir_tensor(
        &mut self,
        key: &str,
        view: &TensorView<'_>,
        shape: &[u32],
    ) -> bool {
        if self.offload_dead {
            return false;
        }
        let (rows, cols) = tensor_mat_dims(shape);
        if rows == 0 || cols == 0 || !self.dtype_soportado(view.dtype) {
            return false;
        }
        self.resident_weights(key, view, rows * cols, cols)
            .is_ok()
    }

    /// Registra la telemetría de una tanda de subidas eager ya ejecutada.
    pub fn log_subida_eager(
        &self,
        uploaded: usize,
        bytes_subidos: u64,
        ms: u64,
        dma_delta: u32,
        bounce_delta: u32,
    ) {
        if uploaded == 0 {
            return;
        }
        libsoso::println!(
            "soso-llm: subida eager VRAM — {} MiB, {} tensores, {} ms (dma={} bounce={})",
            bytes_subidos >> 20,
            uploaded,
            ms,
            dma_delta,
            bounce_delta
        );
    }

    pub fn evictions(&self) -> usize {
        self.evictions
    }

    /// Estadísticas del despacho GPU (éxito o fallo de inferencia).
    pub fn print_diagnostics(&self) {
        self.print_diagnostics_run(0, 0);
    }

    /// Igual que `print_diagnostics`, con tok/s y submits/token si `tokens > 0`.
    pub fn print_diagnostics_run(&self, tokens: usize, elapsed_ms: u64) {
        let (calls, uploads, resident, sin_sitio) = self.stats();
        libsoso::println!(
            "soso-llm: dispositivo «{}» — {} matvec, {} subidas de pesos, {} matrices residentes, {} sin sitio (a CPU), último on_gpu={}",
            self.device_name(),
            calls,
            uploads,
            resident,
            sin_sitio,
            self.last_on_gpu() as u8
        );
        if tokens > 0 && elapsed_ms > 0 {
            let tok_s = tokens as f64 * 1000.0 / elapsed_ms as f64;
            let submits_tok = if tokens > 0 {
                calls as f64 / tokens as f64
            } else {
                0.0
            };
            libsoso::println!(
                "soso-llm: rendimiento GPU — {:.2} tok/s, {:.1} submits/token ({} matvec / {} tokens)",
                tok_s, submits_tok, calls, tokens
            );
        }
        // Ciclos, no ms: el reloj de `SYS_UPTIME_MS` es el PIT y subcuenta durante
        // el polling de disco, así que no sirve para repartir culpas entre CPU y
        // E/S — que es justo lo que hay que hacer aquí.
        if uploads > 0 {
            libsoso::println!(
                "soso-llm: subidas — {} de {} en crudo (sin expandir a f32), {} Mciclos descuantizando, {} Mciclos en gpu_map",
                self.crudas,
                uploads,
                self.ciclos_dequant / 1_000_000,
                self.ciclos_map / 1_000_000
            );
        }
        // El camino sin copias del CE llevaba desde el 2026-08-17 sin dispararse
        // NUNCA con pesos de un modelo (el payload de un shard empieza en +64 y el
        // kernel exigía alineación de página), y desde fuera no se veía: el rebote
        // da el mismo resultado, sólo cuesta una copia entera del tensor por la
        // CPU. Un `rebote` distinto de 0 es una regresión, no un detalle.
        let mut info = abi::GpuInfo::default();
        if sys::gpu_info(&mut info) == 0 && (info.uploads_dma | info.uploads_bounce) != 0 {
            libsoso::println!(
                "soso-llm: subidas a VRAM — {} por DMA del CE (sin copia), {} por rebote ({} MiB copiados)",
                info.uploads_dma,
                info.uploads_bounce,
                info.bounce_bytes >> 20
            );
        }
        if self.evictions > 0 {
            libsoso::println!(
                "soso-llm: {} desalojos de pesos — el modelo no cabe residente y se resube por token",
                self.evictions
            );
        }
        if let Some(r) = self.last_fail() {
            libsoso::println!("soso-llm: último fallo GPU — {}", r);
        }
        if self.offload_dead {
            libsoso::println!("soso-llm: offload estaba desactivado (fallo duro previo)");
        } else if !self.last_on_gpu() && calls > 0 && !self.device_name().starts_with("soft") {
            // `on_gpu=0` en SOFTG es el contrato (CPU del kernel, sin silicio ni GSP).
            libsoso::println!(
                "soso-llm: el silicio no calculó nada — el GSP se quedó en la fase «{}»",
                self.phase()
            );
        }
    }

    /// Reserva o agranda un búfer de trabajo. Devolver el handle viejo cuando el
    /// nuevo tamaño no cabe es el bug 2 de la cabecera.
    fn ensure_scratch(
        s: &mut Scratch,
        bytes: u64,
        vram_free: &mut u64,
        on_fail: &mut Option<&'static str>,
        vram: bool,
    ) -> Result<u64, ()> {
        if s.handle != u64::MAX && s.bytes >= bytes {
            return Ok(s.handle);
        }
        if s.handle != u64::MAX {
            let freed = sys::gpu_free(s.handle);
            if freed > 0 {
                *vram_free = vram_free.saturating_add(freed as u64);
            }
            *s = Scratch::NONE;
        }
        if bytes > *vram_free {
            *on_fail = Some("scratch sin VRAM");
            return Err(());
        }
        let h = if vram {
            sys::gpu_alloc_vram(bytes)
        } else {
            sys::gpu_alloc(bytes)
        };
        if h < 0 {
            *on_fail = Some(if vram {
                "gpu_alloc_vram scratch"
            } else {
                "gpu_alloc scratch"
            });
            return Err(());
        }
        *vram_free = vram_free.saturating_sub(bytes);
        s.handle = h as u64;
        s.bytes = bytes;
        Ok(s.handle)
    }

    /// Handle de los pesos y **qué formato tienen dentro**, subiéndolos sólo la
    /// primera vez que se ven.
    ///
    /// Los cuantizados se suben EN CRUDO cuando la GPU sabe comerlos (`cols`
    /// múltiplo del bloque): los bytes viajan del page cache de sosomfs a la VRAM
    /// por DMA del CE sin que la CPU toque uno. Antes se descuantizaban a un plano
    /// f32 del heap —44 MiB por un `ffn_up` de TinyLlama que en disco son 5,9— y esa
    /// reserva costaba más que descuantizar: ~11 000 faltas de página anónimas (el
    /// mmap anónimo no admite huge pages), 44 MiB de puesta a cero y otro tanto de
    /// `munmap` al soltarla, **por tensor**.
    ///
    /// Lo que no puede ir en crudo (MXFP4, o `cols` que no sea bloque entero) sigue
    /// el camino de siempre. No es código muerto: es el fallback.
    fn resident_weights(
        &mut self,
        key: &str,
        view: &TensorView<'_>,
        elems: usize,
        cols: usize,
    ) -> Result<(u64, Formato), ()> {
        // Qué formato acabará en el dispositivo, y cuánto ocupa. `row_bytes` es lo
        // que decide si la GPU puede leer la matriz sin expandirla, y es la misma
        // función que usa el driver para acotar el búfer.
        let (fmt, bytes) = match view.dtype {
            DTYPE_Q4_K if row_bytes(DTYPE_Q4_K, cols).is_some() => {
                (Formato::Q4K, view.bytes.len() as u64)
            }
            DTYPE_Q8_0 if row_bytes(DTYPE_Q8_0, cols).is_some() => {
                (Formato::Q80, view.bytes.len() as u64)
            }
            d if self.iq_en_gpu(d) && row_bytes(d, cols).is_some() => {
                (Formato::Iq(d), view.bytes.len() as u64)
            }
            _ => (Formato::F32, (elems * 4) as u64),
        };

        if let Some(r) = self
            .resident
            .iter()
            .find(|r| r.key == key && r.bytes == bytes && r.fmt == fmt)
        {
            return Ok((r.handle, r.fmt));
        }
        let reserve = soso_llm_core::plan::g6_reserve_bytes(bytes);
        // Sitio: primero por número de entradas, luego por VRAM. Se echa la más
        // antigua, que con un recorrido de capas en orden es la que más tardará
        // en volver a hacer falta.
        while reserve > self.vram_free {
            self.sync_vram_budget();
            if reserve <= self.vram_free {
                break;
            }
            if self.pesos_fijos {
                self.sin_sitio += 1;
                return Err(());
            }
            let Some(old) = self.resident.first() else {
                // Ni vaciando el dispositivo cabe este tensor: se queda en CPU. Es
                // el caso normal de un modelo más grande que la VRAM, no un error.
                self.sin_sitio += 1;
                return Err(());
            };
            let freed = sys::gpu_free(old.handle);
            if freed > 0 {
                self.vram_free = self.vram_free.saturating_add(freed as u64);
            } else {
                self.sync_vram_budget();
            }
            self.resident.remove(0);
            // Se cuenta porque era mudo: con el desalojo en marcha, `uploads` sube
            // en cada token y el aserto de la suite (`uploads < calls`) pasa igual
            // con la mayoría de los matvec resubiendo la matriz entera.
            self.evictions += 1;
        }
        let h = sys::gpu_alloc_vram(bytes);
        if h < 0 {
            self.sync_vram_budget();
            // Sin VRAM contable o pool G6 vacío: híbrido, no canal roto.
            self.sin_sitio += 1;
            return Err(());
        }
        let handle = h as u64;
        self.sync_vram_budget();
        let mut ciclos_deq = 0u64;
        let t_todo = libsoso::ciclos();
        let subido = match fmt {
            // Los bytes del shard tal cual: el kernel los pasa al CE, que los lee
            // del propio page cache. Cero copias de CPU.
            Formato::Q4K | Formato::Q80 | Formato::Iq(_) => write_bytes(handle, view.bytes),
            Formato::F32 => match view.dtype {
                DTYPE_F32 => view.f32().ok_or(()).and_then(|w| write_f32(handle, w)),
                DTYPE_Q8_0 | DTYPE_Q4_K | DTYPE_MXFP4 => {
                    // Fallback: MXFP4 (sin kernel) o `cols` que no es bloque entero.
                    let t0 = libsoso::ciclos();
                    let mut plano = alloc::vec![0f32; elems];
                    let ok = match view.dtype {
                        DTYPE_Q8_0 => dequant_q8_0(view.bytes, &mut plano),
                        DTYPE_Q4_K => dequant_q4_k(view.bytes, &mut plano),
                        _ => dequant_mxfp4(view.bytes, &mut plano),
                    };
                    ciclos_deq = libsoso::ciclos().wrapping_sub(t0);
                    ok.and_then(|_| write_f32(handle, &plano))
                }
                _ => Err(()),
            },
        };
        let ciclos_todo = libsoso::ciclos().wrapping_sub(t_todo);
        self.ciclos_dequant = self.ciclos_dequant.wrapping_add(ciclos_deq);
        self.ciclos_map = self
            .ciclos_map
            .wrapping_add(ciclos_todo.saturating_sub(ciclos_deq));
        if subido.is_err() {
            sys::gpu_free(handle);
            self.sync_vram_budget();
            // CE/DMA roto: cortar offload. Reintentar por cada proyección llenaba
            // la serie con "pushbuffer lleno" (~150 líneas/matvec).
            self.kill_offload("subida de pesos");
            return Err(());
        }
        self.uploads += 1;
        if fmt != Formato::F32 {
            self.crudas += 1;
        }
        self.resident.push(Resident {
            key: String::from(key),
            bytes,
            handle,
            fmt,
        });
        Ok((handle, fmt))
    }

    /// `MATVF` (matriz f32) o `MATVQ` (matriz cuantizada sin expandir), según lo que
    /// haya EN EL BÚFER. El despacho va por `Formato` y no por `view.dtype`: ver el
    /// comentario del campo `Resident::fmt`.
    fn submit_matv(
        fmt: Formato,
        w_h: u64,
        rows: u32,
        cols: u32,
        x_h: u64,
        y_h: u64,
    ) -> Result<u64, ()> {
        let mut cmd = [0u8; 38];
        let n = match fmt {
            Formato::F32 => {
                cmd[0..5].copy_from_slice(b"MATVF");
                37
            }
            Formato::Q4K | Formato::Q80 | Formato::Iq(_) => {
                cmd[0..5].copy_from_slice(b"MATVQ");
                cmd[37] = Self::fmt_batch_byte(fmt);
                38
            }
        };
        cmd[5..13].copy_from_slice(&w_h.to_le_bytes());
        cmd[13..17].copy_from_slice(&rows.to_le_bytes());
        cmd[17..21].copy_from_slice(&cols.to_le_bytes());
        cmd[21..29].copy_from_slice(&x_h.to_le_bytes());
        cmd[29..37].copy_from_slice(&y_h.to_le_bytes());
        Self::submit_batch(&cmd[..n])
    }

    fn note_launch(&mut self, ns: u64, bytes_up: u64, bytes_down: u64, macs: u64) {
        self.gpu_stats.launches += 1;
        self.gpu_stats.total_ns = self.gpu_stats.total_ns.saturating_add(ns);
        self.gpu_stats.bytes_up = self.gpu_stats.bytes_up.saturating_add(bytes_up);
        self.gpu_stats.bytes_down = self.gpu_stats.bytes_down.saturating_add(bytes_down);
        let tr = tramo_idx(macs);
        self.gpu_stats.samples[tr] = self.gpu_stats.samples[tr].wrapping_add(1);
        if self.gpu_stats.ewma_ns[tr] <= 0.0 {
            self.gpu_stats.ewma_ns[tr] = ns as f64;
        } else {
            self.gpu_stats.ewma_ns[tr] =
                0.125 * ns as f64 + 0.875 * self.gpu_stats.ewma_ns[tr];
        }
        self.last_ns = ns;
    }

    fn submit_matmf(
        w_h: u64,
        rows: u32,
        cols: u32,
        n: u32,
        x_h: u64,
        y_h: u64,
    ) -> Result<u64, ()> {
        let mut cmd = [0u8; 41];
        cmd[0..5].copy_from_slice(b"MATMF");
        cmd[5..13].copy_from_slice(&w_h.to_le_bytes());
        cmd[13..17].copy_from_slice(&rows.to_le_bytes());
        cmd[17..21].copy_from_slice(&cols.to_le_bytes());
        cmd[21..25].copy_from_slice(&n.to_le_bytes());
        cmd[25..33].copy_from_slice(&x_h.to_le_bytes());
        cmd[33..41].copy_from_slice(&y_h.to_le_bytes());
        Self::submit_batch(&cmd)
    }

    fn submit_batch(cmd: &[u8]) -> Result<u64, ()> {
        let rc = sys::gpu_submit(cmd);
        if rc < 0 {
            return Err(());
        }
        Ok(rc as u64)
    }

    /// Búfer de VRAM del estado GDN `id`: el suyo, uno soltado del mismo tamaño o uno nuevo. `None` si no
    /// cabe (la recurrencia se queda en CPU; los pesos mandan).
    fn gdn_buf(&mut self, id: u64, bytes: u64) -> Option<u64> {
        if let Some(&(_, h, b)) = self.gdn.iter().find(|e| e.0 == id) {
            return (b >= bytes).then_some(h);
        }
        let h = if let Some(i) = self.gdn_libres.iter().position(|e| e.1 >= bytes) {
            self.gdn_libres.swap_remove(i).0
        } else {
            if bytes > self.vram_free {
                return None;
            }
            let h = sys::gpu_alloc_vram(bytes);
            if h < 0 {
                return None;
            }
            self.vram_free = self.vram_free.saturating_sub(bytes);
            h as u64
        };
        self.gdn.push((id, h, bytes));
        Some(h)
    }

    /// `MATVN` con `ops[idx]`, que comparten `x`. `Ok(false)`: no lo hizo la GPU (el
    /// llamante los hace uno a uno).
    fn matvec_varios(&mut self, ops: &mut [MatvecOp<'_>], idx: &[usize]) -> Result<bool, ()> {
        let cols = ops[idx[0]].cols;
        let mut cmd = Vec::with_capacity(19 + idx.len() * 21);
        let mut ys = Vec::with_capacity(idx.len());
        let mut marcas = [0u64; 5];
        marcas[0] = libsoso::ciclos();
        let mut entradas = Vec::with_capacity(idx.len());
        for (k, &i) in idx.iter().enumerate() {
            let op = &ops[i];
            if op.view.elems != op.rows * op.cols || op.out.len() != op.rows || op.x.len() != cols {
                return Ok(false);
            }
            let Ok((w, fmt)) = self.resident_weights(op.key, op.view, op.rows * op.cols, op.cols) else {
                return Ok(false);
            };
            let Ok(y_h) = self.ensure_y_buf(k, (op.rows * 4) as u64) else {
                return Ok(false);
            };
            entradas.push((Self::fmt_batch_byte(fmt), w, op.rows as u32, y_h));
            ys.push(y_h);
        }
        marcas[1] = libsoso::ciclos();
        let Ok(x_h) =
            Self::ensure_scratch(&mut self.x, (cols * 4) as u64, &mut self.vram_free, &mut self.last_fail, false)
        else {
            return Ok(false);
        };
        if write_f32(x_h, ops[idx[0]].x).is_err() {
            self.kill_offload("gpu_map matvec-varios x");
            return Ok(false);
        }
        cmd.extend_from_slice(b"MATVN");
        cmd.extend_from_slice(&(idx.len() as u16).to_le_bytes());
        cmd.extend_from_slice(&(cols as u32).to_le_bytes());
        cmd.extend_from_slice(&x_h.to_le_bytes());
        for (d, w, r, y) in &entradas {
            cmd.push(*d);
            cmd.extend_from_slice(&w.to_le_bytes());
            cmd.extend_from_slice(&r.to_le_bytes());
            cmd.extend_from_slice(&y.to_le_bytes());
        }
        marcas[2] = libsoso::ciclos();
        let Ok(bits) = Self::submit_batch(&cmd) else {
            // Un kernel anterior a MATVN lo rechaza: no es el canal.
            self.sin_matvn = true;
            return Ok(false);
        };
        marcas[3] = libsoso::ciclos();
        self.calls += 1;
        self.on_gpu = bits & abi::GPU_SUBMIT_ON_GPU != 0;
        if bits & abi::GPU_SUBMIT_COMPUTED == 0 {
            perfil::rechazo(ops[idx[0]].key, 0, cols, idx.len(), "matvec-varios no calculado");
            return Ok(false);
        }
        for (k, &i) in idx.iter().enumerate() {
            if read_f32_into(ys[k], ops[i].out).is_err() {
                self.kill_offload("gpu_read matvec-varios");
                return Ok(false);
            }
        }
        if perfil::activo() {
            marcas[4] = libsoso::ciclos();
            let filas: usize = idx.iter().map(|&i| ops[i].rows).sum();
            perfil::anotar_n(0x7f, filas, cols, idx.len().max(2), marcas);
        }
        if comparar::activo() {
            for &i in idx {
                let op = &ops[i];
                let _ = comparar::una("varios", op.key, op.view, op.rows, op.cols, op.x, op.out);
            }
        }
        Ok(true)
    }

    /// `MATMQ`. `Ok(None)`: el kernel no conoce el comando. `Ok(Some(false))`: no lo
    /// calculó la GPU (otro camino). `Err` sólo con el canal roto.
    #[allow(clippy::too_many_arguments)]
    fn matmul_q(
        &mut self,
        key: &str,
        view: &TensorView<'_>,
        w_handle: u64,
        fmt: Formato,
        rows: usize,
        cols: usize,
        n: usize,
        x: &[f32],
        out: &mut [f32],
    ) -> Result<Option<bool>, ()> {
        let x_bytes = (cols * n * 4) as u64;
        let y_bytes = (rows * n * 4) as u64;
        let Ok(x_handle) =
            Self::ensure_scratch(&mut self.x, x_bytes, &mut self.vram_free, &mut self.last_fail, false)
        else {
            return Ok(Some(false));
        };
        let Ok(y_handle) =
            Self::ensure_scratch(&mut self.y, y_bytes, &mut self.vram_free, &mut self.last_fail, false)
        else {
            return Ok(Some(false));
        };
        if write_f32(x_handle, x).is_err() {
            self.kill_offload("gpu_map matmul-q x");
            return Ok(Some(false));
        }
        let mut marcas = [0u64; 5];
        let t0 = libsoso::ciclos();
        marcas[0] = t0;
        marcas[1] = t0;
        marcas[2] = t0;
        let mut cmd = [0u8; 42];
        cmd[0..5].copy_from_slice(b"MATMQ");
        cmd[5..13].copy_from_slice(&w_handle.to_le_bytes());
        cmd[13..17].copy_from_slice(&(rows as u32).to_le_bytes());
        cmd[17..21].copy_from_slice(&(cols as u32).to_le_bytes());
        cmd[21..25].copy_from_slice(&(n as u32).to_le_bytes());
        cmd[25..33].copy_from_slice(&x_handle.to_le_bytes());
        cmd[33..41].copy_from_slice(&y_handle.to_le_bytes());
        cmd[41] = Self::fmt_batch_byte(fmt);
        let Ok(bits) = Self::submit_batch(&cmd) else {
            // Un kernel anterior a MATMQ lo rechaza con EINVAL: no es el canal.
            self.sin_matmq = true;
            return Ok(None);
        };
        self.calls += 1;
        self.on_gpu = bits & abi::GPU_SUBMIT_ON_GPU != 0;
        if bits & abi::GPU_SUBMIT_COMPUTED == 0 {
            perfil::rechazo(key, view.dtype, rows, cols, "matmul-q no calculado");
            return Ok(Some(false));
        }
        marcas[3] = libsoso::ciclos();
        if read_f32_into(y_handle, out).is_err() {
            self.kill_offload("gpu_read matmul-q");
            return Ok(Some(false));
        }
        if perfil::activo() {
            marcas[4] = libsoso::ciclos();
            perfil::anotar_n(view.dtype, rows, cols, n, marcas);
        }
        if comparar::activo() {
            for t in 0..n {
                let _ = comparar::una(
                    "matmul-q",
                    key,
                    view,
                    rows,
                    cols,
                    &x[t * cols..(t + 1) * cols],
                    &out[t * rows..(t + 1) * rows],
                );
            }
        }
        let ns = libsoso::ciclos().wrapping_sub(t0) as u64 * 3 / 10;
        self.note_launch(ns, x_bytes, y_bytes, (rows as u64).saturating_mul(cols as u64).saturating_mul(n as u64));
        Ok(Some(true))
    }

    fn fmt_batch_byte(fmt: Formato) -> u8 {
        match fmt {
            Formato::F32 => 0,
            Formato::Q4K => DTYPE_Q4_K,
            Formato::Q80 => DTYPE_Q8_0,
            Formato::Iq(d) => d,
        }
    }

    fn ensure_y_buf(
        &mut self,
        idx: usize,
        bytes: u64,
    ) -> Result<u64, ()> {
        if idx == 0 {
            return Self::ensure_scratch(
                &mut self.y,
                bytes,
                &mut self.vram_free,
                &mut self.last_fail,
                false,
            );
        }
        while self.y_extra.len() <= idx - 1 {
            self.y_extra.push(Scratch::NONE);
        }
        let slot = &mut self.y_extra[idx - 1];
        Self::ensure_scratch(
            slot,
            bytes,
            &mut self.vram_free,
            &mut self.last_fail,
            false,
        )
    }

    /// Matvec mínimo tras cargar pesos: comprueba que el silicio calcula (`on_gpu`).
    ///
    /// Conviene llamarla ANTES de la subida eager: detrás de ella, con la tabla de
    /// slots llena, la sonda falla por falta de sitio y no por falta de GPU.
    pub fn probe_compute(&mut self) -> bool {
        const ROWS: usize = 64;
        const COLS: usize = 64;
        let elems = ROWS * COLS;
        let mut w = alloc::vec![0.01f32; elems];
        let x = alloc::vec![0.01f32; COLS];
        let mut y = alloc::vec![0.0f32; ROWS];
        for (i, wi) in w.iter_mut().enumerate() {
            *wi = (i as f32 * 0.001) % 0.1;
        }
        let v = TensorView {
            bytes: unsafe {
                core::slice::from_raw_parts(w.as_ptr().cast::<u8>(), elems * 4)
            },
            dtype: DTYPE_F32,
            elems,
        };
        let sin_sitio_antes = self.sin_sitio;
        let ok = self
            .matvec("_probe", &v, ROWS, COLS, &x, &mut y)
            .unwrap_or(false)
            && self.last_on_gpu();
        if !ok && self.last_fail.is_none() {
            /* «No calcula» y «no cabe» no son lo mismo, y confundirlos manda el
             * diagnóstico al silicio cuando el problema es la tabla de slots del
             * kernel: con 512 entradas y un modelo de 851 tensores, la subida
             * eager la llena, el matvec de sonda se queda sin slot y este mensaje
             * (`probe matvec sin GPU`) acusaba a la GPU de un atasco de VRAM. */
            if self.sin_sitio > sin_sitio_antes {
                self.note_fail("probe sin entradas de slot G6 (tabla de pesos llena)");
            } else {
                self.note_fail("probe matvec sin GPU");
            }
        }
        ok
    }
}

/// Sube `data` al búfer del dispositivo **desde donde está**.
///
/// Antes esto pedía un `mmap`, copiaba los datos ahí, llamaba a `gpu_map` y
/// soltaba el `mmap`: cuatro syscalls y una copia entera de la matriz por subida,
/// más una falta de página por cada página nueva del mapeo. Todo eso existía porque
/// `SYS_GPU_MAP` exigía permiso de escritura en el búfer de origen, y los pesos de
/// un modelo viven en un mapeo de fichero de sólo lectura. Corregido eso en el
/// kernel, la dirección del propio tensor sirve tal cual.
fn write_bytes(handle: u64, data: &[u8]) -> Result<(), ()> {
    if sys::gpu_map(handle, data.as_ptr() as u64, data.len() as u64) < 0 {
        return Err(());
    }
    Ok(())
}

/// Igual, con el tipo del llamante. El kernel **no interpreta** lo que se sube: son
/// bytes, y quien sabe qué son es quien luego elige `MATVF` o `MATVQ`.
fn write_f32(handle: u64, data: &[f32]) -> Result<(), ()> {
    write_bytes(handle, unsafe {
        core::slice::from_raw_parts(data.as_ptr().cast::<u8>(), data.len() * 4)
    })
}

/// Lee el resultado **directamente sobre el destino** del llamante.
fn read_f32_into(handle: u64, out: &mut [f32]) -> Result<(), ()> {
    let bytes = (out.len() * 4) as u64;
    if sys::gpu_read(handle, out.as_mut_ptr() as u64, bytes) < 0 {
        return Err(());
    }
    Ok(())
}

fn tensor_mat_dims(shape: &[u32]) -> (usize, usize) {
    match shape.len() {
        0 => (0, 0),
        1 => (1, shape[0] as usize),
        2 => (shape[0] as usize, shape[1] as usize),
        _ => {
            let cols = shape[shape.len() - 1] as usize;
            let rows: usize = shape[..shape.len() - 1]
                .iter()
                .map(|&d| d as usize)
                .product();
            (rows, cols)
        }
    }
}

impl GpuDispatch for SysGpu {
    fn decode_por_defecto(&self) -> bool {
        !self.sin_dec && !self.offload_dead
    }

    fn decode_preparar(&mut self, plan: &soso_llm_core::gpu::DecodePlan) -> Result<bool, ()> {
        self.dec_preparar(plan)
    }

    fn decode_listo(&self) -> bool {
        self.dec.is_some()
    }

    fn decode_subir_estado(&mut self, capas: &mut [soso_llm_core::gpu::EstadoCapaDec<'_>], pos: usize) -> Result<(), ()> {
        self.dec_subir_estado(capas, pos)
    }

    fn decode_token(
        &mut self,
        embed: &[f32],
        pos: usize,
        _cpu_moe: &mut dyn FnMut(usize, &[f32], &[u32], &[f32], &mut [f32]) -> Result<(), ()>,
        logits: &mut [f32],
        kv_rows: &mut [u16],
    ) -> Result<bool, ()> {
        self.dec_token(embed, pos, logits, kv_rows)
    }

    fn decode_bajar_estado(&mut self, capas: &mut [soso_llm_core::gpu::EstadoCapaDec<'_>]) -> Result<(), ()> {
        self.dec_bajar_estado(capas)
    }

    fn decode_leer_estado(&mut self, capas: &mut [soso_llm_core::gpu::EstadoCapaDec<'_>]) -> Result<(), ()> {
        self.dec_leer_estado(capas, false)
    }

    fn decode_prefill_max(&self) -> usize {
        self.dec_prefill_max()
    }

    fn decode_instantanea_copiar(&mut self) -> Result<bool, ()> {
        self.dec_instantanea_copiar()
    }

    fn decode_instantanea_bajar(&mut self, capas: &mut [soso_llm_core::gpu::EstadoCapaDec<'_>]) -> Result<(), ()> {
        self.dec_instantanea_bajar(capas)
    }

    fn decode_prefill(&mut self, embeds: &[f32], n: usize, pos: usize, logits: &mut [f32]) -> Result<bool, ()> {
        self.dec_prefill(embeds, n, pos, logits)
    }

    fn decode_kv_leer(&mut self, desde: usize, hasta: usize, out: &mut Vec<u16>) -> Result<(), ()> {
        self.dec_kv_leer(desde, hasta, out)
    }

    fn gdn_paso_residente(
        &mut self,
        id: u64,
        activo: &mut bool,
        estado: &[f32],
        entrada: &[f32],
        n_k: usize,
        n_v: usize,
        d: usize,
        salida: &mut [f32],
    ) -> Result<bool, ()> {
        if self.sin_gdn
            || self.offload_dead
            || estado.len() != n_v * d * d
            || entrada.len() != (2 * n_k + n_v) * d + 2 * n_v
            || salida.len() != n_v * d
        {
            return Ok(false);
        }
        let mut marcas = [0u64; 5];
        marcas[0] = libsoso::ciclos();
        let Some(est_h) = self.gdn_buf(id, (estado.len() * 4) as u64) else {
            return Ok(false);
        };
        if !*activo {
            // Primer paso tras traerlo a la CPU (o de la secuencia): la versión buena sube.
            if write_f32(est_h, estado).is_err() {
                return Ok(false);
            }
            *activo = true;
        }
        marcas[1] = libsoso::ciclos();
        let Ok(x_h) =
            Self::ensure_scratch(&mut self.x, (entrada.len() * 4) as u64, &mut self.vram_free, &mut self.last_fail, false)
        else {
            return Ok(false);
        };
        let Ok(y_h) = self.ensure_y_buf(0, (salida.len() * 4) as u64) else {
            return Ok(false);
        };
        if write_f32(x_h, entrada).is_err() {
            return Ok(false);
        }
        let mut cmd = Vec::with_capacity(41);
        cmd.extend_from_slice(b"GDNPS");
        cmd.extend_from_slice(&est_h.to_le_bytes());
        cmd.extend_from_slice(&(n_k as u32).to_le_bytes());
        cmd.extend_from_slice(&(n_v as u32).to_le_bytes());
        cmd.extend_from_slice(&(d as u32).to_le_bytes());
        cmd.extend_from_slice(&x_h.to_le_bytes());
        cmd.extend_from_slice(&y_h.to_le_bytes());
        marcas[2] = libsoso::ciclos();
        let Ok(bits) = Self::submit_batch(&cmd) else {
            // Un kernel sin GDNPS lo rechaza: no es el canal, y el estado no se ha tocado.
            self.sin_gdn = true;
            return Ok(false);
        };
        marcas[3] = libsoso::ciclos();
        self.calls += 1;
        self.on_gpu = bits & abi::GPU_SUBMIT_ON_GPU != 0;
        if bits & abi::GPU_SUBMIT_COMPUTED == 0 {
            // Sin `gdn_paso` en este juego de SASS (o sin VA del estado): no se lanzó nada.
            perfil::rechazo("gdn_paso", 0, n_v, d, "recurrencia GDN no calculada");
            self.sin_gdn = true;
            return Ok(false);
        }
        if read_f32_into(y_h, salida).is_err() {
            // El estado ya avanzó en la GPU y la salida se ha perdido: no hay forma de seguir bien.
            self.kill_offload("gpu_read gdn_paso");
            return Err(());
        }
        if perfil::activo() {
            marcas[4] = libsoso::ciclos();
            perfil::anotar(0x7e, n_v * d, d, marcas);
        }
        Ok(true)
    }

    fn gdn_traer(&mut self, id: u64, estado: &mut [f32]) -> Result<(), ()> {
        let Some(&(_, h, b)) = self.gdn.iter().find(|e| e.0 == id) else {
            return Err(());
        };
        if (estado.len() * 4) as u64 > b {
            return Err(());
        }
        read_f32_into(h, estado)
    }

    fn gdn_soltar(&mut self, id: u64) {
        if let Some(i) = self.gdn.iter().position(|e| e.0 == id) {
            let (_, h, b) = self.gdn.swap_remove(i);
            self.gdn_libres.push((h, b));
        }
    }

    fn available(&self) -> bool {
        !self.offload_dead
    }

    fn dtype_soportado(&self, dtype: u8) -> bool {
        let si = dtype_ofrecible(dtype) || self.iq_en_gpu(dtype);
        if !si {
            perfil::rechazo("?", dtype, 0, 0, "dtype sin kernel");
        }
        si
    }

    fn stats(&self) -> GpuStats {
        self.gpu_stats
    }

    fn cost_model(&self) -> CostModel {
        self.cost_model
    }

    fn matvec(
        &mut self,
        key: &str,
        view: &TensorView<'_>,
        rows: usize,
        cols: usize,
        x: &[f32],
        out: &mut [f32],
    ) -> Result<bool, ()> {
        if self.offload_dead {
            return Ok(false);
        }
        if view.elems != rows * cols || x.len() != cols || out.len() != rows {
            self.note_fail("dimensiones matvec");
            return Ok(false);
        }
        let mut marcas = [libsoso::ciclos(); 5];
        // Que no quepa NO es un error: devolver Err aquí abortaría la inferencia
        // entera en vez de calcular esa capa en CPU, que es lo que hay que hacer
        // con un modelo más grande que la VRAM. Subida CE fallida sí corta offload
        // (`kill_offload` dentro de `resident_weights`).
        let Ok((w_handle, fmt)) = self.resident_weights(key, view, rows * cols, cols) else {
            perfil::rechazo(key, view.dtype, rows, cols, "sin pesos residentes");
            return Ok(false);
        };
        let x_bytes = (cols * 4) as u64;
        let y_bytes = (rows * 4) as u64;
        // x/y van al staging G6_RES en el kernel; aquí sólo son búferes GART para
        // la syscall. Reservarlos en VRAM (gsp_buf 4 KiB) choca con pesos en 2 MiB.
        let Ok(x_handle) = Self::ensure_scratch(
            &mut self.x,
            x_bytes,
            &mut self.vram_free,
            &mut self.last_fail,
            false,
        ) else {
            return Ok(false);
        };
        let Ok(y_handle) = Self::ensure_scratch(
            &mut self.y,
            y_bytes,
            &mut self.vram_free,
            &mut self.last_fail,
            false,
        ) else {
            return Ok(false);
        };

        marcas[1] = libsoso::ciclos();
        if write_f32(x_handle, x).is_err() {
            self.kill_offload("gpu_map vector x");
            return Ok(false);
        }
        let t0 = libsoso::ciclos();
        marcas[2] = t0;
        let bits = match Self::submit_matv(
            fmt,
            w_handle,
            rows as u32,
            cols as u32,
            x_handle,
            y_handle,
        ) {
            Ok(b) => b,
            Err(()) => {
                self.kill_offload("gpu_submit matvec");
                return Ok(false);
            }
        };
        self.calls += 1;
        marcas[3] = libsoso::ciclos();
        self.on_gpu = bits & abi::GPU_SUBMIT_ON_GPU != 0;
        if bits & abi::GPU_SUBMIT_COMPUTED == 0 {
            // El dispositivo no calculó nada: que lo haga la CPU de quien llama.
            // Si el canal está muerto el kernel ya habrá contado fallos; aquí no
            // cortamos aún — un COMPUTED=0 puntual (soft) no es CE stuck.
            perfil::rechazo(key, view.dtype, rows, cols, "el kernel no calculó");
            return Ok(false);
        }
        if read_f32_into(y_handle, out).is_err() {
            self.kill_offload("gpu_read resultado");
            return Ok(false);
        }
        if perfil::activo() {
            marcas[4] = libsoso::ciclos();
            perfil::anotar(view.dtype, rows, cols, marcas);
        }
        if comparar::activo() && comparar::una("matvec", key, view, rows, cols, x, out) {
            comparar::pesos(key, w_handle, view);
        }
        let ns = libsoso::ciclos().wrapping_sub(t0) as u64 * 3 / 10;
        self.note_launch(
            ns,
            x_bytes,
            y_bytes,
            (rows as u64).saturating_mul(cols as u64),
        );
        Ok(true)
    }

    fn matmul(
        &mut self,
        key: &str,
        view: &TensorView<'_>,
        rows: usize,
        cols: usize,
        n: usize,
        x: &[f32],
        out: &mut [f32],
    ) -> Result<bool, ()> {
        if self.offload_dead {
            return Ok(false);
        }
        if view.elems != rows * cols || x.len() != cols * n || out.len() != rows * n {
            self.note_fail("dimensiones matmul");
            return Ok(false);
        }
        let Ok((w_handle, fmt)) = self.resident_weights(key, view, rows * cols, cols) else {
            perfil::rechazo(key, view.dtype, rows, cols, "sin pesos residentes (matmul)");
            return Ok(false);
        };
        // Q4_K/Q8_0 sólo con silicio: en el dispositivo software MATMQ es un bucle
        // escalar en ring 0, peor que el matmul AVX2 de userspace al que iban.
        let probar_mm = match fmt {
            Formato::F32 => false,
            Formato::Iq(_) => true,
            Formato::Q4K | Formato::Q80 => self.on_gpu,
        };
        if probar_mm && !self.sin_matmq {
            // Matmul cuantizado (MATMQ): el driver decodifica cada matriz una vez por
            // tanda de vectores. Si no lo hace (kernel sin MATMQ, Blackwell sin MMVQ,
            // filas que no caben), los i-quants vuelven al matvec por token.
            if let Some(hecho) = self.matmul_q(key, view, w_handle, fmt, rows, cols, n, x, out)? {
                if hecho {
                    return Ok(true);
                }
            }
        }
        if let Formato::Iq(_) = fmt {
            // Sin matmul: un matvec por token sobre la matriz ya residente. La CPU
            // con estos tipos va a ~0,8 s por token en un 27B (ROG, 0.3.78); Q4_K/Q8_0
            // siguen yendo al matmul por bloques de CPU.
            for t in 0..n {
                let (xt, ot) = (&x[t * cols..(t + 1) * cols], &mut out[t * rows..(t + 1) * rows]);
                if !self.matvec(key, view, rows, cols, xt, ot)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        if fmt != Formato::F32 {
            perfil::rechazo(key, view.dtype, rows, cols, "matmul de ese formato");
            return Ok(false);
        }
        let x_bytes = (cols * n * 4) as u64;
        let y_bytes = (rows * n * 4) as u64;
        let Ok(x_handle) = Self::ensure_scratch(
            &mut self.x,
            x_bytes,
            &mut self.vram_free,
            &mut self.last_fail,
            false,
        ) else {
            return Ok(false);
        };
        let Ok(y_handle) = Self::ensure_scratch(
            &mut self.y,
            y_bytes,
            &mut self.vram_free,
            &mut self.last_fail,
            false,
        ) else {
            return Ok(false);
        };
        if write_f32(x_handle, x).is_err() {
            self.kill_offload("gpu_map matmul x");
            return Ok(false);
        }
        let t0 = libsoso::ciclos();
        let bits = match Self::submit_matmf(
            w_handle,
            rows as u32,
            cols as u32,
            n as u32,
            x_handle,
            y_handle,
        ) {
            Ok(b) => b,
            Err(()) => {
                self.kill_offload("gpu_submit matmul");
                return Ok(false);
            }
        };
        self.calls += 1;
        self.on_gpu = bits & abi::GPU_SUBMIT_ON_GPU != 0;
        if bits & abi::GPU_SUBMIT_COMPUTED == 0 {
            return Ok(false);
        }
        if read_f32_into(y_handle, out).is_err() {
            self.kill_offload("gpu_read matmul");
            return Ok(false);
        }
        if comparar::activo() {
            for t in 0..n {
                let _ = comparar::una(
                    "matmul",
                    key,
                    view,
                    rows,
                    cols,
                    &x[t * cols..(t + 1) * cols],
                    &out[t * rows..(t + 1) * rows],
                );
            }
        }
        let ns = libsoso::ciclos().wrapping_sub(t0) as u64 * 3 / 10;
        self.note_launch(
            ns,
            x_bytes,
            y_bytes,
            (rows as u64).saturating_mul(cols as u64).saturating_mul(n as u64),
        );
        Ok(true)
    }

    fn matvec_lote(&mut self, ops: &mut [MatvecOp<'_>], hecho: &mut [bool]) -> Result<(), ()> {
        // Los que comparten `x` van juntos (MATVN: una copia de `x` y una espera); el
        // resto, y todo si el kernel no sabe MATVN, uno a uno.
        if !self.offload_dead && !self.sin_matvn && ops.len() > 1 {
            let mut usado = alloc::vec![false; ops.len()];
            for i in 0..ops.len() {
                if usado[i] || !self.dtype_soportado(ops[i].view.dtype) {
                    continue;
                }
                let mut grupo = alloc::vec![i];
                let mut filas = ops[i].rows;
                usado[i] = true;
                for j in i + 1..ops.len() {
                    if !usado[j]
                        && ops[j].cols == ops[i].cols
                        && core::ptr::eq(ops[j].x.as_ptr(), ops[i].x.as_ptr())
                        && grupo.len() < 16
                        && filas + ops[j].rows <= MATVN_MAX_FILAS
                        && self.dtype_soportado(ops[j].view.dtype)
                    {
                        usado[j] = true;
                        filas += ops[j].rows;
                        grupo.push(j);
                    }
                }
                if grupo.len() > 1 && self.matvec_varios(ops, &grupo)? {
                    for &k in &grupo {
                        hecho[k] = true;
                    }
                }
                if self.sin_matvn {
                    break;
                }
            }
        }
        for (i, op) in ops.iter_mut().enumerate() {
            if !hecho[i] && self.dtype_soportado(op.view.dtype) && self.matvec(op.key, op.view, op.rows, op.cols, op.x, op.out)? {
                hecho[i] = true;
            }
        }
        Ok(())
    }

    fn matvec_batch(&mut self, ops: &mut [MatvecOp<'_>]) -> Result<bool, ()> {
        if self.offload_dead || ops.is_empty() {
            return Ok(false);
        }
        let cols = ops[0].cols;
        let x_bytes = (cols * 4) as u64;
        for op in ops.iter() {
            if op.cols != cols || op.x.len() != cols {
                self.note_fail("batch cols");
                return Ok(false);
            }
            if op.view.elems != op.rows * op.cols || op.out.len() != op.rows {
                self.note_fail("batch dimensiones");
                return Ok(false);
            }
        }
        struct Prep {
            w: u64,
            fmt: Formato,
            rows: u32,
            y_h: u64,
        }
        let mut prep = Vec::with_capacity(ops.len());
        for (i, op) in ops.iter().enumerate() {
            let Ok((w, fmt)) =
                self.resident_weights(op.key, op.view, op.rows * op.cols, op.cols)
            else {
                return Ok(false);
            };
            let y_bytes = (op.rows * 4) as u64;
            let Ok(y_h) = self.ensure_y_buf(i, y_bytes) else {
                return Ok(false);
            };
            prep.push(Prep {
                w,
                fmt,
                rows: op.rows as u32,
                y_h,
            });
        }
        let Ok(x_h) = Self::ensure_scratch(
            &mut self.x,
            x_bytes,
            &mut self.vram_free,
            &mut self.last_fail,
            false,
        ) else {
            return Ok(false);
        };
        if write_f32(x_h, ops[0].x).is_err() {
            self.kill_offload("gpu_map vector x batch");
            return Ok(false);
        }
        let mut cmd = Vec::with_capacity(7 + prep.len() * 38);
        cmd.extend_from_slice(b"BATCH");
        cmd.extend_from_slice(&(prep.len() as u16).to_le_bytes());
        for (i, p) in prep.iter().enumerate() {
            cmd.push(Self::fmt_batch_byte(p.fmt));
            cmd.extend_from_slice(&p.w.to_le_bytes());
            cmd.extend_from_slice(&p.rows.to_le_bytes());
            cmd.extend_from_slice(&(cols as u32).to_le_bytes());
            cmd.extend_from_slice(&x_h.to_le_bytes());
            cmd.extend_from_slice(&p.y_h.to_le_bytes());
            let _ = i;
        }
        let t0 = libsoso::ciclos();
        let bits = match Self::submit_batch(&cmd) {
            Ok(b) => b,
            Err(()) => {
                self.kill_offload("gpu_submit batch");
                return Ok(false);
            }
        };
        self.calls += 1;
        self.on_gpu = bits & abi::GPU_SUBMIT_ON_GPU != 0;
        if bits & abi::GPU_SUBMIT_COMPUTED == 0 {
            return Ok(false);
        }
        for (i, op) in ops.iter_mut().enumerate() {
            if read_f32_into(prep[i].y_h, op.out).is_err() {
                self.kill_offload("gpu_read matvec batch");
                return Ok(false);
            }
        }
        if comparar::activo() && bits & abi::GPU_SUBMIT_ON_GPU != 0 {
            for (i, op) in ops.iter().enumerate() {
                if comparar::una("lote", op.key, op.view, op.rows, op.cols, op.x, op.out) {
                    comparar::pesos(op.key, prep[i].w, op.view);
                }
            }
        }
        let y_bytes_total: u64 = prep.iter().map(|p| p.rows as u64 * 4).sum();
        let ns = libsoso::ciclos().wrapping_sub(t0) as u64 * 3 / 10;
        self.note_launch(
            ns,
            x_bytes,
            y_bytes_total,
            prep.iter()
                .map(|p| p.rows as u64 * cols as u64)
                .sum(),
        );
        Ok(self.on_gpu)
    }

    fn softmax_rows(&mut self, x: &mut [f32], rows: usize, cols: usize) -> Result<bool, ()> {
        if self.offload_dead || x.len() != rows * cols {
            return Ok(false);
        }
        let bytes = (x.len() * 4) as u64;
        let Ok(x_handle) = Self::ensure_scratch(
            &mut self.x,
            bytes,
            &mut self.vram_free,
            &mut self.last_fail,
            false,
        ) else {
            return Ok(false);
        };
        if write_f32(x_handle, x).is_err() {
            return Ok(false);
        }
        let mut cmd = [0u8; 21];
        cmd[0..5].copy_from_slice(b"SOFTM");
        cmd[5..13].copy_from_slice(&x_handle.to_le_bytes());
        cmd[13..17].copy_from_slice(&(rows as u32).to_le_bytes());
        cmd[17..21].copy_from_slice(&(cols as u32).to_le_bytes());
        let t0 = libsoso::ciclos();
        let Ok(bits) = Self::submit_batch(&cmd) else {
            return Ok(false);
        };
        if bits & abi::GPU_SUBMIT_COMPUTED == 0 {
            return Ok(false);
        }
        if read_f32_into(x_handle, x).is_err() {
            return Ok(false);
        }
        let ns = libsoso::ciclos().wrapping_sub(t0) as u64 * 3 / 10;
        self.note_launch(ns, bytes, bytes, (rows * cols) as u64);
        Ok(true)
    }

    fn layernorm_rows(
        &mut self,
        _x: &mut [f32],
        _weight: &[f32],
        _bias: &[f32],
        _rows: usize,
        _cols: usize,
        _eps: f32,
    ) -> Result<bool, ()> {
        Ok(false)
    }

    fn rmsnorm(&mut self, x: &mut [f32], weight: &[f32], eps: f32) -> Result<bool, ()> {
        if self.offload_dead || x.len() != weight.len() || x.is_empty() {
            return Ok(false);
        }
        let cols = x.len();
        let bytes = (cols * 4) as u64;
        let w_bytes = bytes;
        let Ok(x_handle) = Self::ensure_scratch(
            &mut self.x,
            bytes,
            &mut self.vram_free,
            &mut self.last_fail,
            false,
        ) else {
            return Ok(false);
        };
        let Ok(w_handle) = Self::ensure_scratch(
            &mut self.y,
            w_bytes,
            &mut self.vram_free,
            &mut self.last_fail,
            false,
        ) else {
            return Ok(false);
        };
        if write_f32(x_handle, x).is_err() || write_f32(w_handle, weight).is_err() {
            return Ok(false);
        }
        let mut cmd = [0u8; 33];
        cmd[0..5].copy_from_slice(b"RMSNR");
        cmd[5..13].copy_from_slice(&x_handle.to_le_bytes());
        cmd[13..21].copy_from_slice(&w_handle.to_le_bytes());
        cmd[21..25].copy_from_slice(&1u32.to_le_bytes());
        cmd[25..29].copy_from_slice(&(cols as u32).to_le_bytes());
        cmd[29..33].copy_from_slice(&eps.to_le_bytes());
        let t0 = libsoso::ciclos();
        let Ok(bits) = Self::submit_batch(&cmd) else {
            return Ok(false);
        };
        self.calls += 1;
        self.on_gpu = bits & abi::GPU_SUBMIT_ON_GPU != 0;
        if bits & abi::GPU_SUBMIT_COMPUTED == 0 {
            return Ok(false);
        }
        if read_f32_into(x_handle, x).is_err() {
            return Ok(false);
        }
        let ns = libsoso::ciclos().wrapping_sub(t0) as u64 * 3 / 10;
        self.note_launch(ns, bytes + w_bytes, bytes, cols as u64);
        // COMPUTED = `x` ya está normalizado, por la GPU o por la CPU del kernel.
        // Devolver `on_gpu` aquí hacía que quien llama normalizara otra vez un `x`
        // ya normalizado: el peso de la norma aplicado dos veces por capa.
        Ok(true)
    }
}

impl Drop for SysGpu {
    fn drop(&mut self) {
        self.dec_soltar();
        for r in self.resident.drain(..) {
            let freed = sys::gpu_free(r.handle);
            if freed > 0 {
                self.vram_free = self.vram_free.saturating_add(freed as u64);
            }
        }
        for s in core::iter::once(&mut self.x)
            .chain(core::iter::once(&mut self.y))
            .chain(self.y_extra.iter_mut())
        {
            if s.handle != u64::MAX {
                let freed = sys::gpu_free(s.handle);
                if freed > 0 {
                    self.vram_free = self.vram_free.saturating_add(freed as u64);
                }
                *s = Scratch::NONE;
            }
        }
    }
}
