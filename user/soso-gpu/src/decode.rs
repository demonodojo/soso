//! Decode de un token entero en la GPU nativa: el «grafo» del driver (`GRAFE`/`GRAFA`/`GRAFC`/`GRAFL`).
//!
//! Capa a capa, cada matvec, norma o recurrencia es una llamada al kernel con su ida y vuelta: ~300 por
//! token y ~50 µs fijos cada una, la mitad del tiempo del token en la ROG. Aquí los ~1000 lanzamientos de
//! un token (Qwen3.5/3.6 denso: GDN + atención con puerta + FFN) se describen **una vez** con las VAs de
//! búferes residentes; cada token es un solo `GRAFL`: entra la fila de embedding y la posición, salen los
//! logits y las filas K/V nuevas. Es lo que hace llama.cpp con un grafo de CUDA.
//!
//! Todo vive en VRAM mientras dura la sesión de decode: pesos (los mismos residentes del camino capa a
//! capa), estado GDN y conv por capa, KV en f16 por capa de atención hasta `cap` posiciones, y los
//! intermedios en un solo búfer. La posición viaja en la ventana de E/S (`dyn`), que leen los kernels de
//! la atención: el grafo no cambia de un token a otro.

use super::*;
use soso_llm_core::gpu::{DecodePlan, EstadoCapaDec, MatDec};

/// Ids de kernel del grafo (`GSP_GK_*` de gsp_compute.h; el orden de tools/gpu-dec/cubin.py).
const K_GDN_PASO: u8 = 0;
const K_RMSNORM: u8 = 1;
const K_ADD: u8 = 2;
const K_COPIAR: u8 = 3;
const K_SWIGLU: u8 = 4;
const K_GDN_CONV: u8 = 5;
const K_GDN_PREP: u8 = 6;
const K_GDN_SALIDA: u8 = 7;
const K_ATTN_PREP: u8 = 8;
const K_ATTN_SPLIT: u8 = 9;
const K_ATTN_COMBINE: u8 = 10;
// Prefill por bloques.
const K_GDN_CONV_B: u8 = 11;
const K_GDN_PASO_B: u8 = 12;
const K_ATTN_PREP_B: u8 = 13;
const K_ATTN_PF: u8 = 14;
const K_ULTIMA: u8 = 15;
const K_MV_B: u8 = 16;

/// Tokens por lanzamiento del grafo de prefill (el mosaico de `matmul_iq` es de 128 tokens: GSP_MMQ_FT).
pub(crate) const PF_T: usize = 128;
/// Dtypes de soso que lleva `matmul_iq` (los de `matvec_iq`).
const MMQ_DTYPES: [u8; 9] = [2, 3, 7, 8, 9, 10, 11, 12, 13];

/// Posiciones por trozo de la atención partida, y tope de trozos (`AP_*` del kernel admite hasta 16
/// consultas por grupo).
const CHUNK: usize = 256;
/// Ventana de E/S del grafo (G4F_GRAFO_IO_SIZE).
const IO_MAX: usize = 0x4c0000;
/// Operaciones por `GRAFA` (el comando se copia entero al kernel).
const OPS_POR_CMD: usize = 48;

/// Un parámetro de un lanzamiento.
#[derive(Clone, Copy)]
enum P {
    Imm(u64),
    /// Búfer (handle) + desplazamiento en bytes.
    B(u64, usize),
    /// Ventana de E/S + desplazamiento en bytes.
    Io(usize),
}

fn f(v: f32) -> P {
    P::Imm(v.to_bits() as u64)
}

fn i(v: usize) -> P {
    P::Imm(v as u64)
}

struct CapaN {
    /// Estado GDN (`n_v·d·d` f32) y conv (`(ker-1)·qkv` f32), o KV (`cap·kd` f16 cada uno).
    est: u64,
    conv: u64,
    kc: u64,
    vc: u64,
    kd: usize,
    /// f32 del estado GDN y del conv.
    n_est: usize,
    n_conv: usize,
}

/// El grafo de prefill: `PF_T` tokens por `GRAFL` sobre los mismos pesos, estados y KV que el de decode. El driver tiene un grafo
/// cada vez: se manda el que toque (`DecNativo::cargado`), y reenviarlo son unos milisegundos.
struct PfNativo {
    cmds: Vec<Vec<u8>>,
    off_dyn: usize,
    off_logits: usize,
}

pub(crate) struct DecNativo {
    capas: Vec<CapaN>,
    pf: Option<PfNativo>,
    /// Qué grafo tiene el driver: 0 = el de decode, 1 = el de prefill, 2 = el de `cero` (o ninguno de los dos).
    cargado: u8,
    /// Grafo que pone a cero el estado GDN (recurrencia y conv de todas las capas) copiando de un búfer de ceros de la VRAM: al
    /// abrir una sesión desde la posición 0 el estado es cero, y subirlo desde la CPU eran ~150 MB y 135 ms en qwen27.
    cero: Option<Vec<Vec<u8>>>,
    /// Ranura de instantánea en la VRAM: una copia (recurrencia, conv) por capa GDN, en el orden de `capas`, y el grafo que copia el
    /// estado de la sesión en ella. Así la instantánea del final del prompt no retrasa el primer token: se baja al cerrar la sesión.
    /// (búfer, offsets (recurrencia, conv) de cada capa GDN en el orden de `capas`, grafo).
    inst: Option<(u64, Vec<(u64, u64)>, Vec<Vec<u8>>)>,
    /// Búferes propios (no los pesos, que son de `resident`).
    propios: Vec<u64>,
    cap: usize,
    h: usize,
    vocab: usize,
    off_dyn: usize,
    off_kv: usize,
    kv_bytes: usize,
    off_logits: usize,
    /// Los `GRAFA` del grafo, para reconstruirlo si otro proceso lo pisó.
    cmds: Vec<Vec<u8>>,
    entrada: Vec<u8>,
    salida: Vec<u8>,
    sesion: bool,
}

/// Constructor del grafo: va acumulando lanzamientos en comandos `GRAFA`.
struct Grafo {
    cmds: Vec<Vec<u8>>,
    actual: Vec<u8>,
    n: usize,
    total: usize,
    /// Sólo para medir (`SOSO_DEC_OMITIR`): 1 deja fuera los matvec, 2 los demás kernels, 3 cambia cada
    /// lanzamiento por uno que no hace nada (el coste fijo de lanzar). El resultado no vale; el tiempo por
    /// token dice cuánto se lleva cada parte.
    omitir: u8,
}

impl Grafo {
    fn nuevo() -> Self {
        let omitir = {
            let mut buf = [0u8; 8];
            let n = sys::getenv("SOSO_DEC_OMITIR", &mut buf);
            match &buf[..(n.max(0) as usize).min(8)] {
                b"mv" => 1,
                b"otros" => 2,
                b"vacio" => 3,
                _ => 0,
            }
        };
        Grafo { cmds: Vec::new(), actual: Vec::new(), n: 0, total: 0, omitir }
    }

    fn op(&mut self, tipo: u8, id: u8, gx: usize, gy: usize, ps: &[P]) {
        if self.n == 0 {
            self.actual.clear();
            self.actual.extend_from_slice(b"GRAFA\0\0");
        }
        self.actual.extend_from_slice(&[tipo, id, ps.len() as u8, 0]);
        self.actual.extend_from_slice(&(gx as u32).to_le_bytes());
        self.actual.extend_from_slice(&(gy as u32).to_le_bytes());
        for p in ps {
            let (etq, val, off) = match *p {
                P::Imm(v) => (0u8, v, 0usize),
                P::B(h, o) => (1, h, o),
                P::Io(o) => (2, 0, o),
            };
            self.actual.push(etq);
            self.actual.extend_from_slice(&val.to_le_bytes());
            self.actual.extend_from_slice(&(off as u32).to_le_bytes());
        }
        self.n += 1;
        self.total += 1;
        if self.n == OPS_POR_CMD {
            self.cerrar_cmd();
        }
    }

