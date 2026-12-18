/* G6: reparto de buffers de usuario en VRAM. Ver gsp_buf.h. */
#include "gsp_buf.h"

void *memcpy(void *dst, const void *src, unsigned long n);
void *memset(void *dst, int c, unsigned long n);

#define VRAM_PAGE 4096ull

static struct gsp_buf_slot g_slots[G6_MAX_SLOTS];

struct g6_va_hole {
    uint64_t va;
    uint64_t size;
};

static struct g6_va_hole g_va_holes[G6_MAX_SLOTS];
static unsigned g_va_hole_nr;
static unsigned g_g6_warn_map_fail;

static struct gsp_buf_slot *slot_find_va(uint64_t va)
{
    unsigned i;

    for (i = 0; i < G6_MAX_SLOTS; i++) {
        if (g_slots[i].in_use && g_slots[i].va == va) {
            return &g_slots[i];
        }
    }
    return NULL;
}

static struct gsp_buf_slot *slot_alloc_entry(void)
{
    unsigned i;

    for (i = 0; i < G6_MAX_SLOTS; i++) {
        if (!g_slots[i].in_use && g_slots[i].va == 0) {
            return &g_slots[i];
        }
    }
    /* Reutilizar una entrada liberada (va != 0). */
    for (i = 0; i < G6_MAX_SLOTS; i++) {
        if (!g_slots[i].in_use) {
            return &g_slots[i];
        }
    }
    return NULL;
}

static uint64_t align_up(uint64_t v, uint64_t a)
{
    return (v + a - 1ull) & ~(a - 1ull);
}

static void va_hole_insert(uint64_t va, uint64_t size)
{
    unsigned i, j;

    if (va == 0 || size == 0) {
        return;
    }
    for (i = 0; i < g_va_hole_nr; i++) {
        if (g_va_holes[i].va + g_va_holes[i].size == va) {
            g_va_holes[i].size += size;
            goto coalesce;
        }
        if (va + size == g_va_holes[i].va) {
            g_va_holes[i].va = va;
            g_va_holes[i].size += size;
            goto coalesce;
        }
    }
    if (g_va_hole_nr >= G6_MAX_SLOTS) {
        return;
    }
    g_va_holes[g_va_hole_nr].va = va;
    g_va_holes[g_va_hole_nr].size = size;
    g_va_hole_nr++;
coalesce:
    for (;;) {
        int merged = 0;
        for (i = 0; i < g_va_hole_nr; i++) {
            for (j = i + 1; j < g_va_hole_nr; j++) {
                if (g_va_holes[i].va + g_va_holes[i].size == g_va_holes[j].va) {
                    g_va_holes[i].size += g_va_holes[j].size;
                    g_va_holes[j] = g_va_holes[g_va_hole_nr - 1];
                    g_va_hole_nr--;
                    merged = 1;
                    break;
                }
                if (g_va_holes[j].va + g_va_holes[j].size == g_va_holes[i].va) {
                    g_va_holes[i].va = g_va_holes[j].va;
                    g_va_holes[i].size += g_va_holes[j].size;
                    g_va_holes[j] = g_va_holes[g_va_hole_nr - 1];
                    g_va_hole_nr--;
                    merged = 1;
                    break;
                }
            }
            if (merged) {
                break;
            }
        }
        if (!merged) {
            break;
        }
    }
}

/* Un hueco de [lo, hi) donde quepan `need` bytes alineados. Antes había un
 * suelo en `va_next` —la marca más alta repartida— y todo hueco liberado queda
 * por debajo de ella por definición: ninguno se reutilizaba, y el segundo
 * modelo de un mismo arranque se encontraba la ventana agotada aunque el
 * primero lo hubiera liberado todo. `lo`/`hi` separan la banda de pesos (PTE
 * de 2 MiB) de la de tensores pequeños (PTE de 4 KiB), que no se mezclan. */
