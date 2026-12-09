/* G4f/G5: lanzamiento compute (QMD en sysmem + SEND_PCAS). Ver gsp_compute.h. */
#ifndef GSP_COMPUTE_H
#define GSP_COMPUTE_H

#include "gsp_ce.h"
#include "gsp_chan.h"
#include "gsp_chip.h"
#include "gsp_sass.h"

/* Derivadas de `GSP_VA_BASE` (gsp_vmm.h). Estaban escritas enteras con la base
 * repetida, y cuando la base tuvo que bajar de 1 TiB a 512 GiB por el límite de
 * 40 bits del GPFIFO, tres de estas cinco se habrían quedado apuntando a la
 * antigua sin que nada se quejara. */
#define G4F_SASS_VA   (GSP_VA_BASE + 0x1000ull)      /* VRAM: blob SASS de saxpy */
#define G5_SASS_VA    (GSP_VA_BASE + 0x2000ull)      /* VRAM: blob SASS de matvec */
/* Los kernels cuantizados van a 64 KiB de separación y no a 4 KiB como los dos de
 * arriba. No es simetría rota por gusto: `matvec_q4k` son 6400 bytes (decodificar
 * escalas de 6 bits y nibbles cuesta código) y con el hueco de una página pisaría al
 * vecino. Todo esto vive dentro de los 2 MiB de VRAM que `G4D_VA_BASE` mapea, y
 * `gsp_compute_init` comprueba que ningún blob se sale de su hueco. */
#define G7_SASS_VA    (GSP_VA_BASE + 0x10000ull)     /* VRAM: blob SASS de matvec_q4k */
#define G8_SASS_VA    (GSP_VA_BASE + 0x20000ull)     /* VRAM: blob SASS de matvec_q80 */
#define G9_SASS_VA    (GSP_VA_BASE + 0x30000ull)     /* VRAM: blob SASS de matmul */
#define G10_SASS_VA   (GSP_VA_BASE + 0x40000ull)     /* VRAM: blob SASS de softmax_rows */
#define G11_SASS_VA   (GSP_VA_BASE + 0x50000ull)     /* VRAM: blob SASS de layernorm_rows */
#define G12_SASS_VA   (GSP_VA_BASE + 0x60000ull)     /* VRAM: blob SASS de gprim (escena 2D) */
#define G_SASS_SLOT   0x10000ull                     /* hueco de los kernels cuantizados */
/* VRAM: los ocho `matvec_iq<id>` (MMVQ: i-quants, Q4_K, Q5_K y Q8_0), uno cada
 * G13_IQ_SLOT, con su banco 2 detrás del código. Acaba en +0xB0000, dentro del
 * bloque de 2 MiB y antes de la autoprueba 3D (+0x100000). */
#define G13_SASS_VA   (GSP_VA_BASE + 0x70000ull)
/* VRAM: `gdn_paso` (recurrencia GDN del decode), justo detrás de los `matvec_iq`. */
#define G14_SASS_VA   (GSP_VA_BASE + 0xB0000ull)
/* VRAM: los kernels del decode nativo (dec_nativo.cu), seguidos y alineados a 4 KiB,
 * hasta la autoprueba 3D (+0x100000). */
#define G15_SASS_VA   (GSP_VA_BASE + 0xC0000ull)
#define G15_SASS_FIN  (GSP_VA_BASE + 0x100000ull)
/* VRAM: los nueve `matmul_iq<id>` (MMQ por mosaicos del prefill), uno cada G13_IQ_SLOT,
 * detrás de la autoprueba 3D (+0x100000, 16 KiB). Acaba en +0x158000. */
#define G16_SASS_VA   (GSP_VA_BASE + 0x110000ull)
/* VRAM: los `matvec_iq<id>` que no caben en G13 (del noveno en adelante: Q6_K), uno cada
 * G13_IQ_SLOT, detrás de los `matmul_iq` y dentro del bloque de 2 MiB. */
#define G17_SASS_VA   (GSP_VA_BASE + 0x160000ull)
#define GSP_IQ_EN_G13 8u
/* Memoria compartida de `matmul_iq` (MMQ_SMEM en matvec_iq_nativo.cu). */
/* Tokens por CTA de matmul_iq (MMQ_FT del .cu). */
#define GSP_MMQ_FT    128u
#define GSP_MMQ_SMEM  (64u * (4u * 32u + 16u) + 64u * 4u * 16u + GSP_MMQ_FT * (4u * 32u + 16u) + GSP_MMQ_FT * (4u * 8u + 8u) + 2048u)
#define GSP_DEC_NK    16u
/* Ids de kernel de un grafo (`gsp_compute_grafo_kernel`): 0 = gdn_paso, 1.. = los de
 * dec_nativo.cu en el orden de tools/gpu-dec/cubin.py (KERNELS). */
