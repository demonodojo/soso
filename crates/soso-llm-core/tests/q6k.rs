//! Q6_K reordenado de soso (`DTYPE_Q6_K`) en la CPU: el matvec da lo mismo que multiplicar por la descuantización del
//! bloque de GGML del que salió.
use sosomodel::iq::{dequant_q6_k, reordenar_q6_k, Q6_KS_BYTES, Q6_K_BYTES, QK_K};
use sosomodel::layout::DTYPE_Q6_K;

#[test]
fn matvec_q6_k_reordenado_en_cpu() {
    let (rows, cols) = (7usize, 512usize);
    let nb = cols / QK_K;
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    let mut azar = || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let mut ggml = vec![0u8; rows * nb * Q6_K_BYTES];
    for b in ggml.iter_mut() {
        *b = azar() as u8;
    }
    let mut soso = vec![0u8; rows * nb * Q6_KS_BYTES];
    let mut w = vec![0f32; rows * cols];
    for (i, (g, o)) in ggml.chunks_exact_mut(Q6_K_BYTES).zip(soso.chunks_exact_mut(Q6_KS_BYTES)).enumerate() {
        g[208..210].copy_from_slice(&0x2000u16.to_le_bytes()); // d = 0,0078125
        reordenar_q6_k(g, o);
        dequant_q6_k(g, &mut w[i * QK_K..(i + 1) * QK_K]);
    }
    let x: Vec<f32> = (0..cols).map(|i| ((i * 37 % 101) as f32 - 50.0) / 25.0).collect();
    let mut y = vec![0f32; rows];
    assert_eq!(sosomodel::dequant::row_bytes(DTYPE_Q6_K, cols), Some(nb * Q6_KS_BYTES));
    soso_llm_core::gemm::matvec_iq(DTYPE_Q6_K, &soso, rows, cols, &x, &mut y).unwrap();
    for r in 0..rows {
        let esperado: f32 = w[r * cols..(r + 1) * cols].iter().zip(&x).map(|(a, b)| a * b).sum();
        assert!((y[r] - esperado).abs() <= 1e-3 * esperado.abs().max(1.0), "fila {r}: {} vs {esperado}", y[r]);
    }
}
