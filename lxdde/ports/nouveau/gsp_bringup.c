/* G3: GSP bring-up gb205 (Blackwell) + ga10x (Ampere, RTX 3060) —
 * firmware + ACR ola2 + poll MMIO. La ruta nvkm real usa ga102_gsp_new, que
 * cubre Ampere GA10x de forma madura en nouveau 6.6; GB205 es más reciente. */
#include "acr_lx.h"
#include "fmc_lx.h"
#include "gsp_fini.h"
#include "gsp_fw.h"
#include "gsp_mmio.h"
#include "fsp_lx.h"
#include "gsp_cmdq.h"
#include "gsp_libos.h"
#include "gsp_rm.h"
#include "gsp_rm_obj.h"
#include "gsp_rpc.h"
#include "gsp_vmm.h"
#include "gsp_chan.h"
#include "gsp_ce.h"
#include "gsp_vram_copy.h"
#include "gsp_compute.h"
#include "sass_iq.h"
#include "gsp_3d.h"
#include "gsp_grctx.h"
#include "gsp_top.h"
#include "gsp_vram.h"
#include "gsp_buf.h"
#include "gsp_bar1.h"
#include "gsp_wpr.h"

void *memset(void *dst, int c, unsigned long n);
#include "gsp_fwsec.h"
#include "gsp_rom.h"
#include "nvdisp_engine.h"
#include "nvdisp_head.h"
#include "gsp_chip.h"
#include "gsp_dma.h"
#include "falcon_lx.h"
#include "gsp_cpu_seq.h"
#include "nvfw_lx.h"
#include "lx_emul.h"

#define NV_PMC_BOOT_0_OFF 0x0000u
#define GSP_POLL_MS         2000u
/* Los 50 + 2000 ms de `tu102_devinit_wait`, que es quien decide cuánto puede tardar
 * el firmware de la GPU en acabar su devinit. */
#define GSP_GFW_WAIT_MS     2050u

/* Qué juego de firmware pedir. Ada aún no tiene blobs empaquetados (ad10x); cae
 * en el juego Blackwell, que es el que trae el rootfs. */
static enum gsp_fw_chip gsp_fw_chip_of(enum nv_family f)
{
    return f == NV_FAM_AMPERE ? GSP_FW_CHIP_AMPERE : GSP_FW_CHIP_BLACKWELL;
}

/* Ola 3: construye el grafo de objetos nvkm real con BAR0 (nvkm_bringup_lx.c).
 * Best-effort: no altera la secuencia soft si falla. */
int lx_nvkm_build_gsp(void *bar0);

/* Definidas más abajo en este mismo fichero; `lx_nouveau_gsp_fini` las usa. */
int lx_nouveau_gsp_ready(void);
const char *lx_nouveau_gsp_status(void);

enum gsp_phase {
    GSP_NONE = 0,
    GSP_BAR0,
    GSP_FW_LOADING,
    GSP_FW_READY,
    GSP_FW_STAGED,
    GSP_RM_RADIX3,
    GSP_FMC_PARSE,
    GSP_WPR_META,
    GSP_LIBOS_ARGS,
    GSP_COT_READY,
    GSP_COT_SENT,
    GSP_FMC_READY,
    GSP_ACR_LOAD,
    GSP_ACR_AHESASC,
    GSP_ACR_ASB,
    GSP_KICK,
    GSP_POLL,
    GSP_BOOTED,
    GSP_FAILED,
    GSP_RM_READY,
    GSP_RM_OBJECTS,
    GSP_RM_VMM,     /* + espacio de direcciones con VRAM y sysmem mapeadas */
    GSP_RM_CHAN,    /* canal GPFIFO + USERD */
    GSP_RM_CE,      /* objeto CE + pushbuffer preparado */
    GSP_RM_COMPUTE, /* objeto compute + QMD (G4f) */
    GSP_BOOTED_SOFT,
    GSP_GONE,
    GSP_FINI,       /* apagado por gsp_fini(): sin DMA, no se puede volver atrás */
};

static enum gsp_phase g_phase = GSP_NONE;
/* A failed shutdown must never become a successful acknowledgement. */
static int g_fini_result = -1;
static struct gsp_rm_fw g_rm;   /* imagen GSP-RM + radix3, viva hasta el boot */
static struct gsp_wpr g_wpr;    /* bootloader + GspFwWprMeta (FMC y Ampere) */
static struct gsp_libos g_libos;    /* colas, logs, RMARGS y boot params */
static struct fmc_staged g_fmc;     /* imagen FMC + cadena de firma en sysmem */
static struct gsp_rpc g_rpc;        /* anillo de mensajes de GSP-RM */
static struct gsp_cmdq g_cmdq;      /* cola de comandos hacia GSP-RM */
static struct gsp_rm g_rm_obj;      /* cliente/device/subdevice de RM */
static struct gsp_static_info g_static;  /* VRAM utilizable y regalos de RM */
static struct gsp_vram g_vram_pool;      /* reparto de VRAM sobre esas regiones */
static struct gsp_vmm g_vmm;             /* vaspace de RM + tablas de páginas */
static struct gsp_dma_buf g_scratch;     /* página de sysmem visible por la GPU */
/* Rebote de las subidas a VRAM (G6). Aparte del scratch de G4d y mucho mayor:
 * la subida cuesta un LAUNCH_DMA + una espera de semáforo por búfer, así que su
 * tamaño es el que decide si un modelo tarda segundos o minutos en entrar. Va
 * cacheado porque aquí la CPU escribe megabytes y el dispositivo sólo lee. */
static struct gsp_dma_buf g_bounce;
static struct gsp_chan g_chan;           /* canal GPFIFO del CE, motor COPY0 (G4e) */
/* Segundo canal, atado a GR0. No es duplicación: RM no acepta un objeto de
 * compute sobre un canal de copia (INVALID_CLASS con la clase correcta, HW
 * 2026-07-28), así que G4f/G5 necesitan el suyo. El CE se queda con el de COPY0
 * porque es quien mueve el SASS a VRAM. */
static struct gsp_chan g_chan_gr;        /* canal GPFIFO del compute, motor GR0 */
static struct gsp_ce g_ce;               /* motor de copia CE (G4e) */
static struct gsp_compute g_compute;     /* compute + QMD (G4f) */
static struct gsp_3d g_3d;               /* objeto 3D persistente (H1) */
static int g_3d_ready;                   /* CLEAR_SURFACE verificado o init ok */
static struct gsp_buf g_buf;             /* buffers de usuario en VRAM (G6) */
static struct gsp_bar1 g_bar1;           /* apertura de CPU a VRAM: sólo mirar */
static struct gsp_grctx g_grctx;          /* contexto del canal de GR (G4f) */
static int g_ce_verified;                /* el CE movió bytes de verdad (G4e) */
static int g_sass_pre_staged;            /* SASS en VRAM antes de GR0 (GA107) */
static uint64_t g_vram_block;            /* bloque de VRAM mapeado en G4d */
static struct lx_pci_dev *g_pdev;   /* para leer BARs y BDF del espacio de config */
static uint64_t g_vram_bytes;

void lx_nouveau_set_boot0(unsigned boot0, unsigned device_id)
{
    gsp_nv_family_set((uint32_t)boot0, (uint16_t)device_id);
    /* NO retroceder la fase. `nvidia_probe::init()` corre en el kernel DESPUÉS
     * del bring-up (main.rs: lxdde::init → gpu::init → nvidia_probe::init) y
     * volvía a poner GSP_BAR0 encima de un `rm_ready` ya conseguido: el arranque
     * del 2026-07-25 llegó a `GSP-RM listo` y aun así el log decía `GSP=bar0`,
     * `gsp_ready()` daba falso y el compute se iba a la CPU sin avisar. Esta
     * función solo aporta boot0/device_id; la fase la manda el bring-up. */
    if (gsp_nv_family_boot0() != 0 && g_phase == GSP_NONE) {
        g_phase = GSP_BAR0;
    }
}

/* VRAM heurística por SKU (fallback si falta registro 0x1183a4). En HW real la
 * da `gsp_wpr_vidmem_size()`. Sin fuente fiable devolvemos 0 y el bring-up lo
 * dice; no inventar 4/16 GiB por PCI id (249c = GA104/3080 Laptop, no GA107). */
static uint64_t vram_for_device(uint16_t dev_id)
{
    enum nv_family fam = gsp_nv_family_of(gsp_nv_family_boot0(), dev_id);
    if (dev_id == 0x2f18u) {
        return 12ull * 1024ull * 1024ull * 1024ull;   /* 5070 Ti Mobile */
    }
    if (fam == NV_FAM_AMPERE) {
        if (dev_id == 0x2486u || dev_id == 0x2489u) /* 3060 Ti (GA104 die) */
            return 8ull * 1024ull * 1024ull * 1024ull;
        return 12ull * 1024ull * 1024ull * 1024ull;   /* 3060 (GA106) 12 GiB */
    }
    return 0;
}

/* Mapa de BARs de una GPU NVIDIA en el espacio de configuración:
 *
 *   0x10  BAR0  registros, 16 MiB, **32 bits**
 *   0x14  BAR1  apertura de FB, 64 bits prefetchable  (ocupa 0x14 y 0x18)
 *   0x1c  BAR3  instancia,      64 bits prefetchable  (ocupa 0x1c y 0x20)
 *   0x24  BAR5  E/S
 *
 * Que BAR0 sea de 32 bits es justo lo que se me pasó la primera vez: al leerla
 * como si fuera de 64 me llevaba el dword bajo de BAR1 como parte alta, y las
 * otras dos salían corridas media BAR. Con esas tres direcciones inventadas
 * dentro del SET_SYSTEM_INFO, GSP-RM tumbó la GPU (2026-07-25). */
static uint64_t pci_bar32(int off)
{
    return (uint64_t)(lx_pci_read_config(g_pdev, off, 4) & ~0xfu);
}

static uint64_t pci_bar64(int off)
{
    uint32_t lo = lx_pci_read_config(g_pdev, off, 4);
    uint32_t hi = lx_pci_read_config(g_pdev, off + 4, 4);

    return ((uint64_t)hi << 32) | (uint64_t)(lo & ~0xfu);
}

/* Lo que `r570_gsp_set_system_info` saca del `pci_dev`; aquí sale del espacio
 * de configuración, que es lo que tenemos. BAR0 = registros, BAR1 = FB,
 * BAR3 = instancia (los índices de `NVKM_BAR{0_PRI,1_FB,2_INST}`). */
static void collect_sysinfo(struct gsp_sysinfo *si)
{
    uint32_t ids = lx_pci_read_config(g_pdev, 0x00, 4);
    uint32_t sub = lx_pci_read_config(g_pdev, 0x2c, 4);

    si->bar0_phys = pci_bar32(0x10);
    si->bar1_phys = pci_bar64(0x14);
    si->bar3_phys = pci_bar64(0x1c);
    si->bdf = lx_pci_bdf(g_pdev);
    /* TASK_SIZE de x86-64: el límite de direcciones de usuario que asume RM. */
    si->max_user_va = 0x00007ffffffff000ull;
    /* Espejo del espacio de configuración dentro de BAR0 en Turing+
     * (`tu102_pci`: cfg.addr = 0x88000, cfg.size = 0x1000). */
    si->cfg_mirror_base = 0x88000u;
    si->cfg_mirror_size = 0x1000u;
    si->vendor_id = (uint16_t)ids;
    si->device_id = (uint16_t)(ids >> 16);
    si->subvendor_id = (uint16_t)sub;
    si->subdevice_id = (uint16_t)(sub >> 16);
    si->revision_id = (uint8_t)lx_pci_read_config(g_pdev, 0x08, 1);
}

/* Una apertura tiene que estar asignada y alineada a página; lo contrario
 * significa que la hemos leído del sitio equivocado. */
static int sysinfo_plausible(const struct gsp_sysinfo *si)
{
    const uint64_t bars[3] = { si->bar0_phys, si->bar1_phys, si->bar3_phys };
    unsigned i;

    for (i = 0; i < 3u; i++) {
        if (bars[i] == 0 || (bars[i] & 0xfffu)) {
            lx_printk("nouveau-lx: BAR%u = 0x%llx no es una apertura válida\n",
                      i == 2u ? 3u : i, (unsigned long long)bars[i]);
            return 0;
        }
    }
    if (si->bar1_phys == si->bar3_phys) {
        lx_printk("nouveau-lx: BAR1 y BAR3 coinciden (0x%llx)\n",
                  (unsigned long long)si->bar1_phys);
        return 0;
    }
    return 1;
}

/* SET_SYSTEM_INFO / SET_REGISTRY en la cmdq ANTES de arrancar el GSP
 * (`r535_gsp_oneinit`). Sin ellas GSP-RM se inicializa a ciegas. */