#define GSP_GK_GDN_PASO 0u
#define GSP_GK_DEC0     1u
/* Grafo de lanzamientos (decode de un token entero): banco 0 + QMD por lanzamiento,
 * el pushbuffer que los encola y una ventana de E/S con la CPU. Se escribe una vez
 * y se reenvía cada token con una sola entrada de GPFIFO y una sola espera. En el
 * hueco libre entre G6_MMS y G6_SRC. */
#define G4F_GRAFO_VA      (GSP_VA_BASE + 0x30800000ull)
#define G4F_GRAFO_SIZE    0x800000u                 /* hasta G6_SRC_VA; la E/S (4,75 MiB) lleva 128 embeddings f32 y los logits */
#define G4F_GRAFO_MAX     1536u                     /* lanzamientos (G4F_LANZ_STRIDE c/u) */
#define G4F_GRAFO_PB_OFF  0x300000u
#define G4F_GRAFO_PB_SIZE 0x40000u
#define G4F_GRAFO_IO_OFF  0x340000u
#define G4F_GRAFO_IO_SIZE (G4F_GRAFO_SIZE - G4F_GRAFO_IO_OFF)
#define G13_IQ_SLOT   0x8000ull   /* el MMVQ de varios vectores pasa de 16 KiB */
#define GSP_IQ_NTIPOS 9u
/* VA del `matvec_iq` del tipo i (orden de `gsp_iq_tipos`). */
#define GSP_IQ_VA(i) ((i) < GSP_IQ_EN_G13 ? G13_SASS_VA + (uint64_t)(i) * G13_IQ_SLOT \
                                          : G17_SASS_VA + (uint64_t)((i) - GSP_IQ_EN_G13) * G13_IQ_SLOT)
/* Dtypes de soso (sosomodel::layout) que lleva `matvec_iq`. Aquí y no en
 * q4k_decode.h, que tiene el hash fijado en crates/soso-llm-api/build.rs. */
#define GSP_DTYPE_Q5_K    7u
#define GSP_DTYPE_IQ2_XS  8u
#define GSP_DTYPE_IQ2_S   9u
#define GSP_DTYPE_IQ3_XXS 10u
#define GSP_DTYPE_IQ3_S   11u
#define GSP_DTYPE_IQ4_XS  12u
#define GSP_DTYPE_Q6_K    13u   /* el reordenado de soso: bloques de 216 B */
/* Memoria compartida de `matvec_iq` para `cols` columnas: `x` en int8 y una escala
 * f32 por cada 32 (IQN_SMEM en matvec_iq_nativo.cu). Se programa en el QMD en cada
 * lanzamiento (`set_q_params`); el cubin declara 0 porque el kernel no usa símbolos
 * `__shared__`. GSP_IQ_SHARED_BYTES es el valor de arranque, el del tope de columnas
 * (32768 → 36 KiB). */
#define GSP_IQ_SMEM(cols) ((unsigned)(cols) + (unsigned)(cols) / 32u * 4u)
#define GSP_IQ_SHARED_BYTES GSP_IQ_SMEM(32768u)
/* Matmul de varios vectores (`gsp_compute_matmul_q_resident`): como mucho
 * GSP_IQ_MAX_TOK por lanzamiento (IQN_MAX_TOK del kernel) y la memoria compartida
 * de todos ellos bajo GSP_IQ_SMEM_MAX (el SM de Ampere da 100 KiB). */
#define GSP_IQ_MAX_TOK  8u
#define GSP_IQ_SMEM_MAX (96u * 1024u)
/* QMD v05 (384 B) dentro de `cp->data`; SEND_PCAS_A exige alineación >>8. */
#define G4F_QMD_OFF   0x1000u

/* Sysmem coherente propia del compute, detrás de los búferes del canal. La CPU
 * escribe aquí directamente: sin BAR1 no hay ventana a la VRAM, así que el
 * constant bank y los vectores viven en sysmem y se leen por la VA space. */
#define G4F_DATA_VA       (GSP_VA_BASE + 0x30000000ull)
#define G4F_DATA_SIZE     8192u
#define G4F_CBANK_OFF     0u        /* alineado a 64 B: lo exige ADDR_SHIFTED6 */
#define G4F_X_OFF         0x400u
#define G4F_Y_OFF         0x800u
#define G4F_SEM_OFF       0xc00u
#define G4F_SEM_STRIDE    16u
#define G4F_SEM_COUNT     16u
/* `sem_slot` de un QMD que no señaliza (los de en medio de un grafo). */
#define G4F_SEM_NINGUNO   0xffffffffu
#define G4F_SEM_SLOT(i)   (G4F_SEM_OFF + (unsigned)(i) * G4F_SEM_STRIDE)
#define G4F_MAX_N         256u      /* 1 KiB por vector */

