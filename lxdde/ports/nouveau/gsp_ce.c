/* G4e (2/2): motor de copia CE. Ver gsp_ce.h. */
#include "gsp_ce.h"

void *memset(void *dst, int c, unsigned long n);

/* Mapa de subcanales de NVIDIA (`cla06fsubch.h` / `push906f.h` de nouveau):
 * 3D=0, COMPUTE=1, I2M=2, 2D=3, COPY_ENGINE=4. */
#define GSP_CE_SUBCHANNEL 4u

static void pb_write(struct gsp_chan *c, unsigned *pos, uint32_t v)
{
    uint32_t *p = (uint32_t *)((unsigned char *)c->pushbuf.va + *pos);

    *p = v;
    *pos += 4;
}

static void pb_method(struct gsp_chan *c, unsigned *pos, unsigned subc,
                      unsigned method, unsigned count)
{
    uint32_t hdr = (NVC56F_DMA_INCR_OPCODE_VALUE << 29) |
                   (subc << 13) |
                   (count << 16) |
                   ((method >> 2) & 0xfffu);

    pb_write(c, pos, hdr);
}

/* `SET_OBJECT` en Volta+ lleva la **clase** del motor (bits 15:0), no el handle de
 * RM. nouveau: `PUSH_NVSQ(push, NVA0B5, 0x0000, handle & 0x0000ffff)` con handle
 * = `oclass | engine<<16` → el dato es 0xcab5, no 0xc6b50000. UVM hace lo mismo
 * en el canal CE. Además los métodos del copy engine van por el subcanal 4
 * (`PUSH906F_SUBC_NVA0B5`), no por el 0 (= 3D/GR). Mandar el handle entero por
 * subcanal 0 dejó clase 0x0000 atada a GR → PBDMA_HANG_DURING_HTE (2026-07-29). */
static void pb_set_object(struct gsp_chan *c, unsigned *pos, unsigned subc,
                          uint32_t oclass)
{
    pb_method(c, pos, subc, NVC56F_SET_OBJECT, 1);
    pb_write(c, pos, oclass);
}

static int gsp_ce_rm_alloc(struct gsp_rm *rm, struct gsp_chan *chan,
                           struct gsp_ce *ce, uint32_t *rm_status)
{
    NVC0B5_ALLOCATION_PARAMETERS args;

    args.version = 1u;
    args.engineType = chan->engine;
    return gsp_rm_alloc(rm, chan->handle, ce->handle, ce->cls,
                        &args, (uint32_t)sizeof(args), rm_status);
}

int gsp_ce_init(struct gsp_rm *rm, struct gsp_chan *chan, struct gsp_ce *ce)
{
    uint32_t rm_status = 0;

    if (!rm || !chan || !ce || !rm->ready || !chan->ready) {
        return -1;
    }
    memset(ce, 0, sizeof(*ce));
    ce->rm = rm;
    ce->chan = chan;
    ce->handle = NVKM_RM_CE0;
    {
        /* Misma regla que el canal: la clase la dice el catálogo del chip. Para
         * GB20x es `BLACKWELL_DMA_COPY_B` (`rm/gb20x.c`), no la de Ampere que
         * pedíamos aquí. Los métodos `NVC6B5_*` del pushbuffer no cambian entre
         * estas clases —el encoding de la copia lineal es el mismo—, así que
         * sólo cambia el número que va en el ALLOC. */
        static const uint32_t cand[] = {
            BLACKWELL_DMA_COPY_B, BLACKWELL_DMA_COPY_A, HOPPER_DMA_COPY_A,
            AMPERE_DMA_COPY_B, AMPERE_DMA_COPY_A,
        };

        ce->cls = gsp_rm_class_pick("CE (DMA copy)", cand,
                                    (unsigned)(sizeof(cand) / sizeof(cand[0])));
    }

    if (gsp_ce_rm_alloc(rm, chan, ce, &rm_status) != 0) {
        lx_printk("nouveau-lx: RM_ALLOC CE falló (cls=0x%04x motor=%u status=0x%x)\n",
                  ce->cls, chan->engine, rm_status);
        return -1;
    }

    ce->ready = 1;
    lx_printk("nouveau-lx: CE listo cls=0x%04x handle=0x%08x motor=%u\n",
              ce->cls, ce->handle, chan->engine);
    return 0;
}

