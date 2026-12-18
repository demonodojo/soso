//! Puente Rust ↔ nouveau-lx (GSP + compute G4/G5/G6).

use core::ffi::c_void;

unsafe extern "C" {
    fn lx_nouveau_gsp_is_ready() -> i32;
    fn lx_nouveau_gsp_phase() -> *const u8;
    fn lx_nouveau_compute_saxpy(a: f32, x: *const f32, y: *mut f32, n: u32) -> i32;
    fn lx_nouveau_compute_matvec_f32(
        w: *const f32,
        rows: u32,
        cols: u32,
        x: *const f32,
        y: *mut f32,
    ) -> i32;
    fn lx_nouveau_compute_matvec_resident(
        w_va: u64,
        rows: u32,
        cols: u32,
        x: *const f32,
        y: *mut f32,
    ) -> i32;
    fn lx_nouveau_compute_matvec_q_resident(
        w_va: u64,
        dtype: u32,
        rows: u32,
        cols: u32,
        x: *const f32,
        y: *mut f32,
    ) -> i32;
    fn lx_nouveau_compute_matvec_multi(
        w_va: *const u64,
        dtypes: *const u32,
        rows: *const u32,
        n: u32,
        cols: u32,
        x: *const f32,
        y: *mut f32,
    ) -> i32;
    fn lx_nouveau_compute_grafo(op: u32, a: u32, b: u32, c: u32, params: *const u64, np: u32, out: *mut u64) -> i32;
    fn lx_nouveau_compute_grafo_io_va() -> u64;
    fn lx_nouveau_compute_gdn_paso(
        estado_va: u64,
        entrada: *const f32,
        n_k: u32,
        n_v: u32,
        d: u32,
        salida: *mut f32,
    ) -> i32;
    fn lx_nouveau_compute_matmul_q_resident(
        w_va: u64,
        dtype: u32,
        rows: u32,
        cols: u32,
        n: u32,
        x: *const f32,
        y: *mut f32,
    ) -> i32;
    fn lx_nouveau_compute_matmul_resident(
        w_va: u64,
        rows: u32,
        cols: u32,
        n: u32,
        x: *const f32,
        y: *mut f32,
    ) -> i32;
    fn lx_nouveau_compute_gprim(
        rt_va: u64,
        pitch_px: u32,
        w: u32,
        h: u32,
        fmt: u32,
        prims: *const u8,
        nprims: u32,
        psf: *const u8,
        psf_len: u32,
        cells: *const u8,
        ncells: u32,
    ) -> i32;
    fn lx_nouveau_compute_softmax_rows(x: *mut f32, rows: u32, cols: u32) -> i32;
    fn lx_nouveau_compute_layernorm_rows(
        x: *mut f32,
        weight: *const f32,
        bias: *const f32,
        rows: u32,
        cols: u32,
        eps: f32,
    ) -> i32;
    fn lx_nouveau_compute_rmsnorm_rows(
        x: *mut f32,
        weight: *const f32,
        rows: u32,
        cols: u32,
        eps: f32,
    ) -> i32;
    fn lx_nouveau_compute_wait(sem_slot: u32) -> i32;
    fn lx_nouveau_compute_batch_begin();
    fn lx_nouveau_compute_batch_end();
    fn lx_nouveau_enqueue_matvec_resident(
        w_va: u64,
        rows: u32,
        cols: u32,
        x: *const f32,
        y_va: u64,
        sem_slot: u32,
    ) -> i32;
    fn lx_nouveau_enqueue_matvec_q_resident(
        w_va: u64,
        dtype: u32,
        rows: u32,
        cols: u32,
        x: *const f32,
        y_va: u64,
        sem_slot: u32,
    ) -> i32;
    fn lx_nouveau_vram_total() -> u64;
    fn lx_nouveau_gpu_name() -> *const u8;
    fn lx_nouveau_device_buf_alloc(size: u64) -> u64;
    fn lx_nouveau_device_bufs_ready() -> i32;
    // `lx_nouveau_device_buf_upload` (sin offset) existe en la capa C y la usa el
    // hostcheck; desde aquí siempre se sube con offset, aunque sea 0.
    fn lx_nouveau_device_buf_upload_at(
        va: u64,
        offset: u64,
        src: *const c_void,
        size: u64,
    ) -> i32;
    fn lx_nouveau_device_buf_download_rect(
        va: u64,
        offset: u64,
        src_pitch: u32,
        dst: *mut c_void,
        dst_pitch: u32,
        line_bytes: u32,
        lines: u32,
    ) -> i32;
    fn lx_nouveau_device_buf_upload_rect(
        va: u64,
        offset: u64,
        dst_pitch: u32,
        src: *const c_void,
        line_bytes: u32,
        lines: u32,
    ) -> i32;
    fn lx_nouveau_device_buf_download_at(
        va: u64,
        offset: u64,
        dst: *mut c_void,
        size: u64,
    ) -> i32;
    fn lx_nouveau_device_buf_upload_dma(
        va: u64,
        offset: u64,
        phys: *const u64,
        npages: u32,
        src_off: u32,
        size: u64,
    ) -> i32;
    fn lx_nouveau_device_buf_download_dma(
        src_va: u64,
        src_offset: u64,
        phys: *const u64,
        npages: u32,
        dst_off: u32,
        size: u64,
    ) -> i32;
    fn lx_nouveau_device_buf_free(va: u64) -> i32;
    fn lx_nouveau_device_vram_free() -> u64;
    fn lx_nouveau_device_pool_free() -> u64;
    fn lx_nouveau_device_pt_free() -> u32;
    fn lx_nouveau_set_boot0(boot0: u32, device_id: u32);
    fn lx_nouveau_gsp_fini() -> i32;
    fn lx_nouveau_gfx3d_ready() -> i32;
    fn lx_nouveau_matvec_iq_ready() -> i32;
    fn lx_nouveau_nvdisp_ready() -> i32;
    fn lx_nouveau_nvdisp_present(
        rt_va: u64,
        pitch: u32,
        pres_x: u32,
        pres_y: u32,
        pres_w: u32,
        pres_h: u32,
        full_frame: i32,
    ) -> i32;
    fn lx_nouveau_gfx3d_clear(
        rt_va: u64,
        width: u32,
        height: u32,
        pitch: u32,
        rgba: u32,
    ) -> i32;
    fn lx_nouveau_gfx_rt_fill(
        rt_va: u64,
        width: u32,
        height: u32,
        pitch: u32,
        rgba: u32,
    ) -> i32;
    fn lx_nouveau_gfx3d_blit_tex(
        rt_va: u64,
        rt_pitch: u32,
        dx: u32,
        dy: u32,
        tex_va: u64,
        tex_pitch: u32,
        width: u32,
        height: u32,
    ) -> i32;
}