static uint64_t va_hole_take(uint64_t need, uint64_t align, uint64_t lo, uint64_t hi)
{
    unsigned i, best = G6_MAX_SLOTS;
    uint64_t best_waste = ~0ull;

    for (i = 0; i < g_va_hole_nr; i++) {
        uint64_t at = align_up(g_va_holes[i].va, align);
        uint64_t waste;

        if (at < lo || at >= hi || need > hi - at) {
            continue;
        }
        if (at >= g_va_holes[i].va + g_va_holes[i].size ||
            need > g_va_holes[i].va + g_va_holes[i].size - at) {
            continue;
        }
        waste = (at - g_va_holes[i].va) + (g_va_holes[i].size - need - (at - g_va_holes[i].va));
        if (waste < best_waste) {
            best_waste = waste;
            best = i;
        }
    }
    if (best >= g_va_hole_nr) {
        return 0;
    }

    {
        struct g6_va_hole *h = &g_va_holes[best];
        uint64_t at = align_up(h->va, align);
        uint64_t tail_off = at + need - h->va;
        uint64_t tail_sz = h->size - tail_off;

        if (at > h->va) {
            va_hole_insert(h->va, at - h->va);
        }
        if (tail_sz > 0) {
            va_hole_insert(at + need, tail_sz);
        }
        *h = g_va_holes[--g_va_hole_nr];
        return at;
    }
}

int gsp_buf_init(struct gsp_buf *b, struct gsp_vram *vram, struct gsp_vmm *vmm,
                 struct gsp_ce *ce, uint64_t scratch_va, void *scratch_cpu,
                 unsigned scratch_bytes)
{
    if (!b || !vram || !vmm || !ce || !scratch_cpu || scratch_bytes == 0) {
        return -1;
    }
    memset(b, 0, sizeof(*b));
    b->vram = vram;
    b->vmm = vmm;
    b->ce = ce;
    b->scratch_va = scratch_va;
    b->scratch_cpu = scratch_cpu;
    b->scratch_bytes = scratch_bytes;
    b->va_next = G6_VA_BASE;
    b->va_small_next = G6_SMALL_VA_BASE;
    g_va_hole_nr = 0;
    b->ready = 1;
    return 0;
}

/* Margen de tablas de nivel alto: una ventana nueva puede necesitar además de la
 * hoja alguna tabla intermedia. Cuatro cubre bajar los cinco niveles de sobra. */
#define G6_PT_MARGEN 4u

uint64_t gsp_buf_vram_free(const struct gsp_buf *b)
{
    uint64_t pool, ventana, tablas;
    unsigned libres;

    if (!b || !b->vram || !b->vram->ready) {
        return 0;
    }
    pool = b->vram->total - b->vram->used;

    /* MENTÍA, y caro: esto devolvía sólo el pool —11 902 MiB en la GB205— cuando
     * lo que muerde antes es la ventana de VA de G6 (256 MiB) y, antes todavía, el
     * presupuesto de tablas de página: con PTEs de 4 KiB cada hoja cubre 2 MiB y
     * `GSP_VMM_MAX_PT` son 96, de las que el bring-up y la promoción del grctx ya
     * gastan ~42. El techo real son ~108 MiB. Con planos f32 eso son DOS tensores:
     * `soso-llm` creía tener 11,9 GiB, no desalojaba nada, y a partir del tercer
     * peso `GPU_ALLOC_VRAM` fallaba y las 21 capas restantes se iban a CPU
     * contadas como «sin sitio» — indistinguible de un offload híbrido legítimo. */
    ventana = b->va_next < G6_WEIGHT_VA_LIMIT ? G6_WEIGHT_VA_LIMIT - b->va_next : 0ull;
    if (b->va_small_next < G6_VA_LIMIT) {
        uint64_t small = G6_VA_LIMIT - b->va_small_next;

        ventana += small;
    }

    libres = b->vmm && b->vmm->pt_nr < GSP_VMM_MAX_PT
                 ? GSP_VMM_MAX_PT - b->vmm->pt_nr
                 : 0u;
    libres = libres > G6_PT_MARGEN ? libres - G6_PT_MARGEN : 0u;
    /* Con páginas de 2 MiB una tabla de PD0 cubre 512 MiB, no 2 MiB: por eso las
     * tablas dejan de ser el límite que muerde y pasa a mandar la ventana de VA. Se
     * sigue contando porque los slots pequeños (`< G6_BIG_MIN`) sí gastan hojas. */
    tablas = (uint64_t)libres * (512ull * 1024ull * 1024ull);

    if (ventana < pool) {
        pool = ventana;
    }
    if (tablas < pool) {
        pool = tablas;
    }
    return pool;
}

