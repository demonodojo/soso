//! Decode de un token entero en la GPU (grafo residente) para Qwen3.5/3.6 (GDN + atención con puerta + MoE): construcción del plan a
//! partir del modelo y gestión de la sesión (estado GDN y KV en el dispositivo mientras dura la generación).

use super::*;
use alloc::format;
use crate::gpu::{CapaDec, CompartidoDec, DecodePlan, EstadoCapaDec, GatedDec, GdnDec, MatDec, MoeDec, VistaCruda};
use sosomodel::layout::DTYPE_F32;

/// Estado del decode en GPU dentro del `Runtime`.
#[derive(Default)]
pub struct DecGpu {
    /// `Some(true)` = preparado; `Some(false)` = rechazado (no se reintenta).
    pub preparado: Option<bool>,
    /// El estado GDN y el KV están en el dispositivo y el host está desfasado.
    pub sesion: bool,
    /// `logits_buf` ya tiene los logits del último token (lo consume `logits_gpu`).
    pub logits_listos: bool,
    pub ffn: Vec<usize>,
    pub kv_dims: Vec<usize>,
    pub kv_rows: Vec<u16>,
    /// KV que el prefill dejó en el dispositivo sin bajar (desde esta posición): se baja al cerrar la sesión, junto con el de los
    /// tokens de decode y en orden, para no retrasar el primer token. Mientras tanto el decode no añade sus filas al host.
    pub kv_pendiente: Option<usize>,
    /// Instantánea GDN del final del prompt guardada en la ranura del dispositivo (`decode_instantanea_copiar`): sus tokens. Se
    /// baja al host al cerrar la sesión.
    pub instantanea_pendiente: Option<Vec<u32>>,
}

fn crudo(source: &mut impl TensorSource, name: &str) -> Result<VistaCruda, ()> {
    let v = source.tensor_view(name)?;
    Ok(VistaCruda::de(&v))
}

fn crudo_f32(source: &mut impl TensorSource, name: &str) -> Result<VistaCruda, ()> {
    let c = crudo(source, name)?;
    if c.dtype != DTYPE_F32 {
        return Err(());
    }
    Ok(c)
}

fn mat(source: &mut impl TensorSource, name: String, rows: usize, cols: usize) -> Result<MatDec, ()> {
    let v = crudo(source, &name)?;
    if v.elems != rows * cols {
        return Err(());
    }
    Ok(MatDec { clave: name, v, rows, cols })
}

fn norma(source: &mut impl TensorSource, name: &str, n: usize) -> Result<Vec<f32>, ()> {
    let mut v = vec![0.0f32; n];
    source.load_f32(name, &mut v)?;
    Ok(v)
}

impl Runtime {
    /// ¿Se puede (y se quiere) hacer el decode en la GPU? `SOSO_DECODE_GPU=1` lo activa (con `std`), y el despacho
    /// puede pedirlo por su cuenta (`decode_por_defecto`, el backend nativo de soso).
    pub fn decode_gpu_posible(&self, gpu: &Option<&mut dyn crate::gpu::GpuDispatch>) -> bool {
        let por_defecto = gpu.as_ref().is_some_and(|g| g.decode_por_defecto());
        #[cfg(feature = "std")]
        let pedido = match std::env::var("SOSO_DECODE_GPU").as_deref() {
            Ok("1") => true,
            Ok("0") => false,
            _ => por_defecto,
        };
        #[cfg(not(feature = "std"))]
        let pedido = por_defecto;
        let backend = matches!(self.backend, Backend::Gpu | Backend::Auto);
        let disp = gpu.as_ref().is_some_and(|g| g.available());
        let kv_ok = self.kv.iter().all(|kv| kv.dtype == crate::kv::KvDtype::F16 && !kv.en_gpu);
        let ok = self.decode_gpu.preparado != Some(false) && pedido && backend && disp && self.hay_gdn() && kv_ok;
        #[cfg(feature = "std")]
        if pedido && !ok && self.decode_gpu.preparado != Some(false) {
            std::eprintln!("[decode GPU] no aplicable: preparado={:?} backend={backend} gpu={disp} gdn={} kv={kv_ok}", self.decode_gpu.preparado, self.hay_gdn());
        }
        ok
    }

