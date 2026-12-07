//! Lectura de líneas por la tty, con eco propio y edición.
//!
//! La consola del kernel es cruda: no hay disciplina de línea, así que el eco,
//! el borrado y el troceado en líneas los hace quien lee. Esto vivía suelto
//! dentro de `sosh`; está aquí porque el REPL de `ask` necesita exactamente lo
//! mismo, y porque así el soporte de UTF-8 se arregla en un solo sitio.
//!
//! Decisiones que conviene no deshacer sin saber por qué:
//!
//! - **Pasan los bytes ≥ 0x80.** Antes el filtro era `0x20..=0x7e` y todo lo
//!   demás caía en la rama vacía: escribir «¿qué tal?» dejaba «qu tal?» sin que
//!   nada lo dijera. Ahora la tilde llega entera al proceso.
//! - **Se edita por carácter, no por byte.** Una `é` son dos bytes en UTF-8;
//!   borrar uno solo dejaría media secuencia y el kernel rechazaría los
//!   argumentos con `EINVAL` en el spawn siguiente. Por eso una secuencia
//!   multibyte se junta entera (`utf8_pend`) antes de insertarla: con el cursor
//!   en mitad de la línea, repintar la cola tras medio carácter lo destrozaría.
//! - **Se lee byte a byte.** Leer de 64 en 64 dejaba dentro del proceso lo que
//!   viniera detrás de la línea; si acto seguido se lanzaba un hijo que hereda
//!   la tty (el REPL de `ask`), esos bytes ya no estaban en el kernel y el hijo
//!   nunca los veía. Con lecturas de un byte, lo no consumido se queda en la
//!   cola de la tty, que es de quien toque leer.
//! - **Escribir al final de la línea sólo hace eco del carácter.** Las pruebas
//!   por SSH leen ese eco; las secuencias de cursor sólo salen al editar en
//!   mitad de la línea.
//!
//! Teclas: ←/→ mueven el cursor, ↑/↓ recorren el histórico, Inicio/Fin y
//! Ctrl-A/Ctrl-E van a los extremos, Supr borra bajo el cursor, Ctrl-U borra
//! hasta el principio, Ctrl-K hasta el final y Ctrl-W la palabra anterior.
//!
//! Límite conocido: el cursor se mueve con `CSI n D/C`, que no cruza de fila.
//! Una línea más ancha que el terminal se edita bien al final, pero moverse a
//! su parte de arriba no se ve correctamente.

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::sys;
use soso_abi as abi;

/// Tope de línea. El kernel admite hasta 3000 bytes de argumentos
/// (`spawn_console_io`), así que 1024 caben de sobra incluso con el prefijo que
/// añade el builtin `ask`. Los 256 de antes se quedaban cortos para una
/// pregunta de verdad.
pub const MAX_LINEA: usize = 1024;

/// Entradas que guarda el histórico en memoria.
pub const MAX_HISTORICO: usize = 500;

pub struct Lector {
    linea: [u8; MAX_LINEA],
    len: usize,
    /// Posición del cursor en bytes; siempre en frontera de carácter.
    cur: usize,
    /// El último byte fue un `\r`: si viene un `\n` detrás es el mismo salto.
    cr_previo: bool,
    eco: bool,
    /// Texto insertado antes de leer (p. ej. tras dictado por voz).
    prefijo: Option<String>,
    /// Push-to-talk: F4 → transcripción insertada en la línea.
    hook_ptt: Option<fn() -> Option<String>>,
    /// Líneas aceptadas, de la más vieja a la más nueva.
    historico: VecDeque<String>,
    /// Entrada del histórico que se está mostrando (`None`: la línea nueva).
    hist_pos: Option<usize>,
    /// Lo que había escrito antes de pulsar flecha arriba.
    borrador: String,
    /// 0 nada, 1 `ESC`, 2 `ESC [`, 3 `ESC O`.
    esc: u8,
    /// Parámetro numérico de la CSI en curso (`ESC [ 3 ~` → 3).
    esc_param: u16,
    /// Bytes de un carácter UTF-8 a medias y cuántos le faltan.
    utf8_pend: [u8; 4],
    utf8_n: usize,
    utf8_falta: usize,
}

impl Default for Lector {
    fn default() -> Self {
        Self::new()
    }
}

impl Lector {
    pub fn new() -> Lector {
        Lector {
            linea: [0u8; MAX_LINEA],
            len: 0,
            cur: 0,
            cr_previo: false,
            eco: true,
            prefijo: None,
            hook_ptt: None,
            historico: VecDeque::new(),
            hist_pos: None,
            borrador: String::new(),
            esc: 0,
            esc_param: 0,
            utf8_pend: [0; 4],
            utf8_n: 0,
            utf8_falta: 0,
        }
    }