pub fn notify_boot0(boot0: u32, device_id: u16) {
    unsafe {
        lx_nouveau_set_boot0(boot0, device_id as u32);
    }
}

pub fn gsp_ready() -> bool {
    unsafe { lx_nouveau_gsp_is_ready() != 0 }
}

pub fn gsp_phase() -> &'static str {
    unsafe {
        let p = lx_nouveau_gsp_phase();
        if p.is_null() {
            return "?";
        }
        let mut len = 0usize;
        while *p.add(len) != 0 && len < 32 {
            len += 1;
        }
        core::str::from_utf8(core::slice::from_raw_parts(p, len)).unwrap_or("?")
    }
}

pub fn vram_total() -> u64 {
    unsafe { lx_nouveau_vram_total() }
}

pub fn gpu_name() -> &'static str {
    unsafe {
        let p = lx_nouveau_gpu_name();
        if p.is_null() || *p == 0 {
            return "";
        }
        let mut len = 0usize;
        while *p.add(len) != 0 && len < 64 {
            len += 1;
        }
        core::str::from_utf8(core::slice::from_raw_parts(p, len)).unwrap_or("")
    }
}

pub fn device_vram_free() -> u64 {
    unsafe { lx_nouveau_device_vram_free() }
}

pub fn device_vram_pool_free() -> u64 {
    unsafe { lx_nouveau_device_pool_free() }
}

