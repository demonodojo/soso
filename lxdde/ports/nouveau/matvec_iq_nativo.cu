/* matvec de i-quants y Q5_K para el driver nativo (GSP): y = W·x, W en VRAM tal como viene en el shard.
 *
 * Es el esquema MMVQ de llama.cpp (mmvq.cu), adaptado a cómo carga kernels el driver nativo:
 *  - `x` se cuantiza a int8 con una escala por cada 32 valores (como block_q8_1), una vez por CTA, en
 *    memoria compartida. llama.cpp lo hace con un kernel aparte; aquí cada lanzamiento cuesta mucho más que
 *    releer `x` de L2, y por eso cada CTA cubre muchas filas (ver `rpc`).
 *  - Los pesos se decodifican a enteros de 8 bits con signo (las rejillas de los i-quants caben: sus valores
 *    son < 64) y el producto va por `dp4a`: cuatro productos y la suma en una instrucción, y ni una
 *    conversión entero→float por elemento. Con la versión en f32 (un I2F y un FMA por peso) el kernel no
 *    llegaba ni de lejos al ancho de banda de la memoria: a 3 bits por peso hay mucho que decodificar por
 *    cada byte leído.
 *  - La escala del bloque de pesos y la de `x` se multiplican una vez por unidad de 32.
 *
 * Tipos (IQN_DTYPE): los ids de GGML 13 Q5_K, 17 IQ2_XS, 18 IQ3_XXS, 21 IQ3_S, 22 IQ2_S, 23 IQ4_XS y
 * 12 Q4_K, con el bloque de GGML tal cual; 14, que es el Q6_K **reordenado** de soso (216 B, no los 210 de GGML); y 8, que es el Q8_0 **de soso** (escala f32 + 32 int8 = 36 B,
 * no la f16 de GGML), donde van también los Q6_K, que gguf2som recuantiza a Q8_0.
 *
 * El resultado no es idéntico al de la decodificación en f32 de matvec_iq.cu: `x` pierde precisión al pasar a
 * 8 bits (lo mismo que en la CPU, que multiplica contra Q8_K, y que en llama.cpp). tools/gpu-iq/validar.py
 * compara los dos kernels en la GPU del host y mide la diferencia.
 *
 * Restricciones del driver nativo, que sube sólo el `.text` del cubin (y el banco 2):
 *  - Las tablas (rejillas, signos) no pueden ser `__device__` globales: llegan en un búfer de VRAM (`tab`,
 *    montado por gsp_bringup.c en el orden de IQN_OFF_*).
 *  - Nada de variables `__shared__`: NVRTC dejaría su dirección en `.nv.constant2` para que la reubique el
 *    cargador de CUDA. La memoria compartida se usa con direcciones absolutas en PTX en línea, desde
 *    IQN_SH0. Su tamaño lo pone el driver en el QMD según `cols` (IQN_SMEM): el cubin dice 0.
 *  - Sin `switch` sobre el tipo en registro (sería una tabla de saltos en `.nv.constant2`): un cubin por
 *    tipo, con el tipo como constante de compilación (IQN_DTYPE).
 *
 * Lanzamiento: 256 hilos = 8 warps. Cada CTA hace las filas [blockIdx.x·rpc, +rpc) con
 * rpc = ceil(rows / gridDim.x): el driver elige la rejilla (gsp_compute.c, `q_grid`), y el kernel vale para
 * cualquiera. `gridDim` sale del banco 0 (c[0x0][0xc]): el driver nativo tiene que escribirlo
 * (`gsp_compute_fill_qmd_grid`); en 0.3.81 no lo hacía y este kernel no calculaba ninguna fila. Un warp por fila; los lanes se reparten las unidades de 32 columnas.
 */

/* Desplazamientos de cada tabla en el búfer `tab`. Los u64 primero, para que queden alineados a 8. */
#define IQN_OFF_IQ2XS_GRID   0      /* u64[512]  */
#define IQN_OFF_IQ2S_GRID    4096   /* u64[1024] */
#define IQN_OFF_IQ3XXS_GRID  12288  /* u32[256]  */
#define IQN_OFF_IQ3S_GRID    13312  /* u32[512]  */
#define IQN_OFF_KSIGNS       15360  /* u8[128]   */
#define IQN_OFF_KMASK        15488  /* u8[8]     */
#define IQN_OFF_KVALUES      15496  /* i8[16]    */
#define IQN_TAB_BYTES        15512

/* Memoria compartida: `cols` bytes de x en int8 y luego una escala f32 por unidad de 32. gsp_compute.c
 * repite la cuenta (IQN_SMEM). */
#define IQN_SMEM(cols) ((cols) + ((cols) / 32) * 4)   /* por vector: ×ntok */

#ifndef IQN_DTYPE
#error "compila con -DIQN_DTYPE=<id GGML> (tools/gpu-iq/cubin.py)"
#endif

#ifdef IQN_HOST
/* Banco de pruebas en la GPU del host (tools/gpu-iq/validar.py): allí sí hay cargador de CUDA, y la memoria
 * compartida dinámica no empieza necesariamente en 0. */
extern __shared__ unsigned char iqn_dyn[];
__device__ __forceinline__ unsigned iqn_sh0(void)
{
    unsigned long long a;
    asm("cvta.to.shared.u64 %0, %1;" : "=l"(a) : "l"((unsigned long long)iqn_dyn));
    return (unsigned)a;
}
#else
__device__ __forceinline__ unsigned iqn_sh0(void)
{
    return 0u;
}
#endif

__device__ __forceinline__ void sh_st_u32(unsigned a, unsigned v)
{
    asm volatile("st.shared.u32 [%0], %1;" :: "r"(a), "r"(v) : "memory");
}

__device__ __forceinline__ void sh_st_f32(unsigned a, float v)
{
    asm volatile("st.shared.f32 [%0], %1;" :: "r"(a), "f"(v) : "memory");
}

__device__ __forceinline__ float sh_ld_f32(unsigned a)
{
    float v;
    asm volatile("ld.shared.f32 %0, [%1];" : "=f"(v) : "r"(a) : "memory");
    return v;
}

/* Los 32 int8 de `x` de una unidad, como 8 palabras de 4. */
__device__ __forceinline__ void sh_ld_x32(unsigned a, int *v)
{
    asm volatile("ld.shared.v4.u32 {%0, %1, %2, %3}, [%4];"
                 : "=r"(v[0]), "=r"(v[1]), "=r"(v[2]), "=r"(v[3]) : "r"(a) : "memory");
    asm volatile("ld.shared.v4.u32 {%0, %1, %2, %3}, [%4];"
                 : "=r"(v[4]), "=r"(v[5]), "=r"(v[6]), "=r"(v[7]) : "r"(a + 16u) : "memory");
}