/* Lo que RM tenga que decir del canal. Se llama SOLO cuando una espera ha
 * vencido: en ese punto no hay ninguna llamada síncrona en vuelo cuya respuesta
 * podamos robar, y es la única forma de que el motivo (RC_TRIGGERED con su
 * mmuFault) salga por el log en el mismo ciclo en que pasó. */
void gsp_ce_drain_events(struct gsp_ce *ce)
{
    unsigned pass;
    unsigned total = 0;
    unsigned n;

    if (!ce || !ce->rm || !ce->rm->rpc) {
        return;
    }
    /* Varios pases: RM puede soltar NOCAT/RC_TRIGGERED justo después del
     * timeout del semáforo; un solo barrido de 300 ms a veces dejaba «N
     * pendientes» sin volcar el journal. */
    for (pass = 0; pass < 4; pass++) {
        n = gsp_rpc_drain(ce->rm->rpc, GSP_CE_RC_DRAIN_MS);
        total += n;
        if (n == 0) {
            break;
        }
    }
    if (total) {
        lx_printk("nouveau-lx: CE drenó %u mensaje(s) GSP-RM (busca rc:/NOCAT arriba)\n",
                  total);
    }
}

static void ce_mark_stuck(struct gsp_ce *ce, const char *why)
{
    if (!ce || ce->stuck) {
        return;
    }
    ce->stuck = 1;
    lx_printk("nouveau-lx: CE atascado — %s; no más copias (reinicia soso)\n",
              why ? why : "error");
}

int gsp_ce_encode_copy(struct gsp_ce *ce, uint64_t dst_va, uint64_t src_va,
                       uint32_t size, unsigned *pb_off, unsigned *pb_len)
{
    struct gsp_chan *c;
    unsigned pos;
    unsigned start;
    unsigned end;
    uint32_t launch;
    uint32_t line_len, lines, pitch;
    uint64_t sem_va;
    int off;

    if (!ce || !ce->ready || !ce->chan || !size || ce->stuck) {
        return -1;
    }
    c = ce->chan;

    /* Como `nve0_bo_move_copy` (`nouveau_boa0b5.c`): PITCH y LINE_LENGTH =
     * PAGE_SIZE, LINE_COUNT = PFN_UP(size). El origen/destino deben tener al
     * menos una página válida (stage_sass rellena el rebote). */
    line_len = GSP_CE_LINE_BYTES;
    lines = (size + GSP_CE_LINE_BYTES - 1u) / GSP_CE_LINE_BYTES;
    pitch = GSP_CE_LINE_BYTES;

    off = gsp_chan_pb_reserve(c, 160);
    if (off < 0) {
        /* ~25 reservas de 160 B llenan el PB; tras el wait CE ya hubo ack del
         * progreso SW y rebobinar es seguro (Blackwell no escribe USERD GPGet). */
        if (gsp_chan_pb_rewind(c) != 0 ||
            (off = gsp_chan_pb_reserve(c, 160)) < 0) {
            ce_mark_stuck(ce, "pushbuffer lleno y sin rebobinar");
            return -1;
        }
    }
    start = (unsigned)off;
    pos = start;

    pb_set_object(c, &pos, GSP_CE_SUBCHANNEL, ce->cls);

    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_OFFSET_IN_UPPER, 1);
    pb_write(c, &pos, (uint32_t)(src_va >> 32));
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_OFFSET_IN_LOWER, 1);
    pb_write(c, &pos, (uint32_t)src_va);
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_PITCH_IN, 1);
    pb_write(c, &pos, pitch);

    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_OFFSET_OUT_UPPER, 1);
    pb_write(c, &pos, (uint32_t)(dst_va >> 32));
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_OFFSET_OUT_LOWER, 1);
    pb_write(c, &pos, (uint32_t)dst_va);
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_PITCH_OUT, 1);
    pb_write(c, &pos, pitch);

    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_LINE_LENGTH_IN, 1);
    pb_write(c, &pos, line_len);
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_LINE_COUNT, 1);
    pb_write(c, &pos, lines);

    sem_va = c->notifier_va;
    ce->pending = ++ce->seq;
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_SET_SEMAPHORE_A, 1);
    pb_write(c, &pos, (uint32_t)(sem_va >> 32));
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_SET_SEMAPHORE_B, 1);
    pb_write(c, &pos, (uint32_t)sem_va);
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_SET_SEMAPHORE_PAYLOAD, 1);
    pb_write(c, &pos, ce->pending);

    launch = NVC6B5_LAUNCH_DMA_DATA_TRANSFER_TYPE_NON_PIPELINED |
             NVC6B5_LAUNCH_DMA_FLUSH_ENABLE_TRUE |
             NVC6B5_LAUNCH_DMA_SRC_TYPE_VIRTUAL |
             NVC6B5_LAUNCH_DMA_DST_TYPE_VIRTUAL |
             NVC6B5_LAUNCH_DMA_SRC_MEMORY_LAYOUT_PITCH |
             NVC6B5_LAUNCH_DMA_DST_MEMORY_LAYOUT_PITCH |
             NVC6B5_LAUNCH_DMA_SEMAPHORE_TYPE_RELEASE_ONE_WORD;
    if (lines > 1u) {
        launch |= NVC6B5_LAUNCH_DMA_MULTI_LINE_ENABLE_TRUE;
    }

    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_LAUNCH_DMA, 1);
    pb_write(c, &pos, launch);

    end = pos;
    if (pb_off) {
        *pb_off = start;
    }
    if (pb_len) {
        *pb_len = end - start;
    }
    return 0;
}