/* Trozo con el que se copia un blob SASS a VRAM. Es la página de sysmem de G4d,
 * que es el rebote que le pasa el bring-up, y por debajo de 4 KiB la copia del CE va
 * en una línea: el camino probado en silicio. */
#define G4F_STAGE_CHUNK   4096u

#define G4F_CTA_THREADS   256u
#define G6_ROWS_PER_CTA   (G4F_CTA_THREADS / 32u)
#define G4F_SEM_PAYLOAD   0x5a5a0001u
#define G4F_WAIT_MS       2000u
/* Cuánto se sondea el semáforo con el reloj fino antes de caer al bucle de
 * ticks. 2 ms cubre de sobra un lanzamiento normal (la GPU resuelve un matvec de
 * una tanda en microsegundos) y evita pagar un tick de 10 ms por cada QMD, que
 * es lo que hundía el rendimiento a 137 ms/capa. */
#define G4F_SPIN_US       2000u

/* G5: staging de matvec. Su propia reserva y su propia ventana de VAs (2 MiB por
 * delante de la de G4f, alineada a 2 MiB para que quepa en una sola tabla hoja).
 *
 * Una matriz de verdad no cabe aquí y no se pretende: las filas van por TANDAS
 * de `gsp_compute_mv_rows_per_tile(cols)` y el kernel se lanza una vez por tanda.
 * Este búfer es la ventana por la que pasa la matriz, no la matriz. */
#define G5_MV_VA          (GSP_VA_BASE + 0x30200000ull)
#define G5_MV_SIZE        0x80000u   /* 512 KiB = 128 páginas contiguas */
#define G5_MV_W_OFF       0x00000u
#define G5_MV_W_BYTES     0x50000u   /* 320 KiB de filas */
#define G5_MV_X_OFF       0x50000u
/* 128 KiB → 32768 columnas. El tamaño de `x` es el que fija la MATRIZ MÁS ANCHA
 * que puede pasar por aquí, y ahí no vale quedarse corto: con 16 KiB el tope
 * eran 4096 columnas y el FFN de un 70B (28672) se habría ido siempre a CPU sin
 * más explicación que un `on_gpu=0`. Las filas se trocean; las columnas no —el
 * kernel escribe `y[r] = sum` de una fila entera, no acumula—, así que este
 * número es un límite duro y no una ventana. */
#define G5_MV_X_BYTES     0x20000u
#define G5_MV_Y_OFF       0x70000u
#define G5_MV_Y_BYTES     0x01000u   /* 4 KiB → 1024 filas por tanda */
#define G5_MAX_COLS       (G5_MV_X_BYTES / 4u)
#define G5_MAX_TILE_ROWS  (G5_MV_Y_BYTES / 4u)

/* G6: staging sysmem para matvec residente (x + y completos, sin trocear W). */
#define G6_RES_VA         (GSP_VA_BASE + 0x30300000ull)
#define G6_RES_SIZE       0x40000u   /* 256 KiB */
#define G6_RES_X_OFF      0x00000u
#define G6_RES_X_BYTES    0x20000u   /* 128 KiB → G5_MAX_COLS columnas */
#define G6_RES_Y_OFF      0x20000u
#define G6_RES_Y_BYTES    0x20000u   /* 128 KiB → 32768 filas */
/* Copia de G6_RES (mismo reparto x/y) mapeada **WB** en la CPU, para los matvec que van
 * en cada token. G6_RES es UC: cada palabra de `x` que se escribe y de `y` que se lee es
 * una transacción PCIe, y en la ROG eso era ~0,4 ms por matvec sólo en `x` de 5120
 * columnas, más la lectura de `y`. Con WB hay que vaciar (`clflush`) lo que escribe la
 * CPU antes de lanzar e invalidar `y` antes de leerla: la GPU puede no fisgar la caché
 * (ver `lx_dma_flush_range`). Sólo la usan `io_*` de gsp_compute.c. */
#define G6_RAP_VA         (GSP_VA_BASE + 0x30340000ull)
#define G6_MAX_ROWS       (G6_RES_Y_BYTES / 4u)
/* `x` e `y` del matmul MMVQ en VRAM (`mm_va`): 1 MiB cada uno, una página grande. */
#define G6_MM_X_BYTES     0x100000u
#define G6_MM_Y_BYTES     0x100000u
/* Y su staging en sysmem WB (`mms`): `x` entera de una tanda entra en VRAM con UNA
 * copia del CE, y `y` vuelve con otra. Por G6_RES (128 KiB) eran
 * siete esperas por tanda de 8 vectores de 17408 filas, ~50 µs cada una: la mitad del
 * tiempo del lanzamiento en la ROG. Entre el rebote (+0x30500000) y G6_SRC_VA. */