    fn cerrar_cmd(&mut self) {
        if self.n > 0 {
            self.actual[5..7].copy_from_slice(&(self.n as u16).to_le_bytes());
            self.cmds.push(core::mem::take(&mut self.actual));
            self.n = 0;
        }
    }

    fn kernel(&mut self, id: u8, gx: usize, gy: usize, ps: &[P]) {
        if self.omitir == 2 && id != K_COPIAR {
            return;
        }
        if self.omitir == 3 && id != K_COPIAR {
            return self.op(0, K_ADD, 1, 1, &[ps[0], ps[0], i(0)]);
        }
        self.op(0, id, gx, gy, ps);
    }

    /// `xq`: la misma `x` ya cuantizada por el kernel que la produjo (int8[cols] y una escala f32 por cada
    /// 32): el matvec se ahorra cuantizarla en cada CTA. Sólo para pesos cuantizados (dtype ≠ 0).
    fn matvec(&mut self, dtype: u8, w: u64, x: P, xq: Option<P>, y: P, rows: usize, cols: usize) {
        if self.omitir == 1 {
            return;
        }
        if self.omitir == 3 {
            return self.op(0, K_ADD, 1, 1, &[y, y, i(0)]);
        }
        match xq {
            Some(q) if dtype != 0 => self.op(2, dtype, 1, 1, &[P::B(w, 0), q, y, i(rows), i(cols)]),
            _ => self.op(1, dtype, 1, 1, &[P::B(w, 0), x, y, i(rows), i(cols)]),
        }
    }
}

/// `SOSO_PF_TRAZA=1`: cuánto tarda cada llamada de la sesión de decode/prefill (subir y bajar estado, bloques, KV), en ms
/// por la salida estándar. Para repartir el tiempo del prefill que no es de la GPU.
fn traza_activa() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};
    static T: AtomicU8 = AtomicU8::new(2);
    let v = T.load(Ordering::Relaxed);
    if v != 2 {
        return v == 1;
    }
    let mut buf = [0u8; 8];
    let n = sys::getenv("SOSO_PF_TRAZA", &mut buf);
    let on = n > 0 && buf[0] == b'1';
    T.store(on as u8, Ordering::Relaxed);
    on
}

