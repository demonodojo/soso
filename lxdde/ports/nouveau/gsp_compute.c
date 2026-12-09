/* G4f/G5: objeto compute Blackwell + QMD en sysmem + SEND_PCAS. Ver gsp_compute.h. */
#include "gsp_compute.h"
#include "sass_sets.h"
#include "sass_gprim.h"
#include "sass_gdn.h"
#include "sass_dec.h"
#include "sass_iq.h"
/* Constantes de bloque de los formatos cuantizados, compartidas con los .cu. */
#include "q4k_decode.h"

void *memset(void *dst, int c, unsigned long n);
void *memcpy(void *dst, const void *src, unsigned long n);

/* `NVA06F_SUBCHANNEL_COMPUTE` = 1 (`cla06fsubch.h`). */
#define GSP_COMPUTE_SUBCHANNEL 1u

static void cp_pb_write(struct gsp_chan *c, unsigned *pos, uint32_t v)
{
    uint32_t *p = (uint32_t *)((unsigned char *)c->pushbuf.va + *pos);

    *p = v;
    *pos += 4;
}

static void cp_pb_method(struct gsp_chan *c, unsigned *pos, unsigned subc,
                      unsigned method, unsigned count)
{
    uint32_t hdr = (NVC56F_DMA_INCR_OPCODE_VALUE << 29) |
                   (subc << 13) |
                   (count << 16) |
                   ((method >> 2) & 0xfffu);

    cp_pb_write(c, pos, hdr);
}

/* IMMD_DATA_METHOD lleva el dato EN LA CABECERA (bits 28:16, máx 13 bits) y no
 * hay dword de datos detrás. La reescritura de G4h puso un `1` literal en ese
 * campo y escribió el dato como dword suelto; el PBDMA leía ese dword como la
 * SIGUIENTE cabecera —tras el WFI quedaba un 0x00000000 crudo, método INC con
 * count=0— y levantaba PBDMA_ERROR (type 32) sin consumir nada (2026-07-29,
 * GPGet=0 con GPPut avanzando). */
static void cp_pb_immd(struct gsp_chan *c, unsigned *pos, unsigned subc,
                       unsigned method, uint32_t data)
{
    uint32_t hdr = (NVC56F_DMA_SEC_OP_IMMD_DATA_METHOD << 29) |
                   (subc << 13) |
                   ((data & 0x1fffu) << 16) |
                   ((method >> 2) & 0xfffu);

    if (data > 0x1fffu) {
        lx_printk("nouveau-lx: compute — dato IMMD 0x%x no cabe en 13 bits "
                  "(método 0x%x); usa cp_pb_method\n", data, method);
    }
    cp_pb_write(c, pos, hdr);
}

/* Paridad nouveau/UVM: `SET_OBJECT` lleva la clase (bits 15:0) por el subcanal
 * de compute (1), no el handle de RM por el subcanal 0 (= GR). */
static void cp_pb_set_object(struct gsp_chan *c, unsigned *pos, unsigned subc,
                             uint32_t method, uint32_t oclass)
{
    cp_pb_method(c, pos, subc, method, 1);
    cp_pb_write(c, pos, oclass);
}

static void qmd_set_bits(uint32_t *qmd, unsigned lo, unsigned hi, uint32_t val)
{
    unsigned w0 = lo / 32u;
    unsigned b0 = lo % 32u;
    unsigned w1 = hi / 32u;
    unsigned i;

    if (w0 == w1) {
        unsigned width = hi - lo + 1u;
        uint32_t mask = width >= 32 ? 0xffffffffu : ((1u << width) - 1u);

        qmd[w0] = (qmd[w0] & ~(mask << b0)) | ((val & mask) << b0);
        return;
    }
    for (i = lo; i <= hi; i++) {
        unsigned bit = i - lo;
        uint32_t bitval = (val >> bit) & 1u;
        unsigned w = i / 32u;
        unsigned b = i % 32u;

        qmd[w] = (qmd[w] & ~(1u << b)) | (bitval << b);
    }
}

static unsigned char *cp_data(struct gsp_compute *cp, unsigned off)
{
    return (unsigned char *)cp->data.va + off;
}

/* Banco 0 y QMD del lanzamiento que se está preparando: los de `cp->data` para los
 * síncronos, los de su slot en G4F_LANZ_VA para un encolado (`cp->area`). */
static unsigned char *cb_cpu(struct gsp_compute *cp)
{
    if (cp->ext_cb_cpu) {
        return cp->ext_cb_cpu;
    }
    return cp->area ? (unsigned char *)cp->lanz.va + (cp->area - 1u) * G4F_LANZ_STRIDE
                    : cp_data(cp, G4F_CBANK_OFF);
}

static uint64_t cb_gpu(struct gsp_compute *cp)
{
    if (cp->ext_cb_cpu) {
        return cp->ext_cb_gpu;
    }
    return cp->area ? G4F_LANZ_VA + (uint64_t)(cp->area - 1u) * G4F_LANZ_STRIDE
                    : cp->data_va + G4F_CBANK_OFF;
}

static unsigned char *qmd_cpu(struct gsp_compute *cp)
{
    return (cp->area || cp->ext_cb_cpu) ? cb_cpu(cp) + G4F_LANZ_QMD_OFF : cp_data(cp, G4F_QMD_OFF);
}

static uint64_t qmd_gpu(struct gsp_compute *cp)
{
    return (cp->area || cp->ext_cb_cpu) ? cb_gpu(cp) + G4F_LANZ_QMD_OFF : cp->data_va + G4F_QMD_OFF;
}

static unsigned char *cp_mv(struct gsp_compute *cp, unsigned off)
{
    return (unsigned char *)cp->mv.va + off;
}

static unsigned char *cp_res(struct gsp_compute *cp, unsigned off)
{
    return (unsigned char *)cp->res.va + off;
}

void lx_dma_flush_range(const void *ptr, unsigned long len);

/* Staging de x/y de los matvec calientes: el WB (G6_RAP_VA) si se pudo montar, si no
 * G6_RES (UC). Mismos desplazamientos en los dos. */
static unsigned char *io_cpu(struct gsp_compute *cp, unsigned off)
{
    return cp->rap_mapped ? (unsigned char *)cp->rap.va + off : cp_res(cp, off);
}

static uint64_t io_va(struct gsp_compute *cp, unsigned off)
{
    return (cp->rap_mapped ? cp->rap_va : cp->res_va) + off;
}

/* Lo que la CPU escribió en el staging, a RAM antes de que lo lea la GPU (o el CE). */
static void io_publicar(struct gsp_compute *cp, unsigned off, unsigned long n)
{
    if (cp->rap_mapped && n) {
        lx_dma_flush_range(io_cpu(cp, off), n);
    }
    __asm__ __volatile__("mfence" ::: "memory");
}

/* `y` a cero y publicada: una línea sucia que se escribiera en RAM después de que la
 * GPU escriba `y` la pisaría. */
static void io_y_limpia(struct gsp_compute *cp, unsigned long n)
{
    memset(io_cpu(cp, G6_RES_Y_OFF), 0, n);
    io_publicar(cp, G6_RES_Y_OFF, n);
}

/* Copia `y` de vuelta tras el semáforo. Primero invalida: la CPU puede haber precargado
 * líneas de `y` mientras la GPU escribía, y con escrituras no-snoop serían viejas. */
static void io_y_leer(struct gsp_compute *cp, float *dst, unsigned long n)
{
    __asm__ __volatile__("mfence" ::: "memory");
    if (cp->rap_mapped && n) {
        lx_dma_flush_range(io_cpu(cp, G6_RES_Y_OFF), n);
        __asm__ __volatile__("mfence" ::: "memory");
    }
    memcpy(dst, io_cpu(cp, G6_RES_Y_OFF), n);
}

static uint64_t x_en_vram(struct gsp_compute *cp, struct gsp_ce *ce,
                          unsigned long bytes);

/* Comparación de cadenas sin libc: el port no enlaza strcmp. */
static int str_igual(const char *a, const char *b)
{
    if (!a || !b) {
        return 0;
    }
    while (*a && *a == *b) {
        a++;
        b++;
    }
    return *a == '\0' && *b == '\0';
}

/* --- R5: capacidades por familia ---------------------------------------
 *
 * Aceptar una clase de compute no demuestra nada sobre el descriptor ni sobre
 * el código máquina. Aquí se junta lo que hace falta para lanzar de verdad:
 *
 *   - la versión de QMD, que es distinta por familia: Blackwell v05
 *     (`QMDV05_*`, de `clcec0qmd.h`) y Ampere v03_00 (`QMDV03_*`, de
 *     `clc6c0qmd.h`). `cla0c0qmd.h` (el único del árbol OGKM) llega a V01_07
 *     (era Pascal) y NO es el de Ampere. Para Ada/Hopper `qmd_version` es 0 =
 *     «no sé escribir el descriptor», y el lanzamiento se rechaza ANTES de
 *     enviar nada.
 *   - la arquitectura del SASS. Los blobs no son intercambiables: el mismo
 *     .cu compilado a sm_86 y a sm_120 cambia hasta de sitio los parámetros
 *     (param_base 352 frente a 896), así que lanzar el juego equivocado es
 *     leer basura en el constant bank.
 */
static const struct gsp_family_caps g_family_caps[] = {
    { GSP_FAM_AMPERE,    "Ampere",    GSP_QMD_VERSION_AMPERE, 256u, "sm_86"  },
    { GSP_FAM_ADA,       "Ada",       0u, 0u,   "sm_89"  },
    { GSP_FAM_HOPPER,    "Hopper",    0u, 0u,   "sm_90"  },
    { GSP_FAM_BLACKWELL, "Blackwell", GSP_QMD_VERSION_CURRENT, 384u, "sm_120" },
};

unsigned gsp_family_from_class(uint32_t cls)
{
    switch (cls) {
    case AMPERE_COMPUTE_A:
    case AMPERE_COMPUTE_B:
        return GSP_FAM_AMPERE;
    case ADA_COMPUTE_A:
        return GSP_FAM_ADA;
    case HOPPER_COMPUTE_A:
        return GSP_FAM_HOPPER;
    case BLACKWELL_COMPUTE_A:
    case BLACKWELL_COMPUTE_B:
        return GSP_FAM_BLACKWELL;
    default:
        return GSP_FAM_DESCONOCIDA;
    }
}

unsigned gsp_family_from_nv(int nv_family)
{
    switch (nv_family) {
    case NV_FAM_AMPERE:
        return GSP_FAM_AMPERE;
    case NV_FAM_ADA:
        return GSP_FAM_ADA;
    case NV_FAM_BLACKWELL:
        return GSP_FAM_BLACKWELL;
    default:
        return GSP_FAM_DESCONOCIDA;
    }
}

const struct gsp_family_caps *gsp_family_caps_of(unsigned family)
{
    unsigned i;

    for (i = 0; i < sizeof(g_family_caps) / sizeof(g_family_caps[0]); i++) {
        if (g_family_caps[i].family == family) {
            return &g_family_caps[i];
        }
    }
    return 0;
}

const struct gsp_sass_set *gsp_sass_pick(const struct gsp_sass_set *const *sets,
                                         unsigned n, unsigned family)
{
    unsigned i;

    if (!sets || family == GSP_FAM_DESCONOCIDA) {
        return 0;
    }
    for (i = 0; i < n; i++) {
        if (sets[i] && sets[i]->family == family) {
            return sets[i];
        }
    }
    return 0;
}

const struct gsp_sass_variant *gsp_sass_variant_of(const struct gsp_sass_set *set,
                                                   const char *name)
{
    unsigned i;

    if (!set || !name) {
        return 0;
    }
    for (i = 0; i < set->count; i++) {
        const char *a = set->vars[i].name;
        const char *b = name;

        while (*a && *a == *b) {
            a++;
            b++;
        }
        if (*a == '\0' && *b == '\0') {
            return &set->vars[i];
        }
    }
    return 0;
}

int gsp_compute_launch_ready(const struct gsp_compute *cp,
                             const struct gsp_kernel *k, const char *what)
{
    const char *quien = what ? what : "compute";

    if (!cp || !cp->ready || !k) {
        return -1;
    }
    if (!cp->caps || cp->caps->qmd_version == 0u) {
        lx_printk("nouveau-lx: %s — sin descriptor QMD para la familia %s: no se "
                  "envía nada.\n", quien, cp->caps ? cp->caps->nombre : "desconocida");
        return -1;
    }
    if (cp->caps->qmd_version == GSP_QMD_VERSION_AMPERE) {
        if (cp->caps->qmd_bytes != (unsigned)sizeof(GspQmdV02)) {
            lx_printk("nouveau-lx: %s — Ampere pide QMD v2 de %u B (struct %zu)\n",
                      quien, cp->caps->qmd_bytes, sizeof(GspQmdV02));
            return -1;
        }
    } else if (cp->caps->qmd_version != GSP_QMD_VERSION_CURRENT ||
               cp->caps->qmd_bytes != (unsigned)sizeof(GspQmdV05)) {
        lx_printk("nouveau-lx: %s — la familia %s pide QMD v%u de %u B y el "
                  "port escribe v%u de %u B\n", quien, cp->caps->nombre,
                  cp->caps->qmd_version, cp->caps->qmd_bytes,
                  GSP_QMD_VERSION_CURRENT, (unsigned)sizeof(GspQmdV05));
        return -1;
    }
    if (!k->arch || !cp->caps->sass_arch || !str_igual(k->arch, cp->caps->sass_arch)) {
        lx_printk("nouveau-lx: %s — SASS de %s es %s y la familia %s necesita "
                  "%s: recompila con SOSO_SASS_ARCHS\n", quien, k->name,
                  k->arch ? k->arch : "?", cp->caps->nombre,
                  cp->caps->sass_arch ? cp->caps->sass_arch : "?");
        return -1;
    }
    if (!k->staged) {
        lx_printk("nouveau-lx: %s — el SASS de %s no está en VRAM\n", quien,
                  k->name);
        return -1;
    }
    return 0;
}

/* Que el constant bank quepa donde se le reservó y que los parámetros estén
 * dentro de él. Se comprueba por kernel: los dos comparten la misma región de
 * 1 KiB y basta que uno crezca para que se salga. `param_count` va aquí porque es
 * el único sitio donde se cruzan lo que declara el cubin y lo que el port cree
 * que hay: el setter escribe N parámetros a pelo y el cubin puede decir otra
 * cosa desde que alguien toque el .cu. */
/* Tipos de `matvec_iq`, en el orden de `matvec_iq[]` (y de DTYPES en tools/gpu-iq/cubin.py):
 * dtype de soso, nombre del kernel y bytes de un bloque de 256 elementos. El id de GGML va en
 * el nombre; el kernel lo lleva compilado dentro. */
static const struct {
    unsigned dtype;
    const char *nombre;
    unsigned bloque;
} gsp_iq_tipos[GSP_IQ_NTIPOS] = {
    { GSP_DTYPE_IQ3_XXS, "matvec_iq18", 98u },
    { GSP_DTYPE_IQ3_S,   "matvec_iq21", 110u },
    { GSP_DTYPE_IQ2_S,   "matvec_iq22", 82u },
    { GSP_DTYPE_IQ2_XS,  "matvec_iq17", 74u },
    { GSP_DTYPE_IQ4_XS,  "matvec_iq23", 136u },
    { GSP_DTYPE_Q5_K,    "matvec_iq13", 176u },
    /* Estos dos tienen además su kernel en f32 (matvec_q4k/q80), que queda de reserva si
     * la familia MMVQ no carga. `bloque` no se usa para ellos: q_row_bytes los conoce. */
    { GSP_DTYPE_Q4_K,    "matvec_iq12", 144u },
    { GSP_DTYPE_Q8_0,    "matvec_iq8",  288u },
    /* Q6_K reordenado de soso (sosomodel::iq::reordenar_q6_k), no el de GGML. */
    { GSP_DTYPE_Q6_K,    "matvec_iq14", 216u },
};

static int iq_indice(unsigned dtype)
{
    unsigned i;

    for (i = 0; i < GSP_IQ_NTIPOS; i++) {
        if (gsp_iq_tipos[i].dtype == dtype) {
            return (int)i;
        }
    }
    return -1;
}

static int kernel_check(const struct gsp_kernel *k, unsigned want_params)
{
    if (k->sass_len < 16u || (k->sass_len % 16u) != 0u) {
        lx_printk("nouveau-lx: compute — SASS de %s son %u B (ni vacío ni "
                  "múltiplo de 16)\n", k->name, k->sass_len);
        return -1;
    }
    if (k->cbank_size > G4F_X_OFF ||
        k->param_base + k->param_size > k->cbank_size) {
        lx_printk("nouveau-lx: compute — cbank de %s: %u B no cabe (params en "
                  "%u+%u)\n", k->name, k->cbank_size, k->param_base,
                  k->param_size);
        return -1;
    }
    if (k->param_count != want_params) {
        lx_printk("nouveau-lx: compute — %s declara %u parámetros y el port "
                  "escribe %u: recompila o arregla el setter\n",
                  k->name, k->param_count, want_params);
        return -1;
    }
    return 0;
}

/* Un `matvec_iq<id>` del juego `is` en su hueco de `slot` bytes desde
 * `va`, con el banco 2 detrás del código. El CE copia líneas enteras de 4 KiB: lo que se
 * escribe (código redondeado, y la línea del banco 2) no puede pasar del hueco. 0 = bien. */
static int cargar_iq(struct gsp_kernel *k, const struct gsp_sass_set *is, const char *nombre,
                     uint64_t va, uint64_t slot, unsigned shared)
{
    const struct gsp_sass_variant *v = gsp_sass_variant_of(is, nombre);
    uint64_t c2_off, fin;

    memset(k, 0, sizeof(*k));
    if (!v) {
        return -1;
    }
    k->name = v->name;
    k->arch = is->arch;
    k->sass = v->sass;
    k->sass_len = v->sass_len;
    k->regcount = v->regcount;
    k->param_base = v->param_base;
    k->param_size = v->param_size;
    k->cbank_size = v->cbank_size;
    k->param_off = v->param_off;
    k->param_count = v->param_count;
    k->shared_size = shared;
    k->barrier_count = v->barrier_count;
    k->sass_va = va;
    k->cbank2 = v->cbank2;
    k->cbank2_len = v->cbank2_len;
    c2_off = ((uint64_t)v->sass_len + 255u) & ~255ull;
    k->cbank2_va = k->cbank2_len ? k->sass_va + c2_off : 0;
    fin = ((uint64_t)v->sass_len + GSP_CE_LINE_BYTES - 1u) & ~(uint64_t)(GSP_CE_LINE_BYTES - 1u);
    if (k->cbank2_len) {
        uint64_t c2_fin = c2_off + (k->cbank2_len > GSP_CE_LINE_BYTES ? k->cbank2_len
                                                                      : GSP_CE_LINE_BYTES);
        fin = c2_fin > fin ? c2_fin : fin;
    }
    if (kernel_check(k, 8u) != 0 || fin > slot) {
        memset(k, 0, sizeof(*k));
        return -1;
    }
    return 0;
}

/* Kernels del decode nativo (opcionales, todos o ninguno). Sólo con el QMD de
 * Ampere: la atención usa 42 KiB de memoria compartida estática y el de Blackwell
 * aún no la programa. Van seguidos desde G15_SASS_VA, alineados a 1 KiB. */