#define G6_MMS_VA         (GSP_VA_BASE + 0x30600000ull)
#define G6_MMS_X_OFF      0x000000u
#define G6_MMS_Y_OFF      G6_MM_X_BYTES
#define G6_MMS_SIZE       (G6_MM_X_BYTES + G6_MM_Y_BYTES)

/* Memoria propia de cada lanzamiento encolado sin esperar, uno por semáforo: banco 0
 * (parámetros, ntid y nctaid) y QMD en sysmem aquí, y su copia de `x` en VRAM
 * (`x_vram_lotes`, G6_RES_X_BYTES por slot). Un lote (`BATCH` de gpu.rs) encola varios
 * matvec antes de patear el doorbell; con una sola copia de todo esto la GPU corría N
 * veces el último (`ask` basura en la ROG, 0.3.82). Los lanzamientos síncronos siguen
 * usando `cp->data` (G4F_CBANK_OFF/G4F_QMD_OFF). */
#define G4F_LANZ_VA       (GSP_VA_BASE + 0x30380000ull)
#define G4F_LANZ_STRIDE   0x800u
#define G4F_LANZ_CB_BYTES 0x400u    /* tope de `cbank_size` para ir por aquí */
#define G4F_LANZ_QMD_OFF  0x400u    /* QMD v05 = 384 B; SEND_PCAS_A pide >>8 */
#define G4F_LANZ_SIZE     (G4F_SEM_COUNT * G4F_LANZ_STRIDE)

/* Lo que el cubin dice de un kernel, junto. Lo rellena `gsp_compute_init` desde
 * los símbolos generados; nadie lo escribe a mano. */
struct gsp_kernel {
    const char *name;
    /* Arquitectura del blob: la del juego elegido por familia. Un kernel de
     * sm_120 en un Ampere no es «casi compatible», es código de otra ISA. */
    const char *arch;
    const unsigned char *sass;
    unsigned sass_len;
    unsigned regcount;      /* EIATTR_REGCOUNT */
    unsigned param_base;    /* EIATTR_PARAM_CBANK: offset en cbank0 */
    unsigned param_size;    /* EIATTR_CBANK_PARAM_SIZE */
    unsigned cbank_size;    /* tamaño de .nv.constant0 */
    const unsigned *param_off;
    unsigned param_count;
    unsigned shared_size;   /* bytes de memoria compartida estática */
    unsigned barrier_count;
    uint64_t sass_va;       /* dónde se stagea en VRAM */
    /* Banco 2 (`.nv.constant2`): se stagea en `cbank2_va` y el QMD lo enlaza. */
    const unsigned char *cbank2;
    unsigned cbank2_len;
    uint64_t cbank2_va;
    /* Ya está en VRAM: no volver a copiarlo.
     *
     * `gsp_compute_stage_sass` se llamaba en CADA lanzamiento, así que cada
     * matvec pagaba un `memcpy` al rebote MÁS una copia CE con su espera de
     * semáforo — y con el tick a 100 Hz esa espera costaba 10 ms. Dos esperas
     * cuantizadas por matvec (la del CE y la del QMD) son la otra mitad de los
     * 137 ms/capa medidos en silicio el 2026-08-02.
     *
     * El blob no cambia nunca. Se copiaba por si alguien hubiera pisado esa VRAM
     * — y de hecho alguien la pisaba: la ventana de pesos residentes estaba
     * encima del contexto de GR. Arreglado eso, la copia defensiva sólo cuesta. */
    int staged;
};

