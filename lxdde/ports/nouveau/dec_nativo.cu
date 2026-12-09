/* Decode de UN token de Qwen3.5/3.6 entero en la GPU con el driver nativo (grafo): los kernels que van entre los matvec. Bloques de 256
 * hilos siempre (el QMD del driver no programa otra cosa). Los productos matriz×vector son `matvec_iq` (matvec_iq_nativo.cu) y la recurrencia
 * GDN es `gdn_paso` (gdn_paso.cu).
 *
 * La atención (dn_attn_*) y la conv (dn_gdn_conv) son las del decode residente de CUDA (matvec_iq.cu, dec_*), renombradas; el resto es
 * propio porque la recurrencia de aquí es otra. Las posiciones viven en memoria (`dyn[0] = pos`, `dyn[1] = pos + 1`): el grafo no cambia de un
 * token a otro. Las cuentas siguen a la CPU (arch.rs) pero no bit a bit: las reducciones van en otro orden.
 *
 * Sin datos globales ni bancos de constantes: tools/gpu-dec/cubin.py rechaza el cubin si los trae. */

#define AP_TILE 16
#define INFINITY __int_as_float(0x7f800000)

__device__ __forceinline__ float ap_f16(unsigned short h)
{
    float f;
    asm("cvt.f32.f16 %0, %1;" : "=f"(f) : "h"(h));
    return f;
}

__device__ __forceinline__ unsigned short mm_h(float f)
{
    unsigned short h;
    asm("cvt.rn.f16.f32 %0, %1;" : "=h"(h) : "f"(f));
    return h;
}

/* Suma sobre los 256 hilos del bloque; todos ven el resultado. `red` tiene 8 floats. */
__device__ __forceinline__ float dec_bsum256(float v, float *red)
{
    int tid = (int)threadIdx.x;
    for (int o = 16; o > 0; o >>= 1) {
        v += __shfl_xor_sync(0xffffffffu, v, o);
    }
    if ((tid & 31) == 0) {
        red[tid >> 5] = v;
    }
    __syncthreads();
    float r = 0.0f;
#pragma unroll
    for (int i = 0; i < 8; i++) {
        r += red[i];
    }
    __syncthreads();
    return r;
}

/* `x` de un matvec, ya cuantizada para `matvec_iq` con ntok = 0 (matvec_iq_nativo.cu): int8[n] y detrás una escala f32 por cada 32. La
 * cuenta es la que hace ese kernel cuando cuantiza él (escala max|v|/127, redondeo al par), así que el resultado no cambia; lo que cambia es
 * que se hace una vez y no en cada CTA del matvec. Cada lane de un warp entero trae uno de 32 valores seguidos: `i` es su índice
 * (i % 32 == lane). `q` nulo: nada. */
__device__ __forceinline__ void dn_cuant32(float v, signed char *q, int n, int i)
{
    float a = fabsf(v);
    for (int o = 16; o > 0; o >>= 1) {
        a = fmaxf(a, __shfl_xor_sync(0xffffffffu, a, o));
    }
    float id = a > 0.0f ? 127.0f / a : 0.0f;
    q[i] = (signed char)__float2int_rn(v * id);
    if ((i & 31) == 0) {
        ((float *)(q + n))[i >> 5] = a / 127.0f;
    }
}

/* y = x · 1/sqrt(mean(x²) + eps) · w (gemm.rs::rmsnorm). Un bloque. Con `q`, también cuantizada (n múltiplo de 32). Con `a`, antes
 * x += a (la suma del residuo que va siempre justo delante: un lanzamiento menos). */
extern "C" __global__ void dn_rmsnorm(float *x, const float *w, float *y, int n, float eps, signed char *q, const float *a)
{
    __shared__ float red[8];
    float ss = 0.0f;
    for (int i = (int)threadIdx.x; i < n; i += 256) {
        float v = x[i];
        if (a) {
            v += a[i];
            x[i] = v;
        }
        ss += v * v;
    }
    ss = dec_bsum256(ss, red);
    float sc = 1.0f / sqrtf(ss / (float)n + eps);
    for (int i = (int)threadIdx.x; i < n; i += 256) {
        float v = x[i] * sc * w[i];
        y[i] = v;
        if (q) {
            dn_cuant32(v, q, n, i);
        }
    }
}