__device__ __forceinline__ int dp4a(int a, int b, int c)
{
    int r;
    asm("dp4a.s32.s32 %0, %1, %2, %3;" : "=r"(r) : "r"(a), "r"(b), "r"(c));
    return r;
}

/* Los bloques de i-quants miden 98, 110, 82 o 74 bytes: sólo hay alineación de 2. */
__device__ __forceinline__ unsigned ld16(const unsigned char *p)
{
    return *(const unsigned short *)p;
}

__device__ __forceinline__ unsigned ld32a2(const unsigned char *p)
{
    return ld16(p) | (ld16(p + 2) << 16);
}

__device__ __forceinline__ float f16(unsigned h)
{
    float v;
    unsigned short s = (unsigned short)h;
    asm("cvt.f32.f16 %0, %1;" : "=f"(v) : "h"(s));
    return v;
}

/* 4 bits de signo → 4 bytes 0x00/0xff. Los cuatro sumandos de la multiplicación no se solapan: sin
 * acarreos. */
__device__ __forceinline__ unsigned mascara4(unsigned s)
{
    return (((s & 0xfu) * 0x00204081u) & 0x01010101u) * 0xffu;
}

__device__ __forceinline__ unsigned sh_ld_u32(unsigned a)
{
    unsigned v;
    asm volatile("ld.shared.u32 %0, [%1];" : "=r"(v) : "r"(a) : "memory");
    return v;
}

/* ksigns_iq2xs de ggml sin la tabla: los 7 bits y la paridad en el 8.º (el número de signos negativos es par). */
__device__ __forceinline__ unsigned ksig7(unsigned i)
{
    return i | ((__popc(i) & 1u) << 7);
}

/* Rejilla (4 bytes sin signo, < 128) con los signos aplicados, como 4 int8. */
__device__ __forceinline__ int con_signo(unsigned g, unsigned s4)
{
    /* (g ^ m) − m byte a byte, sin `__vsub4` (que sm_86 emula con varias instrucciones): con m = 0xff el byte pasa a
     * 255 − g y se le suma 1; como los bytes de todas las rejillas están en 1..127, la suma no acarrea al siguiente. */
    unsigned b = ((s4 & 0xfu) * 0x00204081u) & 0x01010101u;
    return (int)((g ^ (b * 0xffu)) + b);
}

/* Pesos de la unidad `u` (32) de una fila, decodificados a 8 palabras de 4 int8 (`wq`, en el orden de las 8
 * palabras de `x`), y sus factores: el valor de la unidad contra los int8 de `x` (`xv`) es
 *   f[0]·Σ dp4a(wq[0..4], xv[0..4]) + f[1]·Σ dp4a(wq[4..8], xv[4..8]) − f[2]·Σ x8
 * (f[2] sólo en Q4_K/Q5_K, el mínimo del bloque). Se decodifica una vez por unidad y se multiplica por los
 * `ntok` vectores: el matmul de varios tokens lee y decodifica los pesos una sola vez. `w` apunta a la fila. */
