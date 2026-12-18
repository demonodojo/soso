//! Sustituto de [`super::gpu`] cuando el port nouveau no está enlazado.
//!
//! La capa lxdde se usa también en máquinas sin NVIDIA — la Steam Deck, sin ir
//! más lejos, lleva una APU de AMD y su perfil compila sólo el port `ath11k`.
//! Sin este doble, el kernel referencia los símbolos `lx_nouveau_*` y el enlace
//! falla aunque nadie vaya a llamarlos.
//!
//! Misma superficie que el módulo real, con la respuesta que corresponde a «no
//! hay GPU»: los estados dicen que no, y las operaciones fallan en vez de
//! fingir que se han hecho. Es la diferencia entre que `soso-llm` caiga al
//! camino de CPU y que crea haber calculado algo en una tarjeta inexistente.

pub fn notify_boot0(_boot0: u32, _device_id: u16) {}

pub fn gsp_ready() -> bool {
    false
}

pub fn gsp_phase() -> &'static str {
    "sin-nouveau"
}

pub fn vram_total() -> u64 {
    0
}

pub fn gpu_name() -> &'static str {
    ""
}

pub fn device_vram_free() -> u64 {
    0
}

pub fn device_vram_pool_free() -> u64 {
    0
}

pub fn device_g6_pt_free() -> u32 {
    0
}

pub fn device_bufs_ready() -> bool {
    false
}

pub fn device_buf_alloc(_size: u64) -> Result<u64, ()> {
    Err(())
}

pub fn device_buf_upload_at(_va: u64, _offset: u64, _data: &[u8]) -> Result<(), ()> {
    Err(())
}

/// # Safety
/// Sin GPU no escribe nada.
pub unsafe fn device_buf_download_rect(
    _va: u64,
    _offset: u64,
    _src_pitch: u32,
    _dst: *mut u8,
    _dst_pitch: u32,
    _line_bytes: u32,
    _lines: u32,
) -> Result<(), ()> {
    Err(())
}

pub fn device_buf_upload_rect(
    _va: u64,
    _offset: u64,
    _dst_pitch: u32,
    _data: &[u8],
    _line_bytes: u32,
) -> Result<(), ()> {
    Err(())
}

pub fn device_buf_download_at(_va: u64, _offset: u64, _out: &mut [u8]) -> Result<(), ()> {
    Err(())
}

pub fn device_buf_upload_dma(
    _va: u64,
    _offset: u64,
    _phys: &[u64],
    _src_off: u32,
    _size: u64,
) -> Result<(), super::DmaUploadError> {
    Err(super::DmaUploadError::Rejected)
}

pub fn device_buf_download_dma(
    _src_va: u64,
    _src_offset: u64,
    _phys: &[u64],
    _dst_off: u32,
    _size: u64,
) -> Result<(), ()> {
    Err(())
}

pub fn device_buf_free(_va: u64) -> Result<(), ()> {
    Err(())
}

pub fn gsp_fini() -> bool {
    false
}

pub fn submit_saxpy(_a: f32, _x: &[f32], _y: &mut [f32]) -> Result<bool, ()> {
    Err(())
}

pub fn submit_matvec_f32(
    _w: &[f32],
    _rows: usize,
    _cols: usize,
    _x: &[f32],
    _y: &mut [f32],
) -> Result<bool, ()> {
    Err(())
}

pub fn submit_matvec_resident(
    _w_va: u64,
    _rows: usize,
    _cols: usize,
    _x: &[f32],
    _y: &mut [f32],
) -> Result<bool, ()> {
    Err(())
}

pub fn grafo(_op: u32, _a: u32, _b: u32, _c: u32, _params: &[u64], _out: &mut u64) -> Result<i32, ()> {
    Err(())
}

pub fn grafo_io_va() -> u64 {
    0
}

pub fn submit_gdn_paso(_estado_va: u64, _entrada: &[f32], _n_k: usize, _n_v: usize, _d: usize, _salida: &mut [f32]) -> Result<bool, ()> {
    Err(())
}