static void cargar_dec(struct gsp_compute *cp)
{
    static const struct gsp_sass_set *const esets[] = GSP_SASS_DEC_SETS;
    static const char *const nombres[GSP_DEC_NK] = {
        "dn_rmsnorm", "dn_add", "dn_copiar", "dn_swiglu", "dn_gdn_conv", "dn_gdn_prep",
        "dn_gdn_salida", "dn_attn_prep", "dn_attn_split", "dn_attn_combine",
        /* prefill por bloques */
        "dn_gdn_conv_b", "dn_gdn_paso_b", "dn_attn_prep_b", "dn_attn_pf", "dn_ultima", "dn_mv_b",
    };
    const struct gsp_sass_set *es =
        gsp_sass_pick(esets, GSP_SASS_DEC_COUNT, cp->family);
    uint64_t va = G15_SASS_VA;
    unsigned i, bien = 0;

    cp->dec_ok = 0;
    if (es && str_igual(es->arch, cp->sass->arch) && cp->caps &&
        cp->caps->qmd_version == GSP_QMD_VERSION_AMPERE) {
        for (i = 0; i < GSP_DEC_NK; i++) {
            const struct gsp_sass_variant *v = gsp_sass_variant_of(es, nombres[i]);
            struct gsp_kernel *k = &cp->dec[i];

            if (!v) {
                break;
            }
            k->name = v->name;
            k->arch = es->arch;
            k->sass = v->sass;
            k->sass_len = v->sass_len;
            k->regcount = v->regcount;
            k->param_base = v->param_base;
            k->param_size = v->param_size;
            k->cbank_size = v->cbank_size;
            k->param_off = v->param_off;
            k->param_count = v->param_count;
            k->shared_size = v->shared_size;
            k->barrier_count = v->barrier_count;
            k->sass_va = va;
            va += ((uint64_t)v->sass_len + 0xffull) & ~0xffull;
            /* Banco 2 (constantes que no van en inmediato) detrás del código; el CE
             * copia al menos una línea entera, así que se le reserva una. */
            k->cbank2 = v->cbank2;
            k->cbank2_len = v->cbank2_len;
            k->cbank2_va = v->cbank2_len ? va : 0;
            if (v->cbank2_len) {
                va += v->cbank2_len > GSP_CE_LINE_BYTES ? v->cbank2_len : GSP_CE_LINE_BYTES;
            }
            /* Y a línea de CE: la última tanda de la copia rellena hasta 4 KiB y pisaría
             * el principio del kernel siguiente. */
            va = (va + GSP_CE_LINE_BYTES - 1ull) & ~(uint64_t)(GSP_CE_LINE_BYTES - 1u);
            if (va > G15_SASS_FIN || k->cbank_size > G4F_LANZ_CB_BYTES ||
                kernel_check(k, v->param_count) != 0) {
                break;
            }
            bien++;
        }
        cp->dec_ok = bien == GSP_DEC_NK;
    }
    lx_printk("nouveau-lx: compute — decode nativo (%u kernels, %u KiB) %s\n", bien,
              (unsigned)((va - G15_SASS_VA) >> 10),
              cp->dec_ok ? "disponible" : "NO disponible");
}


/* Sonda de variantes del objeto de compute, para gastar UN ciclo de hardware en vez
 * de uno por hipótesis.
 *
 * Si la combinación que dice el catálogo del chip (clase de compute sobre el canal
 * de GR0) es rechazada, aquí se prueban las demás y se imprime el status de cada
 * una. No arregla nada por sí sola: convierte "RM_ALLOC falló" —un bit— en una
 * tabla que dice QUÉ acepta RM, que es lo que hace falta para el siguiente cambio.
 * Es el mismo patrón que se usó con las once variantes del canal (2026-07-28), y
 * por la misma razón: un ciclo de VFIO cuesta un reinicio o cerrar la sesión.
 *
 * Cada intento que sale bien se libera acto seguido: la sonda diagnostica, no deja
 * objetos vivos por ahí. Y usa un handle propio para no pisar el del compute de
 * verdad si alguna variante llega a existir. */
static void compute_probe_variantes(struct gsp_rm *rm, struct gsp_chan *chan)
{
    static const uint32_t clases[] = {
        BLACKWELL_COMPUTE_B, BLACKWELL_COMPUTE_A, HOPPER_COMPUTE_A,
        ADA_COMPUTE_A, AMPERE_COMPUTE_B, AMPERE_COMPUTE_A,
    };
    /* Los tres padres plausibles: el canal (lo que hace nouveau), el device y el
     * subdevice. Si RM acepta la clase sobre el device pero no sobre el canal, el
     * problema es el canal; si no la acepta sobre ninguno, es la clase o el chip. */
    struct { const char *nombre; uint32_t handle; } padres[3];
    unsigned np = 0;
    unsigned i, j;
    const uint32_t sonda = NVKM_RM_COMPUTE0 | 0x0f00u;

    padres[np].nombre = "canal";
    padres[np++].handle = chan->handle;
    padres[np].nombre = "device";
    padres[np++].handle = rm->device;
    padres[np].nombre = "subdevice";
    padres[np++].handle = rm->subdevice;

    lx_printk("nouveau-lx: --- sonda compute: %u clases x %u padres ---\n",
              (unsigned)(sizeof(clases) / sizeof(clases[0])), np);
    for (i = 0; i < sizeof(clases) / sizeof(clases[0]); i++) {
        /* Sólo las que el chip dice que NO existen se saltan: pedir una clase que
         * el catálogo no lista contesta INVALID_CLASS por una razón distinta y
         * ensucia la tabla. `gsp_rm_class_supported` devuelve -1 cuando no hay
         * catálogo (`GET_CLASSLIST_V2` falló), y entonces se prueban todas — que es
         * justo cuando más falta hace la sonda. */
        if (gsp_rm_class_supported(clases[i]) == 0) {
            lx_printk("nouveau-lx: sonda compute: cls=0x%04x no está en el "
                      "catálogo del chip — saltada\n", clases[i]);
            continue;
        }
        for (j = 0; j < np; j++) {
            uint32_t status = 0;
            int rc = gsp_rm_alloc(rm, padres[j].handle, sonda, clases[i],
                                  NULL, 0, &status);

            lx_printk("nouveau-lx: sonda compute: cls=0x%04x sobre %s "
                      "(0x%08x) -> %s (status=0x%x)\n",
                      clases[i], padres[j].nombre, padres[j].handle,
                      rc == 0 ? "ACEPTADO" : "rechazado", status);
            if (rc == 0) {
                gsp_rm_free(rm, sonda);
            }
        }
    }
    lx_printk("nouveau-lx: --- fin de la sonda; el motor del canal era %u "
              "(GR0=%u, COPY0=%u) ---\n",
              chan->engine, NV2080_ENGINE_TYPE_GR0, NV2080_ENGINE_TYPE_COPY0);
}

int gsp_compute_init(struct gsp_rm *rm, struct gsp_chan *chan,
                     struct gsp_compute *cp)
{
    if (!rm || !chan || !cp || !rm->ready || !chan->ready) {
        return -1;
    }
    memset(cp, 0, sizeof(*cp));
    cp->rm = rm;
    cp->chan = chan;
    cp->handle = NVKM_RM_COMPUTE0;
    cp->data_va = G4F_DATA_VA;
    cp->mv_va = G5_MV_VA;

    /* R5: los kernels salen del juego de SASS de la familia detectada, no de
     * unos símbolos fijos. La familia se decide con la clase de compute del
     * catálogo del chip; si no hay catálogo, con la familia del chip. */
    {
        static const struct gsp_sass_set *const sets[] = GSP_SASS_SETS;
        static const struct { const char *name; uint64_t va; unsigned params; }
        tabla[] = {
            { "saxpy",          G4F_SASS_VA, 4u },
            { "matvec",         G5_SASS_VA,  5u },
            { "matvec_q4k",     G7_SASS_VA,  5u },
            { "matvec_q80",     G8_SASS_VA,  5u },
            { "matmul",         G9_SASS_VA,  6u },
            { "softmax_rows",   G10_SASS_VA, 3u },
            { "layernorm_rows", G11_SASS_VA, 6u },
        };
        struct gsp_kernel *destinos[7] = {
            &cp->saxpy, &cp->matvec, &cp->matvec_q4k, &cp->matvec_q80,
            &cp->matmul, &cp->softmax_rows, &cp->layernorm_rows,
        };
        unsigned n = (unsigned)(sizeof(tabla) / sizeof(tabla[0]));
        unsigned i;

        {
            static const uint32_t cand[] = {
                BLACKWELL_COMPUTE_B, BLACKWELL_COMPUTE_A, HOPPER_COMPUTE_A,
                ADA_COMPUTE_A, AMPERE_COMPUTE_B, AMPERE_COMPUTE_A,
            };

            cp->cls = gsp_rm_class_pick("compute", cand,
                                        (unsigned)(sizeof(cand) / sizeof(cand[0])));
        }
        cp->family = gsp_family_from_class(cp->cls);
        if (cp->family == GSP_FAM_DESCONOCIDA) {
            cp->family = gsp_family_from_nv((int)gsp_nv_family_current());
        }
        cp->caps = gsp_family_caps_of(cp->family);
        cp->sass = gsp_sass_pick(sets, GSP_SASS_SET_COUNT, cp->family);
        if (!cp->sass) {
            lx_printk("nouveau-lx: compute — no hay SASS para la familia %s "
                      "(cls=0x%04x); compila con SOSO_SASS_ARCHS\n",
                      cp->caps ? cp->caps->nombre : "desconocida", cp->cls);
            return -1;
        }
        lx_printk("nouveau-lx: compute — familia %s, SASS %s, QMD %s\n",
                  cp->caps ? cp->caps->nombre : "desconocida", cp->sass->arch,
                  (cp->caps && cp->caps->qmd_version)
                      ? "escribible"
                      : "SIN layout en el árbol (no se lanzará)");

        for (i = 0; i < n; i++) {
            const struct gsp_sass_variant *v =
                gsp_sass_variant_of(cp->sass, tabla[i].name);
            struct gsp_kernel *k = destinos[i];

            if (!v) {
                lx_printk("nouveau-lx: compute — el juego %s no trae %s\n",
                          cp->sass->arch, tabla[i].name);
                return -1;
            }
            k->name = v->name;
            k->arch = cp->sass->arch;
            k->sass = v->sass;
            k->sass_len = v->sass_len;
            k->regcount = v->regcount;
            k->param_base = v->param_base;
            k->param_size = v->param_size;
            k->cbank_size = v->cbank_size;
            k->param_off = v->param_off;
            k->param_count = v->param_count;
            k->shared_size = v->shared_size;
            k->barrier_count = v->barrier_count;
            k->sass_va = tabla[i].va;
            if (kernel_check(k, tabla[i].params) != 0) {
                return -1;
            }
        }
        cp->launch_ok = (cp->caps && cp->caps->qmd_version != 0u &&
                         str_igual(cp->sass->arch, cp->caps->sass_arch)) ? 1 : 0;
    }

    /* GPRIM (opcional): el kernel de la escena 2D. Si falta o no cuadra, el compute sigue
     * funcionando sin él y el compositor cae a CPU. */
    {
        static const struct gsp_sass_set *const gsets[] = GSP_SASS_GPRIM_SETS;
        const struct gsp_sass_set *gs =
            gsp_sass_pick(gsets, GSP_SASS_GPRIM_COUNT, cp->family);
        const struct gsp_sass_variant *v = gs ? gsp_sass_variant_of(gs, "gprim") : 0;

        cp->gprim_ok = 0;
        if (v && str_igual(gs->arch, cp->sass->arch)) {
            struct gsp_kernel *k = &cp->gprim;

            k->name = v->name;
            k->arch = gs->arch;
            k->sass = v->sass;
            k->sass_len = v->sass_len;
            k->regcount = v->regcount;
            k->param_base = v->param_base;
            k->param_size = v->param_size;
            k->cbank_size = v->cbank_size;
            k->param_off = v->param_off;
            k->param_count = v->param_count;
            k->shared_size = v->shared_size;
            k->barrier_count = v->barrier_count;
            k->sass_va = G12_SASS_VA;
            if (kernel_check(k, 9u) == 0 && k->sass_len <= G_SASS_SLOT) {
                cp->gprim_ok = 1;
            }
        }
        lx_printk("nouveau-lx: compute — gprim (escena 2D) %s\n",
                  cp->gprim_ok ? "disponible" : "NO disponible en este juego de SASS");
    }

    /* gdn_paso (opcional): la recurrencia GDN del decode. Sin él va en CPU. */
    {
        static const struct gsp_sass_set *const dsets[] = GSP_SASS_GDN_SETS;
        const struct gsp_sass_set *ds =
            gsp_sass_pick(dsets, GSP_SASS_GDN_COUNT, cp->family);
        const struct gsp_sass_variant *v = ds ? gsp_sass_variant_of(ds, "gdn_paso") : 0;

        cp->gdn_ok = 0;
        if (v && str_igual(ds->arch, cp->sass->arch)) {
            struct gsp_kernel *k = &cp->gdn;

            k->name = v->name;
            k->arch = ds->arch;
            k->sass = v->sass;
            k->sass_len = v->sass_len;
            k->regcount = v->regcount;
            k->param_base = v->param_base;
            k->param_size = v->param_size;
            k->cbank_size = v->cbank_size;
            k->param_off = v->param_off;
            k->param_count = v->param_count;
            k->shared_size = v->shared_size;
            k->barrier_count = v->barrier_count;
            k->sass_va = G14_SASS_VA;
            if (kernel_check(k, 6u) == 0 && k->sass_len <= G_SASS_SLOT) {
                cp->gdn_ok = 1;
            }
        }
        lx_printk("nouveau-lx: compute — gdn_paso (recurrencia GDN) %s\n",
                  cp->gdn_ok ? "disponible" : "NO disponible en este juego de SASS");
    }

    cargar_dec(cp);

    /* matvec_iq (opcional): i-quants y Q5_K. Sólo con QMD de Ampere, que es el que
     * programa memoria compartida; sin él esos tipos se quedan en CPU. */
    {
        static const struct gsp_sass_set *const isets[] = GSP_SASS_IQ_SETS;
        const struct gsp_sass_set *is = GSP_SASS_IQ_COUNT
            ? gsp_sass_pick(isets, GSP_SASS_IQ_COUNT, cp->family) : 0;
        unsigned i, cargados = 0;

        cp->iq_ok = 0;
        if (is && str_igual(is->arch, cp->sass->arch) && cp->caps &&
            cp->caps->qmd_version == GSP_QMD_VERSION_AMPERE) {
            for (i = 0; i < GSP_IQ_NTIPOS; i++) {
                cargados += cargar_iq(&cp->matvec_iq[i], is, gsp_iq_tipos[i].nombre,
                                      GSP_IQ_VA(i), G13_IQ_SLOT, GSP_IQ_SHARED_BYTES) == 0;
            }
            cp->iq_ok = cargados == GSP_IQ_NTIPOS;
        }
        cp->mmq_ok = 0;
        if (cp->iq_ok) {
            for (i = 0, cargados = 0; i < GSP_IQ_NTIPOS; i++) {
                char nombre[16] = "matmul_iq";
                const char *id = gsp_iq_tipos[i].nombre + 9; /* tras "matvec_iq" */
                unsigned j = 9;

                while (*id && j + 1u < sizeof(nombre)) {
                    nombre[j++] = *id++;
                }
                nombre[j] = 0;
                cargados += cargar_iq(&cp->matmul_iq[i], is, nombre,
                                      G16_SASS_VA + (uint64_t)i * G13_IQ_SLOT, G13_IQ_SLOT,
                                      GSP_MMQ_SMEM) == 0;
            }
            cp->mmq_ok = cargados == GSP_IQ_NTIPOS;
        }
        lx_printk("nouveau-lx: compute — matmul_iq MMQ (prefill por bloques) %s\n",
                  cp->mmq_ok ? "disponible" : "NO disponible");
        lx_printk("nouveau-lx: compute — matvec_iq MMVQ (i-quants, Q4_K, Q5_K, Q6_K, Q8_0) %s\n",
                  cp->iq_ok ? "disponible"
                            : "NO disponible (i-quants y Q5_K a CPU; Q4_K y Q8_0 por su kernel en f32)");
    }

    /* Cada blob tiene que caber en el hueco que va hasta la VA del siguiente. */
    {
        const struct gsp_kernel *ks[7] = { &cp->saxpy, &cp->matvec, &cp->matvec_q4k,
                                          &cp->matvec_q80, &cp->matmul,
                                          &cp->softmax_rows, &cp->layernorm_rows };
        unsigned i;

        for (i = 0; i < 7u; i++) {
            uint64_t hueco = i + 1u < 7u ? ks[i + 1]->sass_va - ks[i]->sass_va
                                         : G_SASS_SLOT;

            if ((uint64_t)ks[i]->sass_len > hueco) {
                lx_printk("nouveau-lx: compute — el blob SASS de %s (%u B) no cabe "
                          "en su hueco de %llu B\n",
                          ks[i]->name, ks[i]->sass_len,
                          (unsigned long long)hueco);
                return -1;
            }
        }
    }

    if (gsp_dma_alloc(&cp->data, G4F_DATA_SIZE, "compute data") != 0) {
        return -1;
    }
    if (gsp_vmm_map(chan->vmm, cp->data_va, cp->data.phys, G4F_DATA_SIZE,
                    GSP_VMM_SYSMEM) != 0) {
        lx_printk("nouveau-lx: compute — no se pudo mapear la sysmem de datos\n");
        gsp_dma_free(&cp->data);
        return -1;
    }
    cp->mapped = 1;

    /* Staging de G5. No es fatal quedarse sin él: sin este búfer el matvec se
     * hace en CPU y el resto de G4f sigue en pie, así que se avisa y se sigue. */
    if (gsp_dma_alloc(&cp->mv, G5_MV_SIZE, "compute matvec") != 0) {
        lx_printk("nouveau-lx: compute — sin staging de matvec (G5 irá por CPU)\n");
    } else if (gsp_vmm_map(chan->vmm, cp->mv_va, cp->mv.phys, G5_MV_SIZE,
                           GSP_VMM_SYSMEM) != 0) {
        lx_printk("nouveau-lx: compute — no se pudo mapear el staging de matvec\n");
        gsp_dma_free(&cp->mv);
    } else {
        cp->mv_mapped = 1;
    }