__device__ __forceinline__ void decodificar(const unsigned char *w, int u, const unsigned char *tab,
                                            const unsigned *kv, int *wq, float *f, unsigned gsh = 0u)
{
    int sb = u >> 3;
    int ib = u & 7;
    f[2] = 0.0f;
#if IQN_DTYPE == 18 /* IQ3_XXS: d, qs[64], 8 × u32 (signos 4×7 bits, escala 4 bits) */
    const unsigned char *b = w + (long)sb * 98;
    const unsigned *grid = (const unsigned *)(tab + IQN_OFF_IQ3XXS_GRID);
    unsigned aux = ld32a2(b + 66 + 4 * ib);
#pragma unroll
    for (int l = 0; l < 4; l++) {
        unsigned q = ld16(b + 2 + 8 * ib + 2 * l);
        unsigned sg = ksig7((aux >> (7 * l)) & 127u);
        const unsigned g0 = gsh ? sh_ld_u32(gsh + 4u * (q & 0xffu)) : grid[q & 0xffu];
        const unsigned g1 = gsh ? sh_ld_u32(gsh + 4u * (q >> 8)) : grid[q >> 8];
        wq[2 * l] = con_signo(g0, sg);
        wq[2 * l + 1] = con_signo(g1, sg >> 4);
    }
    f[0] = f[1] = f16(ld16(b)) * (0.5f + (float)(aux >> 28)) * 0.5f;
#elif IQN_DTYPE == 21 /* IQ3_S: d, qs[64], qh[8], signos[32], escalas[4] */
    const unsigned char *b = w + (long)sb * 110;
    const unsigned *grid = (const unsigned *)(tab + IQN_OFF_IQ3S_GRID);
    unsigned qh = b[66 + ib];
    unsigned sgn = ld32a2(b + 74 + 4 * ib);
#pragma unroll
    for (int l = 0; l < 4; l++) {
        unsigned q = ld16(b + 2 + 8 * ib + 2 * l);
        unsigned i1 = (q & 0xffu) | ((qh << (8 - 2 * l)) & 256u);
        unsigned i2 = (q >> 8) | ((qh << (7 - 2 * l)) & 256u);
        unsigned sg = sgn >> (8 * l);
        const unsigned g0 = gsh ? sh_ld_u32(gsh + 4u * i1) : grid[i1];
        const unsigned g1 = gsh ? sh_ld_u32(gsh + 4u * i2) : grid[i2];
        wq[2 * l] = con_signo(g0, sg);
        wq[2 * l + 1] = con_signo(g1, sg >> 4);
    }
    unsigned sc = (b[106 + (ib >> 1)] >> (4 * (ib & 1))) & 0xfu;
    f[0] = f[1] = f16(ld16(b)) * (float)(1 + 2 * (int)sc);
#elif IQN_DTYPE == 22 /* IQ2_S: d, qs[32] índices + qs[32] signos, qh[8], escalas[8] */
    const unsigned char *b = w + (long)sb * 82;
    const unsigned long long *grid = (const unsigned long long *)(tab + IQN_OFF_IQ2S_GRID);
    unsigned qh = b[66 + ib];
    unsigned qi = ld32a2(b + 2 + 4 * ib);
    unsigned sgn = ld32a2(b + 34 + 4 * ib);
#pragma unroll
    for (int l = 0; l < 4; l++) {
        unsigned idx = ((qi >> (8 * l)) & 0xffu) | ((qh << (8 - 2 * l)) & 0x300u);
        unsigned long long g = grid[idx];
        unsigned sg = sgn >> (8 * l);
        wq[2 * l] = con_signo((unsigned)g, sg);
        wq[2 * l + 1] = con_signo((unsigned)(g >> 32), sg >> 4);
    }
    unsigned sc = b[74 + ib];
    float d = f16(ld16(b)) * 0.25f;
    f[0] = d * (0.5f + (float)(sc & 0xfu));
    f[1] = d * (0.5f + (float)(sc >> 4));
#elif IQN_DTYPE == 17 /* IQ2_XS: d, u16 qs[32] (9 bits de rejilla + 7 de signos), escalas[8] */
    const unsigned char *b = w + (long)sb * 74;
    const unsigned long long *grid = (const unsigned long long *)(tab + IQN_OFF_IQ2XS_GRID);
#pragma unroll
    for (int l = 0; l < 4; l++) {
        unsigned q = ld16(b + 2 + 2 * (4 * ib + l));
        unsigned long long g = grid[q & 511u];
        unsigned sg = ksig7(q >> 9);
        wq[2 * l] = con_signo((unsigned)g, sg);
        wq[2 * l + 1] = con_signo((unsigned)(g >> 32), sg >> 4);
    }
    unsigned sc = b[66 + ib];
    float d = f16(ld16(b)) * 0.25f;
    f[0] = d * (0.5f + (float)(sc & 0xfu));
    f[1] = d * (0.5f + (float)(sc >> 4));
#elif IQN_DTYPE == 23 /* IQ4_XS: d, scales_h u16, scales_l[4], qs[128]; bloques de 136 B, alineados a 8 */
    const unsigned char *b = w + (long)sb * 136;
    unsigned sh = ld16(b + 2);
    int ls = (int)(((b[4 + (ib >> 1)] >> (4 * (ib & 1))) & 0xfu) | (((sh >> (2 * ib)) & 3u) << 4));
    const unsigned *qs = (const unsigned *)(b + 8 + 16 * ib);
#pragma unroll
    for (int j = 0; j < 4; j++) {
        unsigned q = qs[j];
        /* Búsqueda de 4 nibbles a la vez en la tabla de 16 int8 (kv[0..3]), como get_int_from_table_16. */
#pragma unroll
        for (int h = 0; h < 2; h++) {
            unsigned v = (q >> (4 * h)) & 0x0f0f0f0fu;
            unsigned t = v & 0x07070707u;
            t = (t | (t >> 4)) & 0x00ff00ffu;
            unsigned sel = (t & 0xffu) | ((t >> 8) & 0xff00u);
            unsigned lo = __byte_perm(kv[0], kv[1], sel);
            unsigned hi = __byte_perm(kv[2], kv[3], sel);
            unsigned m = ((v >> 3) & 0x01010101u) * 0xffu;
            wq[4 * h + j] = (int)((lo & ~m) | (hi & m));
        }
    }
    f[0] = f[1] = f16(ld16(b)) * (float)(ls - 32);
#elif IQN_DTYPE == 12 /* Q4_K: d, dmin, escalas[12], qs[128]; bloques de 144 B, alineados a 16 */
    const unsigned char *b = w + (long)sb * 144;
    const unsigned char *q6 = b + 4;
    unsigned sc, mn;
    if (ib < 4) {
        sc = q6[ib] & 63u;
        mn = q6[ib + 4] & 63u;
    } else {
        sc = (q6[ib + 4] & 0xfu) | ((q6[ib - 4] >> 6) << 4);
        mn = (q6[ib + 4] >> 4) | ((q6[ib] >> 6) << 4);
    }
    const unsigned *qs = (const unsigned *)(b + 16 + 32 * (ib >> 1));
    int alto = 4 * (ib & 1);
#pragma unroll
    for (int j = 0; j < 8; j++) {
        wq[j] = (int)((qs[j] >> alto) & 0x0f0f0f0fu);
    }
    f[0] = f[1] = f16(ld16(b)) * (float)sc;
    f[2] = f16(ld16(b + 2)) * (float)mn;
#elif IQN_DTYPE == 8 /* Q8_0 de soso: escala f32 + 32 int8 por unidad (36 B, alineados a 4) */
    const unsigned char *b = w + (long)u * 36;
    const int *qs = (const int *)(b + 4);
#pragma unroll
    for (int j = 0; j < 8; j++) {
        wq[j] = qs[j];
    }
    (void)sb;
    (void)ib;
    f[0] = f[1] = *(const float *)b;
#elif IQN_DTYPE == 13 /* Q5_K: d, dmin, escalas[12], qh[32], qs[128]; bloques de 176 B, alineados a 16 */
    const unsigned char *b = w + (long)sb * 176;
    const unsigned char *q6 = b + 4;
    unsigned sc, mn;
    if (ib < 4) {
        sc = q6[ib] & 63u;
        mn = q6[ib + 4] & 63u;
    } else {
        sc = (q6[ib + 4] & 0xfu) | ((q6[ib - 4] >> 6) << 4);
        mn = (q6[ib + 4] >> 4) | ((q6[ib] >> 6) << 4);
    }
    const unsigned *qh = (const unsigned *)(b + 16);
    const unsigned *qs = (const unsigned *)(b + 48 + 32 * (ib >> 1));
    int alto = 4 * (ib & 1);
#pragma unroll
    for (int j = 0; j < 8; j++) {
        wq[j] = (int)(((qs[j] >> alto) & 0x0f0f0f0fu) | (((qh[j] >> ib) & 0x01010101u) << 4));
    }
    f[0] = f[1] = f16(ld16(b)) * (float)sc;
    f[2] = f16(ld16(b + 2)) * (float)mn;
#elif IQN_DTYPE == 14 /* Q6_K reordenado de soso (sosomodel::iq::reordenar_q6_k): bloques de 216 B, alineados a 8 */
    /* Los 24 bytes de la unidad, seguidos en 24·ib: lo[16] (valor i en el nibble bajo de lo[i] y valor i+16 en el alto)
     * y hi[8] (los dos bits altos del valor 4k+b en el byte 4·(k&1)+b, bits 2·(k>>1)). Luego las 16 escalas i8 (dos por
     * unidad: una por cada 16 valores) y d. Los valores van de 0 a 63 y se les resta 32. */
    const unsigned char *b = w + (long)sb * 216;
    const unsigned long long *o = (const unsigned long long *)(b + 24 * ib);
    const unsigned long long l0 = __ldg(o), l1 = __ldg(o + 1), h = __ldg(o + 2);
    const unsigned lo[4] = {(unsigned)l0, (unsigned)(l0 >> 32), (unsigned)l1, (unsigned)(l1 >> 32)};
    const unsigned hi[2] = {(unsigned)h, (unsigned)(h >> 32)};
#pragma unroll
    for (int k = 0; k < 8; k++) {
        unsigned v = (k < 4 ? lo[k] : lo[k - 4] >> 4) & 0x0f0f0f0fu;
        v |= ((hi[k & 1] >> (2 * (k >> 1))) & 0x03030303u) << 4;
        wq[k] = (int)__vsub4(v, 0x20202020u);
    }
    const unsigned sc = ld16(b + 192 + 2 * ib);
    const float d = f16(ld16(b + 208));
    f[0] = d * (float)(signed char)(sc & 0xffu);
    f[1] = d * (float)(signed char)(sc >> 8);
#else
#error "IQN_DTYPE sin kernel"
#endif
}