uint64_t gsp_buf_pool_free(const struct gsp_buf *b)
{
    if (!b || !b->vram || !b->vram->ready) {
        return 0;
    }
    return b->vram->total - b->vram->used;
}

uint64_t gsp_buf_alloc(struct gsp_buf *b, uint64_t size)
{
    struct gsp_buf_slot *s;
    uint64_t phys, va, need;
    int big;

    if (!b || !b->ready || size == 0) {
        return 0;
    }
    /* Los slots grandes se alinean y redondean a 2 MiB para poder mapearse con un
     * PTE por cada 2 MiB en vez de una tabla hoja por cada 2 MiB. Es lo que sube el
     * techo de residencia de ~108 MiB a la ventana entera. */
    big = size >= G6_BIG_MIN;
    need = align_up(size, big ? G6_BIG_MIN : VRAM_PAGE);

    s = slot_alloc_entry();
    if (!s) {
        lx_printk("nouveau-lx: G6 — sin entradas de slot (%u)\n", G6_MAX_SLOTS);
        return 0;
    }

    phys = gsp_vram_alloc(b->vram, need, big ? G6_BIG_MIN : VRAM_PAGE);
    if (!phys) {
        return 0;
    }

    if (big) {
        va = va_hole_take(need, G6_BIG_MIN, G6_VA_BASE, G6_WEIGHT_VA_LIMIT);
        if (!va) {
            va = align_up(b->va_next, G6_BIG_MIN);
        }
        if (va >= G6_WEIGHT_VA_LIMIT || need > G6_WEIGHT_VA_LIMIT - va) {
            lx_printk("nouveau-lx: G6 — ventana de VA agotada (pesos grandes)\n");
            gsp_vram_return(b->vram, phys, need);
            return 0;
        }
    } else {
        va = va_hole_take(need, VRAM_PAGE, G6_SMALL_VA_BASE, G6_VA_LIMIT);
        if (!va) {
            va = align_up(b->va_small_next, VRAM_PAGE);
        }
        if (va >= G6_VA_LIMIT || need > G6_VA_LIMIT - va) {
            lx_printk("nouveau-lx: G6 — ventana de VA agotada (tensores pequeños)\n");
            gsp_vram_return(b->vram, phys, need);
            return 0;
        }
    }

    if ((big ? gsp_vmm_map_big(b->vmm, va, phys, need, GSP_VMM_VRAM)
             : gsp_vmm_map(b->vmm, va, phys, need, GSP_VMM_VRAM)) != 0) {
        if (!g_g6_warn_map_fail) {
            g_g6_warn_map_fail = 1;
            lx_printk("nouveau-lx: G6 — fallo al mapear VRAM en VA 0x%llx\n",
                      (unsigned long long)va);
        }
        gsp_vram_return(b->vram, phys, need);
        return 0;
    }

    if (big) {
        if (va + need > b->va_next) {
            b->va_next = va + need;
        }
    } else if (va + need > b->va_small_next) {
        b->va_small_next = va + need;
    }

    s->va = va;
    s->phys = phys;
    s->size = need;
    s->in_use = 1;
    return va;
}

int gsp_buf_upload(struct gsp_buf *b, uint64_t va, const void *src, uint64_t size)
{
    return gsp_buf_upload_at(b, va, 0, src, size);
}