/* a += b */
extern "C" __global__ void dn_add(float *a, const float *b, int n)
{
    int i = (int)blockIdx.x * 256 + (int)threadIdx.x;
    if (i < n) {
        a[i] += b[i];
    }
}

/* dst = src (la fila de embedding entra por memoria del sistema; los logits salen por ella). */
extern "C" __global__ void dn_copiar(float *dst, const float *src, int n)
{
    int i = (int)blockIdx.x * 256 + (int)threadIdx.x;
    if (i < n) {
        dst[i] = src[i];
    }
}

/* up = silu(gate) · up (gemm.rs::swiglu_inplace); con `q`, también cuantizada (n múltiplo de 32). */
extern "C" __global__ void dn_swiglu(float *up, const float *gate, int n, signed char *q)
{
    int i = (int)blockIdx.x * 256 + (int)threadIdx.x;
    if (i < n) {
        float g = gate[i];
        float v = (g / (1.0f + expf(-g))) * up[i];
        up[i] = v;
        if (q) {
            dn_cuant32(v, q, n, i);
        }
    }
}

extern "C" __global__ void dn_gdn_conv(float *cs, const float *qkv, const float *cw, float *up, int qkv_dim, int ker)
{
    int ch = (int)blockIdx.x * 256 + (int)threadIdx.x;
    if (ch >= qkv_dim) {
        return;
    }
    int prev = ker - 1;
    float acc = 0.0f;
    for (int k = 0; k < prev; k++) {
        acc += cw[(long)ch * ker + k] * cs[(long)k * qkv_dim + ch];
    }
    float x = qkv[ch];
    acc += cw[(long)ch * ker + prev] * x;
    up[ch] = acc / (1.0f + expf(-acc));
    for (int r = 0; r + 1 < prev; r++) {
        cs[(long)r * qkv_dim + ch] = cs[(long)(r + 1) * qkv_dim + ch];
    }
    if (prev > 0) {
        cs[(long)(prev - 1) * qkv_dim + ch] = x;
    }
}

/* Tras la conv: normas L2 de las cabezas q y k (q además escalada por 1/sqrt(d)) y, en el bloque 2·n_k, decay y beta de cada cabeza de valor
 * detrás de q·k·v, que es la entrada de `gdn_paso`. grid = 2·n_k + 1, d <= 256. */
extern "C" __global__ void dn_gdn_prep(float *up, const float *alpha, const float *braw, const float *dt, const float *a, int n_k, int n_v,
                                       int d, float eps)
{
    __shared__ float red[8];
    int b = (int)blockIdx.x;
    int tid = (int)threadIdx.x;
    if (b == 2 * n_k) {
        float *dec = up + (long)(2 * n_k + n_v) * d;
        for (int i = tid; i < n_v; i += 256) {
            float x = alpha[i] + dt[i];
            float sp = x > 20.0f ? x : log1pf(expf(x));
            dec[i] = expf(sp * a[i]);
            dec[n_v + i] = 1.0f / (1.0f + expf(-braw[i]));
        }
        return;
    }
    float *x = up + (long)b * d;
    float v = tid < d ? x[tid] : 0.0f;
    float ss = dec_bsum256(v * v, red);
    float inv = 1.0f / sqrtf(ss + eps);
    if (b < n_k) {
        inv *= 1.0f / sqrtf((float)d);
    }
    if (tid < d) {
        x[tid] = v * inv;
    }
}

/* Tras `gdn_paso`: norma RMS por cabeza con `nw` (d) y puerta silu(z). grid = n_v. Con `q`, la salida (n = n_v·d) también cuantizada
 * (d múltiplo de 32). */
extern "C" __global__ void dn_gdn_salida(float *o, const float *z, const float *nw, int d, float eps, signed char *q, int n)
{
    __shared__ float red[8];
    int h = (int)blockIdx.x;
    int tid = (int)threadIdx.x;
    float v = tid < d ? o[(long)h * d + tid] : 0.0f;
    float ss = dec_bsum256(v * v, red);
    float sc = 1.0f / sqrtf(ss / (float)d + eps);
    if (tid < d) {
        float g = z[(long)h * d + tid];
        float r = v * sc * nw[tid] * (g / (1.0f + expf(-g)));
        o[(long)h * d + tid] = r;
        if (q) {
            dn_cuant32(r, q, n, h * d + tid);
        }
    }
}

