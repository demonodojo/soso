//! KV cache: f16 (default), int8 per-token y E2M1 experimental + eviction H2O.
//!
//! - **KIVI** (KV cache quantization): escala por token, int8 simétrico → ~2×
//!   menos RAM que f16 con pérdida acotada en decode.
//! - **H2O**: al deslizar la ventana, conserva sink + tokens de mayor masa de
//!   atención acumulada + recientes (en vez de solo FIFO).

use crate::f16::{f16_to_f32, f32_to_f16};
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KvDtype {
    F16,
    /// int8 + escala f32 por token (K/V por separado).
    I8,
    /// E2M1 experimental, escala f32 por cada 32 valores de cada fila.
    F4,
}

/// Cache K/V de una capa.
#[derive(Clone)]
pub struct LayerKv {
    pub dtype: KvDtype,
    /// Si true, `k_*` guarda el vector latente MLA (`c_kv`) por token.
    pub mla_latent: bool,
    /// f16 packed, o vacío si I8.
    pub k_f16: Vec<u16>,
    pub v_f16: Vec<u16>,
    pub k_i8: Vec<i8>,
    pub v_i8: Vec<i8>,
    k_f4: Vec<u8>,
    v_f4: Vec<u8>,
    /// Marca un fallo de cuantización; los ejecutores deben abortar el paso.
    pub fp4_error: bool,
    fp4_dim: usize,
    /// Escala por token: valor_real ≈ i8 * scale.
    pub k_scale: Vec<f32>,
    pub v_scale: Vec<f32>,
    /// Masa de atención acumulada (H2O), un f32 por token.
    pub mass: Vec<f32>,
    /// Estado recurrente GDN: `[n_v_heads][d][d]`.
    pub gdn_s: Vec<f32>,
    /// Historial causal conv1d: `[(kernel-1) * conv_dim]`.
    pub gdn_conv: Vec<f32>,
    /// Filas expulsadas por delante (ventana deslizante de las capas locales de Gemma). Las filas
    /// guardadas son las posiciones absolutas `dropped..dropped + tokens(kv_dim)`.
    pub dropped: usize,
    /// El KV de esta capa vive en la GPU (G9): las filas guardadas aquí están vacías y `gpu_pos` cuenta las
    /// posiciones absolutas que tiene el dispositivo.
    pub en_gpu: bool,
    pub gpu_pos: usize,
    /// Filas del principio de este KV que el despacho de GPU ya tiene espejadas y siguen siendo válidas (atención del prefill por bloques):
    /// recortar, reiniciar o expulsar filas la baja; el despacho sube lo que falte y la sube.
    pub gpu_kv_filas: usize,
    /// Copia del estado GDN en la GPU (decode con la recurrencia residente).
    pub gdn_gpu: GdnGpu,
}

/// Dónde está la versión buena de `gdn_s`. Con `activo` la tiene el despacho de GPU, bajo `id`, y la de la CPU
/// puede estar atrasada: quien lea o escriba `gdn_s` la trae antes (`Runtime::traer_gdn`). Al acabar cada
/// generación vuelve a la CPU, así que fuera de una generación `gdn_s` siempre es la buena.
#[derive(Clone, Copy, Default, Debug)]
pub struct GdnGpu {
    pub id: u64,
    pub activo: bool,
}

impl GdnGpu {
    /// Un identificador que no comparte ningún otro estado de este proceso (el despacho guarda un búfer por id).
    pub fn asegurar_id(&mut self) -> u64 {
        static SIGUIENTE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
        if self.id == 0 {
            self.id = SIGUIENTE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        self.id
    }
}

impl LayerKv {
    pub fn new() -> Self {
        Self::with_capacity_dtype(0, 0, KvDtype::F16)
    }

    pub fn with_capacity(tokens: usize, kv_dim: usize) -> Self {
        Self::with_capacity_dtype(tokens, kv_dim, KvDtype::F16)
    }

