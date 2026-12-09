//! Constantes y tipos on-disk del formato sosomodel.

pub const MAGIC: [u8; 8] = *b"SOMODL01";
pub const MANIFEST_FILE: &str = "manifest.som";
pub const INDEX_FILE: &str = "index.som";
pub const SHARDS_DIR: &str = "shards";

pub const DTYPE_F32: u8 = 1;
pub const DTYPE_Q8_0: u8 = 2;
pub const DTYPE_Q4_K: u8 = 3;
pub const DTYPE_MXFP4: u8 = 4;
pub const DTYPE_Q4_0: u8 = 5;
/// Formatos GGML de Unsloth (K-quants e i-quants), passthrough con el layout de GGML tal cual.
/// El `quant` del índice vale lo mismo que el dtype. Ver `iq.rs`.
pub const DTYPE_Q3_K: u8 = 6;
pub const DTYPE_Q5_K: u8 = 7;
pub const DTYPE_IQ2_XS: u8 = 8;
pub const DTYPE_IQ2_S: u8 = 9;
pub const DTYPE_IQ3_XXS: u8 = 10;
pub const DTYPE_IQ3_S: u8 = 11;
pub const DTYPE_IQ4_XS: u8 = 12;
/// Q6_K **reordenado** de soso (`iq::reordenar_q6_k`, 216 B por bloque de 256): `gguf2som` sólo lo hace con `GGUF2SOM_Q6K=1`;
/// si no, pasa los Q6_K de GGML a Q8_0.
pub const DTYPE_Q6_K: u8 = 13;

/// dtype sosomodel de un tipo GGML de `iq.rs`.
pub fn dtype_de_ggml_iq(ggml: u32) -> Option<u8> {
    Some(match ggml {
        crate::iq::GGML_Q3_K => DTYPE_Q3_K,
        crate::iq::GGML_Q5_K => DTYPE_Q5_K,
        crate::iq::GGML_IQ2_XS => DTYPE_IQ2_XS,
        crate::iq::GGML_IQ2_S => DTYPE_IQ2_S,
        crate::iq::GGML_IQ3_XXS => DTYPE_IQ3_XXS,
        crate::iq::GGML_IQ3_S => DTYPE_IQ3_S,
        crate::iq::GGML_IQ4_XS => DTYPE_IQ4_XS,
        crate::iq::GGML_Q6_KS => DTYPE_Q6_K,
        _ => return None,
    })
}

/// Tipo GGML de un dtype de `iq.rs` (inversa de [`dtype_de_ggml_iq`]).
pub fn ggml_de_dtype_iq(dtype: u8) -> Option<u32> {
    Some(match dtype {
        DTYPE_Q3_K => crate::iq::GGML_Q3_K,
        DTYPE_Q5_K => crate::iq::GGML_Q5_K,
        DTYPE_IQ2_XS => crate::iq::GGML_IQ2_XS,
        DTYPE_IQ2_S => crate::iq::GGML_IQ2_S,
        DTYPE_IQ3_XXS => crate::iq::GGML_IQ3_XXS,
        DTYPE_IQ3_S => crate::iq::GGML_IQ3_S,
        DTYPE_IQ4_XS => crate::iq::GGML_IQ4_XS,
        DTYPE_Q6_K => crate::iq::GGML_Q6_KS,
        _ => return None,
    })
}

pub const QUANT_NONE: u8 = 0;
pub const QUANT_Q8_0: u8 = 1;
pub const QUANT_Q4_K: u8 = 2;
pub const QUANT_MXFP4: u8 = 3;
pub const QUANT_Q4_0: u8 = 4;

/// Bloque Q8_0 on-disk: escala f32 LE + 32 cuantizados i8.
pub const Q8_0_BLOCK_ELEMS: usize = 32;
pub const Q8_0_BLOCK_BYTES: usize = 4 + Q8_0_BLOCK_ELEMS;

/// Superbloque Q4_K on-disk: layout GGML exacto (passthrough desde GGUF):
/// d f16 + dmin f16 + 12 B de escalas/mins 6-bit + 128 B de nibbles.
pub const Q4_K_BLOCK_ELEMS: usize = 256;
pub const Q4_K_BLOCK_BYTES: usize = 2 + 2 + 12 + 128;

/// Bloque Q4_0 on-disk: layout GGML exacto (passthrough desde GGUF, p. ej. los QAT de Gemma):
/// d f16 + 16 bytes de nibbles. El nibble bajo de `qs[j]` es el elemento `j` y el alto el `j+16`;
/// valor = d·(q − 8).
pub const Q4_0_BLOCK_ELEMS: usize = 32;
pub const Q4_0_BLOCK_BYTES: usize = 2 + 16;

/// Bloque MXFP4 sintético: escala f32 + 16 bytes (32 nibbles).
pub const MXFP4_BLOCK_ELEMS: usize = 32;
pub const MXFP4_BLOCK_BYTES: usize = 4 + 16;

/// Fichero de vocabulario del tokenizer dentro del modelo.
pub const TOKENIZER_FILE: &str = "tokenizer.som";

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct SomHeader {
    pub magic: [u8; 8],
    pub crc: u32,
    pub version: u32,
    pub payload_len: u64,
}

pub const SOM_HEADER_SIZE: usize = core::mem::size_of::<SomHeader>();
