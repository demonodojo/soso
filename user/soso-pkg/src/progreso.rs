//! Línea de progreso: en una terminal se reescribe en su sitio con `\r`; en
//! un fichero o una tubería sólo sale la línea final de cada paso.

use alloc::format;
use alloc::string::String;
use libsoso::{print, println, sys};

/// Cada cuánto se repinta como mucho (ms): más a menudo sólo gasta consola.
const CADA_MS: i64 = 200;

pub struct Linea {
    tty: bool,
    ultimo_ms: i64,
    pintada: bool,
}

impl Linea {
    pub fn new() -> Self {
        Self {
            tty: sys::isatty(1),
            ultimo_ms: 0,
            pintada: false,
        }
    }

    /// Actualiza la línea si ha pasado `CADA_MS` desde la última vez.
    pub fn poner(&mut self, texto: &str) {
        if !self.tty {
            return;
        }
        let ahora = sys::uptime_ms();
        if self.pintada && ahora - self.ultimo_ms < CADA_MS {
            return;
        }
        self.ultimo_ms = ahora;
        self.pintada = true;
        print!("\r{texto}\x1b[K");
    }

    /// Deja la línea con su texto final y pasa a la siguiente.
    pub fn fin(&mut self, texto: &str) {
        if self.tty && self.pintada {
            print!("\r{texto}\x1b[K\n");
        } else {
            println!("{texto}");
        }
        self.pintada = false;
    }

    /// Borra la línea en curso sin dejar nada (antes de un mensaje de error).
    pub fn quitar(&mut self) {
        if self.tty && self.pintada {
            print!("\r\x1b[K");
        }
        self.pintada = false;
    }
}

/// `1,5 MB`, `340 KB`, `12 B`.
pub fn tam(b: u64) -> String {
    if b >= 1024 * 1024 {
        let d = b * 10 / (1024 * 1024);
        format!("{},{} MB", d / 10, d % 10)
    } else if b >= 1024 {
        format!("{} KB", b / 1024)
    } else {
        format!("{b} B")
    }
}

/// Velocidad de `bytes` en `ms`, como `1,2 MB/s`.
pub fn velocidad(bytes: u64, ms: i64) -> String {
    let ms = ms.max(1) as u64;
    format!("{}/s", tam(bytes * 1000 / ms))
}

/// `3,4 s` o `250 ms`.
pub fn duracion(ms: i64) -> String {
    if ms >= 1000 {
        format!("{},{} s", ms / 1000, (ms % 1000) / 100)
    } else {
        format!("{ms} ms")
    }
}