    pub fn with_capacity_dtype(tokens: usize, kv_dim: usize, dtype: KvDtype) -> Self {
        let n = tokens.saturating_mul(kv_dim);
        match dtype {
            KvDtype::F16 => Self {
                dtype,
                mla_latent: false,
                k_f16: Vec::with_capacity(n),
                v_f16: Vec::with_capacity(n),
                k_i8: Vec::new(),
                v_i8: Vec::new(),
                k_f4: Vec::new(), v_f4: Vec::new(), fp4_error: false, fp4_dim: 0,
                k_scale: Vec::new(),
                v_scale: Vec::new(),
                mass: Vec::with_capacity(tokens),
                gdn_s: Vec::new(),
                gdn_conv: Vec::new(),
                dropped: 0,
                en_gpu: false,
                gpu_pos: 0,
                gpu_kv_filas: 0,
                gdn_gpu: GdnGpu::default(),
            },
            KvDtype::I8 => Self {
                dtype,
                mla_latent: false,
                k_f16: Vec::new(),
                v_f16: Vec::new(),
                k_i8: Vec::with_capacity(n),
                v_i8: Vec::with_capacity(n),
                k_f4: Vec::new(), v_f4: Vec::new(), fp4_error: false, fp4_dim: 0,
                k_scale: Vec::with_capacity(tokens),
                v_scale: Vec::with_capacity(tokens),
                mass: Vec::with_capacity(tokens),
                gdn_s: Vec::new(),
                gdn_conv: Vec::new(),
                dropped: 0,
                en_gpu: false,
                gpu_pos: 0,
                gpu_kv_filas: 0,
                gdn_gpu: GdnGpu::default(),
            },
            KvDtype::F4 => Self {
                dtype, mla_latent: false, k_f16: Vec::new(), v_f16: Vec::new(),
                k_i8: Vec::new(), v_i8: Vec::new(), k_f4: Vec::new(), v_f4: Vec::new(),
                fp4_error: false, fp4_dim: 0, k_scale: Vec::new(), v_scale: Vec::new(),
                mass: Vec::with_capacity(tokens), gdn_s: Vec::new(), gdn_conv: Vec::new(),
                dropped: 0, en_gpu: false, gpu_pos: 0, gpu_kv_filas: 0, gdn_gpu: GdnGpu::default(),
            },
        }
    }

    /// Cache MLA: un vector latente `c_kv` por token (sin materializar K/V).
    pub fn with_capacity_mla(tokens: usize, kv_rank: usize) -> Self {
        let mut kv = Self::with_capacity_dtype(tokens, kv_rank, KvDtype::F16);
        kv.mla_latent = true;
        kv
    }

    pub fn with_capacity_mla_dtype(tokens: usize, kv_rank: usize, dtype: KvDtype) -> Self {
        let mut kv = Self::with_capacity_dtype(tokens, kv_rank, dtype);
        kv.mla_latent = true;
        kv
    }

    pub fn reset(&mut self) {
        self.k_f16.clear();
        self.v_f16.clear();
        self.k_i8.clear();
        self.v_i8.clear();
        self.k_f4.clear();
        self.v_f4.clear();
        self.fp4_error = false;
        self.fp4_dim = 0;
        self.k_scale.clear();
        self.v_scale.clear();
        self.mass.clear();
        self.gdn_s.fill(0.0);
        self.gdn_conv.fill(0.0);
        self.gdn_gpu.activo = false;
        self.dropped = 0;
        self.en_gpu = false;
        self.gpu_pos = 0;
        self.gpu_kv_filas = 0;
    }

    /// Posiciones absolutas cubiertas (expulsadas + guardadas).
    pub fn posiciones(&self, kv_dim: usize) -> usize {
        if self.en_gpu {
            return self.gpu_pos;
        }
        self.dropped + self.tokens(kv_dim)
    }