pub fn device_g6_pt_free() -> u32 {
    unsafe { lx_nouveau_device_pt_free() }
}

/// ¿El pool de búferes en VRAM existe? Más estricto que `gsp_ready()`, que es
/// cierto con el GSP arrancado aunque no haya llegado a haber canal ni CE.
pub fn device_bufs_ready() -> bool {
    unsafe { lx_nouveau_device_bufs_ready() != 0 }
}

pub fn device_buf_alloc(size: u64) -> Result<u64, ()> {
    let va = unsafe { lx_nouveau_device_buf_alloc(size) };
    if va == 0 {
        Err(())
    } else {
        Ok(va)
    }
}

/// Sube `data` a `offset` bytes del principio del búfer. `offset` múltiplo de
/// página; el último trozo puede no serlo.
pub fn device_buf_upload_at(va: u64, offset: u64, data: &[u8]) -> Result<(), ()> {
    if data.is_empty() {
        return Ok(());
    }
    let rc = unsafe {
        lx_nouveau_device_buf_upload_at(va, offset, data.as_ptr().cast(), data.len() as u64)
    };
    if rc < 0 { Err(()) } else { Ok(()) }
}

/// `lines` filas de `line_bytes` desde `va + offset` (con `src_pitch`) a la
/// dirección del kernel `dst` con `dst_pitch`; el origen no tiene que estar
/// alineado.
///
/// # Safety
/// `dst` debe ser escribible en `(lines - 1) * dst_pitch + line_bytes` bytes.
pub unsafe fn device_buf_download_rect(
    va: u64,
    offset: u64,
    src_pitch: u32,
    dst: *mut u8,
    dst_pitch: u32,
    line_bytes: u32,
    lines: u32,
) -> Result<(), ()> {
    let rc = unsafe {
        lx_nouveau_device_buf_download_rect(
            va, offset, src_pitch, dst.cast(), dst_pitch, line_bytes, lines,
        )
    };
    if rc < 0 { Err(()) } else { Ok(()) }
}

/// Filas empaquetadas de `line_bytes` a `va + offset` con `dst_pitch` (blit 2D
/// del CE; el destino no tiene que estar alineado).
pub fn device_buf_upload_rect(
    va: u64,
    offset: u64,
    dst_pitch: u32,
    data: &[u8],
    line_bytes: u32,
) -> Result<(), ()> {
    if data.is_empty() || line_bytes == 0 || data.len() % line_bytes as usize != 0 {
        return Err(());
    }
    let lines = (data.len() / line_bytes as usize) as u32;
    let rc = unsafe {
        lx_nouveau_device_buf_upload_rect(va, offset, dst_pitch, data.as_ptr().cast(), line_bytes, lines)
    };
    if rc < 0 { Err(()) } else { Ok(()) }
}

/// Lee `out.len()` bytes de la VRAM desde `offset` (alineado a página),
/// rebotando por el scratch de sysmem de la capa C.
pub fn device_buf_download_at(va: u64, offset: u64, out: &mut [u8]) -> Result<(), ()> {
    if out.is_empty() {
        return Ok(());
    }
    let rc = unsafe {
        lx_nouveau_device_buf_download_at(va, offset, out.as_mut_ptr().cast(), out.len() as u64)
    };
    if rc < 0 { Err(()) } else { Ok(()) }
}

