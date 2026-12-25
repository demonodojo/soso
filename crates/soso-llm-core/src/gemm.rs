//! Kernels de matvec: escalares (referencia, cualquier target) y AVX2+FMA
//! (userspace de soso y hosts con `-C target-cpu=native`). El dispatch es en
//! compilación por `target_feature`; los tests host comparan ambos caminos
//! con detección en runtime.

extern crate alloc;

use alloc::vec::Vec;

#[inline]
fn q8k_scratch(len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    v.resize(len, 0);
    v
}

/// ¿El binario está compilado con AVX2+FMA?
const AVX2: bool = cfg!(all(
    target_arch = "x86_64",
    target_feature = "avx2",
    target_feature = "fma"
));

/// Matvec Q4_K vía producto entero × Q8_K (llama.cpp). Implementado en [`crate::q8k`];
/// desactivado en producción hasta superar ~1,8× frente al lote f32 (`examples/bench_matvec`
/// midió ~1,0× en la FFN sintética del 7B, 2026-10-11).
const Q4_Q8K_EN_PRODUCCION: bool = false;

/// Matvec Q4_K vía producto entero × Q8_K. En tests se deja el camino f32 bit a bit (T82).
pub fn q4_matvec_via_q8k() -> bool {
    AVX2 && Q4_Q8K_EN_PRODUCCION && !cfg!(test)
}

pub fn matvec_f32(matrix: &[f32], rows: usize, cols: usize, x: &[f32], out: &mut [f32]) {
    assert_eq!(matrix.len(), rows * cols);
    assert_eq!(x.len(), cols);
    assert_eq!(out.len(), rows);
    if AVX2 {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            return avx2::matvec_f32(matrix, rows, cols, x, out);
        }
    }
    matvec_f32_scalar(matrix, rows, cols, x, out)
}

pub fn matvec_f32_scalar(matrix: &[f32], rows: usize, cols: usize, x: &[f32], out: &mut [f32]) {
    for r in 0..rows {
        let mut acc = 0.0f32;
        let row = &matrix[r * cols..(r + 1) * cols];
        for c in 0..cols {
            acc += row[c] * x[c];
        }
        out[r] = acc;
    }
}

pub fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

pub fn softmax_inplace(x: &mut [f32]) {
    let max = x.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut sum = 0.0f32;
    for v in x.iter_mut() {
        *v = libm::expf(*v - max);
        sum += *v;
    }
    if sum > 0.0 {
        for v in x.iter_mut() {
            *v /= sum;
        }
    }
}

/// Softmax seguido de top-k; devuelve `(índice, peso)` ordenados por peso desc.
pub fn topk_softmax(logits: &mut [f32], k: usize) -> alloc::vec::Vec<(usize, f32)> {
    use alloc::vec::Vec;
    softmax_inplace(logits);
    let mut ranked: Vec<(usize, f32)> = logits.iter().copied().enumerate().collect();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(core::cmp::Ordering::Equal));
    ranked.truncate(k.min(ranked.len()));
    // Renormalizar pesos del top-k (Mixtral).
    let sum: f32 = ranked.iter().map(|(_, w)| *w).sum();
    if sum > 0.0 {
        for (_, w) in &mut ranked {
            *w /= sum;
        }
    }
    ranked
}

pub fn rmsnorm(x: &mut [f32], weight: &[f32], eps: f32) {
    let n = x.len() as f32;
    let var = x.iter().map(|v| v * v).sum::<f32>() / n;
    let scale = 1.0 / libm::sqrtf(var + eps);
    for (xi, w) in x.iter_mut().zip(weight) {
        *xi = *xi * scale * w;
    }
}

/// LayerNorm (Whisper): gamma y beta.
pub fn layernorm(x: &mut [f32], gamma: &[f32], beta: &[f32], eps: f32) {
    let n = x.len() as f32;
    let mean = x.iter().sum::<f32>() / n;
    let var = x.iter().map(|v| {
        let d = v - mean;
        d * d
    }).sum::<f32>() / n;
    let inv = 1.0 / libm::sqrtf(var + eps);
    for (xi, (g, b)) in x.iter_mut().zip(gamma.iter().zip(beta)) {
        *xi = (*xi - mean) * inv * g + b;
    }
}

/// GELU aproximado (tanh).
pub fn gelu(x: f32) -> f32 {
    0.5 * x * (1.0 + libm::tanhf(0.7978845608 * (x + 0.044715 * x * x * x)))
}

pub fn gelu_inplace(x: &mut [f32]) {
    for v in x.iter_mut() {
        *v = gelu(*v);
    }
}

/// matvec con bias: out = W @ x + b.
pub fn matvec_bias_f32(matrix: &[f32], rows: usize, cols: usize, x: &[f32], bias: &[f32], out: &mut [f32]) {
    matvec_f32(matrix, rows, cols, x, out);
    for (o, b) in out.iter_mut().zip(bias) {
        *o += b;
    }
}

/// C = A @ B; A [m×k], B [k×n], C [m×n] row-major.
pub fn matmul_f32(a: &[f32], m: usize, k: usize, b: &[f32], n: usize, c: &mut [f32]) {
    assert_eq!(a.len(), m * k);
    assert_eq!(b.len(), k * n);
    assert_eq!(c.len(), m * n);
    if AVX2 {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            return avx2::matmul_f32(a, m, k, b, n, c);
        }
    }
    matmul_f32_scalar(a, m, k, b, n, c);
}

pub fn matmul_f32_scalar(a: &[f32], m: usize, k: usize, b: &[f32], n: usize, c: &mut [f32]) {
    c.fill(0.0);
    for i in 0..m {
        for p in 0..k {
            let av = a[i * k + p];
            let row_b = &b[p * n..(p + 1) * n];
            let row_c = &mut c[i * n..(i + 1) * n];
            for j in 0..n {
                row_c[j] += av * row_b[j];
            }
        }
    }
}

/// Y[n×rows] = X[n×cols] · W[rows×cols]^T (W row-major).
pub fn matmul_xwt_f32(w: &[f32], x: &[f32], rows: usize, cols: usize, n: usize, y: &mut [f32]) {
    assert_eq!(w.len(), rows * cols);
    assert_eq!(x.len(), cols * n);
    assert_eq!(y.len(), rows * n);
    for i in 0..n {
        matvec_f32(w, rows, cols, &x[i * cols..(i + 1) * cols], &mut y[i * rows..(i + 1) * rows]);
    }
}

/// Conv1d: entrada [in_ch, in_len], pesos [out_ch, in_ch, k], salida [out_ch, out_len].
/// `padding` añade ceros a izquierda/derecha antes de convolucionar.
pub fn conv1d_f32(
    input: &[f32],
    in_ch: usize,
    in_len: usize,
    weight: &[f32],
    out_ch: usize,
    k: usize,
    stride: usize,
    padding: usize,
    out: &mut [f32],
) {
    let out_len = (in_len + 2 * padding - k) / stride + 1;
    assert_eq!(input.len(), in_ch * in_len);
    assert_eq!(weight.len(), out_ch * in_ch * k);
    assert_eq!(out.len(), out_ch * out_len);
    out.fill(0.0);
    for oc in 0..out_ch {
        for ol in 0..out_len {
            let in_start = ol * stride;
            let mut acc = 0.0f32;
            for ic in 0..in_ch {
                for ki in 0..k {
                    let il = in_start as isize + ki as isize - padding as isize;
                    if il >= 0 && (il as usize) < in_len {
                        let inp = input[ic * in_len + il as usize];
                        let w = weight[oc * in_ch * k + ic * k + ki];
                        acc += inp * w;
                    }
                }
            }
            out[oc * out_len + ol] = acc;
        }
    }
}

pub fn silu(x: f32) -> f32 {
    x / (1.0 + libm::expf(-x))
}

/// SwiGLU in-place: `up[i] = silu(gate[i]) * up[i]`.
pub fn swiglu_inplace(up: &mut [f32], gate: &[f32]) {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2", target_feature = "fma"))]
    {
        unsafe { crate::simd_math::avx::swiglu(up, gate) };
        return;
    }
    #[allow(unreachable_code)]
    let n = up.len().min(gate.len());
    for i in 0..n {
        up[i] = silu(gate[i]) * up[i];
    }
}

/// SiLU unario in-place (FFN sin gate).
pub fn silu_inplace(x: &mut [f32]) {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2", target_feature = "fma"))]
    {
        unsafe { crate::simd_math::avx::silu_slice(x) };
        return;
    }
    #[allow(unreachable_code)]
    for v in x.iter_mut() {
        *v = silu(*v);
    }
}

#[cfg(test)]
mod residual_tests {
    use super::*;