int gsp_buf_upload_at(struct gsp_buf *b, uint64_t va, uint64_t offset,
                      const void *src, uint64_t size)
{
    const unsigned char *p;
    uint64_t off, chunk;
    struct gsp_buf_slot *s;

    if (!b || !b->ready || !src || size == 0) {
        return -1;
    }
    s = slot_find_va(va);
    if (!s) {
        return -1;
    }
    /* Que el trozo quepa lo comprueba el dueño del slot, no el llamante: escribir
     * más allá de `size` pisa el tensor de al lado en la misma VRAM y el síntoma
     * aparecería capas más tarde, en otro peso. */
    if (offset > s->size || size > s->size - offset) {
        lx_printk("nouveau-lx: G6 — subida fuera del búfer (off=%llu size=%llu de %llu)\n",
                  (unsigned long long)offset, (unsigned long long)size,
                  (unsigned long long)s->size);
        return -1;
    }
    /* Un offset a mitad de página convertiría cada tramo en una copia sin alinear
     * por un camino que no ha visto silicio (ver el redondeo de abajo). */
    if (offset & (VRAM_PAGE - 1ull)) {
        lx_printk("nouveau-lx: G6 — offset de subida sin alinear (%llu)\n",
                  (unsigned long long)offset);
        return -1;
    }
    va += offset;

    p = (const unsigned char *)src;
    for (off = 0; off < size; off += chunk) {
        chunk = size - off;
        if (chunk > b->scratch_bytes) {
            chunk = b->scratch_bytes;
        }
        /* Cada tramo o es múltiplo de página (copia multilínea, la de upstream)
         * o es el rabo final de menos de una página (una línea, que es lo único
         * que estaba probado antes). Sin este redondeo un tramo de, digamos,
         * 1 MiB + 300 B saldría por el camino de una línea de más de 4 KiB, que
         * no ha visto silicio. */
        if (chunk > VRAM_PAGE) {
            chunk &= ~(VRAM_PAGE - 1ull);
        }
        memcpy(b->scratch_cpu, p + off, (unsigned long)chunk);
        /* El rebote es memoria cacheada: sin bajar las líneas a RAM, una lectura
         * no-snoop del CE se llevaría lo que hubiera antes. `mfence` ordena pero
         * no vacía. Con el rebote UC de antes esto no hacía falta, y por eso es
         * fácil olvidarlo al agrandarlo. */
        lx_dma_flush_range(b->scratch_cpu, (unsigned long)chunk);
        __asm__ __volatile__("mfence" ::: "memory");
        if (gsp_ce_copy_sync(b->ce, va + off, b->scratch_va, (uint32_t)chunk,
                             GSP_CE_WAIT_MS) != 0) {
            /* Una sola línea: si el CE quedó stuck, los reintentos son silenciosos. */
            if (!b->ce->stuck) {
                lx_printk("nouveau-lx: G6 — subida CE falló en offset %llu\n",
                          (unsigned long long)off);
            }
            return -1;
        }
    }
    return 0;
}

int gsp_buf_upload_rect(struct gsp_buf *b, uint64_t va, uint64_t offset,
                        uint32_t dst_pitch, const void *src, uint32_t line_bytes,
                        uint32_t lines)
{
    const unsigned char *p = (const unsigned char *)src;
    struct gsp_buf_slot *s;
    uint64_t fin;
    uint32_t hechas = 0;
    uint32_t por_tramo;

    if (!b || !b->ready || !b->ce || !src || !line_bytes || !lines || !dst_pitch ||
        line_bytes > dst_pitch || line_bytes > b->scratch_bytes) {
        return -1;
    }
    s = slot_find_va(va);
    if (!s) {
        return -1;
    }
    fin = offset + (uint64_t)(lines - 1u) * dst_pitch + line_bytes;
    if (offset > s->size || fin > s->size) {
        lx_printk("nouveau-lx: G6 — rectángulo fuera del búfer (off=%llu fin=%llu de %llu)\n",
                  (unsigned long long)offset, (unsigned long long)fin,
                  (unsigned long long)s->size);
        return -1;
    }
    por_tramo = (uint32_t)(b->scratch_bytes / line_bytes);
    while (hechas < lines) {
        uint32_t n = lines - hechas;
        uint64_t bytes;

        if (n > por_tramo) {
            n = por_tramo;
        }
        bytes = (uint64_t)n * line_bytes;
        memcpy(b->scratch_cpu, p + (uint64_t)hechas * line_bytes, (unsigned long)bytes);
        /* Rebote cacheado: ver `gsp_buf_upload_at`. */
        lx_dma_flush_range(b->scratch_cpu, (unsigned long)bytes);
        __asm__ __volatile__("mfence" ::: "memory");
        if (gsp_ce_blit_sync(b->ce, va + offset + (uint64_t)hechas * dst_pitch, dst_pitch,
                             b->scratch_va, line_bytes, line_bytes, n,
                             GSP_CE_WAIT_MS) != 0) {
            if (!b->ce->stuck) {
                lx_printk("nouveau-lx: G6 — subida de rectángulo falló en la fila %u\n",
                          hechas);
            }
            return -1;
        }
        hechas += n;
    }
    return 0;
}

