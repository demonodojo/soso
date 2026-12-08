/* matvec de i-quants y Q5_K para el driver nativo (GSP): y = W·x, W en VRAM tal como viene en el shard.
 *
 * La decodificación NO se escribe aquí: tools/gpu-iq/cubin.py copia de matvec_iq.cu (el kernel del camino
 * CUDA, ya validado contra la CPU) el trozo entre `#define IQ_GGML_Q5_K` y el kernel `iq_matvec`, y lo pega
 * en el marcador de abajo. Así hay una sola decodificación de GPU, y matvec_iq.cu no cambia (su hash está
 * fijado en crates/soso-llm-api/build.rs).
 *
 * Dos diferencias con `iq_matvec`, las dos por cómo carga kernels el driver nativo:
 *  - Las tablas (rejillas, signos) no pueden ser `__device__` globales: el driver sube sólo el `.text` del
 *    cubin, sin reubicar datos. Llegan en un búfer de VRAM (`tab`, montado por gsp_bringup.c con el mismo
 *    orden que IQN_OFF_*), y los nombres de las tablas son macros sobre un puntero en memoria compartida.
 *  - `x` va a memoria compartida estática (el QMD no lleva tamaño dinámico) si cabe; si no, se lee de
 *    global, que ya está en VRAM (ver `x_vram_va` en gsp_compute.h).
 *
 * Lanzamiento: 256 hilos = 8 warps = 8 filas por CTA (G6_ROWS_PER_CTA), grid = ceil(rows / 8).
 * Un cubin por tipo (`IQN_DTYPE` = identificador de GGML: 13 Q5_K, 17 IQ2_XS, 18 IQ3_XXS, 21 IQ3_S,
 * 22 IQ2_S, 23 IQ4_XS); el driver los llama `matvec_iq<id>`.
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

/* Memoria compartida sin símbolos: [0, 8) el puntero a las tablas y desde 8 `x`, con direcciones absolutas
 * de la ventana compartida en PTX en línea. Cualquier variable `__shared__` —estática o `extern`— hace que
 * NVRTC deje su dirección en `.nv.constant2` para que la reubique el cargador de CUDA, y el driver nativo
 * sólo sube el `.text`. El tamaño (IQN_SHARED_BYTES) lo pone el driver en el QMD: el cubin dice 0. */
__device__ __forceinline__ const unsigned char *iqn_tab_ld(void)
{
    unsigned long long p;
    asm volatile("ld.shared.u64 %0, [%1];" : "=l"(p) : "r"(0u) : "memory");
    return (const unsigned char *)p;
}

__device__ __forceinline__ void iqn_sh_st(unsigned a, float v)
{
    asm volatile("st.shared.f32 [%0], %1;" :: "r"(a), "f"(v) : "memory");
}

__device__ __forceinline__ float iqn_sh_ld(unsigned a)
{
    float v;
    asm volatile("ld.shared.f32 %0, [%1];" : "=f"(v) : "r"(a) : "memory");
    return v;
}

#define iqn_tab (iqn_tab_ld())
#define IQ2XS_GRID_D   ((const unsigned long long *)(iqn_tab + IQN_OFF_IQ2XS_GRID))
#define IQ2S_GRID_D    ((const unsigned long long *)(iqn_tab + IQN_OFF_IQ2S_GRID))
#define IQ3XXS_GRID_D  ((const unsigned int *)(iqn_tab + IQN_OFF_IQ3XXS_GRID))
#define IQ3S_GRID_D    ((const unsigned int *)(iqn_tab + IQN_OFF_IQ3S_GRID))
#define KSIGNS_IQ2XS_D ((const unsigned char *)(iqn_tab + IQN_OFF_KSIGNS))
#define KMASK_IQ2XS_D  ((const unsigned char *)(iqn_tab + IQN_OFF_KMASK))
#define KVALUES_IQ4NL_D ((const signed char *)(iqn_tab + IQN_OFF_KVALUES))

/*@IQ_UNIDAD@*/

/* `x` en shared con relleno de 33 floats por unidad de 32 (sin conflictos de banco), hasta 4096 columnas. */
#define IQN_X_SHARED_COLS 4096
#define IQN_SHARED_BYTES (8 + (IQN_X_SHARED_COLS / 32) * 33 * 4)  /* 16904; gsp_compute.c lo repite */

#ifndef IQN_DTYPE
#error "compila con -DIQN_DTYPE=<id GGML> (tools/gpu-iq/cubin.py)"
#endif

/* Un cubin por tipo, con el tipo como constante de compilación: con el `dtype` en registro NVRTC compila
 * el `switch` de `iq_unidad` a una tabla de saltos en `.nv.constant2`, y el driver sólo sube el `.text`.
 * Ni una cadena de `if` lo evita: LLVM funde los bucles en uno y vuelve a poner el `switch` dentro. */
extern "C" __global__ void matvec_iq(const unsigned char *w, const float *x, float *y, int rows, int cols,
                                     long row_bytes, const unsigned char *tab)
{
    int en_shared = cols <= IQN_X_SHARED_COLS;

    if (threadIdx.x == 0) {
        asm volatile("st.shared.u64 [%0], %1;" :: "r"(0u), "l"((unsigned long long)tab) : "memory");
    }
    if (en_shared) {
        for (int i = (int)threadIdx.x; i < cols; i += (int)blockDim.x) {
            iqn_sh_st(8u + 4u * (unsigned)((i >> 5) * 33 + (i & 31)), x[i]);
        }
    }
    __syncthreads();
    int warp = (int)threadIdx.x >> 5;
    int lane = (int)threadIdx.x & 31;
    int row = (int)blockIdx.x * 8 + warp;
    if (row >= rows) {
        return;
    }
    const unsigned char *wr = w + (long)row * row_bytes;
    int units = cols >> 5;
    float acc = 0.0f;
    /* Los 32 valores de `x` de cada unidad pasan por registros (`xr`): `iq_unidad` quiere un puntero, y
     * a la memoria compartida sólo se llega con direcciones absolutas (ver `iqn_sh_ld`). */
    for (int u = lane; u < units; u += 32) {
        float xr[32];
        if (en_shared) {
#pragma unroll
            for (int j = 0; j < 32; j++) {
                xr[j] = iqn_sh_ld(8u + 4u * (unsigned)(u * 33 + j));
            }
        } else {
#pragma unroll
            for (int j = 0; j < 32; j++) {
                xr[j] = x[(long)u * 32 + j];
            }
        }
        acc += iq_unidad(IQN_DTYPE, wr, u, xr);
    }
    acc = iq_warp_sum(acc);
    if (lane == 0) {
        y[row] = acc;
    }
}