struct gsp_compute {
    struct gsp_rm *rm;
    /* Familia detectada y lo que se sabe hacer con ella (R5). */
    unsigned family;
    const struct gsp_family_caps *caps;
    const struct gsp_sass_set *sass;
    /* 1 si se puede lanzar de verdad: hay descriptor QMD para esta familia y
     * el SASS enlazado es de su arquitectura. */
    int launch_ok;
    /* Canal de GR0: un objeto de compute NO se puede colgar del canal del CE
     * (ver NV2080_ENGINE_TYPE_GR0 en nvrm_r570.h). */
    struct gsp_chan *chan;
    uint32_t handle;
    uint32_t cls;      /* la que aceptó RM; la elige el catálogo del chip */
    struct gsp_kernel saxpy;
    struct gsp_kernel matvec;
    /* Matvec con la matriz cuantizada residente, sin expandir a f32. */
    struct gsp_kernel matvec_q4k;
    struct gsp_kernel matvec_q80;
    struct gsp_kernel matmul;
    struct gsp_kernel softmax_rows;
    struct gsp_kernel layernorm_rows;
    /* Escena de primitivas 2D del escritorio (GPRIM). No es obligatorio: si el juego no
     * trae el kernel, `gprim_ok` queda a 0 y el resto del compute sigue igual. */
    struct gsp_kernel gprim;
    int gprim_ok;
    /* `gdn_paso` (opcional): sin él la recurrencia GDN del decode sigue en CPU. */
    struct gsp_kernel gdn;
    int gdn_ok;
    /* Kernels del decode nativo (dec_nativo.cu); `dec_ok` si están todos. */
    struct gsp_kernel dec[GSP_DEC_NK];
    int dec_ok;
    /* Grafo (G4F_GRAFO_VA): búfer, lanzamientos escritos, bytes de pushbuffer y si
     * está cerrado (listo para lanzar). `ext_cb_*`: si no es 0, el banco 0 y el QMD
     * del lanzamiento que se prepara van ahí (un área del grafo). */
    struct gsp_dma_buf grafo;
    int grafo_mapped;
    unsigned grafo_n;
    unsigned grafo_pb;
    int grafo_cerrado;
    const struct gsp_kernel *grafo_ult_k;
    unsigned grafo_ult_gx, grafo_ult_gy;
    unsigned char *ext_cb_cpu;
    uint64_t ext_cb_gpu;
    /* Matvec de i-quants y Q5_K residentes tal cual (sass_iq.h), uno por tipo en el
     * orden de `gsp_iq_tipos` (gsp_compute.c). `iq_ok` = cargados; además hace
     * falta `iq_tab_va`, las tablas en VRAM, que sube gsp_bringup.c. Sin las dos
     * cosas esos tipos no se ofrecen y el modelo los multiplica en CPU. */
    struct gsp_kernel matvec_iq[GSP_IQ_NTIPOS];
    int iq_ok;
    /* `matmul_iq` (MMQ, prefill por bloques del grafo), mismo orden; `mmq_ok` si están
     * todos. Sin ellos el grafo de prefill se declina. */
    struct gsp_kernel matmul_iq[GSP_IQ_NTIPOS];
    int mmq_ok;
    uint64_t iq_tab_va;
    struct gsp_dma_buf data;   /* cbank0 + x + y + semáforo, en sysmem */
    uint64_t data_va;
    struct gsp_dma_buf mv;     /* G5: tanda de filas + x + y, en sysmem */
    uint64_t mv_va;
    struct gsp_dma_buf res;    /* G6: x + y completos para matvec residente */
    uint64_t res_va;
    struct gsp_dma_buf rap;    /* G6_RAP_VA: lo mismo en WB (ver G6_RAP_VA) */
    uint64_t rap_va;
    int rap_mapped;
    /* G4F_LANZ_VA: banco 0 + QMD por slot (ver G4F_LANZ_VA). */
    struct gsp_dma_buf lanz;
    int lanz_mapped;
    /* Dónde escriben banco 0 y QMD el lanzamiento que se está preparando: 0 =
     * `cp->data` (los síncronos), s + 1 = el slot s de `lanz`. */
    unsigned area;
    /* Slots encolados y aún sin esperar, y de ellos los que usan memoria
     * compartida (`cp->data`, el staging de `x` o `x_vram_va`): un encolado espera
     * a su propio slot y a esos antes de escribir nada (`esperar_slots`). */
    unsigned vuelo_mask;
    unsigned compartido_mask;
    /* G4F_SEM_COUNT copias de `x` en VRAM, una por slot (0 si no hay). */
    uint64_t x_vram_lotes;
    /* Copia en VRAM de las áreas de lanzamiento del grafo (banco 0 + QMD de cada uno,
     * G4F_GRAFO_PB_OFF bytes). Se escriben en la sysmem de siempre y el CE las copia
     * aquí al cerrar: así el front-end lee cada QMD, y cada SM su banco 0 (el QMD
     * invalida la caché de constantes), de VRAM y no por PCIe. 0 = se leen de sysmem. */
    uint64_t grafo_vram_va;
    /* Copia de `x` en VRAM (G6_RES_X_BYTES), o 0 si no hay. El staging `res`
     * vive en sysmem con PTE VOL: sin caché en L2, cada CTA releía `x` entero
     * por PCIe. En la ROG (0.3.75, `soso-gpu-prueba`) un q4k 17408x5120 tardaba
     * 141 ms —350 MB/s efectivos en una 3080— y el tiempo seguía a filas×cols,
     * no a los bytes de W. Antes de lanzar, el CE copia `x` aquí. */
    uint64_t x_vram_va;
    /* Matmul MMVQ de varios vectores: G6_MM_X_BYTES de `x` y luego G6_MM_Y_BYTES de
     * `y`, en VRAM (una página grande). 0 si no hay: el matmul se declina. */
    uint64_t mm_va;
    struct gsp_dma_buf mms;
    int mms_mapped;
    int mapped;
    int mv_mapped;
    int res_mapped;
    int ready;
};

/* --- R5: capacidades por familia -------------------------------------- */