struct Traza(&'static str, i64, usize);

impl Traza {
    fn nueva(que: &'static str, n: usize) -> Self {
        Traza(que, if traza_activa() { sys::uptime_ms() } else { -1 }, n)
    }
}

impl Drop for Traza {
    fn drop(&mut self) {
        if self.1 >= 0 {
            libsoso::println!("[pf-traza] {} ({}) {} ms", self.0, self.2, sys::uptime_ms() - self.1);
        }
    }
}

/// Sólo para medir el grafo de prefill (`SOSO_PF_OMITIR`): deja fuera una parte para ver cuánto se lleva. El resultado no vale.
/// `mm` = matmul y lm_head; `gdn` = conv, prep, recurrencia y salida; `attn` = prep y atención; `otros` = normas, swiglu,
/// `ultima`; `todo` = todo menos la copia de entrada.
fn pf_omitir() -> u8 {
    let mut buf = [0u8; 8];
    let n = sys::getenv("SOSO_PF_OMITIR", &mut buf);
    match &buf[..(n.max(0) as usize).min(8)] {
        b"mm" => 1,
        b"gdn" => 2,
        b"attn" => 4,
        b"otros" => 8,
        b"todo" => 15,
        _ => 0,
    }
}

fn pf_op(gr: &mut Grafo, omit: u8, tipo: u8, id: u8, gx: usize, gy: usize, ps: &[P]) {
    if omit != 0 {
        let cat = if tipo != 0 || id == K_MV_B {
            1
        } else if matches!(id, K_GDN_CONV_B | K_GDN_PREP | K_GDN_PASO_B | K_GDN_SALIDA) {
            2
        } else if matches!(id, K_ATTN_PREP_B | K_ATTN_PF) {
            4
        } else if id == K_COPIAR {
            0
        } else {
            8
        };
        if omit & cat != 0 {
            return;
        }
    }
    gr.op(tipo, id, gx, gy, ps);
}

/// Desplazamientos de las constantes de una capa en el búfer de constantes.
struct OffC {
    attn: usize,
    ffn: usize,
    a: usize,
    b: usize,
    c: usize,
    d: usize,
}

fn al(n: usize) -> usize {
    (n + 255) & !255
}

/// Lee `out.len()` floats del búfer `b` desde el byte `off`.
fn read_f32_at(b: u64, off: u64, out: &mut [f32]) -> Result<(), ()> {
    if sys::gpu_read_at(b, out.as_mut_ptr() as u64, (out.len() * 4) as u64, off) < 0 {
        return Err(());
    }
    Ok(())
}

/// Manda un grafo sin entrada ni salida (copias de VRAM a VRAM) y lo lanza una vez. Deja de estar cargado el de decode o prefill.
fn lanzar_sin_es(cmds: &[Vec<u8>]) -> bool {
    // El puntero de salida es uno de verdad aunque no se escriba nada.
    let mut nada = [0u8; 8];
    let mut l = Vec::with_capacity(25);
    l.extend_from_slice(b"GRAFL");
    l.extend_from_slice(&0u32.to_le_bytes());
    l.extend_from_slice(&(nada.as_mut_ptr() as u64).to_le_bytes());
    l.extend_from_slice(&0u32.to_le_bytes());
    l.extend_from_slice(&0u32.to_le_bytes());
    enviar(cmds).is_ok() && sys::gpu_submit(&l) >= 0
}

/// Manda el grafo entero (`GRAFE` + los `GRAFA` + `GRAFC`).
fn enviar(cmds: &[Vec<u8>]) -> Result<(), ()> {
    if sys::gpu_submit(b"GRAFE") < 0 {
        return Err(());
    }
    for c in cmds {
        if sys::gpu_submit(c) < 0 {
            return Err(());
        }
    }
    if sys::gpu_submit(b"GRAFC") < 0 {
        return Err(());
    }
    Ok(())
}

impl SysGpu {
    /// Sube (o reutiliza) los pesos de `m` y devuelve el handle y el dtype que entiende el matvec del grafo.
    fn peso_dec(&mut self, m: &MatDec) -> Result<(u64, u8), ()> {
        // SAFETY: los shards del modelo siguen mapeados mientras vive el plan (los mapea el runtime).
        let vista = unsafe { m.v.vista() };
        let (h, fmt) = self.resident_weights(&m.clave, &vista, m.rows * m.cols, m.cols)?;
        Ok((h, Self::fmt_batch_byte(fmt)))
    }

    fn vram_propio(&mut self, propios: &mut Vec<u64>, bytes: usize) -> Result<u64, ()> {
        let bytes = bytes.max(256) as u64;
        let h = sys::gpu_alloc_vram(bytes);
        if h < 0 {
            return Err(());
        }
        propios.push(h as u64);
        self.vram_free = self.vram_free.saturating_sub(bytes);
        Ok(h as u64)
    }

    fn liberar_dec(&mut self) {
        if let Some(d) = self.dec.take() {
            for h in d.propios {
                let f = sys::gpu_free(h);
                if f > 0 {
                    self.vram_free = self.vram_free.saturating_add(f as u64);
                }
            }
        }
    }

    pub(crate) fn dec_preparar(&mut self, plan: &DecodePlan) -> Result<bool, ()> {
        if self.dec.is_some() {
            return Ok(true);
        }
        if self.sin_dec || self.offload_dead {
            return Ok(false);
        }
        // ¿Hay grafo en este kernel y driver? Si no, nada que subir.
        if sys::gpu_submit(b"GRAFE") < 0 {
            self.sin_dec = true;
            return Ok(false);
        }
        // Sitio: la recurrencia GDN capa a capa ya no hace falta (el grafo tiene su estado).
        for (h, _) in self.gdn_libres.drain(..) {
            let f = sys::gpu_free(h);
            if f > 0 {
                self.vram_free = self.vram_free.saturating_add(f as u64);
            }
        }
        let fijos = self.pesos_fijos;
        // Con todo el modelo residente, subir un peso no puede echar a otro del mismo grafo.
        self.pesos_fijos = true;
        let r = self.dec_construir(plan);
        self.pesos_fijos = fijos;
        match r {
            Ok(d) => {
                libsoso::println!(
                    "[decode GPU] grafo nativo: {} capas, {} posiciones de KV, {} MiB libres",
                    d.capas.len(),
                    d.cap,
                    self.vram_free >> 20
                );
                self.dec = Some(d);
                Ok(true)
            }
            Err(motivo) => {
                libsoso::println!("[decode GPU] grafo nativo no disponible: {motivo}");
                if let Some(d) = self.dec_parcial.take() {
                    for h in d {
                        let f = sys::gpu_free(h);
                        if f > 0 {
                            self.vram_free = self.vram_free.saturating_add(f as u64);
                        }
                    }
                }
                self.sin_dec = true;
                Ok(false)
            }
        }
    }

    fn dec_construir(&mut self, plan: &DecodePlan) -> Result<DecNativo, &'static str> {
        let h = plan.h;
        let eps = plan.eps;
        // Tamaños máximos de los intermedios.
        let (mut qkv_max, mut v_max, mut nv_max, mut ffn_max, mut att_max, mut kv_max) = (0, 0, 0, 0, 0, 0);
        let mut kv_pos = 0usize; // bytes de KV por posición (K y V)
        let mut kv_salida = 0usize; // bytes de filas K/V nuevas por token
        let mut kvh_max = 0usize;
        for c in &plan.capas {
            if c.denso.is_none() {
                return Err("FFN no densa (MoE)");
            }
            let ffn = c.moe.ffn;
            ffn_max = ffn_max.max(ffn);
            if let Some(g) = &c.gdn {
                if g.d != 128 || g.n_v % g.n_k != 0 || g.conv_w.dtype != DTYPE_F32 {
                    return Err("GDN con forma no soportada");
                }
                let qkv = (2 * g.n_k + g.n_v) * g.d;
                qkv_max = qkv_max.max(qkv + 2 * g.n_v);
                v_max = v_max.max(g.n_v * g.d);
                nv_max = nv_max.max(g.n_v);
            } else if let Some(a) = &c.gated {
                let group = a.heads / a.kv_heads;
                if a.hd != 256 || group > 16 || a.rope_n > a.hd {
                    return Err("atención con forma no soportada");
                }
                qkv_max = qkv_max.max(2 * a.heads * a.hd);
                att_max = att_max.max(a.heads * a.hd);
                kv_max = kv_max.max(a.kv_heads * a.hd);
                kvh_max = kvh_max.max(a.kv_heads);
                kv_pos += 2 * a.kv_heads * a.hd * 2;
                kv_salida += 2 * a.kv_heads * a.hd * 2;
            } else {
                return Err("capa sin GDN ni atención con puerta");
            }
        }
        // Pesos primero (los mismos del camino capa a capa: si ya están, no se suben).
        let mut pesos: Vec<Vec<(u64, u8)>> = Vec::with_capacity(plan.capas.len());
        for c in &plan.capas {
            let mut v = Vec::new();
            for m in c.mats.iter().chain(c.denso.as_ref().unwrap().iter()) {
                v.push(self.peso_dec(m).map_err(|_| "un peso no cabe en la VRAM")?);
            }
            if let Some(g) = &c.gdn {
                for (clave, vista) in [("ssm_beta", &g.beta_w), ("ssm_alpha", &g.alpha_w)] {
                    let m = MatDec {
                        clave: alloc::format!("L{:02}.{clave}", c.layer),
                        v: vista.clone(),
                        rows: g.n_v,
                        cols: h,
                    };
                    v.push(self.peso_dec(&m).map_err(|_| "ssm_alpha/beta no caben")?);
                }
            }
            pesos.push(v);
        }
        let lm = self.peso_dec(&plan.lm_head).map_err(|_| "lm_head no cabe")?;

        // Constantes pequeñas (normas, dt, a, conv) en un solo búfer.
        let mut cst: Vec<f32> = Vec::new();
        let mut poner = |v: &[f32]| -> usize {
            let o = cst.len() * 4;
            cst.extend_from_slice(v);
            while cst.len() % 64 != 0 {
                cst.push(0.0);
            }
            o
        };
        let mut offs = Vec::with_capacity(plan.capas.len());
        for c in &plan.capas {
            let attn = poner(&c.norma_attn);
            let ffn = poner(&c.norma_ffn);
            let (a, b, cc, d) = if let Some(g) = &c.gdn {
                // SAFETY: como en `peso_dec`.
                let conv = unsafe { g.conv_w.vista() };
                let conv = conv.f32().ok_or("ssm_conv1d no es f32")?;
                (poner(&g.dt), poner(&g.a), poner(conv), poner(&g.norma))
            } else {
                let a = c.gated.as_ref().unwrap();
                (poner(&a.q_norm), poner(&a.k_norm), 0, 0)
            };
            offs.push(OffC { attn, ffn, a, b, c: cc, d });
        }
        let off_final = poner(&plan.norma_final);
        drop(poner);

        // Posiciones de KV: lo que quepa (8192 como mucho), dejando 256 MiB para el resto.
        self.sync_vram_budget();
        let estados: usize = plan
            .capas
            .iter()
            .filter_map(|c| c.gdn.as_ref())
            .map(|g| g.n_v * g.d * g.d * 4 + (g.kernel - 1) * (2 * g.n_k + g.n_v) * g.d * 4 + 0x40000)
            .sum();
        let scratch_est = 4 * (2 * h + 2 * qkv_max + 2 * v_max + 2 * nv_max + 4 * att_max + 2 * kv_max + 2 * ffn_max) + (8 << 20);
        let libre = (self.vram_free as usize).saturating_sub((256 << 20) + estados + scratch_est + cst.len() * 4);
        let mut cap = 8192usize;
        while cap > 512 && kv_pos * cap > libre {
            cap /= 2;
        }
        if kv_pos * cap > libre {
            return Err("sin VRAM para el KV");
        }
        let max_split = cap / CHUNK;

        // Intermedios: un búfer, cada uno alineado a 256 B.
        let mut o = 0usize;
        let mut sitio = |n_f32: usize| -> usize {
            let r = o;
            o += al(n_f32 * 4);
            r
        };
        let s_hid = sitio(h);
        let s_xn = sitio(h);
        let s_qkv = sitio(qkv_max);
        let s_z = sitio(v_max.max(att_max));
        let s_braw = sitio(nv_max);
        let s_araw = sitio(nv_max);
        let s_up = sitio(qkv_max);
        let s_o = sitio(v_max.max(att_max));
        let s_y = sitio(h);
        let s_kk = sitio(kv_max);
        let s_vv = sitio(kv_max);
        let s_q = sitio(att_max);
        let s_gate = sitio(att_max);
        let s_att = sitio(att_max);
        let s_po = sitio(kvh_max.max(1) * max_split * 16 * 256);
        let s_pml = sitio(kvh_max.max(1) * max_split * 16 * 2);
        let s_g1 = sitio(ffn_max);
        let s_u1 = sitio(ffn_max);
        // `x` cuantizada del siguiente matvec (la escriben rmsnorm, gdn_salida, attn_combine y swiglu): un sitio
        // para todas, porque el grafo va en serie y cada una se gasta antes de que llegue la siguiente.
        let xq_max = h.max(v_max).max(att_max).max(ffn_max);
        let s_xq = sitio((xq_max + xq_max / 32 * 4).div_ceil(4));
        drop(sitio);
        let scratch_bytes = o;

        // Ventana de E/S: embedding · dyn · filas K/V nuevas · logits.
        let off_dyn = al(h * 4);
        let off_kv = off_dyn + 256;
        let off_logits = al(off_kv + kv_salida);
        if off_logits + plan.vocab * 4 > IO_MAX {
            return Err("los logits no caben en la ventana de E/S");
        }

        // Reservas (si algo falla, `dec_parcial` lo devuelve).
        self.dec_parcial = Some(Vec::new());
        let reservar = |s: &mut Self, bytes: usize| -> Result<u64, &'static str> {
            let mut p = s.dec_parcial.take().unwrap_or_default();
            let r = s.vram_propio(&mut p, bytes).map_err(|_| "sin VRAM para los búferes del grafo");
            s.dec_parcial = Some(p);
            r
        };
        let b_cst = reservar(self, cst.len() * 4)?;
        write_f32(b_cst, &cst).map_err(|_| "subida de constantes")?;
        let b_s = reservar(self, scratch_bytes)?;
        let mut capas = Vec::with_capacity(plan.capas.len());
        for c in &plan.capas {
            if let Some(g) = &c.gdn {
                let qkv = (2 * g.n_k + g.n_v) * g.d;
                let n_est = g.n_v * g.d * g.d;
                let n_conv = (g.kernel - 1).max(1) * qkv;
                let est = reservar(self, n_est * 4)?;
                let conv = reservar(self, n_conv * 4)?;
                capas.push(CapaN { est, conv, kc: 0, vc: 0, kd: 0, n_est, n_conv });
            } else {
                let a = c.gated.as_ref().unwrap();
                let kd = a.kv_heads * a.hd;
                let kc = reservar(self, cap * kd * 2)?;
                let vc = reservar(self, cap * kd * 2)?;
                capas.push(CapaN { est: 0, conv: 0, kc, vc, kd, n_est: 0, n_conv: 0 });
            }
        }

        // Estado a cero sin subirlo (ver `DecNativo::cero`): un búfer de ceros del tamaño del mayor y una copia por capa.
        let cero = {
            let n = capas.iter().map(|c| c.n_est.max(c.n_conv)).max().unwrap_or(0);
            let mut gc = Grafo::nuevo();
            let b0 = if n > 0 { reservar(self, n * 4).ok() } else { None };
            match b0 {
                Some(b0) if write_f32(b0, &alloc::vec![0f32; n]).is_ok() => {
                    for c in capas.iter().filter(|c| c.kd == 0) {
                        for (dst, m) in [(c.est, c.n_est), (c.conv, c.n_conv)] {
                            gc.op(0, K_COPIAR, m.div_ceil(256), 1, &[P::B(dst, 0), P::B(b0, 0), i(m)]);
                        }
                    }
                    gc.cerrar_cmd();
                    enviar(&gc.cmds).ok().map(|()| gc.cmds)
                }
                _ => None,
            }
        };

        // El grafo.
        let s = |off: usize| P::B(b_s, off);
        let k = |off: usize| P::B(b_cst, off);
        // Los productores cuantizan de 32 en 32 (un warp): todas las `x` de los matvec tienen que serlo.
        // `SOSO_DEC_XQ=0` vuelve a cuantizar en cada matvec, para comparar.
        let sin_xq = {
            let mut buf = [0u8; 8];
            let n = sys::getenv("SOSO_DEC_XQ", &mut buf);
            n > 0 && buf[0] == b'0'
        };
        let xq_ok = !sin_xq && h % 32 == 0 && plan.capas.iter().all(|c| c.moe.ffn % 32 == 0);
        let xq = if xq_ok { Some(s(s_xq)) } else { None };
        let q = || if xq_ok { s(s_xq) } else { i(0) };
        let mut gr = Grafo::nuevo();
        let rms = |gr: &mut Grafo, x: P, w: P, y: P| gr.kernel(K_RMSNORM, 1, 1, &[x, w, y, i(h), f(eps), q(), i(0)]);
        // hid += y (el residuo) y la norma de hid en el mismo lanzamiento.
        let add_rms = |gr: &mut Grafo, w: P| gr.kernel(K_RMSNORM, 1, 1, &[s(s_hid), w, s(s_xn), i(h), f(eps), q(), s(s_y)]);
        gr.kernel(K_COPIAR, h.div_ceil(256), 1, &[s(s_hid), P::Io(0), i(h)]);
        let mut kv_io = off_kv;
        for (ci, c) in plan.capas.iter().enumerate() {
            let w = &pesos[ci];
            let oc = &offs[ci];
            let cn = &capas[ci];
            // La suma del residuo de la FFN anterior va en la norma de entrada de ésta.
            if ci == 0 {
                rms(&mut gr, s(s_hid), k(oc.attn), s(s_xn));
            } else {
                add_rms(&mut gr, k(oc.attn));
            }
            if let Some(g) = &c.gdn {
                let (n_k, n_v, d) = (g.n_k, g.n_v, g.d);
                let qkv = (2 * n_k + n_v) * d;
                // mats: qkv, z, ssm_out · gate, up, down · beta, alpha
                gr.matvec(w[0].1, w[0].0, s(s_xn), xq, s(s_qkv), qkv, h);
                gr.matvec(w[1].1, w[1].0, s(s_xn), xq, s(s_z), n_v * d, h);
                gr.matvec(w[6].1, w[6].0, s(s_xn), xq, s(s_braw), n_v, h);
                gr.matvec(w[7].1, w[7].0, s(s_xn), xq, s(s_araw), n_v, h);
                gr.kernel(K_GDN_CONV, qkv.div_ceil(256), 1, &[P::B(cn.conv, 0), s(s_qkv), k(oc.c), s(s_up), i(qkv), i(g.kernel)]);
                gr.kernel(
                    K_GDN_PREP,
                    2 * n_k + 1,
                    1,
                    &[s(s_up), s(s_araw), s(s_braw), k(oc.a), k(oc.b), i(n_k), i(n_v), i(d), f(eps)],
                );
                gr.kernel(K_GDN_PASO, n_v.div_ceil(256 / d), 1, &[P::B(cn.est, 0), s(s_up), s(s_o), i(n_k), i(n_v), i(d)]);
                gr.kernel(K_GDN_SALIDA, n_v, 1, &[s(s_o), s(s_z), k(oc.d), i(d), f(eps), q(), i(n_v * d)]);
                gr.matvec(w[2].1, w[2].0, s(s_o), xq, s(s_y), h, n_v * d);
            } else {
                let a = c.gated.as_ref().unwrap();
                let (heads, kvh, hd) = (a.heads, a.kv_heads, a.hd);
                let kd = kvh * hd;
                let group = heads / kvh;
                // mats: q, k, v, salida · gate, up, down
                gr.matvec(w[0].1, w[0].0, s(s_xn), xq, s(s_qkv), 2 * heads * hd, h);
                gr.matvec(w[1].1, w[1].0, s(s_xn), xq, s(s_kk), kd, h);
                gr.matvec(w[2].1, w[2].0, s(s_xn), xq, s(s_vv), kd, h);
                gr.kernel(
                    K_ATTN_PREP,
                    heads + kvh,
                    1,
                    &[
                        s(s_qkv),
                        k(oc.a),
                        k(oc.b),
                        s(s_kk),
                        s(s_vv),
                        s(s_q),
                        s(s_gate),
                        P::B(cn.kc, 0),
                        P::B(cn.vc, 0),
                        P::Io(kv_io),
                        P::Io(kv_io + kd * 2),
                        P::Io(off_dyn),
                        i(heads),
                        i(kvh),
                        i(hd),
                        i(a.rope_n),
                        f(a.theta),
                        f(eps),
                    ],
                );
                kv_io += 2 * kd * 2;
                gr.kernel(
                    K_ATTN_SPLIT,
                    kvh,
                    max_split,
                    &[
                        s(s_q),
                        P::B(cn.kc, 0),
                        P::B(cn.vc, 0),
                        s(s_po),
                        s(s_pml),
                        P::Io(off_dyn),
                        i(heads),
                        i(kvh),
                        i(hd),
                        i(group),
                        i(CHUNK),
                        i(max_split),
                    ],
                );
                gr.kernel(
                    K_ATTN_COMBINE,
                    heads,
                    1,
                    &[
                        s(s_po),
                        s(s_pml),
                        s(s_gate),
                        s(s_att),
                        P::Io(off_dyn),
                        i(kvh),
                        i(group),
                        i(hd),
                        i(CHUNK),
                        i(max_split),
                        q(),
                        i(heads * hd),
                    ],
                );
                gr.matvec(w[3].1, w[3].0, s(s_att), xq, s(s_y), h, heads * hd);
            }
            // FFN densa
            let nm = c.mats.len();
            let ffn = c.moe.ffn;
            add_rms(&mut gr, k(oc.ffn));
            gr.matvec(w[nm].1, w[nm].0, s(s_xn), xq, s(s_g1), ffn, h);
            gr.matvec(w[nm + 1].1, w[nm + 1].0, s(s_xn), xq, s(s_u1), ffn, h);
            gr.kernel(K_SWIGLU, ffn.div_ceil(256), 1, &[s(s_u1), s(s_g1), i(ffn), q()]);
            gr.matvec(w[nm + 2].1, w[nm + 2].0, s(s_u1), xq, s(s_y), h, ffn);
        }
        add_rms(&mut gr, k(off_final));
        gr.matvec(lm.1, lm.0, s(s_xn), xq, P::Io(off_logits), plan.vocab, h);
        gr.cerrar_cmd();
        if gr.total > 1536 {
            return Err("demasiados lanzamientos para el grafo");
        }
        // El de prefill antes que el de decode: se manda para que el driver lo valide, y luego se deja cargado el de decode.
        let pf = match self.pf_construir(plan, &pesos, &offs, &capas, b_cst, lm, off_final) {
            Ok(pf) => {
                libsoso::println!("[decode GPU] grafo de prefill: {} tokens por lanzamiento", PF_T);
                Some(pf)
            }
            Err(motivo) => {
                libsoso::println!("[decode GPU] sin grafo de prefill: {motivo}");
                None
            }
        };
        // Ranura de instantánea (ver `DecNativo::inst`): después del prefill, que tiene prioridad, y en un solo búfer (cada reserva
        // se redondea a 2 MiB y gasta una ranura de la tabla del driver). Si no cabe, sin ella: la instantánea se baja en el momento.
        let inst = {
            let gdn = || capas.iter().filter(|c| c.kd == 0);
            let total: usize = gdn().map(|c| (c.n_est + c.n_conv) * 4).sum();
            let mut p = self.dec_parcial.take().unwrap_or_default();
            let b = if total > 0 { self.vram_propio(&mut p, total).ok() } else { None };
            self.dec_parcial = Some(p);
            match b {
                Some(b) => {
                    let mut gc = Grafo::nuevo();
                    let mut sitios = Vec::new();
                    let mut off = 0usize;
                    for c in gdn() {
                        let (oe, ov) = (off, off + c.n_est * 4);
                        off = ov + c.n_conv * 4;
                        gc.op(0, K_COPIAR, c.n_est.div_ceil(256), 1, &[P::B(b, oe), P::B(c.est, 0), i(c.n_est)]);
                        gc.op(0, K_COPIAR, c.n_conv.div_ceil(256), 1, &[P::B(b, ov), P::B(c.conv, 0), i(c.n_conv)]);
                        sitios.push((oe as u64, ov as u64));
                    }
                    gc.cerrar_cmd();
                    if enviar(&gc.cmds).is_ok() {
                        Some((b, sitios, gc.cmds))
                    } else {
                        None
                    }
                }
                None => {
                    libsoso::println!("[decode GPU] sin ranura de instantánea en la VRAM");
                    None
                }
            }
        };
        enviar(&gr.cmds).map_err(|_| "el driver rechazó el grafo")?;
        let propios = self.dec_parcial.take().unwrap_or_default();
        Ok(DecNativo {
            capas,
            pf,
            cargado: 0,
            cero,
            inst,
            propios,
            cap,
            h,
            vocab: plan.vocab,
            off_dyn,
            off_kv,
            kv_bytes: kv_salida,
            off_logits,
            cmds: gr.cmds,
            entrada: Vec::new(),
            salida: Vec::new(),
            sesion: false,
        })
    }

    /// El grafo de prefill (`PF_T` tokens por lanzamiento). Usa los pesos, constantes, estados GDN y KV del de decode; sus intermedios van
    /// en un búfer propio. Se manda una vez aquí para que el driver lo valide (y se deja el de decode cargado después).
    #[allow(clippy::too_many_arguments)]
    fn pf_construir(
        &mut self,
        plan: &DecodePlan,
        pesos: &[Vec<(u64, u8)>],
        offs: &[OffC],
        capas: &[CapaN],
        b_cst: u64,
        lm: (u64, u8),
        off_final: usize,
    ) -> Result<PfNativo, &'static str> {
        let t = PF_T;
        let h = plan.h;
        let eps = plan.eps;
        {
            let mut buf = [0u8; 8];
            let n = sys::getenv("SOSO_PREFILL_GPU", &mut buf);
            if n > 0 && buf[0] == b'0' {
                return Err("SOSO_PREFILL_GPU=0");
            }
        }
        if h % 256 != 0 {
            return Err("hidden no es múltiplo de 256");
        }
        // Formas y tamaños máximos de los intermedios (por token).
        let (mut qkv_max, mut v_max, mut nv_max, mut ffn_max, mut att_max, mut kv_max) = (0, 0, 0, 0, 0, 0);
        for c in &plan.capas {
            ffn_max = ffn_max.max(c.moe.ffn);
            if c.moe.ffn % 256 != 0 {
                return Err("ffn no es múltiplo de 256");
            }
            if let Some(g) = &c.gdn {
                if g.kernel > 4 || g.kernel < 1 || (g.n_v * g.d) % 256 != 0 {
                    return Err("GDN con forma no soportada");
                }
                qkv_max = qkv_max.max((2 * g.n_k + g.n_v) * g.d + 2 * g.n_v);
                v_max = v_max.max(g.n_v * g.d);
                nv_max = nv_max.max(g.n_v);
            } else if let Some(a) = &c.gated {
                if (a.heads * a.hd) % 256 != 0 {
                    return Err("atención con forma no soportada");
                }
                qkv_max = qkv_max.max(2 * a.heads * a.hd);
                att_max = att_max.max(a.heads * a.hd);
                kv_max = kv_max.max(a.kv_heads * a.hd);
            }
        }
        // Cada matriz por MMQ (cuantizada) o por `dn_mv_b` (f32).
        for w in pesos.iter().flatten() {
            if w.1 != 0 && !MMQ_DTYPES.contains(&w.1) {
                return Err("un peso de un tipo sin matmul_iq");
            }
        }
        let mut o = 0usize;
        let mut sitio = |n_f32: usize| -> usize {
            let r = o;
            o += al(n_f32 * 4);
            r
        };
        let s_hid = sitio(t * h);
        let s_xn = sitio(t * h);
        let s_y = sitio(t * h);
        let s_qkv = sitio(t * qkv_max);
        let s_z = sitio(t * v_max.max(att_max));
        let s_braw = sitio(t * nv_max.max(1));
        let s_araw = sitio(t * nv_max.max(1));
        let s_up = sitio(t * qkv_max);
        let s_o = sitio(t * v_max.max(att_max));
        let s_kk = sitio(t * kv_max.max(1));
        let s_vv = sitio(t * kv_max.max(1));
        let s_q = sitio(t * att_max.max(1));
        let s_gate = sitio(t * att_max.max(1));
        let s_att = sitio(t * att_max.max(1));
        let s_g1 = sitio(t * ffn_max);
        let s_u1 = sitio(t * ffn_max);
        let xq_max = h.max(v_max).max(att_max).max(ffn_max);
        let s_xq = sitio(t * (xq_max + xq_max / 8).div_ceil(4));
        let fila_q = (h + h / 8) / 4; // la `x` cuantizada de un token de `h`, en f32
        let s_ult = sitio(fila_q.max(h));
        drop(sitio);
        // Ventana de E/S: T embeddings · dyn · logits del último token.
        let off_dyn = al(t * h * 4);
        let off_logits = al(off_dyn + 256);
        if off_logits + plan.vocab * 4 > IO_MAX {
            return Err("los logits no caben en la ventana de E/S");
        }
        let mut p = self.dec_parcial.take().unwrap_or_default();
        let b_s = self.vram_propio(&mut p, o);
        self.dec_parcial = Some(p);
        let b_s = b_s.map_err(|_| "sin VRAM para los intermedios del prefill")?;

        let s = |off: usize| P::B(b_s, off);
        let k = |off: usize| P::B(b_cst, off);
        let dyn_ = P::Io(off_dyn);
        let mut gr = Grafo::nuevo();
        gr.omitir = 0;
        let omit = pf_omitir();
        // `x` en f32 (para los pesos f32) y la misma cuantizada (para MMQ): y = W·x de los T tokens.
        let mm = |gr: &mut Grafo, w: (u64, u8), x: P, y: P, rows: usize, cols: usize| {
            if w.1 == 0 {
                pf_op(gr, omit, 0, K_MV_B, rows, t, &[P::B(w.0, 0), x, y, i(rows), i(cols)]);
            } else {
                pf_op(gr, omit, 3, w.1, 1, 1, &[P::B(w.0, 0), s(s_xq), y, i(rows), i(cols), i(t)]);
            }
        };
        let rms = |gr: &mut Grafo, w: P, a: P| pf_op(gr, omit, 0, K_RMSNORM, 1, t, &[s(s_hid), w, s(s_xn), i(h), f(eps), s(s_xq), a]);
        pf_op(&mut gr, omit, 0, K_COPIAR, (t * h).div_ceil(256), 1, &[s(s_hid), P::Io(0), i(t * h)]);
        for (ci, c) in plan.capas.iter().enumerate() {
            let w = &pesos[ci];
            let oc = &offs[ci];
            let cn = &capas[ci];
            rms(&mut gr, k(oc.attn), if ci == 0 { i(0) } else { s(s_y) });
            if let Some(g) = &c.gdn {
                let (n_k, n_v, d) = (g.n_k, g.n_v, g.d);
                let qkv = (2 * n_k + n_v) * d;
                let up_paso = qkv + 2 * n_v;
                mm(&mut gr, w[0], s(s_xn), s(s_qkv), qkv, h);
                mm(&mut gr, w[1], s(s_xn), s(s_z), n_v * d, h);
                mm(&mut gr, w[6], s(s_xn), s(s_braw), n_v, h);
                mm(&mut gr, w[7], s(s_xn), s(s_araw), n_v, h);
                pf_op(&mut gr, omit, 
                    0,
                    K_GDN_CONV_B,
                    qkv.div_ceil(256),
                    1,
                    &[P::B(cn.conv, 0), s(s_qkv), k(oc.c), s(s_up), i(qkv), i(g.kernel), dyn_, i(up_paso)],
                );
                pf_op(&mut gr, omit, 
                    0,
                    K_GDN_PREP,
                    2 * n_k + 1,
                    t,
                    &[s(s_up), s(s_araw), s(s_braw), k(oc.a), k(oc.b), i(n_k), i(n_v), i(d), f(eps)],
                );
                pf_op(&mut gr, omit, 0, K_GDN_PASO_B, n_v, 1, &[P::B(cn.est, 0), s(s_up), s(s_o), i(n_k), i(n_v), dyn_, i(up_paso)]);
                pf_op(&mut gr, omit, 0, K_GDN_SALIDA, n_v, t, &[s(s_o), s(s_z), k(oc.d), i(d), f(eps), s(s_xq), i(n_v * d)]);
                mm(&mut gr, w[2], s(s_o), s(s_y), h, n_v * d);
            } else {
                let a = c.gated.as_ref().unwrap();
                let (heads, kvh, hd) = (a.heads, a.kv_heads, a.hd);
                let kd = kvh * hd;
                let group = heads / kvh;
                mm(&mut gr, w[0], s(s_xn), s(s_qkv), 2 * heads * hd, h);
                mm(&mut gr, w[1], s(s_xn), s(s_kk), kd, h);
                mm(&mut gr, w[2], s(s_xn), s(s_vv), kd, h);
                pf_op(&mut gr, omit, 
                    0,
                    K_ATTN_PREP_B,
                    heads + kvh,
                    t,
                    &[
                        s(s_qkv),
                        k(oc.a),
                        k(oc.b),
                        s(s_kk),
                        s(s_vv),
                        s(s_q),
                        s(s_gate),
                        P::B(cn.kc, 0),
                        P::B(cn.vc, 0),
                        dyn_,
                        i(heads),
                        i(kvh),
                        i(hd),
                        i(a.rope_n),
                        f(a.theta),
                        f(eps),
                    ],
                );
                pf_op(&mut gr, omit, 
                    0,
                    K_ATTN_PF,
                    kvh,
                    (group * t).div_ceil(16),
                    &[s(s_q), P::B(cn.kc, 0), P::B(cn.vc, 0), s(s_gate), s(s_att), dyn_, i(heads), i(kvh), i(hd), i(group), s(s_xq), i(heads * hd)],
                );
                mm(&mut gr, w[3], s(s_att), s(s_y), h, heads * hd);
            }
            let nm = c.mats.len();
            let ffn = c.moe.ffn;
            rms(&mut gr, k(oc.ffn), s(s_y));
            mm(&mut gr, w[nm], s(s_xn), s(s_g1), ffn, h);
            mm(&mut gr, w[nm + 1], s(s_xn), s(s_u1), ffn, h);
            pf_op(&mut gr, omit, 0, K_SWIGLU, ffn.div_ceil(256), t, &[s(s_u1), s(s_g1), i(ffn), s(s_xq)]);
            mm(&mut gr, w[nm + 2], s(s_u1), s(s_y), h, ffn);
        }
        // Norma final de los T tokens y lm_head sólo del último de verdad.
        rms(&mut gr, k(off_final), s(s_y));
        if lm.1 != 0 {
            pf_op(&mut gr, omit, 0, K_ULTIMA, fila_q.div_ceil(256), 1, &[s(s_ult), s(s_xq), dyn_, i(fila_q)]);
            pf_op(&mut gr, omit, 2, lm.1, 1, 1, &[P::B(lm.0, 0), s(s_ult), P::Io(off_logits), i(plan.vocab), i(h)]);
        } else {
            pf_op(&mut gr, omit, 0, K_ULTIMA, h.div_ceil(256), 1, &[s(s_ult), s(s_xn), dyn_, i(h)]);
            pf_op(&mut gr, omit, 1, 0, 1, 1, &[P::B(lm.0, 0), s(s_ult), P::Io(off_logits), i(plan.vocab), i(h)]);
        }
        gr.cerrar_cmd();
        if gr.total > 1536 {
            return Err("demasiados lanzamientos para el grafo de prefill");
        }
        if enviar(&gr.cmds).is_err() {
            return Err("el driver rechazó el grafo de prefill (¿kernel o driver sin MMQ?)");
        }
        Ok(PfNativo { cmds: gr.cmds, off_dyn, off_logits })
    }

    /// Prefill de `n ≤ PF_T` tokens (sus filas de embedding seguidas en `embeds`) en las posiciones `pos..pos + n`, con la sesión de
    /// decode abierta: avanza los estados GDN y escribe el KV en la VRAM, y deja en `logits` los del último. `Ok(false)` = no se hizo
    /// (no hay grafo de prefill o el driver lo rechazó antes de lanzar: nada ha cambiado); `Err` = se lanzó y falló (no hay estado bueno).
    pub(crate) fn dec_prefill(&mut self, embeds: &[f32], n: usize, pos: usize, logits: &mut [f32]) -> Result<bool, ()> {
        let _t = Traza::nueva("bloque de prefill", n);
        let Some(d) = self.dec.as_mut() else {
            return Ok(false);
        };
        let Some(pf) = d.pf.as_ref() else {
            return Ok(false);
        };
        if !d.sesion || n == 0 || n > PF_T || pos + n > d.cap || embeds.len() != n * d.h || logits.len() < d.vocab {
            return Ok(false);
        }
        let mut marcas = [0u64; 5];
        marcas[0] = libsoso::ciclos();
        if d.cargado != 1 {
            let _t = Traza::nueva("enviar grafo de prefill", pf.cmds.len());
            if enviar(&pf.cmds).is_err() {
                // Sin grafo de prefill a partir de aquí; el de decode, de vuelta (el driver vació el suyo al empezar este).
                d.pf = None;
                d.cargado = 0;
                if enviar(&d.cmds).is_err() {
                    return Err(());
                }
                return Ok(false);
            }
            d.cargado = 1;
        }
        let n_in = pf.off_dyn + 16;
        let out_len = d.vocab * 4;
        d.salida.resize(out_len, 0);
        let e = &mut d.entrada;
        e.clear();
        e.extend_from_slice(b"GRAFL");
        e.extend_from_slice(&(n_in as u32).to_le_bytes());
        e.extend_from_slice(&(d.salida.as_mut_ptr() as u64).to_le_bytes());
        e.extend_from_slice(&(pf.off_logits as u32).to_le_bytes());
        e.extend_from_slice(&(out_len as u32).to_le_bytes());
        e.extend_from_slice(unsafe { core::slice::from_raw_parts(embeds.as_ptr().cast::<u8>(), embeds.len() * 4) });
        // Las filas que sobran, a cero (se calculan y no se usan: mejor números que lo que hubiera en la ventana).
        e.resize(25 + pf.off_dyn, 0);
        for v in [pos as i32, (pos + n) as i32, n as i32, 0] {
            e.extend_from_slice(&v.to_le_bytes());
        }
        marcas[1] = libsoso::ciclos();
        let mut rc = sys::gpu_submit(&d.entrada);
        if rc == -(abi::EINVAL as i64) {
            // Otro proceso pisó el grafo: se vuelve a mandar y se reintenta.
            if enviar(&pf.cmds).is_err() {
                d.cargado = 0;
                return Ok(false);
            }
            rc = sys::gpu_submit(&d.entrada);
        }
        marcas[3] = libsoso::ciclos();
        if rc < 0 {
            d.cargado = 0;
            return Err(());
        }
        for (j, dst) in logits[..d.vocab].iter_mut().enumerate() {
            let b = &d.salida[4 * j..4 * j + 4];
            *dst = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        }
        self.calls += 1;
        self.on_gpu = true;
        if perfil::activo() {
            marcas[2] = marcas[1];
            marcas[4] = libsoso::ciclos();
            perfil::anotar_n(0x7e, n, d.h, n, marcas);
        }
        Ok(true)
    }

    /// Las filas K/V `desde..hasta` de las capas de atención, de la caché de la VRAM, en orden de capa y `[k..., v...]` (f16) cada una.
    pub(crate) fn dec_kv_leer(&mut self, desde: usize, hasta: usize, out: &mut Vec<u16>) -> Result<(), ()> {
        let _t = Traza::nueva("leer KV", hasta - desde);
        let Some(d) = self.dec.as_ref() else {
            return Err(());
        };
        if hasta > d.cap || desde > hasta {
            return Err(());
        }
        out.clear();
        for c in d.capas.iter().filter(|c| c.kd > 0) {
            for b in [c.kc, c.vc] {
                let n = (hasta - desde) * c.kd;
                let at = out.len();
                out.resize(at + n, 0);
                if n > 0
                    && sys::gpu_read_at(b, out[at..].as_mut_ptr() as u64, (n * 2) as u64, (desde * c.kd * 2) as u64) < 0
                {
                    return Err(());
                }
            }
        }
        Ok(())
    }

    /// ¿Hay grafo de prefill? Tokens por lanzamiento (0 = no).
    pub(crate) fn dec_prefill_max(&self) -> usize {
        self.dec.as_ref().and_then(|d| d.pf.as_ref()).map_or(0, |_| PF_T)
    }

    pub(crate) fn dec_subir_estado(&mut self, estados: &mut [EstadoCapaDec<'_>], pos: usize) -> Result<(), ()> {
        let _t = Traza::nueva("subir estado", pos);
        let Some(d) = self.dec.as_mut() else {
            return Err(());
        };
        if estados.len() != d.capas.len() || pos >= d.cap {
            return Err(());
        }
        // En la posición 0 (o sin ningún estado GDN en el host) el estado es cero por definición: a cero en la GPU, sin subir nada.
        let gdn_vacio = pos == 0 || estados.iter().zip(d.capas.iter()).all(|(e, c)| c.kd > 0 || (e.gdn_s.is_empty() && e.gdn_conv.is_empty()));
        let mut gdn_hecho = false;
        if gdn_vacio {
            if let Some(cmds) = d.cero.as_ref() {
                d.cargado = 2;
                gdn_hecho = lanzar_sin_es(cmds);
                if !gdn_hecho {
                    d.cero = None;
                }
            }
        }
        for (e, c) in estados.iter_mut().zip(d.capas.iter()) {
            if c.kd == 0 {
                if gdn_hecho {
                    continue;
                }
                // Un estado que el host aún no tiene (la capa no ha corrido) es cero; la VRAM no viene a cero.
                if e.gdn_s.len() == c.n_est {
                    write_f32(c.est, e.gdn_s)?;
                } else if e.gdn_s.is_empty() {
                    write_f32(c.est, &alloc::vec![0f32; c.n_est])?;
                } else {
                    return Err(());
                }
                if e.gdn_conv.len() == c.n_conv {
                    write_f32(c.conv, e.gdn_conv)?;
                } else if e.gdn_conv.is_empty() {
                    write_f32(c.conv, &alloc::vec![0f32; c.n_conv])?;
                } else {
                    return Err(());
                }
            } else {
                // Las `pos` filas que ya tiene el host (el prefill).
                let n = pos * c.kd;
                if e.k.len() < n || e.v.len() < n {
                    return Err(());
                }
                if n > 0 {
                    let kb = unsafe { core::slice::from_raw_parts(e.k.as_ptr().cast::<u8>(), n * 2) };
                    let vb = unsafe { core::slice::from_raw_parts(e.v.as_ptr().cast::<u8>(), n * 2) };
                    write_bytes(c.kc, kb)?;
                    write_bytes(c.vc, vb)?;
                }
                *e.filas_validas = pos;
            }
        }
        d.sesion = true;
        Ok(())
    }

    pub(crate) fn dec_token(&mut self, embed: &[f32], pos: usize, logits: &mut [f32], kv_rows: &mut [u16]) -> Result<bool, ()> {
        let _t = Traza::nueva("token", pos);
        let Some(d) = self.dec.as_mut() else {
            return Ok(false);
        };
        if !d.sesion || pos >= d.cap || embed.len() != d.h || logits.len() < d.vocab || kv_rows.len() * 2 < d.kv_bytes {
            return Ok(false);
        }
        let mut marcas = [0u64; 5];
        marcas[0] = libsoso::ciclos();
        let n_in = d.off_dyn + 16;
        let out_off = d.off_kv;
        let out_len = d.off_logits + d.vocab * 4 - out_off;
        d.salida.resize(out_len, 0);
        let e = &mut d.entrada;
        e.clear();
        e.extend_from_slice(b"GRAFL");
        e.extend_from_slice(&(n_in as u32).to_le_bytes());
        e.extend_from_slice(&(d.salida.as_mut_ptr() as u64).to_le_bytes());
        e.extend_from_slice(&(out_off as u32).to_le_bytes());
        e.extend_from_slice(&(out_len as u32).to_le_bytes());
        e.extend_from_slice(unsafe { core::slice::from_raw_parts(embed.as_ptr().cast::<u8>(), embed.len() * 4) });
        e.resize(25 + d.off_dyn, 0);
        for v in [pos as i32, pos as i32 + 1, 0, 0] {
            e.extend_from_slice(&v.to_le_bytes());
        }
        marcas[1] = libsoso::ciclos();
        if d.cargado != 0 {
            // El driver tiene el grafo de prefill: el de decode, de vuelta.
            let _t = Traza::nueva("enviar grafo de decode", d.cmds.len());
            d.cargado = 0;
            if enviar(&d.cmds).is_err() {
                return Ok(false);
            }
        }
        let mut rc = sys::gpu_submit(&d.entrada);
        if rc == -(abi::EINVAL as i64) {
            // Otro proceso pisó el grafo (sólo hay uno en el sistema): se vuelve a mandar y se reintenta.
            if enviar(&d.cmds).is_err() {
                return Ok(false);
            }
            rc = sys::gpu_submit(&d.entrada);
        }
        marcas[3] = libsoso::ciclos();
        if rc < 0 {
            // El token no salió. Quien llama cierra la sesión (baja el estado) y lo rehace en CPU: si el grafo no
            // llegó a lanzarse, el estado bajado es el del token anterior y todo cuadra; si se colgó a medias, no
            // hay estado bueno en ningún sitio y el driver ya ha dejado la GPU por perdida.
            return Ok(false);
        }
        let kvn = d.kv_bytes / 2;
        // SAFETY: `salida` tiene `out_len` bytes alineados a 1; se copian con `from_le_bytes`.
        for (j, dst) in kv_rows[..kvn].iter_mut().enumerate() {
            *dst = u16::from_le_bytes([d.salida[2 * j], d.salida[2 * j + 1]]);
        }
        let lo = d.off_logits - out_off;
        for (j, dst) in logits[..d.vocab].iter_mut().enumerate() {
            let b = &d.salida[lo + 4 * j..lo + 4 * j + 4];
            *dst = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        }
        self.calls += 1;
        self.on_gpu = true;
        if perfil::activo() {
            marcas[2] = marcas[1];
            marcas[4] = libsoso::ciclos();
            perfil::anotar(0x7d, d.vocab, d.h, marcas);
        }
        Ok(true)
    }

    pub(crate) fn dec_bajar_estado(&mut self, estados: &mut [EstadoCapaDec<'_>]) -> Result<(), ()> {
        self.dec_leer_estado(estados, true)
    }

    /// Baja el estado GDN al host; con `cerrar`, además se acaba la sesión (sin él la GPU sigue con el suyo, que es el mismo).
    pub(crate) fn dec_leer_estado(&mut self, estados: &mut [EstadoCapaDec<'_>], cerrar: bool) -> Result<(), ()> {
        let _t = Traza::nueva("leer estado", cerrar as usize);
        let Some(d) = self.dec.as_mut() else {
            return Ok(());
        };
        if !d.sesion {
            return Ok(());
        }
        if cerrar {
            d.sesion = false;
        }
        if estados.len() != d.capas.len() {
            return Err(());
        }
        for (e, c) in estados.iter_mut().zip(d.capas.iter()) {
            if c.kd == 0 {
                // Si el host no tenía estado (capa sin correr al subir), ahora sí.
                if e.gdn_s.len() == c.n_est {
                    read_f32_into(c.est, e.gdn_s)?;
                }
                if e.gdn_conv.len() == c.n_conv {
                    read_f32_into(c.conv, e.gdn_conv)?;
                }
            }
        }
        Ok(())
    }

    /// Copia el estado GDN de la sesión a la ranura de instantánea (`DecNativo::inst`). `Ok(false)` = no hay ranura.
    pub(crate) fn dec_instantanea_copiar(&mut self) -> Result<bool, ()> {
        let _t = Traza::nueva("copiar instantánea", 0);
        let Some(d) = self.dec.as_mut() else {
            return Ok(false);
        };
        if !d.sesion {
            return Ok(false);
        }
        let Some((_, _, cmds)) = d.inst.as_ref() else {
            return Ok(false);
        };
        d.cargado = 2;
        if lanzar_sin_es(cmds) {
            Ok(true)
        } else {
            d.inst = None;
            Ok(false)
        }
    }

    /// Baja la ranura de instantánea al host, a los búferes de estado de cada capa GDN.
    pub(crate) fn dec_instantanea_bajar(&mut self, estados: &mut [EstadoCapaDec<'_>]) -> Result<(), ()> {
        let _t = Traza::nueva("bajar instantánea", 0);
        let d = self.dec.as_ref().ok_or(())?;
        let (b, sitios, _) = d.inst.as_ref().ok_or(())?;
        if estados.len() != d.capas.len() {
            return Err(());
        }
        let mut k = 0usize;
        for (e, c) in estados.iter_mut().zip(d.capas.iter()) {
            if c.kd == 0 {
                let (oe, ov) = *sitios.get(k).ok_or(())?;
                k += 1;
                if e.gdn_s.len() != c.n_est || e.gdn_conv.len() != c.n_conv {
                    return Err(());
                }
                read_f32_at(*b, oe, e.gdn_s)?;
                read_f32_at(*b, ov, e.gdn_conv)?;
            }
        }
        Ok(())
    }

    pub(crate) fn dec_soltar(&mut self) {
        self.liberar_dec();
    }
}
