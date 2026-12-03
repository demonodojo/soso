//! printf FORMATO [ARG…]: escribe FORMATO sin salto de línea final.
//!
//! Escapes: `\n \t \r \a \b \\ \e` (ESC), `\0NNN`/`\NNN` (octal) y `\xHH`.
//! Conversiones: `%s`, `%d`/`%i` (texto tal cual), `%c` (primer carácter),
//! `%b` (argumento con escapes) y `%%`. Si sobran argumentos, el formato se
//! repite, como en coreutils. Sirve sobre todo para mandar secuencias de
//! escape al terminal: `printf '\e[31mrojo\e[0m\n'`.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use libsoso::{println, sys};

libsoso::entry!(main);

/// Traduce los escapes con barra de `s` a partir de `i`; devuelve el byte y
/// cuántos bytes de `s` consumió (barra incluida).
fn escape(s: &[u8], i: usize) -> (Option<u8>, usize) {
    let Some(&c) = s.get(i + 1) else {
        return (Some(b'\\'), 1);
    };
    let simple = match c {
        b'n' => Some(b'\n'),
        b't' => Some(b'\t'),
        b'r' => Some(b'\r'),
        b'a' => Some(0x07),
        b'b' => Some(0x08),
        b'f' => Some(0x0c),
        b'v' => Some(0x0b),
        b'e' | b'E' => Some(0x1b),
        b'\\' => Some(b'\\'),
        b'"' => Some(b'"'),
        b'\'' => Some(b'\''),
        _ => None,
    };
    if simple.is_some() {
        return (simple, 2);
    }
    if c == b'x' {
        let mut v = 0u8;
        let mut n = 0;
        while n < 2 {
            let Some(d) = s.get(i + 2 + n).and_then(|b| (*b as char).to_digit(16)) else {
                break;
            };
            v = v * 16 + d as u8;
            n += 1;
        }
        return if n == 0 { (Some(b'\\'), 1) } else { (Some(v), 2 + n) };
    }
    if c.is_ascii_digit() && c < b'8' {
        // `\0NNN` o `\NNN`: hasta tres dígitos octales tras el 0 opcional.
        let ini = if c == b'0' { i + 2 } else { i + 1 };
        let mut v = 0u16;
        let mut n = 0;
        while n < 3 {
            match s.get(ini + n) {
                Some(d @ b'0'..=b'7') => {
                    v = v * 8 + (d - b'0') as u16;
                    n += 1;
                }
                _ => break,
            }
        }
        return (Some(v as u8), ini - i + n);
    }
    (Some(b'\\'), 1)
}

fn con_escapes(s: &[u8], out: &mut Vec<u8>) {
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'\\' {
            let (b, n) = escape(s, i);
            out.extend(b);
            i += n;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
}

fn main(args: &[String]) -> u8 {
    let Some(formato) = args.first() else {
        println!("uso: printf FORMATO [ARG…]");
        return 2;
    };
    let f = formato.as_bytes();
    let resto = &args[1..];
    let mut out = Vec::new();
    let mut usados = 0;
    loop {
        let antes = usados;
        let mut i = 0;
        while i < f.len() {
            match f[i] {
                b'\\' => {
                    let (b, n) = escape(f, i);
                    out.extend(b);
                    i += n;
                }
                b'%' if f.get(i + 1) == Some(&b'%') => {
                    out.push(b'%');
                    i += 2;
                }
                b'%' => {
                    // Banderas y anchura no se interpretan: se saltan.
                    let mut j = i + 1;
                    while j < f.len() && (f[j].is_ascii_digit() || b"-+ #.".contains(&f[j])) {
                        j += 1;
                    }
                    let arg = resto.get(usados).map(|s| s.as_bytes()).unwrap_or(b"");
                    match f.get(j) {
                        Some(b's' | b'd' | b'i' | b'u') => out.extend_from_slice(arg),
                        Some(b'c') => out.extend(arg.first()),
                        Some(b'b') => con_escapes(arg, &mut out),
                        _ => {
                            out.extend_from_slice(&f[i..(j + 1).min(f.len())]);
                            i = j + 1;
                            continue;
                        }
                    }
                    usados += 1;
                    i = j + 1;
                }
                b => {
                    out.push(b);
                    i += 1;
                }
            }
        }
        // Repite el formato mientras queden argumentos y se haya gastado
        // alguno en la pasada (si no, sería un bucle infinito).
        if usados >= resto.len() || usados == antes {
            break;
        }
    }
    if sys::write_all(1, &out).is_err() {
        return 1;
    }
    0
}