    #[test]
    fn add_f32_matches_scalar() {
        let a = [1.0f32, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0];
        let b = [0.5f32; 9];
        let mut dst = [0.0f32; 9];
        add_f32(&a, &b, &mut dst);
        for i in 0..9 {
            assert!((dst[i] - (a[i] + b[i])).abs() < 1e-6);
        }
    }

    #[test]
    fn add_assign_matches() {
        let mut dst = [1.0f32, 2.0, 3.0];
        add_assign_f32(&mut dst, &[10.0, 20.0, 30.0]);
        assert_eq!(dst, [11.0, 22.0, 33.0]);
    }
}

/// `dst[i] = a[i] + b[i]` (residual de atención).
pub fn add_f32(a: &[f32], b: &[f32], dst: &mut [f32]) {
    let n = a.len().min(b.len()).min(dst.len());
    if AVX2 {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            return avx2::add_f32(a, b, dst, n);
        }
    }
    for i in 0..n {
        dst[i] = a[i] + b[i];
    }
}

/// `dst[i] += src[i]` (residual de FFN).
pub fn add_assign_f32(dst: &mut [f32], src: &[f32]) {
    let n = dst.len().min(src.len());
    if AVX2 {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            return avx2::add_assign_f32(dst, src, n);
        }
    }
    for i in 0..n {
        dst[i] += src[i];
    }
}

/// matvec fusionado sobre pesos Q8_0 on-disk (bloques de escala f32 + 32 i8):
/// descuantiza en registros dentro del bucle, sin buffer f32 intermedio.
/// `cols` debe ser múltiplo del bloque (32).
pub fn matvec_q8_0(bytes: &[u8], rows: usize, cols: usize, x: &[f32], out: &mut [f32]) -> Result<(), ()> {
    use sosomodel::layout::{Q8_0_BLOCK_BYTES, Q8_0_BLOCK_ELEMS};
    if cols % Q8_0_BLOCK_ELEMS != 0 || x.len() != cols || out.len() != rows {
        return Err(());
    }
    let row_bytes = (cols / Q8_0_BLOCK_ELEMS) * Q8_0_BLOCK_BYTES;
    if bytes.len() != rows * row_bytes {
        return Err(());
    }
    if AVX2 {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            avx2::matvec_q8_0(bytes, rows, cols, x, out);
            return Ok(());
        }
    }
    matvec_q8_0_scalar(bytes, rows, cols, x, out);
    Ok(())
}

pub fn matvec_q8_0_scalar(bytes: &[u8], _rows: usize, cols: usize, x: &[f32], out: &mut [f32]) {
    use sosomodel::layout::{Q8_0_BLOCK_BYTES, Q8_0_BLOCK_ELEMS};
    let row_bytes = (cols / Q8_0_BLOCK_ELEMS) * Q8_0_BLOCK_BYTES;
    for (r, o) in out.iter_mut().enumerate() {
        let row = &bytes[r * row_bytes..(r + 1) * row_bytes];
        let mut acc = 0.0f32;
        for (b, chunk) in row.chunks_exact(Q8_0_BLOCK_BYTES).enumerate() {
            let scale = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let xb = &x[b * Q8_0_BLOCK_ELEMS..(b + 1) * Q8_0_BLOCK_ELEMS];
            let mut s = 0.0f32;
            for (q, xv) in chunk[4..].iter().zip(xb) {
                s += (*q as i8) as f32 * xv;
            }
            acc += scale * s;
        }
        *o = acc;
    }
}

static IQ_Q8K: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

/// Activa o desactiva el producto entero × Q8_K de los i-quants (diagnóstico: `false` = descuantizar a f32).
pub fn iq_q8k_activar(on: bool) {
    IQ_Q8K.store(on, core::sync::atomic::Ordering::Relaxed);
}

/// IQ3_XXS/IQ2_S/IQ4_XS por producto entero × Q8_K, como llama.cpp. En tests se deja el camino f32.
pub fn iq_via_q8k() -> bool {
    IQ_Q8K.load(core::sync::atomic::Ordering::Relaxed) && !cfg!(test)
}

/// matvec escalar sobre pesos K-quant/i-quant de `sosomodel::iq` (descuantiza fila a fila).
pub fn matvec_iq(dtype: u8, bytes: &[u8], rows: usize, cols: usize, x: &[f32], out: &mut [f32]) -> Result<(), ()> {
    if iq_via_q8k() && cols % 256 == 0 {
        if let Some(ggml) = sosomodel::layout::ggml_de_dtype_iq(dtype).filter(|&g| crate::iq_dot::soporta(g)) {
            let row_bytes = sosomodel::dequant::row_bytes(dtype, cols).ok_or(())?;
            if x.len() != cols || out.len() != rows || bytes.len() != rows * row_bytes {
                return Err(());
            }
            let mut buf = q8k_scratch(crate::q8k::q8k_buffer_len(1, cols));
            crate::q8k::quantize_row_q8_k(x, &mut buf);
            return crate::iq_dot::matvec_q8k(ggml, bytes, rows, cols, &buf, 1, out, rows);
        }
    }
    let row_bytes = sosomodel::dequant::row_bytes(dtype, cols).ok_or(())?;
    if x.len() != cols || out.len() != rows || bytes.len() != rows * row_bytes {
        return Err(());
    }
    let mut row_f32 = alloc::vec![0.0f32; cols];
    for (r, o) in out.iter_mut().enumerate() {
        sosomodel::dequant::dequant_iq_range(dtype, &bytes[r * row_bytes..(r + 1) * row_bytes], 0, &mut row_f32)?;
        let mut acc = 0.0f32;
        for (w, &xi) in row_f32.iter().zip(x.iter()) {
            acc += w * xi;
        }
        *o = acc;
    }
    Ok(())
}

/// matvec sobre pesos MXFP4 (bloques de 32 elems / 20 B).
pub fn matvec_mxfp4(bytes: &[u8], rows: usize, cols: usize, x: &[f32], out: &mut [f32]) -> Result<(), ()> {
    use crate::quant::dequant_mxfp4_range;
    use sosomodel::layout::{MXFP4_BLOCK_BYTES, MXFP4_BLOCK_ELEMS};
    if cols % MXFP4_BLOCK_ELEMS != 0 || x.len() != cols || out.len() != rows {
        return Err(());
    }
    let row_bytes = (cols / MXFP4_BLOCK_ELEMS) * MXFP4_BLOCK_BYTES;
    if bytes.len() != rows * row_bytes {
        return Err(());
    }
    let mut row_f32 = alloc::vec![0.0f32; cols];
    for (r, o) in out.iter_mut().enumerate() {
        let row = &bytes[r * row_bytes..(r + 1) * row_bytes];
        dequant_mxfp4_range(row, 0, &mut row_f32).map_err(|_| ())?;
        let mut acc = 0.0f32;
        for (w, &xi) in row_f32.iter().zip(x.iter()) {
            acc += w * xi;
        }
        *o = acc;
    }
    Ok(())
}

/// matvec fusionado sobre pesos Q4_K (superbloques GGML de 256 elems /
/// 144 B). Por sub-bloque: acc += d·sc·Σ(q·x) − dmin·m·Σx, descuantizando
/// en registros. `cols` debe ser múltiplo de 256.
pub fn matvec_q4_k(bytes: &[u8], rows: usize, cols: usize, x: &[f32], out: &mut [f32]) -> Result<(), ()> {
    use sosomodel::layout::{Q4_K_BLOCK_BYTES, Q4_K_BLOCK_ELEMS};
    if cols % Q4_K_BLOCK_ELEMS != 0 || x.len() != cols || out.len() != rows {
        return Err(());
    }
    let row_bytes = (cols / Q4_K_BLOCK_ELEMS) * Q4_K_BLOCK_BYTES;
    if bytes.len() != rows * row_bytes {
        return Err(());
    }
    if q4_matvec_via_q8k() {
        let mut buf = q8k_scratch(crate::q8k::q8k_buffer_len(1, cols));
        return crate::q8k::matvec_q4_k_q8k_batch_strided(
            bytes, rows, cols, x, 1, out, rows, &mut buf,
        );
    }
    if AVX2 {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            avx2::matvec_q4_k(bytes, rows, cols, x, out);
            return Ok(());
        }
    }
    matvec_q4_k_scalar(bytes, rows, cols, x, out);
    Ok(())
}