int gsp_buf_download_rect(struct gsp_buf *b, uint64_t va, uint64_t offset,
                          uint32_t src_pitch, void *dst, uint32_t dst_pitch,
                          uint32_t line_bytes, uint32_t lines)
{
    unsigned char *p = (unsigned char *)dst;
    struct gsp_buf_slot *s;
    uint64_t fin;
    uint32_t hechas = 0;
    uint32_t por_tramo;

    if (!b || !b->ready || !b->ce || !dst || !line_bytes || !lines || !src_pitch ||
        !dst_pitch || line_bytes > src_pitch || line_bytes > dst_pitch ||
        line_bytes > b->scratch_bytes) {
        return -1;
    }
    s = slot_find_va(va);
    if (!s) {
        return -1;
    }
    fin = offset + (uint64_t)(lines - 1u) * src_pitch + line_bytes;
    if (offset > s->size || fin > s->size) {
        lx_printk("nouveau-lx: G6 — bajada de rectángulo fuera del búfer (off=%llu fin=%llu de %llu)\n",
                  (unsigned long long)offset, (unsigned long long)fin,
                  (unsigned long long)s->size);
        return -1;
    }
    por_tramo = (uint32_t)(b->scratch_bytes / line_bytes);
    while (hechas < lines) {
        uint32_t n = lines - hechas;
        uint32_t i;
        uint64_t bytes;

        if (n > por_tramo) {
            n = por_tramo;
        }
        bytes = (uint64_t)n * line_bytes;
        /* Como en `gsp_buf_download_at`: fuera de caché antes del CE y otra
         * vez después, para que la CPU lea lo que escribió la GPU. */
        lx_dma_flush_range(b->scratch_cpu, (unsigned long)bytes);
        __asm__ __volatile__("mfence" ::: "memory");
        if (gsp_ce_blit_sync(b->ce, b->scratch_va, line_bytes,
                             va + offset + (uint64_t)hechas * src_pitch, src_pitch,
                             line_bytes, n, GSP_CE_WAIT_MS) != 0) {
            if (!b->ce->stuck) {
                lx_printk("nouveau-lx: G6 — bajada de rectángulo falló en la fila %u\n",
                          hechas);
            }
            return -1;
        }
        lx_dma_flush_range(b->scratch_cpu, (unsigned long)bytes);
        __asm__ __volatile__("mfence" ::: "memory");
        for (i = 0; i < n; i++) {
            memcpy(p + (uint64_t)(hechas + i) * dst_pitch,
                   (const unsigned char *)b->scratch_cpu + (uint64_t)i * line_bytes,
                   line_bytes);
        }
        hechas += n;
    }
    return 0;
}

int gsp_buf_download_at(struct gsp_buf *b, uint64_t va, uint64_t offset,
                        void *dst, uint64_t size)
{
    unsigned char *p;
    uint64_t off, chunk;
    struct gsp_buf_slot *s;

    if (!b || !b->ready || !dst || size == 0) {
        return -1;
    }
    s = slot_find_va(va);
    if (!s) {
        return -1;
    }
    if (offset > s->size || size > s->size - offset) {
        return -1;
    }
    if (offset & (VRAM_PAGE - 1ull)) {
        return -1;
    }
    va += offset;

    p = (unsigned char *)dst;
    for (off = 0; off < size; off += chunk) {
        chunk = size - off;
        if (chunk > b->scratch_bytes) {
            chunk = b->scratch_bytes;
        }
        /* Mismo redondeo que la subida: múltiplo de página o rabo de una línea. */
        if (chunk > VRAM_PAGE) {
            chunk &= ~(VRAM_PAGE - 1ull);
        }
        /* Fuera del rebote las líneas sucias ANTES del CE (si no, su write-back
         * pisaría lo que escriba) y otra vez DESPUÉS (clflush también invalida:
         * sin eso la CPU leería lo que había en caché y no lo de la VRAM). */
        lx_dma_flush_range(b->scratch_cpu, (unsigned long)chunk);
        __asm__ __volatile__("mfence" ::: "memory");
        if (gsp_ce_copy_sync(b->ce, b->scratch_va, va + off, (uint32_t)chunk,
                             GSP_CE_WAIT_MS) != 0) {
            if (!b->ce->stuck) {
                lx_printk("nouveau-lx: G6 — bajada CE falló en offset %llu\n",
                          (unsigned long long)off);
            }
            return -1;
        }
        lx_dma_flush_range(b->scratch_cpu, (unsigned long)chunk);
        __asm__ __volatile__("mfence" ::: "memory");
        memcpy(p + off, b->scratch_cpu, (unsigned long)chunk);
    }
    return 0;
}