static void enqueue_boot_rpcs(void)
{
    if (gsp_cmdq_init(&g_libos, &g_cmdq) == 0) {
        struct gsp_sysinfo si;
        collect_sysinfo(&si);
        if (!sysinfo_plausible(&si)) {
            lx_printk("nouveau-lx: BARs no creíbles — no se manda SET_SYSTEM_INFO\n");
        } else if (gsp_cmdq_set_system_info(&g_cmdq, &si) != 0 ||
            gsp_cmdq_set_registry(&g_cmdq) != 0) {
            lx_printk("nouveau-lx: no se pudieron encolar SET_SYSTEM_INFO/SET_REGISTRY\n");
        }
    } else {
        lx_printk("nouveau-lx: cmdq no inicializable — GSP-RM arrancará a ciegas\n");
    }
}

/* Ruta Blackwell: el GSP lo arranca el FSP con la imagen GSP-FMC, no el ACR de
 * SEC2. Validamos el ELF firmado, leemos el estado del FSP y construimos el WPR
 * meta (`gsp_wpr.c`) sobre la radix3 de `gsp_rm.c`. Para enviar el COT falta el
 * último escalón: los libos boot args. Ver fmc_lx.c. */
static int run_fmc_blackwell(void)
{
    const struct gsp_fw_blob *fmc = gsp_fw_get(GSP_FW_FMC);
    struct fmc_image img;

    /* Aquí hubo un rato una puerta que exigía el GFW boot de la isla GC6
     * (`0x118234`) antes de mandar el COT, y **estaba mal**: en gb20x ese registro
     * no es el indicador —NVIDIA no publica siquiera `dev_gc6_island.h` para
     * gb202— y leerlo 0 es lo normal, así que bloqueaba una tarjeta sana y el
     * arranque acababa en `booted_soft` (2026-07-29).
     *
     * El indicador de este chip es `NV_THERM_I2CS_SCRATCH_FSP_BOOT_COMPLETE`
     * (0x00ad00bc, SUCCESS = 0xff) y **ya se comprueba donde toca**:
     * `fsp_ready_to_send()` no manda el COT sin él. O sea que la puerta correcta
     * llevaba puesta desde el principio y lo que sobraba era la nueva. */

    g_phase = GSP_FMC_PARSE;
    if (!fmc || !fmc->data) {
        lx_printk("nouveau-lx: FMC sin blob cargado — sigue kick/poll\n");
        return -1;
    }
    if (fmc_lx_parse(fmc->data, fmc->len, &img) != 0) {
        return -1;
    }
    (void)fmc_lx_verify_sizes(&img);
    fmc_lx_fsp_probe();
    g_phase = GSP_FMC_READY;

    /* Paso 4: el descriptor que el FMC leerá para montar WPR2. Necesita la
     * radix3 ya construida; sin ella no hay nada que describir. */
    if (!g_rm.ready) {
        lx_printk("nouveau-lx: WPR meta sin imagen GSP-RM — no se construye\n");
        return -1;
    }
    g_phase = GSP_WPR_META;
    if (gsp_wpr_prepare(&g_rm, &g_wpr) != 0) {
        lx_printk("nouveau-lx: WPR meta no preparado — sigue soft\n");
        g_phase = GSP_FMC_READY;
        return -1;
    }

    /* Paso 5: colas compartidas, búferes de log, RMARGS y el GSP_FMC_BOOT_PARAMS
     * que enlaza el WPR meta con los boot args de libos. */
    g_phase = GSP_LIBOS_ARGS;
    if (gsp_libos_prepare(&g_wpr, &g_libos) != 0) {
        lx_printk("nouveau-lx: libos boot args no preparados — sigue soft\n");
        g_phase = GSP_WPR_META;
        return -1;
    }

    /* La imagen del FMC y su cadena de firma, donde el FSP puede leerlas. */
    if (fmc_lx_stage(&img, &g_fmc) != 0) {
        lx_printk("nouveau-lx: FMC sin stagear — sigue soft\n");
        return -1;
    }

    /* Las dos RPCs que GSP-RM consume durante su init tienen que estar en la
     * cmdq ANTES de arrancar el GSP (`r535_gsp_oneinit`). */
    enqueue_boot_rpcs();

    /* Todo lo que el COT referencia está construido y verificado en memoria. */
    g_phase = GSP_COT_READY;
    lx_printk("nouveau-lx: COT listo — enviando al FSP\n");

    /* Paso 6: la primera escritura MMIO del port. `fsp_lx_boot_gsp_fmc` no manda
     * nada si el FSP no está como debe, y todas sus esperas están acotadas. */
    g_phase = GSP_COT_SENT;
    if (fsp_lx_boot_gsp_fmc(&g_fmc, &g_libos, &g_wpr) != 0) {
        return -1;
    }
    return 0;
}

/* ACR ola 2 (Ampere): carga los ucode de SEC2 y arranca AHESASC + ASB. Cada
 * fallo es soft — la secuencia sigue con kick/poll. */
static void run_acr_sec2(void)
{
    g_phase = GSP_ACR_LOAD;
    if (acr_lx_load() != 0) {
        lx_printk("nouveau-lx: ACR firmware no cargado — sigue kick/poll\n");
        return;
    }
    g_phase = GSP_ACR_AHESASC;
    if (acr_lx_boot_ahesasc() != 0) {
        lx_printk("nouveau-lx: ACR AHESASC soft-fail — sigue kick/poll\n");
        return;
    }
    g_phase = GSP_ACR_ASB;
    if (acr_lx_boot_asb() != 0) {
        lx_printk("nouveau-lx: ACR ASB soft-fail — sigue kick/poll\n");
    }
}

#define NV_PGSP_FALCON_MBOX0  0x00110040u
#define NV_PGSP_FALCON_MBOX1  0x00110044u
#define NV_PGSP_FALCON_OS     0x00110080u
#define NV_PRISCV_CPUCTL      0x00111388u
#define CPUCTL_ACTIVE_STAT    (1u << 7)

/* Booter_load en SEC2 (`tu102_gsp_booter_load`): mailbox = física del WPR meta.
 * Antes, la física del array libos en el mailbox del falcon GSP. */
static int run_ampere_booter(void)
{
    const struct gsp_fw_blob *blob = gsp_fw_get(GSP_FW_BOOTER_LOAD);
    struct gsp_dma_buf dma;
    struct acr_fw_blob wrap;
    uint32_t m0, m1;
    uint32_t cpuctl;
    unsigned sec2_base = LX_FLCN_SEC2_BASE;

    if (!blob || !blob->valid || !blob->data || !blob->len) {
        lx_printk("nouveau-lx: Ampere sin blob booter_load\n");
        return -1;
    }
    if (!g_wpr.ready || !g_wpr.meta_phys || !g_libos.ready) {
        return -1;
    }
    {
        const struct nvfw_bin_hdr *bhdr = (const struct nvfw_bin_hdr *)blob->data;

        if (blob->len < sizeof(*bhdr) || bhdr->bin_magic != NVFW_BIN_MAGIC ||
            bhdr->data_offset + bhdr->data_size > blob->len) {
            lx_printk("nouveau-lx: Ampere booter_load cabecera inválida\n");
            return -1;
        }
        if (gsp_dma_alloc_copy(&dma, blob->data + bhdr->data_offset,
                               bhdr->data_size, "booter_load") != 0) {
            return -1;
        }
    }

    if (falcon_lx_gsp_reset_riscv(LX_FLCN_GSP_BASE) != 0) {
        lx_printk("nouveau-lx: Ampere reset GSP RISC-V falló\n");
        return -1;
    }

    gsp_mmio_wr32(NV_PGSP_FALCON_MBOX0, (uint32_t)g_libos.libos.phys);
    gsp_mmio_wr32(NV_PGSP_FALCON_MBOX1, (uint32_t)(g_libos.libos.phys >> 32));

    wrap.path = blob->path;
    wrap.data = blob->data;
    wrap.len = blob->len;
    wrap.payload_len = dma.size;
    wrap.dma_handle = dma.phys;
    wrap.dma_cpu = dma.va;
    wrap.valid = 1;

    m0 = (uint32_t)g_wpr.meta_phys;
    m1 = (uint32_t)(g_wpr.meta_phys >> 32);
    /* ga102_sec2_new fuerza 0x840000: el campo addr de PTOP no refleja la
     * ventana PRI actual de SEC2 en Ampere. No usar gsp_top_falcon_base aquí. */
    sec2_base = LX_FLCN_SEC2_BASE;
    lx_printk("nouveau-lx: Ampere booter_load SEC2 base=0x%x WPR meta @0x%llx "
              "libos @0x%llx fuse@0x824148=0x%08x\n",
              sec2_base,
              (unsigned long long)g_wpr.meta_phys,
              (unsigned long long)g_libos.libos.phys,
              falcon_lx_read_fuse(0x0001u, 3u));

    if (falcon_lx_sec2_prepare(sec2_base) != 0) {
        gsp_dma_free(&dma);
        return -1;
    }

    if (falcon_lx_hsfw_boot_mbox(sec2_base, &wrap, "booter_load", m0, m1, 1) !=
        0) {
        gsp_dma_free(&dma);
        return -1;
    }
    gsp_dma_free(&dma);

    /* Linux `r535_gsp_init`: publicar app_version y pasar a poll RPC (no abortar
     * aquí si cpuctl bit7=0; CORE_RESUME puede llegar por GSP_RUN_CPU_SEQUENCER). */
    gsp_mmio_wr32(NV_PGSP_FALCON_OS, g_wpr.boot.app_version);
    cpuctl = gsp_mmio_rd32(NV_PRISCV_CPUCTL);
    {
        uint32_t sec2_m0 = gsp_mmio_rd32(sec2_base + 0x040u);
        uint32_t sec2_m1 = gsp_mmio_rd32(sec2_base + 0x044u);
        uint32_t gsp_m0 = gsp_mmio_rd32(NV_PGSP_FALCON_MBOX0);
        uint32_t gsp_m1 = gsp_mmio_rd32(NV_PGSP_FALCON_MBOX1);
        uint32_t gsp_os = gsp_mmio_rd32(NV_PGSP_FALCON_OS);
        uint32_t bcr = gsp_mmio_rd32(LX_FLCN_GSP_BASE + LX_FLCN_ADDR2 + 0x668u);
        uint32_t wpr2_lo = gsp_mmio_rd32(0x001fa824u);
        uint32_t wpr2_hi = gsp_mmio_rd32(0x001fa828u);
        uint32_t sec2_resume = gsp_mmio_rd32(0x001180f8u);
        uint32_t msgq_wptr = 0;

        if (g_libos.ready && g_libos.shm.va) {
            struct gsp_msgq_headers *msgq =
                (struct gsp_msgq_headers *)((unsigned char *)g_libos.shm.va +
                                            g_libos.msgq_offset);
            msgq_wptr = msgq->tx.writePtr;
        }

        if (cpuctl & CPUCTL_ACTIVE_STAT) {
            lx_printk("nouveau-lx: Ampere booter ok, RISC-V activo "
                      "(cpuctl=0x%08x app=0x%08x msgq_wptr=%u)\n",
                      cpuctl, gsp_os, (unsigned)msgq_wptr);
        } else {
            lx_printk("nouveau-lx: Ampere booter ok, RISC-V inactivo "
                      "(cpuctl=0x%08x sec2@0x%x mbox=0x%x/0x%x bcr@0x1668=0x%x "
                      "GSP mbox=0x%x/0x%x os=0x%08x 1180f8=0x%08x msgq_wptr=%u "
                      "WPR2=0x%08x%08x meta=0x%llx heap=%u MiB) — sigue RPC\n",
                      cpuctl, sec2_base, sec2_m0, sec2_m1, bcr,
                      gsp_m0, gsp_m1, gsp_os, sec2_resume, (unsigned)msgq_wptr,
                      wpr2_hi, wpr2_lo,
                      (unsigned long long)g_wpr.meta_phys,
                      (unsigned)(g_wpr.heap_size >> 20));
        }
    }
    return 0;
}

/* Tras un GSP vivo (FMC o booter Ampere): RPC → objetos RM → VMM → CE → pool.
 * Devuelve 0 solo si GSP_INIT_DONE llegó y la cadena RM avanzó. */
static int run_gsp_rm_chain(void);

/* Tras la cadena RM la fase puede ser rm_ce o rm_compute; no retroceder a booted. */
static void gsp_phase_mark_booted(void)
{
    if (g_phase == GSP_RM_CE || g_phase == GSP_RM_COMPUTE)
        return;
    g_phase = GSP_BOOTED;
}