int gsp_ce_wait(struct gsp_ce *ce, unsigned ms)
{
    const volatile uint32_t *sem;
    unsigned waited;

    if (!ce || !ce->ready || !ce->chan || !ce->chan->notifier.va || ce->stuck) {
        return -1;
    }
    sem = (const volatile uint32_t *)ce->chan->notifier.va;

    /* Igual que el QMD: primero sondeo con reloj fino, y sólo después el bucle
     * de ticks. Una copia de 1 MiB la resuelve el CE en decenas de
     * microsegundos, y con `lx_mdelay(1)` costando un tick de 10 ms la subida de
     * un modelo se iba en dormir, no en copiar. */
    {
        uint64_t t_fin = lx_ktime_get_ns() + (uint64_t)GSP_CE_SPIN_US * 1000ull;

        do {
            __asm__ __volatile__("mfence" ::: "memory");
            /* Comparación con resta: el payload es monótono y así un envoltorio
             * del contador de 32 bits no deja la espera colgada para siempre. */
            if ((int32_t)(*sem - ce->pending) >= 0) {
                gsp_chan_ack_progress(ce->chan);
                return 0;
            }
        } while (lx_ktime_get_ns() < t_fin);
    }
    for (waited = 0; waited <= ms; waited++) {
        __asm__ __volatile__("mfence" ::: "memory");
        if ((int32_t)(*sem - ce->pending) >= 0) {
            gsp_chan_ack_progress(ce->chan);
            return 0;
        }
        lx_mdelay(1);
    }
    lx_printk("nouveau-lx: CE — semáforo no llegó a %u en %u ms (vale %u)\n",
              ce->pending, ms, *sem);
    gsp_chan_dump(ce->chan, "CE sin señalizar");
    gsp_ce_drain_events(ce);
    ce_mark_stuck(ce, "semáforo CE sin señalizar");
    return -1;
}