int gsp_buf_upload_dma(struct gsp_buf *b, uint64_t va, uint64_t offset,
                       const uint64_t *phys, unsigned npages, unsigned src_off,
                       uint64_t size)
{
    struct gsp_buf_slot *s;
    uint64_t esperadas;
    unsigned i;

    if (!b || !b->ready || !b->vmm || !phys || npages == 0 || size == 0) {
        return -1;
    }
    /* `src_off` es lo que le sobra al origen para empezar en frontera de página.
     * NO es un lujo: el payload de un shard `.som` empieza en el byte 64 del
     * fichero, así que el puntero de CUALQUIER tensor mapeado llega aquí en +64 y
     * sin esto el camino sin copias no se disparaba nunca con pesos de verdad. */
    if (src_off >= VRAM_PAGE) {
        return -1;
    }
    if (size > G6_SRC_MAX - (uint64_t)src_off) {
        return -1;
    }
    /* Las páginas cubren la ventana mapeada desde `G6_SRC_VA`. El CE no mueve
     * sólo `size`: con boa0b5 un rabo < 4 KiB es LINE_COUNT=1 y LINE_LENGTH=
     * página, así que desde `G6_SRC_VA+src_off` puede leer hasta una página
     * entera (fallo ROG 2026-09-17: +64, 512 B, 1 PTE → fault en +0x1000). */
    esperadas = (src_off + gsp_ce_io_bytes((uint32_t)size) + VRAM_PAGE - 1ull) /
                VRAM_PAGE;
    if ((uint64_t)npages != esperadas) {
        return -1;
    }
    s = slot_find_va(va);
    if (!s) {
        return -1;
    }
    if (offset > s->size || size > s->size - offset) {
        lx_printk("nouveau-lx: G6 — DMA fuera del búfer (off=%llu size=%llu de %llu)\n",
                  (unsigned long long)offset, (unsigned long long)size,
                  (unsigned long long)s->size);
        return -1;
    }
    if (offset + gsp_ce_io_bytes((uint32_t)size) > s->size) {
        return -1;
    }
    /* Sólo el camino probado: destino alineado y tamaño múltiplo de página, o un
     * único rabo de menos de una página. Cualquier otra cosa se la queda el
     * llamante, que tiene el rebote. */
    if (offset & (VRAM_PAGE - 1ull)) {
        return -1;
    }
    if (size > VRAM_PAGE && (size & (VRAM_PAGE - 1ull))) {
        return -1;
    }
    for (i = 0; i < npages; i++) {
        if (phys[i] & (VRAM_PAGE - 1ull)) {
            return -1;
        }
    }

    /* A stuck engine may still access the previous DMA window. Never remap it. */
    if (!b->ce || b->ce->stuck) {
        return -1;
    }

    /* Map only for this transfer. After confirmed CE completion, clear
     * the source PTEs and confirm GPU MMU invalidation before unpinning. */
    unsigned expected = 0;
    if (!__atomic_compare_exchange_n(&b->dma_window_state, &expected, 1, 0,
                                     __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE)) {
        return -1;
    }
    if (gsp_vmm_map_pages(b->vmm, G6_SRC_VA, phys, npages, GSP_VMM_SYSMEM) != 0) {
        lx_printk("nouveau-lx: G6 — DMA: fallo al mapear el origen (%u páginas)\n",
                  npages);
        __atomic_store_n(&b->dma_window_state, 2, __ATOMIC_RELEASE);
        return -2;
    }

    /* Trocear como `gsp_buf_upload_at`: un LAUNCH_DMA de varios MiB desde sysmem
     * desalineado (+64) dejó el semáforo colgado en placa (GB205 flush #55). */
    {
        uint64_t off;
        uint64_t chunk;
        uint64_t rest;
        unsigned max_chunk = b->scratch_bytes ? b->scratch_bytes : (unsigned)VRAM_PAGE;

        for (off = 0; off < size; off += chunk) {
            rest = size - off;
            chunk = rest;
            if (chunk > (uint64_t)max_chunk) {
                chunk = max_chunk;
            }
            if (chunk > VRAM_PAGE) {
                chunk &= ~(VRAM_PAGE - 1ull);
            }
            if (chunk == 0) {
                lx_printk("nouveau-lx: G6 — DMA: troceo inválido en off=%llu\n",
                          (unsigned long long)off);
                __atomic_store_n(&b->dma_window_state, 2, __ATOMIC_RELEASE);
        return -2;
            }
            if (gsp_ce_copy_sync(b->ce, va + offset + off,
                                 G6_SRC_VA + (uint64_t)src_off + off,
                                 (uint32_t)chunk, GSP_CE_WAIT_MS) != 0) {
                if (!b->ce->stuck) {
                    lx_printk("nouveau-lx: G6 — DMA: el CE falló (off=%llu "
                              "chunk=%llu de %llu)\n",
                              (unsigned long long)(offset + off),
                              (unsigned long long)chunk,
                              (unsigned long long)size);
                }
                __atomic_store_n(&b->dma_window_state, 2, __ATOMIC_RELEASE);
        return -2;
            }
        }
    }
    if (gsp_vmm_unmap(b->vmm, G6_SRC_VA, (uint64_t)npages * VRAM_PAGE) != 0) {
        lx_printk("nouveau-lx: G6 — DMA source invalidation failed\n");
        __atomic_store_n(&b->dma_window_state, 2, __ATOMIC_RELEASE);
        return -2;
    }
    __atomic_store_n(&b->dma_window_state, 0, __ATOMIC_RELEASE);
    return 0;
}