pub fn matvec_q4_k_scalar(bytes: &[u8], _rows: usize, cols: usize, x: &[f32], out: &mut [f32]) {
    use crate::f16::f16_to_f32;
    use crate::quant::q4k_scale_min;
    use sosomodel::layout::{Q4_K_BLOCK_BYTES, Q4_K_BLOCK_ELEMS};
    let row_bytes = (cols / Q4_K_BLOCK_ELEMS) * Q4_K_BLOCK_BYTES;
    for (r, o) in out.iter_mut().enumerate() {
        let row = &bytes[r * row_bytes..(r + 1) * row_bytes];
        let mut acc = 0.0f32;
        for (b, blk) in row.chunks_exact(Q4_K_BLOCK_BYTES).enumerate() {
            let d = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
            let dmin = f16_to_f32(u16::from_le_bytes([blk[2], blk[3]]));
            let scales = &blk[4..16];
            let qs = &blk[16..144];
            let xb = &x[b * Q4_K_BLOCK_ELEMS..(b + 1) * Q4_K_BLOCK_ELEMS];
            for pair in 0..4 {
                let (sc1, m1) = q4k_scale_min(scales, 2 * pair);
                let (sc2, m2) = q4k_scale_min(scales, 2 * pair + 1);
                let x1 = &xb[pair * 64..pair * 64 + 32];
                let x2 = &xb[pair * 64 + 32..pair * 64 + 64];
                let q = &qs[pair * 32..(pair + 1) * 32];
                let (mut s1, mut sx1, mut s2, mut sx2) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
                for l in 0..32 {
                    s1 += (q[l] & 0x0F) as f32 * x1[l];
                    sx1 += x1[l];
                    s2 += (q[l] >> 4) as f32 * x2[l];
                    sx2 += x2[l];
                }
                acc += d * sc1 as f32 * s1 - dmin * m1 as f32 * sx1;
                acc += d * sc2 as f32 * s2 - dmin * m2 as f32 * sx2;
            }
        }
        *o = acc;
    }
}

// ----------------------------------------------------------------------------
// Matvec por lotes (T82): `n` vectores contra la misma matriz.
//
// El matvec de un solo vector está limitado por la latencia de la FMA (un único
// acumulador por fila), no por la memoria: leer cada fila una vez para varios
// vectores no ayuda por sí solo. Con `n` acumuladores independientes las FMA se
// solapan y la dequantización de cada bloque se hace una sola vez.
//
// **Cada vector sigue exactamente la misma secuencia de operaciones que el kernel
// de un vector**, así que el resultado es idéntico bit a bit (se prueba en `tests`).
// Disposición: `xs` = `n` vectores de `cols` seguidos; `outs` = `n` vectores de
// `rows` seguidos.

fn comprobar_lote(
    bytes_len: usize,
    row_bytes: usize,
    rows: usize,
    cols: usize,
    xs: &[f32],
    n: usize,
    outs_len: usize,
    stride: usize,
) -> Result<(), ()> {
    let necesario = if n == 0 { 0 } else { (n - 1) * stride + rows };
    if stride < rows || xs.len() != n * cols || outs_len < necesario || bytes_len != rows * row_bytes
    {
        return Err(());
    }
    Ok(())
}

/// `outs[j*rows + r] = matriz[r] · xs[j*cols ..]` con pesos Q4_K.
pub fn matvec_q4_k_batch(
    bytes: &[u8],
    rows: usize,
    cols: usize,
    xs: &[f32],
    n: usize,
    outs: &mut [f32],
) -> Result<(), ()> {
    matvec_q4_k_batch_strided(bytes, rows, cols, xs, n, outs, rows)
}

/// Como [`matvec_q4_k_batch`] con la salida del vector `j` en `outs[j*stride ..][..rows]`
/// (permite repartir las filas entre hilos: cada uno escribe su tramo).
pub fn matvec_q4_k_batch_strided(
    bytes: &[u8],
    rows: usize,
    cols: usize,
    xs: &[f32],
    n: usize,
    outs: &mut [f32],
    stride: usize,
) -> Result<(), ()> {
    use sosomodel::layout::{Q4_K_BLOCK_BYTES, Q4_K_BLOCK_ELEMS};
    if cols % Q4_K_BLOCK_ELEMS != 0 {
        return Err(());
    }
    let row_bytes = (cols / Q4_K_BLOCK_ELEMS) * Q4_K_BLOCK_BYTES;
    comprobar_lote(bytes.len(), row_bytes, rows, cols, xs, n, outs.len(), stride)?;
    if q4_matvec_via_q8k() {
        let mut buf = q8k_scratch(crate::q8k::q8k_buffer_len(n, cols));
        return crate::q8k::matvec_q4_k_q8k_batch_strided(
            bytes, rows, cols, xs, n, outs, stride, &mut buf,
        );
    }
    if AVX2 {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            avx2::matvec_q4_k_batch(bytes, rows, cols, xs, n, outs, stride);
            return Ok(());
        }
    }
    for j in 0..n {
        matvec_q4_k(
            bytes,
            rows,
            cols,
            &xs[j * cols..(j + 1) * cols],
            &mut outs[j * stride..j * stride + rows],
        )?;
    }
    Ok(())
}

/// Como [`matvec_q4_k_batch`] con pesos Q8_0.
pub fn matvec_q8_0_batch(
    bytes: &[u8],
    rows: usize,
    cols: usize,
    xs: &[f32],
    n: usize,
    outs: &mut [f32],
) -> Result<(), ()> {
    matvec_q8_0_batch_strided(bytes, rows, cols, xs, n, outs, rows)
}

/// Como [`matvec_q4_k_batch_strided`] con pesos Q8_0.
pub fn matvec_q8_0_batch_strided(
    bytes: &[u8],
    rows: usize,
    cols: usize,
    xs: &[f32],
    n: usize,
    outs: &mut [f32],
    stride: usize,
) -> Result<(), ()> {
    use sosomodel::layout::{Q8_0_BLOCK_BYTES, Q8_0_BLOCK_ELEMS};
    if cols % Q8_0_BLOCK_ELEMS != 0 {
        return Err(());
    }
    let row_bytes = (cols / Q8_0_BLOCK_ELEMS) * Q8_0_BLOCK_BYTES;
    comprobar_lote(bytes.len(), row_bytes, rows, cols, xs, n, outs.len(), stride)?;
    if AVX2 {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            avx2::matvec_q8_0_batch(bytes, rows, cols, xs, n, outs, stride);
            return Ok(());
        }
    }
    for j in 0..n {
        matvec_q8_0(
            bytes,
            rows,
            cols,
            &xs[j * cols..(j + 1) * cols],
            &mut outs[j * stride..j * stride + rows],
        )?;
    }
    Ok(())
}

/// matvec fusionado sobre pesos Q4_0 (layout GGML: d f16 + 16 B de nibbles por bloque de 32).
/// Descuantiza en registros dentro del bucle. `cols` debe ser múltiplo de 32.
pub fn matvec_q4_0(bytes: &[u8], rows: usize, cols: usize, x: &[f32], out: &mut [f32]) -> Result<(), ()> {
    use sosomodel::layout::{Q4_0_BLOCK_BYTES, Q4_0_BLOCK_ELEMS};
    if cols % Q4_0_BLOCK_ELEMS != 0 || x.len() != cols || out.len() != rows {
        return Err(());
    }
    let row_bytes = (cols / Q4_0_BLOCK_ELEMS) * Q4_0_BLOCK_BYTES;
    if bytes.len() != rows * row_bytes {
        return Err(());
    }
    if AVX2 {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            avx2::matvec_q4_0(bytes, rows, cols, x, out);
            return Ok(());
        }
    }
    matvec_q4_0_scalar(bytes, rows, cols, x, out);
    Ok(())
}

pub fn matvec_q4_0_scalar(bytes: &[u8], _rows: usize, cols: usize, x: &[f32], out: &mut [f32]) {
    use sosomodel::layout::{Q4_0_BLOCK_BYTES, Q4_0_BLOCK_ELEMS};
    let row_bytes = (cols / Q4_0_BLOCK_ELEMS) * Q4_0_BLOCK_BYTES;
    for (r, o) in out.iter_mut().enumerate() {
        let row = &bytes[r * row_bytes..(r + 1) * row_bytes];
        let mut acc = 0.0f32;
        for (b, blk) in row.chunks_exact(Q4_0_BLOCK_BYTES).enumerate() {
            let d = crate::f16::f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
            let xb = &x[b * Q4_0_BLOCK_ELEMS..(b + 1) * Q4_0_BLOCK_ELEMS];
            let mut s = 0.0f32;
            for j in 0..16 {
                let q = blk[2 + j];
                s += ((q & 0x0F) as i32 - 8) as f32 * xb[j];
                s += ((q >> 4) as i32 - 8) as f32 * xb[j + 16];
            }
            acc += d * s;
        }
        *o = acc;
    }
}