    /* G6: staging de x/y completos para matvec residente (W en VRAM). */
    cp->res_va = G6_RES_VA;
    if (gsp_dma_alloc(&cp->res, G6_RES_SIZE, "compute matvec resident") != 0) {
        lx_printk("nouveau-lx: compute — sin staging G6 (matvec residente irá "
                  "por tandas)\n");
    } else if (gsp_vmm_map(chan->vmm, cp->res_va, cp->res.phys, G6_RES_SIZE,
                           GSP_VMM_SYSMEM) != 0) {
        lx_printk("nouveau-lx: compute — no se pudo mapear staging G6\n");
        gsp_dma_free(&cp->res);
    } else {
        cp->res_mapped = 1;
    }
    cp->rap_va = G6_RAP_VA;
    if (cp->res_mapped && gsp_dma_alloc_wb(&cp->rap, G6_RES_SIZE, "compute x/y WB") == 0) {
        if (gsp_vmm_map(chan->vmm, cp->rap_va, cp->rap.phys, G6_RES_SIZE,
                        GSP_VMM_SYSMEM) == 0) {
            cp->rap_mapped = 1;
        } else {
            gsp_dma_free(&cp->rap);
        }
    }
    lx_printk("nouveau-lx: compute — staging x/y de matvec en %s\n",
              cp->rap_mapped ? "WB (clflush)" : "UC");
    if (cp->rap_mapped && gsp_dma_alloc_wb(&cp->mms, G6_MMS_SIZE, "compute matmul x/y WB") == 0) {
        if (gsp_vmm_map(chan->vmm, G6_MMS_VA, cp->mms.phys, G6_MMS_SIZE,
                        GSP_VMM_SYSMEM) == 0) {
            /* Ninguna línea sucia que pueda escribirse en RAM encima del `y` de la GPU:
             * la CPU sólo vuelve a leer esta zona (y la invalida antes). */
            memset(cp->mms.va, 0, G6_MMS_SIZE);
            lx_dma_flush_range(cp->mms.va, G6_MMS_SIZE);
            cp->mms_mapped = 1;
        } else {
            gsp_dma_free(&cp->mms);
        }
    }
    lx_printk("nouveau-lx: compute — staging del matmul MMVQ %s\n",
              cp->mms_mapped ? "sí (2 MiB WB)" : "no: por G6_RES a tramos");
    /* Banco 0 + QMD por slot para los encolados (G4F_LANZ_VA). Sin ellos un lote
     * espera cada lanzamiento antes de preparar el siguiente: correcto, más lento. */
    /* Grafo (G4F_GRAFO_VA): en WB; se escribe una vez y se publica con clflush. */
    if (gsp_dma_alloc_wb(&cp->grafo, G4F_GRAFO_SIZE, "compute grafo") == 0) {
        if (gsp_vmm_map(chan->vmm, G4F_GRAFO_VA, cp->grafo.phys, G4F_GRAFO_SIZE,
                        GSP_VMM_SYSMEM) == 0) {
            memset(cp->grafo.va, 0, G4F_GRAFO_SIZE);
            lx_dma_flush_range(cp->grafo.va, G4F_GRAFO_SIZE);
            cp->grafo_mapped = 1;
        } else {
            gsp_dma_free(&cp->grafo);
        }
    }
    if (gsp_dma_alloc(&cp->lanz, G4F_LANZ_SIZE, "compute lanzamientos") == 0) {
        if (gsp_vmm_map(chan->vmm, G4F_LANZ_VA, cp->lanz.phys, G4F_LANZ_SIZE,
                        GSP_VMM_SYSMEM) == 0) {
            cp->lanz_mapped = 1;
        } else {
            gsp_dma_free(&cp->lanz);
        }
    }

    {
        uint32_t status = 0;

        if (gsp_rm_alloc(rm, chan->handle, cp->handle, cp->cls,
                         NULL, 0, &status) != 0) {
            lx_printk("nouveau-lx: RM_ALLOC compute rechazado (cls=0x%04x, "
                      "status=0x%x) — sondeando variantes en ESTE arranque\n",
                      cp->cls, status);
            compute_probe_variantes(rm, chan);
            /* En HW esto devolvió INVALID_CLASS (0x22) con la clase BIEN:
             * `cand[0]` es `BLACKWELL_COMPUTE_B`, que es lo que `rm/gb20x.c` pone
             * para este chip, y el mismo canal aceptó `BLACKWELL_DMA_COPY_B` sin
             * queja (2026-07-28).
             *
             * La hipótesis es que lo que no cuadra es el CANAL, no la clase: aquel
             * colgaba de un canal atado a `NV2080_ENGINE_TYPE_COPY0`, y un objeto
             * de compute necesita un canal del motor de gráficos (GR0 = 1). Por eso
             * el bring-up levanta ahora un segundo canal sobre GR0. Si aun así se
             * llega hasta aquí, la hipótesis era falsa — y la tabla que acaba de
             * imprimir la sonda dice qué acepta RM de verdad. */
            lx_printk("nouveau-lx: RM_ALLOC compute falló (cls=0x%04x) sobre el "
                      "canal 0x%08x del motor %u — si es INVALID_CLASS y el motor "
                      "no es GR0 (%u), el problema es el canal, no la clase\n",
                      cp->cls, chan->handle, chan->engine,
                      NV2080_ENGINE_TYPE_GR0);
            if (cp->mv_mapped) {
                gsp_dma_free(&cp->mv);
                cp->mv_mapped = 0;
            }
            gsp_dma_free(&cp->data);
            cp->mapped = 0;
            return -1;
        }
    }
    cp->ready = 1;
    lx_printk("nouveau-lx: compute listo cls=0x%04x handle=0x%08x sobre canal "
              "0x%08x (motor %u) — saxpy %u B/%u regs, matvec %u B/%u regs, "
              "staging G5 %s, G6 %s\n",
              cp->cls, cp->handle, chan->handle, chan->engine,
              cp->saxpy.sass_len, cp->saxpy.regcount,
              cp->matvec.sass_len, cp->matvec.regcount,
              cp->mv_mapped ? "listo" : "NO",
              cp->res_mapped ? "listo" : "NO");
    /* Marca de la variante de encolado, para leer el resultado de la prueba en
     * placa sin adivinar qué kernel había en el USB. */
    if (cp->caps && cp->caps->qmd_version == GSP_QMD_VERSION_AMPERE) {
        lx_printk("nouveau-lx: compute — encolado Ampere con ventanas local/compartida "
                  "(sin INVALIDATE_SKED_CACHES)\n");
    }
    return 0;
}

static int stage_sass_kernel(struct gsp_ce *ce, struct gsp_kernel *k,
                            uint64_t scratch_va, void *scratch_cpu,
                            unsigned scratch_bytes)
{
    unsigned off;

    if (!ce || !k || !k->sass_len) {
        return -1;
    }
    if (k->staged) {
        return 0;
    }
    if (!scratch_cpu || scratch_bytes == 0u) {
        return -1;
    }
    for (off = 0; off < k->sass_len; off += scratch_bytes) {
        unsigned c = k->sass_len - off;

        if (c > scratch_bytes) {
            c = scratch_bytes;
        }
        memcpy(scratch_cpu, k->sass + off, c);
        if (c < scratch_bytes) {
            memset((unsigned char *)scratch_cpu + c, 0, scratch_bytes - c);
        }
        __asm__ __volatile__("mfence" ::: "memory");

        {
            unsigned ce_bytes = c;

            if (ce_bytes < GSP_CE_LINE_BYTES &&
                scratch_bytes >= GSP_CE_LINE_BYTES) {
                ce_bytes = GSP_CE_LINE_BYTES;
            }
            if (gsp_ce_copy_sync(ce, k->sass_va + off, scratch_va, ce_bytes,
                                 GSP_CE_WAIT_MS) != 0) {
                return -1;
            }
        }
    }
    /* Banco 2 detrás del código (ver `cbank2_va`): mismo camino, otro origen. */
    if (k->cbank2_len) {
        struct gsp_kernel c2;

        memset(&c2, 0, sizeof(c2));
        c2.name = k->name;
        c2.sass = k->cbank2;
        c2.sass_len = k->cbank2_len;
        c2.sass_va = k->cbank2_va;
        if (!k->cbank2_va || stage_sass_kernel(ce, &c2, scratch_va, scratch_cpu,
                                               scratch_bytes) != 0) {
            return -1;
        }
    }
    k->staged = 1;
    return 0;
}

int gsp_compute_stage_sass(struct gsp_compute *cp, struct gsp_ce *ce,
                           struct gsp_kernel *k,
                           uint64_t scratch_va, void *scratch_cpu,
                           unsigned scratch_bytes)
{
    if (!cp || !cp->ready) {
        return -1;
    }
    return stage_sass_kernel(ce, k, scratch_va, scratch_cpu, scratch_bytes);
}

/* Sube a VRAM los blobs del juego que corresponde a la familia del chip,
 * antes de que exista el objeto de compute (y antes de GR0). Usa la familia
 * del chip porque el catálogo de clases aún no se ha consultado. */
int gsp_compute_stage_sass_bringup(struct gsp_ce *ce, uint64_t scratch_va,
                                   void *scratch_cpu, unsigned scratch_bytes)
{
    static const struct gsp_sass_set *const sets[] = GSP_SASS_SETS;
    static const uint64_t vas[] = {
        G4F_SASS_VA, G5_SASS_VA, G7_SASS_VA, G8_SASS_VA,
        G9_SASS_VA, G10_SASS_VA, G11_SASS_VA,
    };
    static const char *const nombres[] = {
        "saxpy", "matvec", "matvec_q4k", "matvec_q80",
        "matmul", "softmax_rows", "layernorm_rows",
    };
    unsigned familia = gsp_family_from_nv((int)gsp_nv_family_current());
    const struct gsp_sass_set *set = gsp_sass_pick(sets, GSP_SASS_SET_COUNT, familia);
    unsigned n = (unsigned)(sizeof(nombres) / sizeof(nombres[0]));
    unsigned subidos = 0;
    unsigned bytes = 0;
    unsigned i;

    if (!ce || !ce->ready || ce->stuck || !scratch_cpu || scratch_bytes == 0u) {
        return -1;
    }
    if (!set) {
        lx_printk("nouveau-lx: SASS de bring-up — sin juego para la familia %u\n",
                  familia);
        return -1;
    }
    /* Solo los cuatro primeros hacen falta en el bring-up; el resto se suben
     * cuando compute esté listo (misma función idempotente). */
    for (i = 0; i < n && i < 4u; i++) {
        const struct gsp_sass_variant *v = gsp_sass_variant_of(set, nombres[i]);
        struct gsp_kernel k;

        if (!v) {
            lx_printk("nouveau-lx: SASS de bring-up — %s no está en %s\n",
                      nombres[i], set->arch);
            return -1;
        }
        memset(&k, 0, sizeof(k));
        k.name = v->name;
        k.arch = set->arch;
        k.sass = v->sass;
        k.sass_len = v->sass_len;
        k.sass_va = vas[i];
        if (stage_sass_kernel(ce, &k, scratch_va, scratch_cpu, scratch_bytes) != 0) {
            lx_printk("nouveau-lx: SASS de bring-up — %s (%u B) no llegó a "
                      "VRAM\n", v->name, v->sass_len);
            return -1;
        }
        subidos++;
        bytes += v->sass_len;
    }
    lx_printk("nouveau-lx: SASS %s en VRAM — %u kernels, %u B\n", set->arch,
              subidos, bytes);
    return 0;
}

void gsp_compute_mark_sass_staged(struct gsp_compute *cp)
{
    if (!cp) {
        return;
    }
    cp->saxpy.staged = 1;
    cp->matvec.staged = 1;
    cp->matvec_q4k.staged = 1;
    cp->matvec_q80.staged = 1;
}

/* El prólogo del banco 0 (todo lo anterior a `param_base`) lo rellena el driver
 * de CUDA con su propio ABI, que no está documentado. De ahí escribimos ntid
 * (blockDim, c[0x0][0x0..0x8]) aquí, y nctaid (gridDim, c[0x0][0xc..0x14]) en
 * `gsp_compute_fill_qmd_grid`, que es donde se conoce la rejilla. Sin nctaid,
 * `gridDim.x` vale 0: el MMVQ de 0.3.81 repartía filas con ceil(rows/gridDim.x)
 * y en la ROG no hacía ninguna, `y = 0` en todos los cuantizados sin un error. */
static unsigned char *cbank_prepare(struct gsp_compute *cp,
                                    const struct gsp_kernel *k)
{
    unsigned char *cb = cb_cpu(cp);

    memset(cb, 0, k->cbank_size);
    *(uint32_t *)(cb + 0x0) = G4F_CTA_THREADS;
    *(uint32_t *)(cb + 0x4) = 1u;
    *(uint32_t *)(cb + 0x8) = 1u;
    /* Base de la ventana de memoria compartida (64 bits en c[0x0][0x18]). Un
     * puntero genérico que puede ser `xs` (matvec_q4k/q80: `xp = cols <= 4096 ?
     * xs : x`) se convierte sumándole esto, y con 0 el LD.E iba a la VA ~0x10:
     * falta de MMU en el primer lanzamiento (FIFO_ERROR_MMU_ERR_FLT, ROG,
     * 2026-10-12). Es la misma que se programa con SET_SHADER_SHARED_MEMORY_WINDOW. */
    *(uint32_t *)(cb + 0x18) = NVC7C0_SHADER_SHARED_WINDOW;
    *(uint32_t *)(cb + 0x1c) = 0u;  /* mitad alta: el pushbuffer manda A=0 */
    return cb + k->param_base;
}

void gsp_compute_set_params(struct gsp_compute *cp, float a, uint64_t x_va,
                            uint64_t y_va, unsigned n)
{
    const struct gsp_kernel *k = &cp->saxpy;
    unsigned char *p = cbank_prepare(cp, k);

    *(float *)(p + k->param_off[0]) = a;
    *(uint64_t *)(p + k->param_off[1]) = x_va;
    *(uint64_t *)(p + k->param_off[2]) = y_va;
    *(uint32_t *)(p + k->param_off[3]) = n;

    __asm__ __volatile__("mfence" ::: "memory");
}

void gsp_compute_set_mv_params(struct gsp_compute *cp, const struct gsp_kernel *k,
                               uint64_t w_va, uint64_t x_va, uint64_t y_va,
                               unsigned rows, unsigned cols)
{
    unsigned char *p = cbank_prepare(cp, k);

    *(uint64_t *)(p + k->param_off[0]) = w_va;
    *(uint64_t *)(p + k->param_off[1]) = x_va;
    *(uint64_t *)(p + k->param_off[2]) = y_va;
    /* `rows` y `cols` son `int` en el .cu: 32 bits, no 64. Escribir 8 B aquí
     * pisaría el siguiente parámetro. */
    *(uint32_t *)(p + k->param_off[3]) = rows;
    *(uint32_t *)(p + k->param_off[4]) = cols;

    __asm__ __volatile__("mfence" ::: "memory");
}

void gsp_compute_set_matmul_params(struct gsp_compute *cp, const struct gsp_kernel *k,
                                   uint64_t w_va, uint64_t x_va, uint64_t y_va,
                                   unsigned rows, unsigned cols, unsigned n)
{
    unsigned char *p = cbank_prepare(cp, k);

    *(uint64_t *)(p + k->param_off[0]) = w_va;
    *(uint64_t *)(p + k->param_off[1]) = x_va;
    *(uint64_t *)(p + k->param_off[2]) = y_va;
    *(uint32_t *)(p + k->param_off[3]) = rows;
    *(uint32_t *)(p + k->param_off[4]) = cols;
    *(uint32_t *)(p + k->param_off[5]) = n;

    __asm__ __volatile__("mfence" ::: "memory");
}

/* Mesa `gv100_pick_smem_size_kb` + `gv100_smem_size_to_hw`: la configuración
 * más pequeña del SM que da `smem` bytes a `wg` CTAs a la vez. */
static unsigned sm86_smem_config(unsigned smem, unsigned wg)
{
    static const unsigned kb[] = { 0u, 8u, 16u, 32u, 64u, 100u };
    const unsigned n = (unsigned)(sizeof(kb) / sizeof(kb[0]));
    unsigned cabe = (kb[n - 1u] * 1024u) / (smem ? smem : 1u);
    unsigned i;

    if (wg > cabe) {
        wg = cabe;
    }
    for (i = 0; i < n; i++) {
        if (kb[i] * 1024u >= smem * wg) {
            return kb[i] / 4u + 1u;
        }
    }
    return kb[n - 1u] / 4u + 1u;
}