int gsp_ce_encode_blit(struct gsp_ce *ce, uint64_t dst_va, uint32_t dst_pitch,
                       uint64_t src_va, uint32_t src_pitch, uint32_t line_bytes,
                       uint32_t lines, unsigned *pb_off, unsigned *pb_len)
{
    struct gsp_chan *c;
    unsigned pos;
    unsigned start;
    unsigned end;
    uint32_t launch;
    uint64_t sem_va;
    int off;

    if (!ce || !ce->ready || !ce->chan || !line_bytes || !lines || !dst_pitch ||
        !src_pitch || ce->stuck) {
        return -1;
    }
    if (line_bytes > dst_pitch || line_bytes > src_pitch) {
        return -1;
    }
    c = ce->chan;

    off = gsp_chan_pb_reserve(c, 192);
    if (off < 0) {
        if (gsp_chan_pb_rewind(c) != 0 ||
            (off = gsp_chan_pb_reserve(c, 192)) < 0) {
            ce_mark_stuck(ce, "pushbuffer lleno y sin rebobinar (blit)");
            return -1;
        }
    }
    start = (unsigned)off;
    pos = start;

    pb_set_object(c, &pos, GSP_CE_SUBCHANNEL, ce->cls);

    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_OFFSET_IN_UPPER, 1);
    pb_write(c, &pos, (uint32_t)(src_va >> 32));
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_OFFSET_IN_LOWER, 1);
    pb_write(c, &pos, (uint32_t)src_va);
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_PITCH_IN, 1);
    pb_write(c, &pos, src_pitch);

    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_OFFSET_OUT_UPPER, 1);
    pb_write(c, &pos, (uint32_t)(dst_va >> 32));
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_OFFSET_OUT_LOWER, 1);
    pb_write(c, &pos, (uint32_t)dst_va);
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_PITCH_OUT, 1);
    pb_write(c, &pos, dst_pitch);

    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_LINE_LENGTH_IN, 1);
    pb_write(c, &pos, line_bytes);
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_LINE_COUNT, 1);
    pb_write(c, &pos, lines);

    sem_va = c->notifier_va;
    ce->pending = ++ce->seq;
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_SET_SEMAPHORE_A, 1);
    pb_write(c, &pos, (uint32_t)(sem_va >> 32));
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_SET_SEMAPHORE_B, 1);
    pb_write(c, &pos, (uint32_t)sem_va);
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_SET_SEMAPHORE_PAYLOAD, 1);
    pb_write(c, &pos, ce->pending);

    launch = NVC6B5_LAUNCH_DMA_DATA_TRANSFER_TYPE_NON_PIPELINED |
             NVC6B5_LAUNCH_DMA_FLUSH_ENABLE_TRUE |
             NVC6B5_LAUNCH_DMA_SRC_TYPE_VIRTUAL |
             NVC6B5_LAUNCH_DMA_DST_TYPE_VIRTUAL |
             NVC6B5_LAUNCH_DMA_SRC_MEMORY_LAYOUT_PITCH |
             NVC6B5_LAUNCH_DMA_DST_MEMORY_LAYOUT_PITCH |
             NVC6B5_LAUNCH_DMA_SEMAPHORE_TYPE_RELEASE_ONE_WORD;
    if (lines > 1u) {
        launch |= NVC6B5_LAUNCH_DMA_MULTI_LINE_ENABLE_TRUE;
    }

    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_LAUNCH_DMA, 1);
    pb_write(c, &pos, launch);

    end = pos;
    if (pb_off) {
        *pb_off = start;
    }
    if (pb_len) {
        *pb_len = end - start;
    }
    return 0;
}

int gsp_ce_blit_sync(struct gsp_ce *ce, uint64_t dst_va, uint32_t dst_pitch,
                     uint64_t src_va, uint32_t src_pitch, uint32_t line_bytes,
                     uint32_t lines, unsigned ms)
{
    unsigned pb_off = 0, pb_len = 0;

    if (!ce || ce->stuck) {
        return -1;
    }
    if (gsp_ce_encode_blit(ce, dst_va, dst_pitch, src_va, src_pitch, line_bytes,
                           lines, &pb_off, &pb_len) != 0 ||
        gsp_chan_submit(ce->chan, pb_off, pb_len) != 0) {
        return -1;
    }
    return gsp_ce_wait(ce, ms);
}

