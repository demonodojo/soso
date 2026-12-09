/* G3: probe NVIDIA + GSP bring-up gb205. */
#include "lx_emul.h"

extern void lx_nouveau_set_boot0(unsigned boot0, unsigned device_id);
extern int lx_nouveau_gsp_init(struct lx_pci_dev *pdev);
extern int lx_nouveau_gsp_ready(void);
extern const char *lx_nouveau_gsp_status(void);
extern int lx_nouveau_submit_saxpy(float a, const float *x, float *y, unsigned n);
extern int lx_nouveau_submit_matvec_f32(const float *w, unsigned rows, unsigned cols,
                                        const float *x, float *y);
extern int lx_nouveau_submit_matvec_resident(uint64_t w_va, unsigned rows,
                                             unsigned cols, const float *x,
                                             float *y);
extern int lx_nouveau_submit_matvec_q_resident(uint64_t w_va, unsigned dtype,
                                               unsigned rows, unsigned cols,
                                               const float *x, float *y);
extern int lx_nouveau_submit_matvec_multi(const uint64_t *w_va, const unsigned *dtypes,
                                          const unsigned *rows, unsigned n, unsigned cols,
                                          const float *x, float *y);
extern int lx_nouveau_submit_grafo(unsigned op, unsigned a, unsigned b, unsigned c,
                                   const uint64_t *params, unsigned np, uint64_t *out);
extern uint64_t lx_nouveau_grafo_io_va(void);
extern int lx_nouveau_submit_gdn_paso(uint64_t estado_va, const float *entrada,
                                      unsigned n_k, unsigned n_v, unsigned d,
                                      float *salida);
extern int lx_nouveau_submit_matmul_q_resident(uint64_t w_va, unsigned dtype,
                                               unsigned rows, unsigned cols,
                                               unsigned n, const float *x, float *y);
extern int lx_nouveau_submit_matmul_resident(uint64_t w_va, unsigned rows,
                                             unsigned cols, unsigned n,
                                             const float *x, float *y);
extern int lx_nouveau_submit_gprim(uint64_t rt_va, unsigned pitch_px, unsigned w,
                                   unsigned h, unsigned fmt, const void *prims,
                                   unsigned nprims, const void *psf, unsigned psf_len,
                                   const void *cells, unsigned ncells);
extern int lx_nouveau_submit_softmax_rows(float *x, unsigned rows, unsigned cols);
extern int lx_nouveau_submit_layernorm_rows(float *x, const float *weight,
                                            const float *bias, unsigned rows,
                                            unsigned cols, float eps);
extern int lx_nouveau_compute_wait_fence(unsigned sem_slot);
extern int lx_nouveau_3d_ready(void);
extern int lx_nouveau_3d_clear(uint64_t rt_va, unsigned width, unsigned height,
                               unsigned pitch, uint32_t rgba);
extern int lx_nouveau_3d_blit_tex(uint64_t rt_va, unsigned rt_pitch, unsigned dx,
                                  unsigned dy, uint64_t tex_va, unsigned tex_pitch,
                                  unsigned width, unsigned height);
extern uint64_t lx_nouveau_vram_bytes(void);
extern const char *lx_nouveau_gpu_name(void);
extern uint64_t lx_nouveau_buf_alloc(uint64_t size);
extern int lx_nouveau_buf_ready(void);
extern int lx_nouveau_buf_upload(uint64_t va, const void *src, uint64_t size);
extern int lx_nouveau_buf_upload_at(uint64_t va, uint64_t offset, const void *src,
                                    uint64_t size);
extern int lx_nouveau_buf_upload_dma(uint64_t va, uint64_t offset,
                                     const uint64_t *phys, unsigned npages,
                                     unsigned src_off, uint64_t size);
extern int lx_nouveau_buf_download_dma(uint64_t src_va, uint64_t src_offset,
                                       const uint64_t *phys, unsigned npages,
                                       unsigned dst_off, uint64_t size);
extern int lx_nouveau_buf_download_at(uint64_t va, uint64_t offset, void *dst,
                                      uint64_t size);
extern int lx_nouveau_buf_free(uint64_t va);
extern uint64_t lx_nouveau_buf_vram_free(void);
extern uint64_t lx_nouveau_buf_pool_free(void);
extern unsigned lx_nouveau_buf_pt_free(void);

static int nouveau_probe(struct lx_pci_dev *pdev, const struct lx_pci_device_id *id)
{
    (void)id;
    unsigned dev = (unsigned)lx_pci_device_id(pdev);
    lx_printk("nouveau-lx: probe NVIDIA dev=0x%04x\n", dev);
    if (lx_nouveau_gsp_init(pdev) != 0) {
        lx_printk("nouveau-lx: GSP init falló (status=%s)\n", lx_nouveau_gsp_status());
        return -1;
    }
    return 0;
}

static void nouveau_remove(struct lx_pci_dev *pdev)
{
    (void)pdev;
}

