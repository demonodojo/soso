/* G6: buffers de usuario en VRAM (pesos residentes).
 *
 * Sin BAR1 la CPU no escribe VRAM: se reserva física con `gsp_vram_alloc`, se
 * mapea en el vaspace del canal y las subidas van por CE desde sysmem. Las
 * liberaciones devuelven el bloque a una free-list sobre el bump allocator. */
#ifndef GSP_BUF_H
#define GSP_BUF_H

#include "gsp_ce.h"
#include "gsp_vmm.h"
#include "gsp_vram.h"

/* Ventana de VAs para tensores residentes, separada de G4f/G5 **y del contexto
 * de GR**, que es lo que no estaba y costó tres días.
 *
 * AVERÍA (2026-08-02): esto estaba en `GSP_VA_BASE + 0x40000000`, que es
 * exactamente `GSP_GRCTX_VA_BASE`, y la ventana del grctx mide 1 GiB
 * (`GSP_GRCTX_VA_SIZE`). O sea que los pesos residentes se mapeaban ENCIMA de
 * los búferes de contexto de GR que la promoción acababa de colocar ahí (en el
 * log salían en `va=0x8047260000` y compañía, dentro de este rango).
 *
 * El síntoma no se parecía en nada a la causa: el matvec con pesos en VRAM
 * levantaba un `GR_EXCEPTION` **sin falta de MMU** —las VAs estaban mapeadas, sí:
 * a las páginas equivocadas— y el volcado de registros que RM adjunta al RC
 * apuntaba al CTXCTL (`0x400100` bit 19 = `gf100_gr_ctxctl_isr` en nouveau), o
 * sea a FECS salvando y restaurando un contexto que ya no estaba. La ruta
 * escalonada seguía funcionando porque no toca esta ventana.
 *
 * Detrás del grctx, no delante: el attribute CB pide alineación a su propio
 * tamaño redondeado a potencia de dos y esa ventana puede crecer con el chip. */
/* 8 GiB de ventana, no 256 MiB. Los 256 MiB de antes ni se podían llenar: con PTEs
 * de 4 KiB una tabla hoja cubre 2 MiB y `GSP_VMM_MAX_PT` son 96 menos las ~42 del
 * bring-up y el grctx, o sea ~108 MiB de techo real. Con PTEs de 2 MiB
 * (`gsp_vmm_map_big`) una tabla de PD0 cubre 512 MiB y lo que manda pasa a ser esta
 * ventana: 8 GiB dejan TinyLlama Q4_K (~636 MiB) entero residente y sitio para
 * modelos mayores. Sigue por debajo de 2^40, que es el techo del GPFIFO
 * (`GSP_GPFIFO_VA_MAX`): la base son 512 GiB (bits 39:32 = 0x80) y esto llega a
 * 0x82_8000_0000. */
#define G6_VA_BASE   (GSP_VA_BASE + 0x80000000ull)
/* 32 GiB de ventana VA (no reserva física). Cubre el pool FB tras reservas RM
 * (~15,7 GiB en GA104/3080 Laptop) con margen de alineación y huecos. Sigue
 * por debajo de GSP_GPFIFO_VA_MAX (bit 39). */
#define G6_VA_LIMIT  (GSP_VA_BASE + 0x880000000ull)
/* Banda alta reservada a tensores pequeños (PTE 4 KiB). Los pesos grandes van
 * en páginas de 2 MiB por debajo; mezclar ambos en el mismo bump rompe PD0. */
#define G6_SMALL_VA_BASE   (G6_VA_LIMIT - 0x10000000ull)
#define G6_WEIGHT_VA_LIMIT G6_SMALL_VA_BASE
/* Desde este tamaño el slot se mapea con páginas de 2 MiB. Por debajo no vale la
 * pena: el desperdicio por granularidad se comería la VRAM con los `norm` de unos
 * KiB, que son la mitad de los tensores de un modelo. */
#define G6_BIG_MIN   (2ull * 1024ull * 1024ull)