/* Valor de una unidad ya decodificada contra los 32 int8 de un vector, con la escala de los pesos (no la de
 * `x`). */
__device__ __forceinline__ float producto(const int *wq, const float *f, const int *xv)
{
    int s0 = 0, s1 = 0;
#pragma unroll
    for (int j = 0; j < 4; j++) {
        s0 = dp4a(wq[j], xv[j], s0);
        s1 = dp4a(wq[4 + j], xv[4 + j], s1);
    }
    float r = f[0] * (float)s0 + f[1] * (float)s1;
#if IQN_DTYPE == 12 || IQN_DTYPE == 13
    int sx = 0;
#pragma unroll
    for (int j = 0; j < 8; j++) {
        sx = dp4a(0x01010101, xv[j], sx);
    }
    r -= f[2] * (float)sx;
#endif
    return r;
}

/* Tope de vectores por lanzamiento: los acumuladores van en registros. El driver lo repite (IQN_MAX_TOK). */
#define IQN_MAX_TOK 8

/* ntok = 0: `x` llega ya cuantizada, en el formato de `IQN_SMEM` pero en memoria global (int8[cols] y detrás
 * una escala f32 por unidad de 32), escrita por el kernel que la produce (los del grafo, dec_nativo.cu). Es lo
 * que hace llama.cpp (quantize_q8_1 una vez, y los mmvq leen de ahí): sin ella cada CTA cuantiza `x` entera
 * antes de leer un solo peso, y con `cols` grande (ffn_down) eso se come un tercio del tiempo. Un warp por
 * fila, sin memoria compartida: rejilla = ceil(rows / 8). */
__device__ __forceinline__ void matvec_xq(const unsigned char *__restrict__ w, const unsigned char *__restrict__ x,
                                          float *y, int rows, int cols, long row_bytes,
                                          const unsigned char *__restrict__ tab)
{
    const int units = cols >> 5;
    const int4 *xq = (const int4 *)x;
    const float *xd = (const float *)(x + cols);
    const int lane = (int)threadIdx.x & 31;
    const int row = (int)blockIdx.x * 8 + ((int)threadIdx.x >> 5);
    if (row >= rows) {
        return;
    }
    unsigned kv[4] = {0u, 0u, 0u, 0u};
#if IQN_DTYPE == 23
    {
        const unsigned *t = (const unsigned *)(tab + IQN_OFF_KVALUES);
        kv[0] = t[0];
        kv[1] = t[1];
        kv[2] = t[2];
        kv[3] = t[3];
    }
#endif
    const unsigned char *wr = w + (long)row * row_bytes;
    float acc = 0.0f;
    for (int u = lane; u < units; u += 32) {
        int wq[8];
        float f[3];
        decodificar(wr, u, tab, kv, wq, f);
        int4 a = __ldg(xq + 2 * u);
        int4 b = __ldg(xq + 2 * u + 1);
        int xv[8] = {a.x, a.y, a.z, a.w, b.x, b.y, b.z, b.w};
        acc += __ldg(xd + u) * producto(wq, f, xv);
    }
#pragma unroll
    for (int o = 16; o > 0; o >>= 1) {
        acc += __shfl_down_sync(0xffffffffu, acc, o);
    }
    if (lane == 0) {
        y[row] = acc;
    }
}

/* y[t·rows + r] = W[r]·x[t·cols ..] para t < ntok (ntok = 1 es el matvec de siempre). Memoria compartida:
 * los `ntok` vectores en int8 seguidos (cols bytes cada uno) y luego una escala f32 por unidad de 32 de
 * cada vector: IQN_SMEM(cols) · ntok. */
extern "C" __global__ void matvec_iq(const unsigned char *w, const float *x, float *y, int rows, int cols,
                                     long row_bytes, const unsigned char *tab, int ntok)
{
    if (ntok == 0) {
        matvec_xq(w, (const unsigned char *)x, y, rows, cols, row_bytes, tab);
        return;
    }
    const unsigned sh0 = iqn_sh0();
    const int units = cols >> 5;
    const unsigned sh_d = sh0 + (unsigned)(cols * ntok);
    const int warp = (int)threadIdx.x >> 5;
    const int lane = (int)threadIdx.x & 31;

    /* x → int8 con una escala por unidad: 8 lanes por unidad, 4 valores cada uno. `units` es múltiplo de 8
     * (cols lo es de 256), así que los cuatro grupos de un warp entran o salen del bucle juntos y los
     * `shfl` tienen a todos los lanes. Las unidades de los `ntok` vectores van seguidas: la `t` empieza en
     * t·units, y su `x` en t·cols, que es lo mismo que (t·units)·32. */
    {
        const int sub = lane & 7;
        const int total = units * ntok;
        for (int u = warp * 4 + (lane >> 3); u < total; u += 32) {
            float4 v = ((const float4 *)x)[u * 8 + sub];
            float a = fmaxf(fmaxf(fabsf(v.x), fabsf(v.y)), fmaxf(fabsf(v.z), fabsf(v.w)));
            a = fmaxf(a, __shfl_xor_sync(0xffffffffu, a, 1));
            a = fmaxf(a, __shfl_xor_sync(0xffffffffu, a, 2));
            a = fmaxf(a, __shfl_xor_sync(0xffffffffu, a, 4));
            float id = a > 0.0f ? 127.0f / a : 0.0f;
            unsigned p = ((unsigned)__float2int_rn(v.x * id) & 0xffu) |
                         (((unsigned)__float2int_rn(v.y * id) & 0xffu) << 8) |
                         (((unsigned)__float2int_rn(v.z * id) & 0xffu) << 16) |
                         ((unsigned)__float2int_rn(v.w * id) << 24);
            sh_st_u32(sh0 + (unsigned)(u * 32 + sub * 4), p);
            if (sub == 0) {
                /* La escala redondeada una sola vez (no `a * (1/127)`, que redondea dos). */
                sh_st_f32(sh_d + 4u * (unsigned)u, a / 127.0f);
            }
        }
    }
    __syncthreads();

    unsigned kv[4] = {0u, 0u, 0u, 0u};
#if IQN_DTYPE == 23
    {
        const unsigned *t = (const unsigned *)(tab + IQN_OFF_KVALUES);
        kv[0] = t[0];
        kv[1] = t[1];
        kv[2] = t[2];
        kv[3] = t[3];
    }
#endif

    const int rpc = (rows + (int)gridDim.x - 1) / (int)gridDim.x;
    const int r0 = (int)blockIdx.x * rpc;
    const int r1 = min(r0 + rpc, rows);
    for (int row = r0 + warp; row < r1; row += 8) {
        const unsigned char *wr = w + (long)row * row_bytes;
        float acc[IQN_MAX_TOK];
#pragma unroll
        for (int t = 0; t < IQN_MAX_TOK; t++) {
            acc[t] = 0.0f;
        }
        for (int u = lane; u < units; u += 32) {
            int wq[8];
            float f[3];
            decodificar(wr, u, tab, kv, wq, f);
#pragma unroll
            for (int t = 0; t < IQN_MAX_TOK; t++) {
                if (t < ntok) {
                    int xv[8];
                    const int ut = t * units + u;
                    sh_ld_x32(sh0 + 32u * (unsigned)ut, xv);
                    acc[t] += sh_ld_f32(sh_d + 4u * (unsigned)ut) * producto(wq, f, xv);
                }
            }
        }
#pragma unroll
        for (int t = 0; t < IQN_MAX_TOK; t++) {
            if (t < ntok) {
                float a = acc[t];
#pragma unroll
                for (int o = 16; o > 0; o >>= 1) {
                    a += __shfl_down_sync(0xffffffffu, a, o);
                }
                if (lane == 0) {
                    y[(long)t * rows + row] = a;
                }
            }
        }
    }
}