extern "C" __global__ void dn_attn_prep(const float *qf, const float *qnw, const float *knw, const float *kk, const float *vv, float *q_out,
                                         float *gate_out, unsigned short *Kc, unsigned short *Vc, unsigned short *kst, unsigned short *vst,
                                         const int *dyn, int heads, int kv_heads, int hd, int rope_n, float theta, float eps)
{
    __shared__ float red[8];
    __shared__ float xs[256];
    int b = (int)blockIdx.x;
    int tid = (int)threadIdx.x;
    int pos = dyn[0];
    int kv_dim = kv_heads * hd;
    int es_q = b < heads;
    float v = 0.0f, gt = 0.0f;
    if (tid < hd) {
        if (es_q) {
            v = qf[(long)b * 2 * hd + tid];
            gt = qf[(long)b * 2 * hd + hd + tid];
        } else {
            v = kk[(long)(b - heads) * hd + tid];
        }
    }
    float ss = dec_bsum256(v * v, red);
    float sc = rsqrtf(ss / (float)hd + eps);
    float xn = v * sc * (tid < hd ? (es_q ? qnw[tid] : knw[tid]) : 0.0f);
    xs[tid] = xn;
    __syncthreads();
    float out = xn;
    if (tid < rope_n) {
        int i = tid >> 1;
        float freq = powf(theta, -2.0f * (float)i / (float)rope_n);
        float ang = (float)pos * freq;
        float sn, cs;
        sincosf(ang, &sn, &cs);
        float a = xs[2 * i], bb = xs[2 * i + 1];
        out = (tid & 1) ? (a * sn + bb * cs) : (a * cs - bb * sn);
    }
    if (tid < hd) {
        if (es_q) {
            q_out[(long)b * hd + tid] = out;
            gate_out[(long)b * hd + tid] = gt;
        } else {
            int kh = b - heads;
            unsigned short kh16 = mm_h(out);
            Kc[(long)pos * kv_dim + kh * hd + tid] = kh16;
            kst[kh * hd + tid] = kh16;
            unsigned short vh16 = mm_h(vv[(long)kh * hd + tid]);
            Vc[(long)pos * kv_dim + kh * hd + tid] = vh16;
            vst[kh * hd + tid] = vh16;
        }
    }
}

