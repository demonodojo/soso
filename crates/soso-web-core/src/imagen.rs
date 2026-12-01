//! Imágenes de las páginas: PNG, JPEG y GIF (primer fotograma) a RGBA.
//!
//! El formato se elige por los primeros bytes, no por la extensión ni el
//! `Content-Type`. Las imágenes más grandes que `MAX_SIDE` se reducen (vecino
//! más próximo) en vez de descartarse: las fotos de las páginas suelen pasar de
//! 1000 px y antes se quedaban en su texto alternativo.

use alloc::vec;
use alloc::vec::Vec;

use crate::png::{self, DecodedImage, MAX_SIDE};

/// Tope del fichero descargado (JPEG de foto).
pub const MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
/// Tope de lado al decodificar (2048² RGBA = 16 MiB); luego se reduce a `MAX_SIDE`.
const MAX_DECODE_SIDE: usize = 2048;

pub fn decodificar(data: &[u8]) -> Result<DecodedImage, ()> {
    let img = if data.starts_with(&[0x89, b'P', b'N', b'G']) {
        png::decode_png_max(data, MAX_DECODE_SIDE as u32)?
    } else if data.starts_with(&[0xFF, 0xD8]) {
        decodificar_jpeg(data)?
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        decodificar_gif(data)?
    } else {
        return Err(());
    };
    Ok(reducir(img, MAX_SIDE))
}

fn decodificar_jpeg(data: &[u8]) -> Result<DecodedImage, ()> {
    use zune_jpeg::JpegDecoder;
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    let opts = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(MAX_DECODE_SIDE)
        .set_max_height(MAX_DECODE_SIDE);
    let mut dec = JpegDecoder::new_with_options(ZCursor::new(data), opts);
    let rgba = dec.decode().map_err(|_| ())?;
    let info = dec.info().ok_or(())?;
    let (w, h) = (info.width as u32, info.height as u32);
    if rgba.len() != (w * h * 4) as usize {
        return Err(());
    }
    Ok(DecodedImage { w, h, rgba })
}