    fn construir_plan_decode(&self, source: &mut impl TensorSource) -> Result<DecodePlan, ()> {
        let m = &self.manifest;
        let h = m.hidden_dim as usize;
        let vocab = m.vocab_size as usize;
        if !self.has_output_norm {
            return Err(());
        }
        let mut capas = Vec::new();
        for layer in 0..m.num_layers {
            let prefix = format!("L{layer:02}");
            let spec = m.layer(layer).cloned().ok_or(())?;
            let n_exp = m.effective_num_experts(layer) as usize;
            let top_k = m.effective_num_experts_per_tok(layer) as usize;
            // Sin expertos: FFN densa (Qwen3.6 27B), con su dimensión propia.
            let es_denso = n_exp == 0;
            let ffn = if es_denso { m.effective_ffn_dim(layer) as usize } else { m.effective_moe_ffn_dim(layer) as usize };
            if ffn == 0 || (!es_denso && (top_k == 0 || n_exp > 1024 || top_k > 16)) {
                return Err(());
            }
            let heads = m.effective_num_heads(layer) as usize;
            let kv_heads = m.effective_num_kv_heads(layer) as usize;
            let d = m.effective_head_dim(layer) as usize;
            let (mut gdn, mut gated, mut mats) = (None, None, Vec::new());
            match spec.attn_kind {
                AttnKind::Gdn => {
                    let (n_k, n_v) = (heads, kv_heads);
                    let kernel = spec.qk_rope_head_dim.max(1) as usize;
                    let qkv = 2 * n_k * d + n_v * d;
                    if d != 128 || n_v > 256 || kernel > 16 {
                        return Err(());
                    }
                    mats.push(mat(source, format!("{prefix}.attn_qkv"), qkv, h)?);
                    mats.push(mat(source, format!("{prefix}.attn_gate"), n_v * d, h)?);
                    mats.push(mat(source, format!("{prefix}.ssm_out"), h, n_v * d)?);
                    gdn = Some(GdnDec {
                        n_k,
                        n_v,
                        d,
                        kernel,
                        beta_w: crudo_f32(source, &format!("{prefix}.ssm_beta"))?,
                        alpha_w: crudo_f32(source, &format!("{prefix}.ssm_alpha"))?,
                        conv_w: crudo_f32(source, &format!("{prefix}.ssm_conv1d"))?,
                        dt: norma(source, &format!("{prefix}.ssm_dt"), n_v)?,
                        a: norma(source, &format!("{prefix}.ssm_a"), n_v)?,
                        norma: norma(source, &format!("{prefix}.ssm_norm"), d)?,
                    });
                }
                AttnKind::Gated => {
                    let rope_n = if spec.qk_rope_head_dim > 0 { spec.qk_rope_head_dim as usize } else { d };
                    if d != 256 || heads % kv_heads != 0 {
                        return Err(());
                    }
                    mats.push(mat(source, format!("{prefix}.attn_q"), 2 * heads * d, h)?);
                    mats.push(mat(source, format!("{prefix}.attn_k"), kv_heads * d, h)?);
                    mats.push(mat(source, format!("{prefix}.attn_v"), kv_heads * d, h)?);
                    mats.push(mat(source, format!("{prefix}.attn_output"), h, heads * d)?);
                    gated = Some(GatedDec {
                        heads,
                        kv_heads,
                        hd: d,
                        rope_n,
                        theta: m.rope_theta,
                        q_norm: norma(source, &format!("{prefix}.attn_q_norm"), d)?,
                        k_norm: norma(source, &format!("{prefix}.attn_k_norm"), d)?,
                    });
                }
                _ => return Err(()),
            }
            if es_denso {
                capas.push(CapaDec {
                    layer,
                    gdn,
                    gated,
                    norma_attn: norma(source, &format!("{prefix}.attn_norm"), h)?,
                    norma_ffn: norma(source, &format!("{prefix}.ffn_norm"), h)?,
                    mats,
                    denso: Some([
                        mat(source, format!("{prefix}.ffn_gate"), ffn, h)?,
                        mat(source, format!("{prefix}.ffn_up"), ffn, h)?,
                        mat(source, format!("{prefix}.ffn_down"), h, ffn)?,
                    ]),
                    moe: MoeDec {
                        router: VistaCruda { ptr: 0, len: 0, dtype: DTYPE_F32, elems: 0 },
                        n_exp: 0,
                        top_k: 0,
                        ffn,
                        expertos: Vec::new(),
                        compartido: None,
                    },
                });
                continue;
            }
            let mut expertos = Vec::with_capacity(n_exp);
            for e in 0..n_exp {
                let ep = format!("{prefix}.E{e:02}");
                expertos.push([
                    mat(source, format!("{ep}.ffn_gate"), ffn, h)?,
                    mat(source, format!("{ep}.ffn_up"), ffn, h)?,
                    mat(source, format!("{ep}.ffn_down"), h, ffn)?,
                ]);
            }
            let compartido = if spec.num_shared_experts > 0 {
                let ep = format!("{prefix}.S00");
                Some(CompartidoDec {
                    mats: [
                        mat(source, format!("{ep}.ffn_gate"), ffn, h)?,
                        mat(source, format!("{ep}.ffn_up"), ffn, h)?,
                        mat(source, format!("{ep}.ffn_down"), h, ffn)?,
                    ],
                    pg: crudo_f32(source, &format!("{prefix}.ffn_gate_inp_shexp"))?,
                })
            } else {
                None
            };
            capas.push(CapaDec {
                layer,
                gdn,
                gated,
                norma_attn: norma(source, &format!("{prefix}.attn_norm"), h)?,
                norma_ffn: norma(source, &format!("{prefix}.ffn_norm"), h)?,
                mats,
                denso: None,
                moe: MoeDec { router: crudo_f32(source, &format!("{prefix}.ffn_gate_inp"))?, n_exp, top_k, ffn, expertos, compartido },
            });
        }
        let name = if self.has_lm_head { "lm_head" } else { "embed" };
        Ok(DecodePlan {
            h,
            eps: m.rms_eps,
            norma_final: norma(source, "output_norm", h)?,
            lm_head: mat(source, name.into(), vocab, h)?,
            vocab,
            capas,
        })
    }