extern "C" __global__ void dn_attn_split(const float *q, const unsigned short *K, const unsigned short *V, float *po, float *pml, const int *dyn,
                                          int heads, int kv_heads, int hd, int group, int chunk, int max_split)
{
    __shared__ float Qs[16][256];
    __shared__ float Ks[AP_TILE][256];
    __shared__ unsigned short Vs[AP_TILE][256];
    __shared__ float P[16][AP_TILE];
    __shared__ float mm[16], ll[16], alfa[16];
    int tid = (int)threadIdx.x;
    int kvh = (int)blockIdx.x;
    int sp = (int)blockIdx.y;
    int seq = dyn[1];
    int lo = sp * chunk;
    if (lo >= seq) {
        return;
    }
    int hi = lo + chunk < seq ? lo + chunk : seq;
    int kv_dim = kv_heads * hd;
    float inv = rsqrtf((float)hd);
    for (int qi = 0; qi < 16; qi++) {
        float v = 0.0f;
        if (qi < group && tid < hd) {
            v = q[(long)(kvh * group + qi) * hd + tid] * inv;
        }
        Qs[qi][tid] = v;
    }
    if (tid < 16) {
        mm[tid] = -INFINITY;
        ll[tid] = 0.0f;
    }
    float acc[16];
#pragma unroll
    for (int i = 0; i < 16; i++) {
        acc[i] = 0.0f;
    }
    __syncthreads();
    for (int t0 = lo; t0 < hi; t0 += AP_TILE) {
        for (int r = 0; r < AP_TILE; r++) {
            int pos = t0 + r;
            float kk = 0.0f;
            unsigned short vv = 0;
            if (pos < hi && tid < hd) {
                kk = ap_f16(K[(long)pos * kv_dim + (long)kvh * hd + tid]);
                vv = V[(long)pos * kv_dim + (long)kvh * hd + tid];
            }
            Ks[r][tid] = kk;
            Vs[r][tid] = vv;
        }
        __syncthreads();
        {
            int qi = tid >> 4, p = tid & 15;
            float s = -INFINITY;
            if (qi < group && t0 + p < hi) {
                float a = 0.0f;
                for (int d = 0; d < hd; d++) {
                    a += Qs[qi][d] * Ks[p][d];
                }
                s = a;
            }
            P[qi][p] = s;
        }
        __syncthreads();
        {
            int qi = (tid >> 5) * 2 + ((tid & 31) >> 4);
            int p = tid & 15;
            float s = P[qi][p];
            float mx = s;
            for (int o = 8; o > 0; o >>= 1) {
                mx = fmaxf(mx, __shfl_xor_sync(0xffffffffu, mx, o, 16));
            }
            float mold = mm[qi];
            float mnew = fmaxf(mold, mx);
            float al = 1.0f, pe = 0.0f;
            if (mnew != -INFINITY) {
                al = (mold == -INFINITY) ? 0.0f : expf(mold - mnew);
                pe = (s == -INFINITY) ? 0.0f : expf(s - mnew);
            }
            float sum = pe;
            for (int o = 8; o > 0; o >>= 1) {
                sum += __shfl_xor_sync(0xffffffffu, sum, o, 16);
            }
            P[qi][p] = pe;
            if (p == 0) {
                ll[qi] = ll[qi] * al + sum;
                mm[qi] = mnew;
                alfa[qi] = al;
            }
        }
        __syncthreads();
        if (tid < hd) {
#pragma unroll
            for (int qi = 0; qi < 16; qi++) {
                acc[qi] *= alfa[qi];
            }
            for (int p = 0; p < AP_TILE; p++) {
                float v = ap_f16(Vs[p][tid]);
#pragma unroll
                for (int qi = 0; qi < 16; qi++) {
                    acc[qi] += P[qi][p] * v;
                }
            }
        }
        __syncthreads();
    }
    if (tid < hd) {
        for (int qi = 0; qi < group; qi++) {
            po[(((long)kvh * max_split + sp) * 16 + qi) * 256 + tid] = acc[qi];
        }
    }
    if (tid < group) {
        pml[(((long)kvh * max_split + sp) * 16 + tid) * 2] = mm[tid];
        pml[(((long)kvh * max_split + sp) * 16 + tid) * 2 + 1] = ll[tid];
    }
}

/* Con `q`, la salida (n = heads·hd) también cuantizada (hd múltiplo de 32). */
extern "C" __global__ void dn_attn_combine(const float *po, const float *pml, const float *gate, float *att, const int *dyn, int kv_heads, int group,
                                            int hd, int chunk, int max_split, signed char *q, int n)
{
    int head = (int)blockIdx.x;
    int tid = (int)threadIdx.x;
    int kvh = head / group, qi = head % group;
    int seq = dyn[1];
    int ns = (seq + chunk - 1) / chunk;
    float M = -INFINITY;
    for (int s = 0; s < ns; s++) {
        float l = pml[(((long)kvh * max_split + s) * 16 + qi) * 2 + 1];
        if (l > 0.0f) {
            M = fmaxf(M, pml[(((long)kvh * max_split + s) * 16 + qi) * 2]);
        }
    }
    float o = 0.0f, L = 0.0f;
    for (int s = 0; s < ns; s++) {
        float l = pml[(((long)kvh * max_split + s) * 16 + qi) * 2 + 1];
        if (l <= 0.0f) {
            continue;
        }
        float w = expf(pml[(((long)kvh * max_split + s) * 16 + qi) * 2] - M);
        L += w * l;
        if (tid < hd) {
            o += w * po[(((long)kvh * max_split + s) * 16 + qi) * 256 + tid];
        }
    }
    if (tid < hd) {
        float g = gate[(long)head * hd + tid];
        float r = (L > 0.0f ? o / L : 0.0f) * (1.0f / (1.0f + expf(-g)));
        att[(long)head * hd + tid] = r;
        if (q) {
            dn_cuant32(r, q, n, head * hd + tid);
        }
    }
}