/* Búfer de rebote de las subidas: sysmem contigua, cacheada, con su propia VA.
 * 1 MiB = 256 páginas, una sola tabla hoja. El tamaño manda de verdad: la subida
 * es un LAUNCH_DMA y una espera de semáforo POR BÚFER, así que con 4 KiB un
 * tensor de 64 MiB eran 16384 idas y vueltas y con esto son 64. */
#define G6_BOUNCE_VA     (GSP_VA_BASE + 0x30400000ull)
#define G6_BOUNCE_BYTES  0x100000u

/* Ventana para el ORIGEN de las subidas por DMA: aquí se mapean las páginas del
 * propio búfer del proceso y el CE lee de ellas, sin copia intermedia. Se
 * reserva exclusivamente por lote y se desmapea antes de confirmar éxito.
 * Si la finalización o la invalidación falla, queda bloqueada.
 *
 * El hueco: el rebote acaba en +0x30500000 y el grctx empieza en +0x40000000,
 * así que 16 MiB en +0x31000000 quedan lejos de los dos. NO usar la zona de
 * +0x40000000: ahí está el grctx y pisarlo da un GR_EXCEPTION sin falta de MMU
 * (ver la avería del 2026-08-02 arriba).
 *
 * 16 MiB de lote es un equilibrio: la lista de físicas que el kernel prepara son
 * 8 bytes por página (4096 entradas), y cada lote es UN LAUNCH_DMA con una sola
 * espera de semáforo — contra los 44 que salían subiendo de MiB en MiB. */
#define G6_SRC_VA        (GSP_VA_BASE + 0x31000000ull)
#define G6_SRC_MAX       (16ull * 1024ull * 1024ull)

struct gsp_buf {
    struct gsp_vram *vram;
    struct gsp_vmm *vmm;
    struct gsp_ce *ce;
    uint64_t scratch_va;
    void *scratch_cpu;
    unsigned scratch_bytes;
    uint64_t va_next;
    uint64_t va_small_next;
    int ready;
    /* 0 = free, 1 = in use, 2 = poisoned; atomic shared DMA window state. */
    unsigned dma_window_state;
};

struct gsp_buf_slot {
    uint64_t va;
    uint64_t phys;
    uint64_t size;
    int in_use;
};

/* 1024, no 512. Con los pesos cuantizados sin expandir cabe el modelo entero en la
 * ventana, y TinyLlama son 154 tensores: 64 slots volvían a ser el techo, ahora en
 * el kernel y con la misma cara de «sin sitio». 512 volvió a morder con un modelo
 * de verdad: qwen27-iq3 tiene 851 tensores, así que la subida eager llenaba la
 * tabla a los 512 (`G6 — sin entradas de slot (512)`, 339 tensores sin sitio), el
 * matvec de sonda se quedaba sin slot y `ask` decía «GPU no calcula» cuando lo
 * único que pasaba es que no cabía nada más. El techo que manda ahora es la
 * ventana de VA (32 GiB) y el presupuesto de tablas, no esta tabla. */
#define G6_MAX_SLOTS 1024u

int gsp_buf_init(struct gsp_buf *b, struct gsp_vram *vram, struct gsp_vmm *vmm,
                 struct gsp_ce *ce, uint64_t scratch_va, void *scratch_cpu,
                 unsigned scratch_bytes);

/* Reserva VRAM+VA; devuelve la VA del tensor o 0. */
uint64_t gsp_buf_alloc(struct gsp_buf *b, uint64_t size);

/* Copia `size` bytes desde `src` (sysmem CPU) a la VA residente. */
int gsp_buf_upload(struct gsp_buf *b, uint64_t va, const void *src, uint64_t size);

/* Igual, pero a `offset` bytes del principio del búfer. Existe para que el
 * kernel pueda subir un tensor a trozos: sin offset tenía que copiarlo ENTERO a
 * un temporal de su heap antes de llamar aquí (44 MiB por subida en TinyLlama),
 * porque esta función sólo aceptaba la VA base del slot. `offset` ha de ser
 * múltiplo de página, como `size` salvo el rabo final. */
/* Rectángulo: `lines` filas de `line_bytes` empaquetadas en `src` van a
 * `va + offset` con `dst_pitch`, por el rebote y con un blit 2D del CE por
 * tramo. El destino puede estar donde sea (una fila de ventana casi nunca
 * empieza en página); `gsp_buf_upload_at` lo exige alineado. */