/// Como [`matvec_q8_0_batch`] con pesos Q4_0.
pub fn matvec_q4_0_batch(
    bytes: &[u8],
    rows: usize,
    cols: usize,
    xs: &[f32],
    n: usize,
    outs: &mut [f32],
) -> Result<(), ()> {
    matvec_q4_0_batch_strided(bytes, rows, cols, xs, n, outs, rows)
}

/// Como [`matvec_q8_0_batch_strided`] con pesos Q4_0.
pub fn matvec_q4_0_batch_strided(
    bytes: &[u8],
    rows: usize,
    cols: usize,
    xs: &[f32],
    n: usize,
    outs: &mut [f32],
    stride: usize,
) -> Result<(), ()> {
    use sosomodel::layout::{Q4_0_BLOCK_BYTES, Q4_0_BLOCK_ELEMS};
    if cols % Q4_0_BLOCK_ELEMS != 0 {
        return Err(());
    }
    let row_bytes = (cols / Q4_0_BLOCK_ELEMS) * Q4_0_BLOCK_BYTES;
    comprobar_lote(bytes.len(), row_bytes, rows, cols, xs, n, outs.len(), stride)?;
    if AVX2 {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            avx2::matvec_q4_0_batch(bytes, rows, cols, xs, n, outs, stride);
            return Ok(());
        }
    }
    for j in 0..n {
        matvec_q4_0(
            bytes,
            rows,
            cols,
            &xs[j * cols..(j + 1) * cols],
            &mut outs[j * stride..j * stride + rows],
        )?;
    }
    Ok(())
}


/// Kernels AVX2+FMA. `# Safety`: requieren CPU con AVX2/FMA y longitudes ya
/// validadas por los wrappers públicos.
#[cfg(target_arch = "x86_64")]
pub mod avx2 {
    use core::arch::x86_64::*;

    #[inline]
    unsafe fn hsum(v: __m256) -> f32 {
        unsafe {
            let lo = _mm256_castps256_ps128(v);
            let hi = _mm256_extractf128_ps(v, 1);
            let s = _mm_add_ps(lo, hi);
            let s = _mm_add_ps(s, _mm_movehl_ps(s, s));
            let s = _mm_add_ss(s, _mm_shuffle_ps(s, s, 1));
            _mm_cvtss_f32(s)
        }
    }

    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn matmul_f32(a: &[f32], m: usize, k: usize, b: &[f32], n: usize, c: &mut [f32]) {
        unsafe {
            c.fill(0.0);
            for i in 0..m {
                for p in 0..k {
                    let av = _mm256_set1_ps(a[i * k + p]);
                    let mut j = 0usize;
                    while j + 8 <= n {
                        let idx = i * n + j;
                        let bc = _mm256_loadu_ps(b.as_ptr().add(p * n + j));
                        let cc = _mm256_loadu_ps(c.as_mut_ptr().add(idx));
                        _mm256_storeu_ps(c.as_mut_ptr().add(idx), _mm256_fmadd_ps(av, bc, cc));
                        j += 8;
                    }
                    while j < n {
                        c[i * n + j] += a[i * k + p] * b[p * n + j];
                        j += 1;
                    }
                }
            }
        }
    }

    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn add_f32(a: &[f32], b: &[f32], dst: &mut [f32], n: usize) {
        unsafe {
            let mut i = 0usize;
            while i + 8 <= n {
                let va = _mm256_loadu_ps(a.as_ptr().add(i));
                let vb = _mm256_loadu_ps(b.as_ptr().add(i));
                _mm256_storeu_ps(dst.as_mut_ptr().add(i), _mm256_add_ps(va, vb));
                i += 8;
            }
            while i < n {
                dst[i] = a[i] + b[i];
                i += 1;
            }
        }
    }

    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn add_assign_f32(dst: &mut [f32], src: &[f32], n: usize) {
        unsafe {
            let mut i = 0usize;
            while i + 8 <= n {
                let vd = _mm256_loadu_ps(dst.as_ptr().add(i));
                let vs = _mm256_loadu_ps(src.as_ptr().add(i));
                _mm256_storeu_ps(dst.as_mut_ptr().add(i), _mm256_add_ps(vd, vs));
                i += 8;
            }
            while i < n {
                dst[i] += src[i];
                i += 1;
            }
        }
    }

    /// # Safety
    /// AVX2+FMA disponibles; `matrix.len()==rows*cols`, `x.len()==cols`,
    /// `out.len()==rows`.
    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn matvec_f32(matrix: &[f32], rows: usize, cols: usize, x: &[f32], out: &mut [f32]) {
        unsafe {
            for r in 0..rows {
                let row = matrix.as_ptr().add(r * cols);
                let mut acc0 = _mm256_setzero_ps();
                let mut acc1 = _mm256_setzero_ps();
                let mut c = 0usize;
                while c + 16 <= cols {
                    acc0 = _mm256_fmadd_ps(
                        _mm256_loadu_ps(row.add(c)),
                        _mm256_loadu_ps(x.as_ptr().add(c)),
                        acc0,
                    );
                    acc1 = _mm256_fmadd_ps(
                        _mm256_loadu_ps(row.add(c + 8)),
                        _mm256_loadu_ps(x.as_ptr().add(c + 8)),
                        acc1,
                    );
                    c += 16;
                }
                while c + 8 <= cols {
                    acc0 = _mm256_fmadd_ps(
                        _mm256_loadu_ps(row.add(c)),
                        _mm256_loadu_ps(x.as_ptr().add(c)),
                        acc0,
                    );
                    c += 8;
                }
                let mut s = hsum(_mm256_add_ps(acc0, acc1));
                while c < cols {
                    s += *row.add(c) * x[c];
                    c += 1;
                }
                out[r] = s;
            }
        }
    }

