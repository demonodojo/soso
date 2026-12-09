/* Un paso de la recurrencia Gated DeltaNet (Qwen3.5/3.6) en el decode, con el estado residente en VRAM.
 *
 * Es `gdn_step` de crates/soso-llm-core/src/arch.rs, cabeza a cabeza, y da el mismo resultado BIT A BIT:
 * cada producto y cada suma redondean por separado (`__fmul_rn`/`__fadd_rn` no se contraen a FMA) y en el
 * mismo orden de `i` que el bucle de la CPU. Así el decode puede alternar CPU y GPU, y comparar los dos,
 * sin que el texto cambie.
 *
 * Un hilo por columna `j` del estado de una cabeza de valor `vh`; un CTA lleva blockDim/d cabezas (el driver
 * lanza siempre 256 hilos: con d = 128, dos cabezas por CTA y n_v/2 CTAs). El estado de la cabeza es d×d,
 * fila `i` contigua: los hilos de un warp leen 32 columnas seguidas de la misma fila.
 *
 * `entrada`: q (n_k·d) · k (n_k·d) · v (n_v·d) · decay (n_v) · beta (n_v), ya con conv, SiLU, normas y
 * escala; las cabezas q/k se repiten en mosaico (kh = vh % n_k). `salida`: n_v·d, la salida de la
 * recurrencia SIN la norma ni la puerta (las pone la CPU). Sin memoria compartida: el QMD de Blackwell aún
 * no la programa, y q/k de una cabeza (1 KiB) se quedan en L1. */
extern "C" __global__ void gdn_paso(float *estado, const float *entrada, float *salida, int n_k, int n_v,
                                    int d)
{
    const int por_cta = (int)blockDim.x / d;
    const int vh = (int)blockIdx.x * por_cta + (int)threadIdx.x / d;
    const int j = (int)threadIdx.x % d;
    if (por_cta == 0 || vh >= n_v) {
        return;
    }
    const int kh = vh % n_k;
    const int qk_dim = n_k * d;
    const float *q = entrada + kh * d;
    const float *k = entrada + qk_dim + kh * d;
    const float *v = entrada + 2 * qk_dim + vh * d;
    const float g = entrada[2 * qk_dim + n_v * d + vh];
    const float beta = entrada[2 * qk_dim + n_v * d + n_v + vh];
    float *s = estado + (long)vh * d * d + j;

    float delta = 0.0f;
    for (int i = 0; i < d; i++) {
        delta = __fadd_rn(delta, __fmul_rn(s[(long)i * d], k[i]));
    }
    delta = __fmul_rn(__fsub_rn(v[j], __fmul_rn(g, delta)), beta);

    float o = 0.0f;
    for (int i = 0; i < d; i++) {
        const float ns = __fadd_rn(__fmul_rn(g, s[(long)i * d]), __fmul_rn(k[i], delta));
        s[(long)i * d] = ns;
        o = __fadd_rn(o, __fmul_rn(ns, q[i]));
    }
    salida[vh * d + j] = o;
}