/* Los pesos de una unidad en dos tiempos para `matmul_iq`: los bytes en bruto (se piden a memoria global un paso antes
 * de usarlos, y su latencia se esconde tras los mma del paso en curso) y luego la misma decodificación que
 * `decodificar`. Sólo donde gana: en el host, sobre la mezcla de qwen27 a T=64, IQ3_XXS −5…−23 %, IQ3_S −6…−22 %,
 * Q8_0 −5 %; con Q4_K, IQ4_XS e IQ2 perdía un 3–9 % (más registros vivos durante los mma) y siguen como antes. */
#if IQN_DTYPE == 18 /* IQ3_XXS */
struct Crudo {
    unsigned d, q[4], aux;
};

__device__ __forceinline__ void cargar_c(const unsigned char *w, int u, Crudo &c)
{
    const unsigned char *b = w + (long)(u >> 3) * 98;
    const int ib = u & 7;
    c.d = ld16(b);
#pragma unroll
    for (int l = 0; l < 4; l++) {
        c.q[l] = ld16(b + 2 + 8 * ib + 2 * l);
    }
    c.aux = ld32a2(b + 66 + 4 * ib);
}

__device__ __forceinline__ void decodificar_c(const Crudo &c, const unsigned char *tab, unsigned gsh, const unsigned *kv,
                                              int *wq, float *f)
{
    (void)tab;
    (void)kv;
#pragma unroll
    for (int l = 0; l < 4; l++) {
        unsigned sg = ksig7((c.aux >> (7 * l)) & 127u);
        wq[2 * l] = con_signo(sh_ld_u32(gsh + 4u * (c.q[l] & 0xffu)), sg);
        wq[2 * l + 1] = con_signo(sh_ld_u32(gsh + 4u * (c.q[l] >> 8)), sg >> 4);
    }
    f[0] = f[1] = f16(c.d) * (0.5f + (float)(c.aux >> 28)) * 0.5f;
    f[2] = 0.0f;
}
#elif IQN_DTYPE == 21 /* IQ3_S */
struct Crudo {
    unsigned d, q[4], qh, sgn, sc;
};

__device__ __forceinline__ void cargar_c(const unsigned char *w, int u, Crudo &c)
{
    const unsigned char *b = w + (long)(u >> 3) * 110;
    const int ib = u & 7;
    c.d = ld16(b);
#pragma unroll
    for (int l = 0; l < 4; l++) {
        c.q[l] = ld16(b + 2 + 8 * ib + 2 * l);
    }
    c.qh = b[66 + ib];
    c.sgn = ld32a2(b + 74 + 4 * ib);
    c.sc = (b[106 + (ib >> 1)] >> (4 * (ib & 1))) & 0xfu;
}

__device__ __forceinline__ void decodificar_c(const Crudo &c, const unsigned char *tab, unsigned gsh, const unsigned *kv,
                                              int *wq, float *f)
{
    (void)tab;
    (void)kv;
#pragma unroll
    for (int l = 0; l < 4; l++) {
        unsigned i1 = (c.q[l] & 0xffu) | ((c.qh << (8 - 2 * l)) & 256u);
        unsigned i2 = (c.q[l] >> 8) | ((c.qh << (7 - 2 * l)) & 256u);
        unsigned sg = c.sgn >> (8 * l);
        wq[2 * l] = con_signo(sh_ld_u32(gsh + 4u * i1), sg);
        wq[2 * l + 1] = con_signo(sh_ld_u32(gsh + 4u * i2), sg >> 4);
    }
    f[0] = f[1] = f16(c.d) * (float)(1 + 2 * (int)c.sc);
    f[2] = 0.0f;
}
#elif IQN_DTYPE == 8 /* Q8_0 de soso */
struct Crudo {
    float d;
    int q[8];
};

__device__ __forceinline__ void cargar_c(const unsigned char *w, int u, Crudo &c)
{
    const unsigned char *b = w + (long)u * 36;
    c.d = *(const float *)b;
    const int *qs = (const int *)(b + 4);
#pragma unroll
    for (int j = 0; j < 8; j++) {
        c.q[j] = qs[j];
    }
}

__device__ __forceinline__ void decodificar_c(const Crudo &c, const unsigned char *tab, unsigned gsh, const unsigned *kv,
                                              int *wq, float *f)
{
    (void)tab;
    (void)gsh;
    (void)kv;
#pragma unroll
    for (int j = 0; j < 8; j++) {
        wq[j] = c.q[j];
    }
    f[0] = f[1] = c.d;
    f[2] = 0.0f;
}
#endif