    /// # Safety
    /// Como `matvec_f32`; `cols % 32 == 0`, `bytes.len() == rows*cols/32*36`.
    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn matvec_q8_0(bytes: &[u8], rows: usize, cols: usize, x: &[f32], out: &mut [f32]) {
        use sosomodel::layout::{Q8_0_BLOCK_BYTES, Q8_0_BLOCK_ELEMS};
        unsafe {
            let blocks = cols / Q8_0_BLOCK_ELEMS;
            let row_bytes = blocks * Q8_0_BLOCK_BYTES;
            for r in 0..rows {
                let row = bytes.as_ptr().add(r * row_bytes);
                let mut acc = _mm256_setzero_ps();
                for b in 0..blocks {
                    let chunk = row.add(b * Q8_0_BLOCK_BYTES);
                    let scale = _mm256_set1_ps(f32::from_le_bytes([
                        *chunk,
                        *chunk.add(1),
                        *chunk.add(2),
                        *chunk.add(3),
                    ]));
                    let q = chunk.add(4);
                    let xb = x.as_ptr().add(b * Q8_0_BLOCK_ELEMS);
                    let mut blk = _mm256_setzero_ps();
                    for g in 0..4 {
                        let qi = _mm_loadl_epi64(q.add(g * 8) as *const __m128i);
                        let qf = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(qi));
                        blk = _mm256_fmadd_ps(qf, _mm256_loadu_ps(xb.add(g * 8)), blk);
                    }
                    acc = _mm256_fmadd_ps(scale, blk, acc);
                }
                out[r] = hsum(acc);
            }
        }
    }

    /// # Safety
    /// Como `matvec_f32`; `cols % 256 == 0`, `bytes.len() == rows*cols/256*144`.
    /// Contribución por elemento: x·(d·sc·q − dmin·m), sin sumas horizontales
    /// intermedias.
    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn matvec_q4_k(bytes: &[u8], rows: usize, cols: usize, x: &[f32], out: &mut [f32]) {
        use crate::f16::f16_to_f32;
        use crate::quant::q4k_scale_min;
        use sosomodel::layout::{Q4_K_BLOCK_BYTES, Q4_K_BLOCK_ELEMS};
        unsafe {
            let blocks = cols / Q4_K_BLOCK_ELEMS;
            let row_bytes = blocks * Q4_K_BLOCK_BYTES;
            let mask = _mm256_set1_epi8(0x0F);
            for r in 0..rows {
                let row = bytes.as_ptr().add(r * row_bytes);
                let mut acc = _mm256_setzero_ps();
                for b in 0..blocks {
                    let blk = row.add(b * Q4_K_BLOCK_BYTES);
                    let d = f16_to_f32(u16::from_le_bytes([*blk, *blk.add(1)]));
                    let dmin = f16_to_f32(u16::from_le_bytes([*blk.add(2), *blk.add(3)]));
                    let scales = core::slice::from_raw_parts(blk.add(4), 12);
                    for pair in 0..4 {
                        let (sc1, m1) = q4k_scale_min(scales, 2 * pair);
                        let (sc2, m2) = q4k_scale_min(scales, 2 * pair + 1);
                        let dsc1 = _mm256_set1_ps(d * sc1 as f32);
                        let dm1 = _mm256_set1_ps(-dmin * m1 as f32);
                        let dsc2 = _mm256_set1_ps(d * sc2 as f32);
                        let dm2 = _mm256_set1_ps(-dmin * m2 as f32);
                        let qv = _mm256_loadu_si256(blk.add(16 + pair * 32) as *const __m256i);
                        let lo = _mm256_and_si256(qv, mask);
                        let hi = _mm256_and_si256(_mm256_srli_epi16(qv, 4), mask);
                        let xb = x.as_ptr().add(b * Q4_K_BLOCK_ELEMS + pair * 64);
                        // lo → x1[0..32], hi → x2[32..64]
                        for (v, base, dsc, dm) in
                            [(lo, 0usize, dsc1, dm1), (hi, 32usize, dsc2, dm2)]
                        {
                            let l0 = _mm256_castsi256_si128(v);
                            let l1 = _mm256_extracti128_si256(v, 1);
                            let quads = [
                                l0,
                                _mm_srli_si128(l0, 8),
                                l1,
                                _mm_srli_si128(l1, 8),
                            ];
                            for (g, qq) in quads.into_iter().enumerate() {
                                let qf = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(qq));
                                let coef = _mm256_fmadd_ps(qf, dsc, dm);
                                let xv = _mm256_loadu_ps(xb.add(base + g * 8));
                                acc = _mm256_fmadd_ps(coef, xv, acc);
                            }
                        }
                    }
                }
                out[r] = hsum(acc);
            }
        }
    }
    /// Vectores por pasada de los kernels por lotes: 8 acumuladores + coeficiente +
    /// carga de x caben en los 16 registros YMM.
    const NB_MAX: usize = 8;

    /// # Safety
    /// Como `matvec_q4_k`; `xs.len()==n*cols`, `outs.len()==n*rows`.
    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn matvec_q4_k_batch(
        bytes: &[u8],
        rows: usize,
        cols: usize,
        xs: &[f32],
        n: usize,
        outs: &mut [f32],
        stride: usize,
    ) {
        unsafe {
            let mut j0 = 0usize;
            while j0 < n {
                let nb = (n - j0).min(NB_MAX);
                match nb {
                    8 => q4_k_nb::<8>(bytes, rows, cols, xs, j0, outs, stride),
                    7 => q4_k_nb::<7>(bytes, rows, cols, xs, j0, outs, stride),
                    6 => q4_k_nb::<6>(bytes, rows, cols, xs, j0, outs, stride),
                    5 => q4_k_nb::<5>(bytes, rows, cols, xs, j0, outs, stride),
                    4 => q4_k_nb::<4>(bytes, rows, cols, xs, j0, outs, stride),
                    3 => q4_k_nb::<3>(bytes, rows, cols, xs, j0, outs, stride),
                    2 => q4_k_nb::<2>(bytes, rows, cols, xs, j0, outs, stride),
                    _ => q4_k_nb::<1>(bytes, rows, cols, xs, j0, outs, stride),
                }
                j0 += nb;
            }
        }
    }

    #[inline]
    #[target_feature(enable = "avx2,fma")]
    unsafe fn q4_k_nb<const NB: usize>(
        bytes: &[u8],
        rows: usize,
        cols: usize,
        xs: &[f32],
        j0: usize,
        outs: &mut [f32],
        stride: usize,
    ) {
        use crate::f16::f16_to_f32;
        use crate::quant::q4k_scale_min;
        use sosomodel::layout::{Q4_K_BLOCK_BYTES, Q4_K_BLOCK_ELEMS};
        unsafe {
            let blocks = cols / Q4_K_BLOCK_ELEMS;
            let row_bytes = blocks * Q4_K_BLOCK_BYTES;
            let mask = _mm256_set1_epi8(0x0F);
            for r in 0..rows {
                let row = bytes.as_ptr().add(r * row_bytes);
                let mut acc = [_mm256_setzero_ps(); NB];
                for b in 0..blocks {
                    let blk = row.add(b * Q4_K_BLOCK_BYTES);
                    let d = f16_to_f32(u16::from_le_bytes([*blk, *blk.add(1)]));
                    let dmin = f16_to_f32(u16::from_le_bytes([*blk.add(2), *blk.add(3)]));
                    let scales = core::slice::from_raw_parts(blk.add(4), 12);
                    for pair in 0..4 {
                        let (sc1, m1) = q4k_scale_min(scales, 2 * pair);
                        let (sc2, m2) = q4k_scale_min(scales, 2 * pair + 1);
                        let dsc1 = _mm256_set1_ps(d * sc1 as f32);
                        let dm1 = _mm256_set1_ps(-dmin * m1 as f32);
                        let dsc2 = _mm256_set1_ps(d * sc2 as f32);
                        let dm2 = _mm256_set1_ps(-dmin * m2 as f32);
                        let qv = _mm256_loadu_si256(blk.add(16 + pair * 32) as *const __m256i);
                        let lo = _mm256_and_si256(qv, mask);
                        let hi = _mm256_and_si256(_mm256_srli_epi16(qv, 4), mask);
                        let off = b * Q4_K_BLOCK_ELEMS + pair * 64;
                        for (v, base, dsc, dm) in
                            [(lo, 0usize, dsc1, dm1), (hi, 32usize, dsc2, dm2)]
                        {
                            let l0 = _mm256_castsi256_si128(v);
                            let l1 = _mm256_extracti128_si256(v, 1);
                            let quads = [
                                l0,
                                _mm_srli_si128(l0, 8),
                                l1,
                                _mm_srli_si128(l1, 8),
                            ];
                            for (g, qq) in quads.into_iter().enumerate() {
                                let qf = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(qq));
                                let coef = _mm256_fmadd_ps(qf, dsc, dm);
                                for k in 0..NB {
                                    let xv = _mm256_loadu_ps(
                                        xs.as_ptr().add((j0 + k) * cols + off + base + g * 8),
                                    );
                                    acc[k] = _mm256_fmadd_ps(coef, xv, acc[k]);
                                }
                            }
                        }
                    }
                }
                for k in 0..NB {
                    outs[(j0 + k) * stride + r] = hsum(acc[k]);
                }
            }
        }
    }

    /// # Safety
    /// Como `matvec_q8_0`; `xs.len()==n*cols`, `outs.len()==n*rows`.
    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn matvec_q8_0_batch(
        bytes: &[u8],
        rows: usize,
        cols: usize,
        xs: &[f32],
        n: usize,
        outs: &mut [f32],
        stride: usize,
    ) {
        unsafe {
            let mut j0 = 0usize;
            while j0 < n {
                let nb = (n - j0).min(NB_MAX);
                match nb {
                    8 => q8_0_nb::<8>(bytes, rows, cols, xs, j0, outs, stride),
                    7 => q8_0_nb::<7>(bytes, rows, cols, xs, j0, outs, stride),
                    6 => q8_0_nb::<6>(bytes, rows, cols, xs, j0, outs, stride),
                    5 => q8_0_nb::<5>(bytes, rows, cols, xs, j0, outs, stride),
                    4 => q8_0_nb::<4>(bytes, rows, cols, xs, j0, outs, stride),
                    3 => q8_0_nb::<3>(bytes, rows, cols, xs, j0, outs, stride),
                    2 => q8_0_nb::<2>(bytes, rows, cols, xs, j0, outs, stride),
                    _ => q8_0_nb::<1>(bytes, rows, cols, xs, j0, outs, stride),
                }
                j0 += nb;
            }
        }
    }

    #[inline]
    #[target_feature(enable = "avx2,fma")]
    unsafe fn q8_0_nb<const NB: usize>(
        bytes: &[u8],
        rows: usize,
        cols: usize,
        xs: &[f32],
        j0: usize,
        outs: &mut [f32],
        stride: usize,
    ) {
        use sosomodel::layout::{Q8_0_BLOCK_BYTES, Q8_0_BLOCK_ELEMS};
        unsafe {
            let blocks = cols / Q8_0_BLOCK_ELEMS;
            let row_bytes = blocks * Q8_0_BLOCK_BYTES;
            for r in 0..rows {
                let row = bytes.as_ptr().add(r * row_bytes);
                let mut acc = [_mm256_setzero_ps(); NB];
                for b in 0..blocks {
                    let chunk = row.add(b * Q8_0_BLOCK_BYTES);
                    let scale = _mm256_set1_ps(f32::from_le_bytes([
                        *chunk,
                        *chunk.add(1),
                        *chunk.add(2),
                        *chunk.add(3),
                    ]));
                    let q = chunk.add(4);
                    let mut blk = [_mm256_setzero_ps(); NB];
                    for g in 0..4 {
                        let qi = _mm_loadl_epi64(q.add(g * 8) as *const __m128i);
                        let qf = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(qi));
                        for k in 0..NB {
                            let xv = _mm256_loadu_ps(
                                xs.as_ptr().add((j0 + k) * cols + b * Q8_0_BLOCK_ELEMS + g * 8),
                            );
                            blk[k] = _mm256_fmadd_ps(qf, xv, blk[k]);
                        }
                    }
                    for k in 0..NB {
                        acc[k] = _mm256_fmadd_ps(scale, blk[k], acc[k]);
                    }
                }
                for k in 0..NB {
                    outs[(j0 + k) * stride + r] = hsum(acc[k]);
                }
            }
        }
    }

    /// Descomprime un bloque Q4_0 en 4 vectores de 8 f32 con el `−8` ya aplicado, en el orden de los
    /// elementos: `[0..8)`, `[8..16)` (nibbles bajos) y `[16..24)`, `[24..32)` (nibbles altos).
    #[inline]
    #[target_feature(enable = "avx2,fma")]
    unsafe fn q4_0_cuatro(qs: *const u8) -> [__m256; 4] {
        unsafe {
            let v = _mm_loadu_si128(qs as *const __m128i);
            let mask = _mm_set1_epi8(0x0F);
            let ocho = _mm_set1_epi8(8);
            let lo = _mm_sub_epi8(_mm_and_si128(v, mask), ocho);
            let hi = _mm_sub_epi8(_mm_and_si128(_mm_srli_epi16(v, 4), mask), ocho);
            [
                _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(lo)),
                _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_srli_si128(lo, 8))),
                _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(hi)),
                _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_srli_si128(hi, 8))),
            ]
        }
    }

    /// # Safety
    /// Como `matvec_f32`; `cols % 32 == 0`, `bytes.len() == rows*cols/32*18`.
    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn matvec_q4_0(bytes: &[u8], rows: usize, cols: usize, x: &[f32], out: &mut [f32]) {
        use crate::f16::f16_to_f32;
        use sosomodel::layout::{Q4_0_BLOCK_BYTES, Q4_0_BLOCK_ELEMS};
        unsafe {
            let blocks = cols / Q4_0_BLOCK_ELEMS;
            let row_bytes = blocks * Q4_0_BLOCK_BYTES;
            for r in 0..rows {
                let row = bytes.as_ptr().add(r * row_bytes);
                let mut acc = _mm256_setzero_ps();
                for b in 0..blocks {
                    let blk = row.add(b * Q4_0_BLOCK_BYTES);
                    let d = _mm256_set1_ps(f16_to_f32(u16::from_le_bytes([*blk, *blk.add(1)])));
                    let q = q4_0_cuatro(blk.add(2));
                    let xb = x.as_ptr().add(b * Q4_0_BLOCK_ELEMS);
                    let mut s = _mm256_mul_ps(q[0], _mm256_loadu_ps(xb));
                    s = _mm256_fmadd_ps(q[1], _mm256_loadu_ps(xb.add(8)), s);
                    s = _mm256_fmadd_ps(q[2], _mm256_loadu_ps(xb.add(16)), s);
                    s = _mm256_fmadd_ps(q[3], _mm256_loadu_ps(xb.add(24)), s);
                    acc = _mm256_fmadd_ps(d, s, acc);
                }
                out[r] = hsum(acc);
            }
        }
    }

    /// # Safety
    /// Como `matvec_q8_0_batch`.
    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn matvec_q4_0_batch(
        bytes: &[u8],
        rows: usize,
        cols: usize,
        xs: &[f32],
        n: usize,
        outs: &mut [f32],
        stride: usize,
    ) {
        unsafe {
            let mut j0 = 0usize;
            while j0 < n {
                let nb = (n - j0).min(NB_MAX);
                match nb {
                    8 => q4_0_nb::<8>(bytes, rows, cols, xs, j0, outs, stride),
                    7 => q4_0_nb::<7>(bytes, rows, cols, xs, j0, outs, stride),
                    6 => q4_0_nb::<6>(bytes, rows, cols, xs, j0, outs, stride),
                    5 => q4_0_nb::<5>(bytes, rows, cols, xs, j0, outs, stride),
                    4 => q4_0_nb::<4>(bytes, rows, cols, xs, j0, outs, stride),
                    3 => q4_0_nb::<3>(bytes, rows, cols, xs, j0, outs, stride),
                    2 => q4_0_nb::<2>(bytes, rows, cols, xs, j0, outs, stride),
                    _ => q4_0_nb::<1>(bytes, rows, cols, xs, j0, outs, stride),
                }
                j0 += nb;
            }
        }
    }

    #[inline]
    #[target_feature(enable = "avx2,fma")]
    unsafe fn q4_0_nb<const NB: usize>(
        bytes: &[u8],
        rows: usize,
        cols: usize,
        xs: &[f32],
        j0: usize,
        outs: &mut [f32],
        stride: usize,
    ) {
        use crate::f16::f16_to_f32;
        use sosomodel::layout::{Q4_0_BLOCK_BYTES, Q4_0_BLOCK_ELEMS};
        unsafe {
            let blocks = cols / Q4_0_BLOCK_ELEMS;
            let row_bytes = blocks * Q4_0_BLOCK_BYTES;
            for r in 0..rows {
                let row = bytes.as_ptr().add(r * row_bytes);
                let mut acc = [_mm256_setzero_ps(); NB];
                for b in 0..blocks {
                    let blk = row.add(b * Q4_0_BLOCK_BYTES);
                    let d = _mm256_set1_ps(f16_to_f32(u16::from_le_bytes([*blk, *blk.add(1)])));
                    let q = q4_0_cuatro(blk.add(2));
                    for k in 0..NB {
                        let xb = xs.as_ptr().add((j0 + k) * cols + b * Q4_0_BLOCK_ELEMS);
                        let mut s = _mm256_mul_ps(q[0], _mm256_loadu_ps(xb));
                        s = _mm256_fmadd_ps(q[1], _mm256_loadu_ps(xb.add(8)), s);
                        s = _mm256_fmadd_ps(q[2], _mm256_loadu_ps(xb.add(16)), s);
                        s = _mm256_fmadd_ps(q[3], _mm256_loadu_ps(xb.add(24)), s);
                        acc[k] = _mm256_fmadd_ps(d, s, acc[k]);
                    }
                }
                for k in 0..NB {
                    outs[(j0 + k) * stride + r] = hsum(acc[k]);
                }
            }
        }
    }

}

