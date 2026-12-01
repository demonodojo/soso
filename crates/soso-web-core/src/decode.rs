//! Entidades HTML, charset y descompresión gzip.

use alloc::string::String;
use alloc::vec::Vec;
use miniz_oxide::inflate::{decompress_to_vec, decompress_to_vec_zlib};

/// Descomprime el cuerpo si `Content-Encoding` indica gzip/deflate.
pub fn maybe_decompress(body: &[u8], content_encoding: Option<&str>) -> Result<Vec<u8>, ()> {
    let enc = content_encoding.unwrap_or("").trim().to_ascii_lowercase();
    if enc.is_empty() || enc == "identity" {
        return Ok(body.to_vec());
    }
    if enc.contains("gzip") {
        return gunzip(body);
    }
    if enc.contains("deflate") {
        // «deflate» en HTTP es zlib casi siempre; algunos servidores mandan deflate crudo.
        return decompress_to_vec_zlib(body)
            .or_else(|_| decompress_to_vec(body))
            .map_err(|_| ());
    }
    Ok(body.to_vec())
}

/// Deshace `Transfer-Encoding: chunked` (RFC 9112 §7.1). Sin esto los tamaños
/// de trozo («241», «0») salían como texto y un corte podía partir una etiqueta.
/// Si el cuerpo no tiene forma de trozos, se devuelve tal cual.
pub fn dechunk(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    let mut i = 0usize;
    loop {
        let Some(nl) = body[i..].iter().position(|&b| b == b'\n') else {
            break;
        };
        let linea = &body[i..i + nl];
        let linea = linea.strip_suffix(b"\r").unwrap_or(linea);
        // Extensiones de trozo (`1a;foo=bar`) fuera.
        let hex = linea.split(|&b| b == b';').next().unwrap_or(&[]);
        let hex = core::str::from_utf8(hex).ok().map(str::trim);
        let Some(n) = hex.and_then(|h| usize::from_str_radix(h, 16).ok()) else {
            // No es un cuerpo por trozos (o está roto): se deja como venía.
            return if out.is_empty() { body.to_vec() } else { out };
        };
        i += nl + 1;
        if n == 0 {
            return out;
        }
        let fin = (i + n).min(body.len());
        out.extend_from_slice(&body[i..fin]);
        i = fin;
        // CRLF tras los datos.
        if body.get(i) == Some(&b'\r') {
            i += 1;
        }
        if body.get(i) == Some(&b'\n') {
            i += 1;
        }
        if i >= body.len() {
            return out;
        }
    }
    if out.is_empty() { body.to_vec() } else { out }
}

/// ¿Las cabeceras dicen `Transfer-Encoding: chunked`?
pub fn es_chunked(transfer_encoding: Option<&str>) -> bool {
    transfer_encoding.is_some_and(|t| t.to_ascii_lowercase().contains("chunked"))
}

/// gzip (RFC 1952): cabecera propia y deflate crudo, no zlib.
fn gunzip(b: &[u8]) -> Result<Vec<u8>, ()> {
    if b.len() < 18 || b[0] != 0x1f || b[1] != 0x8b || b[2] != 8 {
        return Err(());
    }
    let flg = b[3];
    let mut i = 10usize;
    if flg & 0x04 != 0 {
        let xlen = *b.get(i).ok_or(())? as usize | (*b.get(i + 1).ok_or(())? as usize) << 8;
        i += 2 + xlen;
    }
    for bit in [0x08u8, 0x10] {
        if flg & bit != 0 {
            while *b.get(i).ok_or(())? != 0 {
                i += 1;
            }
            i += 1;
        }
    }
    if flg & 0x02 != 0 {
        i += 2;
    }
    let end = b.len().saturating_sub(8);
    if i > end {
        return Err(());
    }
    decompress_to_vec(&b[i..end]).map_err(|_| ())
}

/// Extrae el `charset` de un `Content-Type` (admite comillas y parámetros detrás).
pub fn charset_from_content_type(ct: &str) -> Option<String> {
    for param in ct.split(';').skip(1) {
        let (k, v) = param.split_once('=')?;
        if k.trim().eq_ignore_ascii_case("charset") {
            let v = v.trim().trim_matches(|c| c == '"' || c == '\'').trim();
            if !v.is_empty() {
                return Some(v.to_ascii_lowercase());
            }
        }
    }
    None
}