    /// Expulsa las `filas` más antiguas (KV f16 o F4). Es la ventana deslizante **real** de una capa local:
    /// RoPE ya se aplicó a K al guardarlo, así que las filas que quedan no cambian.
    pub fn expulsar_delante(&mut self, filas: usize, kv_dim: usize) {
        if filas == 0 {
            return;
        }
        if self.dtype == KvDtype::F4 {
            let filas = filas.min(self.tokens(kv_dim));
            let stride = crate::kv_fp4::bytes_para(kv_dim).unwrap_or(0);
            self.k_f4.drain(..filas * stride);
            if !self.mla_latent { self.v_f4.drain(..filas * stride); }
            self.mass.drain(..filas);
            self.dropped += filas;
            self.gpu_kv_filas = 0;
            return;
        }
        if self.dtype != KvDtype::F16 { return; }
        let n = (filas * kv_dim).min(self.k_f16.len());
        self.k_f16.drain(..n);
        self.v_f16.drain(..n);
        let filas = n / kv_dim.max(1);
        let m = filas.min(self.mass.len());
        self.mass.drain(..m);
        self.dropped += filas;
        self.gpu_kv_filas = 0;
    }

    /// Reserva (y pone a cero) el estado GDN si el tamaño no coincide.
    /// Se queda con los primeros `tokens` tokens (T22: reutilizar el prefijo de
    /// la petición anterior). `kv_dim` es el ancho de K/V por token; no vale
    /// para MLA ni GDN, cuyo estado no se puede recortar.
    pub fn truncate_tokens(&mut self, tokens: usize, kv_dim: usize) {
        if self.en_gpu {
            // El dispositivo rebobina solo cuando la siguiente llamada trae una `pos0` menor.
            self.gpu_pos = tokens;
            return;
        }
        // `tokens` es una posición absoluta: con filas expulsadas se guardan `tokens - dropped`.
        let tokens = tokens.saturating_sub(self.dropped);
        let n = tokens.saturating_mul(kv_dim);
        self.k_f16.truncate(n);
        self.v_f16.truncate(n);
        self.k_i8.truncate(n);
        self.v_i8.truncate(n);
        if self.dtype == KvDtype::F4 {
            let stride = crate::kv_fp4::bytes_para(kv_dim).unwrap_or(0);
            self.k_f4.truncate(tokens.saturating_mul(stride));
            self.v_f4.truncate(tokens.saturating_mul(stride));
        }
        self.k_scale.truncate(tokens);
        self.v_scale.truncate(tokens);
        self.mass.truncate(tokens);
        self.gpu_kv_filas = self.gpu_kv_filas.min(tokens + self.dropped);
    }

    pub fn ensure_gdn(&mut self, n_v_heads: usize, head_dim: usize, conv_len: usize) {
        let s_len = n_v_heads.saturating_mul(head_dim).saturating_mul(head_dim);
        if self.gdn_s.len() != s_len {
            self.gdn_s.clear();
            self.gdn_s.resize(s_len, 0.0);
            self.gdn_gpu.activo = false;
        }
        if self.gdn_conv.len() != conv_len {
            self.gdn_conv.clear();
            self.gdn_conv.resize(conv_len, 0.0);
        }
    }

    pub fn tokens(&self, kv_dim: usize) -> usize {
        if kv_dim == 0 {
            return 0;
        }
        match self.dtype {
            KvDtype::F16 => self.k_f16.len() / kv_dim,
            KvDtype::I8 => self.k_scale.len(),
            KvDtype::F4 => self.mass.len(),
        }
    }

    /// Bytes usados por K/V, sin incluir capacidad reservada ni masa H2O.
    pub fn bytes_kv(&self) -> usize {
        self.k_f16.len() * 2 + self.v_f16.len() * 2 + self.k_i8.len() + self.v_i8.len()
            + self.k_f4.len() + self.v_f4.len() + (self.k_scale.len() + self.v_scale.len()) * 4
    }