static void gsp_compute_fill_qmd_v02_grid(struct gsp_compute *cp,
                                          const struct gsp_kernel *k,
                                          GspQmdV02 *qmd, unsigned grid_x,
                                          unsigned grid_y, unsigned sem_slot)
{
    /* QMD v03_00 (Ampere/Ada, clc6c0qmd.h; Mesa/nvk: major 3, minor 0). Las
     * direcciones del programa, del constant bank y del semáforo van como VA
     * absolutas SIN desplazar; sólo el tamaño del constant bank va en unidades
     * de 16 B. El QMD v01_07 que se escribía antes tiene otro mapa de bits. */
    uint64_t prog_va = k->sass_va;
    uint64_t cb_va = cb_gpu(cp);
    uint64_t sem_va = cp->data_va + G4F_SEM_SLOT(sem_slot);
    uint32_t cb_size = (k->cbank_size + 15u) & ~15u;

    memset(qmd, 0, sizeof(*qmd));
    qmd_set_bits(qmd->words, QMDV03_QMD_MAJOR_VERSION,
                 NVC6C0_QMDV03_00_QMD_MAJOR_VERSION_V03);
    qmd_set_bits(qmd->words, QMDV03_QMD_VERSION,
                 NVC6C0_QMDV03_00_QMD_VERSION_V00);
    qmd_set_bits(qmd->words, QMDV03_API_VISIBLE_CALL_LIMIT,
                 NVC6C0_QMDV03_00_API_VISIBLE_CALL_LIMIT_NO_CHECK);
    qmd_set_bits(qmd->words, QMDV03_SAMPLER_INDEX,
                 NVC6C0_QMDV03_00_SAMPLER_INDEX_INDEPENDENTLY);
    qmd_set_bits(qmd->words, QMDV03_SM_GLOBAL_CACHING_ENABLE, 1u);
    qmd_set_bits(qmd->words, QMDV03_INVALIDATE_INSTRUCTION_CACHE,
                 NVC6C0_QMDV03_00_INVALIDATE_INSTRUCTION_CACHE_TRUE);
    /* Las cachés de datos del SM (L1/textura) no ven lo que escriben el CE ni los
     * kernels anteriores. Sin invalidarlas, attn_output (iq3s 5120x6144) lanzado
     * justo después de attn_v (iq3xxs) leía datos viejos y daba error relativo
     * 1–17; repetido al instante salía bien. `ask` con qwen27-iq3 escribía texto
     * incoherente (ROG, 2026-12-08). Mesa/nvk y nvc0 las ponen todas. Las
     * posiciones son las de clc6c0qmd.h: 184/185 son otra cosa y romperlas
     * estropeaba los matvec pequeños. */
    qmd_set_bits(qmd->words, QMDV03_INVALIDATE_TEXTURE_HEADER_CACHE, 1u);
    qmd_set_bits(qmd->words, QMDV03_INVALIDATE_TEXTURE_SAMPLER_CACHE, 1u);
    qmd_set_bits(qmd->words, QMDV03_INVALIDATE_TEXTURE_DATA_CACHE, 1u);
    qmd_set_bits(qmd->words, QMDV03_INVALIDATE_SHADER_DATA_CACHE, 1u);
    qmd_set_bits(qmd->words, QMDV03_INVALIDATE_SHADER_CONSTANT_CACHE,
                 NVC6C0_QMDV03_00_INVALIDATE_SHADER_CONSTANT_CACHE_TRUE);

    qmd_set_bits(qmd->words, QMDV03_CTA_RASTER_WIDTH, grid_x ? grid_x : 1u);
    qmd_set_bits(qmd->words, QMDV03_CTA_RASTER_HEIGHT, grid_y ? grid_y : 1u);
    qmd_set_bits(qmd->words, QMDV03_CTA_RASTER_DEPTH, 1u);
    qmd_set_bits(qmd->words, QMDV03_CTA_THREAD_DIMENSION0, G4F_CTA_THREADS);
    qmd_set_bits(qmd->words, QMDV03_CTA_THREAD_DIMENSION1, 1u);
    qmd_set_bits(qmd->words, QMDV03_CTA_THREAD_DIMENSION2, 1u);

    qmd_set_bits(qmd->words, QMDV03_PROGRAM_ADDRESS_LOWER,
                 (uint32_t)(prog_va & 0xffffffffu));
    qmd_set_bits(qmd->words, QMDV03_PROGRAM_ADDRESS_UPPER,
                 (uint32_t)((prog_va >> 32) & 0x1ffffu));
    /* PROGRAM_PREFETCH_TYPE sale a 0, que es PREFETCH_LAUNCH. Sin dirección
     * ni tamaño el SKED prefetcha la VA 0 al hacer el PCAS y el PBDMA se
     * queda en PBDMA_HANG_DURING_HTE con un fallo de MMU (ROG, 2026-10-11,
     * después de quitar SET_QMD_VERSION). La dirección es la del SASS >>8
     * y el tamaño, el blob en bloques de 256 B. */
    {
        uint64_t pref = prog_va >> 8;
        unsigned pref_blocks = (k->sass_len + 255u) >> 8;

        if (pref_blocks == 0u) {
            pref_blocks = 1u;
        }
        if (pref_blocks > 511u) {
            pref_blocks = 511u;
        }
        qmd_set_bits(qmd->words, QMDV03_PROGRAM_PREFETCH_ADDR_LOWER_SHIFTED,
                     (uint32_t)pref);
        qmd_set_bits(qmd->words, QMDV03_PROGRAM_PREFETCH_ADDR_UPPER_SHIFTED,
                     (uint32_t)((pref >> 32) & 0x1ffu));
        qmd_set_bits(qmd->words, QMDV03_PROGRAM_PREFETCH_SIZE, pref_blocks);
        qmd_set_bits(qmd->words, QMDV03_PROGRAM_PREFETCH_TYPE, 0u);
    }

    /* Memoria compartida y barreras salen del cubin. Con 0 y 0, el
     * `__syncthreads()` de matvec_q4k/q80 (16 KiB de `xs`) se quedaba en
     * BAR.SYNC para siempre: semáforo a 0 y ni un RC (ROG, 2026-10-12). */
    {
        unsigned smem = (k->shared_size + 0xffu) & ~0xffu;
        unsigned wg = QMDV03_SM86_MAX_WARPS_PER_SM / (G4F_CTA_THREADS / 32u);

        qmd_set_bits(qmd->words, QMDV03_REGISTER_COUNT_V, k->regcount);
        qmd_set_bits(qmd->words, QMDV03_BARRIER_COUNT, k->barrier_count);
        qmd_set_bits(qmd->words, QMDV03_SHARED_MEMORY_SIZE, smem);
        qmd_set_bits(qmd->words, QMDV03_MIN_SM_CONFIG_SHARED_MEM_SIZE,
                     sm86_smem_config(smem, 1u));
        qmd_set_bits(qmd->words, QMDV03_TARGET_SM_CONFIG_SHARED_MEM_SIZE,
                     sm86_smem_config(smem, wg));
        qmd_set_bits(qmd->words, QMDV03_MAX_SM_CONFIG_SHARED_MEM_SIZE,
                     QMDV03_SM_CONFIG_SMEM_MAX_SM86);
    }

    qmd_set_bits(qmd->words, QMDV03_CONSTANT_BUFFER_VALID0,
                 NVC6C0_QMDV03_00_CONSTANT_BUFFER_VALID_TRUE);
    qmd_set_bits(qmd->words, QMDV03_CONSTANT_BUFFER_INVALIDATE0,
                 NVC6C0_QMDV03_00_CONSTANT_BUFFER_INVALIDATE_TRUE);
    qmd_set_bits(qmd->words, QMDV03_CONSTANT_BUFFER_ADDR_LOWER0,
                 (uint32_t)(cb_va & 0xffffffffu));
    qmd_set_bits(qmd->words, QMDV03_CONSTANT_BUFFER_ADDR_UPPER0,
                 (uint32_t)((cb_va >> 32) & 0x1ffffu));
    qmd_set_bits(qmd->words, QMDV03_CONSTANT_BUFFER_SIZE_SHIFTED4_0,
                 cb_size >> 4);
    /* Banco 2: constantes de 64 bits del compilador (`matvec_iq21`). Mismo
     * formato que el 0, cada banco 64 bits más allá (clc6c0qmd.h, (i)*64). */
    if (k->cbank2_len && k->cbank2_va) {
        uint64_t c2 = k->cbank2_va;

        qmd_set_bits(qmd->words, QMDV03_CONSTANT_BUFFER_VALID2,
                     NVC6C0_QMDV03_00_CONSTANT_BUFFER_VALID_TRUE);
        qmd_set_bits(qmd->words, QMDV03_CONSTANT_BUFFER_INVALIDATE2,
                     NVC6C0_QMDV03_00_CONSTANT_BUFFER_INVALIDATE_TRUE);
        qmd_set_bits(qmd->words, QMDV03_CONSTANT_BUFFER_ADDR_LOWER2,
                     (uint32_t)(c2 & 0xffffffffu));
        qmd_set_bits(qmd->words, QMDV03_CONSTANT_BUFFER_ADDR_UPPER2,
                     (uint32_t)((c2 >> 32) & 0x1ffffu));
        qmd_set_bits(qmd->words, QMDV03_CONSTANT_BUFFER_SIZE_SHIFTED4_2,
                     ((k->cbank2_len + 15u) & ~15u) >> 4);
    }

    /* Sin RELEASE ni su FE_SYSMEMBAR: el WFI del siguiente ya ordena, y la barrera
     * hacia sysmem la pone el último del grafo. */
    if (sem_slot == G4F_SEM_NINGUNO) {
        return;
    }
    qmd_set_bits(qmd->words, QMDV03_RELEASE0_ENABLE,
                 NVC6C0_QMDV03_00_RELEASE0_ENABLE_TRUE);
    qmd_set_bits(qmd->words, QMDV03_RELEASE0_MEMBAR_TYPE,
                 NVC6C0_QMDV03_00_RELEASE0_MEMBAR_TYPE_FE_SYSMEMBAR);
    qmd_set_bits(qmd->words, QMDV03_RELEASE0_STRUCTURE_SIZE,
                 NVC6C0_QMDV03_00_RELEASE0_STRUCTURE_SIZE_SEMAPHORE_ONE_WORD);
    qmd_set_bits(qmd->words, QMDV03_RELEASE0_ADDRESS_LOWER,
                 (uint32_t)(sem_va & 0xffffffffu));
    qmd_set_bits(qmd->words, QMDV03_RELEASE0_ADDRESS_UPPER,
                 (uint32_t)((sem_va >> 32) & 0xffu));
    qmd_set_bits(qmd->words, QMDV03_RELEASE0_PAYLOAD_LOWER, G4F_SEM_PAYLOAD);
}

void gsp_compute_fill_qmd_grid(struct gsp_compute *cp, const struct gsp_kernel *k,
                               GspQmdV05 *qmd, unsigned grid_x, unsigned grid_y,
                               unsigned sem_slot)
{
    /* nctaid en el banco 0 (ver `cbank_prepare`), junto a los parámetros que se
     * acaban de escribir para este mismo lanzamiento. */
    if (cp && cp->data.va) {
        uint32_t *cb = (uint32_t *)cb_cpu(cp);

        cb[3] = grid_x ? grid_x : 1u;
        cb[4] = grid_y ? grid_y : 1u;
        cb[5] = 1u;
    }
    if (cp && cp->caps && cp->caps->qmd_version == GSP_QMD_VERSION_AMPERE) {
        gsp_compute_fill_qmd_v02_grid(cp, k, (GspQmdV02 *)qmd, grid_x, grid_y,
                                      sem_slot);
        return;
    }

    uint64_t prog_shift = k->sass_va >> 4;
    uint64_t cb_va = cb_gpu(cp);
    uint64_t cb_shift = cb_va >> 6;
    uint64_t sem_va = cp->data_va + G4F_SEM_SLOT(sem_slot);
    /* SIZE_SHIFTED4 ⇒ redondeo a múltiplo de 16 B hacia arriba. */
    uint32_t cb_size = (k->cbank_size + 15u) & ~15u;

    memset(qmd, 0, sizeof(*qmd));
    qmd_set_bits(qmd->words, QMDV05_QMD_TYPE, NVCEC0_QMDV05_00_QMD_TYPE_GRID_CTA);
    qmd_set_bits(qmd->words, QMDV05_QMD_MAJOR_VERSION,
                 NVCEC0_QMDV05_00_QMD_MAJOR_VERSION_V05);
    qmd_set_bits(qmd->words, QMDV05_QMD_GROUP_ID, 0x1fu);
    qmd_set_bits(qmd->words, QMDV05_API_VISIBLE_CALL_LIMIT,
                 NVCEC0_QMDV05_00_API_VISIBLE_CALL_LIMIT_NO_CHECK);

    qmd_set_bits(qmd->words, QMDV05_GRID_WIDTH, grid_x ? grid_x : 1u);
    qmd_set_bits(qmd->words, QMDV05_GRID_HEIGHT, grid_y ? grid_y : 1u);
    qmd_set_bits(qmd->words, QMDV05_GRID_DEPTH, 1u);
    qmd_set_bits(qmd->words, QMDV05_CTA_THREAD_DIMENSION0, G4F_CTA_THREADS);
    qmd_set_bits(qmd->words, QMDV05_CTA_THREAD_DIMENSION1, 1u);
    qmd_set_bits(qmd->words, QMDV05_CTA_THREAD_DIMENSION2, 1u);

    qmd_set_bits(qmd->words, QMDV05_PROGRAM_ADDRESS_LOWER_S4,
                 (uint32_t)(prog_shift & 0xffffffffu));
    qmd_set_bits(qmd->words, QMDV05_PROGRAM_ADDRESS_UPPER_S4,
                 (uint32_t)((prog_shift >> 32) & 0x1ffffu));

    qmd_set_bits(qmd->words, QMDV05_REGISTER_COUNT, k->regcount);
    qmd_set_bits(qmd->words, QMDV05_BARRIER_COUNT, 0u);
    qmd_set_bits(qmd->words, QMDV05_SHARED_MEMORY_SIZE_S7, 0u);

    qmd_set_bits(qmd->words, QMDV05_CBANK0_ADDR_LOWER_S6,
                 (uint32_t)(cb_shift & 0xffffffffu));
    qmd_set_bits(qmd->words, QMDV05_CBANK0_ADDR_UPPER_S6,
                 (uint32_t)((cb_shift >> 32) & 0x7ffffu));
    qmd_set_bits(qmd->words, QMDV05_CBANK0_SIZE_S4, cb_size >> 4);
    qmd_set_bits(qmd->words, QMDV05_CBANK0_VALID,
                 NVCEC0_QMDV05_00_CONSTANT_BUFFER_VALID_TRUE);
    qmd_set_bits(qmd->words, QMDV05_CBANK0_INVALIDATE,
                 NVCEC0_QMDV05_00_CONSTANT_BUFFER_INVALIDATE_TRUE);

    qmd_set_bits(qmd->words, QMDV05_RELEASE_ENABLE0,
                 NVCEC0_QMDV05_00_RELEASE_ENABLE_TRUE);
    qmd_set_bits(qmd->words, QMDV05_RELEASE_STRUCTURE_SIZE0,
                 NVCEC0_QMDV05_00_RELEASE_STRUCTURE_SIZE_SEMAPHORE_ONE_WORD);
    qmd_set_bits(qmd->words, QMDV05_RELEASE_MEMBAR_TYPE0,
                 NVCEC0_QMDV05_00_RELEASE_MEMBAR_TYPE_FE_SYSMEMBAR);
    qmd_set_bits(qmd->words, QMDV05_RELEASE_SEM0_ADDR_LOWER,
                 (uint32_t)(sem_va & 0xffffffffu));
    qmd_set_bits(qmd->words, QMDV05_RELEASE_SEM0_ADDR_UPPER,
                 (uint32_t)((sem_va >> 32) & 0x1ffffffu));
    qmd_set_bits(qmd->words, QMDV05_RELEASE_SEM0_PAYLOAD_LOWER, G4F_SEM_PAYLOAD);
}

void gsp_compute_fill_qmd(struct gsp_compute *cp, const struct gsp_kernel *k,
                          GspQmdV05 *qmd, unsigned grid_x)
{
    gsp_compute_fill_qmd_grid(cp, k, qmd, grid_x, 1u, 0u);
}

int gsp_compute_encode_qmd(struct gsp_compute *cp, const GspQmdV05 *qmd,
                           unsigned *pb_off, unsigned *pb_len)
{
    struct gsp_chan *c;
    unsigned pos;
    unsigned start;
    uint64_t qmd_va;
    unsigned qmd_bytes;
    uint32_t set_object;
    uint32_t send_pcas;
    uint32_t send_sig;
    uint32_t sig_action;

    if (!cp || !cp->ready || !qmd) {
        return -1;
    }
    c = cp->chan;
    start = (unsigned)c->pb_pos;
    if (gsp_chan_pb_reserve(c, 96) < 0) {
        return -1;
    }
    pos = start;

    qmd_va = qmd_gpu(cp);
    if (cp->caps && cp->caps->qmd_version == GSP_QMD_VERSION_AMPERE) {
        qmd_bytes = (unsigned)sizeof(GspQmdV02);
        memcpy(qmd_cpu(cp), qmd->words, qmd_bytes);
        set_object = NVC7C0_SET_OBJECT;
        send_pcas = NVC7C0_SEND_PCAS_A;
    } else {
        qmd_bytes = (unsigned)sizeof(GspQmdV05);
        memcpy(qmd_cpu(cp), qmd->words, qmd_bytes);
        set_object = NVCEC0_SET_OBJECT;
        send_pcas = NVCEC0_SEND_PCAS_A;
    }
    /* Los dos cierran igual: SEND_PCAS_A (VA>>8) y luego
     * SEND_SIGNALING_PCAS2_B con INVALIDATE_COPY_SCHEDULE. El COPY trae el
     * QMD desde esa VA al SKED; no es una dependencia de otro QMD. Mesa
     * (nvk_CmdDispatchBase) usa PCAS_B solo hasta Turing y PCAS2 desde
     * Ampere. PCAS_B en la GA104 deja el SKED sin QMD y el PBDMA se queda
     * en PBDMA_HANG_DURING_HTE. Ampere programa las ventanas local/compartida
     * antes del PCAS. El QMD se queda en sysmem, como el búfer de subida de
     * Mesa.
     *
     * No se manda SET_QMD_VERSION. La versión va en el blob (major 3, minor
     * 0). El método, con 0x03000300 y con 0x00030003, lo contestó la GA104
     * con GR_CLASS_ERROR (ROG, 2026-10-11) y a partir de ahí la inferencia
     * cae a CPU.
     *
     * Tampoco se manda INVALIDATE_SKED_CACHES (0x298), y es el cambio de esta
     * prueba de placa. Mesa lo emite antes del primer PCAS con dato 0, y aquí
     * se emitió con 1 —que la GA104 contestó con GR_CLASS_ERROR: 0x400100 bit
     * 20, 0x400704=0x00010298, subcanal 1, método 0x298 (ROG, 2026-10-12)— y
     * luego con 0.
     *
     * El GR_CLASS_ERROR part=233 de diciembre (2026-12-05, y el 2026-12-07
     * con 0.3.67 y 0.3.73), seguido de FIFO GEN EXCP / PBDMA_HANG_DURING_HTE,
     * NO era de este preámbulo ni de este QMD, aunque llegaba al primer
     * matvec. Sus registros dicen 0x400704=0x000019d0: método 0x19d0
     * (CLEAR_SURFACE) en el **subcanal 0**, el del objeto 3D. Era la
     * autoprueba 3D del arranque, que comparte canal: su DATA_ERROR paraba GR
     * y el QMD se quedaba detrás. Antes de achacar un RC de GR al compute,
     * decodifica 0x400704 (mthd = & 0x3ffc, subc = bits 18:16).
     *
     * Así que quitar INVALIDATE_SKED_CACHES y las ventanas de shader en esa
     * tanda (f86cfc351) se decidió sobre una prueba que no medía el compute.
     * Con 0.3.74, ya sin la autoprueba 3D, la placa lo midió (2026-12-07): el
     * matvec f32 (sin memoria compartida) señaliza, pero el primer
     * matvec_q4k —que sí usa `xs` en memoria compartida— cuelga con pesos a
     * cero en sysmem y da GR_EXCEPTION part=233. Las ventanas vuelven: el SASS
     * de q4k/q80/q4_0/iq/gemma_capa convierte punteros genéricos sumando la
     * ventana compartida, y sin ella cae en la VA 0. INVALIDATE_SKED_CACHES
     * sigue fuera: su GR_CLASS_ERROR de octubre sí era suyo (0x400704 =
     * 0x00010298, subcanal 1). */
    send_sig = NVC7C0_SEND_SIGNALING_PCAS2_B;
    sig_action = NVC7C0_SEND_SIGNALING_PCAS2_B_PCAS_ACTION_INVALIDATE_COPY_SCHEDULE;
    __asm__ __volatile__("mfence" ::: "memory");

    cp_pb_set_object(c, &pos, GSP_COMPUTE_SUBCHANNEL, set_object, cp->cls);
    cp_pb_immd(c, &pos, 0u, NVC86F_WFI, 0u);
    if (cp->caps && cp->caps->qmd_version == GSP_QMD_VERSION_AMPERE) {
        /* Como nvk_push_dispatch_state_init, pero SIN invalidar el SKED (ver
         * arriba): hay que apartar las ventanas local y compartida de la VA 0
         * antes del PCAS, porque el SASS usa punteros genéricos que se
         * convierten sumándoles la ventana (c[0x0][0x18], cbank_prepare). */
        cp_pb_method(c, &pos, GSP_COMPUTE_SUBCHANNEL,
                     NVC7C0_SET_SHADER_SHARED_MEMORY_WINDOW_A, 2);
        cp_pb_write(c, &pos, 0u);
        cp_pb_write(c, &pos, NVC7C0_SHADER_SHARED_WINDOW);
        cp_pb_method(c, &pos, GSP_COMPUTE_SUBCHANNEL,
                     NVC7C0_SET_SHADER_LOCAL_MEMORY_WINDOW_A, 2);
        cp_pb_write(c, &pos, 0u);
        cp_pb_write(c, &pos, NVC7C0_SHADER_LOCAL_WINDOW);
    }
    cp_pb_method(c, &pos, GSP_COMPUTE_SUBCHANNEL, send_pcas, 1);
    cp_pb_write(c, &pos, (uint32_t)(qmd_va >> 8));
    cp_pb_immd(c, &pos, GSP_COMPUTE_SUBCHANNEL, send_sig, sig_action);

    if (pb_off) {
        *pb_off = start;
    }
    if (pb_len) {
        *pb_len = pos - start;
    }
    return 0;
}

/* Cuánto tarda un lanzamiento de verdad (de encolar a ver el semáforo). En la ROG
 * (2026-10-12) la GPU ya acierta pero va a 0,34 tok/s: unos 9 ms por matvec, que
 * es órdenes de magnitud más que el cálculo. Con esto se ve si la espera es de la
 * GPU o del camino hasta ella, y cuántos lanzamientos pasan de los 2 ms de sondeo
 * activo y caen al bucle de `lx_mdelay`. Una línea cada LAUNCH_STAT_CADA. */
#define LAUNCH_STAT_CADA 4000u
static uint64_t g_ls_ns, g_ls_max;
static unsigned g_ls_n, g_ls_lentos;