/// Busca `<meta charset=…>` o `<meta http-equiv … content="…; charset=…">` al
/// principio del documento, como hace el preescaneo de los navegadores.
pub fn sniff_meta_charset(body: &[u8]) -> Option<String> {
    let head = &body[..body.len().min(4096)];
    let lower: Vec<u8> = head.iter().map(|b| b.to_ascii_lowercase()).collect();
    let mut from = 0usize;
    while let Some(p) = find(&lower[from..], b"<meta") {
        let start = from + p;
        let end = lower[start..]
            .iter()
            .position(|&b| b == b'>')
            .map(|e| start + e)
            .unwrap_or(lower.len());
        let tag = &lower[start..end];
        if let Some(cp) = find(tag, b"charset") {
            let mut j = cp + 7;
            while j < tag.len() && (tag[j] == b' ' || tag[j] == b'=') {
                j += 1;
            }
            while j < tag.len() && (tag[j] == b'"' || tag[j] == b'\'') {
                j += 1;
            }
            let k0 = j;
            while j < tag.len() && (tag[j].is_ascii_alphanumeric() || tag[j] == b'-' || tag[j] == b'_') {
                j += 1;
            }
            if j > k0 {
                return core::str::from_utf8(&tag[k0..j]).ok().map(String::from);
            }
        }
        from = end;
    }
    None
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn es_utf8(cs: &str) -> bool {
    cs.contains("utf-8") || cs.contains("utf8")
}

/// Convierte bytes HTML a `String`.
///
/// Orden: BOM, charset de la cabecera, `<meta charset>`; sin declaración se
/// prueba UTF-8 y, si no es válido, windows-1252. Un UTF-8 con algún byte roto se
/// decodifica con sustitución: antes un solo byte malo pasaba toda la página a
/// Latin-1 y cada tilde salía como «Ã¡».
pub fn bytes_to_text(body: &[u8], charset: Option<&str>) -> String {
    if let Some(rest) = body.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    let declarado = charset
        .map(|c| c.trim().trim_matches('"').to_ascii_lowercase())
        .filter(|c| !c.is_empty())
        .or_else(|| sniff_meta_charset(body));
    match declarado.as_deref() {
        Some(cs) if es_utf8(cs) => String::from_utf8_lossy(body).into_owned(),
        Some(cs) if es_latin(cs) => {
            // Muchas páginas dicen latin-1 y luego van en UTF-8: si lo es entero, se respeta.
            if let Ok(s) = core::str::from_utf8(body) {
                if body.iter().any(|&b| b >= 0x80) {
                    return String::from(s);
                }
            }
            windows_1252(body)
        }
        _ => match core::str::from_utf8(body) {
            Ok(s) => String::from(s),
            Err(e) if e.valid_up_to() + 4 >= body.len() => String::from_utf8_lossy(body).into_owned(),
            Err(_) => {
                // Mayoría de secuencias UTF-8 válidas → es UTF-8 con alguna rotura.
                if utf8_mayoritario(body) {
                    String::from_utf8_lossy(body).into_owned()
                } else {
                    windows_1252(body)
                }
            }
        },
    }
}

fn es_latin(cs: &str) -> bool {
    cs.contains("8859") || cs.contains("latin") || cs.contains("1252") || cs == "ascii" || cs == "us-ascii"
}

fn utf8_mayoritario(b: &[u8]) -> bool {
    let (mut buenas, mut malas) = (0usize, 0usize);
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c < 0x80 {
            i += 1;
            continue;
        }
        let n = if c & 0xE0 == 0xC0 {
            2
        } else if c & 0xF0 == 0xE0 {
            3
        } else if c & 0xF8 == 0xF0 {
            4
        } else {
            0
        };
        if n > 0 && i + n <= b.len() && b[i + 1..i + n].iter().all(|&x| x & 0xC0 == 0x80) {
            buenas += 1;
            i += n;
        } else {
            malas += 1;
            i += 1;
        }
    }
    buenas > malas
}