#[cfg(test)]
#[cfg(feature = "std")]
mod tests {
    use super::*;
    use crate::quant::{dequant_q4_k, quantize_q8_0};

    pub(super) fn casi_iguales(a: &[f32], b: &[f32]) {
        for (i, (x, y)) in a.iter().zip(b).enumerate() {
            let tol = 1e-3 + x.abs() * 1e-4;
            assert!((x - y).abs() < tol, "fila {i}: {x} vs {y}");
        }
    }

    pub(super) fn fixture_f32() -> (usize, usize, Vec<f32>, Vec<f32>) {
        let (rows, cols) = (5, 100);
        let m: Vec<f32> = (0..rows * cols)
            .map(|i| ((i * 31 % 97) as f32 - 48.0) * 0.03)
            .collect();
        let x: Vec<f32> = (0..cols)
            .map(|i| ((i * 17 % 89) as f32 - 44.0) * 0.02)
            .collect();
        (rows, cols, m, x)
    }

    pub(super) fn fixture_q8() -> (usize, usize, Vec<u8>, Vec<f32>) {
        let (rows, cols) = (4, 96);
        let w: Vec<f32> = (0..rows * cols)
            .map(|i| ((i * 13 % 61) as f32 - 30.0) * 0.05)
            .collect();
        let bytes = quantize_q8_0(&w);
        let x: Vec<f32> = (0..cols)
            .map(|i| ((i * 7 % 53) as f32 - 26.0) * 0.04)
            .collect();
        (rows, cols, bytes, x)
    }