/* Ampere: layout WPR + FWSEC-FRTS + libos + cmdq, booter SEC2, RPC/GSP_INIT_DONE. */
static int run_ampere_boot(void)
{
    if (!g_rm.ready) {
        lx_printk("nouveau-lx: Ampere sin imagen GSP-RM\n");
        return -1;
    }

    g_phase = GSP_WPR_META;
    if (gsp_wpr_prepare_ampere(&g_rm, &g_wpr) != 0) {
        lx_printk("nouveau-lx: Ampere WPR no preparado\n");
        return -1;
    }

    if (gsp_fwsec_run_frts(g_wpr.meta->frtsOffset, g_wpr.meta->frtsSize) != 0) {
        lx_printk("nouveau-lx: Ampere FWSEC-FRTS falló\n");
        return -1;
    }

    g_phase = GSP_LIBOS_ARGS;
    if (gsp_libos_prepare(&g_wpr, &g_libos) != 0) {
        lx_printk("nouveau-lx: Ampere libos no preparado\n");
        return -1;
    }

    enqueue_boot_rpcs();

    /* Ampere: FWSEC-FRTS → booter SEC2 virgen. ACR (AHESASC) envenena SEC2 si
     * falla (NV_ERR_DMA_IN_USE); no ejecutar antes del booter. Post-GSP: P2. */

    g_phase = GSP_KICK;
    if (run_ampere_booter() != 0) {
        lx_printk("nouveau-lx: Ampere booter_load falló\n");
        return -1;
    }

    if (run_gsp_rm_chain() != 0) {
        return -1;
    }

    gsp_phase_mark_booted();
    lx_printk("nouveau-lx: GSP booted (hw, booter_load Ampere + RPC, %u MiB VRAM)\n",
              (unsigned)(g_vram_bytes / (1024ull * 1024ull)));
    return 0;
}

/* G4d (2/2): espacio de direcciones, un bloque de VRAM y una página de sysmem
 * mapeados, y la traducción releída de las tablas.
 *
 * La VA base son 1 TiB por dos razones. Está lejísimos de [4 GiB, 4,5 GiB), que
 * es la franja que RM se reserva para sí en un vaspace de los suyos
 * (`SPLIT_VAS_SERVER_RM_MANAGED_VA_*`) y que más vale no rozar aunque el
 * nuestro sea externo; y tiene el bit 40 puesto, así que obliga a crear tabla en
 * el nivel 3 en vez de dejar el recorrido pegado al índice 0 de todo, que es el
 * error que no se ve porque funciona igual.
 *
 * Lo que se mapea es lo que G4e va a necesitar: un bloque de VRAM para que la
 * copia del CE tenga destino, y una página de sysmem para leer de vuelta desde
 * la CPU sin ventana a la VRAM. */
/* Ver `GSP_VA_BASE` en gsp_vmm.h: la base es una y sale de allí. */
#define G4D_VA_BASE     GSP_VA_BASE
#define G4D_VRAM_BYTES  (2ull * 1024ull * 1024ull)
#define G4D_SCRATCH_VA  (G4D_VA_BASE + G4D_VRAM_BYTES)

/* Comprueba el mapeo por un camino distinto del que lo construyó: recorre las
 * tablas como haría la MMU y contrasta contra lo que se pidió. No es la GPU
 * traduciendo —eso no se sabrá hasta que el CE mueva bytes en G4e— pero sí
 * descarta el error tonto de haber escrito la entrada en el índice de al lado. */
static int vmm_selfcheck(void)
{
    const struct { uint64_t va; uint64_t want; const char *what; } probe[4] = {
        { G4D_VA_BASE,                        g_vram_block,                    "primera página de VRAM" },
        { G4D_VA_BASE + 4096ull,              g_vram_block + 4096ull,          "segunda página de VRAM" },
        { G4D_VA_BASE + G4D_VRAM_BYTES - 4096ull,
          g_vram_block + G4D_VRAM_BYTES - 4096ull,                             "última página de VRAM" },
        { G4D_SCRATCH_VA,                     g_scratch.phys,                  "página de sysmem" },
    };
    unsigned i;
    uint64_t phys = 0;
    uint64_t pte = 0;

    for (i = 0; i < 4; i++) {
        if (gsp_vmm_translate(&g_vmm, probe[i].va, &phys, &pte) != 0) {
            lx_printk("nouveau-lx: VA 0x%llx (%s) no traduce\n",
                      (unsigned long long)probe[i].va, probe[i].what);
            return -1;
        }
        if (phys != probe[i].want) {
            lx_printk("nouveau-lx: VA 0x%llx traduce a 0x%llx y esperaba 0x%llx (%s)\n",
                      (unsigned long long)probe[i].va, (unsigned long long)phys,
                      (unsigned long long)probe[i].want, probe[i].what);
            return -1;
        }
    }

    /* Y lo que NO está mapeado tiene que fallar. Sin esta comprobación, un
     * recorrido que devolviese siempre algo pasaría las cuatro de arriba. */
    if (gsp_vmm_translate(&g_vmm, G4D_SCRATCH_VA + 4096ull, &phys, &pte) == 0) {
        lx_printk("nouveau-lx: una VA sin mapear traduce a 0x%llx\n",
                  (unsigned long long)phys);
        return -1;
    }

    lx_printk("nouveau-lx: traducción verificada en 4 páginas (y una sin mapear "
              "falla como debe)\n");
    return 0;
}

/* Mirar las tablas de BAR1 de RM, sin tocarlas. Es lo único que hace falta para
 * decidir si la CPU puede escribir VRAM por la apertura en vez de por el CE, y
 * la respuesta no se puede deducir sin la tarjeta: hay que ver en qué nivel se
 * corta la cadena que RM dejó hecha. Best-effort puro — no condiciona nada. */
static void run_bar1_probe(void)
{
    uint64_t base, size = 0;

    if (!g_static.ready || !g_pdev) {
        return;
    }
    /* El tamaño de la apertura sale del BAR, no de RM: `sriovCaps.bar1Size` vino
     * a 0 en la GB205 (silicio, 2026-08-01), y sin tamaño no se puede elegir la
     * ventana alta. La base también, por coherencia: es el mismo registro. */
    base = lx_pci_bar1(g_pdev, &size);
    if (gsp_bar1_init(&g_bar1, base, size, g_static.bar1_pde_base) != 0) {
        return;
    }
    /* Ventana propia al final de la apertura, alineada a 2 MiB (una entrada de
     * PD0). Con los 16 GiB de esta tarjeta cae en PD1[31], lejísimos del PD1[0]
     * donde RM tiene lo suyo. */
    if (size >= 2ull * GSP_BAR1_WINDOW_BYTES) {
        g_bar1.window_va = (size - GSP_BAR1_WINDOW_BYTES) & ~(GSP_BAR1_WINDOW_BYTES - 1ull);
    }
    /* DOS sitios, no uno, porque el ciclo de placa cuesta un reinicio y con un
     * solo volcado no se decide nada:
     *
     *  - offset 0: cómo es la cadena que RM ya construyó (hasta qué nivel llega
     *    y en qué apertura viven sus tablas). Es lo que hay que imitar.
     *  - la última ventana de 2 MiB de la apertura: ahí es donde pensamos
     *    colgar NUESTRAS tablas, y lo que hace falta saber es si esa rama está
     *    vacía. Una entrada de PD3 cubre 2^47, así que TODA la apertura vive
     *    dentro de `PD3[0]` — no hay entrada libre que tomar y hay que
     *    descender por la cadena de RM hasta el primer nivel sin construir.
     *    Si esa rama ya estuviera ocupada, escribir ahí pisaría un mapeo que
     *    RM usa, y eso no se arregla: se cuelga la tarjeta. */
    gsp_bar1_dump(&g_bar1, 0);
    if (g_bar1.window_va) {
        gsp_bar1_dump(&g_bar1, g_bar1.window_va);
    } else {
        lx_printk("nouveau-lx: BAR1 — apertura de %llu B: no hay sitio para una "
                  "ventana propia\n", (unsigned long long)g_bar1.aperture_size);
    }
}

static int run_vmm_stage(void)
{
    if (gsp_vram_init(&g_vram_pool, &g_static) != 0) {
        return -1;
    }
    g_vram_block = gsp_vram_alloc(&g_vram_pool, G4D_VRAM_BYTES, G4D_VRAM_BYTES);
    if (!g_vram_block) {
        return -1;
    }
    if (gsp_dma_alloc(&g_scratch, 4096, "página de rebote de G4d") != 0) {
        return -1;
    }
    if (gsp_vmm_init(&g_cmdq, &g_rpc, &g_vmm, &g_vram_pool, 1u) != 0) {
        return -1;
    }
    if (gsp_vmm_map(&g_vmm, G4D_VA_BASE, g_vram_block, G4D_VRAM_BYTES,
                    GSP_VMM_VRAM) != 0 ||
        gsp_vmm_map(&g_vmm, G4D_SCRATCH_VA, g_scratch.phys, 4096,
                    GSP_VMM_SYSMEM) != 0) {
        return -1;
    }
    return vmm_selfcheck();
}

/* Pool G6: CE + VMM bastan. No esperar al canal GR0. */
static void run_g6_pool_stage(void)
{
    uint64_t bounce_va = G4D_SCRATCH_VA;
    void *bounce_cpu = g_scratch.va;
    unsigned bounce_len = 4096u;

    if (!g_ce_verified || !g_ce.ready || g_buf.ready) {
        return;
    }
    /* El rebote grande es un lujo, no un requisito: si no hay 1 MiB contiguo o
     * no se puede mapear, G6 sigue con la página de 4 KiB de G4d y lo dice. Lo
     * que no vale es quedarse a medias, con memoria reservada y sin mapear. */
    if (gsp_dma_alloc_wb(&g_bounce, G6_BOUNCE_BYTES, "rebote de subidas G6") == 0) {
        if (gsp_vmm_map(&g_vmm, G6_BOUNCE_VA, g_bounce.phys, G6_BOUNCE_BYTES,
                        GSP_VMM_SYSMEM) == 0) {
            bounce_va = G6_BOUNCE_VA;
            bounce_cpu = g_bounce.va;
            bounce_len = G6_BOUNCE_BYTES;
        } else {
            lx_printk("nouveau-lx: G6 — rebote de %u KiB sin mapear; se sube "
                      "de 4 KiB en 4 KiB\n", G6_BOUNCE_BYTES >> 10);
            gsp_dma_free(&g_bounce);
        }
    }
    if (gsp_buf_init(&g_buf, &g_vram_pool, &g_vmm, &g_ce, bounce_va,
                     bounce_cpu, bounce_len) != 0) {
        lx_printk("nouveau-lx: G6 — pool de buffers VRAM no inicializado\n");
    } else {
        /* El techo se dice aquí y no sólo el pool: son cifras distintas (pool
         * 11 902 MiB, techo ~108 MiB en la GB205) y confundirlas es lo que hacía
         * que «sin sitio» fuese un misterio. Ver `gsp_buf_vram_free`. */
        lx_printk("nouveau-lx: G6 — buffers VRAM listos (techo residente "
                  "~%llu MiB de %llu MiB de pool; ventana VA %llu MiB, "
                  "tablas libres %u; rebote %u KiB)\n",
                  (unsigned long long)(gsp_buf_vram_free(&g_buf) >> 20),
                  (unsigned long long)((g_vram_pool.total - g_vram_pool.used) >> 20),
                  (unsigned long long)((G6_VA_LIMIT - G6_VA_BASE) >> 20),
                  GSP_VMM_MAX_PT - g_vmm.pt_nr,
                  bounce_len >> 10);
    }
}

/* Etiqueta legible del resultado de una sonda de CE. */
static const char *ce_probe_txt(int v)
{
    return v > 0 ? "mueve" : (v < 0 ? "NO señaliza" : "sin medir");
}

/* R5.1: el CE medido en los tres puntos que importan.
 *
 * En GA107 run15 el CE verificaba (G4e GO) y la primera copia *después* de
 * crear GR0 y promocionar contexto no señalizaba. Con una sola medida no se
 * puede decir si murió al crear el canal de GR, al colgarle la clase o en el
 * promote — y precargar el SASS antes de GR0 es una mitigación, no la medida.
 *
 * Así que se mide lo mismo (una copia de 4 KiB a la VA que G4e ya movió, con
 * readback) en tres puntos, y en el PRIMER fallo se conserva el estado: dump
 * del canal (GET/PUT del PBDMA, doorbell, errores), fault/RC del GSP y el
 * valor del semáforo. Después el bring-up sigue: esto diagnostica, no decide.
 */
#define CE_PROBE_ANTES_GR0   0
#define CE_PROBE_TRAS_GOLDEN 1
#define CE_PROBE_TRAS_GR0    2
#define CE_PROBE_TRAS_PROMO  3
#define CE_PROBE_N           4

static const char *const g_ce_probe_nombre[CE_PROBE_N] = {
    "antes de GR0", "tras golden GR", "tras crear GR0", "tras PROMOTE_CTX",
};
/* 0 = no medido, 1 = movió bytes, -1 = no señalizó. */
static int g_ce_probe[CE_PROBE_N];
static int g_ce_probe_primer_fallo = -1;