/// Sube `size` bytes a `offset` **sin copia de CPU**: `phys` son las páginas del
/// origen, que la capa C mapea en el espacio de la GPU para que el CE lea de
/// ellas. `src_off` es lo que le sobra al origen para caer en frontera de página
/// (el payload de un shard empieza en el byte 64, así que casi nunca es 0).
/// `Err` significa «no se cumplía algo y no se ha tocado el CE», así que el
/// llamante puede rebotar por `device_buf_upload_at`.
pub fn device_buf_upload_dma(
    va: u64,
    offset: u64,
    phys: &[u64],
    src_off: u32,
    size: u64,
) -> Result<(), super::DmaUploadError> {
    if phys.is_empty() || size == 0 || src_off >= 4096 {
        return Err(super::DmaUploadError::Rejected);
    }
    let rc = unsafe {
        lx_nouveau_device_buf_upload_dma(
            va,
            offset,
            phys.as_ptr(),
            phys.len() as u32,
            src_off,
            size,
        )
    };
    match rc {
        0 => Ok(()),
        -1 => Err(super::DmaUploadError::Rejected),
        _ => Err(super::DmaUploadError::Uncertain),
    }
}

/// CE VRAM → páginas físicas del shadow del GOP (F1 `GPRES`).
pub fn device_buf_download_dma(
    src_va: u64,
    src_offset: u64,
    phys: &[u64],
    dst_off: u32,
    size: u64,
) -> Result<(), ()> {
    if phys.is_empty() || size == 0 || dst_off >= 4096 {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_device_buf_download_dma(
            src_va,
            src_offset,
            phys.as_ptr(),
            phys.len() as u32,
            dst_off,
            size,
        )
    };
    if rc < 0 { Err(()) } else { Ok(()) }
}

pub fn device_buf_free(va: u64) -> Result<(), ()> {
    if unsafe { lx_nouveau_device_buf_free(va) } < 0 {
        Err(())
    } else {
        Ok(())
    }
}

/// Apaga GSP-RM y deja la GPU sin DMA. **Sin vuelta atrás** en este arranque:
/// tras esto `gsp_ready()` es falso y el cómputo cae a CPU.
///
/// Hay que llamarlo antes de que el host suelte la tarjeta. Un reset de
/// vfio-pci sobre un GSP vivo colgó el host el 2026-07-25 (ver `gsp_fini.h`).
pub fn gsp_fini() -> bool {
    unsafe { lx_nouveau_gsp_fini() == 0 }
}

pub fn gfx3d_ready() -> bool {
    unsafe { lx_nouveau_gfx3d_ready() != 0 }
}

/// `MATVQ` con i-quants y Q5_K se ejecuta en la GPU (kernel `matvec_iq` + tablas en VRAM).
pub fn matvec_iq_ready() -> bool {
    unsafe { lx_nouveau_matvec_iq_ready() != 0 }
}

pub fn nvdisp_ready() -> bool {
    unsafe { lx_nouveau_nvdisp_ready() != 0 }
}

/// N5: VRAM compositor RT → FB scanout (sin shadow GOP).
pub fn nvdisp_present(
    rt_va: u64,
    pitch: u32,
    pres_x: u32,
    pres_y: u32,
    pres_w: u32,
    pres_h: u32,
    full_frame: bool,
) -> Result<(), ()> {
    if rt_va == 0 || pitch == 0 || pres_w == 0 || pres_h == 0 {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_nvdisp_present(
            rt_va,
            pitch,
            pres_x,
            pres_y,
            pres_w,
            pres_h,
            if full_frame { 1 } else { 0 },
        )
    };
    if rc < 0 {
        Err(())
    } else {
        Ok(())
    }
}

pub fn submit_3d_clear(
    rt_va: u64,
    width: u32,
    height: u32,
    pitch: u32,
    rgba: u32,
) -> Result<bool, ()> {
    if rt_va == 0 || width == 0 || height == 0 || pitch == 0 {
        return Err(());
    }
    let rc = unsafe { lx_nouveau_gfx3d_clear(rt_va, width, height, pitch, rgba) };
    if rc < 0 {
        Err(())
    } else {
        Ok(rc != 0)
    }
}