/// windows-1252 (lo que los navegadores usan para «iso-8859-1»).
fn windows_1252(body: &[u8]) -> String {
    const ALTO: [u16; 32] = [
        0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160,
        0x2039, 0x0152, 0x8D, 0x017D, 0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022,
        0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D, 0x017E, 0x0178,
    ];
    body.iter()
        .map(|&b| {
            if (0x80..0xA0).contains(&b) {
                char::from_u32(ALTO[(b - 0x80) as usize] as u32).unwrap_or('\u{FFFD}')
            } else {
                b as char
            }
        })
        .collect()
}

/// Resuelve entidades HTML (con nombre y numéricas) en texto.
pub fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return String::from(input);
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        if let Some((ent, consumed)) = parse_entity_char(rest) {
            match ent {
                Ok(c) => out.push(c),
                Err(s) => out.push_str(s),
            }
            rest = &rest[consumed..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Devuelve la entidad al principio de `rest` (que empieza por `&`) —un carácter
/// si es numérica, un texto si tiene nombre— y los bytes consumidos.
fn parse_entity_char(rest: &str) -> Option<(Result<char, &'static str>, usize)> {
    let b = rest.as_bytes();
    let mut end = 1;
    while end < b.len() && end < 34 && (b[end].is_ascii_alphanumeric() || b[end] == b'#') {
        end += 1;
    }
    let raw = &rest[1..end];
    let total = if b.get(end) == Some(&b';') { end + 1 } else { end };
    if let Some(num) = raw.strip_prefix('#') {
        let n = if let Some(h) = num.strip_prefix(['x', 'X']) {
            u32::from_str_radix(h, 16).ok()?
        } else {
            num.parse::<u32>().ok()?
        };
        let c = match n {
            0 => '\u{FFFD}',
            0x80..=0x9F => windows_1252(&[n as u8]).chars().next().unwrap_or('\u{FFFD}'),
            _ => char::from_u32(n).unwrap_or('\u{FFFD}'),
        };
        return Some((Ok(c), total));
    }
    // Sin `;` sólo se aceptan las entidades clásicas, como hacen los navegadores.
    if b.get(end) != Some(&b';') && !matches!(raw, "amp" | "lt" | "gt" | "quot" | "nbsp" | "copy" | "reg") {
        return None;
    }
    entidad_con_nombre(raw).map(|s| (Err(s), total))
}

fn entidad_con_nombre(n: &str) -> Option<&'static str> {
    Some(match n {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => "\u{a0}",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "hellip" => "…",
        "mdash" => "—",
        "ndash" => "–",
        "laquo" => "«",
        "raquo" => "»",
        "lsquo" => "‘",
        "rsquo" => "’",
        "sbquo" => "‚",
        "ldquo" => "“",
        "rdquo" => "”",
        "bdquo" => "„",
        "bull" => "•",
        "middot" => "·",
        "deg" => "°",
        "plusmn" => "±",
        "times" => "×",
        "divide" => "÷",
        "euro" => "€",
        "pound" => "£",
        "yen" => "¥",
        "cent" => "¢",
        "sect" => "§",
        "para" => "¶",
        "iexcl" => "¡",
        "iquest" => "¿",
        "ordf" => "ª",
        "ordm" => "º",
        "shy" => "\u{ad}",
        "zwj" => "\u{200d}",
        "zwnj" => "\u{200c}",
        "ensp" => "\u{2002}",
        "emsp" => "\u{2003}",
        "thinsp" => "\u{2009}",
        "larr" => "←",
        "rarr" => "→",
        "uarr" => "↑",
        "darr" => "↓",
        "harr" => "↔",
        "check" => "✓",
        "aacute" => "á",
        "eacute" => "é",
        "iacute" => "í",
        "oacute" => "ó",
        "uacute" => "ú",
        "Aacute" => "Á",
        "Eacute" => "É",
        "Iacute" => "Í",
        "Oacute" => "Ó",
        "Uacute" => "Ú",
        "agrave" => "à",
        "egrave" => "è",
        "igrave" => "ì",
        "ograve" => "ò",
        "ugrave" => "ù",
        "Agrave" => "À",
        "Egrave" => "È",
        "acirc" => "â",
        "ecirc" => "ê",
        "icirc" => "î",
        "ocirc" => "ô",
        "ucirc" => "û",
        "auml" => "ä",
        "euml" => "ë",
        "iuml" => "ï",
        "ouml" => "ö",
        "uuml" => "ü",
        "Auml" => "Ä",
        "Ouml" => "Ö",
        "Uuml" => "Ü",
        "yuml" => "ÿ",
        "ntilde" => "ñ",
        "Ntilde" => "Ñ",
        "ccedil" => "ç",
        "Ccedil" => "Ç",
        "atilde" => "ã",
        "otilde" => "õ",
        "aring" => "å",
        "Aring" => "Å",
        "aelig" => "æ",
        "AElig" => "Æ",
        "oslash" => "ø",
        "Oslash" => "Ø",
        "szlig" => "ß",
        "micro" => "µ",
        "frac12" => "½",
        "frac14" => "¼",
        "frac34" => "¾",
        "sup2" => "²",
        "sup3" => "³",
        "alpha" => "α",
        "beta" => "β",
        "pi" => "π",
        "infin" => "∞",
        "ne" => "≠",
        "le" => "≤",
        "ge" => "≥",
        "minus" => "−",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entidades_basicas() {
        assert_eq!(decode_entities("a&amp;b"), "a&b");
        assert_eq!(decode_entities("&lt;p&gt;"), "<p>");
        assert_eq!(decode_entities("&#65;"), "A");
        assert_eq!(decode_entities("&#x41;"), "A");
        assert_eq!(decode_entities("caf&eacute; &mdash; &copy;"), "café — ©");
        assert_eq!(decode_entities("a &desconocida; b"), "a &desconocida; b");
        assert_eq!(decode_entities("x&y"), "x&y");
    }

    #[test]
    fn entidades_conservan_utf8() {
        // El bug: se recorría por bytes y cada byte ≥ 0x80 salía como un char Latin-1.
        assert_eq!(decode_entities("Página &amp; canción"), "Página & canción");
        assert_eq!(decode_entities("ñandú €"), "ñandú €");
    }

    #[test]
    fn utf8_y_latin1() {
        let utf8 = "hola é".as_bytes();
        assert_eq!(bytes_to_text(utf8, Some("utf-8")), "hola é");
        assert_eq!(bytes_to_text(&[0xE9], Some("iso-8859-1")), "é");
        assert_eq!(bytes_to_text(&[0x80], Some("windows-1252")), "€");
    }

    #[test]
    fn charset_de_meta_y_sin_declarar() {
        let html = "<html><head><meta charset=\"utf-8\"></head>á".as_bytes();
        assert_eq!(sniff_meta_charset(html).as_deref(), Some("utf-8"));
        assert!(bytes_to_text(html, None).ends_with('á'));
        let l1 = b"<meta http-equiv=\"Content-Type\" content=\"text/html; charset=ISO-8859-1\">\xE9";
        assert!(bytes_to_text(l1, None).ends_with('é'));
        // Sin nada declarado y UTF-8 válido.
        assert_eq!(bytes_to_text("ñ".as_bytes(), None), "ñ");
        // UTF-8 con un byte roto no se convierte entero a Latin-1.
        let mut roto = "canción niño ".as_bytes().to_vec();
        roto.push(0xFF);
        roto.extend_from_slice("más".as_bytes());
        assert!(bytes_to_text(&roto, Some("utf-8")).contains("canción"));
        assert!(bytes_to_text(&roto, None).contains("niño"));
    }

    #[test]
    fn charset_de_cabecera() {
        assert_eq!(
            charset_from_content_type("text/html; charset=\"UTF-8\"").as_deref(),
            Some("utf-8")
        );
        assert_eq!(charset_from_content_type("text/html").as_deref(), None);
    }

    #[test]
    fn trozos() {
        let b = b"5\r\nhola \r\n6;x=y\r\nmundo!\r\n0\r\n\r\n";
        assert_eq!(dechunk(b), b"hola mundo!");
        // Un corte de trozo en mitad de una etiqueta.
        let b = b"3\r\n<h1\r\n4\r\n>a</\r\n3\r\nh1>\r\n0\r\n\r\n";
        assert_eq!(dechunk(b), b"<h1>a</h1>");
        // No es por trozos: intacto.
        assert_eq!(dechunk(b"<html>"), b"<html>");
        assert!(es_chunked(Some("Chunked")));
        assert!(!es_chunked(None));
    }

    #[test]
    fn bom() {
        assert_eq!(bytes_to_text(&[0xEF, 0xBB, 0xBF, b'a'], Some("iso-8859-1")), "a");
    }
}