    fn quantize_token(x: &[f32]) -> (Vec<i8>, f32) {
        let mut max_abs = 0.0f32;
        for &v in x {
            let a = libm::fabsf(v);
            if a > max_abs {
                max_abs = a;
            }
        }
        let scale = if max_abs > 0.0 { max_abs / 127.0 } else { 1.0 };
        let inv = 1.0 / scale;
        let mut out = Vec::with_capacity(x.len());
        for &v in x {
            let q = libm::roundf(v * inv).clamp(-127.0, 127.0) as i8;
            out.push(q);
        }
        (out, scale)
    }

    pub fn append(&mut self, k: &[f32], v: &[f32]) {
        if self.mla_latent {
            self.append_mla_latent(k);
            return;
        }
        match self.dtype {
            KvDtype::F16 => {
                self.k_f16.extend(k.iter().map(|&x| f32_to_f16(x)));
                self.v_f16.extend(v.iter().map(|&x| f32_to_f16(x)));
            }
            KvDtype::I8 => {
                let (kq, ks) = Self::quantize_token(k);
                let (vq, vs) = Self::quantize_token(v);
                self.k_i8.extend_from_slice(&kq);
                self.v_i8.extend_from_slice(&vq);
                self.k_scale.push(ks);
                self.v_scale.push(vs);
            }
            KvDtype::F4 => {
                if k.is_empty() || k.len() != v.len() || (self.fp4_dim != 0 && self.fp4_dim != k.len()) {
                    self.fp4_error = true; return;
                }
                let (Ok(kq), Ok(vq)) = (crate::kv_fp4::codificar(k), crate::kv_fp4::codificar(v)) else {
                    self.fp4_error = true;
                    return;
                };
                self.k_f4.extend_from_slice(&kq);
                self.v_f4.extend_from_slice(&vq);
                self.fp4_dim = k.len();
            }
        }
        self.mass.push(0.0);
    }

    /// Append del vector latente MLA (`c_kv`); ignora `v`.
    pub fn append_mla_latent(&mut self, c_kv: &[f32]) {
        debug_assert!(self.mla_latent);
        match self.dtype {
            KvDtype::F16 => {
                self.k_f16.extend(c_kv.iter().map(|&x| f32_to_f16(x)));
            }
            KvDtype::I8 => {
                let (kq, ks) = Self::quantize_token(c_kv);
                self.k_i8.extend_from_slice(&kq);
                self.k_scale.push(ks);
            }
            KvDtype::F4 if c_kv.is_empty() || (self.fp4_dim != 0 && self.fp4_dim != c_kv.len()) => {
                self.fp4_error = true; return;
            }
            KvDtype::F4 => match crate::kv_fp4::codificar(c_kv) {
                Ok(kq) => { self.k_f4.extend_from_slice(&kq); self.fp4_dim = c_kv.len(); }
                Err(_) => { self.fp4_error = true; return; }
            },
        }
        self.mass.push(0.0);
    }

    /// Lee `c_kv` del token `t` (modo MLA).
    pub fn load_latent_token(&self, t: usize, kv_rank: usize, out: &mut [f32]) {
        if !self.mla_latent || out.len() < kv_rank {
            return;
        }
        let base = t * kv_rank;
        match self.dtype {
            KvDtype::F16 => {
                for d in 0..kv_rank {
                    out[d] = f16_to_f32(self.k_f16[base + d]);
                }
            }
            KvDtype::I8 => {
                let s = self.k_scale[t];
                for d in 0..kv_rank {
                    out[d] = self.k_i8[base + d] as f32 * s;
                }
            }
            KvDtype::F4 => {
                let stride = crate::kv_fp4::bytes_para(kv_rank).unwrap_or(0);
                crate::kv_fp4::decodificar(&self.k_f4[t * stride..(t + 1) * stride], &mut out[..kv_rank]).expect("KV FP4 válido");
            }
        }
    }