    pub fn con_hook_ptt(mut self, hook: fn() -> Option<String>) -> Lector {
        self.hook_ptt = Some(hook);
        self
    }

    pub fn con_texto_inicial(mut self, texto: &str) -> Lector {
        self.prefijo = Some(String::from(texto));
        self
    }

    /// Sin eco: para cuando quien llama ya lo hace, o no se quiere ver.
    pub fn sin_eco(mut self) -> Lector {
        self.eco = false;
        self
    }

    /// Añade una línea al histórico (la carga desde fichero de `sosh`, por
    /// ejemplo). Se saltan las vacías y las repetidas seguidas.
    pub fn anadir_historico(&mut self, linea: &str) {
        if linea.trim().is_empty() || self.historico.back().map(|s| s.as_str()) == Some(linea) {
            return;
        }
        if self.historico.len() >= MAX_HISTORICO {
            self.historico.pop_front();
        }
        self.historico.push_back(String::from(linea));
    }

    /// El histórico, de la entrada más vieja a la más nueva.
    pub fn historico(&self) -> impl Iterator<Item = &str> {
        self.historico.iter().map(|s| s.as_str())
    }

    /// Bloquea hasta tener una línea completa.
    ///
    /// - `Ok(Some(s))`: línea (sin el salto).
    /// - `Ok(None)`: fin de entrada (Ctrl-D en línea vacía).
    /// - `Err(e)`: error de lectura (p. ej. `EBADF` si el spawn robó stdin).
    ///   No es EOF: quien llama debe distinguirlo para no salir como con `exit`.
    ///
    /// Una línea que no sea UTF-8 válido se descarta con aviso y se espera a
    /// la siguiente.
    pub fn siguiente(&mut self) -> Result<Option<String>, i64> {
        if let Some(p) = self.prefijo.take() {
            self.insertar(p.as_bytes());
        }
        loop {
            let mut byte = [0u8; 1];
            let n = sys::read(0, &mut byte);
            if n == -(abi::EINTR as i64) {
                // Con señales capturadas, sólo SIGINT es Ctrl-C: cualquier otra
                // (SIGWINCH, SIGCHLD…) interrumpe el `read` sin que el usuario
                // haya pedido nada, y la línea a medias se conserva. Sin nada
                // capturado, el `EINTR` viene del Ctrl-C de una shell sin
                // manejadores (caso especial del kernel).
                if crate::senal::llegadas() != 0 && !crate::senal::tomar(abi::SIGINT) {
                    continue;
                }
                self.reiniciar();
                self.eco_str("^C\n");
                continue;
            }
            if n < 0 {
                return Err(n);
            }
            if n == 0 {
                // El kernel trata Ctrl-D como VEOF: `read` = 0. En línea
                // vacía es fin de entrada; con texto pendiente se ignora
                // (el siguiente `read` espera más teclas).
                if self.len == 0 {
                    self.eco_str("\n");
                    return Ok(None);
                }
                continue;
            }
            let c = byte[0];
            if self.comer_esc(c) {
                continue;
            }
            let cr = core::mem::replace(&mut self.cr_previo, c == b'\r');
            if c >= 0x80 {
                self.byte_utf8(c);
                continue;
            }
            // Un ASCII en mitad de una secuencia la corta: se tira lo a medias.
            self.utf8_falta = 0;
            self.utf8_n = 0;
            match c {
                b'\n' if cr => {}
                b'\r' | b'\n' => {
                    self.eco_str("\n");
                    let len = self.len;
                    self.reiniciar();
                    match core::str::from_utf8(&self.linea[..len]) {
                        Ok(s) => {
                            let s = String::from(s);
                            self.anadir_historico(&s);
                            return Ok(Some(s));
                        }
                        Err(_) => crate::println!("entrada descartada: no es UTF-8 válido"),
                    }
                }
                // Ctrl-D en línea vacía = fin de entrada; con algo escrito
                // borra bajo el cursor, como en bash.
                0x04 => {
                    if self.len == 0 {
                        self.eco_str("\n");
                        return Ok(None);
                    }
                    self.borrar_delante();
                }
                0x01 => self.ir_a(0),
                0x05 => self.ir_a(self.len),
                0x02 => self.izquierda(),
                0x06 => self.derecha(),
                0x0b => self.cortar(self.cur, self.len),
                0x15 => self.cortar(0, self.cur),
                0x17 => {
                    let ini = self.inicio_palabra();
                    self.cortar(ini, self.cur);
                }
                0x08 | 0x7f => self.borrar_detras(),
                // F4 (keymap) → push-to-talk
                0x12 => {
                    if let Some(hook) = self.hook_ptt {
                        if let Some(texto) = hook() {
                            self.insertar(texto.as_bytes());
                        }
                    }
                }
                _ if c >= 0x20 => self.insertar(&[c]),
                _ => {}
            }
        }
    }