static const struct lx_pci_device_id nouveau_ids[] = {
    /* Solo VGA/3D (clase 0x03). 0x228b es el HD Audio HDMI de la misma
     * tarjeta: su BAR0 son ~16 KiB y leer 0x1183a4 (VRAM) page-faultea. */
    { 0x10de, 0, 0, 0, 0x030000, 0xff0000, 0 },
    { 0, 0, 0, 0, 0, 0, 0 },
};

extern int lx_nvkm_build_gsp(void *bar0);

int lx_nouveau_init_module(void)
{
    int rc = lx_pci_register_driver("nouveau", nouveau_ids, nouveau_probe, nouveau_remove);
    /* Ola 3 self-test: valida que el grafo de objetos nvkm real (device +
     * subdev GSP + falcon) se construye. Sin HW: la construcción no toca MMIO.
     * En placa con GPU, nouveau_probe hará el bring-up completo con BAR0 real. */
    lx_printk("nouveau-lx: self-test grafo nvkm (sin HW)\n");
    lx_nvkm_build_gsp((void *)0);
    return rc;
}

int lx_nouveau_gsp_is_ready(void)
{
    return lx_nouveau_gsp_ready();
}

const char *lx_nouveau_gsp_phase(void)
{
    return lx_nouveau_gsp_status();
}

int lx_nouveau_compute_saxpy(float a, const float *x, float *y, unsigned n)
{
    return lx_nouveau_submit_saxpy(a, x, y, n);
}

int lx_nouveau_compute_matvec_f32(const float *w, unsigned rows, unsigned cols,
                                  const float *x, float *y)
{
    return lx_nouveau_submit_matvec_f32(w, rows, cols, x, y);
}

int lx_nouveau_compute_matvec_resident(uint64_t w_va, unsigned rows, unsigned cols,
                                       const float *x, float *y)
{
    return lx_nouveau_submit_matvec_resident(w_va, rows, cols, x, y);
}

int lx_nouveau_compute_matvec_q_resident(uint64_t w_va, unsigned dtype,
                                         unsigned rows, unsigned cols,
                                         const float *x, float *y)
{
    return lx_nouveau_submit_matvec_q_resident(w_va, dtype, rows, cols, x, y);
}

int lx_nouveau_compute_matvec_multi(const uint64_t *w_va, const unsigned *dtypes,
                                    const unsigned *rows, unsigned n, unsigned cols,
                                    const float *x, float *y)
{
    return lx_nouveau_submit_matvec_multi(w_va, dtypes, rows, n, cols, x, y);
}

int lx_nouveau_compute_grafo(unsigned op, unsigned a, unsigned b, unsigned c,
                             const uint64_t *params, unsigned np, uint64_t *out)
{
    return lx_nouveau_submit_grafo(op, a, b, c, params, np, out);
}

uint64_t lx_nouveau_compute_grafo_io_va(void)
{
    return lx_nouveau_grafo_io_va();
}

int lx_nouveau_compute_gdn_paso(uint64_t estado_va, const float *entrada, unsigned n_k,
                                unsigned n_v, unsigned d, float *salida)
{
    return lx_nouveau_submit_gdn_paso(estado_va, entrada, n_k, n_v, d, salida);
}

int lx_nouveau_compute_matmul_q_resident(uint64_t w_va, unsigned dtype,
                                         unsigned rows, unsigned cols, unsigned n,
                                         const float *x, float *y)
{
    return lx_nouveau_submit_matmul_q_resident(w_va, dtype, rows, cols, n, x, y);
}

int lx_nouveau_compute_matmul_resident(uint64_t w_va, unsigned rows, unsigned cols,
                                       unsigned n, const float *x, float *y)
{
    return lx_nouveau_submit_matmul_resident(w_va, rows, cols, n, x, y);
}

int lx_nouveau_compute_gprim(uint64_t rt_va, unsigned pitch_px, unsigned w, unsigned h,
                             unsigned fmt, const void *prims, unsigned nprims,
                             const void *psf, unsigned psf_len, const void *cells,
                             unsigned ncells)
{
    return lx_nouveau_submit_gprim(rt_va, pitch_px, w, h, fmt, prims, nprims, psf,
                                   psf_len, cells, ncells);
}

int lx_nouveau_compute_softmax_rows(float *x, unsigned rows, unsigned cols)
{
    return lx_nouveau_submit_softmax_rows(x, rows, cols);
}

int lx_nouveau_compute_layernorm_rows(float *x, const float *weight,
                                      const float *bias, unsigned rows,
                                      unsigned cols, float eps)
{
    return lx_nouveau_submit_layernorm_rows(x, weight, bias, rows, cols, eps);
}

int lx_nouveau_compute_wait(unsigned sem_slot)
{
    return lx_nouveau_compute_wait_fence(sem_slot);
}

uint64_t lx_nouveau_vram_total(void)
{
    return lx_nouveau_vram_bytes();
}