static void run_ce_probe(int punto)
{
    int rc;

    if (punto < 0 || punto >= CE_PROBE_N) {
        return;
    }
    if (!g_ce_verified || !g_ce.ready) {
        lx_printk("nouveau-lx: sonda CE (%s) — sin CE verificado, no se mide\n",
                  g_ce_probe_nombre[punto]);
        return;
    }
    if (g_ce.stuck) {
        g_ce_probe[punto] = -1;
        lx_printk("nouveau-lx: sonda CE (%s) — el CE ya estaba atascado\n",
                  g_ce_probe_nombre[punto]);
        return;
    }
    /* Misma copia que el selftest de G4e: mismo tamaño y misma VA destino, para
     * que la única variable sea el punto del bring-up. */
    rc = gsp_ce_copy_sync(&g_ce, G4D_VA_BASE, G4D_SCRATCH_VA, 4096u,
                          GSP_CE_WAIT_MS);
    g_ce_probe[punto] = (rc == 0) ? 1 : -1;
    if (rc == 0) {
        lx_printk("nouveau-lx: sonda CE (%s): mueve 4 KiB\n",
                  g_ce_probe_nombre[punto]);
        return;
    }
    lx_printk("nouveau-lx: sonda CE (%s): NO señaliza\n",
              g_ce_probe_nombre[punto]);
    if (g_ce_probe_primer_fallo < 0) {
        g_ce_probe_primer_fallo = punto;
        /* Estado del primer fallo, antes de que nada más lo pise. */
        gsp_chan_dump(&g_chan, "sonda CE (canal COPY0)");
        if (g_chan_gr.ready) {
            gsp_chan_dump(&g_chan_gr, "sonda CE (canal GR0)");
        }
        lx_printk("nouveau-lx: sonda CE — semáforo=%u esperaba %u (seq %u), "
                  "notifier VA 0x%llx\n",
                  g_chan.notifier.va
                      ? *(const volatile uint32_t *)g_chan.notifier.va
                      : 0u,
                  g_ce.pending, g_ce.seq,
                  (unsigned long long)g_chan.notifier_va);
        /* Fault/RC del GSP: RM los cuenta por evento y si nadie escucha se
         * quedan en la cola (ver GSP_CE_RC_DRAIN_MS). */
        gsp_ce_drain_events(&g_ce);
    }
}

static void run_ce_probe_resumen(void)
{
    lx_printk("nouveau-lx: sonda CE — %s=%s, %s=%s, %s=%s, %s=%s%s\n",
              g_ce_probe_nombre[0], ce_probe_txt(g_ce_probe[0]),
              g_ce_probe_nombre[1], ce_probe_txt(g_ce_probe[1]),
              g_ce_probe_nombre[2], ce_probe_txt(g_ce_probe[2]),
              g_ce_probe_nombre[3], ce_probe_txt(g_ce_probe[3]),
              g_ce_probe_primer_fallo >= 0 ? " (primer fallo con estado volcado)"
                                           : "");
}

static int ce_bind_engine(uint32_t ce_engine)
{
    lx_printk("nouveau-lx: CE bring-up motor %u (PTOP; COPY0 primero si hay CE0)\n",
              ce_engine);
    if (gsp_chan_init(&g_vmm.rm, &g_vmm, &g_vram_pool, &g_chan, g_vmm.vaspace,
                      0u, ce_engine) != 0) {
        return -1;
    }
    g_phase = GSP_RM_CHAN;
    if (gsp_ce_init(&g_vmm.rm, &g_chan, &g_ce) != 0) {
        gsp_chan_fini(&g_chan);
        return -1;
    }
    g_phase = GSP_RM_CE;
    return 0;
}

static void ce_unbind_engine(void)
{
    if (g_ce.ready) {
        gsp_ce_fini(&g_ce);
    }
    if (g_chan.ready) {
        gsp_chan_fini(&g_chan);
    }
    g_ce.stuck = 0;
    g_ce_verified = 0;
}

static void ce_on_verified(void)
{
    g_ce_verified = 1;
    lx_printk("nouveau-lx: CE readback verificado (G4e GO)\n");
    /* El pool de VRAM sólo necesita CE + VMM. Antes vivía al final de
     * `run_compute_stage` y un fallo de GR0 (`return -1`) lo saltaba con el
     * CE ya verificado (GA107 run13: `pool VRAM=no`). Linux no ata FB al
     * canal GR. Va aquí, antes del dump de BAR1 y de GR0. */
    run_g6_pool_stage();
    /* Medida 1 de 3: el CE aquí ya está verificado; esto fija la línea
     * base con la que se comparan las otras dos. */
    run_ce_probe(CE_PROBE_ANTES_GR0);
    /* SASS a VRAM antes de GR0: en GA107 run15 el CE deja de señalizar en el
     * primer blit *después* de programar el canal GR en la runlist 0xc00000.
     * Es una mitigación del orden de operaciones, no la medida. */
    if (!g_ce.stuck &&
        gsp_compute_stage_sass_bringup(&g_ce, G4D_SCRATCH_VA, g_scratch.va,
                                       4096u) == 0) {
        g_sass_pre_staged = 1;
    } else {
        lx_printk("nouveau-lx: SASS de bring-up no llegó a VRAM (se reintentará "
                  "sin marcar pool)\n");
    }
    /* Tras el CE: sólo se MIRA BAR1. Linux GSP (`r535_bar_bar1_init`) envuelve
     * `gsp->bar.rm_bar1_pdb` y no recorre el bloque de instancia ni parchea
     * PTEs. En GA107 run13 el PDB de instancia ≠ `bar1PdeBase` y caminarlo
     * devolvía `0xbad0fb2fbad0fb2e`; el selftest (y el reintento con
     * `bar2Pde`) escribía tablas ajenas y el RPC posterior se quedaba mudo.
     * El CE sigue siendo la ruta a VRAM. */
    {
        uint64_t pdb = 0, limite = 0;

        if (gsp_bar1_inst_probe(&g_bar1, &pdb, &limite) != 0) {
            if (gsp_bar1_pri_poison(pdb) || gsp_bar1_pri_poison(limite)) {
                lx_printk("nouveau-lx: BAR1 — PDB de instancia 0x%llx es "
                          "veneno PRI; Linux envuelve rm_bar1_pdb, no se "
                          "escribe\n",
                          (unsigned long long)pdb);
            } else {
                lx_printk("nouveau-lx: BAR1 — RM no ató 0xb80f40; no se "
                          "escribe (Linux GSP no hace tu102_bar_bar1_init)\n");
            }
        } else if (pdb && pdb != g_bar1.pd3) {
            lx_printk("nouveau-lx: BAR1 — PDB de instancia 0x%llx ≠ "
                      "bar1PdeBase 0x%llx; Linux envuelve rm_bar1_pdb, no "
                      "se escribe\n",
                      (unsigned long long)pdb,
                      (unsigned long long)g_bar1.pd3);
        }
        gsp_bar1_dump(&g_bar1, g_bar1.window_va);
    }
}

/* Criterio GO de G4e: selftest sysmem → VRAM → sysmem. 0 = motor usable. */
static int ce_bind_and_verify(uint32_t ce_engine)
{
    if (ce_bind_engine(ce_engine) != 0) {
        return -1;
    }
    if (gsp_ce_selftest(&g_ce, G4D_SCRATCH_VA, G4D_VA_BASE, g_scratch.va,
                        4096) != 0) {
        lx_printk("nouveau-lx: CE selftest — la copia sysmem → VRAM no señalizó\n");
        return -1;
    }
    ce_on_verified();
    return 0;
}

static int run_chan_ce_stage(void)
{
    uint32_t ce_engine = gsp_top_pick_ce_engine();

    if (ce_bind_and_verify(ce_engine) == 0) {
        return 0;
    }
    /* El picker puede devolver CE1 si no hay CE0 en PTOP; si el blit no
     * señaliza, Linux r535 sigue en COPY0+0 — no damos el stage por bueno. */
    if (ce_engine != NV2080_ENGINE_TYPE_COPY0) {
        lx_printk("nouveau-lx: CE motor %u falló — reintentando COPY0\n",
                  ce_engine);
        ce_unbind_engine();
        if (ce_bind_and_verify(NV2080_ENGINE_TYPE_COPY0) == 0) {
            return 0;
        }
    }
    lx_printk("nouveau-lx: CE sin readback — canal vivo pero no movió datos\n");
    /* Los avisos de RM sobre el canal llegan por eventos, y si nadie escucha
     * se quedan en la cola: la vez anterior sus dos NOCAT aparecieron páginas
     * más abajo, dentro del alloc siguiente, y parecían de aquél. */
    gsp_rpc_drain(&g_rpc, 200u);
    return 0;
}

/* r535_gr_oneinit: canal golden → promote → RM_ALLOC 3D → free (RM cachea ctx). */
static int gsp_gr_golden_oneinit(void)
{
    struct gsp_vmm golden_vmm = {0};
    struct gsp_chan golden = {0};
    struct gsp_grctx golden_ctx = {0};
    uint32_t threed_cls;
    uint32_t status;
    int rc = -1;

    lx_printk("nouveau-lx: golden GR oneinit (r535)\n");
    /* Mismo cliente RM que g_vmm, vaspace distinto: las VAs del golden no
     * consumen el espacio del canal de compute (r535/gr.c: nvkm_vmm_unref del
     * golden.vmm tras publicar ctxbuf globales). */
    if (gsp_vmm_init_on_rm(&golden_vmm, &g_vmm.rm, &g_vram_pool,
                           NVKM_RM_VASPACE_GOLDEN) != 0) {
        lx_printk("nouveau-lx: golden — sin vaspace temporal\n");
        return -1;
    }
    if (gsp_chan_init(&g_vmm.rm, &golden_vmm, &g_vram_pool, &golden,
                      golden_vmm.vaspace, 2u, NV2080_ENGINE_TYPE_GR0) != 0) {
        lx_printk("nouveau-lx: golden — sin canal temporal de GR\n");
        goto out;
    }
    if (gsp_grctx_query(&g_vmm.rm, 0u, &golden_ctx) < 0) {
        lx_printk("nouveau-lx: golden — sin tamaños de contexto de GR\n");
        goto out;
    }
    if (gsp_grctx_promote(&g_vmm.rm, &golden_vmm, &g_vram_pool, &golden,
                          &golden_ctx, 1) != 0) {
        lx_printk("nouveau-lx: golden — PROMOTE_CTX falló\n");
        goto out;
    }
    gsp_grctx_golden_publish(&golden_ctx);
    {
        static const uint32_t cand[] = {
            BLACKWELL_3D_B, BLACKWELL_3D_A, HOPPER_3D_A, ADA_3D_A,
            AMPERE_B, AMPERE_A,
        };

        threed_cls = gsp_rm_class_pick("3D golden", cand,
                                       (unsigned)(sizeof(cand) / sizeof(cand[0])));
    }
    if (gsp_rm_alloc(&g_vmm.rm, golden.handle, NVKM_RM_THREED_GOLDEN, threed_cls,
                     NULL, 0, &status) != 0) {
        lx_printk("nouveau-lx: golden — RM_ALLOC 3D cls=0x%04x rechazado (0x%x)\n",
                  threed_cls, status);
        goto out;
    }
    gsp_rm_free(&g_vmm.rm, NVKM_RM_THREED_GOLDEN);
    lx_printk("nouveau-lx: golden GR listo (3D cls=0x%04x, vaspace liberado)\n",
              threed_cls);
    rc = 0;
out:
    gsp_chan_fini(&golden);
    gsp_vmm_fini_vaspace(&golden_vmm);
    return rc;
}

/* Si el CE quedó atascado (p. ej. COPY0 comparte runlist con GR0), rebindea. */
static int ce_rebind_engine(uint32_t engine)
{
    if (!g_ce_verified) {
        return -1;
    }
    lx_printk("nouveau-lx: CE atascado — reintentando motor %u\n", engine);
    gsp_ce_fini(&g_ce);
    gsp_chan_fini(&g_chan);
    g_ce.stuck = 0;
    g_ce_verified = 0;
    if (gsp_chan_init(&g_vmm.rm, &g_vmm, &g_vram_pool, &g_chan, g_vmm.vaspace,
                      0u, engine) != 0 ||
        gsp_ce_init(&g_vmm.rm, &g_chan, &g_ce) != 0) {
        lx_printk("nouveau-lx: CE motor %u — no se pudo crear canal/objeto\n",
                  engine);
        return -1;
    }
    if (gsp_ce_selftest(&g_ce, G4D_SCRATCH_VA, G4D_VA_BASE, g_scratch.va, 4096) != 0) {
        lx_printk("nouveau-lx: CE motor %u — sin readback\n", engine);
        return -1;
    }
    g_ce_verified = 1;
    lx_printk("nouveau-lx: CE readback verificado en motor %u\n", engine);
    return 0;
}

static int ce_rebind_copy2(void)
{
    return ce_rebind_engine(NV2080_ENGINE_TYPE_COPY2);
}

/* Fuera de los huecos de SASS (+0x1000 … +0x88000, gsp_compute.h). Estuvo en
 * +0x20000, que es G8_SASS_VA: el clear verde de 64×64 pisaba el código de
 * `matvec_q80`, que se sube una sola vez (`staged`), y todo matvec Q8_0 posterior
 * en ese arranque ejecutaba píxeles. */
#define G3D_H1_TEST_VA  (G4D_VA_BASE + 0x100000ull)
#define G3D_H1_SIZE     64u