/* Familia a partir de la clase de compute que aceptó RM. */
unsigned gsp_family_from_class(uint32_t cls);
/* Familia a partir de `enum nv_family` (gsp_chip.h), por si no hay clase. */
unsigned gsp_family_from_nv(int nv_family);
/* Qué se sabe hacer con esa familia; NULL si no está en la tabla. */
const struct gsp_family_caps *gsp_family_caps_of(unsigned family);
/* El juego de SASS de esa familia entre los enlazados, o NULL. */
const struct gsp_sass_set *gsp_sass_pick(const struct gsp_sass_set *const *sets,
                                         unsigned n, unsigned family);
/* Un kernel por nombre dentro de un juego, o NULL. */
const struct gsp_sass_variant *gsp_sass_variant_of(const struct gsp_sass_set *set,
                                                   const char *name);
/* 0 si se puede enviar este kernel a esta GPU; -1 con el motivo impreso. */
int gsp_compute_launch_ready(const struct gsp_compute *cp,
                             const struct gsp_kernel *k, const char *what);

int gsp_compute_init(struct gsp_rm *rm, struct gsp_chan *chan,
                     struct gsp_compute *cp);

/* Copia el SASS de `k` a VRAM vía CE y espera al semáforo. Idempotente: la
 * primera vez copia y marca `k->staged`; las siguientes no hacen nada. Por eso
 * `k` no es const. */
/* `scratch_bytes` es el tamaño del rebote, y la copia se trocea contra él.
 *
 * AVERÍA EVITADA (2026-08-17): esto rechazaba `sass_len > 4096` porque el rebote
 * que le pasa el bring-up es la página de sysmem de G4d. Recompilar los kernels con
 * CUDA 12.8 deja `matvec` en 4608 bytes y `matvec_q4k` en 6400: con el tope, el
 * `gsp_compute_init` entero devolvía -1 y **se desactivaba el camino de GPU
 * completo**, no sólo el kernel nuevo. */
int gsp_compute_stage_sass(struct gsp_compute *cp, struct gsp_ce *ce,
                           struct gsp_kernel *k,
                           uint64_t scratch_va, void *scratch_cpu,
                           unsigned scratch_bytes);

/* Copia los blobs SASS a VRAM con el CE **antes** de levantar GR0 (misma
 * runlist que COPY0). Evita que el primer blit tras PROMOTE_CTX deje el CE
 * atascado en GA107. */
int gsp_compute_stage_sass_bringup(struct gsp_ce *ce, uint64_t scratch_va,
                                   void *scratch_cpu, unsigned scratch_bytes);

/* Tras `gsp_compute_init`, marca staged=1 si el bring-up ya subió los blobs. */
void gsp_compute_mark_sass_staged(struct gsp_compute *cp);

/* Codifica SET_OBJECT + WFI + SEND_PCAS en el pushbuffer; el QMD va a sysmem. */
int gsp_compute_encode_qmd(struct gsp_compute *cp, const GspQmdV05 *qmd,
                           unsigned *pb_off, unsigned *pb_len);

/* Rellena el QMD para `k`: programa, malla, registros y constant bank. */
void gsp_compute_fill_qmd(struct gsp_compute *cp, const struct gsp_kernel *k,
                          GspQmdV05 *qmd, unsigned grid_x);

/* Escribe los parámetros de saxpy en el constant bank. */
void gsp_compute_set_params(struct gsp_compute *cp, float a, uint64_t x_va,
                            uint64_t y_va, unsigned n);

/* Ídem para matvec. `rows` es la altura de la TANDA, no de la matriz.
 *
 * `k` es explícito y no `&cp->matvec` incrustado: los kernels cuantizados tienen su
 * propio `param_off`/`cbank_size` del cubin, y hoy coinciden con los de matvec por
 * casualidad estructural. En cuanto uno de los `.cu` cambie de firma, la versión con
 * el kernel fijo escribiría los parámetros en los offsets de otro. */
void gsp_compute_set_mv_params(struct gsp_compute *cp, const struct gsp_kernel *k,
                               uint64_t w_va, uint64_t x_va, uint64_t y_va,
                               unsigned rows, unsigned cols);

void gsp_compute_set_matmul_params(struct gsp_compute *cp, const struct gsp_kernel *k,
                                   uint64_t w_va, uint64_t x_va, uint64_t y_va,
                                   unsigned rows, unsigned cols, unsigned n);

void gsp_compute_fill_qmd_grid(struct gsp_compute *cp, const struct gsp_kernel *k,
                               GspQmdV05 *qmd, unsigned grid_x, unsigned grid_y,
                               unsigned sem_slot);

/* Filas que caben en una tanda con `cols` columnas; 0 si `cols` no cabe. Es una
 * función pura a propósito: es la aritmética que decide qué se copia dónde, y sin
 * poder comprobarla sin GPU el único síntoma de un error sería un readback
 * silenciosamente incompleto. */
unsigned gsp_compute_mv_rows_per_tile(unsigned cols);