static void launch_stat(uint64_t ns, int lento)
{
    g_ls_ns += ns;
    if (ns > g_ls_max) {
        g_ls_max = ns;
    }
    g_ls_lentos += (unsigned)lento;
    if (++g_ls_n >= LAUNCH_STAT_CADA) {
        lx_printk("nouveau-lx: %u lanzamientos: media %llu us, max %llu us, %u "
                  "pasaron de %u us\n", g_ls_n,
                  (unsigned long long)(g_ls_ns / g_ls_n / 1000ull),
                  (unsigned long long)(g_ls_max / 1000ull), g_ls_lentos,
                  G4F_SPIN_US);
        g_ls_ns = g_ls_max = 0;
        g_ls_n = g_ls_lentos = 0;
    }
}

/* Encola el QMD de `k` y espera su semáforo. El semáforo tiene que estar a cero
 * ANTES de llamar aquí: quien stagea los datos es quien lo pone, porque es la
 * misma escritura que publica lo que el kernel va a leer.
 *
 * El rebobinado del pushbuffer está aquí y no en el bucle de tandas porque la
 * condición es "no cupo", no "voy por la tanda N": un QMD inline son ~900 B y en
 * los 4 KiB del pushbuffer caben cuatro. */
static int launch_wait_sem(struct gsp_compute *cp, const struct gsp_kernel *k,
                           unsigned grid_x, unsigned grid_y, unsigned sem_slot,
                           const char *what)
{
    GspQmdV05 qmd;
    unsigned pb_off = 0, pb_len = 0, waited;
    const volatile uint32_t *sem;
    extern uint64_t lx_ktime_get_ns(void);

    if (sem_slot >= G4F_SEM_COUNT) {
        return -1;
    }
    /* R5: nada de escribir un QMD que no es de esta familia ni de lanzar SASS
     * de otra arquitectura. Se comprueba aquí, antes del submit. */
    if (gsp_compute_launch_ready(cp, k, what) != 0) {
        return -1;
    }
    gsp_compute_fill_qmd_grid(cp, k, &qmd, grid_x, grid_y, sem_slot);
    if (gsp_compute_encode_qmd(cp, &qmd, &pb_off, &pb_len) != 0) {
        if (gsp_chan_pb_rewind(cp->chan) != 0 ||
            gsp_compute_encode_qmd(cp, &qmd, &pb_off, &pb_len) != 0) {
            lx_printk("nouveau-lx: %s — pushbuffer lleno y sin rebobinar\n", what);
            return -1;
        }
    }
    if (gsp_chan_submit(cp->chan, pb_off, pb_len) != 0) {
        lx_printk("nouveau-lx: %s — fallo al encolar QMD\n", what);
        return -1;
    }

    sem = (const volatile uint32_t *)cp_data(cp, G4F_SEM_SLOT(sem_slot));
    {
        uint64_t t_ini = lx_ktime_get_ns();
        uint64_t t_fin = t_ini + (uint64_t)G4F_SPIN_US * 1000ull;
        uint64_t t_now;

        do {
            __asm__ __volatile__("mfence" ::: "memory");
            if (*sem == G4F_SEM_PAYLOAD) {
                gsp_chan_ack_progress(cp->chan);
                launch_stat(lx_ktime_get_ns() - t_ini, 0);
                return 0;
            }
            t_now = lx_ktime_get_ns();
        } while (t_now < t_fin);
        for (waited = 0; waited <= G4F_WAIT_MS; waited++) {
            __asm__ __volatile__("mfence" ::: "memory");
            if (*sem == G4F_SEM_PAYLOAD) {
                gsp_chan_ack_progress(cp->chan);
                launch_stat(lx_ktime_get_ns() - t_ini, 1);
                return 0;
            }
            lx_mdelay(1);
        }
    }
    lx_printk("nouveau-lx: %s — el QMD no señalizó en %u ms (sem=0x%08x)\n",
              what, G4F_WAIT_MS, *sem);
    gsp_chan_dump(cp->chan, what);
    if (cp->rm && cp->rm->rpc) {
        gsp_rpc_drain(cp->rm->rpc, GSP_CE_RC_DRAIN_MS);
    }
    return -1;
}

static int launch_wait(struct gsp_compute *cp, const struct gsp_kernel *k,
                       unsigned grid, const char *what)
{
    return launch_wait_sem(cp, k, grid, 1u, 0u, what);
}

int gsp_compute_saxpy(struct gsp_compute *cp, struct gsp_ce *ce,
                      float a, const float *x, float *y, unsigned n,
                      uint64_t scratch_va, void *scratch_cpu)
{
    unsigned grid, i;
    float *gx, *gy;

    if (!cp || !cp->ready || !ce || !x || !y || n == 0 || n > G4F_MAX_N) {
        return -1;
    }

    if (gsp_compute_stage_sass(cp, ce, &cp->saxpy, scratch_va, scratch_cpu,
                               G4F_STAGE_CHUNK) != 0) {
        lx_printk("nouveau-lx: saxpy — fallo al copiar SASS a VRAM\n");
        return -1;
    }

    gx = (float *)cp_data(cp, G4F_X_OFF);
    gy = (float *)cp_data(cp, G4F_Y_OFF);
    for (i = 0; i < n; i++) {
        gx[i] = x[i];
        gy[i] = y[i];
    }
    *(uint32_t *)cp_data(cp, G4F_SEM_OFF) = 0;

    gsp_compute_set_params(cp, a, cp->data_va + G4F_X_OFF,
                           cp->data_va + G4F_Y_OFF, n);

    grid = (n + G4F_CTA_THREADS - 1u) / G4F_CTA_THREADS;
    if (launch_wait(cp, &cp->saxpy, grid, "saxpy") != 0) {
        return -1;
    }

    for (i = 0; i < n; i++) {
        y[i] = gy[i];
    }
    lx_printk("nouveau-lx: saxpy en GPU OK — n=%u grid=%u\n", n, grid);
    return 0;
}

/* Última forma de matvec anunciada por el log. Ver el final de
 * `gsp_compute_matvec_f32`. */
static unsigned g_mv_last_rows;
static unsigned g_mv_last_cols;

unsigned gsp_compute_mv_rows_per_tile(unsigned cols)
{
    unsigned rows;

    if (cols == 0u || cols > G5_MAX_COLS) {
        return 0u;
    }
    rows = G5_MV_W_BYTES / (cols * 4u);
    /* La tanda la limitan las DOS regiones: las filas que caben en W y los
     * resultados que caben en Y. Mirar solo W deja `y` corto en cuanto las
     * columnas son pocas (con cols=1 saldrían 59392 filas en 4 KiB de Y). */
    if (rows > G5_MAX_TILE_ROWS) {
        rows = G5_MAX_TILE_ROWS;
    }
    return rows;
}

void gsp_compute_mv_stage(struct gsp_compute *cp, const float *w, const float *x,
                          unsigned rows, unsigned cols, unsigned row0)
{
    unsigned char *gw = cp_mv(cp, G5_MV_W_OFF);
    unsigned char *gx = cp_mv(cp, G5_MV_X_OFF);

    /* `(unsigned long)` en el índice, no `unsigned`: con rows*cols de un modelo
     * de verdad (4096×4096 = 16 M floats) un producto de 32 bits se pasa de vuelta
     * y la tanda copiaría filas de otro sitio de la matriz. */
    memcpy(gw, w + (unsigned long)row0 * (unsigned long)cols,
           (unsigned long)rows * (unsigned long)cols * 4ul);
    memcpy(gx, x, (unsigned long)cols * 4ul);
    memset(cp_mv(cp, G5_MV_Y_OFF), 0, (unsigned long)rows * 4ul);
    /* El semáforo va a cero AQUÍ, en la misma tanda de escrituras que publica los
     * datos: si se pusiera antes del staging, un semáforo del lanzamiento anterior
     * todavía a `PAYLOAD` daría la tanda por buena sin que la GPU hiciera nada. */
    *(uint32_t *)cp_data(cp, G4F_SEM_OFF) = 0;
    __asm__ __volatile__("mfence" ::: "memory");
}

void gsp_compute_mv_read(struct gsp_compute *cp, float *y, unsigned rows,
                         unsigned row0)
{
    __asm__ __volatile__("mfence" ::: "memory");
    memcpy(y + row0, cp_mv(cp, G5_MV_Y_OFF), (unsigned long)rows * 4ul);
}

int gsp_compute_matvec_f32(struct gsp_compute *cp, struct gsp_ce *ce,
                           const float *w, unsigned rows, unsigned cols,
                           const float *x, float *y,
                           uint64_t scratch_va, void *scratch_cpu)
{
    unsigned per_tile, row0, tiles = 0;

    if (!cp || !cp->ready || !ce || !w || !x || !y || rows == 0u || cols == 0u) {
        return -1;
    }
    if (!cp->mv_mapped) {
        return -1;
    }
    per_tile = gsp_compute_mv_rows_per_tile(cols);
    if (per_tile == 0u) {
        lx_printk("nouveau-lx: matvec — %u columnas no caben en el staging "
                  "(tope %u)\n", cols, G5_MAX_COLS);
        return -1;
    }
    if (gsp_compute_stage_sass(cp, ce, &cp->matvec, scratch_va, scratch_cpu,
                               G4F_STAGE_CHUNK) != 0) {
        lx_printk("nouveau-lx: matvec — fallo al copiar SASS a VRAM\n");
        return -1;
    }

    for (row0 = 0u; row0 < rows; row0 += per_tile) {
        unsigned n = (rows - row0) < per_tile ? (rows - row0) : per_tile;
        unsigned grid = (n + G6_ROWS_PER_CTA - 1u) / G6_ROWS_PER_CTA;

        gsp_compute_mv_stage(cp, w, x, n, cols, row0);
        gsp_compute_set_mv_params(cp, &cp->matvec, cp->mv_va + G5_MV_W_OFF,
                                  cp->mv_va + G5_MV_X_OFF,
                                  cp->mv_va + G5_MV_Y_OFF, n, cols);
        /* Una tanda que falla aborta el matvec entero. Devolver 0 con las filas
         * de arriba hechas y las de abajo a medias sería lo peor de los dos
         * mundos: `soso-llm` se creería el vector y el modelo escupiría texto
         * plausible pero mal. Quien llama vuelve a CPU con la matriz intacta. */
        if (launch_wait(cp, &cp->matvec, grid, "matvec") != 0) {
            lx_printk("nouveau-lx: matvec — tanda %u (filas %u..%u de %u) falló\n",
                      tiles, row0, row0 + n, rows);
            return -1;
        }
        gsp_compute_mv_read(cp, y, n, row0);
        tiles++;
    }

    /* Una línea por FORMA, no por llamada. Un matvec por capa y por token son
     * miles de llamadas con las mismas dimensiones, y escribir eso por el puerto
     * serie costaría más que el propio cálculo — pero callar del todo dejaría sin
     * la única prueba de que el camino de GPU se está usando. Las formas se
     * repiten, así que esto se estabiliza en unas pocas líneas por modelo. */
    if (rows != g_mv_last_rows || cols != g_mv_last_cols) {
        g_mv_last_rows = rows;
        g_mv_last_cols = cols;
        lx_printk("nouveau-lx: matvec en GPU OK — %ux%u en %u tanda(s) de %u "
                  "filas\n", rows, cols, tiles, per_tile);
    }
    return 0;
}

int gsp_compute_matvec_resident(struct gsp_compute *cp, struct gsp_ce *ce,
                                uint64_t w_va, unsigned rows, unsigned cols,
                                const float *x, float *y,
                                uint64_t scratch_va, void *scratch_cpu)
{
    unsigned grid;
    float *gx, *gy;
    uint64_t x_va, y_va;
    extern uint64_t lx_ktime_get_ns(void);
    uint64_t t0, t1;

    if (!cp || !cp->ready || !ce || !x || !y || rows == 0u || cols == 0u ||
        w_va == 0) {
        return -1;
    }
    if (!cp->res_mapped) {
        return -1;
    }
    if (cols > G5_MAX_COLS) {
        lx_printk("nouveau-lx: matvec residente — %u columnas > tope %u\n",
                  cols, G5_MAX_COLS);
        return -1;
    }
    if ((unsigned long)cols * 4ul > G6_RES_X_BYTES) {
        return -1;
    }

    if (gsp_compute_stage_sass(cp, ce, &cp->matvec, scratch_va, scratch_cpu,
                               G4F_STAGE_CHUNK) != 0) {
        return -1;
    }

    gx = (float *)io_cpu(cp, G6_RES_X_OFF);
    gy = (float *)io_cpu(cp, G6_RES_Y_OFF);
    memcpy(gx, x, (unsigned long)cols * 4ul);
    x_va = x_en_vram(cp, ce, (unsigned long)cols * 4ul);
    y_va = io_va(cp, G6_RES_Y_OFF);
    (void)gy;
    t0 = lx_ktime_get_ns();

    if (rows <= G6_MAX_ROWS) {
        if ((unsigned long)rows * 4ul > G6_RES_Y_BYTES) {
            return -1;
        }
        io_y_limpia(cp, (unsigned long)rows * 4ul);
        *(uint32_t *)cp_data(cp, G4F_SEM_OFF) = 0;
        __asm__ __volatile__("mfence" ::: "memory");

        gsp_compute_set_mv_params(cp, &cp->matvec, w_va, x_va, y_va, rows, cols);
        grid = (rows + G6_ROWS_PER_CTA - 1u) / G6_ROWS_PER_CTA;
        if (launch_wait(cp, &cp->matvec, grid, "matvec-res") != 0) {
            return -1;
        }
        io_y_leer(cp, y, (unsigned long)rows * 4ul);
    } else {
        unsigned row0, qmds = 0;

        for (row0 = 0u; row0 < rows; row0 += G6_MAX_ROWS) {
            unsigned n = (rows - row0) < G6_MAX_ROWS ? (rows - row0) : G6_MAX_ROWS;
            uint64_t w_chunk = w_va + (uint64_t)row0 * (uint64_t)cols * 4ull;

            if ((unsigned long)n * 4ul > G6_RES_Y_BYTES) {
                return -1;
            }
            io_y_limpia(cp, (unsigned long)n * 4ul);
            *(uint32_t *)cp_data(cp, G4F_SEM_OFF) = 0;
            __asm__ __volatile__("mfence" ::: "memory");

            gsp_compute_set_mv_params(cp, &cp->matvec, w_chunk, x_va, y_va, n,
                                      cols);
            grid = (n + G6_ROWS_PER_CTA - 1u) / G6_ROWS_PER_CTA;
            if (launch_wait(cp, &cp->matvec, grid, "matvec-res") != 0) {
                lx_printk("nouveau-lx: matvec residente — tanda falló "
                          "(filas %u..%u de %u)\n", row0, row0 + n, rows);
                return -1;
            }
            io_y_leer(cp, y + row0, (unsigned long)n * 4ul);
            qmds++;
        }
        t1 = lx_ktime_get_ns();
        (void)t0;
        (void)t1;
        (void)qmds;
        return 0;
    }
    t1 = lx_ktime_get_ns();
    (void)t0;
    (void)t1;

    return 0;
}

/* VA de `x` para el kernel: la copia en VRAM si la hay (ver `x_vram_va`), o el
 * staging de sysmem si no. Copia páginas enteras: lo que sobra del staging tras
 * `x` es basura que nadie lee, y así el CE sólo ve copias multilínea de página. */
/* Copia el staging de `x` a `dst` en VRAM con el CE (síncrono). 0 si no se pudo. */
static uint64_t x_a_vram(struct gsp_compute *cp, struct gsp_ce *ce,
                         unsigned long bytes, uint64_t dst)
{
    uint64_t src = io_va(cp, G6_RES_X_OFF);
    unsigned long pag = (bytes + 4095ul) & ~4095ul;

    /* El CE o el kernel pueden leer sin snoop: las líneas de `x` tienen que estar en RAM. */
    io_publicar(cp, G6_RES_X_OFF, bytes);
    if (!dst || !ce || bytes == 0ul || pag > G6_RES_X_BYTES) {
        return 0;
    }
    if (gsp_ce_copy_sync(ce, dst, src, (uint32_t)pag, GSP_CE_WAIT_MS) != 0) {
        return 0;
    }
    return dst;
}

static uint64_t x_en_vram(struct gsp_compute *cp, struct gsp_ce *ce,
                          unsigned long bytes)
{
    uint64_t va = x_a_vram(cp, ce, bytes, cp->x_vram_va);

    /* Sin copia en VRAM sigue siendo correcto leer el staging, sólo más lento. */
    return va ? va : io_va(cp, G6_RES_X_OFF);
}

/* Bytes que ocupa una fila de `cols` columnas en `dtype`. Devuelve 0 si el dtype no
 * tiene kernel o `cols` no es número entero de bloques: es la aritmética que decide
 * qué trozo de VRAM lee el warp, y equivocarla no da error — da la fila del tensor
 * de al lado y un vector perfectamente creíble. */
static unsigned long q_row_bytes(unsigned dtype, unsigned cols)
{
    unsigned elems, bytes;

    switch (dtype) {
    case GSP_DTYPE_Q4_K:
        elems = Q4K_BLOCK_ELEMS;
        bytes = Q4K_BLOCK_BYTES;
        break;
    case GSP_DTYPE_Q8_0:
        elems = Q80_BLOCK_ELEMS;
        bytes = Q80_BLOCK_BYTES;
        break;
    default: {
        int i = iq_indice(dtype);

        if (i < 0) {
            return 0ul;
        }
        elems = 256u;
        bytes = gsp_iq_tipos[i].bloque;
        break;
    }
    }
    if (cols == 0u || (cols % elems) != 0u) {
        return 0ul;
    }
    return ((unsigned long)cols / elems) * bytes;
}

/* El kernel de un matvec cuantizado: el MMVQ (`matvec_iq<id>`) si la familia cargó y
 * hay tablas en VRAM; si no, Q4_K y Q8_0 tienen su kernel en f32 y el resto no va. */
static struct gsp_kernel *q_kernel(struct gsp_compute *cp, unsigned dtype)
{
    int i = iq_indice(dtype);

    if (i >= 0 && cp->iq_ok && cp->iq_tab_va) {
        return &cp->matvec_iq[i];
    }
    switch (dtype) {
    case GSP_DTYPE_Q4_K:
        return &cp->matvec_q4k;
    case GSP_DTYPE_Q8_0:
        return &cp->matvec_q80;
    default:
        return NULL;
    }
}

static int es_mmvq(const struct gsp_compute *cp, const struct gsp_kernel *k)
{
    return k >= &cp->matvec_iq[0] && k < &cp->matvec_iq[GSP_IQ_NTIPOS];
}

/* Rejilla de un matvec cuantizado. `matvec_iq` cuantiza `x` entera en cada CTA, así
 * que no conviene tener muchos más CTAs de los que llenan la GPU: 8 filas por CTA
 * (un warp por fila) hasta 256 CTAs, y a partir de ahí más filas por CTA, hasta 32.
 * El kernel reparte con rpc = ceil(rows / grid), vale para cualquier rejilla. Medido
 * en la GPU del host con tools/gpu-iq/validar.py. */
static unsigned q_grid(const struct gsp_compute *cp, const struct gsp_kernel *k,
                       unsigned rows)
{
    unsigned g = (rows + G6_ROWS_PER_CTA - 1u) / G6_ROWS_PER_CTA;

    if (es_mmvq(cp, k)) {
        unsigned min32 = (rows + 31u) / 32u;

        if (g > 256u) {
            g = 256u;
        }
        if (g < min32) {
            g = min32;
        }
    }
    return g;
}