static int gsp_3d_h1_selftest(void)
{
    const uint32_t rgba = 0xff00ff00u; /* A8B8G8R8 verde */
    uint32_t *pix;

    if (!g_ce_verified || !g_ce.ready || !g_scratch.va) {
        lx_printk("nouveau-lx: 3D autoprueba omitida (sin CE)\n");
        return -1;
    }
    if (gsp_3d_clear(&g_3d, G3D_H1_TEST_VA, G3D_H1_SIZE, G3D_H1_SIZE,
                     G3D_H1_SIZE * 4u, rgba) != 0) {
        return -1;
    }
    memset(g_scratch.va, 0, 4096);
    if (gsp_ce_copy_sync(&g_ce, G4D_SCRATCH_VA, G3D_H1_TEST_VA,
                         G3D_H1_SIZE * 4u, GSP_CE_WAIT_MS) != 0) {
        lx_printk("nouveau-lx: 3D autoprueba — readback CE falló\n");
        return -1;
    }
    pix = (uint32_t *)g_scratch.va;
    if (pix[0] != rgba) {
        lx_printk("nouveau-lx: 3D autoprueba — pixel0=0x%08x esperaba 0x%08x\n",
                  pix[0], rgba);
        return -1;
    }
    return 0;
}

/* P-state que dice RM (`NV2080_CTRL_PERF_PSTATES_*` es una máscara 1 << n). */
static int pstate_actual(void)
{
    uint32_t p = 0, st = 0;
    unsigned n;

    if (gsp_rm_control(&g_rm_obj, g_rm_obj.subdevice, 0x20802068u /* PERF_GET_CURRENT_PSTATE */,
                       &p, sizeof(p), &st) != 0 || p == 0) {
        return -1;
    }
    for (n = 0; n < 32 && !(p & (1u << n)); n++) {
    }
    return (int)n;
}

/* Que la GPU suba a su P-state máximo y no vuelva a bajar.
 *
 * Sin esto RM la deja en reposo (P8 en la 3080 Laptop): la memoria a una fracción de
 * su reloj, y todo matvec —hasta el f32, el más sencillo— a ~14 GB/s de los ~400 de
 * la tarjeta (batería de 0.3.79). CUDA lo pide al crear el contexto con
 * `NV2080_CTRL_CMD_PERF_BOOST` (flags CUDA | BOOST_TO_MAX); en la arquitectura con GSP
 * el RM del host lo traduce a `NV2080_CTRL_CMD_INTERNAL_PERF_BOOST_SET_2X` sobre el
 * subdevice **interno** (kern_perf_boost.c), que es lo que hacemos aquí, porque aquí
 * no hay RM del host. `flags` es un NvBool en ese struct: 0x12 cabe. */
static void run_perf_stage(void)
{
    struct {
        uint8_t flags;
        uint8_t pad[3];
        uint32_t duration;
    } boost = { 0x12u /* CUDA_YES | BOOST_TO_MAX */, { 0, 0, 0 }, 0xffffffffu /* hasta que se borre */ };
    struct gsp_rm interno;
    uint32_t st = 0;
    int antes, despues, ok;

    if (!g_static.ready || !g_static.internal_client || !g_static.internal_subdevice) {
        lx_printk("nouveau-lx: rendimiento — sin cliente interno de RM, la GPU sigue en su P-state\n");
        return;
    }
    antes = pstate_actual();
    interno = g_rm_obj;
    interno.client = g_static.internal_client;
    ok = gsp_rm_control(&interno, g_static.internal_subdevice, 0x20800a9au /* INTERNAL_PERF_BOOST_SET_2X */,
                        &boost, sizeof(boost), &st) == 0;
    despues = pstate_actual();
    lx_printk("nouveau-lx: rendimiento — boost al máximo %s (status 0x%x), P-state P%d → P%d\n",
              ok ? "pedido" : "RECHAZADO", st, antes, despues);
}

static int run_compute_stage(void)
{
    /* Golden ctx antes del GR0 de usuario: r535_gr_oneinit. Best-effort. */
    (void)gsp_gr_golden_oneinit();
    run_ce_probe(CE_PROBE_TRAS_GOLDEN);

    /* El canal de GR0 va primero: sin él el `RM_ALLOC` del objeto de compute
     * vuelve a chocar con el INVALID_CLASS que dio en hardware. */
    if (gsp_chan_init(&g_vmm.rm, &g_vmm, &g_vram_pool, &g_chan_gr, g_vmm.vaspace,
                      1u, NV2080_ENGINE_TYPE_GR0) != 0) {
        lx_printk("nouveau-lx: sin canal de GR0 — no hay compute (el CE sigue "
                  "en pie)\n");
        return -1;
    }

    /* Medida 2 de 3: el canal de GR0 existe; aún no hay clase compute ni ctx. */
    run_ce_probe(CE_PROBE_TRAS_GR0);
    if (g_ce_probe[CE_PROBE_TRAS_GR0] < 0 && g_ce_probe[CE_PROBE_ANTES_GR0] > 0 &&
        ce_rebind_copy2() == 0) {
        int rc;

        g_ce_probe_primer_fallo = -1;
        rc = gsp_ce_copy_sync(&g_ce, G4D_VA_BASE, G4D_SCRATCH_VA, 4096u,
                              GSP_CE_WAIT_MS);
        g_ce_probe[CE_PROBE_TRAS_GR0] = (rc == 0) ? 1 : -1;
        lx_printk("nouveau-lx: sonda CE (tras crear GR0, COPY2): %s\n",
                  ce_probe_txt(g_ce_probe[CE_PROBE_TRAS_GR0]));
    }

    /* Linux `r535_gr_chan_new`: promote_ctx **antes** de cualquier clase hija.
     * Sin contexto promocionado, RM_ALLOC compute (0xc7c0) devolvía 0x1f. */
    if (gsp_grctx_query(&g_vmm.rm, 0u, &g_grctx) < 0) {
        lx_printk("nouveau-lx: sin tamaños de contexto de GR — no se promociona\n");
    } else if (gsp_grctx_promote(&g_vmm.rm, &g_vmm, &g_vram_pool, &g_chan_gr,
                                 &g_grctx, 0) != 0) {
        lx_printk("nouveau-lx: contexto de GR sin promocionar — el QMD no puede "
                  "correr todavía\n");
    }

    if (gsp_compute_init(&g_vmm.rm, &g_chan_gr, &g_compute) != 0) {
        gsp_chan_fini(&g_chan_gr);
        return -1;
    }
    /* El 3D se reserva pero su autoprueba NO se lanza en el arranque, por la
     * misma razón que el QMD de abajo. El 3D comparte canal con el compute y
     * un error de GR no se queda en el canal: para el motor. En la ROG
     * (GA107, 2026-12-07) el CLEAR_SURFACE de la autoprueba dio DATA_ERROR
     * (0x400704=0x19d0, subcanal 0) y dejó GR parado sin RC durante minutos;
     * el primer matvec se quedaba detrás y llegaba un GR_CLASS_ERROR part=233
     * que parecía del compute. Meses de cambios en el preámbulo de compute
     * perseguían a ese fantasma. El 3D se prueba bajo demanda (`GCLR3`,
     * `soso-gfx-demo`), después de que el compute haya dicho lo suyo. */
    if (gsp_3d_init(&g_vmm.rm, &g_chan_gr, &g_3d) == 0) {
        g_3d_ready = 1;
        lx_printk("nouveau-lx: 3D listo sin autoprueba de arranque (se prueba "
                  "con GCLR3 / soso-gfx-demo)\n");
    } else {
        lx_printk("nouveau-lx: sin objeto 3D persistente (compute sigue)\n");
    }
    g_phase = GSP_RM_COMPUTE;

    if (g_sass_pre_staged) {
        gsp_compute_mark_sass_staged(&g_compute);
    }
    /* Medida 3 de 3: la que faltaba. Si el CE muere aquí y no en la 2, el
     * culpable es el promote (golden ctx de FECS), no crear el canal. */
    run_ce_probe(CE_PROBE_TRAS_PROMO);
    run_ce_probe_resumen();
    /* El lanzamiento del QMD NO se hace aquí: el bring-up deja el compute
     * armado y sale. Un kernel que se lance en el arranque y falle deja la
     * tarjeta en un estado del que sólo se sale reseteando el equipo. */
    return 0;
}

/* Tras un GSP vivo (FMC o booter Ampere): RPC → objetos RM → VMM → CE → pool.
 * Devuelve 0 solo si GSP_INIT_DONE llegó y la cadena RM avanzó. */
static int run_gsp_rm_chain(void)
{
    struct gsp_cpu_seq_ctx seq_ctx;

    seq_ctx.libos_phys = g_libos.libos.phys;
    seq_ctx.app_version = g_wpr.boot.app_version;
    gsp_cpu_seq_set_ctx(&seq_ctx);

    if (gsp_rpc_init(&g_libos, &g_rpc) != 0 ||
        gsp_rpc_start(g_wpr.boot.app_version) != 0 ||
        gsp_rpc_wait_event(&g_rpc, NV_VGPU_MSG_EVENT_GSP_INIT_DONE, 4000) != 0) {
        lx_printk("nouveau-lx: GSP arrancado pero GSP-RM no responde por RPC\n");
        return -1;
    }
    gsp_rpc_postinit();
    g_phase = GSP_RM_READY;
    lx_printk("nouveau-lx: GSP-RM listo (RPC en marcha)\n");

    if (gsp_rm_init(&g_cmdq, &g_rpc, &g_rm_obj) == 0) {
        g_phase = GSP_RM_OBJECTS;

        (void)gsp_rm_classes_probe(&g_rm_obj);
        (void)gsp_rm_engines_probe(&g_rm_obj);

        if (gsp_static_info_get(&g_rm_obj, g_vram_bytes, &g_static) == 0 &&
            (run_bar1_probe(), run_vmm_stage() == 0)) {
            g_phase = GSP_RM_VMM;
            (void)nvdisp_head_bringup();
            if (run_chan_ce_stage() == 0) {
                (void)run_compute_stage();
                run_perf_stage();
            }
        }
    }
    return 0;
}