/// Borra el render target del compositor con el CE (no con el motor 3D).
pub fn submit_rt_fill(rt_va: u64, width: u32, height: u32, pitch: u32, rgba: u32) -> Result<(), ()> {
    if rt_va == 0 || width == 0 || height == 0 || pitch == 0 {
        return Err(());
    }
    if unsafe { lx_nouveau_gfx_rt_fill(rt_va, width, height, pitch, rgba) } < 0 {
        Err(())
    } else {
        Ok(())
    }
}

/// F2: rectángulo de textura A8B8G8R8 en el render target (CE pitched blit).
pub fn submit_3d_blit_tex(
    rt_va: u64,
    rt_pitch: u32,
    dx: u32,
    dy: u32,
    tex_va: u64,
    tex_pitch: u32,
    width: u32,
    height: u32,
) -> Result<bool, ()> {
    if rt_va == 0 || tex_va == 0 || width == 0 || height == 0 || rt_pitch == 0 || tex_pitch == 0
    {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_gfx3d_blit_tex(rt_va, rt_pitch, dx, dy, tex_va, tex_pitch, width, height)
    };
    if rc < 0 {
        Err(())
    } else {
        Ok(rc != 0)
    }
}

pub fn submit_saxpy(a: f32, x: &[f32], y: &mut [f32]) -> Result<bool, ()> {
    if x.len() != y.len() || x.is_empty() {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_compute_saxpy(a, x.as_ptr(), y.as_mut_ptr(), x.len() as u32)
    };
    if rc < 0 {
        Err(())
    } else {
        Ok(rc > 0)
    }
}

pub fn submit_matvec_f32(w: &[f32], rows: usize, cols: usize, x: &[f32], y: &mut [f32]) -> Result<bool, ()> {
    if w.len() != rows * cols || x.len() != cols || y.len() != rows {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_compute_matvec_f32(
            w.as_ptr(),
            rows as u32,
            cols as u32,
            x.as_ptr(),
            y.as_mut_ptr(),
        )
    };
    if rc < 0 {
        Err(())
    } else {
        Ok(rc > 0)
    }
}

pub fn submit_matvec_resident(
    w_va: u64,
    rows: usize,
    cols: usize,
    x: &[f32],
    y: &mut [f32],
) -> Result<bool, ()> {
    if w_va == 0 || x.len() != cols || y.len() != rows {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_compute_matvec_resident(
            w_va,
            rows as u32,
            cols as u32,
            x.as_ptr(),
            y.as_mut_ptr(),
        )
    };
    if rc < 0 {
        Err(())
    } else {
        Ok(rc > 0)
    }
}

/// Matriz **cuantizada** residente en VRAM: el kernel SASS decodifica los bloques
/// al multiplicar, así que en la tarjeta viven los bytes del shard tal cual (8×
/// menos VRAM y 8× menos ancho de banda por token que el plano f32).
pub fn submit_matvec_q_resident(
    w_va: u64,
    dtype: u8,
    rows: usize,
    cols: usize,
    x: &[f32],
    y: &mut [f32],
) -> Result<bool, ()> {
    if w_va == 0 || x.len() != cols || y.len() != rows {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_compute_matvec_q_resident(
            w_va,
            dtype as u32,
            rows as u32,
            cols as u32,
            x.as_ptr(),
            y.as_mut_ptr(),
        )
    };
    if rc < 0 { Err(()) } else { Ok(rc > 0) }
}