int gsp_ce_encode_fill(struct gsp_ce *ce, uint64_t dst_va, uint32_t dst_pitch,
                       uint32_t line_bytes, uint32_t lines, uint32_t value,
                       unsigned *pb_off, unsigned *pb_len)
{
    struct gsp_chan *c;
    unsigned pos;
    unsigned start;
    uint32_t launch;
    uint64_t sem_va;
    int off;

    if (!ce || !ce->ready || !ce->chan || !line_bytes || !lines || !dst_pitch ||
        ce->stuck || (line_bytes & 3u) || line_bytes > dst_pitch) {
        return -1;
    }
    c = ce->chan;

    off = gsp_chan_pb_reserve(c, 192);
    if (off < 0) {
        if (gsp_chan_pb_rewind(c) != 0 ||
            (off = gsp_chan_pb_reserve(c, 192)) < 0) {
            ce_mark_stuck(ce, "pushbuffer lleno y sin rebobinar (relleno)");
            return -1;
        }
    }
    start = (unsigned)off;
    pos = start;

    pb_set_object(c, &pos, GSP_CE_SUBCHANNEL, ce->cls);

    /* Un componente de 4 B que sale de CONST_A: el origen no se lee, pero se
     * le da una dirección válida (la del destino) por si acaso. */
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_SET_REMAP_CONST_A, 1);
    pb_write(c, &pos, value);
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_SET_REMAP_COMPONENTS, 1);
    pb_write(c, &pos, NVC6B5_REMAP_DST_X_CONST_A | NVC6B5_REMAP_DST_Y_NO_WRITE |
                          NVC6B5_REMAP_DST_Z_NO_WRITE | NVC6B5_REMAP_DST_W_NO_WRITE |
                          NVC6B5_REMAP_COMPONENT_SIZE_FOUR | NVC6B5_REMAP_NUM_SRC_ONE |
                          NVC6B5_REMAP_NUM_DST_ONE);

    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_OFFSET_IN_UPPER, 1);
    pb_write(c, &pos, (uint32_t)(dst_va >> 32));
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_OFFSET_IN_LOWER, 1);
    pb_write(c, &pos, (uint32_t)dst_va);
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_PITCH_IN, 1);
    pb_write(c, &pos, dst_pitch);

    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_OFFSET_OUT_UPPER, 1);
    pb_write(c, &pos, (uint32_t)(dst_va >> 32));
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_OFFSET_OUT_LOWER, 1);
    pb_write(c, &pos, (uint32_t)dst_va);
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_PITCH_OUT, 1);
    pb_write(c, &pos, dst_pitch);

    /* Con REMAP, LINE_LENGTH_IN cuenta elementos (aquí 4 B), no bytes:
     * nouveau pasa `length >> 3` con dos componentes de 4 B. */
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_LINE_LENGTH_IN, 1);
    pb_write(c, &pos, line_bytes / 4u);
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_LINE_COUNT, 1);
    pb_write(c, &pos, lines);

    sem_va = c->notifier_va;
    ce->pending = ++ce->seq;
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_SET_SEMAPHORE_A, 1);
    pb_write(c, &pos, (uint32_t)(sem_va >> 32));
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_SET_SEMAPHORE_B, 1);
    pb_write(c, &pos, (uint32_t)sem_va);
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_SET_SEMAPHORE_PAYLOAD, 1);
    pb_write(c, &pos, ce->pending);

    launch = NVC6B5_LAUNCH_DMA_DATA_TRANSFER_TYPE_NON_PIPELINED |
             NVC6B5_LAUNCH_DMA_FLUSH_ENABLE_TRUE |
             NVC6B5_LAUNCH_DMA_SRC_TYPE_VIRTUAL |
             NVC6B5_LAUNCH_DMA_DST_TYPE_VIRTUAL |
             NVC6B5_LAUNCH_DMA_SRC_MEMORY_LAYOUT_PITCH |
             NVC6B5_LAUNCH_DMA_DST_MEMORY_LAYOUT_PITCH |
             NVC6B5_LAUNCH_DMA_SEMAPHORE_TYPE_RELEASE_ONE_WORD |
             NVC6B5_LAUNCH_DMA_REMAP_ENABLE_TRUE;
    if (lines > 1u) {
        launch |= NVC6B5_LAUNCH_DMA_MULTI_LINE_ENABLE_TRUE;
    }
    pb_method(c, &pos, GSP_CE_SUBCHANNEL, NVC6B5_LAUNCH_DMA, 1);
    pb_write(c, &pos, launch);

    if (pb_off) {
        *pb_off = start;
    }
    if (pb_len) {
        *pb_len = pos - start;
    }
    return 0;
}

int gsp_ce_fill_sync(struct gsp_ce *ce, uint64_t dst_va, uint32_t dst_pitch,
                     uint32_t line_bytes, uint32_t lines, uint32_t value,
                     unsigned ms)
{
    unsigned pb_off = 0, pb_len = 0;

    if (!ce || ce->stuck) {
        return -1;
    }
    if (gsp_ce_encode_fill(ce, dst_va, dst_pitch, line_bytes, lines, value, &pb_off,
                           &pb_len) != 0 ||
        gsp_chan_submit(ce->chan, pb_off, pb_len) != 0) {
        return -1;
    }
    return gsp_ce_wait(ce, ms);
}