uint64_t lx_nouveau_device_buf_alloc(uint64_t size)
{
    return lx_nouveau_buf_alloc(size);
}

int lx_nouveau_device_bufs_ready(void)
{
    return lx_nouveau_buf_ready();
}

int lx_nouveau_device_buf_upload(uint64_t va, const void *src, uint64_t size)
{
    return lx_nouveau_buf_upload(va, src, size);
}

int lx_nouveau_device_buf_upload_at(uint64_t va, uint64_t offset, const void *src,
                                    uint64_t size)
{
    return lx_nouveau_buf_upload_at(va, offset, src, size);
}

int lx_nouveau_device_buf_download_rect(uint64_t va, uint64_t offset, unsigned src_pitch,
                                        void *dst, unsigned dst_pitch,
                                        unsigned line_bytes, unsigned lines)
{
    extern int lx_nouveau_buf_download_rect(uint64_t, uint64_t, unsigned, void *,
                                            unsigned, unsigned, unsigned);
    return lx_nouveau_buf_download_rect(va, offset, src_pitch, dst, dst_pitch,
                                        line_bytes, lines);
}

int lx_nouveau_device_buf_upload_rect(uint64_t va, uint64_t offset, unsigned dst_pitch,
                                      const void *src, unsigned line_bytes,
                                      unsigned lines)
{
    extern int lx_nouveau_buf_upload_rect(uint64_t, uint64_t, unsigned, const void *,
                                          unsigned, unsigned);
    return lx_nouveau_buf_upload_rect(va, offset, dst_pitch, src, line_bytes, lines);
}

int lx_nouveau_device_buf_download_at(uint64_t va, uint64_t offset, void *dst,
                                      uint64_t size)
{
    return lx_nouveau_buf_download_at(va, offset, dst, size);
}

int lx_nouveau_device_buf_upload_dma(uint64_t va, uint64_t offset,
                                     const uint64_t *phys, unsigned npages,
                                     unsigned src_off, uint64_t size)
{
    return lx_nouveau_buf_upload_dma(va, offset, phys, npages, src_off, size);
}

int lx_nouveau_device_buf_download_dma(uint64_t src_va, uint64_t src_offset,
                                       const uint64_t *phys, unsigned npages,
                                       unsigned dst_off, uint64_t size)
{
    return lx_nouveau_buf_download_dma(src_va, src_offset, phys, npages, dst_off,
                                       size);
}

int lx_nouveau_device_buf_free(uint64_t va)
{
    return lx_nouveau_buf_free(va);
}

uint64_t lx_nouveau_device_vram_free(void)
{
    return lx_nouveau_buf_vram_free();
}

uint64_t lx_nouveau_device_pool_free(void)
{
    return lx_nouveau_buf_pool_free();
}

unsigned lx_nouveau_device_pt_free(void)
{
    return lx_nouveau_buf_pt_free();
}

int lx_nouveau_gfx3d_ready(void)
{
    return lx_nouveau_3d_ready();
}

int lx_nouveau_matvec_iq_ready(void)
{
    extern int lx_nouveau_iq_ready(void);
    return lx_nouveau_iq_ready();
}

int lx_nouveau_nvdisp_ready(void)
{
    extern int nvdisp_ready(void);
    return nvdisp_ready();
}

int lx_nouveau_nvdisp_present(uint64_t rt_va, unsigned pitch, unsigned pres_x,
                              unsigned pres_y, unsigned pres_w, unsigned pres_h,
                              int full_frame)
{
    extern int nvdisp_scanout_full(uint64_t, unsigned, unsigned, unsigned);
    extern int nvdisp_scanout_rect(uint64_t, unsigned, unsigned, unsigned,
                                   unsigned, unsigned);

    if (full_frame) {
        return nvdisp_scanout_full(rt_va, pres_w, pres_h, pitch);
    }
    return nvdisp_scanout_rect(rt_va, pitch, pres_x, pres_y, pres_w, pres_h);
}

int lx_nouveau_gfx3d_clear(uint64_t rt_va, unsigned width, unsigned height,
                           unsigned pitch, uint32_t rgba)
{
    return lx_nouveau_3d_clear(rt_va, width, height, pitch, rgba);
}

int lx_nouveau_gfx_rt_fill(uint64_t rt_va, unsigned width, unsigned height,
                           unsigned pitch, uint32_t rgba)
{
    extern int lx_nouveau_rt_fill(uint64_t, unsigned, unsigned, unsigned, uint32_t);
    return lx_nouveau_rt_fill(rt_va, width, height, pitch, rgba);
}

int lx_nouveau_gfx3d_blit_tex(uint64_t rt_va, unsigned rt_pitch, unsigned dx,
                              unsigned dy, uint64_t tex_va, unsigned tex_pitch,
                              unsigned width, unsigned height)
{
    return lx_nouveau_3d_blit_tex(rt_va, rt_pitch, dx, dy, tex_va, tex_pitch,
                                  width, height);
}