    pub(super) fn fixture_q4_k() -> (usize, usize, Vec<u8>, Vec<f32>) {
        use crate::f16::f32_to_f16;
        let (rows, cols) = (2, 512);
        let blocks = rows * cols / 256;
        let mut bytes = Vec::new();
        for b in 0..blocks {
            bytes.extend_from_slice(&f32_to_f16(0.02 + b as f32 * 0.01).to_le_bytes());
            bytes.extend_from_slice(&f32_to_f16(0.005 * (b + 1) as f32).to_le_bytes());
            for j in 0..12 {
                bytes.push(((b * 37 + j * 11) % 251) as u8);
            }
            for j in 0..128 {
                bytes.push(((b * 3 + j * 7) % 256) as u8);
            }
        }
        let x: Vec<f32> = (0..cols)
            .map(|i| ((i * 5 % 71) as f32 - 35.0) * 0.02)
            .collect();
        (rows, cols, bytes, x)
    }

    /// Exercise the public dispatch, not just direct calls to the scalar
    /// helpers. A Nehalem build must select these paths for actual inference.
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2", target_feature = "fma")))]
    #[test]
    fn legacy_dispatch_uses_scalar_matvec() {
        assert!(!AVX2);
        let (rows, cols, m, x) = fixture_f32();
        let mut actual = vec![0.0; rows];
        let mut expected = vec![0.0; rows];
        matvec_f32(&m, rows, cols, &x, &mut actual);
        matvec_f32_scalar(&m, rows, cols, &x, &mut expected);
        assert_eq!(actual, expected);

        let (rows, cols, bytes, x) = fixture_q8();
        let mut actual = vec![0.0; rows];
        let mut expected = vec![0.0; rows];
        matvec_q8_0(&bytes, rows, cols, &x, &mut actual);
        matvec_q8_0_scalar(&bytes, rows, cols, &x, &mut expected);
        assert_eq!(actual, expected);

        let (rows, cols, bytes, x) = fixture_q4_k();
        let mut actual = vec![0.0; rows];
        let mut expected = vec![0.0; rows];
        matvec_q4_k(&bytes, rows, cols, &x, &mut actual);
        matvec_q4_k_scalar(&bytes, rows, cols, &x, &mut expected);
        assert_eq!(actual, expected);
    }

    /// Camino escalar: corre en cualquier host sin RUSTFLAGS AVX2.
    #[test]
    fn matvec_f32_escalar_ejecuta_producto() {
        let (rows, cols, m, x) = fixture_f32();
        let mut out = vec![0.0f32; rows];
        matvec_f32_scalar(&m, rows, cols, &x, &mut out);
        let esperado: Vec<f32> = (0..rows)
            .map(|r| (0..cols).map(|c| m[r * cols + c] * x[c]).sum::<f32>())
            .collect();
        casi_iguales(&out, &esperado);
    }

    #[test]
    fn matvec_q8_0_escalar_ejecuta_producto() {
        let (rows, cols, bytes, x) = fixture_q8();
        let mut out = vec![0.0f32; rows];
        matvec_q8_0_scalar(&bytes, rows, cols, &x, &mut out);
        assert!(out.iter().any(|v| v.abs() > 1e-6), "salida Q8_0 vacía");
        assert_eq!(out.len(), rows);
    }

    #[test]
    fn matvec_q4_k_escalar_coincide_con_dequant() {
        let (rows, cols, bytes, x) = fixture_q4_k();
        let mut a = vec![0.0f32; rows];
        matvec_q4_k_scalar(&bytes, rows, cols, &x, &mut a);
        let mut wq = vec![0.0f32; rows * cols];
        dequant_q4_k(&bytes, &mut wq).unwrap();
        let mut c = vec![0.0f32; rows];
        matvec_f32_scalar(&wq, rows, cols, &x, &mut c);
        casi_iguales(&a, &c);
    }
}

/// Comparación AVX2 vs escalar: sólo se compila con
/// `RUSTFLAGS='-C target-feature=+avx2,+fma'` (perfil alineado al target soso).
#[cfg(test)]
#[cfg(feature = "std")]
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx2",
    target_feature = "fma"
))]
mod tests_avx2 {
    use super::*;
    use super::tests::{casi_iguales, fixture_f32, fixture_q4_k, fixture_q8};

    fn exige_avx2_en_runtime() {
        let avx2 = std::arch::is_x86_feature_detected!("avx2");
        let fma = std::arch::is_x86_feature_detected!("fma");
        assert!(
            avx2 && fma,
            "binario compilado con AVX2+FMA (perfil de validación) pero la CPU no expone avx2={avx2} fma={fma}"
        );
    }

    #[test]
    fn avx2_f32_coincide_con_escalar() {
        exige_avx2_en_runtime();
        let (rows, cols, m, x) = fixture_f32();
        let mut a = vec![0.0f32; rows];
        let mut b = vec![0.0f32; rows];
        matvec_f32_scalar(&m, rows, cols, &x, &mut a);
        unsafe { avx2::matvec_f32(&m, rows, cols, &x, &mut b) };
        casi_iguales(&a, &b);
    }

    #[test]
    fn avx2_q8_coincide_con_escalar() {
        exige_avx2_en_runtime();
        let (rows, cols, bytes, x) = fixture_q8();
        let mut a = vec![0.0f32; rows];
        let mut b = vec![0.0f32; rows];
        matvec_q8_0_scalar(&bytes, rows, cols, &x, &mut a);
        unsafe { avx2::matvec_q8_0(&bytes, rows, cols, &x, &mut b) };
        casi_iguales(&a, &b);
    }

    #[test]
    fn avx2_q4k_coincide_con_escalar() {
        exige_avx2_en_runtime();
        let (rows, cols, bytes, x) = fixture_q4_k();
        let mut a = vec![0.0f32; rows];
        let mut b = vec![0.0f32; rows];
        matvec_q4_k_scalar(&bytes, rows, cols, &x, &mut a);
        unsafe { avx2::matvec_q4_k(&bytes, rows, cols, &x, &mut b) };
        casi_iguales(&a, &b);
    }
}

/// RoPE estilo llama sobre una cabeza (parejas intercaladas x[2i], x[2i+1]).
pub fn rope_inplace(x: &mut [f32], pos: usize, theta: f32) {
    rope_inplace_n(x, pos, theta, x.len());
}

/// RoPE estilo GPT-NeoX / Qwen2: parejas `(x[i], x[i+half])`.
pub fn rope_inplace_neox(x: &mut [f32], pos: usize, theta: f32) {
    let n = x.len();
    if n < 2 {
        return;
    }
    let half = n / 2;
    let n_f = n as f32;
    for i in 0..half {
        let freq = libm::powf(theta, -2.0 * (i as f32) / n_f);
        let angle = pos as f32 * freq;
        let (sin, cos) = (libm::sinf(angle), libm::cosf(angle));
        let a = x[i];
        let b = x[i + half];
        x[i] = a * cos - b * sin;
        x[i + half] = a * sin + b * cos;
    }
}

/// RoPE NeoX con YaRN, transcrito de `rope_yarn` / `ggml_rope_cache_init` (ggml).
///
/// Las capas de ventana de Mellum no pasan por aquí: llevan RoPE plano (`freq_scale = 1`,
/// `ext_factor = 0`). En las globales, `freq_scale = 1/factor` y `ext_factor = 1`. El factor de
/// magnitud que entra a `rope_yarn` es 1: ggml lo vuelve a multiplicar por `1 + 0.1·ln(factor)`
/// dentro de la función, después de haber anulado el `yarn_attn_factor` del GGUF.
pub fn rope_neox_yarn(
    x: &mut [f32],
    n_heads: usize,
    head_dim: usize,
    pos: usize,
    theta: f32,
    yarn: sosomodel::manifest::YarnSpec,
) {
    if head_dim < 2 || n_heads == 0 || !yarn.activa() {
        return;
    }
    let half = head_dim / 2;
    let n_dims = head_dim as i32;
    let freq_scale = 1.0 / yarn.factor;
    let (low, high) = yarn_corr_dims(n_dims, yarn.orig_ctx as i32, theta, yarn.beta_fast, yarn.beta_slow);
    let theta_scale = libm::powf(theta, -2.0 / head_dim as f32);
    let mscale = 1.0 + 0.1 * libm::logf(yarn.factor);
    let mut cos = alloc::vec![0.0f32; half];
    let mut sin = alloc::vec![0.0f32; half];
    let mut ang = pos as f32;
    for i in 0..half {
        let ramp = yarn_ramp(low, high, i as i32);
        let extrap = ang;
        let interp = freq_scale * extrap;
        let mix = ramp; // ext_factor = 1
        let angulo = interp * (1.0 - mix) + extrap * mix;
        cos[i] = libm::cosf(angulo) * mscale;
        sin[i] = libm::sinf(angulo) * mscale;
        ang *= theta_scale;
    }
    for h in 0..n_heads {
        let v = &mut x[h * head_dim..(h + 1) * head_dim];
        for i in 0..half {
            let (a, b) = (v[i], v[i + half]);
            v[i] = a * cos[i] - b * sin[i];
            v[i + half] = a * sin[i] + b * cos[i];
        }
    }
}