/* Parámetros de un matvec cuantizado. Los de `matvec_iq` son los cinco de siempre
 * más `row_bytes` (long) y el puntero a las tablas, y su memoria compartida depende
 * de `cols` (GSP_IQ_SMEM): se deja en el kernel para que la recoja el QMD. */
static void set_q_params(struct gsp_compute *cp, const struct gsp_kernel *k,
                         unsigned dtype, uint64_t w_va, uint64_t x_va,
                         uint64_t y_va, unsigned rows, unsigned cols)
{
    gsp_compute_set_mv_params(cp, k, w_va, x_va, y_va, rows, cols);
    if (es_mmvq(cp, k)) {
        unsigned char *p = cb_cpu(cp) + k->param_base;

        *(uint64_t *)(p + k->param_off[5]) = q_row_bytes(dtype, cols);
        *(uint64_t *)(p + k->param_off[6]) = cp->iq_tab_va;
        /* Un vector: el matvec de siempre. `gsp_compute_matmul_q_resident` lo sube. */
        *(int32_t *)(p + k->param_off[7]) = 1;
        ((struct gsp_kernel *)k)->shared_size = GSP_IQ_SMEM(cols);
        __asm__ __volatile__("mfence" ::: "memory");
    }
}

/* Una vez por arranque, antes del primer matvec cuantizado: un CTA con los pesos a
 * cero en el staging de sysmem y otro con las primeras filas del tensor en VRAM.
 * En la ROG (2026-10-12) q4k/q80 no señalizaban, sin RC ni falta de MMU, y ahí se
 * juntan dos cosas que la sonda de 64×64 no toca: el kernel con `xs` + barrera, y el
 * SM leyendo VRAM por páginas de 2 MiB. Si cuelga el primero es el kernel o su QMD;
 * si sólo cuelga el segundo, el mapeo. Un bloque a cero decodifica a 0 en los dos
 * formatos, así que el primero no lee nada que no sea nuestro. */
static int g_q_diag_hecho;
/* Lo mismo, una vez por kernel de `matvec_iq`: son seis binarios distintos. */
static unsigned g_iq_diag_hecho;

static int q_diag(struct gsp_compute *cp, struct gsp_kernel *k, uint64_t w_va,
                  unsigned dtype, unsigned cols, uint64_t x_va, uint64_t y_va)
{
    unsigned long rb = q_row_bytes(dtype, cols);
    unsigned rows = G6_ROWS_PER_CTA;

    if (!cp->mv_mapped || rb * rows > G5_MV_W_BYTES) {
        lx_printk("nouveau-lx: diag %s — sin staging para %u columnas, no se mide\n",
                  k->name, cols);
        return 0;
    }
    memset(cp_mv(cp, G5_MV_W_OFF), 0, rb * rows);
    io_y_limpia(cp, (unsigned long)rows * 4ul);
    *(uint32_t *)cp_data(cp, G4F_SEM_OFF) = 0;
    __asm__ __volatile__("mfence" ::: "memory");
    set_q_params(cp, k, dtype, cp->mv_va + G5_MV_W_OFF, x_va, y_va, rows, cols);
    if (launch_wait(cp, k, 1u, "diag-q pesos en sysmem") != 0) {
        lx_printk("nouveau-lx: diag %s %ux%u — pesos en sysmem: CUELGA (kernel/QMD)\n",
                  k->name, rows, cols);
        return -1;
    }
    lx_printk("nouveau-lx: diag %s %ux%u — pesos en sysmem: OK\n", k->name, rows, cols);

    io_y_limpia(cp, (unsigned long)rows * 4ul);
    *(uint32_t *)cp_data(cp, G4F_SEM_OFF) = 0;
    __asm__ __volatile__("mfence" ::: "memory");
    set_q_params(cp, k, dtype, w_va, x_va, y_va, rows, cols);
    if (launch_wait(cp, k, 1u, "diag-q pesos en VRAM") != 0) {
        lx_printk("nouveau-lx: diag %s %ux%u — pesos en VRAM (VA 0x%llx): CUELGA "
                  "(mapeo)\n", k->name, rows, cols, (unsigned long long)w_va);
        return -1;
    }
    lx_printk("nouveau-lx: diag %s %ux%u — pesos en VRAM (VA 0x%llx): OK\n",
              k->name, rows, cols, (unsigned long long)w_va);
    return 0;
}

int gsp_compute_matvec_q_resident(struct gsp_compute *cp, struct gsp_ce *ce,
                                  uint64_t w_va, unsigned dtype, unsigned rows,
                                  unsigned cols, const float *x, float *y,
                                  uint64_t scratch_va, void *scratch_cpu,
                                  unsigned scratch_bytes)
{
    struct gsp_kernel *k;
    unsigned grid;
    float *gx, *gy;
    uint64_t x_va, y_va;

    if (!cp || !cp->ready || !ce || !x || !y || rows == 0u || cols == 0u ||
        w_va == 0) {
        return -1;
    }
    if (!cp->res_mapped) {
        return -1;
    }
    k = q_kernel(cp, dtype);
    if (!k || k->sass_len == 0u || q_row_bytes(dtype, cols) == 0ul) {
        return -1;
    }
    /* Mismos topes que el matvec f32 residente, y por la misma razón: los fija el
     * staging de x e y, que siguen siendo f32. Lo que cambia es la MATRIZ, que no
     * pasa por el staging. */
    if (cols > G5_MAX_COLS || rows > G6_MAX_ROWS) {
        lx_printk("nouveau-lx: matvec-q residente — %ux%u fuera de topes (%u/%u)\n",
                  rows, cols, G6_MAX_ROWS, G5_MAX_COLS);
        return -1;
    }
    if ((unsigned long)cols * 4ul > G6_RES_X_BYTES ||
        (unsigned long)rows * 4ul > G6_RES_Y_BYTES) {
        return -1;
    }

    if (gsp_compute_stage_sass(cp, ce, k, scratch_va, scratch_cpu,
                               scratch_bytes) != 0) {
        return -1;
    }

    gx = (float *)io_cpu(cp, G6_RES_X_OFF);
    gy = (float *)io_cpu(cp, G6_RES_Y_OFF);
    memcpy(gx, x, (unsigned long)cols * 4ul);
    x_va = x_en_vram(cp, ce, (unsigned long)cols * 4ul);
    y_va = io_va(cp, G6_RES_Y_OFF);
    (void)gy;

    if (rows >= G6_ROWS_PER_CTA) {
        int iq = iq_indice(dtype);
        int toca = iq >= 0 ? !(g_iq_diag_hecho & (1u << iq)) : !g_q_diag_hecho;

        if (toca) {
            if (iq >= 0) {
                g_iq_diag_hecho |= 1u << iq;
            } else {
                g_q_diag_hecho = 1;
            }
            if (q_diag(cp, k, w_va, dtype, cols, x_va, y_va) != 0) {
                return -1;
            }
        }
    }

    io_y_limpia(cp, (unsigned long)rows * 4ul);
    *(uint32_t *)cp_data(cp, G4F_SEM_OFF) = 0;
    __asm__ __volatile__("mfence" ::: "memory");

    set_q_params(cp, k, dtype, w_va, x_va, y_va, rows, cols);

    grid = q_grid(cp, k, rows);
    if (launch_wait(cp, k, grid, k->name) != 0) {
        return -1;
    }

    io_y_leer(cp, y, (unsigned long)rows * 4ul);

    return 0;
}

int gsp_compute_matmul_resident(struct gsp_compute *cp, struct gsp_ce *ce,
                                uint64_t w_va, unsigned rows, unsigned cols,
                                unsigned n, const float *x, float *y,
                                uint64_t scratch_va, void *scratch_cpu)
{
    unsigned batch0, grid_x, grid_y, max_n;
    float *gx, *gy;
    uint64_t x_va, y_va;

    if (!cp || !cp->ready || !ce || !x || !y || rows == 0u || cols == 0u ||
        n == 0u || w_va == 0) {
        return -1;
    }
    if (!cp->res_mapped) {
        return -1;
    }
    if (cols > G5_MAX_COLS) {
        return -1;
    }
    if (gsp_compute_stage_sass(cp, ce, &cp->matmul, scratch_va, scratch_cpu,
                               G4F_STAGE_CHUNK) != 0) {
        return -1;
    }

    max_n = G6_RES_X_BYTES / ((unsigned long)cols * 4ul);
    if (max_n == 0u) {
        return -1;
    }
    if (max_n > G6_RES_Y_BYTES / ((unsigned long)rows * 4ul)) {
        max_n = G6_RES_Y_BYTES / ((unsigned long)rows * 4ul);
    }
    if (max_n == 0u) {
        return -1;
    }

    gx = (float *)io_cpu(cp, G6_RES_X_OFF);
    gy = (float *)io_cpu(cp, G6_RES_Y_OFF);
    x_va = io_va(cp, G6_RES_X_OFF);
    y_va = io_va(cp, G6_RES_Y_OFF);
    (void)gy;

    for (batch0 = 0u; batch0 < n; batch0 += max_n) {
        unsigned bn = (n - batch0) < max_n ? (n - batch0) : max_n;

        memcpy(gx, x + (unsigned long)batch0 * cols,
               (unsigned long)bn * cols * 4ul);
        x_va = x_en_vram(cp, ce, (unsigned long)bn * cols * 4ul);
        io_y_limpia(cp, (unsigned long)bn * rows * 4ul);
        *(uint32_t *)cp_data(cp, G4F_SEM_OFF) = 0;
        __asm__ __volatile__("mfence" ::: "memory");

        gsp_compute_set_matmul_params(cp, &cp->matmul, w_va, x_va, y_va,
                                      rows, cols, bn);
        grid_x = (rows + G6_ROWS_PER_CTA - 1u) / G6_ROWS_PER_CTA;
        grid_y = bn;
        if (launch_wait_sem(cp, &cp->matmul, grid_x, grid_y, 0u,
                            "matmul-res") != 0) {
            return -1;
        }
        io_y_leer(cp, y + (unsigned long)batch0 * rows, (unsigned long)bn * rows * 4ul);
    }
    return 0;
}

/* GPRIM: ver gsp_compute.h. Reparto de la reserva residente (sysmem coherente que la GPU lee
 * por la VA space): X = primitivas en 0 y fuente PSF2 en 4 KiB; Y = celdas. */
#define GPRIM_PSF_OFF  0x1000u
#define GPRIM_MAX_PRIMS 32u

int gsp_compute_gprim(struct gsp_compute *cp, struct gsp_ce *ce, uint64_t rt_va,
                      unsigned pitch_px, unsigned w, unsigned h, unsigned fmt,
                      const void *prims, unsigned nprims,
                      const void *psf, unsigned psf_len,
                      const void *cells, unsigned ncells,
                      uint64_t scratch_va, void *scratch_cpu)
{
    unsigned char *rx;
    unsigned char *ry;
    unsigned grid_x;

    if (!cp || !cp->ready || !cp->gprim_ok || !ce || rt_va == 0u || w == 0u ||
        h == 0u || pitch_px < w || nprims == 0u || !prims) {
        return -1;
    }
    if (!cp->res_mapped || nprims > GPRIM_MAX_PRIMS || fmt > 1u) {
        return -1;
    }
    if (psf_len > G6_RES_X_BYTES - GPRIM_PSF_OFF ||
        (unsigned long)ncells * 12ul > G6_RES_Y_BYTES) {
        return -1;
    }
    if ((psf_len != 0u && !psf) || (ncells != 0u && !cells)) {
        return -1;
    }
    if (gsp_compute_stage_sass(cp, ce, &cp->gprim, scratch_va, scratch_cpu,
                               G4F_STAGE_CHUNK) != 0) {
        return -1;
    }

    rx = cp_res(cp, G6_RES_X_OFF);
    ry = cp_res(cp, G6_RES_Y_OFF);
    memcpy(rx, prims, (unsigned long)nprims * 64ul);
    if (psf_len) {
        memcpy(rx + GPRIM_PSF_OFF, psf, psf_len);
    }
    if (ncells) {
        memcpy(ry, cells, (unsigned long)ncells * 12ul);
    }
    *(uint32_t *)cp_data(cp, G4F_SEM_OFF) = 0;
    __asm__ __volatile__("mfence" ::: "memory");

    {
        const struct gsp_kernel *k = &cp->gprim;
        unsigned char *p = cbank_prepare(cp, k);

        *(uint64_t *)(p + k->param_off[0]) = rt_va;
        *(uint32_t *)(p + k->param_off[1]) = pitch_px;
        *(uint32_t *)(p + k->param_off[2]) = w;
        *(uint32_t *)(p + k->param_off[3]) = h;
        *(uint32_t *)(p + k->param_off[4]) = fmt;
        *(uint64_t *)(p + k->param_off[5]) = cp->res_va + G6_RES_X_OFF;
        *(uint32_t *)(p + k->param_off[6]) = nprims;
        *(uint64_t *)(p + k->param_off[7]) = cp->res_va + G6_RES_Y_OFF;
        *(uint64_t *)(p + k->param_off[8]) = cp->res_va + G6_RES_X_OFF + GPRIM_PSF_OFF;
        __asm__ __volatile__("mfence" ::: "memory");
    }

    grid_x = (w + G4F_CTA_THREADS - 1u) / G4F_CTA_THREADS;
    if (launch_wait_sem(cp, &cp->gprim, grid_x, h, 0u, "gprim") != 0) {
        return -1;
    }
    __asm__ __volatile__("mfence" ::: "memory");
    return 0;
}

static int esperar_slots(struct gsp_compute *cp, unsigned mask);

int gsp_compute_gdn_paso(struct gsp_compute *cp, struct gsp_ce *ce, uint64_t estado_va,
                         const float *entrada, unsigned n_k, unsigned n_v, unsigned d,
                         float *salida, uint64_t scratch_va, void *scratch_cpu)
{
    struct gsp_kernel *k;
    unsigned long n_in, n_out;
    unsigned por_cta;
    uint64_t x_va;

    if (!cp || !cp->ready || !cp->gdn_ok || !ce || !entrada || !salida || estado_va == 0 ||
        n_k == 0u || n_v == 0u || d == 0u || d > G4F_CTA_THREADS || n_v % n_k != 0u ||
        !cp->res_mapped || !cp->x_vram_va) {
        return -1;
    }
    k = &cp->gdn;
    n_in = (2ul * n_k + n_v) * d + 2ul * n_v;
    n_out = (unsigned long)n_v * d;
    por_cta = G4F_CTA_THREADS / d;
    if (n_in * 4ul > G6_RES_X_BYTES || n_out * 4ul > G6_RES_Y_BYTES) {
        return -1;
    }
    if (gsp_compute_stage_sass(cp, ce, k, scratch_va, scratch_cpu, G4F_STAGE_CHUNK) != 0) {
        return -1;
    }
    if (esperar_slots(cp, ~0u) != 0) {
        return -1;
    }
    memcpy(io_cpu(cp, G6_RES_X_OFF), entrada, n_in * 4ul);
    x_va = x_a_vram(cp, ce, n_in * 4ul, cp->x_vram_va);
    if (!x_va) {
        return -1;
    }
    io_y_limpia(cp, n_out * 4ul);
    *(uint32_t *)cp_data(cp, G4F_SEM_OFF) = 0;
    __asm__ __volatile__("mfence" ::: "memory");
    {
        unsigned char *p = cbank_prepare(cp, k);

        *(uint64_t *)(p + k->param_off[0]) = estado_va;
        *(uint64_t *)(p + k->param_off[1]) = x_va;
        *(uint64_t *)(p + k->param_off[2]) = io_va(cp, G6_RES_Y_OFF);
        *(int32_t *)(p + k->param_off[3]) = (int32_t)n_k;
        *(int32_t *)(p + k->param_off[4]) = (int32_t)n_v;
        *(int32_t *)(p + k->param_off[5]) = (int32_t)d;
        __asm__ __volatile__("mfence" ::: "memory");
    }
    if (launch_wait_sem(cp, k, (n_v + por_cta - 1u) / por_cta, 1u, 0u, "gdn_paso") != 0) {
        return -1;
    }
    io_y_leer(cp, salida, n_out * 4ul);
    return 0;
}

/* ---------------------------------------------------------------- grafo
 * Un token de decode entero son ~1000 lanzamientos. Encolados uno a uno, cada uno
 * paga su ida y vuelta (submit, semáforo, copia de x, lectura de y): la mitad del
 * tiempo del token. Aquí se escriben UNA vez —banco 0 y QMD de cada lanzamiento en su
 * área de G4F_GRAFO_VA y el pushbuffer que los encola detrás— y cada token se reenvía
 * el pushbuffer entero con una entrada de GPFIFO. El WFI que abre cada lanzamiento los
 * serializa; sólo el último señaliza (G4F_GRAFO_SEM). Es lo que hace un grafo de CUDA. */
#define G4F_GRAFO_SEM      (G4F_SEM_COUNT - 1u)

static struct gsp_ce *g_grafo_ce;
static uint64_t g_grafo_scratch_va;
static void *g_grafo_scratch_cpu;

/* El área del lanzamiento `i`: se escribe en la sysmem del grafo y la GPU la lee de
 * donde vaya a estar al lanzar (la copia de VRAM si la hay; ver `grafo_vram_va`). */
static void grafo_area(struct gsp_compute *cp, unsigned i)
{
    uint64_t base = cp->grafo_vram_va ? cp->grafo_vram_va : G4F_GRAFO_VA;

    cp->ext_cb_cpu = (unsigned char *)cp->grafo.va + (unsigned long)i * G4F_LANZ_STRIDE;
    cp->ext_cb_gpu = base + (uint64_t)i * G4F_LANZ_STRIDE;
}

static void grafo_pb(struct gsp_compute *cp, uint32_t v)
{
    *(uint32_t *)((unsigned char *)cp->grafo.va + G4F_GRAFO_PB_OFF + cp->grafo_pb) = v;
    cp->grafo_pb += 4u;
}

static void grafo_pb_mthd(struct gsp_compute *cp, unsigned subc, unsigned method, unsigned count)
{
    grafo_pb(cp, (NVC56F_DMA_INCR_OPCODE_VALUE << 29) | (subc << 13) | (count << 16) |
                     ((method >> 2) & 0xfffu));
}

static void grafo_pb_immd(struct gsp_compute *cp, unsigned subc, unsigned method, uint32_t data)
{
    grafo_pb(cp, (NVC56F_DMA_SEC_OP_IMMD_DATA_METHOD << 29) | (subc << 13) |
                     ((data & 0x1fffu) << 16) | ((method >> 2) & 0xfffu));
}

/* QMD del lanzamiento `i` (el área ya elegida) y sus métodos en el pushbuffer del
 * grafo: los mismos que `gsp_compute_encode_qmd` para Ampere. */
static void grafo_qmd(struct gsp_compute *cp, const struct gsp_kernel *k, unsigned gx,
                      unsigned gy, unsigned sem_slot)
{
    GspQmdV05 qmd;

    gsp_compute_fill_qmd_grid(cp, k, &qmd, gx, gy, sem_slot);
    memcpy(qmd_cpu(cp), qmd.words, sizeof(GspQmdV02));
}

