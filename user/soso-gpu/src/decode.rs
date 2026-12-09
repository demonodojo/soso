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

/// Posiciones por trozo de la atención partida, y tope de trozos (`AP_*` del kernel admite hasta 16
/// consultas por grupo).
const CHUNK: usize = 256;
/// Ventana de E/S del grafo (G4F_GRAFO_IO_SIZE).
const IO_MAX: usize = 0x2c0000;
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

pub(crate) struct DecNativo {
    capas: Vec<CapaN>,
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

fn al(n: usize) -> usize {
    (n + 255) & !255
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
        struct OffC {
            attn: usize,
            ffn: usize,
            a: usize,
            b: usize,
            c: usize,
            d: usize,
        }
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
        enviar(&gr.cmds).map_err(|_| "el driver rechazó el grafo")?;
        let propios = self.dec_parcial.take().unwrap_or_default();
        Ok(DecNativo {
            capas,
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

    pub(crate) fn dec_subir_estado(&mut self, estados: &mut [EstadoCapaDec<'_>], pos: usize) -> Result<(), ()> {
        let Some(d) = self.dec.as_mut() else {
            return Err(());
        };
        if estados.len() != d.capas.len() || pos >= d.cap {
            return Err(());
        }
        for (e, c) in estados.iter_mut().zip(d.capas.iter()) {
            if c.kd == 0 {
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
        let Some(d) = self.dec.as_mut() else {
            return Ok(());
        };
        if !core::mem::take(&mut d.sesion) {
            return Ok(());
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

    pub(crate) fn dec_soltar(&mut self) {
        self.liberar_dec();
    }
}