    fn reiniciar(&mut self) {
        self.len = 0;
        self.cur = 0;
        self.hist_pos = None;
        self.borrador.clear();
        self.utf8_n = 0;
        self.utf8_falta = 0;
    }

    /// Junta los bytes de un carácter UTF-8 y lo inserta cuando está entero.
    fn byte_utf8(&mut self, c: u8) {
        if self.utf8_falta == 0 {
            let total = match c {
                0xC0..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xF7 => 4,
                // Continuación suelta o byte imposible: se deja pasar tal
                // cual y `siguiente` lo rechazará al validar la línea.
                _ => {
                    self.insertar(&[c]);
                    return;
                }
            };
            self.utf8_pend[0] = c;
            self.utf8_n = 1;
            self.utf8_falta = total - 1;
            return;
        }
        self.utf8_pend[self.utf8_n] = c;
        self.utf8_n += 1;
        self.utf8_falta -= 1;
        if self.utf8_falta == 0 {
            let pend = self.utf8_pend;
            let n = self.utf8_n;
            self.utf8_n = 0;
            self.insertar(&pend[..n]);
        }
    }

    /// Caracteres (celdas en pantalla) en `linea[a..b]`.
    fn celdas(&self, a: usize, b: usize) -> usize {
        self.linea[a..b].iter().filter(|&&x| x & 0xC0 != 0x80).count()
    }

    fn atras(&self, celdas: usize) {
        if celdas > 0 {
            self.eco_str(&format!("\x1b[{celdas}D"));
        }
    }

    fn adelante(&self, celdas: usize) {
        if celdas > 0 {
            self.eco_str(&format!("\x1b[{celdas}C"));
        }
    }

    /// Repinta desde el cursor hasta el final, borra `sobra` celdas que
    /// quedaron detrás y devuelve el cursor a su sitio.
    fn repintar_cola(&self, sobra: usize) {
        if !self.eco {
            return;
        }
        let _ = sys::write_all(1, &self.linea[self.cur..self.len]);
        if sobra > 0 {
            self.eco_str("\x1b[K");
        }
        self.atras(self.celdas(self.cur, self.len));
    }

    fn insertar(&mut self, bytes: &[u8]) {
        let n = bytes.len().min(self.linea.len() - self.len);
        if n == 0 {
            return;
        }
        // No partir un carácter si el tope corta por la mitad.
        let mut n = n;
        while n < bytes.len() && n > 0 && bytes[n] & 0xC0 == 0x80 {
            n -= 1;
        }
        let bytes = &bytes[..n];
        self.linea.copy_within(self.cur..self.len, self.cur + n);
        self.linea[self.cur..self.cur + n].copy_from_slice(bytes);
        self.len += n;
        self.cur += n;
        // El eco por `write_all`: si el pipe está lleno, un `write` suelto
        // devuelve 0 y el carácter desaparece de la pantalla sin que nada lo
        // diga.
        if self.eco {
            let _ = sys::write_all(1, bytes);
        }
        if self.cur < self.len {
            self.repintar_cola(0);
        }
    }

    fn char_atras(&self, pos: usize) -> usize {
        let mut p = pos;
        while p > 0 {
            p -= 1;
            if self.linea[p] & 0xC0 != 0x80 {
                break;
            }
        }
        p
    }

    fn char_delante(&self, pos: usize) -> usize {
        let mut p = pos;
        if p < self.len {
            p += 1;
            while p < self.len && self.linea[p] & 0xC0 == 0x80 {
                p += 1;
            }
        }
        p
    }

    /// Quita `linea[a..b]` (con `a <= cur <= b` o el rango entero detrás o
    /// delante del cursor) y repinta.
    fn cortar(&mut self, a: usize, b: usize) {
        if a >= b {
            return;
        }
        let celdas = self.celdas(a, b);
        if self.cur > a {
            self.atras(self.celdas(a, self.cur));
        }
        self.linea.copy_within(b..self.len, a);
        self.len -= b - a;
        self.cur = a;
        if self.cur == self.len && celdas > 0 && self.eco {
            // Al final basta con limpiar; así el caso común (retroceso al
            // final) sigue siendo el `\b \b` de siempre.
            if celdas == 1 {
                self.eco_str(" \x08");
            } else {
                self.eco_str("\x1b[K");
            }
            return;
        }
        self.repintar_cola(celdas);
    }

    fn borrar_detras(&mut self) {
        if self.cur == 0 {
            return;
        }
        let a = self.char_atras(self.cur);
        if self.cur == self.len {
            // Camino de siempre, sin secuencias de escape.
            self.len = a;
            self.cur = a;
            self.eco_str("\x08 \x08");
            return;
        }
        self.cortar(a, self.cur);
    }