/* ---------------------------------------------------------------------------------------------------------
 * matmul_iq: Y = W·Xᵀ para muchos tokens a la vez (el prefill), al estilo MMQ de llama.cpp (mmq.cuh).
 *
 * El matvec de varios vectores de arriba decodifica cada unidad de pesos una vez y la multiplica por hasta 8
 * vectores leídos de memoria compartida: por cada dp4a hay casi una carga, y con 8 tokens ya va limitado por
 * cálculo (en la ROG, 17408×5120 con 216 tokens tardaba 17 ms: 2 TFLOPS). Aquí cada CTA hace un mosaico de
 * 64 filas × 64 tokens con los tensor cores, como el MMQ de llama.cpp: una unidad de 32 columnas es justo la K de
 * `mma.sync.m16n8k32` (int8 × int8 → int32), y la suma entera de la unidad se escala después con el factor de
 * la fila y el del token. IQ2_S/IQ2_XS y Q6_K llevan dos escalas por unidad (una por cada 16 columnas): ahí son
 * dos `m16n8k16`. La versión anterior hacía lo mismo con dp4a y no pasaba de ~32 TOPS en el host.
 *
 * `x` llega ya cuantizada, como en `matvec_xq`, pero con `ntok` vectores seguidos: el del token t empieza en
 * t·(cols + cols/8) (int8[cols] y una escala f32 por cada 32). Así la escriben los kernels del grafo de
 * prefill (dec_nativo.cu). `y[t·rows + r]`.
 *
 * Rejilla: (ceil(rows/64), ceil(ntok/64)), 256 hilos. Memoria compartida (MMQ_SMEM bytes, la pone el driver):
 *   WQ  64 filas × (4 unidades × 32 B + 16)  pesos de un paso de K (128 columnas) ya decodificados a int8
 *   WF  64 × 4 × float4                     sus factores (f[0], f[1], f[2])
 *   XQ  64 tokens × (4 × 32 B + 16)         x del paso
 *   XF  64 tokens × (4 × float2 + 8 B)      escala de x y escala × Σx (para el mínimo de Q4_K/Q5_K)
 * Pasos de 128 columnas y no de 256: con ~25 KB caben 3 CTAs por SM y la decodificación de uno se solapa con
 * el cálculo de otro (en el host, ~10–15 % más rápido que con 256).
 * Los 16 B de relleno de WQ y XQ hacen que las 8 filas (o tokens) de un fragmento caigan en bancos distintos.
 * Cada warp lleva 32 filas × 16 tokens: 2 × 2 fragmentos de 16 × 8 (warp w: filas (w&1)·32, tokens (w>>1)·16).
 * Con el fragmento C de m16n8, el lane l tiene las filas g y g+8 (g = l/4) y los tokens 2·(l%4) y +1. */
/* Sólo para medir en el host (tools/gpu-iq/mmq_bench.py, IQN_EXTRA="-DMMQ_EXP=n"); el resultado no vale: 1 quita el
 * escalado de cada unidad (epílogo), 2 la decodificación de los pesos, 3 las dos cosas. */
#ifndef MMQ_EXP
#define MMQ_EXP 0
#endif
#define MMQ_F 64
/* Tokens por CTA: 128, lo que carga el driver (GSP_MMQ_FT y GSP_MMQ_SMEM de gsp_compute.h; el grafo de prefill de decode.rs
 * lanza PF_T = 128 tokens). Cada unidad decodificada sirve al doble de tokens que con 64: con el bloque de 128 y la carga
 * adelantada de los pesos, en el host el matmul de qwen27 por token baja un ~29 % respecto a 64 sin ella.
 * IQN_EXTRA="-DMMQ_FT=64" sólo para medir. */
#ifndef MMQ_FT
#define MMQ_FT 128
#endif
/* Fragmentos de 8 tokens por warp (8 warps: 2 en filas × 4 en tokens). */
#define MMQ_NT (MMQ_FT / 32)
#define MMQ_U 4
#define MMQ_WQ 0u
#define MMQ_WQ_PASO (MMQ_U * 32u + 16u)
#define MMQ_WF (MMQ_WQ + MMQ_F * MMQ_WQ_PASO)
#define MMQ_XQ (MMQ_WF + MMQ_F * MMQ_U * 16u)
#define MMQ_XQ_PASO (MMQ_U * 32u + 16u)
#define MMQ_XF (MMQ_XQ + MMQ_FT * MMQ_XQ_PASO)
#define MMQ_XF_PASO (MMQ_U * 8u + 8u)
#define MMQ_TAB (MMQ_XF + MMQ_FT * MMQ_XF_PASO)
/* La rejilla de IQ3_XXS (256 × u32) o IQ3_S (512 × u32), copiada a memoria compartida al empezar: la decodificación
 * hace 8 búsquedas por unidad y desde la L1 costaban ~10 % del kernel. Las de IQ2 (u64, 4 y 8 KB) se quedan en global. */
#define MMQ_TAB_BYTES 2048u
#define MMQ_SMEM (MMQ_TAB + MMQ_TAB_BYTES)

__device__ __forceinline__ void sh_st_v4(unsigned a, unsigned x, unsigned y, unsigned z, unsigned w)
{
    asm volatile("st.shared.v4.u32 [%0], {%1, %2, %3, %4};" :: "r"(a), "r"(x), "r"(y), "r"(z), "r"(w) : "memory");
}

__device__ __forceinline__ void sh_st_v2f(unsigned a, float x, float y)
{
    asm volatile("st.shared.v2.f32 [%0], {%1, %2};" :: "r"(a), "f"(x), "f"(y) : "memory");
}

__device__ __forceinline__ float4 sh_ld_v4f(unsigned a)
{
    float4 v;
    asm volatile("ld.shared.v4.f32 {%0, %1, %2, %3}, [%4];" : "=f"(v.x), "=f"(v.y), "=f"(v.z), "=f"(v.w) : "r"(a) : "memory");
    return v;
}

__device__ __forceinline__ float2 sh_ld_v2f(unsigned a)
{
    float2 v;
    asm volatile("ld.shared.v2.f32 {%0, %1}, [%2];" : "=f"(v.x), "=f"(v.y) : "r"(a) : "memory");
    return v;
}


/* D = A·B con A de 16 × 32 int8 (fila) y B de 32 × 8 int8 (columna), sin acumulador de entrada. */
__device__ __forceinline__ void mma_k32(int *d, const unsigned *a, const unsigned *b)
{
    asm volatile("mma.sync.aligned.m16n8k32.row.col.s32.s8.s8.s32 {%0, %1, %2, %3}, {%4, %5, %6, %7}, {%8, %9}, "
                 "{%10, %10, %10, %10};"
                 : "=r"(d[0]), "=r"(d[1]), "=r"(d[2]), "=r"(d[3])
                 : "r"(a[0]), "r"(a[1]), "r"(a[2]), "r"(a[3]), "r"(b[0]), "r"(b[1]), "r"(0));
}

/* Lo mismo con K = 16. */
__device__ __forceinline__ void mma_k16(int *d, unsigned a0, unsigned a1, unsigned b0)
{
    asm volatile("mma.sync.aligned.m16n8k16.row.col.s32.s8.s8.s32 {%0, %1, %2, %3}, {%4, %5}, {%6}, "
                 "{%7, %7, %7, %7};"
                 : "=r"(d[0]), "=r"(d[1]), "=r"(d[2]), "=r"(d[3])
                 : "r"(a0), "r"(a1), "r"(b0), "r"(0));
}

/* Entero a float sin I2F (que va a un cuarto de ritmo): exacto para |s| < 2^22, y una suma de 32 productos
 * int8 × int8 no pasa de 32·127·127 < 2^19. */
__device__ __forceinline__ float i2f(int s)
{
    return __int_as_float(s + 0x4B400000) - 12582912.0f;
}