    /// Añade `n` filas ya en f16 (KV f16 sin MLA): lo que devuelve un despacho que calculó el bloque en el dispositivo.
    pub fn append_filas_f16(&mut self, k: &[u16], v: &[u16], n: usize) {
        debug_assert!(self.dtype == KvDtype::F16 && !self.mla_latent);
        self.k_f16.extend_from_slice(k);
        self.v_f16.extend_from_slice(v);
        self.mass.resize(self.mass.len() + n, 0.0);
    }

    /// Compat: append desde f32 (antes `append_f16`).
    pub fn append_f16(&mut self, k: &[f32], v: &[f32]) {
        self.append(k, v);
    }

    /// Acumula masa de atención (softmax) sobre las posiciones atendidas.
    pub fn accumulate_mass(&mut self, scores: &[f32]) {
        let n = self.mass.len().min(scores.len());
        for i in 0..n {
            self.mass[i] += scores[i];
        }
    }

    /// StreamingLLM FIFO: sink + recientes.
    pub fn slide_window(&mut self, keep: usize, sink: usize, kv_dim: usize) {
        self.slide_window_h2o(keep, sink, keep.saturating_sub(sink) / 2, kv_dim, false);
    }

    /// H2O + StreamingLLM: sink + top-(keep-sink-recent) por masa + recientes.
    /// Si `use_h2o` es false, equivale a FIFO StreamingLLM.
    pub fn slide_window_h2o(
        &mut self,
        keep: usize,
        sink: usize,
        recent: usize,
        kv_dim: usize,
        use_h2o: bool,
    ) {
        let n = self.tokens(kv_dim);
        if n <= keep || keep == 0 || kv_dim == 0 {
            return;
        }
        let sink = sink.min(keep);
        let recent = recent.min(keep.saturating_sub(sink));
        let mid_budget = keep.saturating_sub(sink).saturating_sub(recent);

        let mut keep_idx: Vec<usize> = Vec::with_capacity(keep);
        for i in 0..sink.min(n) {
            keep_idx.push(i);
        }
        let recent_start = n.saturating_sub(recent);
        if use_h2o && mid_budget > 0 && recent_start > sink {
            // Candidatos en (sink .. recent_start): los de mayor masa.
            let mut cands: Vec<(usize, f32)> = (sink..recent_start)
                .map(|i| (i, self.mass.get(i).copied().unwrap_or(0.0)))
                .collect();
            cands.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(core::cmp::Ordering::Equal));
            for (i, _) in cands.into_iter().take(mid_budget) {
                keep_idx.push(i);
            }
        } else {
            // FIFO: el "medio" son los tokens justo antes de recent.
            let drop = n - keep;
            let start_recent = sink + drop;
            for i in sink..start_recent.min(n) {
                // no añadir medio en FIFO puro
                let _ = i;
            }
            // En FIFO, keep = sink + [start_recent..n]
            keep_idx.clear();
            for i in 0..sink.min(n) {
                keep_idx.push(i);
            }
            let start_recent = sink + (n - keep);
            for i in start_recent..n {
                keep_idx.push(i);
            }
            self.repack_indices(&keep_idx, kv_dim);
            return;
        }
        for i in recent_start..n {
            if !keep_idx.contains(&i) {
                keep_idx.push(i);
            }
        }
        keep_idx.sort_unstable();
        keep_idx.dedup();
        if keep_idx.len() > keep {
            keep_idx.truncate(keep);
        }
        self.repack_indices(&keep_idx, kv_dim);
    }