static int grafo_anadir(struct gsp_compute *cp, const struct gsp_kernel *k, unsigned gx,
                        unsigned gy)
{
    uint64_t qmd_va = qmd_gpu(cp);

    if (cp->grafo_pb + 64u > G4F_GRAFO_PB_SIZE) {
        return -1;
    }
    grafo_qmd(cp, k, gx, gy, G4F_SEM_NINGUNO);
    grafo_pb_mthd(cp, GSP_COMPUTE_SUBCHANNEL, NVC7C0_SET_OBJECT, 1);
    grafo_pb(cp, cp->cls);
    grafo_pb_immd(cp, 0u, NVC86F_WFI, 0u);
    grafo_pb_mthd(cp, GSP_COMPUTE_SUBCHANNEL, NVC7C0_SET_SHADER_SHARED_MEMORY_WINDOW_A, 2);
    grafo_pb(cp, 0u);
    grafo_pb(cp, NVC7C0_SHADER_SHARED_WINDOW);
    grafo_pb_mthd(cp, GSP_COMPUTE_SUBCHANNEL, NVC7C0_SET_SHADER_LOCAL_MEMORY_WINDOW_A, 2);
    grafo_pb(cp, 0u);
    grafo_pb(cp, NVC7C0_SHADER_LOCAL_WINDOW);
    grafo_pb_mthd(cp, GSP_COMPUTE_SUBCHANNEL, NVC7C0_SEND_PCAS_A, 1);
    grafo_pb(cp, (uint32_t)(qmd_va >> 8));
    grafo_pb_immd(cp, GSP_COMPUTE_SUBCHANNEL, NVC7C0_SEND_SIGNALING_PCAS2_B,
                  NVC7C0_SEND_SIGNALING_PCAS2_B_PCAS_ACTION_INVALIDATE_COPY_SCHEDULE);
    cp->grafo_ult_k = k;
    cp->grafo_ult_gx = gx;
    cp->grafo_ult_gy = gy;
    cp->grafo_n++;
    return 0;
}

int gsp_compute_grafo_empezar(struct gsp_compute *cp, struct gsp_ce *ce, uint64_t scratch_va,
                              void *scratch_cpu)
{
    unsigned i;

    if (!cp || !cp->ready || !ce || !cp->grafo_mapped || !cp->dec_ok || !cp->gdn_ok ||
        !cp->caps || cp->caps->qmd_version != GSP_QMD_VERSION_AMPERE) {
        return -1;
    }
    if (esperar_slots(cp, ~0u) != 0) {
        return -1;
    }
    if (gsp_compute_stage_sass(cp, ce, &cp->gdn, scratch_va, scratch_cpu, G4F_STAGE_CHUNK) != 0) {
        return -1;
    }
    for (i = 0; i < GSP_DEC_NK; i++) {
        if (gsp_compute_stage_sass(cp, ce, &cp->dec[i], scratch_va, scratch_cpu,
                                   G4F_STAGE_CHUNK) != 0) {
            return -1;
        }
    }
    g_grafo_ce = ce;
    g_grafo_scratch_va = scratch_va;
    g_grafo_scratch_cpu = scratch_cpu;
    cp->grafo_n = 0;
    cp->grafo_pb = 0;
    cp->grafo_cerrado = 0;
    cp->grafo_ult_k = 0;
    return 0;
}

int gsp_compute_grafo_kernel(struct gsp_compute *cp, unsigned kid, unsigned gx, unsigned gy,
                             const uint64_t *params, unsigned np)
{
    const struct gsp_kernel *k;
    unsigned char *p;
    unsigned i;
    int r;

    if (!cp || !cp->grafo_mapped || cp->grafo_cerrado || cp->grafo_n >= G4F_GRAFO_MAX ||
        gx == 0u || gy == 0u || (np && !params)) {
        return -1;
    }
    if (kid == GSP_GK_GDN_PASO) {
        k = &cp->gdn;
    } else if (kid >= GSP_GK_DEC0 && kid < GSP_GK_DEC0 + GSP_DEC_NK) {
        k = &cp->dec[kid - GSP_GK_DEC0];
    } else {
        return -1;
    }
    if (np != k->param_count || k->cbank_size > G4F_LANZ_CB_BYTES) {
        return -1;
    }
    grafo_area(cp, cp->grafo_n);
    p = cbank_prepare(cp, k);
    for (i = 0; i < np; i++) {
        unsigned fin = i + 1u < np ? k->param_off[i + 1u] : k->param_size;

        if (fin - k->param_off[i] >= 8u) {
            *(uint64_t *)(p + k->param_off[i]) = params[i];
        } else {
            *(uint32_t *)(p + k->param_off[i]) = (uint32_t)params[i];
        }
    }
    r = grafo_anadir(cp, k, gx, gy);
    cp->ext_cb_cpu = 0;
    return r;
}

int gsp_compute_grafo_matvec(struct gsp_compute *cp, unsigned dtype, int xq, uint64_t w_va,
                             uint64_t x_va, uint64_t y_va, unsigned rows, unsigned cols)
{
    struct gsp_kernel *k;
    unsigned gx;
    int r;

    if (!cp || !cp->grafo_mapped || cp->grafo_cerrado || cp->grafo_n >= G4F_GRAFO_MAX ||
        !w_va || !x_va || !y_va || rows == 0u || cols == 0u || cols > G5_MAX_COLS) {
        return -1;
    }
    k = dtype ? q_kernel(cp, dtype) : &cp->matvec;
    if (!k || k->sass_len == 0u || k->cbank_size > G4F_LANZ_CB_BYTES ||
        (dtype && q_row_bytes(dtype, cols) == 0ul) || (xq && !es_mmvq(cp, k))) {
        return -1;
    }
    if (!k->staged && gsp_compute_stage_sass(cp, g_grafo_ce, k, g_grafo_scratch_va,
                                             g_grafo_scratch_cpu, G4F_STAGE_CHUNK) != 0) {
        return -1;
    }
    grafo_area(cp, cp->grafo_n);
    if (xq) {
        /* `x` ya cuantizada (matvec_iq con ntok = 0): un warp por fila, sin memoria
         * compartida. */
        set_q_params(cp, k, dtype, w_va, x_va, y_va, rows, cols);
        *(int32_t *)(cb_cpu(cp) + k->param_base + k->param_off[7]) = 0;
        k->shared_size = 0u;
        gx = (rows + 7u) / 8u;
    } else if (dtype) {
        set_q_params(cp, k, dtype, w_va, x_va, y_va, rows, cols);
        gx = q_grid(cp, k, rows);
    } else {
        gsp_compute_set_mv_params(cp, k, w_va, x_va, y_va, rows, cols);
        gx = (rows + G6_ROWS_PER_CTA - 1u) / G6_ROWS_PER_CTA;
    }
    r = grafo_anadir(cp, k, gx, 1u);
    cp->ext_cb_cpu = 0;
    return r;
}

int gsp_compute_grafo_mmq(struct gsp_compute *cp, unsigned dtype, uint64_t w_va,
                          uint64_t x_va, uint64_t y_va, unsigned rows, unsigned cols,
                          unsigned ntok)
{
    struct gsp_kernel *k;
    unsigned char *p;
    int i = iq_indice(dtype);
    int r;

    if (!cp || !cp->grafo_mapped || cp->grafo_cerrado || cp->grafo_n >= G4F_GRAFO_MAX ||
        !w_va || !x_va || !y_va || rows == 0u || cols == 0u || cols % 256u != 0u ||
        ntok == 0u || i < 0 || !cp->mmq_ok || !cp->iq_tab_va) {
        return -1;
    }
    k = &cp->matmul_iq[i];
    if (k->sass_len == 0u || k->cbank_size > G4F_LANZ_CB_BYTES ||
        q_row_bytes(dtype, cols) == 0ul) {
        return -1;
    }
    if (!k->staged && gsp_compute_stage_sass(cp, g_grafo_ce, k, g_grafo_scratch_va,
                                             g_grafo_scratch_cpu, G4F_STAGE_CHUNK) != 0) {
        return -1;
    }
    grafo_area(cp, cp->grafo_n);
    gsp_compute_set_mv_params(cp, k, w_va, x_va, y_va, rows, cols);
    p = cb_cpu(cp) + k->param_base;
    *(uint64_t *)(p + k->param_off[5]) = q_row_bytes(dtype, cols);
    *(uint64_t *)(p + k->param_off[6]) = cp->iq_tab_va;
    *(int32_t *)(p + k->param_off[7]) = (int32_t)ntok;
    k->shared_size = GSP_MMQ_SMEM;
    r = grafo_anadir(cp, k, (rows + 63u) / 64u, (ntok + GSP_MMQ_FT - 1u) / GSP_MMQ_FT);
    cp->ext_cb_cpu = 0;
    return r;
}

int gsp_compute_grafo_cerrar(struct gsp_compute *cp)
{
    if (!cp || !cp->grafo_mapped || cp->grafo_n == 0u || !cp->grafo_ult_k) {
        return -1;
    }
    /* El último lanzamiento es el que señaliza: con el WFI de cada uno, cuando él
     * acaba han acabado todos. */
    grafo_area(cp, cp->grafo_n - 1u);
    {
        GspQmdV05 qmd;

        /* `fill_qmd_grid` vuelve a escribir nctaid en el banco 0: los mismos valores. */
        gsp_compute_fill_qmd_grid(cp, cp->grafo_ult_k, &qmd, cp->grafo_ult_gx,
                                  cp->grafo_ult_gy, G4F_GRAFO_SEM);
        memcpy(qmd_cpu(cp), qmd.words, sizeof(GspQmdV02));
    }
    cp->ext_cb_cpu = 0;
    __asm__ __volatile__("mfence" ::: "memory");
    lx_dma_flush_range(cp->grafo.va, (unsigned long)cp->grafo_n * G4F_LANZ_STRIDE);
    lx_dma_flush_range((unsigned char *)cp->grafo.va + G4F_GRAFO_PB_OFF, cp->grafo_pb);
    __asm__ __volatile__("mfence" ::: "memory");
    if (cp->grafo_vram_va) {
        /* Los QMD y bancos 0 ya apuntan a la copia de VRAM (`grafo_area`): que exista. */
        uint32_t bytes = (cp->grafo_n * G4F_LANZ_STRIDE + GSP_CE_LINE_BYTES - 1u) &
                         ~(GSP_CE_LINE_BYTES - 1u);

        if (!g_grafo_ce || gsp_ce_copy_sync(g_grafo_ce, cp->grafo_vram_va, G4F_GRAFO_VA, bytes,
                                            GSP_CE_WAIT_MS) != 0) {
            return -1;
        }
    }
    cp->grafo_cerrado = 1;
    return 0;
}

unsigned char *gsp_compute_grafo_io(struct gsp_compute *cp)
{
    return cp && cp->grafo_mapped ? (unsigned char *)cp->grafo.va + G4F_GRAFO_IO_OFF : 0;
}

uint64_t gsp_compute_grafo_io_va(void)
{
    return G4F_GRAFO_VA + G4F_GRAFO_IO_OFF;
}

int gsp_compute_grafo_lanzar(struct gsp_compute *cp, unsigned in_bytes, unsigned out_off,
                             unsigned out_bytes)
{
    volatile uint32_t *sem;
    unsigned char *io;
    extern uint64_t lx_ktime_get_ns(void);
    uint64_t t0;

    if (!cp || !cp->grafo_cerrado || in_bytes > G4F_GRAFO_IO_SIZE ||
        out_off > G4F_GRAFO_IO_SIZE || out_bytes > G4F_GRAFO_IO_SIZE - out_off) {
        return -1;
    }
    if (esperar_slots(cp, ~0u) != 0) {
        return -1;
    }
    io = gsp_compute_grafo_io(cp);
    sem = (volatile uint32_t *)cp_data(cp, G4F_SEM_SLOT(G4F_GRAFO_SEM));
    *sem = 0;
    __asm__ __volatile__("mfence" ::: "memory");
    if (in_bytes) {
        lx_dma_flush_range(io, in_bytes);
    }
    __asm__ __volatile__("mfence" ::: "memory");
    if (gsp_chan_submit_va(cp->chan, G4F_GRAFO_VA + G4F_GRAFO_PB_OFF, cp->grafo_pb) != 0) {
        return -1;
    }
    /* Un token son decenas de ms: se sondea sin dormir (el `lx_mdelay` cuantiza a 1 ms)
     * hasta G4F_WAIT_MS. */
    t0 = lx_ktime_get_ns();
    for (;;) {
        __asm__ __volatile__("mfence" ::: "memory");
        if (*sem == G4F_SEM_PAYLOAD) {
            break;
        }
        if (lx_ktime_get_ns() - t0 > (uint64_t)G4F_WAIT_MS * 1000000ull) {
            lx_printk("nouveau-lx: grafo de %u lanzamientos — no señalizó en %u ms\n",
                      cp->grafo_n, G4F_WAIT_MS);
            gsp_chan_dump(cp->chan, "grafo");
            return -1;
        }
        __asm__ __volatile__("pause");
    }
    gsp_chan_ack_progress(cp->chan);
    if (out_bytes) {
        __asm__ __volatile__("mfence" ::: "memory");
        lx_dma_flush_range(io + out_off, out_bytes);
        __asm__ __volatile__("mfence" ::: "memory");
    }
    return 0;
}

int gsp_compute_softmax_rows(struct gsp_compute *cp, struct gsp_ce *ce,
                             float *x, unsigned rows, unsigned cols,
                             uint64_t scratch_va, void *scratch_cpu)
{
    float *gx;
    uint64_t x_va;
    unsigned grid;

    if (!cp || !cp->ready || !ce || !x || rows == 0u || cols == 0u) {
        return -1;
    }
    if (!cp->res_mapped) {
        return -1;
    }
    if ((unsigned long)cols * 4ul > G6_RES_X_BYTES ||
        (unsigned long)rows * cols * 4ul > G6_RES_X_BYTES) {
        return -1;
    }
    if (gsp_compute_stage_sass(cp, ce, &cp->softmax_rows, scratch_va,
                               scratch_cpu, G4F_STAGE_CHUNK) != 0) {
        return -1;
    }

    gx = (float *)cp_res(cp, G6_RES_X_OFF);
    memcpy(gx, x, (unsigned long)rows * cols * 4ul);
    x_va = cp->res_va + G6_RES_X_OFF;
    *(uint32_t *)cp_data(cp, G4F_SEM_OFF) = 0;
    __asm__ __volatile__("mfence" ::: "memory");

    {
        unsigned char *p = cbank_prepare(cp, &cp->softmax_rows);
        *(uint64_t *)(p + cp->softmax_rows.param_off[0]) = x_va;
        *(uint32_t *)(p + cp->softmax_rows.param_off[1]) = rows;
        *(uint32_t *)(p + cp->softmax_rows.param_off[2]) = cols;
        __asm__ __volatile__("mfence" ::: "memory");
    }

    grid = rows;
    if (launch_wait_sem(cp, &cp->softmax_rows, grid, 1u, 0u, "softmax") != 0) {
        return -1;
    }
    __asm__ __volatile__("mfence" ::: "memory");
    memcpy(x, gx, (unsigned long)rows * cols * 4ul);
    return 0;
}

int gsp_compute_layernorm_rows(struct gsp_compute *cp, struct gsp_ce *ce,
                               float *x, const float *weight, const float *bias,
                               unsigned rows, unsigned cols, float eps,
                               uint64_t scratch_va, void *scratch_cpu)
{
    float *gx, *gw, *gb;
    uint64_t x_va, w_va, b_va;
    unsigned grid;

    if (!cp || !cp->ready || !ce || !x || !weight || !bias || rows == 0u ||
        cols == 0u) {
        return -1;
    }
    if (!cp->res_mapped) {
        return -1;
    }
    if ((unsigned long)rows * cols * 4ul + (unsigned long)cols * 8ul >
        G6_RES_X_BYTES) {
        return -1;
    }
    if (gsp_compute_stage_sass(cp, ce, &cp->layernorm_rows, scratch_va,
                               scratch_cpu, G4F_STAGE_CHUNK) != 0) {
        return -1;
    }

    gx = (float *)cp_res(cp, G6_RES_X_OFF);
    gw = gx + rows * cols;
    gb = gw + cols;
    memcpy(gx, x, (unsigned long)rows * cols * 4ul);
    memcpy(gw, weight, (unsigned long)cols * 4ul);
    memcpy(gb, bias, (unsigned long)cols * 4ul);
    x_va = cp->res_va + G6_RES_X_OFF;
    w_va = cp->res_va + (unsigned long)rows * cols * 4ul;
    b_va = w_va + (unsigned long)cols * 4ul;
    *(uint32_t *)cp_data(cp, G4F_SEM_OFF) = 0;
    __asm__ __volatile__("mfence" ::: "memory");

    {
        unsigned char *p = cbank_prepare(cp, &cp->layernorm_rows);
        *(uint64_t *)(p + cp->layernorm_rows.param_off[0]) = x_va;
        *(uint64_t *)(p + cp->layernorm_rows.param_off[1]) = w_va;
        *(uint64_t *)(p + cp->layernorm_rows.param_off[2]) = b_va;
        *(uint32_t *)(p + cp->layernorm_rows.param_off[3]) = rows;
        *(uint32_t *)(p + cp->layernorm_rows.param_off[4]) = cols;
        *(float *)(p + cp->layernorm_rows.param_off[5]) = eps;
        __asm__ __volatile__("mfence" ::: "memory");
    }

    grid = rows;
    if (launch_wait_sem(cp, &cp->layernorm_rows, grid, 1u, 0u,
                        "layernorm") != 0) {
        return -1;
    }
    __asm__ __volatile__("mfence" ::: "memory");
    memcpy(x, gx, (unsigned long)rows * cols * 4ul);
    return 0;
}

/* Espera los slots de `mask` que sigan en vuelo. Un lote retiene el doorbell hasta
 * el final (`BATCH` de gpu.rs): si hay que esperar dentro de él, se patea antes. */
static int esperar_slots(struct gsp_compute *cp, unsigned mask)
{
    unsigned s;
    int r = 0;

    mask &= cp->vuelo_mask;
    if (!mask) {
        return 0;
    }
    if (cp->chan && cp->chan->batch_nodoorbell) {
        gsp_chan_batch_end(cp->chan);
        gsp_chan_batch_begin(cp->chan);
    }
    for (s = 0; s < G4F_SEM_COUNT; s++) {
        if ((mask >> s) & 1u) {
            r |= gsp_compute_wait_fence(cp, s);
        }
    }
    return r;
}

/* Prepara la memoria del lanzamiento encolado en `sem_slot` y devuelve la VA de `x`
 * que tiene que leer el kernel, o 0 si no se puede.
 *
 * Con memoria propia (banco 0 + QMD en G4F_LANZ_VA y `x` en `x_vram_lotes`) sólo
 * espera a su propio slot si sigue en vuelo, y a los que usan la compartida, porque el
 * staging de `x` en sysmem lo es: la copia del CE a la VRAM del slot es síncrona, así
 * que en cuanto vuelve el staging queda libre. Sin ella (no hubo sitio, el banco no
 * cabe en el hueco o el CE falló) espera a todo lo que hay en vuelo y usa la
 * compartida, como un lanzamiento síncrono. Deja `cp->area` puesto: lo consume
 * `gsp_compute_launch_enqueue`. */
static uint64_t lanz_preparar(struct gsp_compute *cp, struct gsp_ce *ce,
                              const struct gsp_kernel *k, unsigned sem_slot,
                              const float *x, unsigned cols)
{
    unsigned long bytes = (unsigned long)cols * 4ul;
    uint64_t x_va = 0;

    cp->area = 0;
    if (esperar_slots(cp, (1u << sem_slot) | cp->compartido_mask) != 0) {
        return 0;
    }
    memcpy(io_cpu(cp, G6_RES_X_OFF), x, bytes);
    if (cp->lanz_mapped && cp->x_vram_lotes && k->cbank_size <= G4F_LANZ_CB_BYTES) {
        x_va = x_a_vram(cp, ce, bytes,
                        cp->x_vram_lotes + (uint64_t)sem_slot * G6_RES_X_BYTES);
    }
    if (x_va) {
        cp->area = sem_slot + 1u;
        return x_va;
    }
    if (esperar_slots(cp, ~0u) != 0) {
        return 0;
    }
    return x_en_vram(cp, ce, bytes);
}