/* Copia la tanda [row0, row0+rows) de `w` y el vector `x` al staging, y pone el
 * semáforo a cero. Separado del lanzamiento para poder comprobar los offsets. */
void gsp_compute_mv_stage(struct gsp_compute *cp, const float *w, const float *x,
                          unsigned rows, unsigned cols, unsigned row0);

/* Devuelve la tanda desde el staging a `y[row0..row0+rows)`. */
void gsp_compute_mv_read(struct gsp_compute *cp, float *y, unsigned rows,
                         unsigned row0);

/* Lanza saxpy de verdad; devuelve 0 solo con el semáforo del QMD señalizado y
 * el resultado releído de memoria que escribió la GPU. */
int gsp_compute_saxpy(struct gsp_compute *cp, struct gsp_ce *ce,
                      float a, const float *x, float *y, unsigned n,
                      uint64_t scratch_va, void *scratch_cpu);

/* G5: y = W·x en la GPU, por tandas de filas. Devuelve 0 solo si TODAS las
 * tandas señalizaron: un 0 con una tanda a medias sería un vector con ceros
 * dentro y nadie lo notaría hasta ver salir texto raro del modelo. */
int gsp_compute_matvec_f32(struct gsp_compute *cp, struct gsp_ce *ce,
                           const float *w, unsigned rows, unsigned cols,
                           const float *x, float *y,
                           uint64_t scratch_va, void *scratch_cpu);

/* G6: y = W·x con W ya residente en VRAM (VA del dispositivo). Un solo QMD. */
int gsp_compute_matvec_resident(struct gsp_compute *cp, struct gsp_ce *ce,
                                uint64_t w_va, unsigned rows, unsigned cols,
                                const float *x, float *y,
                                uint64_t scratch_va, void *scratch_cpu);

/* G7: igual, pero W está en VRAM **cuantizada** (`dtype` = `DTYPE_Q4_K`/`Q8_0` de
 * sosomodel) y el kernel decodifica los bloques al multiplicar. Es lo que permite
 * subir los bytes del shard tal cual: 8× menos VRAM y 8× menos ancho de banda por
 * token que el plano f32.
 *
 * Devuelve -1 si el dtype no tiene kernel, si `cols` no es número entero de bloques
 * o si el blob no está; el llamante lo calcula en CPU. */
int gsp_compute_matvec_q_resident(struct gsp_compute *cp, struct gsp_ce *ce,
                                  uint64_t w_va, unsigned dtype, unsigned rows,
                                  unsigned cols, const float *x, float *y,
                                  uint64_t scratch_va, void *scratch_cpu,
                                  unsigned scratch_bytes);

int gsp_compute_matmul_resident(struct gsp_compute *cp, struct gsp_ce *ce,
                                uint64_t w_va, unsigned rows, unsigned cols,
                                unsigned n, const float *x, float *y,
                                uint64_t scratch_va, void *scratch_cpu);

/* GPRIM: ejecuta `nprims` primitivas de 64 B (formato de escena.sal) sobre el render target
 * residente en VRAM `rt_va` (pitch en píxeles, 4 B por píxel, `fmt` 0 RGB / 1 BGR). `psf` es la
 * fuente PSF2 y `cells` las celdas (3 palabras: glifo, tinta, fondo) de las primitivas de
 * rejilla. Devuelve 0 si lo hizo la GPU y <0 si no (el llamante cae a CPU). */
int gsp_compute_gprim(struct gsp_compute *cp, struct gsp_ce *ce, uint64_t rt_va,
                      unsigned pitch_px, unsigned w, unsigned h, unsigned fmt,
                      const void *prims, unsigned nprims,
                      const void *psf, unsigned psf_len,
                      const void *cells, unsigned ncells,
                      uint64_t scratch_va, void *scratch_cpu);

int gsp_compute_softmax_rows(struct gsp_compute *cp, struct gsp_ce *ce,
                             float *x, unsigned rows, unsigned cols,
                             uint64_t scratch_va, void *scratch_cpu);

int gsp_compute_layernorm_rows(struct gsp_compute *cp, struct gsp_ce *ce,
                               float *x, const float *weight, const float *bias,
                               unsigned rows, unsigned cols, float eps,
                               uint64_t scratch_va, void *scratch_cpu);

/* Encola QMD sin esperar; devuelve índice de semáforo (fence). */
int gsp_compute_launch_enqueue(struct gsp_compute *cp, const struct gsp_kernel *k,
                               unsigned grid_x, unsigned grid_y,
                               unsigned sem_slot, const char *what);

/* Espera al semáforo del slot indicado. */
int gsp_compute_wait_fence(struct gsp_compute *cp, unsigned sem_slot);

int gsp_compute_matvec_resident_enqueue(struct gsp_compute *cp, struct gsp_ce *ce,
                                        uint64_t w_va, unsigned rows, unsigned cols,
                                        const float *x, uint64_t y_va,
                                        unsigned sem_slot,
                                        uint64_t scratch_va, void *scratch_cpu);