    fn borrar_delante(&mut self) {
        let b = self.char_delante(self.cur);
        self.cortar(self.cur, b);
    }

    fn izquierda(&mut self) {
        if self.cur > 0 {
            self.cur = self.char_atras(self.cur);
            self.atras(1);
        }
    }

    fn derecha(&mut self) {
        if self.cur < self.len {
            self.cur = self.char_delante(self.cur);
            self.adelante(1);
        }
    }

    fn ir_a(&mut self, pos: usize) {
        if pos < self.cur {
            self.atras(self.celdas(pos, self.cur));
        } else {
            self.adelante(self.celdas(self.cur, pos));
        }
        self.cur = pos;
    }

    /// Principio de la palabra que acaba en el cursor (Ctrl-W): salta los
    /// espacios y luego lo que no lo sea.
    fn inicio_palabra(&self) -> usize {
        let mut p = self.cur;
        while p > 0 && self.linea[p - 1] == b' ' {
            p -= 1;
        }
        while p > 0 && self.linea[p - 1] != b' ' {
            p -= 1;
        }
        p
    }

    /// `true` si el byte formaba parte de una secuencia de escape y no hay que
    /// insertarlo.
    fn comer_esc(&mut self, c: u8) -> bool {
        match self.esc {
            0 if c == 0x1b => {
                self.esc = 1;
                true
            }
            0 => false,
            1 if c == b'[' => {
                self.esc = 2;
                self.esc_param = 0;
                true
            }
            // `ESC O A`: flechas en modo cursor de aplicación (algunos
            // clientes SSH).
            1 if c == b'O' => {
                self.esc = 3;
                true
            }
            // Parámetros (`ESC [ 3 ~`, `ESC [ 1 ; 5 C`): se guarda el primero
            // y se come hasta el byte final.
            2 if c.is_ascii_digit() => {
                if self.esc_param < 1000 {
                    self.esc_param = self.esc_param * 10 + (c - b'0') as u16;
                }
                true
            }
            2 if c == b';' => true,
            2 | 3 => {
                self.esc = 0;
                match c {
                    b'A' => self.historico_atras(),
                    b'B' => self.historico_adelante(),
                    b'C' => self.derecha(),
                    b'D' => self.izquierda(),
                    b'H' => self.ir_a(0),
                    b'F' => self.ir_a(self.len),
                    b'~' => match self.esc_param {
                        1 | 7 => self.ir_a(0),
                        4 | 8 => self.ir_a(self.len),
                        3 => self.borrar_delante(),
                        _ => {}
                    },
                    _ => {}
                }
                true
            }
            // `ESC` suelto seguido de otra cosa: se olvida el ESC y el byte
            // se trata como normal.
            _ => {
                self.esc = 0;
                false
            }
        }
    }

    fn historico_atras(&mut self) {
        let pos = match self.hist_pos {
            None => {
                if self.historico.is_empty() {
                    return;
                }
                self.borrador = self.texto_actual();
                self.historico.len() - 1
            }
            Some(0) => return,
            Some(p) => p - 1,
        };
        self.hist_pos = Some(pos);
        let texto = self.historico[pos].clone();
        self.reemplazar(&texto);
    }

    fn historico_adelante(&mut self) {
        let Some(p) = self.hist_pos else {
            return;
        };
        let texto = if p + 1 < self.historico.len() {
            self.hist_pos = Some(p + 1);
            self.historico[p + 1].clone()
        } else {
            self.hist_pos = None;
            core::mem::take(&mut self.borrador)
        };
        self.reemplazar(&texto);
    }

    fn texto_actual(&self) -> String {
        core::str::from_utf8(&self.linea[..self.len])
            .map(String::from)
            .unwrap_or_default()
    }

    /// Sustituye la línea entera y deja el cursor al final.
    fn reemplazar(&mut self, texto: &str) {
        self.ir_a(0);
        let viejas = self.celdas(0, self.len);
        let mut n = texto.len().min(self.linea.len());
        while !texto.is_char_boundary(n) {
            n -= 1;
        }
        self.linea[..n].copy_from_slice(&texto.as_bytes()[..n]);
        self.len = n;
        self.cur = n;
        if self.eco {
            let _ = sys::write_all(1, &self.linea[..n]);
            if viejas > self.celdas(0, n) {
                self.eco_str("\x1b[K");
            }
        }
    }

    fn eco_str(&self, s: &str) {
        if self.eco {
            let _ = sys::write_all(1, s.as_bytes());
        }
    }
}

/// Trocea el contenido de un fichero de histórico en líneas no vacías (las
/// que no sean UTF-8 válido se saltan).
pub fn lineas_de(datos: &[u8]) -> Vec<&str> {
    datos
        .split(|&b| b == b'\n')
        .filter_map(|l| core::str::from_utf8(l).ok())
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
        .collect()
}