int lx_nouveau_gsp_init(struct lx_pci_dev *pdev)
{
    void *bar;
    uint32_t boot0;

    if (!pdev) {
        return -1;
    }
    if (g_phase != GSP_NONE && g_phase != GSP_GONE) {
        lx_printk("nouveau-lx: GSP ya inicializado (phase=%s) — se ignora otro 10de\n",
                  lx_nouveau_gsp_status());
        return 0;
    }
    if (lx_pci_enable_device(pdev) != 0) {
        lx_printk("nouveau-lx: pci_enable falló\n");
        return -1;
    }
    lx_pci_set_master(pdev);

    gsp_nv_family_set(0, (uint16_t)lx_pci_device_id(pdev));

    bar = lx_pci_iomap(pdev, 0, 16u * 1024u * 1024u);
    if (!bar) {
        lx_printk("nouveau-lx: BAR0 no mapeable\n");
        return -1;
    }
    gsp_mmio_set_bar(bar, 16u * 1024u * 1024u);
    gsp_mmio_set_pci(pdev);   /* para poder mirar la configuración si el MMIO calla */
    g_pdev = pdev;
    boot0 = gsp_mmio_rd32(NV_PMC_BOOT_0_OFF);
    gsp_nv_family_set(boot0, gsp_nv_family_device_id());
    /* La VRAM de verdad la da el hardware (`ga102_fb_vidmem_size`); la tabla por
     * SKU es solo el respaldo para cuando no hay BAR0 que leer. */
    g_vram_bytes = gsp_wpr_vidmem_size();
    if (!g_vram_bytes) {
        g_vram_bytes = vram_for_device(gsp_nv_family_device_id());
    }
    g_phase = GSP_BAR0;
    lx_printk("nouveau-lx: BAR0 boot0=0x%08x dev=0x%04x familia=%s vram=%uMiB\n",
              boot0, gsp_nv_family_device_id(),
              gsp_nv_family_name(gsp_nv_family_of(boot0, gsp_nv_family_device_id())),
              (unsigned)(g_vram_bytes / (1024ull * 1024ull)));
    lx_fatlog_flush();

    if (!gsp_mmio_alive()) {
        g_phase = GSP_GONE;
        lx_printk("nouveau-lx: GPU fuera del bus / sin D0 — NV_PMC_BOOT_0=0x%08x\n",
                  boot0);
        return -1;
    }

    /* Esperar a que el firmware de la GPU acabe su arranque, como
     * `tu102_devinit_post` → `tu102_devinit_wait`. **Pero el registro depende de la
     * familia** y confundirlos cuesta un ciclo: el scratch de la isla GC6
     * (`0x118234`, `NV_PGC6_AON_SECURE_SCRATCH_GROUP_05_0_GFW_BOOT`) es de
     * Turing/Ampere, y en gb202 NVIDIA **no publica ni `dev_gc6_island.h`** — ahí
     * el indicador es `NV_THERM_I2CS_SCRATCH_FSP_BOOT_COMPLETE` (0x00ad00bc,
     * SUCCESS = 0xff), que lee `fmc_lx_fsp_probe` y exige `fsp_ready_to_send`
     * antes del COT.
     *
     * Así que en Blackwell esto no se llama: esperaría 2 s a un registro que
     * siempre vale 0 y luego diría en el log que el devinit no ha terminado, que es
     * exactamente el error que se cometió el 2026-07-29. */
    if (gsp_nv_family_of(boot0, gsp_nv_family_device_id()) != NV_FAM_BLACKWELL) {
        (void)gsp_mmio_gfw_wait(GSP_GFW_WAIT_MS, "tras BAR0");
    }

    /* Y la topología según el chip, que es lo que da las direcciones de las
     * runlists sin inferir índices de la tabla de RM. Va aquí porque sólo necesita
     * BAR0 y porque su volcado sirve de referencia para todo lo que viene. */
    (void)gsp_top_probe();

    (void)nvdisp_engine_init();

    /* Ola 3: ejercita el grafo nvkm real (device+subdev GSP+falcon) con BAR0.
     * Best-effort — la construcción no toca MMIO; el boot HW real llega tras G1. */
    (void)lx_nvkm_build_gsp(bar);

    g_phase = GSP_FW_LOADING;
    /* Solo el juego de blobs de esta familia: cargar los dos duplicaba 60,6 MiB
     * de ucode (en linux-firmware el gsp de gb205 es symlink al de ga102). */
    if (gsp_fw_load_all(gsp_fw_chip_of(gsp_nv_family_of(boot0, gsp_nv_family_device_id()))) != 0) {
        return -1;
    }
    g_phase = GSP_FW_READY;

    if (gsp_fw_stage_all() != 0) {
        lx_printk("nouveau-lx: GEM staging falló\n");
        return -1;
    }
    g_phase = GSP_FW_STAGED;

    /* La imagen GSP-RM y su radix3: las dos familias la necesitan (el FMC de
     * Blackwell y el ACR de Ampere solo arrancan el cargador; quien lee estos
     * 60 MiB es el propio GSP, por DMA, siguiendo la tabla). Todo en memoria:
     * nada de esto escribe un registro. */
    g_phase = GSP_RM_RADIX3;
    if (gsp_rm_prepare(gsp_fw_chip_of(gsp_nv_family_of(boot0, gsp_nv_family_device_id())), &g_rm) == 0) {
        /* El ucode en bruto ya no hace falta: `g_rm.img` tiene la sección que
         * importa, alineada a página. Son 60,6 MiB de heap de vuelta. */
        gsp_fw_release_one(GSP_FW_UCODE);
    } else {
        lx_printk("nouveau-lx: GSP-RM/radix3 no preparada — sigue soft\n");
    }

    /* El ACR de `acr_fw.c` es el de Ampere (ucode ga102 en SEC2). En Blackwell el
     * falcon ni ejecutaba — `mbox0=0xbadf4100` — porque GB20x arranca por GSP-FMC/FSP.
     * Cada familia va por lo suyo. Tras un GSP vivo, RM → VMM → CE → pool. */
    {
        enum nv_family fam = gsp_nv_family_of(boot0, gsp_nv_family_device_id());

        if (fam == NV_FAM_BLACKWELL) {
            if (run_fmc_blackwell() == 0) {
                if (run_gsp_rm_chain() == 0) {
                    gsp_phase_mark_booted();
                    lx_printk("nouveau-lx: GSP booted (hw, GSP-FMC vía FSP, %u MiB VRAM)\n",
                              (unsigned)(g_vram_bytes / (1024ull * 1024ull)));
                    return 0;
                }
            }
        } else if (fam == NV_FAM_AMPERE) {
            if (run_ampere_boot() == 0) {
                return 0;
            }
        } else {
            run_acr_sec2();
        }
    }

    /* Con la tarjeta fuera del bus no hay nada que sondear. */
    if (!gsp_mmio_alive()) {
        g_phase = GSP_GONE;
        lx_printk("nouveau-lx: GPU fuera del bus — sin GSP\n");
        return -1;
    }

    g_phase = GSP_FAILED;
    lx_printk("nouveau-lx: GSP=fallo (phase=%s, %u MiB VRAM)\n",
              lx_nouveau_gsp_status(),
              (unsigned)(g_vram_bytes / (1024ull * 1024ull)));
    return -1;
}

/* Apaga GSP-RM y deja la tarjeta sin DMA (ver gsp_fini.h). Idempotente: una
 * segunda llamada no hace nada y lo dice.
 *
 * `GSP_FINI` NO está en `lx_nouveau_gsp_ready()`: tras esto el GSP no sirve
 * para nada y el cómputo debe irse a la CPU. Es el mismo cuidado que hubo que
 * tener con `set_boot0`, pero al revés — allí una fase buena se pisaba con una
 * peor; aquí hay que asegurarse de que la peor no se lee como buena. */
int lx_nouveau_gsp_fini(void)
{
    int rc;

    if (g_phase == GSP_FINI) {
        lx_printk("nouveau-lx: GSP cierre ya intentado\n");
        return g_fini_result;
    }
    if (!lx_nouveau_gsp_ready()) {
        lx_printk("nouveau-lx: nada que apagar (fase=%s)\n", lx_nouveau_gsp_status());
        return -1;
    }
    /* Exclude new direct DMA before teardown. A poisoned or busy window
     * is not proof of quiescence: do not free any device resources here. */
    unsigned expected = 0;
    if (!__atomic_compare_exchange_n(&g_buf.dma_window_state, &expected, 2, 0,
                                     __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE)) {
        lx_printk("nouveau-lx: fini — DMA window busy or uncertain; teardown refused\n");
        return -1;
    }
    /* Primero el vaspace: mientras RM tenga apuntado nuestro directorio de
     * páginas, esas páginas de sysmem no se pueden soltar. Y tiene que ser
     * antes de `gsp_fini`, que es quien deja a RM sin RPC y a la tarjeta sin
     * DMA — después ya no habría con quién hablar. */
    /* compute → CE → canales → vaspace, antes de soltar RM y el directorio de
     * páginas. El canal de GR0 se suelta tras su objeto de compute y antes del
     * de COPY0, en orden inverso al de creación. */
    gsp_buf_fini(&g_buf);
    gsp_3d_fini(&g_3d);
    gsp_compute_fini(&g_compute);
    gsp_chan_fini(&g_chan_gr);
    gsp_ce_fini(&g_ce);
    gsp_chan_fini(&g_chan);
    gsp_vmm_fini(&g_vmm);
    gsp_dma_free(&g_bounce);
    gsp_dma_free(&g_scratch);

    rc = gsp_fini(&g_rm_obj, &g_cmdq, &g_rpc, g_pdev);
    /* La fase cambia haya salido bien o mal: el bus master está quitado en los
     * dos casos, así que la tarjeta ya no es utilizable de todas formas. */
    g_fini_result = rc;
    g_phase = GSP_FINI;
    return rc;
}

int lx_nouveau_gsp_ready(void)
{
    /* `rm_ready` es MEJOR que `booted` (el GSP arrancado *y* GSP-RM hablando por
     * RPC), pero al añadir la fase se quedó fuera de esta lista y el estado más
     * avanzado se reportaba como "no listo". */
    return g_phase == GSP_BOOTED || g_phase == GSP_RM_READY ||
           g_phase == GSP_RM_OBJECTS || g_phase == GSP_RM_VMM ||
           g_phase == GSP_RM_CHAN || g_phase == GSP_RM_CE ||
           g_phase == GSP_RM_COMPUTE ? 1 : 0;
}

const char *lx_nouveau_gsp_status(void)
{
    switch (g_phase) {
    case GSP_NONE:
        return "none";
    case GSP_BAR0:
        return "bar0";
    case GSP_FW_LOADING:
        return "fw_loading";
    case GSP_FW_READY:
        return "fw_ready";
    case GSP_FW_STAGED:
        return "fw_staged";
    case GSP_RM_RADIX3:
        return "rm_radix3";
    case GSP_WPR_META:
        return "wpr_meta";
    case GSP_LIBOS_ARGS:
        return "libos_args";
    case GSP_COT_READY:
        return "cot_ready";
    case GSP_COT_SENT:
        return "cot_sent";
    case GSP_FMC_PARSE:
        return "fmc_parse";
    case GSP_FMC_READY:
        return "fmc_ready";
    case GSP_ACR_LOAD:
        return "acr_load";
    case GSP_ACR_AHESASC:
        return "acr_ahesasc";
    case GSP_ACR_ASB:
        return "acr_asb";
    case GSP_KICK:
        return "kick";
    case GSP_POLL:
        return "poll";
    case GSP_BOOTED:
        return "booted";
    case GSP_FAILED:
        return "fallo";
    case GSP_RM_READY:
        return "rm_ready";
    case GSP_RM_OBJECTS:
        return "rm_objects";
    case GSP_RM_VMM:
        return "rm_vmm";
    case GSP_RM_CHAN:
        return "rm_chan";
    case GSP_RM_CE:
        return "rm_ce";
    case GSP_RM_COMPUTE:
        return "rm_compute";
    case GSP_BOOTED_SOFT:
        return "booted_soft";
    case GSP_GONE:
        return "gone";
    case GSP_FINI:
        return "fini";
    default:
        return "?";
    }
}

uint64_t lx_nouveau_vram_bytes(void)
{
    return g_vram_bytes;
}

const char *lx_nouveau_gpu_name(void)
{
    if (g_static.ready && g_static.name[0]) {
        return g_static.name;
    }
    return "";
}

uint64_t lx_nouveau_buf_alloc(uint64_t size)
{
    if (!g_buf.ready) {
        return 0;
    }
    return gsp_buf_alloc(&g_buf, size);
}

/* ¿Hay pool de VRAM de verdad? Es distinto de `lx_nouveau_gsp_ready()`, que es
 * cierto ya con el GSP arrancado: el pool lo monta `gsp_buf_init` al final de
 * RM → VMM → canal/CE, que corre tras FMC (Blackwell) y tras booter (Ampere).
 * Si esa cadena no llega, el kernel no debe repartir búferes de su heap
 * haciéndolos pasar por VRAM (era lo que ocurría, y `MATVF` los multiplicaba con
 * su bucle de CPU mientras todo decía «offload»). */
int lx_nouveau_buf_ready(void)
{
    /* Pool montado no basta: si el CE se atascó, `GPU_ALLOC_VRAM` seguiría
     * diciendo que sí y askd subiría el 27B a un canal muerto (parece colgado). */
    if (!g_buf.ready || g_ce.stuck) {
        return 0;
    }
    return 1;
}

int lx_nouveau_buf_upload(uint64_t va, const void *src, uint64_t size)
{
    if (!g_buf.ready) {
        return -1;
    }
    return gsp_buf_upload(&g_buf, va, src, size);
}

int lx_nouveau_buf_upload_at(uint64_t va, uint64_t offset, const void *src,
                             uint64_t size)
{
    if (!g_buf.ready) {
        return -1;
    }
    return gsp_buf_upload_at(&g_buf, va, offset, src, size);
}

int lx_nouveau_buf_upload_rect(uint64_t va, uint64_t offset, unsigned dst_pitch,
                               const void *src, unsigned line_bytes, unsigned lines)
{
    if (!g_buf.ready || g_ce.stuck) {
        return -1;
    }
    return gsp_buf_upload_rect(&g_buf, va, offset, dst_pitch, src, line_bytes, lines);
}

int lx_nouveau_buf_download_rect(uint64_t va, uint64_t offset, unsigned src_pitch,
                                 void *dst, unsigned dst_pitch, unsigned line_bytes,
                                 unsigned lines)
{
    if (!g_buf.ready || g_ce.stuck) {
        return -1;
    }
    return gsp_buf_download_rect(&g_buf, va, offset, src_pitch, dst, dst_pitch,
                                 line_bytes, lines);
}

int lx_nouveau_buf_download_at(uint64_t va, uint64_t offset, void *dst,
                               uint64_t size)
{
    if (!g_buf.ready || g_ce.stuck) {
        return -1;
    }
    return gsp_buf_download_at(&g_buf, va, offset, dst, size);
}

int lx_nouveau_buf_upload_dma(uint64_t va, uint64_t offset, const uint64_t *phys,
                              unsigned npages, unsigned src_off, uint64_t size)
{
    if (!g_buf.ready) {
        return -1;
    }
    return gsp_buf_upload_dma(&g_buf, va, offset, phys, npages, src_off, size);
}

int lx_nouveau_buf_download_dma(uint64_t src_va, uint64_t src_offset,
                                const uint64_t *phys, unsigned npages,
                                unsigned dst_off, uint64_t size)
{
    if (!g_buf.ready || g_ce.stuck) {
        return -1;
    }
    return gsp_buf_download_dma(&g_buf, src_va, src_offset, phys, npages, dst_off,
                                size);
}

int lx_nouveau_buf_free(uint64_t va)
{
    if (!g_buf.ready) {
        return -1;
    }
    return gsp_buf_free(&g_buf, va);
}

uint64_t lx_nouveau_buf_vram_free(void)
{
    if (!g_buf.ready) {
        return 0;
    }
    return gsp_buf_vram_free(&g_buf);
}

uint64_t lx_nouveau_buf_pool_free(void)
{
    if (!g_buf.ready) {
        return 0;
    }
    return gsp_buf_pool_free(&g_buf);
}

unsigned lx_nouveau_buf_pt_free(void)
{
    if (!g_buf.ready) {
        return 0;
    }
    if (g_vmm.pt_nr >= GSP_VMM_MAX_PT) {
        return 0;
    }
    return GSP_VMM_MAX_PT - g_vmm.pt_nr;
}