/// Varios matvec residentes con la misma `x` y una sola espera. `dtypes[i]` = 0 es
/// f32; `y` recibe las salidas seguidas (`rows[0]`, `rows[1]`…).
pub fn submit_matvec_multi(
    w_va: &[u64],
    dtypes: &[u32],
    rows: &[u32],
    cols: usize,
    x: &[f32],
    y: &mut [f32],
) -> Result<bool, ()> {
    let n = w_va.len();
    let total: usize = rows.iter().map(|&r| r as usize).sum();
    if n == 0 || dtypes.len() != n || rows.len() != n || x.len() != cols || y.len() != total {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_compute_matvec_multi(
            w_va.as_ptr(),
            dtypes.as_ptr(),
            rows.as_ptr(),
            n as u32,
            cols as u32,
            x.as_ptr(),
            y.as_mut_ptr(),
        )
    };
    if rc < 0 { Err(()) } else { Ok(rc > 0) }
}

/// Grafo de decode: una operación (ver `lx_nouveau_submit_grafo`). Devuelve lo que devuelve el driver (≥ 0) y en
/// `out` el puntero de la ventana de E/S cuando `op` = 5.
pub fn grafo(op: u32, a: u32, b: u32, c: u32, params: &[u64], out: &mut u64) -> Result<i32, ()> {
    let rc = unsafe { lx_nouveau_compute_grafo(op, a, b, c, params.as_ptr(), params.len() as u32, out) };
    if rc < 0 { Err(()) } else { Ok(rc) }
}

/// VA de GPU de la ventana de E/S del grafo.
pub fn grafo_io_va() -> u64 {
    unsafe { lx_nouveau_compute_grafo_io_va() }
}

/// Un paso de la recurrencia GDN con el estado (`n_v·d·d` f32) residente en `estado_va`.
/// `entrada`: q·k (`n_k·d` cada uno) · v (`n_v·d`) · decay · beta (`n_v`); `salida`: `n_v·d`.
pub fn submit_gdn_paso(estado_va: u64, entrada: &[f32], n_k: usize, n_v: usize, d: usize, salida: &mut [f32]) -> Result<bool, ()> {
    if estado_va == 0 || entrada.len() != (2 * n_k + n_v) * d + 2 * n_v || salida.len() != n_v * d {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_compute_gdn_paso(estado_va, entrada.as_ptr(), n_k as u32, n_v as u32, d as u32, salida.as_mut_ptr())
    };
    if rc < 0 { Err(()) } else { Ok(rc > 0) }
}

/// `n` vectores contra una matriz cuantizada residente, decodificándola una vez por
/// tanda (prefill). `x` e `y` van seguidos por vector.
pub fn submit_matmul_q_resident(
    w_va: u64,
    dtype: u8,
    rows: usize,
    cols: usize,
    n: usize,
    x: &[f32],
    y: &mut [f32],
) -> Result<bool, ()> {
    if w_va == 0 || n == 0 || x.len() != cols * n || y.len() != rows * n {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_compute_matmul_q_resident(
            w_va,
            dtype as u32,
            rows as u32,
            cols as u32,
            n as u32,
            x.as_ptr(),
            y.as_mut_ptr(),
        )
    };
    if rc < 0 { Err(()) } else { Ok(rc > 0) }
}

pub fn submit_matmul_resident(
    w_va: u64,
    rows: usize,
    cols: usize,
    n: usize,
    x: &[f32],
    y: &mut [f32],
) -> Result<bool, ()> {
    if w_va == 0 || x.len() != cols * n || y.len() != rows * n {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_compute_matmul_resident(
            w_va,
            rows as u32,
            cols as u32,
            n as u32,
            x.as_ptr(),
            y.as_mut_ptr(),
        )
    };
    if rc < 0 { Err(()) } else { Ok(rc > 0) }
}