/// GIF: primer fotograma sobre el lienzo lógico, con transparencia y
/// entrelazado. Las animaciones se quedan quietas.
fn decodificar_gif(d: &[u8]) -> Result<DecodedImage, ()> {
    let u16le = |i: usize| -> Result<usize, ()> {
        Ok(*d.get(i).ok_or(())? as usize | (*d.get(i + 1).ok_or(())? as usize) << 8)
    };
    let (w, h) = (u16le(6)?, u16le(8)?);
    if w == 0 || h == 0 || w > MAX_DECODE_SIDE || h > MAX_DECODE_SIDE {
        return Err(());
    }
    let flags = *d.get(10).ok_or(())?;
    let mut i = 13usize;
    let mut global: &[u8] = &[];
    if flags & 0x80 != 0 {
        let n = 3 * (2usize << (flags & 7));
        global = d.get(i..i + n).ok_or(())?;
        i += n;
    }
    let mut transparente: Option<u8> = None;
    loop {
        match *d.get(i).ok_or(())? {
            // Extensión: la de control gráfico dice el índice transparente.
            0x21 => {
                let etiqueta = *d.get(i + 1).ok_or(())?;
                i += 2;
                if etiqueta == 0xF9 && d.get(i) == Some(&4) {
                    let f = *d.get(i + 1).ok_or(())?;
                    if f & 1 != 0 {
                        transparente = Some(*d.get(i + 4).ok_or(())?);
                    }
                }
                i = saltar_subbloques(d, i)?;
            }
            0x2C => break,
            _ => return Err(()),
        }
    }
    // Descriptor de imagen.
    let (fx, fy, fw, fh) = (u16le(i + 1)?, u16le(i + 3)?, u16le(i + 5)?, u16le(i + 7)?);
    let iflags = *d.get(i + 9).ok_or(())?;
    i += 10;
    let mut paleta = global;
    if iflags & 0x80 != 0 {
        let n = 3 * (2usize << (iflags & 7));
        paleta = d.get(i..i + n).ok_or(())?;
        i += n;
    }
    let entrelazado = iflags & 0x40 != 0;
    let min_code = *d.get(i).ok_or(())?;
    if !(2..=11).contains(&min_code) {
        return Err(());
    }
    i += 1;
    // Datos LZW en sub-bloques de hasta 255 bytes.
    let mut lzw = Vec::new();
    loop {
        let n = *d.get(i).ok_or(())? as usize;
        i += 1;
        if n == 0 {
            break;
        }
        lzw.extend_from_slice(d.get(i..i + n).ok_or(())?);
        i += n;
    }
    // Un GIF truncado deja el resto a índice 0, como los navegadores.
    let mut indices = Vec::with_capacity(fw * fh);
    let mut dec = weezl::decode::Decoder::new(weezl::BitOrder::Lsb, min_code);
    let _ = dec.into_vec(&mut indices).decode(&lzw);
    indices.resize(fw * fh, 0);

    let mut rgba = vec![0u8; w * h * 4];
    // Orden de filas del entrelazado: 0,8,16…; 4,12…; 2,6…; 1,3…
    let filas: Vec<usize> = if entrelazado {
        let mut v = Vec::with_capacity(fh);
        for (ini, paso) in [(0, 8), (4, 8), (2, 4), (1, 2)] {
            v.extend((ini..fh).step_by(paso));
        }
        v
    } else {
        (0..fh).collect()
    };
    for (k, &fila) in filas.iter().enumerate() {
        let y = fy + fila;
        if y >= h {
            continue;
        }
        for col in 0..fw {
            let x = fx + col;
            if x >= w {
                break;
            }
            let ix = indices[k * fw + col];
            if Some(ix) == transparente {
                continue;
            }
            let p = ix as usize * 3;
            let Some(c) = paleta.get(p..p + 3) else {
                continue;
            };
            let o = (y * w + x) * 4;
            rgba[o..o + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
        }
    }
    Ok(DecodedImage { w: w as u32, h: h as u32, rgba })
}

fn saltar_subbloques(d: &[u8], mut i: usize) -> Result<usize, ()> {
    loop {
        let n = *d.get(i).ok_or(())? as usize;
        i += 1 + n;
        if n == 0 {
            return Ok(i);
        }
    }
}

/// Reduce a `max` px de lado como mucho (vecino más próximo).
pub fn reducir(img: DecodedImage, max: u32) -> DecodedImage {
    if img.w <= max && img.h <= max {
        return img;
    }
    let k = (img.w.max(img.h) as f32) / max as f32;
    let nw = ((img.w as f32 / k) as u32).max(1);
    let nh = ((img.h as f32 / k) as u32).max(1);
    let mut rgba = vec![0u8; (nw * nh * 4) as usize];
    for y in 0..nh {
        let sy = ((y as f32 * k) as u32).min(img.h - 1);
        for x in 0..nw {
            let sx = ((x as f32 * k) as u32).min(img.w - 1);
            let s = ((sy * img.w + sx) * 4) as usize;
            let o = ((y * nw + x) * 4) as usize;
            rgba[o..o + 4].copy_from_slice(&img.rgba[s..s + 4]);
        }
    }
    DecodedImage { w: nw, h: nh, rgba }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GIF de 2×2 con paleta de 4 colores y el índice 3 transparente.
    fn gif_2x2() -> Vec<u8> {
        let mut g = Vec::new();
        g.extend_from_slice(b"GIF89a");
        g.extend_from_slice(&[2, 0, 2, 0, 0x81, 0, 0]);
        g.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 9, 9, 9]);
        g.extend_from_slice(&[0x21, 0xF9, 4, 1, 0, 0, 3, 0]);
        g.extend_from_slice(&[0x2C, 0, 0, 0, 0, 2, 0, 2, 0, 0]);
        let datos = weezl::encode::Encoder::new(weezl::BitOrder::Lsb, 2)
            .encode(&[0, 1, 2, 3])
            .unwrap();
        g.push(2);
        g.push(datos.len() as u8);
        g.extend_from_slice(&datos);
        g.push(0);
        g.push(0x3B);
        g
    }

    #[test]
    fn gif_primer_fotograma() {
        let img = decodificar(&gif_2x2()).unwrap();
        assert_eq!((img.w, img.h), (2, 2));
        assert_eq!(&img.rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&img.rgba[4..8], &[0, 255, 0, 255]);
        assert_eq!(&img.rgba[8..12], &[0, 0, 255, 255]);
        assert_eq!(img.rgba[15], 0, "el índice 3 es transparente");
    }

    #[test]
    fn reducir_grande() {
        let img = DecodedImage { w: 1000, h: 500, rgba: vec![7; 1000 * 500 * 4] };
        let r = reducir(img, 512);
        assert_eq!((r.w, r.h), (512, 256));
        assert!(r.rgba.iter().all(|&b| b == 7));
    }

    #[test]
    fn formato_desconocido() {
        assert!(decodificar(b"<svg></svg>").is_err());
    }
}