int gsp_buf_upload_rect(struct gsp_buf *b, uint64_t va, uint64_t offset,
                        uint32_t dst_pitch, const void *src, uint32_t line_bytes,
                        uint32_t lines);

/* El inverso: `lines` filas de `line_bytes` desde `va + offset` (con
 * `src_pitch`) a `dst` con `dst_pitch`, por un blit 2D del CE al rebote. El
 * origen puede estar donde sea; `gsp_buf_download_at` y la bajada DMA lo exigen
 * alineado a página, y una fila de un present parcial casi nunca lo está. */
int gsp_buf_download_rect(struct gsp_buf *b, uint64_t va, uint64_t offset,
                          uint32_t src_pitch, void *dst, uint32_t dst_pitch,
                          uint32_t line_bytes, uint32_t lines);

int gsp_buf_upload_at(struct gsp_buf *b, uint64_t va, uint64_t offset,
                      const void *src, uint64_t size);

/* Sube SIN copia de CPU: `phys` son las físicas de las páginas del origen (en
 * orden), se mapean en `G6_SRC_VA` y el CE copia de ahí a la VRAM del slot.
 *
 * `src_off` (0..4095) es lo que le falta al origen para empezar en frontera de
 * página: el CE lee de `G6_SRC_VA + src_off` y las páginas dadas han de cubrir
 * `src_off + size`. **No es un lujo**: el payload de un shard `.som` empieza en el
 * byte 64 del fichero, así que el puntero de cualquier tensor mapeado llega en
 * +64, y mientras esto exigió alineación de página el camino sin copias no se
 * disparó ni una vez con pesos de verdad (2026-08-17 → 2026-08-17).
 *
 * El DESTINO sí tiene que estar alineado a página, y `size` ser múltiplo de página
 * salvo un único rabo final: es lo probado en silicio de la copia multilínea del
 * CE (`gsp_ce_encode_copy`). Si el llamante no puede cumplirlo, tiene
 * `gsp_buf_upload_at`, que rebota por sysmem propia.
 *
 * Devuelve 0 tras confirmar copia e invalidación; -1 si se rechaza antes
 * de mapear (permite rebote); -2 si la ventana queda en estado incierto. */
int gsp_buf_upload_dma(struct gsp_buf *b, uint64_t va, uint64_t offset,
                       const uint64_t *phys, unsigned npages, unsigned src_off,
                       uint64_t size);

/* Lee `size` bytes de la VRAM del slot (desde `offset`, alineado a página) a
 * `dst`, rebotando por el scratch de sysmem: es lo que usa `SYS_GPU_READ` sobre
 * un búfer de VRAM (la batería `soso-gpu-prueba` relee lo que subió y el RT del
 * clear 3D). */
int gsp_buf_download_at(struct gsp_buf *b, uint64_t va, uint64_t offset,
                        void *dst, uint64_t size);

/* Copia VRAM → sysmem mapeada en `G6_SRC_VA` (F1 presentación 3D). Espejo de
 * `upload_dma`: el destino son páginas del shadow del GOP y el origen un RT en
 * VRAM. `dst_off` es lo que le sobra al búfer del kernel para empezar en
 * frontera de página. */
int gsp_buf_download_dma(struct gsp_buf *b, uint64_t src_va, uint64_t src_offset,
                         const uint64_t *phys, unsigned npages, unsigned dst_off,
                         uint64_t size);

/* Libera la VA; devuelve 0 si ok, -1 si no existía. */
int gsp_buf_free(struct gsp_buf *b, uint64_t va);

/* Bytes repartibles aún sin reservar (total - used del pool). */
uint64_t gsp_buf_vram_free(const struct gsp_buf *b);

/* Pool FB físico libre, sin techo G6/VA/tablas. */
uint64_t gsp_buf_pool_free(const struct gsp_buf *b);

void gsp_buf_fini(struct gsp_buf *b);

/* Descarta huecos de VA por debajo de `floor` (hostcheck / reserva explícita alta). */
void gsp_buf_purge_va_below(struct gsp_buf *b, uint64_t floor);

#endif