/* y[t] = W·x[t] para t < n, con W cuantizada y residente (MMVQ, Ampere): x e y
 * van seguidos por vector. Lee y decodifica W una vez por cada tanda de
 * `gsp_compute_iq_max_tok` vectores. 0 si lo calculó la GPU. */
unsigned gsp_compute_iq_max_tok(unsigned rows, unsigned cols);
/* Grafo de lanzamientos. `empezar` lo vacía (y sube el SASS que falte); `kernel` y
 * `matvec` añaden un lanzamiento (los parámetros de `kernel` son uno por parámetro
 * del kernel, de 4 u 8 bytes según su firma); `cerrar` hace que el último señalice;
 * `lanzar` publica los `in_bytes` primeros de la ventana de E/S, lo encola entero y
 * espera, y luego invalida los `out_bytes` desde `out_off` para que la CPU los lea.
 * Todo devuelve 0 si fue bien. Las VA de los búferes son del pool (residentes). */
int gsp_compute_grafo_empezar(struct gsp_compute *cp, struct gsp_ce *ce, uint64_t scratch_va,
                              void *scratch_cpu);
int gsp_compute_grafo_kernel(struct gsp_compute *cp, unsigned kid, unsigned gx, unsigned gy,
                             const uint64_t *params, unsigned np);
/* `xq`: `x` ya cuantizada a int8 (int8[cols] y una escala f32 por cada 32 detrás,
 * escrita por el kernel que la produce); sólo con los `matvec_iq` (MMVQ). */
int gsp_compute_grafo_matvec(struct gsp_compute *cp, unsigned dtype, int xq, uint64_t w_va,
                             uint64_t x_va, uint64_t y_va, unsigned rows, unsigned cols);
/* Matmul MMQ de `ntok` vectores ya cuantizados (x: ntok × (int8[cols] + f32[cols/32]),
 * y: ntok × rows f32) en el grafo. Sólo tipos de `matvec_iq`. */
int gsp_compute_grafo_mmq(struct gsp_compute *cp, unsigned dtype, uint64_t w_va,
                          uint64_t x_va, uint64_t y_va, unsigned rows, unsigned cols,
                          unsigned ntok);
int gsp_compute_grafo_cerrar(struct gsp_compute *cp);
int gsp_compute_grafo_lanzar(struct gsp_compute *cp, unsigned in_bytes, unsigned out_off,
                             unsigned out_bytes);
/* La ventana de E/S del grafo: en la CPU y en la GPU (G4F_GRAFO_IO_SIZE bytes). */
unsigned char *gsp_compute_grafo_io(struct gsp_compute *cp);
uint64_t gsp_compute_grafo_io_va(void);
/* Un paso de la recurrencia GDN con el estado (n_v·d·d f32) residente en `estado_va`.
 * `entrada`: q·k (n_k·d cada uno) · v (n_v·d) · decay (n_v) · beta (n_v); `salida`:
 * n_v·d. Ver gdn_paso.cu. 0 si lo calculó la GPU. */
int gsp_compute_gdn_paso(struct gsp_compute *cp, struct gsp_ce *ce, uint64_t estado_va,
                         const float *entrada, unsigned n_k, unsigned n_v, unsigned d,
                         float *salida, uint64_t scratch_va, void *scratch_cpu);
/* Varios matvec residentes con la misma `x`, una espera (ver gsp_compute.c). `y`
 * recibe las salidas seguidas. dtype 0 = matriz f32. */
struct gsp_mv_op {
    uint64_t w_va;
    unsigned dtype;
    unsigned rows;
};
int gsp_compute_matvec_multi(struct gsp_compute *cp, struct gsp_ce *ce,
                             const struct gsp_mv_op *ops, unsigned n, unsigned cols,
                             const float *x, float *y, uint64_t scratch_va,
                             void *scratch_cpu, unsigned scratch_bytes);
int gsp_compute_matmul_q_resident(struct gsp_compute *cp, struct gsp_ce *ce,
                                  uint64_t w_va, unsigned dtype, unsigned rows,
                                  unsigned cols, unsigned n, const float *x, float *y,
                                  uint64_t scratch_va, void *scratch_cpu,
                                  unsigned scratch_bytes);
int gsp_compute_matvec_q_resident_enqueue(struct gsp_compute *cp, struct gsp_ce *ce,
                                          uint64_t w_va, unsigned dtype,
                                          unsigned rows, unsigned cols,
                                          const float *x, uint64_t y_va,
                                          unsigned sem_slot,
                                          uint64_t scratch_va, void *scratch_cpu,
                                          unsigned scratch_bytes);

void gsp_compute_fini(struct gsp_compute *cp);

#endif