int gsp_ce_selftest_encode_blit(struct gsp_chan *c, uint32_t ce_cls,
                                uint64_t dst_va, uint32_t dst_pitch,
                                uint64_t src_va, uint32_t src_pitch,
                                uint32_t line_bytes, uint32_t lines)
{
    struct gsp_ce ce;
    unsigned pb_off = 0, pb_len = 0;
    const uint32_t *words;
    uint32_t hdr;

    if (!c || !c->ready) {
        return -1;
    }
    memset(&ce, 0, sizeof(ce));
    ce.ready = 1;
    ce.cls = ce_cls;
    ce.chan = c;

    if (gsp_ce_encode_blit(&ce, dst_va, dst_pitch, src_va, src_pitch, line_bytes,
                           lines, &pb_off, &pb_len) != 0) {
        return -1;
    }
    if (pb_len < 12) {
        return -1;
    }
    words = (const uint32_t *)((const unsigned char *)c->pushbuf.va + pb_off);
    hdr = words[0];
    if (((hdr >> 29) & 7u) != NVC56F_DMA_INCR_OPCODE_VALUE) {
        return -1;
    }
    if (((hdr >> 13) & 7u) != GSP_CE_SUBCHANNEL) {
        return -1;
    }
    return 0;
}

int gsp_ce_copy_sync(struct gsp_ce *ce, uint64_t dst_va, uint64_t src_va,
                     uint32_t size, unsigned ms)
{
    unsigned pb_off = 0, pb_len = 0;

    if (!ce || ce->stuck) {
        return -1;
    }
    if (gsp_ce_encode_copy(ce, dst_va, src_va, size, &pb_off, &pb_len) != 0 ||
        gsp_chan_submit(ce->chan, pb_off, pb_len) != 0) {
        return -1;
    }
    return gsp_ce_wait(ce, ms);
}

int gsp_ce_selftest(struct gsp_ce *ce, uint64_t scratch_va, uint64_t vram_va,
                    void *scratch_cpu, uint32_t size)
{
    unsigned i;
    uint32_t *pat;

    if (!ce || !ce->ready || !scratch_cpu || size < 64 || size > 4096) {
        return -1;
    }

    pat = (uint32_t *)scratch_cpu;
    for (i = 0; i < size / 4; i++) {
        pat[i] = 0xa5c3e1b4u ^ (uint32_t)i;
    }
    memset(ce->chan->notifier.va, 0, ce->chan->notifier.size);
    ce->seq = 0;

    if (gsp_ce_copy_sync(ce, vram_va, scratch_va, size, GSP_CE_WAIT_MS) != 0) {
        lx_printk("nouveau-lx: CE selftest — la copia sysmem → VRAM no señalizó\n");
        return -1;
    }

    /* Borrar el origen antes de la vuelta: si no, un readback que no hiciera
     * nada dejaría el patrón intacto y la comparación pasaría igual. Este
     * memset es lo que convierte la prueba en falsificable. */
    memset(scratch_cpu, 0, size);
    __asm__ __volatile__("mfence" ::: "memory");

    if (gsp_ce_copy_sync(ce, scratch_va, vram_va, size, GSP_CE_WAIT_MS) != 0) {
        lx_printk("nouveau-lx: CE selftest — la copia VRAM → sysmem no señalizó\n");
        return -1;
    }

    for (i = 0; i < size / 4; i++) {
        if (pat[i] != (0xa5c3e1b4u ^ (uint32_t)i)) {
            lx_printk("nouveau-lx: CE selftest — dword %u vale 0x%08x, esperaba 0x%08x\n",
                      i, pat[i], 0xa5c3e1b4u ^ (uint32_t)i);
            return -1;
        }
    }

    lx_printk("nouveau-lx: CE selftest OK — %u B ida y vuelta por VRAM\n", size);
    return 0;
}

void gsp_ce_fini(struct gsp_ce *ce)
{
    if (!ce) {
        return;
    }
    if (ce->ready && ce->rm && ce->rm->ready) {
        gsp_rm_free(ce->rm, ce->handle);
    }
    memset(ce, 0, sizeof(*ce));
}
