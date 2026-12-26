//! Base64 (RFC 4648), lo justo para claves públicas y huellas.

use alloc::string::String;
use alloc::vec::Vec;

const LETRAS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn codificar(datos: &[u8], relleno: bool) -> String {
    let mut out = String::with_capacity(datos.len().div_ceil(3) * 4);
    for t in datos.chunks(3) {
        let n = t.iter().fold(0u32, |n, &b| n << 8 | b as u32) << (8 * (3 - t.len()));
        for i in 0..=t.len() {
            out.push(LETRAS[(n >> (18 - 6 * i)) as usize & 63] as char);
        }
        if relleno {
            for _ in t.len()..3 { out.push('='); }
        }
    }
    out
}

/// Con relleno o sin él. `None` si no es base64 de verdad: letras ajenas, una
/// longitud imposible o bits sobrantes que no son cero.
pub fn descodificar(texto: &str) -> Option<Vec<u8>> {
    let t = texto.trim_end_matches('=');
    if texto.len() - t.len() > 2 || t.len() % 4 == 1 { return None; }
    let mut out = Vec::with_capacity(t.len() * 3 / 4);
    for g in t.as_bytes().chunks(4) {
        let mut n = 0u32;
        for &b in g { n = n << 6 | LETRAS.iter().position(|&l| l == b)? as u32; }
        n <<= 6 * (4 - g.len());
        let bytes = n.to_be_bytes();
        if bytes[g.len()..].iter().any(|&b| b != 0) { return None; }
        out.extend_from_slice(&bytes[1..g.len()]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vectores_del_rfc_y_vuelta() {
        for (d, t) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("foobar", "Zm9vYmFy")] {
            assert_eq!(codificar(d.as_bytes(), true), t);
            assert_eq!(codificar(d.as_bytes(), false), t.trim_end_matches('='));
            assert_eq!(descodificar(t).unwrap(), d.as_bytes());
        }
        for malo in ["Z", "Zg===", "Zh==", "Zm9 ", "Zm\n9v", "Zm=9"] { assert_eq!(descodificar(malo), None, "{malo:?}"); }
    }
}