int gsp_compute_matvec_resident_enqueue(struct gsp_compute *cp, struct gsp_ce *ce,
                                        uint64_t w_va, unsigned rows, unsigned cols,
                                        const float *x, uint64_t y_va,
                                        unsigned sem_slot,
                                        uint64_t scratch_va, void *scratch_cpu)
{
    unsigned grid;
    uint64_t x_va;
    int r;

    if (!cp || !cp->ready || !ce || !x || rows == 0u || cols == 0u ||
        w_va == 0 || y_va == 0 || sem_slot >= G4F_SEM_COUNT) {
        return -1;
    }
    if (!cp->res_mapped || cols > G5_MAX_COLS || rows > G6_MAX_ROWS) {
        return -1;
    }
    if ((unsigned long)cols * 4ul > G6_RES_X_BYTES) {
        return -1;
    }
    if (gsp_compute_stage_sass(cp, ce, &cp->matvec, scratch_va, scratch_cpu,
                               G4F_STAGE_CHUNK) != 0) {
        return -1;
    }
    x_va = lanz_preparar(cp, ce, &cp->matvec, sem_slot, x, cols);
    if (!x_va) {
        return -1;
    }
    gsp_compute_set_mv_params(cp, &cp->matvec, w_va, x_va, y_va, rows, cols);
    grid = (rows + G6_ROWS_PER_CTA - 1u) / G6_ROWS_PER_CTA;
    r = gsp_compute_launch_enqueue(cp, &cp->matvec, grid, 1u, sem_slot,
                                   "matvec-res-enq");
    cp->area = 0;
    return r < 0 ? -1 : 0;
}

int gsp_compute_matvec_q_resident_enqueue(struct gsp_compute *cp, struct gsp_ce *ce,
                                          uint64_t w_va, unsigned dtype,
                                          unsigned rows, unsigned cols,
                                          const float *x, uint64_t y_va,
                                          unsigned sem_slot,
                                          uint64_t scratch_va, void *scratch_cpu,
                                          unsigned scratch_bytes)
{
    struct gsp_kernel *k;
    unsigned grid;
    uint64_t x_va;
    int r;

    if (!cp || !cp->ready || !ce || !x || rows == 0u || cols == 0u ||
        w_va == 0 || y_va == 0 || sem_slot >= G4F_SEM_COUNT) {
        return -1;
    }
    if (!cp->res_mapped) {
        return -1;
    }
    k = q_kernel(cp, dtype);
    if (!k || k->sass_len == 0u || q_row_bytes(dtype, cols) == 0ul) {
        return -1;
    }
    if (cols > G5_MAX_COLS || rows > G6_MAX_ROWS) {
        return -1;
    }
    if ((unsigned long)cols * 4ul > G6_RES_X_BYTES) {
        return -1;
    }
    if (gsp_compute_stage_sass(cp, ce, k, scratch_va, scratch_cpu,
                               scratch_bytes) != 0) {
        return -1;
    }
    x_va = lanz_preparar(cp, ce, k, sem_slot, x, cols);
    if (!x_va) {
        return -1;
    }
    set_q_params(cp, k, dtype, w_va, x_va, y_va, rows, cols);
    grid = q_grid(cp, k, rows);
    r = gsp_compute_launch_enqueue(cp, k, grid, 1u, sem_slot, k->name);
    cp->area = 0;
    return r < 0 ? -1 : 0;
}

/* Varios matvec residentes con la MISMA `x` (decode: qkv/gate/alpha/beta de una capa
 * GDN, q/k/v de una de atención, up+gate de la FFN): `x` entra en VRAM una vez, los
 * lanzamientos se encolan seguidos (cada uno con su banco 0 y QMD, G4F_LANZ_VA) y se
 * espera una sola vez. Cada matvec suelto eran ~25 µs de copia de `x` y preparación
 * más su ida y vuelta: alpha y beta (48 filas) costaban 49 µs cada una para nada.
 * `y` va seguida (op 0, op 1…) en el staging WB del matmul. dtype 0 = f32. */
int gsp_compute_matvec_multi(struct gsp_compute *cp, struct gsp_ce *ce,
                             const struct gsp_mv_op *ops, unsigned n, unsigned cols,
                             const float *x, float *y, uint64_t scratch_va,
                             void *scratch_cpu, unsigned scratch_bytes)
{
    unsigned i;
    unsigned long total = 0ul, off;
    uint64_t x_va;
    unsigned char *ys;
    int r = 0;

    if (!cp || !cp->ready || !ce || !ops || !x || !y || n == 0u || n > G4F_SEM_COUNT ||
        cols == 0u || cols > G5_MAX_COLS || !cp->res_mapped || !cp->lanz_mapped ||
        !cp->mms_mapped || !cp->x_vram_va) {
        return -1;
    }
    for (i = 0; i < n; i++) {
        struct gsp_kernel *k = ops[i].dtype ? q_kernel(cp, ops[i].dtype) : &cp->matvec;

        if (!k || k->sass_len == 0u || ops[i].w_va == 0 || ops[i].rows == 0u ||
            ops[i].rows > G6_MAX_ROWS || k->cbank_size > G4F_LANZ_CB_BYTES ||
            (ops[i].dtype && q_row_bytes(ops[i].dtype, cols) == 0ul)) {
            return -1;
        }
        if (gsp_compute_stage_sass(cp, ce, k, scratch_va, scratch_cpu,
                                   ops[i].dtype ? scratch_bytes : G4F_STAGE_CHUNK) != 0) {
            return -1;
        }
        total += (unsigned long)ops[i].rows * 4ul;
    }
    if (total > G6_MM_Y_BYTES) {
        return -1;
    }
    /* `x_vram_va`, el staging y la memoria compartida: nada en vuelo. */
    if (esperar_slots(cp, ~0u) != 0) {
        return -1;
    }
    memcpy(io_cpu(cp, G6_RES_X_OFF), x, (unsigned long)cols * 4ul);
    x_va = x_a_vram(cp, ce, (unsigned long)cols * 4ul, cp->x_vram_va);
    if (!x_va) {
        return -1;
    }
    ys = (unsigned char *)cp->mms.va + G6_MMS_Y_OFF;
    gsp_chan_batch_begin(cp->chan);
    for (i = 0, off = 0ul; i < n && r == 0; i++) {
        uint64_t y_va = G6_MMS_VA + G6_MMS_Y_OFF + off;

        cp->area = i + 1u;
        if (ops[i].dtype) {
            struct gsp_kernel *k = q_kernel(cp, ops[i].dtype);

            set_q_params(cp, k, ops[i].dtype, ops[i].w_va, x_va, y_va, ops[i].rows, cols);
            r = gsp_compute_launch_enqueue(cp, k, q_grid(cp, k, ops[i].rows), 1u, i,
                                           "matvec-varios") < 0 ? -1 : 0;
        } else {
            gsp_compute_set_mv_params(cp, &cp->matvec, ops[i].w_va, x_va, y_va,
                                      ops[i].rows, cols);
            r = gsp_compute_launch_enqueue(cp, &cp->matvec,
                                           (ops[i].rows + G6_ROWS_PER_CTA - 1u) /
                                               G6_ROWS_PER_CTA,
                                           1u, i, "matvec-varios") < 0 ? -1 : 0;
        }
        cp->area = 0;
        off += (unsigned long)ops[i].rows * 4ul;
    }
    gsp_chan_batch_end(cp->chan);
    if (esperar_slots(cp, ~0u) != 0 || r != 0) {
        return -1;
    }
    /* El kernel escribió `y` sin fisgar la caché de la CPU. */
    __asm__ __volatile__("mfence" ::: "memory");
    lx_dma_flush_range(ys, total);
    __asm__ __volatile__("mfence" ::: "memory");
    memcpy(y, ys, total);
    return 0;
}

/* Vectores por lanzamiento del matmul MMVQ: los que caben en la memoria compartida
 * (GSP_IQ_SMEM_MAX) y en el `y` de VRAM, hasta GSP_IQ_MAX_TOK (los acumuladores del
 * kernel). 0 si ni uno cabe. */
unsigned gsp_compute_iq_max_tok(unsigned rows, unsigned cols)
{
    unsigned por_smem = GSP_IQ_SMEM_MAX / GSP_IQ_SMEM(cols);
    unsigned long fila_y = ((unsigned long)rows * 4ul + 4095ul) & ~4095ul;
    unsigned por_y = fila_y ? (unsigned)(G6_MM_Y_BYTES / fila_y) : 0u;
    unsigned por_x = (unsigned)(G6_MM_X_BYTES / ((unsigned long)cols * 4ul));
    unsigned n = GSP_IQ_MAX_TOK;

    if (por_smem < n) {
        n = por_smem;
    }
    if (por_y < n) {
        n = por_y;
    }
    if (por_x < n) {
        n = por_x;
    }
    return n;
}

/* Rejilla del matmul: cada CTA cuantiza los `ntok` vectores enteros, así que con
 * varios conviene menos CTAs que en el matvec (banco del host, tools/gpu-iq:
 * 5120x17408 con 5 vectores, 49 µs por vector con 46 CTAs frente a 75 con 256). */
static unsigned q_grid_mm(const struct gsp_compute *cp, const struct gsp_kernel *k,
                          unsigned rows, unsigned cols, unsigned ntok)
{
    unsigned g = q_grid(cp, k, rows);
    unsigned tope = cols > 8192u ? 96u : 192u;

    if (ntok > 1u && g > tope) {
        g = tope;
    }
    return g;
}

int gsp_compute_matmul_q_resident(struct gsp_compute *cp, struct gsp_ce *ce,
                                  uint64_t w_va, unsigned dtype, unsigned rows,
                                  unsigned cols, unsigned n, const float *x, float *y,
                                  uint64_t scratch_va, void *scratch_cpu,
                                  unsigned scratch_bytes)
{
    struct gsp_kernel *k;
    unsigned nt, b0;
    uint64_t x_va, y_va;

    if (!cp || !cp->ready || !ce || !x || !y || rows == 0u || cols == 0u ||
        n == 0u || w_va == 0 || !cp->res_mapped || !cp->mm_va) {
        return -1;
    }
    k = q_kernel(cp, dtype);
    if (!k || k->sass_len == 0u || !es_mmvq(cp, k) || q_row_bytes(dtype, cols) == 0ul) {
        return -1;
    }
    nt = gsp_compute_iq_max_tok(rows, cols);
    if (nt == 0u) {
        return -1;
    }
    if (gsp_compute_stage_sass(cp, ce, k, scratch_va, scratch_cpu, scratch_bytes) != 0) {
        return -1;
    }
    /* El staging de sysmem es compartido con los encolados. */
    if (esperar_slots(cp, ~0u) != 0) {
        return -1;
    }
    x_va = cp->mm_va;
    /* `y` siempre en VRAM: que el kernel la escribiera en sysmem eran escrituras
     * sueltas de 4 B por PCIe, y en la ROG un 17408x5120 de 8 vectores pasó de 670 a
     * 870 µs. Vuelve con una copia del CE. */
    y_va = cp->mm_va + G6_MM_X_BYTES;
    for (b0 = 0u; b0 < n; b0 += nt) {
        unsigned bn = (n - b0) < nt ? (n - b0) : nt;
        unsigned long xb = (unsigned long)bn * cols * 4ul;
        unsigned long yb = (unsigned long)bn * rows * 4ul;
        unsigned long off;
        unsigned char *p = cb_cpu(cp) + k->param_base;

        if (cp->mms_mapped) {
            unsigned char *xs = (unsigned char *)cp->mms.va + G6_MMS_X_OFF;

            /* x: toda la tanda al staging WB, a RAM, y una sola copia a VRAM. */
            memcpy(xs, (const unsigned char *)x + (unsigned long)b0 * cols * 4ul, xb);
            lx_dma_flush_range(xs, xb);
            __asm__ __volatile__("mfence" ::: "memory");
            if (gsp_ce_copy_sync(ce, x_va, G6_MMS_VA + G6_MMS_X_OFF,
                                 (uint32_t)((xb + 4095ul) & ~4095ul), GSP_CE_WAIT_MS) != 0) {
                return -1;
            }
        }
        /* x: por el staging de sysmem a VRAM, de G6_RES_X_BYTES en G6_RES_X_BYTES. */
        for (off = 0ul; !cp->mms_mapped && off < xb; off += G6_RES_X_BYTES) {
            unsigned long trozo = xb - off < G6_RES_X_BYTES ? xb - off : G6_RES_X_BYTES;

            memcpy(io_cpu(cp, G6_RES_X_OFF), (const unsigned char *)x +
                   (unsigned long)b0 * cols * 4ul + off, trozo);
            if (!x_a_vram(cp, ce, trozo, x_va + off)) {
                return -1;
            }
        }
        *(uint32_t *)cp_data(cp, G4F_SEM_OFF) = 0;
        set_q_params(cp, k, dtype, w_va, x_va, y_va, rows, cols);
        *(int32_t *)(p + k->param_off[7]) = (int32_t)bn;
        k->shared_size = GSP_IQ_SMEM(cols) * bn;
        __asm__ __volatile__("mfence" ::: "memory");
        if (launch_wait(cp, k, q_grid_mm(cp, k, rows, cols, bn), "matmul-q") != 0) {
            k->shared_size = GSP_IQ_SMEM(cols);
            return -1;
        }
        k->shared_size = GSP_IQ_SMEM(cols);
        if (cp->mms_mapped) {
            unsigned char *ys = (unsigned char *)cp->mms.va + G6_MMS_Y_OFF;

            if (gsp_ce_copy_sync(ce, G6_MMS_VA + G6_MMS_Y_OFF, y_va,
                                 (uint32_t)((yb + 4095ul) & ~4095ul), GSP_CE_WAIT_MS) != 0) {
                return -1;
            }
            /* El CE escribió sin fisgar la caché: fuera las líneas que la CPU pudiera
             * tener de antes, y entonces leer. */
            __asm__ __volatile__("mfence" ::: "memory");
            lx_dma_flush_range(ys, yb);
            __asm__ __volatile__("mfence" ::: "memory");
            memcpy((unsigned char *)y + (unsigned long)b0 * rows * 4ul, ys, yb);
            continue;
        }
        /* y: de VRAM al staging con el CE y de ahí a la CPU, por tramos. */
        for (off = 0ul; off < yb; off += G6_RES_Y_BYTES) {
            unsigned long trozo = yb - off < G6_RES_Y_BYTES ? yb - off : G6_RES_Y_BYTES;
            unsigned long pag = (trozo + 4095ul) & ~4095ul;

            if (gsp_ce_copy_sync(ce, io_va(cp, G6_RES_Y_OFF), y_va + off, (uint32_t)pag,
                                 GSP_CE_WAIT_MS) != 0) {
                return -1;
            }
            io_y_leer(cp, (float *)((unsigned char *)y + (unsigned long)b0 * rows * 4ul + off),
                      trozo);
        }
    }
    return 0;
}

int gsp_compute_launch_enqueue(struct gsp_compute *cp, const struct gsp_kernel *k,
                               unsigned grid_x, unsigned grid_y,
                               unsigned sem_slot, const char *what)
{
    GspQmdV05 qmd;
    unsigned pb_off = 0, pb_len = 0;

    if (!cp || !k || sem_slot >= G4F_SEM_COUNT) {
        return -1;
    }
    if (gsp_compute_launch_ready(cp, k, what) != 0) {
        return -1;
    }
    if (esperar_slots(cp, 1u << sem_slot) != 0) {
        return -1;
    }
    *(uint32_t *)cp_data(cp, G4F_SEM_SLOT(sem_slot)) = 0;
    __asm__ __volatile__("mfence" ::: "memory");
    gsp_compute_fill_qmd_grid(cp, k, &qmd, grid_x, grid_y, sem_slot);
    if (gsp_compute_encode_qmd(cp, &qmd, &pb_off, &pb_len) != 0) {
        /* Rebobinar con algo en vuelo pisaría métodos que la GPU aún no ha leído. */
        if (esperar_slots(cp, ~0u) != 0 || gsp_chan_pb_rewind(cp->chan) != 0 ||
            gsp_compute_encode_qmd(cp, &qmd, &pb_off, &pb_len) != 0) {
            lx_printk("nouveau-lx: %s — pushbuffer lleno\n", what);
            return -1;
        }
    }
    if (gsp_chan_submit(cp->chan, pb_off, pb_len) != 0) {
        return -1;
    }
    cp->vuelo_mask |= 1u << sem_slot;
    if (cp->area == 0u) {
        cp->compartido_mask |= 1u << sem_slot;
    }
    return (int)sem_slot;
}

/* Un slot ha señalizado. `ack_progress` da por consumido TODO el GPFIFO
 * (gpget = gpput): sólo se puede decir cuando no queda nada en vuelo, o un rebobinado
 * del pushbuffer pisaría métodos de otro lanzamiento aún sin leer. */
static int fence_cerrada(struct gsp_compute *cp, unsigned sem_slot)
{
    cp->vuelo_mask &= ~(1u << sem_slot);
    cp->compartido_mask &= ~(1u << sem_slot);
    if (!cp->vuelo_mask) {
        gsp_chan_ack_progress(cp->chan);
    }
    return 0;
}

int gsp_compute_wait_fence(struct gsp_compute *cp, unsigned sem_slot)
{
    const volatile uint32_t *sem;
    unsigned waited;
    extern uint64_t lx_ktime_get_ns(void);

    if (!cp || sem_slot >= G4F_SEM_COUNT) {
        return -1;
    }
    sem = (const volatile uint32_t *)cp_data(cp, G4F_SEM_SLOT(sem_slot));
    {
        uint64_t t_fin = lx_ktime_get_ns() + (uint64_t)G4F_SPIN_US * 1000ull;
        do {
            __asm__ __volatile__("mfence" ::: "memory");
            if (*sem == G4F_SEM_PAYLOAD) {
                return fence_cerrada(cp, sem_slot);
            }
        } while (lx_ktime_get_ns() < t_fin);
    }
    for (waited = 0; waited <= G4F_WAIT_MS; waited++) {
        __asm__ __volatile__("mfence" ::: "memory");
        if (*sem == G4F_SEM_PAYLOAD) {
            return fence_cerrada(cp, sem_slot);
        }
        lx_mdelay(1);
    }
    return -1;
}

void gsp_compute_fini(struct gsp_compute *cp)
{
    if (!cp) {
        return;
    }
    if (cp->ready && cp->rm && cp->rm->ready) {
        gsp_rm_free(cp->rm, cp->handle);
    }
    if (cp->mv.va) {
        gsp_dma_free(&cp->mv);
    }
    if (cp->res.va) {
        gsp_dma_free(&cp->res);
    }
    if (cp->rap.va) {
        gsp_dma_free(&cp->rap);
    }
    if (cp->lanz.va) {
        gsp_dma_free(&cp->lanz);
    }
    if (cp->grafo.va) {
        gsp_dma_free(&cp->grafo);
    }
    if (cp->data.va) {
        gsp_dma_free(&cp->data);
    }
    memset(cp, 0, sizeof(*cp));
}