    fn repack_indices(&mut self, idx: &[usize], kv_dim: usize) {
        match self.dtype {
            KvDtype::F16 => {
                let mut nk = Vec::with_capacity(idx.len() * kv_dim);
                let mut nv = Vec::with_capacity(idx.len() * kv_dim);
                let mut nm = Vec::with_capacity(idx.len());
                for &t in idx {
                    let off = t * kv_dim;
                    nk.extend_from_slice(&self.k_f16[off..off + kv_dim]);
                    if !self.mla_latent {
                        nv.extend_from_slice(&self.v_f16[off..off + kv_dim]);
                    }
                    nm.push(self.mass.get(t).copied().unwrap_or(0.0));
                }
                self.k_f16 = nk;
                if !self.mla_latent {
                    self.v_f16 = nv;
                }
                self.mass = nm;
            }
            KvDtype::I8 => {
                let mut nk = Vec::with_capacity(idx.len() * kv_dim);
                let mut nv = Vec::with_capacity(idx.len() * kv_dim);
                let mut nks = Vec::with_capacity(idx.len());
                let mut nvs = Vec::with_capacity(idx.len());
                let mut nm = Vec::with_capacity(idx.len());
                for &t in idx {
                    let off = t * kv_dim;
                    nk.extend_from_slice(&self.k_i8[off..off + kv_dim]);
                    if !self.mla_latent {
                        nv.extend_from_slice(&self.v_i8[off..off + kv_dim]);
                        nvs.push(self.v_scale[t]);
                    }
                    nks.push(self.k_scale[t]);
                    nm.push(self.mass.get(t).copied().unwrap_or(0.0));
                }
                self.k_i8 = nk;
                if !self.mla_latent {
                    self.v_i8 = nv;
                    self.v_scale = nvs;
                }
                self.k_scale = nks;
                self.mass = nm;
            }
            KvDtype::F4 => {
                let stride = crate::kv_fp4::bytes_para(kv_dim).unwrap_or(0);
                let mut nk = Vec::with_capacity(idx.len() * stride);
                let mut nv = Vec::with_capacity(idx.len() * stride);
                let mut nm = Vec::with_capacity(idx.len());
                for &t in idx {
                    let off = t * stride;
                    nk.extend_from_slice(&self.k_f4[off..off + stride]);
                    if !self.mla_latent { nv.extend_from_slice(&self.v_f4[off..off + stride]); }
                    nm.push(self.mass.get(t).copied().unwrap_or(0.0));
                }
                self.k_f4 = nk;
                self.v_f4 = nv;
                self.mass = nm;
            }
        }
    }

    /// Dequantiza token `t` cabeza `kv_head` a `out` (head_dim).
    pub fn load_k_head(&self, t: usize, kv_head: usize, head_dim: usize, kv_dim: usize, out: &mut [f32]) {
        let base = t * kv_dim + kv_head * head_dim;
        match self.dtype {
            KvDtype::F16 => {
                for d in 0..head_dim {
                    out[d] = f16_to_f32(self.k_f16[base + d]);
                }
            }
            KvDtype::I8 => {
                let s = self.k_scale[t];
                for d in 0..head_dim {
                    out[d] = self.k_i8[base + d] as f32 * s;
                }
            }
            KvDtype::F4 => {
                let stride = crate::kv_fp4::bytes_para(kv_dim).unwrap_or(0);
                crate::kv_fp4::decodificar_rango(&self.k_f4[t * stride..(t + 1) * stride], kv_dim,
                    kv_head * head_dim, &mut out[..head_dim]).expect("KV FP4 válido");
            }
        }
    }

    pub fn load_v_head(&self, t: usize, kv_head: usize, head_dim: usize, kv_dim: usize, out: &mut [f32]) {
        let base = t * kv_dim + kv_head * head_dim;
        match self.dtype {
            KvDtype::F16 => {
                for d in 0..head_dim {
                    out[d] = f16_to_f32(self.v_f16[base + d]);
                }
            }
            KvDtype::I8 => {
                let s = self.v_scale[t];
                for d in 0..head_dim {
                    out[d] = self.v_i8[base + d] as f32 * s;
                }
            }
            KvDtype::F4 => {
                let stride = crate::kv_fp4::bytes_para(kv_dim).unwrap_or(0);
                crate::kv_fp4::decodificar_rango(&self.v_f4[t * stride..(t + 1) * stride], kv_dim,
                    kv_head * head_dim, &mut out[..head_dim]).expect("KV FP4 válido");
            }
        }
    }
}