/// Escena de primitivas 2D (GPRIM) sobre un render target residente. `Ok(true)` si la ejecutó la
/// GPU; `Err` si no se pudo (el llamante dibuja en CPU).
pub fn submit_gprim(
    rt_va: u64,
    pitch_px: u32,
    w: u32,
    h: u32,
    fmt: u32,
    prims: &[u8],
    psf: &[u8],
    cells: &[u8],
) -> Result<bool, ()> {
    if rt_va == 0 || prims.is_empty() || prims.len() % 64 != 0 || cells.len() % 12 != 0 {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_compute_gprim(
            rt_va,
            pitch_px,
            w,
            h,
            fmt,
            prims.as_ptr(),
            (prims.len() / 64) as u32,
            psf.as_ptr(),
            psf.len() as u32,
            cells.as_ptr(),
            (cells.len() / 12) as u32,
        )
    };
    if rc < 0 { Err(()) } else { Ok(rc > 0) }
}

pub fn submit_softmax_rows(x: &mut [f32], rows: usize, cols: usize) -> Result<bool, ()> {
    if x.len() != rows * cols {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_compute_softmax_rows(x.as_mut_ptr(), rows as u32, cols as u32)
    };
    if rc < 0 { Err(()) } else { Ok(rc > 0) }
}

pub fn submit_layernorm_rows(
    x: &mut [f32],
    weight: &[f32],
    bias: &[f32],
    rows: usize,
    cols: usize,
    eps: f32,
) -> Result<bool, ()> {
    if x.len() != rows * cols || weight.len() != cols || bias.len() != cols {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_compute_layernorm_rows(
            x.as_mut_ptr(),
            weight.as_ptr(),
            bias.as_ptr(),
            rows as u32,
            cols as u32,
            eps,
        )
    };
    if rc < 0 { Err(()) } else { Ok(rc > 0) }
}

pub fn wait_fence(sem_slot: u32) -> Result<(), ()> {
    let rc = unsafe { lx_nouveau_compute_wait(sem_slot) };
    if rc < 0 { Err(()) } else { Ok(()) }
}

pub fn batch_begin() {
    unsafe { lx_nouveau_compute_batch_begin() };
}

pub fn batch_end() {
    unsafe { lx_nouveau_compute_batch_end() };
}

pub fn submit_rmsnorm_rows(
    x: &mut [f32],
    weight: &[f32],
    rows: usize,
    cols: usize,
    eps: f32,
) -> Result<bool, ()> {
    if x.len() != rows * cols || weight.len() != cols {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_compute_rmsnorm_rows(
            x.as_mut_ptr(),
            weight.as_ptr(),
            rows as u32,
            cols as u32,
            eps,
        )
    };
    if rc < 0 { Err(()) } else { Ok(rc > 0) }
}

pub fn enqueue_matvec_resident(
    w_va: u64,
    rows: usize,
    cols: usize,
    x: &[f32],
    y_va: u64,
    sem_slot: u32,
) -> Result<(), ()> {
    if w_va == 0 || y_va == 0 || x.len() != cols {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_enqueue_matvec_resident(
            w_va,
            rows as u32,
            cols as u32,
            x.as_ptr(),
            y_va,
            sem_slot,
        )
    };
    if rc < 0 { Err(()) } else { Ok(()) }
}

pub fn enqueue_matvec_q_resident(
    w_va: u64,
    dtype: u8,
    rows: usize,
    cols: usize,
    x: &[f32],
    y_va: u64,
    sem_slot: u32,
) -> Result<(), ()> {
    if w_va == 0 || y_va == 0 || x.len() != cols {
        return Err(());
    }
    let rc = unsafe {
        lx_nouveau_enqueue_matvec_q_resident(
            w_va,
            dtype as u32,
            rows as u32,
            cols as u32,
            x.as_ptr(),
            y_va,
            sem_slot,
        )
    };
    if rc < 0 { Err(()) } else { Ok(()) }
}

#[allow(dead_code)]
pub fn init_module() -> i32 {
    unsafe extern "C" {
        fn lx_nouveau_init_module() -> i32;
    }
    unsafe { lx_nouveau_init_module() }
}