pub fn submit_matvec_multi(
    _w_va: &[u64],
    _dtypes: &[u32],
    _rows: &[u32],
    _cols: usize,
    _x: &[f32],
    _y: &mut [f32],
) -> Result<bool, ()> {
    Err(())
}

pub fn submit_matmul_q_resident(
    _w_va: u64,
    _dtype: u8,
    _rows: usize,
    _cols: usize,
    _n: usize,
    _x: &[f32],
    _y: &mut [f32],
) -> Result<bool, ()> {
    Err(())
}

pub fn submit_matvec_q_resident(
    _w_va: u64,
    _dtype: u8,
    _rows: usize,
    _cols: usize,
    _x: &[f32],
    _y: &mut [f32],
) -> Result<bool, ()> {
    Err(())
}

pub fn submit_matmul_resident(
    _w_va: u64,
    _rows: usize,
    _cols: usize,
    _n: usize,
    _x: &[f32],
    _y: &mut [f32],
) -> Result<bool, ()> {
    Err(())
}

pub fn submit_gprim(
    _rt_va: u64,
    _pitch_px: u32,
    _w: u32,
    _h: u32,
    _fmt: u32,
    _prims: &[u8],
    _psf: &[u8],
    _cells: &[u8],
) -> Result<bool, ()> {
    Err(())
}

pub fn submit_softmax_rows(_x: &mut [f32], _rows: usize, _cols: usize) -> Result<bool, ()> {
    Err(())
}

pub fn submit_layernorm_rows(
    _x: &mut [f32],
    _weight: &[f32],
    _bias: &[f32],
    _rows: usize,
    _cols: usize,
    _eps: f32,
) -> Result<bool, ()> {
    Err(())
}

pub fn wait_fence(_sem_slot: u32) -> Result<(), ()> {
    Err(())
}

pub fn batch_begin() {}

pub fn batch_end() {}

pub fn enqueue_matvec_resident(
    _w_va: u64,
    _rows: usize,
    _cols: usize,
    _x: &[f32],
    _y_va: u64,
    _sem_slot: u32,
) -> Result<(), ()> {
    Err(())
}

pub fn submit_rmsnorm_rows(
    _x: &mut [f32],
    _weight: &[f32],
    _rows: usize,
    _cols: usize,
    _eps: f32,
) -> Result<bool, ()> {
    Ok(false)
}

pub fn enqueue_matvec_q_resident(
    _w_va: u64,
    _dtype: u8,
    _rows: usize,
    _cols: usize,
    _x: &[f32],
    _y_va: u64,
    _sem_slot: u32,
) -> Result<(), ()> {
    Err(())
}

pub fn gfx3d_ready() -> bool {
    false
}

pub fn matvec_iq_ready() -> bool {
    false
}

pub fn nvdisp_ready() -> bool {
    false
}

pub fn nvdisp_present(
    _rt_va: u64,
    _pitch: u32,
    _pres_x: u32,
    _pres_y: u32,
    _pres_w: u32,
    _pres_h: u32,
    _full_frame: bool,
) -> Result<(), ()> {
    Err(())
}

pub fn submit_rt_fill(_rt_va: u64, _width: u32, _height: u32, _pitch: u32, _rgba: u32) -> Result<(), ()> {
    Err(())
}

pub fn submit_3d_clear(
    _rt_va: u64,
    _width: u32,
    _height: u32,
    _pitch: u32,
    _rgba: u32,
) -> Result<bool, ()> {
    Err(())
}

pub fn submit_3d_blit_tex(
    _rt_va: u64,
    _rt_pitch: u32,
    _dx: u32,
    _dy: u32,
    _tex_va: u64,
    _tex_pitch: u32,
    _width: u32,
    _height: u32,
) -> Result<bool, ()> {
    Err(())
}

pub fn init_module() -> i32 {
    -1
}