/// Compat: tests antiguos usan `.k` / `.v` f16.
impl LayerKv {
    pub fn k_f16_slice(&self) -> &[u16] {
        &self.k_f16
    }
    pub fn v_f16_slice(&self) -> &[u16] {
        &self.v_f16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int8_roundtrip_reasonable() {
        let mut kv = LayerKv::with_capacity_dtype(4, 4, KvDtype::I8);
        let k = [1.0f32, -0.5, 0.25, 0.0];
        let v = [0.1f32, 0.2, 0.3, 0.4];
        kv.append(&k, &v);
        let mut out = [0.0f32; 4];
        kv.load_k_head(0, 0, 4, 4, &mut out);
        for i in 0..4 {
            assert!((out[i] - k[i]).abs() < 0.02, "{} vs {}", out[i], k[i]);
        }
    }

    #[test]
    fn h2o_keeps_heavy_hitters() {
        let mut kv = LayerKv::with_capacity_dtype(10, 2, KvDtype::F16);
        for t in 0..10 {
            let k = [t as f32, 0.0];
            let v = [0.0f32, t as f32];
            kv.append(&k, &v);
        }
        // Masa alta en token 3
        kv.mass = vec![0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        kv.slide_window_h2o(5, 1, 2, 2, true);
        assert_eq!(kv.tokens(2), 5);
        // Debe incluir sink(0), heavy(3), y recientes (8,9) + otro
        let mut heads = Vec::new();
        let mut tmp = [0.0f32; 2];
        for t in 0..kv.tokens(2) {
            kv.load_k_head(t, 0, 2, 2, &mut tmp);
            heads.push(tmp[0] as u32);
        }
        assert!(heads.contains(&0));
        assert!(heads.contains(&3));
        assert!(heads.contains(&9));
    }

    #[test]
    fn fp4_filas_recorte_y_expulsion_conservan_el_orden() {
        let mut kv = LayerKv::with_capacity_dtype(8, 33, KvDtype::F4);
        for t in 0..8 {
            let mut k = [0.0; 33];
            k[0] = (t + 1) as f32 * 6.0;
            k[32] = (t + 1) as f32 * 0.006;
            kv.append(&k, &k);
        }
        assert!(!kv.fp4_error);
        assert_eq!(kv.tokens(33), 8);
        kv.expulsar_delante(3, 33);
        assert_eq!(kv.dropped, 3);
        assert_eq!(kv.posiciones(33), 8);
        kv.truncate_tokens(6, 33);
        assert_eq!(kv.tokens(33), 3);
        let mut head = [0.0; 1];
        kv.load_k_head(0, 0, 1, 33, &mut head);
        assert!((head[0] - 24.0).abs() < 1e-5);
        kv.load_v_head(2, 32, 1, 33, &mut head);
        assert!((head[0] - 0.036).abs() < 1e-5);
        kv.slide_window_h2o(2, 0, 1, 33, false);
        assert_eq!(kv.tokens(33), 2);
        kv.load_k_head(0, 0, 1, 33, &mut head);
        assert!((head[0] - 30.0).abs() < 1e-5);
    }

    #[test]
    fn fp4_rechaza_entrada_no_finita_sin_anadir_fila() {
        let mut kv = LayerKv::with_capacity_dtype(2, 2, KvDtype::F4);
        kv.append(&[1.0, 0.0], &[1.0, 0.0]);
        kv.append(&[2.0, f32::NAN], &[1.0, 0.0]);
        assert!(kv.fp4_error);
        assert_eq!(kv.tokens(2), 1);
        kv.reset();
        assert!(!kv.fp4_error);
        assert_eq!(kv.tokens(2), 0);
    }
}