/* `g_ce_verified` es la puerta: si el CE no demostró en el arranque que mueve
 * bytes por nuestras tablas, lanzar un QMD es tirar trabajo a un canal que no
 * funciona, y eso en esta máquina se paga con un cuelgue sin traza. Sin esa
 * prueba, CPU y a otra cosa. Los dos canales tienen que estar en pie: el de COPY0
 * copia el SASS a VRAM y el de GR0 es el que ejecuta. */
/* Cortacircuitos del camino de GPU.
 *
 * Cada lanzamiento fallido cuesta el timeout del semáforo (2 s). Una inferencia
 * son cientos de matvec, así que un canal de compute roto convertiría "se cae a
 * CPU" en seis minutos de esperas que desde fuera parecen un cuelgue — y en un
 * ciclo de VFIO, que cuesta cerrar la sesión gráfica, eso es el ciclo entero
 * perdido. Tras `G4F_MAX_FALLOS` fallos seguidos se deja de intentar y se dice una
 * vez; un éxito lo reinicia. */
#define G4F_MAX_FALLOS 3
static unsigned g_compute_fallos;
static int g_compute_rendido;
static int g_matvf_fail_logged;

/* Copia de `x` en VRAM para los matvec (ver `x_vram_va` en gsp_compute.h). Se
 * reserva una vez, al primer lanzamiento con el pool ya montado; si no hay
 * sitio, los kernels siguen leyendo `x` del staging de sysmem. */
static void compute_x_vram(void)
{
    static int intentado;

    if (intentado || g_compute.x_vram_va || !g_buf.ready) {
        return;
    }
    intentado = 1;
    g_compute.x_vram_va = gsp_buf_alloc(&g_buf, G6_RES_X_BYTES);
    lx_printk("nouveau-lx: compute — x en VRAM %s (VA 0x%llx, %u KiB)\n",
              g_compute.x_vram_va ? "sí" : "NO: x se lee de sysmem por PCIe",
              (unsigned long long)g_compute.x_vram_va, G6_RES_X_BYTES >> 10);
    /* Una copia de `x` por slot de encolado (G4F_LANZ_VA): un lote no puede
     * compartir la de arriba. 16 × 128 KiB = 2 MiB, una página grande. */
    g_compute.x_vram_lotes = gsp_buf_alloc(&g_buf, G4F_SEM_COUNT * G6_RES_X_BYTES);
    lx_printk("nouveau-lx: compute — memoria propia por lanzamiento encolado %s "
              "(banco 0 + QMD %s, x en VRAM 0x%llx)\n",
              g_compute.lanz_mapped && g_compute.x_vram_lotes ? "sí" :
              "NO: un lote espera cada matvec",
              g_compute.lanz_mapped ? "sí" : "no",
              (unsigned long long)g_compute.x_vram_lotes);

    /* `x` e `y` del matmul de varios vectores (prefill): sin ellos se declina y
     * userspace hace un matvec por token. */
    g_compute.mm_va = gsp_buf_alloc(&g_buf, G6_MM_X_BYTES + G6_MM_Y_BYTES);
    lx_printk("nouveau-lx: compute — matmul MMVQ de varios vectores %s (VA 0x%llx)\n",
              g_compute.mm_va ? "sí" : "NO: un matvec por token",
              (unsigned long long)g_compute.mm_va);

    /* Tablas de los i-quants para `matvec_iq` (iq_tab_nativo.c). Sin ellas
     * `q_kernel` no ofrece esos tipos y van a CPU. */
    if (g_compute.iq_ok) {
        uint64_t va = gsp_buf_alloc(&g_buf, GSP_IQ_TAB_BYTES);

        if (va && gsp_buf_upload(&g_buf, va, gsp_iq_tab, GSP_IQ_TAB_BYTES) == 0) {
            g_compute.iq_tab_va = va;
        } else if (va) {
            gsp_buf_free(&g_buf, va);
        }
        lx_printk("nouveau-lx: compute — tablas de i-quants en VRAM %s (VA 0x%llx)\n",
                  g_compute.iq_tab_va ? "sí" : "NO: i-quants a CPU",
                  (unsigned long long)g_compute.iq_tab_va);
    }
}

static int compute_usable(void)
{
    if (g_compute_rendido || g_ce.stuck) {
        return 0;
    }
    if (!(g_ce_verified && g_compute.ready && g_ce.ready && g_chan.ready &&
          g_chan_gr.ready && g_phase == GSP_RM_COMPUTE)) {
        return 0;
    }
    compute_x_vram();
    return 1;
}

/* Contabilidad del cortacircuitos: `ok` = el dispositivo calculó de verdad. */
static void compute_resultado(int ok)
{
    if (ok) {
        g_compute_fallos = 0;
        return;
    }
    if (++g_compute_fallos >= G4F_MAX_FALLOS) {
        g_compute_rendido = 1;
        lx_printk("nouveau-lx: %u lanzamientos seguidos fallidos — camino de GPU "
                  "desactivado, todo a CPU (reinicia soso para reintentarlo)\n",
                  g_compute_fallos);
    }
}

/* El valor de retorno es "esto lo ha calculado la GPU" (1) o "la CPU" (0), y es
 * el criterio GO de G4. Devolver 1 con el GSP arrancado era una mentira: aquí
 * abajo no hay más que un bucle de CPU, no existe todavía canal ni kernel. Un
 * criterio que se cumple solo porque el GSP arrancó no mide nada — es el mismo
 * error que dio `G3b GO` con la tarjeta fuera del bus. Mientras el cómputo sea
 * de CPU esto devuelve 0; pasará a 1 cuando haya canal y el resultado venga de
 * VRAM. */
int lx_nouveau_submit_saxpy(float a, const float *x, float *y, unsigned n)
{
    unsigned i;

    if (!x || !y || n == 0) {
        return -1;
    }
    if (compute_usable()) {
        int ok = gsp_compute_saxpy(&g_compute, &g_ce, a, x, y, n,
                                   G4D_SCRATCH_VA, g_scratch.va) == 0;
        compute_resultado(ok);
        if (ok) {
            return 1;
        }
    }
    for (i = 0; i < n; i++) {
        y[i] = a * x[i] + y[i];
    }
    return 0;
}

int lx_nouveau_submit_matvec_resident(uint64_t w_va, unsigned rows, unsigned cols,
                                      const float *x, float *y)
{
    if (!x || !y || rows == 0 || cols == 0 || w_va == 0) {
        return -1;
    }
    if (compute_usable() && g_compute.res_mapped && g_buf.ready) {
        int ok = gsp_compute_matvec_resident(&g_compute, &g_ce, w_va, rows, cols,
                                             x, y, G4D_SCRATCH_VA,
                                             g_scratch.va) == 0;
        compute_resultado(ok);
        if (ok) {
            return 1;
        }
    }
    if (!g_matvf_fail_logged) {
        g_matvf_fail_logged = 1;
        lx_printk("nouveau-lx: MATVF falló — usable=%d res_mapped=%d buf=%d "
                  "ce_stuck=%d rendido=%d\n",
                  compute_usable(), g_compute.res_mapped, g_buf.ready,
                  g_ce.stuck, g_compute_rendido);
    }
    return -1;
}

/* G7: igual, con la matriz cuantizada sin expandir. **No hay fallback de CPU aquí**
 * y es deliberado: sin BAR1 el kernel no puede leer esa VRAM, y userspace tiene su
 * matvec fusionado con AVX2 sobre el shard ya mapeado, que es mejor que cualquier
 * bucle escalar de aquí. El -1 significa «hazlo tú». */
int lx_nouveau_submit_matvec_q_resident(uint64_t w_va, unsigned dtype,
                                        unsigned rows, unsigned cols,
                                        const float *x, float *y)
{
    if (!x || !y || rows == 0 || cols == 0 || w_va == 0) {
        return -1;
    }
    if (compute_usable() && g_compute.res_mapped && g_buf.ready) {
        int ok = gsp_compute_matvec_q_resident(&g_compute, &g_ce, w_va, dtype, rows,
                                               cols, x, y, G4D_SCRATCH_VA,
                                               g_scratch.va, 4096u) == 0;
        compute_resultado(ok);
        if (ok) {
            return 1;
        }
    }
    return -1;
}

/* Varios matvec con la misma `x` (decode). `w_va`, `dtypes` y `rows` son `n`
 * entradas; `y` recibe las salidas seguidas. -1 = «hazlo tú». */
int lx_nouveau_submit_matvec_multi(const uint64_t *w_va, const unsigned *dtypes,
                                   const unsigned *rows, unsigned n, unsigned cols,
                                   const float *x, float *y)
{
    struct gsp_mv_op ops[G4F_SEM_COUNT];
    unsigned i;

    if (!w_va || !dtypes || !rows || !x || !y || n == 0 || n > G4F_SEM_COUNT || cols == 0) {
        return -1;
    }
    for (i = 0; i < n; i++) {
        ops[i].w_va = w_va[i];
        ops[i].dtype = dtypes[i];
        ops[i].rows = rows[i];
    }
    if (compute_usable() && g_compute.res_mapped && g_buf.ready) {
        int ok = gsp_compute_matvec_multi(&g_compute, &g_ce, ops, n, cols, x, y,
                                          G4D_SCRATCH_VA, g_scratch.va, 4096u) == 0;
        compute_resultado(ok);
        if (ok) {
            return 1;
        }
    }
    return -1;
}

/* Un paso de la recurrencia GDN con el estado residente en `estado_va` (búfer del pool).
 * Como el matvec: -1 = «hazlo tú». */
int lx_nouveau_submit_gdn_paso(uint64_t estado_va, const float *entrada, unsigned n_k,
                               unsigned n_v, unsigned d, float *salida)
{
    if (!entrada || !salida || estado_va == 0 || n_k == 0 || n_v == 0 || d == 0) {
        return -1;
    }
    if (compute_usable() && g_compute.res_mapped && g_buf.ready) {
        int ok = gsp_compute_gdn_paso(&g_compute, &g_ce, estado_va, entrada, n_k, n_v, d,
                                      salida, G4D_SCRATCH_VA, g_scratch.va) == 0;
        compute_resultado(ok);
        if (ok) {
            return 1;
        }
    }
    return -1;
}

/* Grafo de decode (ver «grafo» en gsp_compute.c), por operación:
 *   0 empezar · 1 kernel (a = id, b/c = rejilla, params) · 2 matvec (a = dtype; params =
 *   w, x, y, filas, columnas) · 3 cerrar · 4 lanzar (a = bytes de entrada, b/c = desde
 *   dónde y cuántos se leen) · 5 ventana de E/S (*out = puntero de CPU; devuelve bytes).
 * -1 = no se pudo (el grafo queda a medias y hay que empezarlo otra vez). Al lanzar,
 * 1 = calculado en la GPU. */
int lx_nouveau_submit_grafo(unsigned op, unsigned a, unsigned b, unsigned c,
                            const uint64_t *params, unsigned np, uint64_t *out)
{
    int r = -1;

    if (!compute_usable() || !g_buf.ready) {
        return -1;
    }
    switch (op) {
    case 0:
        /* Las áreas de lanzamiento del grafo en VRAM, una vez por arranque; sin sitio,
         * la GPU las lee de sysmem como antes. */
        {
            static int intentado;

            if (!intentado) {
                intentado = 1;
                g_compute.grafo_vram_va = gsp_buf_alloc(&g_buf, G4F_GRAFO_PB_OFF);
                lx_printk("nouveau-lx: compute — QMD y bancos 0 del grafo en VRAM %s (VA 0x%llx)\n",
                          g_compute.grafo_vram_va ? "sí" : "NO: se leen de sysmem",
                          (unsigned long long)g_compute.grafo_vram_va);
            }
        }
        r = gsp_compute_grafo_empezar(&g_compute, &g_ce, G4D_SCRATCH_VA, g_scratch.va);
        break;
    case 1:
        r = gsp_compute_grafo_kernel(&g_compute, a, b, c, params, np);
        break;
    case 2:
        if (np == 6u && params && params[3] <= 0xffffffffull && params[4] <= 0xffffffffull &&
            params[5] <= 0xffffffffull && (a >> 8) == 2u) {
            /* MMQ: `x` cuantizada de `params[5]` tokens. */
            r = gsp_compute_grafo_mmq(&g_compute, a & 0xffu, params[0], params[1], params[2],
                                      (unsigned)params[3], (unsigned)params[4],
                                      (unsigned)params[5]);
            break;
        }
        if (np != 5u || !params || params[3] > 0xffffffffull || params[4] > 0xffffffffull) {
            return -1;
        }
        /* `a`: dtype en los bits 0..7; el bit 8 dice que `x` llega ya cuantizada. */
        r = gsp_compute_grafo_matvec(&g_compute, a & 0xffu, (a >> 8) & 1u, params[0],
                                     params[1], params[2],
                                     (unsigned)params[3], (unsigned)params[4]);
        break;
    case 3:
        r = gsp_compute_grafo_cerrar(&g_compute);
        break;
    case 4:
        r = gsp_compute_grafo_lanzar(&g_compute, a, b, c);
        compute_resultado(r == 0);
        return r == 0 ? 1 : -1;
    case 5:
        if (!out || !gsp_compute_grafo_io(&g_compute)) {
            return -1;
        }
        *out = (uint64_t)(uintptr_t)gsp_compute_grafo_io(&g_compute);
        return (int)G4F_GRAFO_IO_SIZE;
    default:
        return -1;
    }
    return r == 0 ? 0 : -1;
}