int gsp_buf_download_dma(struct gsp_buf *b, uint64_t src_va, uint64_t src_offset,
                         const uint64_t *phys, unsigned npages, unsigned dst_off,
                         uint64_t size)
{
    struct gsp_buf_slot *s;
    uint64_t esperadas;
    unsigned i;

    if (!b || !b->ready || !b->vmm || !phys || npages == 0 || size == 0) {
        return -1;
    }
    if (dst_off >= VRAM_PAGE) {
        return -1;
    }
    if (size > G6_SRC_MAX - (uint64_t)dst_off) {
        return -1;
    }
    esperadas = (dst_off + gsp_ce_io_bytes((uint32_t)size) + VRAM_PAGE - 1ull) /
                VRAM_PAGE;
    if ((uint64_t)npages != esperadas) {
        return -1;
    }
    s = slot_find_va(src_va);
    if (!s) {
        return -1;
    }
    if (src_offset > s->size || size > s->size - src_offset) {
        return -1;
    }
    if (src_offset + gsp_ce_io_bytes((uint32_t)size) > s->size) {
        return -1;
    }
    if (src_offset & (VRAM_PAGE - 1ull)) {
        return -1;
    }
    if (size > VRAM_PAGE && (size & (VRAM_PAGE - 1ull))) {
        return -1;
    }
    for (i = 0; i < npages; i++) {
        if (phys[i] & (VRAM_PAGE - 1ull)) {
            return -1;
        }
    }
    if (!b->ce || b->ce->stuck) {
        return -1;
    }
    unsigned expected = 0;
    if (!__atomic_compare_exchange_n(&b->dma_window_state, &expected, 1, 0,
                                     __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE)) {
        return -1;
    }
    if (gsp_vmm_map_pages(b->vmm, G6_SRC_VA, phys, npages, GSP_VMM_SYSMEM) != 0) {
        lx_printk("nouveau-lx: G6 — present DMA: fallo al mapear destino (%u páginas)\n",
                  npages);
        __atomic_store_n(&b->dma_window_state, 2, __ATOMIC_RELEASE);
        return -1;
    }
    {
        uint64_t off;
        uint64_t chunk;
        uint64_t rest;
        unsigned max_chunk = b->scratch_bytes ? b->scratch_bytes : (unsigned)VRAM_PAGE;

        for (off = 0; off < size; off += chunk) {
            rest = size - off;
            chunk = rest;
            if (chunk > (uint64_t)max_chunk) {
                chunk = max_chunk;
            }
            if (chunk > VRAM_PAGE) {
                chunk &= ~(VRAM_PAGE - 1ull);
            }
            if (chunk == 0) {
                __atomic_store_n(&b->dma_window_state, 2, __ATOMIC_RELEASE);
        return -1;
            }
            if (gsp_ce_copy_sync(b->ce, G6_SRC_VA + (uint64_t)dst_off + off,
                                 src_va + src_offset + off, (uint32_t)chunk,
                                 GSP_CE_WAIT_MS) != 0) {
                if (!b->ce->stuck) {
                    lx_printk("nouveau-lx: G6 — present DMA falló (off=%llu "
                              "chunk=%llu de %llu)\n",
                              (unsigned long long)off, (unsigned long long)chunk,
                              (unsigned long long)size);
                }
                __atomic_store_n(&b->dma_window_state, 2, __ATOMIC_RELEASE);
        return -1;
            }
        }
    }
    if (gsp_vmm_unmap(b->vmm, G6_SRC_VA, (uint64_t)npages * VRAM_PAGE) != 0) {
        __atomic_store_n(&b->dma_window_state, 2, __ATOMIC_RELEASE);
        return -1;
    }
    __atomic_store_n(&b->dma_window_state, 0, __ATOMIC_RELEASE);
    return 0;
}