    /// Termina la sesión de decode en GPU: baja el estado GDN al host (el KV ya se fue añadiendo al host token a token).
    pub fn decode_gpu_cerrar(&mut self, gpu: &mut Option<&mut dyn crate::gpu::GpuDispatch>) {
        if !self.decode_gpu.sesion {
            return;
        }
        self.decode_gpu.sesion = false;
        self.decode_gpu.logits_listos = false;
        // Lo que se dejó para después, antes del estado final: el KV del prefill (y el del decode, que fue detrás) y la instantánea.
        if self.decode_gpu.kv_pendiente.is_some() && self.traer_kv_dec(self.pos, gpu).is_err() {
            // El host se queda sin esas filas: que nadie reutilice esta caché.
            self.olvidar_cache();
        }
        self.materializar_instantanea(gpu);
        if let Some(g) = gpu.as_deref_mut() {
            let mut estados = self.estados_dec(0);
            let _ = g.decode_bajar_estado(&mut estados);
        }
    }

    /// Baja la instantánea pendiente de la ranura del dispositivo y la guarda (usa los búferes de estado del host de paso: con la
    /// sesión abierta están atrasados, y al cerrarla se sobrescriben).
    pub(crate) fn materializar_instantanea(&mut self, gpu: &mut Option<&mut dyn crate::gpu::GpuDispatch>) {
        let Some(tokens) = self.decode_gpu.instantanea_pendiente.take() else {
            return;
        };
        let Some(g) = gpu.as_deref_mut() else {
            return;
        };
        let mut estados = self.estados_dec(0);
        if g.decode_instantanea_bajar(&mut estados).is_ok() {
            drop(estados);
            self.insertar_instantanea_gdn(&tokens);
        }
    }

    /// Descarta la sesión sin bajar nada (el host va a restaurar su propio estado).
    pub fn decode_gpu_descartar(&mut self) {
        if self.decode_gpu.kv_pendiente.take().is_some() {
            self.olvidar_cache();
        }
        self.decode_gpu.instantanea_pendiente = None;
        self.decode_gpu.sesion = false;
        self.decode_gpu.logits_listos = false;
    }