/* VA de GPU de la ventana de E/S del grafo (para los parámetros que apuntan a ella). */
uint64_t lx_nouveau_grafo_io_va(void)
{
    return gsp_compute_grafo_io_va();
}

/* Matmul cuantizado de varios vectores (prefill). Como el matvec: -1 = «hazlo tú». */
int lx_nouveau_submit_matmul_q_resident(uint64_t w_va, unsigned dtype, unsigned rows,
                                        unsigned cols, unsigned n, const float *x,
                                        float *y)
{
    if (!x || !y || rows == 0 || cols == 0 || n == 0 || w_va == 0) {
        return -1;
    }
    if (compute_usable() && g_compute.res_mapped && g_buf.ready) {
        int ok = gsp_compute_matmul_q_resident(&g_compute, &g_ce, w_va, dtype, rows,
                                               cols, n, x, y, G4D_SCRATCH_VA,
                                               g_scratch.va, 4096u) == 0;
        compute_resultado(ok);
        if (ok) {
            return 1;
        }
    }
    return -1;
}

/* G5. Misma regla que saxpy: el 1 es "lo calculó la GPU" y sólo se devuelve con
 * el semáforo de cada tanda señalizado y el vector releído de la memoria que
 * escribió la GPU. El fallback de CPU está aquí abajo y no es un plan B teórico:
 * es el camino normal mientras `compute_usable()` no se cumpla, y `soso-llm`
 * distingue los dos por este valor de retorno (`on_gpu`), no por adivinarlo. */
int lx_nouveau_submit_matvec_f32(const float *w, unsigned rows, unsigned cols,
                                 const float *x, float *y)
{
    unsigned r, c;

    if (!w || !x || !y || rows == 0 || cols == 0) {
        return -1;
    }
    if (compute_usable()) {
        int ok = gsp_compute_matvec_f32(&g_compute, &g_ce, w, rows, cols, x, y,
                                       G4D_SCRATCH_VA, g_scratch.va) == 0;
        compute_resultado(ok);
        if (ok) {
            return 1;
        }
        /* La GPU no lo hizo. `y` puede tener tandas escritas a medias, así que el
         * bucle de abajo lo recalcula ENTERO: quedarse con lo que sobrevivió
         * sería mezclar dos resultados y no poder distinguirlos después. */
    }
    for (r = 0; r < rows; r++) {
        float sum = 0.0f;
        for (c = 0; c < cols; c++) {
            sum += w[(unsigned long)r * cols + c] * x[c];
        }
        y[r] = sum;
    }
    return 0;
}

int lx_nouveau_submit_matmul_resident(uint64_t w_va, unsigned rows, unsigned cols,
                                      unsigned n, const float *x, float *y)
{
    if (!x || !y || rows == 0 || cols == 0 || n == 0 || w_va == 0) {
        return -1;
    }
    if (compute_usable() && g_compute.res_mapped && g_buf.ready) {
        int ok = gsp_compute_matmul_resident(&g_compute, &g_ce, w_va, rows, cols,
                                             n, x, y, G4D_SCRATCH_VA,
                                             g_scratch.va) == 0;
        compute_resultado(ok);
        if (ok) {
            return 1;
        }
    }
    return -1;
}

int lx_nouveau_submit_gprim(uint64_t rt_va, unsigned pitch_px, unsigned w, unsigned h,
                            unsigned fmt, const void *prims, unsigned nprims,
                            const void *psf, unsigned psf_len, const void *cells,
                            unsigned ncells)
{
    if (!prims || nprims == 0 || rt_va == 0 || w == 0 || h == 0) {
        return -1;
    }
    if (compute_usable() && g_compute.res_mapped && g_compute.gprim_ok && g_buf.ready) {
        int ok = gsp_compute_gprim(&g_compute, &g_ce, rt_va, pitch_px, w, h, fmt,
                                   prims, nprims, psf, psf_len, cells, ncells,
                                   G4D_SCRATCH_VA, g_scratch.va) == 0;
        compute_resultado(ok);
        if (ok) {
            return 1;
        }
    }
    return -1;
}

int lx_nouveau_submit_softmax_rows(float *x, unsigned rows, unsigned cols)
{
    if (!x || rows == 0 || cols == 0) {
        return -1;
    }
    if (compute_usable() && g_compute.res_mapped) {
        int ok = gsp_compute_softmax_rows(&g_compute, &g_ce, x, rows, cols,
                                          G4D_SCRATCH_VA, g_scratch.va) == 0;
        compute_resultado(ok);
        if (ok) {
            return 1;
        }
    }
    return -1;
}

int lx_nouveau_submit_layernorm_rows(float *x, const float *weight,
                                     const float *bias, unsigned rows,
                                     unsigned cols, float eps)
{
    if (!x || !weight || !bias || rows == 0 || cols == 0) {
        return -1;
    }
    if (compute_usable() && g_compute.res_mapped) {
        int ok = gsp_compute_layernorm_rows(&g_compute, &g_ce, x, weight, bias,
                                              rows, cols, eps, G4D_SCRATCH_VA,
                                              g_scratch.va) == 0;
        compute_resultado(ok);
        if (ok) {
            return 1;
        }
    }
    return -1;
}

int lx_nouveau_compute_wait_fence(unsigned sem_slot)
{
    if (!compute_usable()) {
        return -1;
    }
    return gsp_compute_wait_fence(&g_compute, sem_slot);
}

static int threed_usable(void)
{
    return g_3d_ready && g_3d.ready && compute_usable();
}

int lx_nouveau_3d_ready(void)
{
    return threed_usable();
}

/* ¿`MATVQ` con i-quants y Q5_K va a la GPU? Hace falta el kernel (`iq_ok`) y las
 * tablas en VRAM, que se suben en `compute_usable` con el pool ya montado. */
int lx_nouveau_iq_ready(void)
{
    return compute_usable() && g_compute.iq_ok && g_compute.iq_tab_va != 0;
}

/* La autoprueba H1 corre con el primer clear que se pide, no en el arranque
 * (ver `run_compute_stage`). Si falla, el 3D se apaga: otro CLEAR_SURFACE roto
 * volvería a parar GR, y con él el compute del mismo canal. */
static int g_3d_probado; /* 0 sin probar, 1 bien, -1 falló */

static int threed_probar_una_vez(void)
{
    if (g_3d_probado == 0) {
        if (gsp_3d_h1_selftest() == 0) {
            g_3d_probado = 1;
            lx_printk("nouveau-lx: 3D clear verificado (H1 GO)\n");
        } else {
            g_3d_probado = -1;
            g_3d_ready = 0;
            lx_printk("nouveau-lx: 3D clear falló en autoprueba — 3D desactivado "
                      "(si GR quedó parado, el compute del mismo canal también)\n");
        }
    }
    return g_3d_probado > 0 ? 0 : -1;
}

int lx_nouveau_3d_clear(uint64_t rt_va, unsigned width, unsigned height,
                        unsigned pitch, uint32_t rgba)
{
    if (!threed_usable() || !rt_va || !width || !height || !pitch) {
        return -1;
    }
    if (threed_probar_una_vez() != 0) {
        return -1;
    }
    if (gsp_3d_clear(&g_3d, rt_va, width, height, pitch, rgba) != 0) {
        /* Un CLEAR_SURFACE que no señaliza deja GR parado: repetirlo costaría
         * 5 s por llamada. En la ROG (GA104, 0.3.84) pasaba con 1920x1080
         * tras una autoprueba de 64x64 buena. */
        g_3d_ready = 0;
        g_3d_probado = -1;
        lx_printk("nouveau-lx: 3D clear %ux%u sin señalizar — 3D desactivado\n",
                  width, height);
        return -1;
    }
    return 1;
}

/* Borrado del render target del compositor con el CE (REMAP + CONST_A), sin
 * tocar el motor 3D. */
int lx_nouveau_rt_fill(uint64_t rt_va, unsigned width, unsigned height,
                       unsigned pitch, uint32_t rgba)
{
    static int avisos;

    if (!g_ce.ready || !g_ce_verified || !rt_va || !width || !height || !pitch ||
        width > 0xffffu || height > 0xffffu || width * 4u > pitch) {
        if (avisos++ < 8) {
            lx_printk("nouveau-lx: relleno CE rechazado (ce=%d verif=%d stuck=%d rt=0x%llx %ux%u pitch=%u)\n",
                      g_ce.ready, g_ce_verified, g_ce.stuck,
                      (unsigned long long)rt_va, width, height, pitch);
        }
        return -1;
    }
    if (gsp_ce_fill_sync(&g_ce, rt_va, pitch, width * 4u, height, rgba,
                         GSP_CE_WAIT_MS) != 0) {
        if (avisos++ < 8) {
            lx_printk("nouveau-lx: relleno CE falló (stuck=%d rt=0x%llx %ux%u pitch=%u)\n",
                      g_ce.stuck, (unsigned long long)rt_va, width, height, pitch);
        }
        return -1;
    }
    return 1;
}

int lx_nouveau_3d_blit_tex(uint64_t rt_va, unsigned rt_pitch, unsigned dx,
                           unsigned dy, uint64_t tex_va, unsigned tex_pitch,
                           unsigned width, unsigned height)
{
    uint64_t dst;
    uint32_t line_bytes;

    if (!threed_usable() || !g_ce.ready || !rt_va || !tex_va || !width ||
        !height || !rt_pitch || !tex_pitch) {
        return -1;
    }
    if (width > 0xffffu || height > 0xffffu) {
        return -1;
    }
    line_bytes = width * 4u;
    if (line_bytes > rt_pitch || line_bytes > tex_pitch) {
        return -1;
    }
    if ((uint64_t)dy * rt_pitch + (uint64_t)dx * 4u + (uint64_t)height * rt_pitch >
        (uint64_t)1 << 40) {
        return -1;
    }
    dst = rt_va + (uint64_t)dy * rt_pitch + (uint64_t)dx * 4u;
    if (gsp_ce_blit_sync(&g_ce, dst, rt_pitch, tex_va, tex_pitch, line_bytes,
                         height, GSP_CE_WAIT_MS) != 0) {
        return -1;
    }
    return 1;
}

void lx_nouveau_compute_batch_begin(void)
{
    if (g_compute.ready && g_compute.chan) {
        gsp_chan_batch_begin(g_compute.chan);
    }
}

void lx_nouveau_compute_batch_end(void)
{
    if (g_compute.ready && g_compute.chan) {
        gsp_chan_batch_end(g_compute.chan);
    }
}

int lx_nouveau_compute_rmsnorm_rows(float *x, const float *weight,
                                    unsigned rows, unsigned cols, float eps)
{
    (void)x;
    (void)weight;
    (void)rows;
    (void)cols;
    (void)eps;
    /* SASS `rmsnorm_rows` pendiente de `l6-g4f-build-sass.sh`; el kernel hace RMSNorm en CPU. */
    return -1;
}

int lx_nouveau_enqueue_matvec_resident(uint64_t w_va, unsigned rows, unsigned cols,
                                       const float *x, uint64_t y_va,
                                       unsigned sem_slot)
{
    if (!compute_usable() || !g_compute.res_mapped || !g_buf.ready) {
        return -1;
    }
    if (gsp_compute_matvec_resident_enqueue(&g_compute, &g_ce, w_va, rows, cols,
                                            x, y_va, sem_slot, G4D_SCRATCH_VA,
                                            g_scratch.va) != 0) {
        return -1;
    }
    return 0;
}

int lx_nouveau_enqueue_matvec_q_resident(uint64_t w_va, unsigned dtype,
                                         unsigned rows, unsigned cols,
                                         const float *x, uint64_t y_va,
                                         unsigned sem_slot)
{
    if (!compute_usable() || !g_compute.res_mapped || !g_buf.ready) {
        return -1;
    }
    if (gsp_compute_matvec_q_resident_enqueue(&g_compute, &g_ce, w_va, dtype, rows,
                                              cols, x, y_va, sem_slot,
                                              G4D_SCRATCH_VA, g_scratch.va,
                                              4096u) != 0) {
        return -1;
    }
    return 0;
}

int gsp_vram_blit_pitch(uint64_t dst_va, uint32_t dst_pitch, uint64_t src_va,
                        uint32_t src_pitch, uint32_t line_bytes, uint32_t lines)
{
    if (!g_ce_verified || !g_ce.ready || g_ce.stuck) {
        return -1;
    }
    if (dst_va == 0 || src_va == 0 || !dst_pitch || !src_pitch || !line_bytes ||
        !lines) {
        return -1;
    }
    return gsp_ce_blit_sync(&g_ce, dst_va, dst_pitch, src_va, src_pitch,
                            line_bytes, lines, GSP_CE_WAIT_MS);
}