int gsp_buf_free(struct gsp_buf *b, uint64_t va)
{
    struct gsp_buf_slot *s;

    if (!b || !b->ready) {
        return -1;
    }
    s = slot_find_va(va);
    if (!s) {
        return -1;
    }
    if (s->size >= G6_BIG_MIN) {
        if (gsp_vmm_unmap_big(b->vmm, s->va, s->size) != 0) {
            lx_printk("nouveau-lx: G6 — fallo al desmapear VA 0x%llx\n",
                      (unsigned long long)s->va);
            return -1;
        }
    } else if (gsp_vmm_unmap(b->vmm, s->va, s->size) != 0) {
        lx_printk("nouveau-lx: G6 — fallo al desmapear VA 0x%llx\n",
                  (unsigned long long)s->va);
        return -1;
    }
    gsp_vram_return(b->vram, s->phys, s->size);
    va_hole_insert(s->va, s->size);
    s->va = 0;
    s->phys = 0;
    s->size = 0;
    s->in_use = 0;
    return 0;
}

void gsp_buf_purge_va_below(struct gsp_buf *b, uint64_t floor)
{
    unsigned i;

    (void)b;
    for (i = 0; i < g_va_hole_nr; ) {
        if (g_va_holes[i].va + g_va_holes[i].size <= floor) {
            g_va_holes[i] = g_va_holes[g_va_hole_nr - 1];
            g_va_hole_nr--;
        } else {
            i++;
        }
    }
}

void gsp_buf_fini(struct gsp_buf *b)
{
    unsigned i;

    if (!b) {
        return;
    }
    for (i = 0; i < G6_MAX_SLOTS; i++) {
        if (g_slots[i].va && b->vram && b->vram->ready) {
            if (g_slots[i].in_use) {
                gsp_vram_return(b->vram, g_slots[i].phys, g_slots[i].size);
            }
        }
        g_slots[i].va = 0;
        g_slots[i].phys = 0;
        g_slots[i].size = 0;
        g_slots[i].in_use = 0;
    }
    g_va_hole_nr = 0;
    b->va_next = G6_VA_BASE;
    b->va_small_next = G6_SMALL_VA_BASE;
    b->ready = 0;
}