extern "C" __global__ void matmul_iq(const unsigned char *w, const unsigned char *x, float *y, int rows, int cols,
                                     long row_bytes, const unsigned char *tab, int ntok)
{
    const unsigned sh0 = iqn_sh0();
    const int tid = (int)threadIdx.x;
    const int lane = tid & 31;
    const int warp = tid >> 5;
    const int g = lane >> 2;
    const int q4 = lane & 3;
    const int wr = (warp & 1) * 32;
    const int wt = (warp >> 1) * (MMQ_FT / 4);
    const int r0 = (int)blockIdx.x * MMQ_F;
    const int t0 = (int)blockIdx.y * MMQ_FT;
    const long xs = (long)cols + (cols >> 3);
    const int pasos = cols / (32 * MMQ_U);

    unsigned kv[4] = {0u, 0u, 0u, 0u};
#if IQN_DTYPE == 23
    {
        const unsigned *t = (const unsigned *)(tab + IQN_OFF_KVALUES);
        kv[0] = t[0];
        kv[1] = t[1];
        kv[2] = t[2];
        kv[3] = t[3];
    }
#endif

    /* acc[mt][nt][e]: fila wr + 16·mt + g + 8·(e/2), token wt + 8·nt + 2·q4 + (e%2). */
    float acc[2][MMQ_NT][4];
#pragma unroll
    for (int i = 0; i < 2; i++) {
#pragma unroll
        for (int j = 0; j < MMQ_NT; j++) {
#pragma unroll
            for (int e = 0; e < 4; e++) {
                acc[i][j][e] = 0.0f;
            }
        }
    }

    unsigned gsh = 0u;
#if IQN_DTYPE == 18 || IQN_DTYPE == 21
    {
#if IQN_DTYPE == 18
        const unsigned *g = (const unsigned *)(tab + IQN_OFF_IQ3XXS_GRID);
        const int n = 256;
#else
        const unsigned *g = (const unsigned *)(tab + IQN_OFF_IQ3S_GRID);
        const int n = 512;
#endif
        gsh = sh0 + MMQ_TAB;
        for (int i = tid; i < n; i += 256) {
            asm volatile("st.shared.u32 [%0], %1;" :: "r"(gsh + 4u * (unsigned)i), "r"(__ldg(g + i)) : "memory");
        }
        __syncthreads();
    }
#endif

#if (IQN_DTYPE == 18 || IQN_DTYPE == 21 || IQN_DTYPE == 8) && MMQ_U == 4 && MMQ_EXP == 0
#define MMQ_PREF 1
#else
#define MMQ_PREF 0
#endif
#if MMQ_PREF
    /* Lo que este hilo lee de memoria global en cada paso (una unidad de pesos y MMQ_NX de x, de los tokens
     * pf_fila + 64·k), pedido un paso antes. */
#define MMQ_NX (MMQ_FT * MMQ_U / 256)
    const int pf_fila = tid / MMQ_U;
    const int pf_u = tid % MMQ_U;
    const bool pf_w = r0 + pf_fila < rows;
    const unsigned char *pf_wf = w + (long)(r0 + pf_fila) * row_bytes;
    Crudo cw;
    int4 ca[MMQ_NX], cb[MMQ_NX];
    float cd[MMQ_NX];
    if (pf_w) {
        cargar_c(pf_wf, pf_u, cw);
    }
#pragma unroll
    for (int k = 0; k < MMQ_NX; k++) {
        ca[k] = cb[k] = make_int4(0, 0, 0, 0);
        cd[k] = 0.0f;
        if (t0 + pf_fila + 64 * k < ntok) {
            const unsigned char *xt = x + (long)(t0 + pf_fila + 64 * k) * xs;
            ca[k] = __ldg((const int4 *)(xt + pf_u * 32));
            cb[k] = __ldg((const int4 *)(xt + pf_u * 32 + 16));
            cd[k] = __ldg((const float *)(xt + cols) + pf_u);
        }
    }
#endif

    for (int p = 0; p < pasos; p++) {
#if MMQ_PREF
        {
            int wq[8] = {0, 0, 0, 0, 0, 0, 0, 0};
            float fw[3] = {0.0f, 0.0f, 0.0f};
            if (pf_w) {
                decodificar_c(cw, tab, gsh, kv, wq, fw);
            }
            const unsigned a = sh0 + MMQ_WQ + (unsigned)pf_fila * MMQ_WQ_PASO + (unsigned)pf_u * 32u;
            sh_st_v4(a, (unsigned)wq[0], (unsigned)wq[1], (unsigned)wq[2], (unsigned)wq[3]);
            sh_st_v4(a + 16u, (unsigned)wq[4], (unsigned)wq[5], (unsigned)wq[6], (unsigned)wq[7]);
            sh_st_v4(sh0 + MMQ_WF + (unsigned)(pf_fila * MMQ_U + pf_u) * 16u, __float_as_uint(fw[0]),
                     __float_as_uint(fw[1]), __float_as_uint(fw[2]), 0u);
#pragma unroll
            for (int k = 0; k < MMQ_NX; k++) {
                const unsigned tok = (unsigned)(pf_fila + 64 * k);
                const unsigned q = sh0 + MMQ_XQ + tok * MMQ_XQ_PASO + (unsigned)pf_u * 32u;
                sh_st_v4(q, (unsigned)ca[k].x, (unsigned)ca[k].y, (unsigned)ca[k].z, (unsigned)ca[k].w);
                sh_st_v4(q + 16u, (unsigned)cb[k].x, (unsigned)cb[k].y, (unsigned)cb[k].z, (unsigned)cb[k].w);
                /* Sin Σx: los tipos con mínimo (Q4_K, Q5_K) no van por aquí. */
                sh_st_v2f(sh0 + MMQ_XF + tok * MMQ_XF_PASO + (unsigned)pf_u * 8u, cd[k], 0.0f);
            }
        }
        __syncthreads();
        if (p + 1 < pasos) {
            const int ug = (p + 1) * MMQ_U + pf_u;
            if (pf_w) {
                cargar_c(pf_wf, ug, cw);
            }
#pragma unroll
            for (int k = 0; k < MMQ_NX; k++) {
                if (t0 + pf_fila + 64 * k < ntok) {
                    const unsigned char *xt = x + (long)(t0 + pf_fila + 64 * k) * xs;
                    ca[k] = __ldg((const int4 *)(xt + ug * 32));
                    cb[k] = __ldg((const int4 *)(xt + ug * 32 + 16));
                    cd[k] = __ldg((const float *)(xt + cols) + ug);
                }
            }
        }
#else
        /* Pesos: 64 filas × MMQ_U unidades, MMQ_U/4 por hilo. */
#pragma unroll
        for (int k = 0; k < MMQ_U / 4; k++) {
            const int it = tid + 256 * k;
            const int fila = it / MMQ_U;
            const int u = it % MMQ_U;
            const int r = r0 + fila;
            int wq[8] = {0, 0, 0, 0, 0, 0, 0, 0};
            float fw[3] = {0.0f, 0.0f, 0.0f};
            if (r < rows) {
#if MMQ_EXP == 2 || MMQ_EXP == 3
                wq[0] = r ^ u; wq[5] = p; fw[0] = 1.0f;
#else
                decodificar(w + (long)r * row_bytes, p * MMQ_U + u, tab, kv, wq, fw, gsh);
#endif
            }
            const unsigned a = sh0 + MMQ_WQ + (unsigned)fila * MMQ_WQ_PASO + (unsigned)u * 32u;
            sh_st_v4(a, (unsigned)wq[0], (unsigned)wq[1], (unsigned)wq[2], (unsigned)wq[3]);
            sh_st_v4(a + 16u, (unsigned)wq[4], (unsigned)wq[5], (unsigned)wq[6], (unsigned)wq[7]);
            sh_st_v4(sh0 + MMQ_WF + (unsigned)(fila * MMQ_U + u) * 16u, __float_as_uint(fw[0]),
                     __float_as_uint(fw[1]), __float_as_uint(fw[2]), 0u);
        }
        /* x: MMQ_FT tokens × MMQ_U unidades, MMQ_FT·MMQ_U/256 por hilo. */
#pragma unroll
        for (int k = 0; k < MMQ_FT * MMQ_U / 256; k++) {
            const int it = tid + 256 * k;
            const int tok = it / MMQ_U;
            const int u = it % MMQ_U;
            const int t = t0 + tok;
            int4 a = make_int4(0, 0, 0, 0), b = make_int4(0, 0, 0, 0);
            float d = 0.0f;
            if (t < ntok) {
                const unsigned char *xt = x + (long)t * xs;
                const int ug = p * MMQ_U + u;
                a = __ldg((const int4 *)(xt + ug * 32));
                b = __ldg((const int4 *)(xt + ug * 32 + 16));
                d = __ldg((const float *)(xt + cols) + ug);
            }
            float dsx = 0.0f;
#if IQN_DTYPE == 12 || IQN_DTYPE == 13
            {
                int sx = dp4a(0x01010101, a.x, 0);
                sx = dp4a(0x01010101, a.y, sx);
                sx = dp4a(0x01010101, a.z, sx);
                sx = dp4a(0x01010101, a.w, sx);
                sx = dp4a(0x01010101, b.x, sx);
                sx = dp4a(0x01010101, b.y, sx);
                sx = dp4a(0x01010101, b.z, sx);
                sx = dp4a(0x01010101, b.w, sx);
                dsx = d * (float)sx;
            }
#endif
            const unsigned q = sh0 + MMQ_XQ + (unsigned)tok * MMQ_XQ_PASO + (unsigned)u * 32u;
            sh_st_v4(q, (unsigned)a.x, (unsigned)a.y, (unsigned)a.z, (unsigned)a.w);
            sh_st_v4(q + 16u, (unsigned)b.x, (unsigned)b.y, (unsigned)b.z, (unsigned)b.w);
            sh_st_v2f(sh0 + MMQ_XF + (unsigned)tok * MMQ_XF_PASO + (unsigned)u * 8u, d, dsx);
        }
        __syncthreads();
#endif

#pragma unroll
        for (int u = 0; u < MMQ_U; u++) {
            /* Fragmentos B (x) de los dos grupos de 8 tokens y sus escalas. */
            unsigned bx[MMQ_NT][2];
            float2 xf[MMQ_NT][2];
#pragma unroll
            for (int nt = 0; nt < MMQ_NT; nt++) {
                const unsigned tok = (unsigned)(wt + 8 * nt + g);
                const unsigned base = sh0 + MMQ_XQ + tok * MMQ_XQ_PASO + (unsigned)u * 32u + 4u * (unsigned)q4;
                bx[nt][0] = sh_ld_u32(base);
                bx[nt][1] = sh_ld_u32(base + 16u);
#pragma unroll
                for (int e = 0; e < 2; e++) {
                    const unsigned tk = (unsigned)(wt + 8 * nt + 2 * q4 + e);
                    xf[nt][e] = sh_ld_v2f(sh0 + MMQ_XF + tk * MMQ_XF_PASO + (unsigned)u * 8u);
                }
            }
#pragma unroll
            for (int mt = 0; mt < 2; mt++) {
                unsigned aw[4];
                float4 fw[2];
#pragma unroll
                for (int h = 0; h < 2; h++) {
                    const unsigned fila = (unsigned)(wr + 16 * mt + g + 8 * h);
                    const unsigned base = sh0 + MMQ_WQ + fila * MMQ_WQ_PASO + (unsigned)u * 32u + 4u * (unsigned)q4;
                    aw[h] = sh_ld_u32(base);
                    aw[2 + h] = sh_ld_u32(base + 16u);
                    fw[h] = sh_ld_v4f(sh0 + MMQ_WF + (fila * MMQ_U + (unsigned)u) * 16u);
                }
#pragma unroll
                for (int nt = 0; nt < MMQ_NT; nt++) {
#if IQN_DTYPE == 17 || IQN_DTYPE == 22 || IQN_DTYPE == 14
                    int s0[4], s1[4];
                    mma_k16(s0, aw[0], aw[1], bx[nt][0]);
                    mma_k16(s1, aw[2], aw[3], bx[nt][1]);
#pragma unroll
                    for (int e = 0; e < 4; e++) {
                        const float4 f = fw[e >> 1];
                        acc[mt][nt][e] += xf[nt][e & 1].x * (f.x * i2f(s0[e]) + f.y * i2f(s1[e]));
                    }
#else
                    int sv[4];
                    mma_k32(sv, aw, bx[nt]);
#pragma unroll
                    for (int e = 0; e < 4; e++) {
                        const float4 f = fw[e >> 1];
                        const float2 xe = xf[nt][e & 1];
#if MMQ_EXP == 1 || MMQ_EXP == 3
                        acc[mt][nt][e] += i2f(sv[e]);
#elif IQN_DTYPE == 12 || IQN_DTYPE == 13
                        acc[mt][nt][e] += xe.x * f.x * i2f(sv[e]) - f.z * xe.y;
#else
                        acc[mt][nt][e] += xe.x * f.x * i2f(sv[e]);
#endif
                    }
#endif
                }
            }
        }
        __syncthreads();
    }

#pragma unroll
    for (int mt = 0; mt < 2; mt++) {
#pragma unroll
        for (int nt = 0; nt < MMQ_NT; nt++) {
#pragma unroll
            for (int e = 0; e < 4; e++) {
                const int r = r0 + wr + 16 * mt + g + 8 * (e >> 1);
                const int t = t0 + wt + 8 * nt + 2 * q4 + (e & 1);
                if (r < rows && t < ntok) {
                    y[(long)t * rows + r] = acc[mt][nt][e];
                }
            }
        }
    }
}