/// Factores por frecuencia que reproducen [`rope_neox_yarn`] en un RoPE que **divide** la frecuencia por un factor
/// (el de la GPU): `ang_i = pos·θ^(-2i/d) / factor_i`. Devuelve también la magnitud `mscale` que multiplica cos/sin.
pub fn yarn_factores(head_dim: usize, theta: f32, yarn: sosomodel::manifest::YarnSpec) -> (alloc::vec::Vec<f32>, f32) {
    let half = head_dim / 2;
    let freq_scale = 1.0 / yarn.factor;
    let (low, high) = yarn_corr_dims(head_dim as i32, yarn.orig_ctx as i32, theta, yarn.beta_fast, yarn.beta_slow);
    let f = (0..half)
        .map(|i| {
            let ramp = yarn_ramp(low, high, i as i32);
            1.0 / (freq_scale * (1.0 - ramp) + ramp)
        })
        .collect();
    (f, 1.0 + 0.1 * libm::logf(yarn.factor))
}

/// `ggml_rope_yarn_corr_dims`: el índice de corrección sale en el espacio de `n_dims`, y la rampa
/// lo compara con el índice de pareja (`i0/2`).
fn yarn_corr_dims(n_dims: i32, n_ctx_orig: i32, freq_base: f32, beta_fast: f32, beta_slow: f32) -> (f32, f32) {
    let dim = |n_rot: f32| {
        n_dims as f32 * libm::logf(n_ctx_orig as f32 / (n_rot * 2.0 * core::f32::consts::PI))
            / (2.0 * libm::logf(freq_base))
    };
    let start = libm::floorf(dim(beta_fast)).max(0.0);
    let end = libm::ceilf(dim(beta_slow)).min(n_dims as f32 - 1.0);
    (start, end)
}

fn yarn_ramp(low: f32, high: f32, pair: i32) -> f32 {
    let y = (pair as f32 - low) / (high - low).max(0.001);
    1.0 - y.clamp(0.0, 1.0)
}

/// RoPE de **todas las cabezas** de un vector (`n_heads` cabezas de `head_dim`, seguidas).
///
/// `cos`/`sin` de cada pareja sólo dependen de la posición y del índice de la pareja, no de la
/// cabeza: se calculan una vez y se aplican a todas (antes `powf`/`sinf`/`cosf` se repetían por
/// cabeza, 48 veces por token en el 14B). Mismas cuentas que `rope_inplace[_neox]`, mismo resultado.
pub fn rope_cabezas(x: &mut [f32], n_heads: usize, head_dim: usize, pos: usize, theta: f32, neox: bool) {
    if head_dim < 2 || n_heads == 0 {
        return;
    }
    let half = head_dim / 2;
    let n_f = head_dim as f32;
    let mut cos_a = [0.0f32; 128];
    let mut sin_a = [0.0f32; 128];
    let (mut cos_v, mut sin_v);
    let (cos, sin): (&mut [f32], &mut [f32]) = if half <= 128 {
        (&mut cos_a[..half], &mut sin_a[..half])
    } else {
        cos_v = alloc::vec![0.0f32; half];
        sin_v = alloc::vec![0.0f32; half];
        (&mut cos_v[..], &mut sin_v[..])
    };
    for i in 0..half {
        let freq = libm::powf(theta, -2.0 * (i as f32) / n_f);
        let angle = pos as f32 * freq;
        sin[i] = libm::sinf(angle);
        cos[i] = libm::cosf(angle);
    }
    for h in 0..n_heads {
        let v = &mut x[h * head_dim..(h + 1) * head_dim];
        if neox {
            for i in 0..half {
                let (a, b) = (v[i], v[i + half]);
                v[i] = a * cos[i] - b * sin[i];
                v[i + half] = a * sin[i] + b * cos[i];
            }
        } else {
            for i in 0..half {
                let (a, b) = (v[2 * i], v[2 * i + 1]);
                v[2 * i] = a * cos[i] - b * sin[i];
                v[2 * i + 1] = a * sin[i] + b * cos[i];
            }
        }
    }
}

/// RoPE solo sobre los primeros `n_rot` elementos (Qwen partial rotary).
pub fn rope_inplace_n(x: &mut [f32], pos: usize, theta: f32, n_rot: usize) {
    let n = n_rot.min(x.len());
    if n < 2 {
        return;
    }
    let half = n / 2;
    let n_rot_f = n as f32;
    for i in 0..half {
        let freq = libm::powf(theta, -2.0 * (i as f32) / n_rot_f);
        let angle = pos as f32 * freq;
        let (sin, cos) = (libm::sinf(angle), libm::cosf(angle));
        let a = x[2 * i];
        let b = x[2 * i + 1];
        x[2 * i] = a * cos - b * sin;
        x[2 * i + 1] = a * sin + b * cos;
    }
}

#[cfg(test)]
#[cfg(feature = "std")]
mod rope_tests {
    use super::*;

    #[test]
    fn rope_cabezas_es_identico_a_rope_por_cabeza() {
        let mut s = 17u64;
        let mut r = move || {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((s >> 33) as f32 / (1u64 << 31) as f32) * 4.0 - 2.0
        };
        for &(head_dim, n_heads) in &[(64usize, 3usize), (128, 5), (256, 2), (320, 2)] {
            for &pos in &[0usize, 1, 7, 1000, 31_999] {
                for &theta in &[10_000.0f32, 1_000_000.0] {
                    let orig: Vec<f32> = (0..head_dim * n_heads).map(|_| r()).collect();
                    for neox in [false, true] {
                        let mut viejo = orig.clone();
                        for h in 0..n_heads {
                            let v = &mut viejo[h * head_dim..(h + 1) * head_dim];
                            if neox {
                                rope_inplace_neox(v, pos, theta);
                            } else {
                                rope_inplace(v, pos, theta);
                            }
                        }
                        let mut nuevo = orig.clone();
                        rope_cabezas(&mut nuevo, n_heads, head_dim, pos, theta, neox);
                        let a: Vec<u32> = viejo.iter().map(|x| x.to_bits()).collect();
                        let b: Vec<u32> = nuevo.iter().map(|x| x.to_bits()).collect();
                        assert_eq!(a, b, "head_dim {head_dim}, pos {pos}, theta {theta}, neox {neox}");
                    }
                }
            }
        }
    }

    #[test]
    fn neox_pos0_es_identidad() {
        let orig = [1.0f32, 2.0, 3.0, 4.0];
        let mut x = orig;
        rope_inplace_neox(&mut x, 0, 10000.0);
        assert_eq!(x, orig);
    }

    #[test]
    fn neox_no_es_llama() {
        let mut llama = [1.0f32, 2.0, 3.0, 4.0];
        let mut neox = llama;
        rope_inplace(&mut llama, 3, 10000.0);
        rope_inplace_neox(&mut neox, 3, 10000.0);
        assert_ne!(llama, neox);
    }

    /// Valores calculados aparte con la misma fórmula de ggml (`rope_yarn`), no releyendo esta función.
    #[test]
    fn yarn_neox_coincide_con_ggml() {
        use sosomodel::manifest::YarnSpec;
        let yarn = YarnSpec { factor: 4.0, orig_ctx: 32, beta_fast: 32.0, beta_slow: 1.0 };
        let mut x = [1.0f32, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        rope_neox_yarn(&mut x, 1, 8, 1, 10_000.0, yarn);
        let esperado = [
            -4.17541405f32,
            2.10577064,
            3.39595164,
            4.55224034,
            4.03414418,
            6.88656734,
            7.97892086,
            9.11017383,
        ];
        for (a, b) in x.iter().zip(esperado.iter()) {
            assert!((a - b).abs() < 1e-4, "{a} vs {b}");
        }
        // En la posición 0 el ángulo es 0 y sólo queda el factor de magnitud.
        let m = 1.0 + 0.1 * libm::logf(16.0);
        let yarn16 = YarnSpec { factor: 16.0, orig_ctx: 8192, beta_fast: 32.0, beta_slow: 1.0 };
        let mut z = [3.0f32, -1.0, 0.5, 2.0];
        rope_neox_yarn(&mut z, 1, 4, 0, 500_000.0, yarn16);
        for (a, b) in z.iter().zip([3.0f32, -1.0, 0.5, 2.0]) {
            assert!((a - b * m).abs() < 1e-5, "{a} vs {}", b * m);
        }
    }
}