    fn estados_dec(&mut self, _pos: usize) -> Vec<EstadoCapaDec<'_>> {
        self.kv
            .iter_mut()
            .map(|kv| {
                let LayerKv { gdn_s, gdn_conv, k_f16, v_f16, gpu_kv_filas, .. } = kv;
                EstadoCapaDec { gdn_s, gdn_conv, k: k_f16, v: v_f16, filas_validas: gpu_kv_filas }
            })
            .collect()
    }

    /// Prepara el decode en GPU (una vez): conviene hacerlo **antes** del primer prefill, que si no llena la VRAM de expertos sueltos.
    pub fn decode_gpu_preparar(&mut self, source: &mut impl TensorSource, gpu: &mut Option<&mut dyn crate::gpu::GpuDispatch>) {
        if self.decode_gpu.preparado.is_none() {
            let ok = match self.construir_plan_decode(source) {
                Ok(plan) => {
                    self.decode_gpu.ffn = plan.capas.iter().map(|c| c.moe.ffn).collect();
                    self.decode_gpu.kv_dims = plan.capas.iter().map(|c| c.gated.as_ref().map_or(0, |g| g.kv_heads * g.hd)).collect();
                    gpu.as_deref_mut().is_some_and(|g| g.decode_preparar(&plan).unwrap_or(false))
                }
                Err(()) => false,
            };
            self.decode_gpu.preparado = Some(ok);
            if !ok {
                #[cfg(feature = "std")]
                std::eprintln!("[decode GPU] no disponible: se sigue en CPU");
            }
        }
    }

    /// Abre la sesión de decode si no lo está: sube el estado GDN y el KV que le falten al dispositivo.
    fn abrir_sesion_dec(&mut self, gpu: &mut Option<&mut dyn crate::gpu::GpuDispatch>) -> bool {
        if self.decode_gpu.sesion {
            return true;
        }
        // El estado GDN bueno puede estar en la GPU del decode capa a capa (`gdn_paso_residente`): primero a la CPU.
        if self.traer_gdn(gpu, true).is_err() {
            return false;
        }
        let pos = self.pos;
        let Some(g) = gpu.as_deref_mut() else {
            return false;
        };
        let mut estados = self.estados_dec(pos);
        if g.decode_subir_estado(&mut estados, pos).is_err() {
            return false;
        }
        self.decode_gpu.sesion = true;
        true
    }

    /// Con la sesión de decode abierta, el estado GDN del host está atrasado: lo baja sin cerrarla (para una instantánea).
    pub(crate) fn leer_estado_dec(&mut self, gpu: &mut Option<&mut dyn crate::gpu::GpuDispatch>) -> Result<(), ()> {
        if !self.decode_gpu.sesion {
            return Ok(());
        }
        let Some(g) = gpu.as_deref_mut() else {
            return Err(());
        };
        let mut estados = self.estados_dec(0);
        g.decode_leer_estado(&mut estados)
    }

    /// Las filas K/V `desde..self.pos` que el prefill del dispositivo escribió en su caché, al host (que sigue siendo la fuente de verdad
    /// del KV fuera de la sesión).
    fn traer_kv_dec(&mut self, desde: usize, gpu: &mut Option<&mut dyn crate::gpu::GpuDispatch>) -> Result<(), ()> {
        // Lo que quedara pendiente va antes: el host tiene el KV seguido hasta ahí.
        let desde = self.decode_gpu.kv_pendiente.take().map_or(desde, |p| p.min(desde));
        let hasta = self.pos;
        if hasta <= desde {
            return Ok(());
        }
        let g = gpu.as_deref_mut().ok_or(())?;
        let mut filas = core::mem::take(&mut self.decode_gpu.kv_rows);
        let r = g.decode_kv_leer(desde, hasta, &mut filas);
        if r.is_ok() {
            let n = hasta - desde;
            let mut off = 0usize;
            for (kv, &kd) in self.kv.iter_mut().zip(self.decode_gpu.kv_dims.iter()) {
                if kd == 0 {
                    continue;
                }
                kv.k_f16.extend_from_slice(&filas[off..off + n * kd]);
                kv.v_f16.extend_from_slice(&filas[off + n * kd..off + 2 * n * kd]);
                for _ in 0..n {
                    kv.mass.push(0.0);
                }
                kv.gpu_kv_filas = hasta;
                off += 2 * n * kd;
            }
        }
        self.decode_gpu.kv_rows = filas;
        r
    }

    /// Prefill de `prompt` en el grafo de prefill del dispositivo, de `decode_prefill_max()` tokens en `decode_prefill_max()` tokens, con
    /// la sesión de decode abierta (el estado se queda en la GPU para el decode que sigue). Devuelve cuántos tokens hizo: los que falten los
    /// hace quien llama por el camino de siempre (0 = no aplica). Al acabar, el KV nuevo ya está en el host y, si hizo todos, los logits
    /// del último en `logits_buf` (`logits_listos`). `Err` = falló a medias y no hay estado bueno en ningún sitio.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prefill_gpu_nativo(
        &mut self,
        source: &mut impl TensorSource,
        prompt: &[u32],
        gpu: &mut Option<&mut dyn crate::gpu::GpuDispatch>,
        ledger: &mut crate::generation::GenerationLedger,
        observer: &mut dyn crate::generation::GenerationObserver,
        cancel_slot: &mut Option<&mut crate::generation::GenCancel>,
        hash_context: Option<&[u32]>,
    ) -> Result<usize, ()> {
        let total = prompt.len();
        if total < 2 || !self.decode_gpu_posible(gpu) {
            return Ok(0);
        }
        self.decode_gpu_preparar(source, gpu);
        let tmax = gpu.as_deref().map_or(0, |g| g.decode_prefill_max());
        if self.decode_gpu.preparado != Some(true) || tmax == 0 || self.pos + total >= self.manifest.max_seq as usize {
            return Ok(0);
        }
        if !self.abrir_sesion_dec(gpu) {
            return Ok(0);
        }
        let h = self.manifest.hidden_dim as usize;
        let mut desde = self.pos;
        let mut hechos = 0usize;
        let mut embeds = vec![0.0f32; tmax * h];
        let mut fallo = false;
        'bloques: while hechos < total {
            let n = (total - hechos).min(tmax);
            for d in 1..=n {
                let at = crate::generation::GenCheckpoint::PrefillToken { done: hechos + d, total };
                if let Some(g) = cancel_slot.as_mut() {
                    if g.checkpoint(observer, ledger, at) {
                        break 'bloques;
                    }
                } else {
                    let _ = observer.cancel_at(at);
                }
            }
            for (j, &tok) in prompt[hechos..hechos + n].iter().enumerate() {
                self.embed_token(tok, source)?;
                embeds[j * h..(j + 1) * h].copy_from_slice(&self.hidden);
            }
            let Some(g) = gpu.as_deref_mut() else {
                break;
            };
            match g.decode_prefill(&embeds[..n * h], n, self.pos, &mut self.logits_buf) {
                Ok(true) => {}
                Ok(false) => break,
                Err(()) => {
                    fallo = true;
                    break;
                }
            }
            self.pos += n;
            self.tokens_en_bloque += n as u64;
            hechos += n;
            // Instantánea intermedia (cada `INTERVALO_INSTANTANEAS_GDN`): necesita el KV y el estado en el host.
            if self.pos >= self.proxima_marca_gdn && hash_context.is_some() && self.hay_gdn() {
                if self.traer_kv_dec(desde, gpu).is_err() {
                    fallo = true;
                    break;
                }
                desde = self.pos;
                self.instantanea_intermedia_gdn(hash_context, gpu);
            }
        }
        if fallo {
            // Se lanzó y no salió: el estado del dispositivo no vale y el del host está atrasado. Quien llama no puede seguir.
            self.decode_gpu_descartar();
            return Err(());
        }
        if hechos == total && self.pos > desde {
            // La sesión sigue en el decode: el KV se baja al cerrarla (`kv_pendiente`), no antes del primer token.
            self.decode_gpu.kv_pendiente = Some(self.decode_gpu.kv_pendiente.unwrap_or(desde).min(desde));
        } else if self.traer_kv_dec(desde, gpu).is_err() {
            self.decode_gpu_descartar();
            return Err(());
        }
        if hechos == total {
            self.decode_gpu.logits_listos = true;
        } else {
            // Lo que falta lo hace el camino de siempre, con el estado del host: que lo tenga.
            self.decode_gpu_cerrar(gpu);
        }
        Ok(hechos)
    }

    /// Un token de decode en la GPU: embedding en `self.hidden` → logits en `logits_buf`. `Ok(false)` = no se pudo (la CPU lo hace; la
    /// sesión queda cerrada).
    pub fn forward_token_gpu(
        &mut self,
        source: &mut impl TensorSource,
        parallel: Option<&dyn RowParallel>,
        gpu: &mut Option<&mut dyn crate::gpu::GpuDispatch>,
    ) -> Result<bool, ()> {
        self.decode_gpu_preparar(source, gpu);
        if self.decode_gpu.preparado != Some(true) {
            return Ok(false);
        }
        let h = self.manifest.hidden_dim as usize;
        let pos = self.pos;
        if pos + 1 >= self.manifest.max_seq as usize || self.hidden.len() != h {
            self.decode_gpu_cerrar(gpu);
            return Ok(false);
        }
        if !self.abrir_sesion_dec(gpu) {
            return Ok(false);
        }
        let g = match gpu.as_deref_mut() {
            Some(g) => g,
            None => return Ok(false),
        };
        let n_attn = self.decode_gpu.kv_dims.iter().filter(|&&d| d > 0).count();
        let kv_total: usize = self.decode_gpu.kv_dims.iter().sum();
        let mut kv_rows = core::mem::take(&mut self.decode_gpu.kv_rows);
        kv_rows.resize(2 * kv_total, 0);
        let _ = n_attn;
        let ffn = core::mem::take(&mut self.decode_gpu.ffn);
        let hidden = self.hidden.clone();
        let seq = Sequential;
        let par: &dyn RowParallel = parallel.unwrap_or(&seq);
        let mut cpu_moe = |capa: usize, xn: &[f32], idx: &[u32], wt: &[f32], out: &mut [f32]| -> Result<(), ()> {
            let ffn = ffn[capa];
            let prefix = format!("L{capa:02}");
            // Vistas en serie (la fuente no es compartible entre hilos) y luego un experto por hilo: sin barreras por matvec.
            let mut vistas: Vec<[(usize, usize, u8, usize); 3]> = Vec::with_capacity(idx.len());
            for &e in idx {
                let mut v = [(0usize, 0usize, 0u8, 0usize); 3];
                for (i, suf) in ["ffn_gate", "ffn_up", "ffn_down"].iter().enumerate() {
                    let vista = source.tensor_view(&format!("{prefix}.E{e:02}.{suf}"))?;
                    v[i] = (vista.bytes.as_ptr() as usize, vista.bytes.len(), vista.dtype, vista.elems);
                }
                vistas.push(v);
            }
            let mut ys = vec![0.0f32; idx.len() * h];
            let ys_p = ys.as_mut_ptr() as usize;
            let fallo = core::sync::atomic::AtomicBool::new(false);
            let seq = Sequential;
            // Cada experto se parte en `partes` franjas de filas por matvec: con más unidades que expertos trabajan más núcleos (los matvec son
            // de un solo hilo, ~1,3 GB/s de pesos por hilo). Dos fases con una barrera: gate/up de todos los expertos, y luego down.
            let partes = decode_partes();
            let ne = idx.len();
            let mut gate = vec![0.0f32; ne * ffn];
            let mut up = vec![0.0f32; ne * ffn];
            let (gate_p, up_p) = (gate.as_mut_ptr() as usize, up.as_mut_ptr() as usize);
            // vista de las filas `r0..r1` de una matriz de `cols` columnas
            let franja = |t: (usize, usize, u8, usize), cols: usize, r0: usize, r1: usize| -> Option<TensorView<'static>> {
                let rb = sosomodel::dequant::row_bytes(t.2, cols)?;
                if t.1 != (t.3 / cols) * rb {
                    return None;
                }
                Some(TensorView {
                    bytes: unsafe { core::slice::from_raw_parts((t.0 + r0 * rb) as *const u8, (r1 - r0) * rb) },
                    dtype: t.2,
                    elems: (r1 - r0) * cols,
                })
            };
            par.for_rows(ne * partes, &|u0, u1| {
                for u in u0..u1 {
                    let (k, q) = (u / partes, u % partes);
                    let (r0, r1) = (q * ffn / partes, (q + 1) * ffn / partes);
                    // SAFETY: franjas disjuntas de `gate`/`up` por unidad.
                    let (g, uu) = unsafe {
                        (
                            core::slice::from_raw_parts_mut((gate_p as *mut f32).add(k * ffn + r0), r1 - r0),
                            core::slice::from_raw_parts_mut((up_p as *mut f32).add(k * ffn + r0), r1 - r0),
                        )
                    };
                    let ok = match (franja(vistas[k][0], h, r0, r1), franja(vistas[k][1], h, r0, r1)) {
                        (Some(vg), Some(vu)) => matvec_view_par(&vg, r1 - r0, h, xn, g, &seq).is_ok() && matvec_view_par(&vu, r1 - r0, h, xn, uu, &seq).is_ok(),
                        _ => false,
                    };
                    if !ok {
                        fallo.store(true, core::sync::atomic::Ordering::Relaxed);
                    }
                }
            });
            for k in 0..ne {
                crate::gemm::swiglu_inplace(&mut up[k * ffn..(k + 1) * ffn], &gate[k * ffn..(k + 1) * ffn]);
            }
            let up_p = up.as_ptr() as usize;
            par.for_rows(ne * partes, &|u0, u1| {
                for u in u0..u1 {
                    let (k, q) = (u / partes, u % partes);
                    let (r0, r1) = (q * h / partes, (q + 1) * h / partes);
                    // SAFETY: cada unidad escribe sólo su franja de la fila `k` de `ys`; `up` sólo se lee.
                    let y = unsafe { core::slice::from_raw_parts_mut((ys_p as *mut f32).add(k * h + r0), r1 - r0) };
                    let x = unsafe { core::slice::from_raw_parts((up_p as *const f32).add(k * ffn), ffn) };
                    let ok = match franja(vistas[k][2], ffn, r0, r1) {
                        Some(vd) => matvec_view_par(&vd, r1 - r0, ffn, x, y, &seq).is_ok(),
                        None => false,
                    };
                    if !ok {
                        fallo.store(true, core::sync::atomic::Ordering::Relaxed);
                    }
                }
            });
            if fallo.load(core::sync::atomic::Ordering::Relaxed) {
                return Err(());
            }
            out.fill(0.0);
            for (k, &w) in wt.iter().enumerate() {
                for i in 0..h {
                    out[i] += ys[k * h + i] * w;
                }
            }
            Ok(())
        };
        let r = g.decode_token(&hidden, pos, &mut cpu_moe, &mut self.logits_buf, &mut kv_rows);
        self.decode_gpu.ffn = ffn;
        match r {
            Ok(true) => {}
            _ => {
                self.decode_gpu.kv_rows = kv_rows;
                self.decode_gpu_cerrar(gpu);
                return Ok(false);
            }
        }
        // KV nuevo al host (f16 tal cual salió del dispositivo) y el espejo del dispositivo ya lo tiene. Con KV del prefill pendiente,
        // no: iría delante de él; se baja todo junto al cerrar la sesión.
        let mut off = 0usize;
        let pendiente = self.decode_gpu.kv_pendiente.is_some();
        for (kv, &kd) in self.kv.iter_mut().zip(self.decode_gpu.kv_dims.iter()) {
            if pendiente {
                break;
            }
            if kd == 0 {
                continue;
            }
            kv.k_f16.extend_from_slice(&kv_rows[off..off + kd]);
            kv.v_f16.extend_from_slice(&kv_rows[off + kd..off + 2 * kd]);
            kv.mass.push(0.0);
            kv.gpu_kv_filas = pos + 1;
            off += 2 * kd;
        }
        self.decode_gpu.kv_rows = kv_rows;
        self.decode_gpu.logits_listos = true;
        self.advance_pos();
        Ok(true)
    }
}

/// Franjas por experto en los matvec de los expertos en CPU del decode (`SOSO_DEC_PARTES`, por defecto 1).
fn decode_partes() -> usize {
    #[cfg(feature = "std")]
    {
        static P: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        return *P.get_or_init(|| std::env::var("SOSO_DEC_PARTES").ok().and_then(|v| v.parse::<usize>().ok()).filter(|&p| p >= 1 && p <= 8).unwrap_or(1));
    }
    #[allow(unreachable_code)]
    1
}
