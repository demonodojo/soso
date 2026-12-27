//! Consola framebuffer mínima (UEFI GOP / bootloader).
//!
//! Buffer de texto de hasta 240×135 celdas (recortado a la resolución real).
//! Decodifica UTF-8 con estado (eco byte a byte desde userspace) y pinta un
//! glifo 8×8 o 12×12 por carácter Unicode (ASCII + Latin-1 + €), según
//! resolución.
//!
//! # Rotación
//!
//! Hay dos sistemas de coordenadas. El *lógico* es donde vive la consola: es
//! el que usan las celdas de texto y donde el shadow buffer guarda los píxeles.
//! El *físico* es el buffer del GOP. En un panel normal coinciden; en uno
//! montado girado (Steam Deck: 800×1280 vertical nativo) el volcado aplica la
//! rotación de `soso_hw::fbrot`.
//!
//! El volcado recorre **líneas físicas**, no lógicas: leer del shadow con
//! salto es barato porque está en RAM cacheada, mientras que escribir al GOP
//! salteado sería carísimo sobre memoria WC/UC. Con esa orientación, una
//! pantalla rotada cuesta lo mismo que el `memcpy` que ya hacía el scroll.

use alloc::vec::Vec;
use bootloader_api::info::{FrameBufferInfo, PixelFormat};
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use font8x8::legacy::{BASIC_LEGACY, LATIN_LEGACY};
use soso_abi::{FbInfo, FB_FMT_BGR, FB_FMT_RGB, FB_FMT_U8};
use soso_hw::fbrot::{self, Rot};
use spin::Mutex;

#[path = "font12x12.rs"]
mod font12x12;

const CELL_SPACE: u16 = b' ' as u16;

/// Atributos de una celda: color del texto (bits 0–8) y del fondo (bits
/// 9–17) —índice de la paleta de 256 de xterm, o `COLOR_DEF`— más vídeo
/// inverso, negrita, tenue y subrayado. El color real (`38;2;r;g;b`) se
/// aproxima al más cercano de la paleta.
type Attr = u32;
const COLOR_DEF: Attr = 256;
const FG_MASK: Attr = 0x1ff;
const BG_SHIFT: u32 = 9;
const BG_MASK: Attr = 0x1ff << BG_SHIFT;
const ATTR_DEF: Attr = COLOR_DEF | (COLOR_DEF << BG_SHIFT);
const ATTR_INV: Attr = 1 << 18;
const ATTR_BOLD: Attr = 1 << 19;
const ATTR_UNDER: Attr = 1 << 20;
const ATTR_DIM: Attr = 1 << 21;
const NEGRO: (u8, u8, u8) = (0, 0, 0);

/// Paleta ANSI (0–7 normales, 8–15 brillantes).
const PALETA: [(u8, u8, u8); 16] = [
    (0x00, 0x00, 0x00),
    (0xcd, 0x31, 0x31),
    (0x0d, 0xbc, 0x79),
    (0xe5, 0xe5, 0x10),
    (0x3b, 0x78, 0xff),
    (0xbc, 0x3f, 0xbc),
    (0x11, 0xa8, 0xcd),
    (0xe5, 0xe5, 0xe5),
    (0x76, 0x76, 0x76),
    (0xf1, 0x4c, 0x4c),
    (0x23, 0xd1, 0x8b),
    (0xf5, 0xf5, 0x43),
    (0x5c, 0x9c, 0xff),
    (0xd6, 0x70, 0xd6),
    (0x29, 0xb8, 0xdb),
    (0xff, 0xff, 0xff),
];

/// Color `i` de la paleta de 256 de xterm: 16 ANSI, cubo 6×6×6 y 24 grises.
fn paleta256(i: usize) -> (u8, u8, u8) {
    const NIVEL: [u8; 6] = [0, 95, 135, 175, 215, 255];
    match i {
        0..=15 => PALETA[i],
        16..=231 => {
            let n = i - 16;
            (NIVEL[n / 36], NIVEL[(n / 6) % 6], NIVEL[n % 6])
        }
        _ => {
            let g = (8 + 10 * (i.min(255) - 232)) as u8;
            (g, g, g)
        }
    }
}

/// Índice de la paleta de 256 más cercano a un color real: el mejor del cubo
/// o de la rampa de grises.
fn rgb_a_256(r: usize, g: usize, b: usize) -> Attr {
    let nivel = |v: usize| -> usize {
        if v < 48 {
            0
        } else if v < 115 {
            1
        } else {
            ((v - 35) / 40).min(5)
        }
    };
    let (ri, gi, bi) = (nivel(r), nivel(g), nivel(b));
    let cubo = 16 + 36 * ri + 6 * gi + bi;
    let media = (r + g + b) / 3;
    let gris = if media < 8 { 232 } else { (232 + (media - 8) / 10).min(255) };
    let dist = |i: usize| {
        let (pr, pg, pb) = paleta256(i);
        let d = |a: usize, b: u8| (a as isize - b as isize).pow(2) as usize;
        d(r, pr) + d(g, pg) + d(b, pb)
    };
    (if dist(gris) < dist(cubo) { gris } else { cubo }) as Attr
}

/// Colores de texto y fondo de una celda, con negrita, tenue e inverso.
fn colores(attr: Attr) -> ((u8, u8, u8), (u8, u8, u8)) {
    let mut fi = (attr & FG_MASK) as usize;
    let bi = ((attr & BG_MASK) >> BG_SHIFT) as usize;
    // Negrita = color brillante, como los terminales de 16 colores.
    if attr & ATTR_BOLD != 0 && fi < 8 {
        fi += 8;
    }
    let mut fg = if fi == COLOR_DEF as usize {
        if attr & ATTR_BOLD != 0 { (0xff, 0xff, 0xff) } else { FG }
    } else {
        paleta256(fi)
    };
    if attr & ATTR_DIM != 0 {
        fg = (fg.0 / 2 + 16, fg.1 / 2 + 16, fg.2 / 2 + 16);
    }
    let bg = if bi == COLOR_DEF as usize { NEGRO } else { paleta256(bi) };
    if attr & ATTR_INV != 0 {
        (bg, fg)
    } else {
        (fg, bg)
    }
}

/// Intérprete de secuencias de escape (subconjunto de xterm/VT100).
///
/// CSI: cursor (`H f A B C D E F G d`), borrado (`J K X`), insertar y borrar
/// (`@ P L M`), scroll (`S T` y región con `r`), colores y estilo (`m`, con 256
/// colores y color real), guardar cursor (`s u`) y consultas (`n`, `c`).
/// Privados: `?25` (cursor) y `?47/1047/1049` (pantalla alternativa).
/// ESC: `7 8` (guardar cursor), `D E M` (bajar, línea nueva, subir con
/// scroll) y `c` (reinicio). OSC/DCS/APC/PM (`ESC ] … BEL`, títulos) y los
/// juegos de caracteres (`ESC ( B`) se consumen sin pintar nada: antes salían
/// como texto.
#[derive(Clone, Copy)]
struct Esc {
    /// 0 = texto, 1 = tras ESC, 2 = CSI, 3 = cadena (OSC…), 4 = ESC dentro
    /// de una cadena, 5 = saltar un byte (`ESC ( B`).
    modo: u8,
    privado: bool,
    /// Hubo bytes intermedios (`CSI 0 SP q`): no se ejecuta.
    intermedio: bool,
    p: [u16; 16],
    n: usize,
    cur: u16,
    hay: bool,
}

/// Lo que pide una secuencia completa.
enum Accion {
    Csi(u8),
    Esc(u8),
}

impl Esc {
    const fn new() -> Self {
        Self {
            modo: 0,
            privado: false,
            intermedio: false,
            p: [0; 16],
            n: 0,
            cur: 0,
            hay: false,
        }
    }

    fn param(&self, i: usize, def: usize) -> usize {
        if i < self.n && self.p[i] != 0 {
            self.p[i] as usize
        } else {
            def
        }
    }

    /// Parámetro tal cual (0 incluido); `None` si no se dio.
    fn crudo(&self, i: usize) -> Option<usize> {
        (i < self.n).then(|| self.p[i] as usize)
    }

    fn cerrar_param(&mut self) {
        if self.n < self.p.len() {
            self.p[self.n] = self.cur;
            self.n += 1;
        }
        self.cur = 0;
        self.hay = false;
    }

    /// Consume un byte. Devuelve la acción de una secuencia completa.
    fn byte(&mut self, b: u8) -> Option<Accion> {
        match self.modo {
            0 => {
                self.modo = 1;
                None
            }
            1 => {
                match b {
                    b'[' => {
                        *self = Esc::new();
                        self.modo = 2;
                    }
                    b']' | b'P' | b'_' | b'^' | b'X' => self.modo = 3,
                    b'(' | b')' | b'*' | b'+' | b'-' | b'.' | b'/' | b'#' | b'%' | b' ' => {
                        self.modo = 5
                    }
                    0x1b => {}
                    _ => {
                        self.modo = 0;
                        return Some(Accion::Esc(b));
                    }
                }
                None
            }
            3 => {
                match b {
                    0x07 => self.modo = 0,
                    0x1b => self.modo = 4,
                    _ => {}
                }
                None
            }
            4 => {
                // `ESC \` (ST) cierra la cadena; otra cosa también: mejor
                // perder una secuencia que tragarse la pantalla entera.
                self.modo = if b == 0x1b { 4 } else { 0 };
                None
            }
            5 => {
                self.modo = 0;
                None
            }
            _ => match b {
                b'0'..=b'9' => {
                    self.cur = self.cur.saturating_mul(10).saturating_add((b - b'0') as u16);
                    self.hay = true;
                    None
                }
                b';' | b':' => {
                    self.cerrar_param();
                    None
                }
                0x3c..=0x3f => {
                    self.privado = true;
                    None
                }
                0x20..=0x2f => {
                    self.intermedio = true;
                    None
                }
                0x1b => {
                    self.modo = 1;
                    None
                }
                0x40..=0x7e => {
                    if self.hay || self.n > 0 {
                        self.cerrar_param();
                    }
                    self.modo = 0;
                    if self.intermedio {
                        None
                    } else {
                        Some(Accion::Csi(b))
                    }
                }
                _ => None,
            },
        }
    }
}

/// Pantalla guardada por `ESC [ ? 1049 h`.
struct PantallaGuardada {
    text: Vec<[u16; COLS]>,
    attrs: Vec<[Attr; COLS]>,
    row: usize,
    col: usize,
}

struct Utf8Acc {
    buf: [u8; 4],
    len: u8,
    need: u8,
}

impl Utf8Acc {
    const fn new() -> Self {
        Self {
            buf: [0; 4],
            len: 0,
            need: 0,
        }
    }

    fn reset(&mut self) {
        self.len = 0;
        self.need = 0;
    }

    /// Devuelve `Some(cp)` cuando hay un carácter completo; `None` si falta
    /// continuación. Secuencias inválidas emiten `?`.
    fn feed(&mut self, b: u8) -> Option<u16> {
        if self.len == 0 {
            if b < 0x80 {
                return Some(b as u16);
            }
            self.buf[0] = b;
            self.len = 1;
            self.need = if b & 0xE0 == 0xC0 {
                2
            } else if b & 0xF0 == 0xE0 {
                3
            } else if b & 0xF8 == 0xF0 {
                4
            } else {
                self.reset();
                return Some(b'?' as u16);
            };
            return None;
        }

        if b & 0xC0 != 0x80 {
            self.reset();
            return Some(b'?' as u16);
        }

        self.buf[self.len as usize] = b;
        self.len += 1;
        if self.len < self.need {
            return None;
        }

        let cp = decode_utf8(&self.buf[..self.len as usize]);
        self.reset();
        Some(cp)
    }
}

fn decode_utf8(bytes: &[u8]) -> u16 {
    let c = match bytes {
        [b0, b1] if b0 & 0xE0 == 0xC0 => {
            let cp = ((b0 & 0x1F) as u32) << 6 | (b1 & 0x3F) as u32;
            if cp < 0x80 {
                return b'?' as u16;
            }
            cp
        }
        [b0, b1, b2] if b0 & 0xF0 == 0xE0 => {
            ((b0 & 0x0F) as u32) << 12 | ((b1 & 0x3F) as u32) << 6 | (b2 & 0x3F) as u32
        }
        [b0, b1, b2, b3] if b0 & 0xF8 == 0xF0 => {
            let cp = ((b0 & 0x07) as u32) << 18
                | ((b1 & 0x3F) as u32) << 12
                | ((b2 & 0x3F) as u32) << 6
                | (b3 & 0x3F) as u32;
            if cp > 0xFFFF {
                return b'?' as u16;
            }
            cp
        }
        _ => return b'?' as u16,
    };
    if c > 0xFFFF {
        b'?' as u16
    } else {
        c as u16
    }
}

struct FbState {
    ptr: *mut u8,
    /// Copia en RAM de la consola, en **coordenadas lógicas**: aquí se pinta
    /// todo y de aquí sale el volcado al GOP (nunca se lee la VRAM del
    /// firmware AMD/UEFI). El scroll es un memmove sobre este buffer.
    shadow: Vec<u8>,
    info: FrameBufferInfo,
    mapped_height: usize,
    /// Rotación aplicada al volcar el shadow al GOP.
    rot: Rot,
    /// Dimensiones lógicas: `info.width`×`mapped_height` traspuestas si rota.
    log_w: usize,
    log_h: usize,
    row: usize,
    col: usize,
    cell_w: usize,
    cell_h: usize,
    glyph_w: usize,
    glyph_h: usize,
    text: Vec<[u16; COLS]>,
    /// Atributos de cada celda (`ATTR_*`), paralelos a `text`.
    attrs: Vec<[Attr; COLS]>,
    /// Atributos con que se escribe ahora (SGR).
    attr: Attr,
    esc: Esc,
    /// Región de scroll (`CSI r`), filas inclusivas. `bot == usize::MAX` =
    /// hasta la última fila.
    scroll_top: usize,
    scroll_bot: usize,
    /// Cursor guardado por `ESC 7` / `CSI s`.
    guardado: Option<(usize, usize, Attr)>,
    /// Respuesta a una consulta (`CSI 6n`): se entrega como entrada de
    /// teclado al soltar el candado.
    respuesta: [u8; 32],
    respuesta_len: usize,
    cursor_visible: bool,
    alt: Option<PantallaGuardada>,
    rowbuf: Vec<u8>,
    /// Una línea física, para volcar rotado con escrituras secuenciales.
    linebuf: Vec<u8>,
    utf8: Utf8Acc,
    /// Instante (`tsc::now_ns`) del último scroll: decide si el siguiente es
    /// de una fila o un salto de ráfaga (`filas_salto`).
    last_scroll_ns: u64,
}

unsafe impl Send for FbState {}

static FB: Mutex<Option<FbState>> = Mutex::new(None);
static GRAPHICS_MODE: AtomicBool = AtomicBool::new(false);
/// Proceso dueño del modo gráfico (0 = consola del kernel).
static FB_OWNER: AtomicU64 = AtomicU64::new(0);
/// Vigilante del dueño: plazo que declaró (`SYS_FB_KEEPALIVE`) y última señal.
/// `0` en el plazo = vigilante apagado (consola o app que no lo pidió).
static KEEPALIVE_MS: AtomicU64 = AtomicU64::new(0);
static KEEPALIVE_AT: AtomicU64 = AtomicU64::new(0);
/// El vigilante mató al dueño; el scheduler lo cuenta en `dmesg` sin imprimir
/// desde el handler del temporizador.
static VIGILANTE_SALTO: AtomicBool = AtomicBool::new(false);
/// Páginas del GOP remapeadas a write-combining (`usize::MAX` = no se pudo).
static WC_PAGES: AtomicUsize = AtomicUsize::new(usize::MAX);
/// Dirección física del GOP, para el log de arranque.
static FB_PHYS: AtomicU64 = AtomicU64::new(0);

const COLS: usize = 240;
const ROWS: usize = 135;
const GLYPH_W: usize = 8;
const GLYPH_H: usize = 8;
const FG: (u8, u8, u8) = (0xc8, 0xd0, 0xb0);

/// Glifo 8×8 para U+20AC (€), ausente en LATIN_LEGACY.
const GLYPH_EURO: [u8; 8] = [
    0b00111100, 0b01100110, 0b01100000, 0b00111100, 0b01100000, 0b01100110, 0b00111100, 0b00000000,
];

fn bytes_per_scanline(info: &FrameBufferInfo) -> usize {
    info.stride * info.bytes_per_pixel
}

/// Copia al GOP con stores **non-temporal de 16 bytes** (`movntdq`).
///
/// El GOP es memoria UC o, tras `arch::pat`, WC: nunca pasa por la caché, así
/// que lo que cuesta es el número de transacciones. Un `memcpy` normal usa
/// `movaps` y en silicio (AMD GOP en concreto) eso es #GP por alineación: el
/// arranque se clavaba al primer scroll, antes de `fatlog`. La versión que
/// lo sustituyó (stores `u32` volátiles) no fallaba, pero en la ROG eran dos
/// millones de escrituras UC serializadas por pantalla (~100 ms por scroll).
///
/// Aquí el destino se alinea a 16 a mano con stores de 4/1 bytes (por eso
/// `movntdq`, que exige alineación, no puede fallar), el grueso va en
/// ráfagas de 16 bytes que el WC agrupa en líneas de 64, y la cola vuelve a
/// 4/1. El origen (shadow en RAM) se lee sin alinear. Quien llame debe cerrar
/// con `sfence` (`fin_copia_gop`): los stores NT son débilmente ordenados.
unsafe fn copy_to_gop(dst: *mut u8, src: *const u8, mut n: usize) {
    use core::arch::x86_64::{__m128i, _mm_loadu_si128, _mm_stream_si128};
    unsafe {
        let mut d = dst;
        let mut s = src;
        // Cabecera: hasta que el destino quede alineado a 16.
        while n > 0 && (d as usize) & 15 != 0 {
            if n >= 4 && (d as usize) & 3 == 0 {
                core::ptr::write_volatile(
                    d.cast::<u32>(),
                    core::ptr::read_unaligned(s.cast::<u32>()),
                );
                d = d.add(4);
                s = s.add(4);
                n -= 4;
            } else {
                core::ptr::write_volatile(d, core::ptr::read(s));
                d = d.add(1);
                s = s.add(1);
                n -= 1;
            }
        }
        while n >= 16 {
            let v = _mm_loadu_si128(s.cast::<__m128i>());
            _mm_stream_si128(d.cast::<__m128i>(), v);
            d = d.add(16);
            s = s.add(16);
            n -= 16;
        }
        while n >= 4 {
            core::ptr::write_volatile(d.cast::<u32>(), core::ptr::read_unaligned(s.cast::<u32>()));
            d = d.add(4);
            s = s.add(4);
            n -= 4;
        }
        while n > 0 {
            core::ptr::write_volatile(d, core::ptr::read(s));
            d = d.add(1);
            s = s.add(1);
            n -= 1;
        }
    }
}

/// Cierra una ronda de `copy_to_gop`: drena los búferes WC / stores NT para
/// que el panel vea los píxeles ahora y no cuando la CPU los desaloje.
#[inline]
fn fin_copia_gop() {
    unsafe { core::arch::x86_64::_mm_sfence() };
}

/// Bytes por línea **lógica** del shadow (sin el stride del panel: el shadow
/// es compacto).
fn bytes_per_logical_line(st: &FbState) -> usize {
    st.log_w * st.info.bytes_per_pixel
}

/// Vuelca al GOP el rectángulo lógico `(x0, y0, w, h)` aplicando la rotación.
///
/// Recorre las líneas del **destino físico** para que las escrituras al GOP
/// sean secuenciales; el salto se paga leyendo el shadow, que está en RAM.
fn flush_rect(st: &mut FbState, x0: usize, y0: usize, w: usize, h: usize) {
    let bpp = st.info.bytes_per_pixel;
    let bpl_f = bytes_per_scanline(&st.info);
    let bpl_l = bytes_per_logical_line(st);
    let x1 = (x0 + w).min(st.log_w);
    let y1 = (y0 + h).min(st.log_h);
    if x0 >= x1 || y0 >= y1 || bpp == 0 {
        return;
    }

    // Sin rotación el shadow y el panel tienen la misma orientación: cada
    // línea lógica es una línea física y basta copiarla entera.
    if st.rot.lineal() {
        let row_bytes = (x1 - x0) * bpp;
        for y in y0..y1 {
            let src = y * bpl_l + x0 * bpp;
            let dst = y * bpl_f + x0 * bpp;
            if dst + row_bytes > st.info.byte_len || src + row_bytes > st.shadow.len() {
                break;
            }
            unsafe {
                copy_to_gop(st.ptr.add(dst), st.shadow.as_ptr().add(src), row_bytes);
            }
        }
        fin_copia_gop();
        return;
    }

    let phys_w = st.info.width;
    let phys_h = st.mapped_height;
    let mut line = core::mem::take(&mut st.linebuf);

    // Cada línea física del destino es una fila o una columna del shadow, en
    // un sentido u otro. `paso` es el desplazamiento en el shadow entre dos
    // píxeles consecutivos de esa línea física.
    let (n_lineas, n_px, paso): (usize, usize, isize) = match st.rot {
        Rot::R90 | Rot::R270 => (x1 - x0, y1 - y0, bpl_l as isize),
        _ => (y1 - y0, x1 - x0, bpp as isize),
    };
    let paso = match st.rot {
        // El píxel físico avanza mientras el lógico retrocede.
        Rot::R270 | Rot::R180 => -paso,
        _ => paso,
    };

    for i in 0..n_lineas {
        // Origen en el shadow del primer píxel de esta línea física, y su
        // esquina en el panel.
        let (src0, px, py) = match st.rot {
            Rot::R90 => {
                let x = x0 + i;
                (y0 * bpl_l + x * bpp, y0, phys_h - 1 - x)
            }
            Rot::R270 => {
                let x = x0 + i;
                ((y1 - 1) * bpl_l + x * bpp, phys_w - y1, x)
            }
            _ => {
                let y = y0 + i;
                (y * bpl_l + (x1 - 1) * bpp, phys_w - x1, phys_h - 1 - y)
            }
        };
        let bytes = n_px * bpp;
        if line.len() < bytes {
            continue;
        }
        let mut src = src0 as isize;
        let mut off = 0usize;
        for _ in 0..n_px {
            if src < 0 || src as usize + bpp > st.shadow.len() {
                break;
            }
            let s = src as usize;
            line[off..off + bpp].copy_from_slice(&st.shadow[s..s + bpp]);
            off += bpp;
            src += paso;
        }
        let dst = py * bpl_f + px * bpp;
        if dst + off > st.info.byte_len {
            continue;
        }
        unsafe {
            copy_to_gop(st.ptr.add(dst), line.as_ptr(), off);
        }
    }
    st.linebuf = line;
    fin_copia_gop();
}

/// Vuelca la consola entera.
fn flush_all(st: &mut FbState) {
    flush_rect(st, 0, 0, st.log_w, st.log_h);
}

fn mapped_height(info: &FrameBufferInfo) -> usize {
    let bpl = bytes_per_scanline(info);
    if bpl == 0 {
        return info.height;
    }
    (info.byte_len / bpl).min(info.height)
}

/// Tamaño de celda en píxeles (glifo base 8×8 escalado proporcionalmente).
fn choose_cell_size(width: usize, height: usize) -> (usize, usize, usize) {
    // Paneles HD+: fuente Terminus 12×12 nativa (generada en build.rs).
    if width >= 1280 && height >= 720 {
        (12, font12x12::GLYPH_W, font12x12::GLYPH_H)
    } else {
        (GLYPH_W, GLYPH_W, GLYPH_H)
    }
}

/// Rango dentro de la celda para la fila/columna `g` del glifo 8×8.
fn glyph_cell_span(g: usize, cell: usize) -> (usize, usize) {
    let a = g * cell / GLYPH_W;
    let b = (g + 1) * cell / GLYPH_W;
    (a, b.max(a + 1))
}

fn glyph_row_cp(st: &FbState, cp: u16, row: usize) -> u16 {
    if row >= st.glyph_h {
        return 0;
    }
    if st.glyph_w == font12x12::GLYPH_W {
        return font12x12::row(cp, row);
    }
    if cp == 0x20AC {
        return GLYPH_EURO[row] as u16;
    }
    if cp < 0x80 {
        let idx = cp as usize;
        if idx < BASIC_LEGACY.len() {
            return BASIC_LEGACY[idx][row] as u16;
        }
    } else if (0xA0..=0xFF).contains(&cp) {
        let idx = (cp - 0xA0) as usize;
        if idx < LATIN_LEGACY.len() {
            return LATIN_LEGACY[idx][row] as u16;
        }
    }
    BASIC_LEGACY[b'?' as usize][row] as u16
}

fn glyph_native(st: &FbState) -> bool {
    st.cell_w == st.glyph_w && st.cell_h == st.glyph_h
}

/// Rotación pedida en el build (`SOSO_FB_ROT=0|90|180|270|auto`), o
/// automática por la forma del panel.
///
/// Un panel vertical se asume montado girado, que es el caso de la Steam Deck;
/// la anulación existe porque el sentido correcto (270 frente a 90) sólo se
/// confirma mirando la pantalla.
fn rot_inicial(phys_w: usize, phys_h: usize) -> Rot {
    match option_env!("SOSO_FB_ROT") {
        Some(spec) => Rot::parse(spec, phys_w, phys_h).unwrap_or(Rot::R0),
        None => Rot::automatica(phys_w, phys_h),
    }
}

pub fn init(buffer_start: u64, info: FrameBufferInfo) {
    let ptr = buffer_start as *mut u8;
    let mapped_height = mapped_height(&info);
    let rot = rot_inicial(info.width, mapped_height);
    let (log_w, log_h) = fbrot::dim_logica(rot, info.width, mapped_height);
    let (cell_w, glyph_w, glyph_h) = choose_cell_size(log_w, log_h);
    let cell_h = cell_w;
    let bpl_log = log_w * info.bytes_per_pixel;
    let rowbuf = alloc::vec![0u8; bpl_log * cell_h];
    // Una línea física completa: el volcado rotado la compone en RAM y la
    // escribe al GOP de una vez.
    let linebuf = alloc::vec![0u8; bytes_per_scanline(&info).max(bpl_log)];
    let shadow = alloc::vec![0u8; bpl_log * log_h];
    // Tipo de memoria del GOP: el bootloader lo deja WB, que sobre la MTRR UC
    // de la apertura es UC puro. Pasarlo a WC antes de escribir nada en él.
    crate::arch::pat::init_cpu();
    let wc = crate::mm::set_write_combining(buffer_start, info.byte_len as u64).ok();
    WC_PAGES.store(wc.unwrap_or(usize::MAX), Ordering::Relaxed);
    FB_PHYS.store(
        crate::mm::virt_to_phys(buffer_start).unwrap_or(0),
        Ordering::Relaxed,
    );
    unsafe {
        core::ptr::write_bytes(ptr, 0, bytes_per_scanline(&info) * mapped_height);
    }
    *FB.lock() = Some(FbState {
        ptr,
        shadow,
        info,
        mapped_height,
        rot,
        log_w,
        log_h,
        row: 0,
        col: 0,
        cell_w,
        cell_h,
        glyph_w,
        glyph_h,
        text: alloc::vec![[CELL_SPACE; COLS]; ROWS],
        attrs: alloc::vec![[ATTR_DEF; COLS]; ROWS],
        attr: ATTR_DEF,
        esc: Esc::new(),
        scroll_top: 0,
        scroll_bot: usize::MAX,
        guardado: None,
        respuesta: [0; 32],
        respuesta_len: 0,
        cursor_visible: true,
        alt: None,
        rowbuf,
        linebuf,
        utf8: Utf8Acc::new(),
        last_scroll_ns: 0,
    });
}

#[allow(dead_code)]
pub fn available() -> bool {
    FB.lock().is_some()
}

pub fn info_log() -> Option<(usize, usize, usize, usize, usize, usize)> {
    FB.lock().as_ref().map(|s| {
        (
            s.info.width,
            s.info.height,
            s.mapped_height,
            s.info.stride,
            s.info.bytes_per_pixel,
            s.cell_w,
        )
    })
}

/// Dirección física del GOP y páginas pasadas a WC (`None` si el PAT no lo
/// permitió), para el log de arranque.
pub fn mem_log() -> Option<(u64, Option<usize>)> {
    if !available() {
        return None;
    }
    let wc = match WC_PAGES.load(Ordering::Relaxed) {
        usize::MAX => None,
        n => Some(n),
    };
    Some((FB_PHYS.load(Ordering::Relaxed), wc))
}

/// Rotación activa y dimensiones lógicas, para el log de arranque.
pub fn rot_log() -> Option<(u16, usize, usize)> {
    FB.lock()
        .as_ref()
        .map(|s| (s.rot.grados(), s.log_w, s.log_h))
}

fn pack_pixel(st: &FbState, r: u8, g: u8, b: u8) -> [u8; 4] {
    let mut px = [0u8; 4];
    match st.info.pixel_format {
        PixelFormat::Rgb => {
            px[0] = r;
            px[1] = g;
            px[2] = b;
            px[3] = 0xff;
        }
        PixelFormat::Bgr => {
            px[0] = b;
            px[1] = g;
            px[2] = r;
            px[3] = 0xff;
        }
        PixelFormat::U8 => {
            px[0] = r.max(g).max(b);
        }
        _ => {
            px[0] = r;
            px[1] = g;
            px[2] = b;
            px[3] = 0xff;
        }
    }
    px
}

fn max_cols(st: &FbState) -> usize {
    COLS.min(st.log_w / st.cell_w)
}

fn max_rows(st: &FbState) -> usize {
    ROWS.min(st.log_h / st.cell_h)
}

fn fill_rect(st: &mut FbState, x0: usize, y0: usize, w: usize, h: usize, r: u8, g: u8, b: u8) {
    if w == 0 || h == 0 {
        return;
    }
    let x0 = x0.min(st.log_w);
    let y0 = y0.min(st.log_h);
    let w = w.min(st.log_w.saturating_sub(x0));
    let h = h.min(st.log_h.saturating_sub(y0));
    if w == 0 || h == 0 {
        return;
    }
    let bpp = st.info.bytes_per_pixel;
    let bpl = bytes_per_logical_line(st);
    let row_bytes = w * bpp;
    let start = y0 * bpl + x0 * bpp;
    if start + (h - 1) * bpl + row_bytes > st.shadow.len() {
        return;
    }
    if r == 0 && g == 0 && b == 0 {
        unsafe {
            if x0 == 0 && w == st.log_w && bpl * h <= st.shadow.len().saturating_sub(start) {
                core::ptr::write_bytes(st.shadow.as_mut_ptr().add(start), 0, bpl * h);
            } else {
                for dy in 0..h {
                    core::ptr::write_bytes(
                        st.shadow.as_mut_ptr().add(start + dy * bpl),
                        0,
                        row_bytes,
                    );
                }
            }
        }
        flush_rect(st, x0, y0, w, h);
        return;
    }
    let px = pack_pixel(st, r, g, b);
    unsafe {
        for dy in 0..h {
            let mut s = st.shadow.as_mut_ptr().add(start + dy * bpl);
            for _ in 0..w {
                core::ptr::copy_nonoverlapping(px.as_ptr(), s, bpp);
                s = s.add(bpp);
            }
        }
    }
    flush_rect(st, x0, y0, w, h);
}

/// Alto en píxeles de la raya del subrayado.
fn alto_subrayado(st: &FbState) -> usize {
    (st.cell_h / 12).max(1)
}

fn paint_glyph(st: &mut FbState, row: usize, col: usize, cp: u16) {
    let attr = st.attrs[row][col];
    let espacio = cp == CELL_SPACE || cp == 0;
    if espacio && attr & ATTR_UNDER == 0 {
        return;
    }
    let x0 = col * st.cell_w;
    let y0 = row * st.cell_h;
    let bpp = st.info.bytes_per_pixel;
    let bpl = bytes_per_logical_line(st);
    let (fg, _) = colores(attr);
    if attr & ATTR_UNDER != 0 {
        let h = alto_subrayado(st);
        let (cw, ch) = (st.cell_w, st.cell_h);
        fill_rect(st, x0, y0 + ch - h, cw, h, fg.0, fg.1, fg.2);
    }
    if espacio {
        return;
    }
    let px = pack_pixel(st, fg.0, fg.1, fg.2);
    let native = glyph_native(st);
    unsafe {
        for gy in 0..st.glyph_h {
            let bits = glyph_row_cp(st, cp, gy);
            for gx in 0..st.glyph_w {
                if bits & (1 << gx) == 0 {
                    continue;
                }
                let (px0, py0, pw, ph) = if native {
                    (x0 + gx, y0 + gy, 1, 1)
                } else {
                    let (sy0, sy1) = glyph_cell_span(gy, st.cell_h);
                    let (sx0, sx1) = glyph_cell_span(gx, st.cell_w);
                    (
                        x0 + sx0,
                        y0 + sy0,
                        sx1 - sx0,
                        sy1 - sy0,
                    )
                };
                let pw = pw.min(st.log_w.saturating_sub(px0));
                let ph = ph.min(st.log_h.saturating_sub(py0));
                if pw == 0 || ph == 0 {
                    continue;
                }
                for dy in 0..ph {
                    let y = py0 + dy;
                    let mut s = st.shadow.as_mut_ptr().add(y * bpl + px0 * bpp);
                    for _ in 0..pw {
                        core::ptr::copy_nonoverlapping(px.as_ptr(), s, bpp);
                        s = s.add(bpp);
                    }
                }
            }
        }
    }
    flush_rect(st, x0, y0, st.cell_w, st.cell_h);
}

fn clear_cell(st: &mut FbState, row: usize, col: usize) {
    let (_, bg) = colores(st.attrs[row][col]);
    fill_rect(
        st,
        col * st.cell_w,
        row * st.cell_h,
        st.cell_w,
        st.cell_h,
        bg.0,
        bg.1,
        bg.2,
    );
}

fn refresh_cell(st: &mut FbState, row: usize, col: usize) {
    if row >= ROWS || col >= COLS {
        return;
    }
    clear_cell(st, row, col);
    let cp = st.text[row][col];
    paint_glyph(st, row, col, cp);
}

/// Rasteriza la fila `row` en el shadow. **No vuelca** al GOP: quien la llame
/// agrupa el volcado (tras un scroll se repintan varias filas y basta un
/// `flush_all`).
fn paint_row(st: &mut FbState, row: usize) {
    let bpl = bytes_per_logical_line(st);
    let y0 = row * st.cell_h;
    let h = st.cell_h.min(st.log_h.saturating_sub(y0));
    let bytes = (h * bpl).min(st.shadow.len().saturating_sub(y0 * bpl));
    if bytes == 0 || st.rowbuf.len() < bytes {
        return;
    }
    let cols = max_cols(st);
    let bpp = st.info.bytes_per_pixel;

    let mut buf = core::mem::take(&mut st.rowbuf);
    buf[..bytes].fill(0);
    for c in 0..cols {
        let cp = st.text[row][c];
        let (fg, bg) = colores(st.attrs[row][c]);
        let x0 = c * st.cell_w;
        if bg != NEGRO {
            let bpx = pack_pixel(st, bg.0, bg.1, bg.2);
            let w = st.cell_w.min(st.log_w.saturating_sub(x0));
            for y in 0..h {
                let mut off = y * bpl + x0 * bpp;
                for _ in 0..w {
                    if off + bpp > bytes {
                        break;
                    }
                    buf[off..off + bpp].copy_from_slice(&bpx[..bpp]);
                    off += bpp;
                }
            }
        }
        let px = pack_pixel(st, fg.0, fg.1, fg.2);
        if st.attrs[row][c] & ATTR_UNDER != 0 {
            let uh = alto_subrayado(st);
            let w = st.cell_w.min(st.log_w.saturating_sub(x0));
            for y in st.cell_h.saturating_sub(uh)..st.cell_h.min(h) {
                let mut off = y * bpl + x0 * bpp;
                for _ in 0..w {
                    if off + bpp > bytes {
                        break;
                    }
                    buf[off..off + bpp].copy_from_slice(&px[..bpp]);
                    off += bpp;
                }
            }
        }
        if cp == CELL_SPACE || cp == 0 {
            continue;
        }
        let native = glyph_native(st);
        for gy in 0..st.glyph_h {
            let bits = glyph_row_cp(st, cp, gy);
            if bits == 0 {
                continue;
            }
            for gx in 0..st.glyph_w {
                if bits & (1 << gx) == 0 {
                    continue;
                }
                let (cx0, cy0, pw, ph) = if native {
                    (gx, gy, 1, 1)
                } else {
                    let (sy0, sy1) = glyph_cell_span(gy, st.cell_h);
                    let (sx0, sx1) = glyph_cell_span(gx, st.cell_w);
                    (sx0, sy0, sx1 - sx0, sy1 - sy0)
                };
                for dy in cy0..(cy0 + ph).min(h) {
                    let y = dy;
                    let pw = pw.min(st.cell_w.saturating_sub(cx0));
                    let mut off = y * bpl + (x0 + cx0) * bpp;
                    for _ in 0..pw {
                        if off + bpp > bytes {
                            break;
                        }
                        buf[off..off + bpp].copy_from_slice(&px[..bpp]);
                        off += bpp;
                    }
                }
            }
        }
    }
    unsafe {
        let off = y0 * bpl;
        core::ptr::copy_nonoverlapping(buf.as_ptr(), st.shadow.as_mut_ptr().add(off), bytes);
    }
    st.rowbuf = buf;
}

fn fila_vacia(st: &FbState, row: usize) -> bool {
    st.text[row]
        .iter()
        .zip(st.attrs[row].iter())
        .all(|(&c, &a)| (c == CELL_SPACE || c == 0) && colores(a).1 == NEGRO && a & ATTR_UNDER == 0)
}

/// Aplica al shadow un scroll de `scroll_lines` filas de texto y lo vuelca
/// **una sola vez**.
///
/// El desplazamiento es un `memmove` en RAM; la banda que queda libre se pone
/// a negro y sólo se rasterizan las filas de esa banda que tienen texto (tras
/// un salto de varias filas casi todas están vacías). Antes cada fila
/// repintada y la banda se volcaban por separado: con 22 filas de salto eran
/// 23 volcados donde ahora hay uno.
fn sync_rows_after_scroll(st: &mut FbState, scroll_lines: usize) {
    let rows = max_rows(st);
    if rows == 0 || scroll_lines == 0 {
        return;
    }
    let bpl = bytes_per_logical_line(st);
    let band = st.cell_h.saturating_mul(scroll_lines);
    let start = if band < st.log_h {
        let move_bytes = (st.log_h - band) * bpl;
        unsafe {
            let sh = st.shadow.as_mut_ptr();
            core::ptr::copy(sh.add(band * bpl), sh, move_bytes);
            core::ptr::write_bytes(sh.add(move_bytes), 0, st.shadow.len() - move_bytes);
        }
        rows.saturating_sub(scroll_lines)
    } else {
        // Más scrolls que filas visibles en un solo write: el memmove no
        // cubre nada, se parte de pantalla negra y se repinta todo.
        st.shadow.fill(0);
        0
    };
    for r in start..rows {
        if !fila_vacia(st, r) {
            paint_row(st, r);
        }
    }
    flush_all(st);
}

/// Desplaza el texto `n` filas hacia arriba y deja las `n` últimas en blanco.
fn scroll_text(st: &mut FbState, n: usize) {
    let rows = max_rows(st);
    if rows == 0 || n == 0 {
        return;
    }
    let n = n.min(rows);
    for r in 0..rows - n {
        st.text[r] = st.text[r + n];
        st.attrs[r] = st.attrs[r + n];
    }
    for r in rows - n..rows {
        st.text[r] = [CELL_SPACE; COLS];
        st.attrs[r] = [ATTR_DEF; COLS];
    }
}

/// Ventana de «ráfaga»: dos scrolls separados por menos que esto son salida
/// continua (trazas de arranque, `ls`, `dmesg`), no alguien tecleando.
const RAFAGA_NS: u64 = 200_000_000;

/// Filas que salta un scroll. Uno a uno en uso interactivo; en ráfaga, un
/// cuarto de pantalla (*jump scroll*, como xterm `-j`).
///
/// Cada scroll cuesta volcar la pantalla entera al GOP (8 MiB en 1920×1080),
/// gane lo que gane el WC, y las trazas de arranque son cientos de líneas
/// seguidas. Saltando `rows/4` filas, las siguientes `rows/4 - 1` líneas sólo
/// pintan su fila (1/90 de pantalla) y el volcado completo se paga una vez
/// de cada ~22. Cada línea sigue volcándose en su `write`: si el arranque se
/// cuelga, el último marcador `boot:` está en pantalla, igual que antes.
fn filas_salto(st: &FbState, rows: usize) -> usize {
    let ahora = crate::arch::tsc::now_ns();
    if ahora.wrapping_sub(st.last_scroll_ns) < RAFAGA_NS {
        (rows / 4).max(1)
    } else {
        1
    }
}

/// Baja el cursor una fila. Si se sale por abajo desplaza el texto y devuelve
/// cuántas filas se movieron (0 si no hubo scroll).
fn avanzar_fila(st: &mut FbState, rows: usize) -> usize {
    let (top, bot) = region(st, rows);
    if top != 0 || bot != rows - 1 {
        // Con región de scroll (un editor, `less`): se desplaza sólo la
        // región y se repinta ya; fuera de ella el cursor no hace scroll.
        if st.row == bot {
            desplazar_region(st, top, bot, 1, true);
        } else if st.row + 1 < rows {
            st.row += 1;
        }
        return 0;
    }
    st.row += 1;
    if st.row < rows {
        return 0;
    }
    let n = filas_salto(st, rows);
    scroll_text(st, n);
    st.row = rows - n;
    n
}

/// Región de scroll efectiva `(top, bot)`, inclusiva y válida para `rows`.
fn region(st: &FbState, rows: usize) -> (usize, usize) {
    let bot = st.scroll_bot.min(rows - 1);
    let top = st.scroll_top.min(bot);
    (top, bot)
}

/// Atributo de las celdas que se borran: el fondo actual, como xterm (un
/// programa que pinta una barra de color con `ESC[44m ESC[K` la ve entera).
fn attr_borrado(st: &FbState) -> Attr {
    (st.attr & BG_MASK) | COLOR_DEF
}

/// Desplaza las filas `top..=bot` `n` posiciones (hacia arriba si `arriba`),
/// deja en blanco las que entran y repinta la banda.
fn desplazar_region(st: &mut FbState, top: usize, bot: usize, n: usize, arriba: bool) {
    if top > bot || bot >= ROWS {
        return;
    }
    let alto = bot - top + 1;
    let n = n.min(alto);
    let blanco = attr_borrado(st);
    if arriba {
        for r in top..=bot - n {
            st.text[r] = st.text[r + n];
            st.attrs[r] = st.attrs[r + n];
        }
        for r in bot + 1 - n..=bot {
            st.text[r] = [CELL_SPACE; COLS];
            st.attrs[r] = [blanco; COLS];
        }
    } else {
        for r in (top + n..=bot).rev() {
            st.text[r] = st.text[r - n];
            st.attrs[r] = st.attrs[r - n];
        }
        for r in top..top + n {
            st.text[r] = [CELL_SPACE; COLS];
            st.attrs[r] = [blanco; COLS];
        }
    }
    repintar_filas(st, top, bot);
}

/// Rasteriza las filas `r0..=r1` y vuelca esa banda.
fn repintar_filas(st: &mut FbState, r0: usize, r1: usize) {
    for r in r0..=r1 {
        paint_row(st, r);
    }
    let (w, ch) = (st.log_w, st.cell_h);
    flush_rect(st, 0, r0 * ch, w, (r1 - r0 + 1) * ch);
}

fn erase_cursor(st: &mut FbState) {
    let cols = max_cols(st);
    refresh_cell(st, st.row, st.col.min(cols.saturating_sub(1)));
}

fn draw_cursor(st: &mut FbState) {
    if !st.cursor_visible {
        return;
    }
    let cols = max_cols(st);
    let y0 = st.row * st.cell_h;
    let bar_h = (st.cell_h / 6).max(1);
    let bar_y = y0 + st.cell_h.saturating_sub(bar_h);
    let x = st.col.min(cols.saturating_sub(1)) * st.cell_w;
    if bar_y < st.log_h {
        fill_rect(st, x, bar_y, st.cell_w, bar_h, FG.0, FG.1, FG.2);
    }
}

/// Procesa un carácter. Devuelve las filas de scroll que provocó (0 = ninguna).
fn draw_codepoint(st: &mut FbState, cp: u16, defer_paint: bool) -> usize {
    let cols = max_cols(st);
    let rows = max_rows(st);
    if cols == 0 || rows == 0 {
        return 0;
    }
    let mut scrolled = 0usize;

    if cp == 0x08 || cp == 0x7f {
        if st.col > 0 {
            st.col -= 1;
            st.text[st.row][st.col] = CELL_SPACE;
            st.attrs[st.row][st.col] = ATTR_DEF;
            if !defer_paint {
                clear_cell(st, st.row, st.col);
            }
        }
        return 0;
    }
    if cp == b'\n' as u16 {
        st.col = 0;
        return avanzar_fila(st, rows);
    }
    // Retorno de carro de terminal: sólo lleva el cursor al principio. Antes
    // borraba la fila, y un programa que pinta la pantalla con `texto ESC[K
    // \r\n` se borraba cada línea según la escribía.
    if cp == b'\r' as u16 {
        st.col = 0;
        return 0;
    }
    if cp == b'\t' as u16 {
        st.col = ((st.col / 8 + 1) * 8).min(cols - 1);
        return 0;
    }
    if cp == 0x0b || cp == 0x0c {
        st.col = 0;
        return avanzar_fila(st, rows);
    }
    // El resto de controles (BEL, SO/SI…) no se pintan.
    if cp < 0x20 {
        return 0;
    }

    if st.col >= cols {
        st.col = 0;
        scrolled += avanzar_fila(st, rows);
    }
    let row = st.row;
    let col = st.col;
    st.text[row][col] = cp;
    st.attrs[row][col] = st.attr;
    if !defer_paint && scrolled == 0 {
        clear_cell(st, row, col);
        paint_glyph(st, row, col, cp);
    }
    // Ajuste diferido, como xterm: tras escribir en la última columna el
    // cursor se queda ahí y la línea sólo salta con el carácter siguiente.
    // Así un programa que pinta la línea entera y manda `\r\n` no deja una
    // línea en blanco detrás, y uno que pinta la esquina no hace scroll.
    st.col += 1;
    scrolled
}

/// Deja en blanco las celdas `c0..c1` de la fila `row` y las pinta de negro.
fn borrar_celdas(st: &mut FbState, row: usize, c0: usize, c1: usize) {
    let c1 = c1.min(max_cols(st));
    if c0 >= c1 || row >= max_rows(st) {
        return;
    }
    let blanco = attr_borrado(st);
    for c in c0..c1 {
        st.text[row][c] = CELL_SPACE;
        st.attrs[row][c] = blanco;
    }
    let (_, bg) = colores(blanco);
    let (cw, ch) = (st.cell_w, st.cell_h);
    fill_rect(st, c0 * cw, row * ch, (c1 - c0) * cw, ch, bg.0, bg.1, bg.2);
}

fn borrar_todo(st: &mut FbState) {
    for r in 0..ROWS {
        st.text[r] = [CELL_SPACE; COLS];
        st.attrs[r] = [ATTR_DEF; COLS];
    }
    st.shadow.fill(0);
    flush_all(st);
}

/// Vuelve a rasterizar la pantalla entera desde `text`/`attrs`.
fn repintar_todo(st: &mut FbState) {
    repintar_shadow(st);
    flush_all(st);
}

/// Rehace el shadow entero desde el texto, sin volcarlo.
fn repintar_shadow(st: &mut FbState) {
    st.shadow.fill(0);
    for r in 0..max_rows(st) {
        if !fila_vacia(st, r) {
            paint_row(st, r);
        }
    }
}

/// Vuelve la consola de texto tras el modo gráfico. El dueño pinta sus
/// fotogramas en este mismo shadow (`present_from_user`), así que no basta con
/// volcarlo: el último fotograma del escritorio se quedaba de fondo bajo el
/// texto. Se repinta entero desde `text`/`attrs`.
fn volver_consola(st: &mut FbState) {
    repintar_shadow(st);
    draw_cursor(st);
    flush_all(st);
}

/// Aplica la lista de parámetros SGR de `st.esc` (`CSI … m`).
fn sgr_todo(st: &mut FbState) {
    let e = st.esc;
    if e.n == 0 {
        st.attr = ATTR_DEF;
        return;
    }
    let mut i = 0;
    while i < e.n {
        let p = e.p[i] as usize;
        // 38/48: color extendido; `5;N` (256) o `2;R;G;B` (color real).
        if p == 38 || p == 48 {
            let color = match e.crudo(i + 1) {
                Some(5) => {
                    let c = e.crudo(i + 2).map(|v| v.min(255) as Attr);
                    i += 3;
                    c
                }
                Some(2) => {
                    let (r, g, b) = (
                        e.crudo(i + 2).unwrap_or(0).min(255),
                        e.crudo(i + 3).unwrap_or(0).min(255),
                        e.crudo(i + 4).unwrap_or(0).min(255),
                    );
                    i += 5;
                    Some(rgb_a_256(r, g, b))
                }
                _ => {
                    i += 1;
                    None
                }
            };
            if let Some(c) = color {
                st.attr = if p == 38 {
                    (st.attr & !FG_MASK) | c
                } else {
                    (st.attr & !BG_MASK) | (c << BG_SHIFT)
                };
            }
            continue;
        }
        sgr(st, p);
        i += 1;
    }
}

fn sgr(st: &mut FbState, p: usize) {
    let a = st.attr;
    st.attr = match p {
        0 => ATTR_DEF,
        1 => a | ATTR_BOLD,
        2 => a | ATTR_DIM,
        4 | 21 => a | ATTR_UNDER,
        7 => a | ATTR_INV,
        22 => a & !(ATTR_BOLD | ATTR_DIM),
        24 => a & !ATTR_UNDER,
        27 => a & !ATTR_INV,
        30..=37 => (a & !FG_MASK) | (p - 30) as Attr,
        90..=97 => (a & !FG_MASK) | (p - 90 + 8) as Attr,
        39 => (a & !FG_MASK) | COLOR_DEF,
        40..=47 => (a & !BG_MASK) | (((p - 40) as Attr) << BG_SHIFT),
        100..=107 => (a & !BG_MASK) | (((p - 100 + 8) as Attr) << BG_SHIFT),
        49 => (a & !BG_MASK) | (COLOR_DEF << BG_SHIFT),
        _ => a,
    };
}

/// Deja una respuesta para el programa (se entrega como entrada).
fn responder(st: &mut FbState, args: fmt::Arguments) {
    struct Hueco<'a>(&'a mut [u8; 32], &'a mut usize);
    impl Write for Hueco<'_> {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            for &b in s.as_bytes() {
                if *self.1 < self.0.len() {
                    self.0[*self.1] = b;
                    *self.1 += 1;
                }
            }
            Ok(())
        }
    }
    let _ = Hueco(&mut st.respuesta, &mut st.respuesta_len).write_fmt(args);
}

/// Repinta una fila entera y la vuelca (tras insertar o borrar caracteres).
fn repintar_fila(st: &mut FbState, row: usize) {
    repintar_filas(st, row, row);
}

/// `ESC x` (sin `[`). Devuelve las filas de scroll pendientes de volcar.
fn esc_simple(st: &mut FbState, b: u8) -> usize {
    let rows = max_rows(st);
    let cols = max_cols(st);
    if rows == 0 || cols == 0 {
        return 0;
    }
    match b {
        b'7' => st.guardado = Some((st.row, st.col, st.attr)),
        b'8' => {
            if let Some((r, c, a)) = st.guardado {
                st.row = r.min(rows - 1);
                st.col = c.min(cols - 1);
                st.attr = a;
            }
        }
        b'D' => return avanzar_fila(st, rows),
        b'E' => {
            st.col = 0;
            return avanzar_fila(st, rows);
        }
        b'M' => {
            let (top, bot) = region(st, rows);
            if st.row == top {
                desplazar_region(st, top, bot, 1, false);
            } else {
                st.row = st.row.saturating_sub(1);
            }
        }
        b'c' => {
            st.attr = ATTR_DEF;
            st.scroll_top = 0;
            st.scroll_bot = usize::MAX;
            st.guardado = None;
            st.cursor_visible = true;
            borrar_todo(st);
            st.row = 0;
            st.col = 0;
        }
        _ => {}
    }
    0
}

/// Ejecuta una CSI completa (`st.esc` tiene sus parámetros).
fn csi(st: &mut FbState, cmd: u8) {
    let rows = max_rows(st);
    let cols = max_cols(st);
    if rows == 0 || cols == 0 {
        return;
    }
    let e = st.esc;
    if e.privado {
        let activar = match cmd {
            b'h' => true,
            b'l' => false,
            _ => return,
        };
        for i in 0..e.n.max(1) {
            match e.param(i, 0) {
                25 => st.cursor_visible = activar,
                47 | 1047 | 1049 => {
                    if activar && st.alt.is_none() {
                        st.alt = Some(PantallaGuardada {
                            text: st.text.clone(),
                            attrs: st.attrs.clone(),
                            row: st.row,
                            col: st.col,
                        });
                        borrar_todo(st);
                        st.row = 0;
                        st.col = 0;
                    } else if !activar {
                        if let Some(g) = st.alt.take() {
                            st.text = g.text;
                            st.attrs = g.attrs;
                            st.row = g.row.min(rows - 1);
                            st.col = g.col.min(cols - 1);
                            repintar_todo(st);
                        }
                    }
                }
                _ => {}
            }
        }
        return;
    }
    match cmd {
        b'H' | b'f' => {
            st.row = (e.param(0, 1) - 1).min(rows - 1);
            st.col = (e.param(1, 1) - 1).min(cols - 1);
        }
        b'A' => st.row = st.row.saturating_sub(e.param(0, 1)),
        b'B' => st.row = (st.row + e.param(0, 1)).min(rows - 1),
        b'C' => st.col = (st.col + e.param(0, 1)).min(cols - 1),
        b'D' => st.col = st.col.min(cols - 1).saturating_sub(e.param(0, 1)),
        b'G' => st.col = (e.param(0, 1) - 1).min(cols - 1),
        b'd' => st.row = (e.param(0, 1) - 1).min(rows - 1),
        b'J' => match e.param(0, 0) {
            0 => {
                let (r, c) = (st.row, st.col);
                borrar_celdas(st, r, c, cols);
                for f in r + 1..rows {
                    borrar_celdas(st, f, 0, cols);
                }
            }
            1 => {
                let (r, c) = (st.row, st.col);
                for f in 0..r {
                    borrar_celdas(st, f, 0, cols);
                }
                borrar_celdas(st, r, 0, c + 1);
            }
            _ => borrar_todo(st),
        },
        b'K' => {
            let (r, c) = (st.row, st.col);
            match e.param(0, 0) {
                0 => borrar_celdas(st, r, c, cols),
                1 => borrar_celdas(st, r, 0, c + 1),
                _ => borrar_celdas(st, r, 0, cols),
            }
        }
        b'm' => sgr_todo(st),
        b'E' => {
            st.row = (st.row + e.param(0, 1)).min(rows - 1);
            st.col = 0;
        }
        b'F' => {
            st.row = st.row.saturating_sub(e.param(0, 1));
            st.col = 0;
        }
        b'r' => {
            let top = e.param(0, 1) - 1;
            let bot = (e.param(1, rows) - 1).min(rows - 1);
            if top < bot {
                st.scroll_top = top;
                st.scroll_bot = if bot == rows - 1 { usize::MAX } else { bot };
                st.row = 0;
                st.col = 0;
            }
        }
        b'S' | b'T' => {
            let (top, bot) = region(st, rows);
            desplazar_region(st, top, bot, e.param(0, 1), cmd == b'S');
        }
        b'L' | b'M' => {
            let (top, bot) = region(st, rows);
            if (top..=bot).contains(&st.row) {
                let r = st.row;
                desplazar_region(st, r, bot, e.param(0, 1), cmd == b'M');
                st.col = 0;
            }
        }
        b'@' | b'P' | b'X' => {
            let (r, c) = (st.row, st.col.min(cols - 1));
            let n = e.param(0, 1).min(cols - c);
            let blanco = attr_borrado(st);
            match cmd {
                b'@' => {
                    for i in (c + n..cols).rev() {
                        st.text[r][i] = st.text[r][i - n];
                        st.attrs[r][i] = st.attrs[r][i - n];
                    }
                    for i in c..c + n {
                        st.text[r][i] = CELL_SPACE;
                        st.attrs[r][i] = blanco;
                    }
                }
                b'P' => {
                    for i in c..cols - n {
                        st.text[r][i] = st.text[r][i + n];
                        st.attrs[r][i] = st.attrs[r][i + n];
                    }
                    for i in cols - n..cols {
                        st.text[r][i] = CELL_SPACE;
                        st.attrs[r][i] = blanco;
                    }
                }
                _ => {
                    for i in c..c + n {
                        st.text[r][i] = CELL_SPACE;
                        st.attrs[r][i] = blanco;
                    }
                }
            }
            repintar_fila(st, r);
        }
        b's' => st.guardado = Some((st.row, st.col, st.attr)),
        b'u' => {
            if let Some((r, c, a)) = st.guardado {
                st.row = r.min(rows - 1);
                st.col = c.min(cols - 1);
                st.attr = a;
            }
        }
        // Consultas: posición del cursor y estado; identidad (VT102).
        b'n' => match e.param(0, 0) {
            6 => {
                let (r, c) = (st.row + 1, st.col.min(cols - 1) + 1);
                responder(st, format_args!("\x1b[{r};{c}R"));
            }
            5 => responder(st, format_args!("\x1b[0n")),
            _ => {}
        },
        b'c' if e.param(0, 0) == 0 => responder(st, format_args!("\x1b[?6c")),
        _ => {}
    }
}

pub unsafe fn force_unlock() {
    unsafe { FB.force_unlock() };
}

pub fn write_bytes(s: &[u8]) {
    if graphics_mode() {
        return;
    }
    let mut guard = FB.lock();
    let Some(st) = guard.as_mut() else {
        return;
    };

    erase_cursor(st);

    let mut scroll_lines = 0usize;
    for &b in s {
        if st.esc.modo != 0 || b == 0x1b {
            st.utf8.reset();
            if let Some(accion) = st.esc.byte(b) {
                // Una CSI puede mover el cursor a filas que el scroll
                // pendiente aún no ha repintado: se vuelca antes.
                if scroll_lines > 0 {
                    sync_rows_after_scroll(st, scroll_lines);
                    st.last_scroll_ns = crate::arch::tsc::now_ns();
                    scroll_lines = 0;
                }
                match accion {
                    Accion::Csi(cmd) => csi(st, cmd),
                    Accion::Esc(c) => {
                        let n = esc_simple(st, c);
                        if n > 0 {
                            sync_rows_after_scroll(st, n);
                            st.last_scroll_ns = crate::arch::tsc::now_ns();
                        }
                    }
                }
            }
            continue;
        }
        if let Some(cp) = st.utf8.feed(b) {
            scroll_lines += draw_codepoint(st, cp, scroll_lines > 0);
        }
    }

    if scroll_lines > 0 {
        sync_rows_after_scroll(st, scroll_lines);
        st.last_scroll_ns = crate::arch::tsc::now_ns();
    }
    draw_cursor(st);
    let n = core::mem::take(&mut st.respuesta_len);
    let respuesta = st.respuesta;
    drop(guard);
    if n > 0 {
        super::kbd::inyectar(&respuesta[..n]);
    }
}

#[allow(dead_code)]
pub struct FbWriter;

impl Write for FbWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        write_bytes(s.as_bytes());
        Ok(())
    }
}

/// Entra o sale del modo gráfico. Solo un proceso vivo puede ser dueño.
pub fn set_graphics_mode_for(pid: u64, on: bool) -> Result<(), i64> {
    use soso_abi::EBUSY;
    if on {
        let owner = FB_OWNER.load(Ordering::Acquire);
        if owner != 0 && owner != pid && crate::task::exists(owner) {
            return Err(-EBUSY);
        }
        FB_OWNER.store(pid, Ordering::Release);
        GRAPHICS_MODE.store(true, Ordering::Relaxed);
        return Ok(());
    }
    let owner = FB_OWNER.load(Ordering::Acquire);
    if owner != 0 && owner != pid {
        return Err(-EBUSY);
    }
    FB_OWNER.store(0, Ordering::Release);
    GRAPHICS_MODE.store(false, Ordering::Relaxed);
    KEEPALIVE_MS.store(0, Ordering::Relaxed);
    let mut guard = FB.lock();
    if let Some(st) = guard.as_mut() {
        volver_consola(st);
    }
    Ok(())
}

pub fn graphics_mode() -> bool {
    GRAPHICS_MODE.load(Ordering::Relaxed)
}

pub fn fb_input_exclusive() -> bool {
    FB_OWNER.load(Ordering::Relaxed) != 0
}

/// Arma el vigilante del dueño del modo gráfico (`plazo_ms == 0` lo apaga).
/// Sólo puede hacerlo el propio dueño: es una promesa suya.
pub fn set_keepalive_for(pid: u64, plazo_ms: u64) -> Result<(), i64> {
    if FB_OWNER.load(Ordering::Acquire) != pid {
        return Err(-soso_abi::EPERM);
    }
    let plazo_ms = plazo_ms.min(60_000);
    KEEPALIVE_MS.store(plazo_ms, Ordering::Release);
    KEEPALIVE_AT.store(crate::arch::pit::uptime_ms(), Ordering::Release);
    Ok(())
}

/// Plazo declarado por el dueño (0 = vigilante apagado).
pub fn keepalive_ms() -> u64 {
    KEEPALIVE_MS.load(Ordering::Relaxed)
}

/// Última señal de vida del dueño, en ms de arranque.
pub fn keepalive_at() -> u64 {
    KEEPALIVE_AT.load(Ordering::Relaxed)
}

/// Certificar una actualización o vaciar un USB lento retiene la raíz (y con
/// una CPU, la máquina) decenas de segundos: el dueño no puede dar señales y
/// no es culpa suya. Mientras viva la guarda su plazo no corre; al soltarla
/// empieza de cero.
pub struct VigilanteEnPausa {
    desde: u64,
}

/// Una pausa más corta no le quita al dueño ocasión de dar señales. Si también
/// reiniciara su plazo, un goteo de vaciados cortos taparía a un dueño colgado.
const PAUSA_CORTA_MS: u64 = 1000;

static VIGILANTE_PAUSAS: AtomicUsize = AtomicUsize::new(0);

pub fn pausar_vigilante() -> VigilanteEnPausa {
    VIGILANTE_PAUSAS.fetch_add(1, Ordering::AcqRel);
    VigilanteEnPausa { desde: crate::arch::pit::uptime_ms() }
}

impl Drop for VigilanteEnPausa {
    fn drop(&mut self) {
        // La hora, antes de reanudar: otro core puede estar mirando el plazo.
        let ahora = crate::arch::pit::uptime_ms();
        if ahora.saturating_sub(self.desde) >= PAUSA_CORTA_MS {
            KEEPALIVE_AT.store(ahora, Ordering::Release);
        }
        VIGILANTE_PAUSAS.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn vigilante_en_pausa() -> bool {
    VIGILANTE_PAUSAS.load(Ordering::Acquire) != 0
}

pub fn clear_keepalive() {
    KEEPALIVE_MS.store(0, Ordering::Relaxed);
}

/// El vigilante disparó: lo apunta el scheduler, que lo cuenta luego desde
/// contexto de proceso (aquí no se puede imprimir: el handler del temporizador
/// no debe tomar el candado de la consola).
pub fn note_vigilante_salto() {
    VIGILANTE_SALTO.store(true, Ordering::Relaxed);
}

pub fn take_vigilante_salto() -> bool {
    VIGILANTE_SALTO.swap(false, Ordering::Relaxed)
}

/// Al morir el dueño, vuelve la consola de texto del kernel.
///
/// Se llama en **cada** muerte de proceso, así que sólo puede soltar si `pid`
/// es el dueño. Un `swap(0)` previo a la comparación quitaba el framebuffer al
/// escritorio en cuanto moría cualquier otro proceso: su `fb_keepalive` pasaba
/// a dar `EPERM` (vigilante muerto), el teclado dejaba de ser suyo y, cuando el
/// escritorio caía después, nadie devolvía la consola, que se quedaba en modo
/// gráfico y parecía colgada.
pub fn release_owner_if(pid: u64) {
    if pid == 0
        || FB_OWNER
            .compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
    {
        return;
    }
    GRAPHICS_MODE.store(false, Ordering::Relaxed);
    KEEPALIVE_MS.store(0, Ordering::Relaxed);
    let mut guard = FB.lock();
    if let Some(st) = guard.as_mut() {
        volver_consola(st);
    }
}

pub fn framebuffer_owner() -> u64 {
    FB_OWNER.load(Ordering::Relaxed)
}

fn pixel_format_tag(fmt: PixelFormat) -> u8 {
    match fmt {
        PixelFormat::Rgb => FB_FMT_RGB,
        PixelFormat::Bgr => FB_FMT_BGR,
        PixelFormat::U8 => FB_FMT_U8,
        _ => FB_FMT_RGB,
    }
}

/// Ancho lógico, alto lógico y bytes por píxel del framebuffer de usuario.
pub fn logical_layout() -> Option<(usize, usize, usize)> {
    let guard = FB.lock();
    let st = guard.as_ref()?;
    Some((st.log_w, st.log_h, st.info.bytes_per_pixel))
}

pub fn user_info(out: &mut FbInfo) -> bool {
    let guard = FB.lock();
    let Some(st) = guard.as_ref() else {
        *out = FbInfo::default();
        return false;
    };
    // Geometría lógica: userspace pinta en la misma orientación que la
    // consola y es `present_from_user` quien aplica la rotación.
    out.present = 1;
    out._pad = if graphics_mode() { soso_abi::FB_INFO_GRAFICO } else { 0 };
    out.pixel_format = pixel_format_tag(st.info.pixel_format);
    out.bytes_per_pixel = st.info.bytes_per_pixel as u8;
    out.width = st.log_w as u32;
    out.height = st.log_h as u32;
    out.stride = st.log_w as u32;
    out.byte_len = st.shadow.len() as u64;
    true
}

/// Copia un búfer de píxeles (geometría lógica, `byte_len` de `user_info`) a
/// la pantalla, aplicando la rotación del panel.
pub fn present_from_user(buf: &[u8]) -> Result<(), ()> {
    let mut guard = FB.lock();
    let Some(st) = guard.as_mut() else {
        return Err(());
    };
    let want = st.shadow.len().min(buf.len());
    st.shadow[..want].copy_from_slice(&buf[..want]);
    flush_all(st);
    Ok(())
}

/// Copia un rectángulo ya empaquetado (`w`×`h`, sin stride de pantalla) al shadow y vuelca.
///
/// Quien llama con el framebuffer completo debe recortar antes las filas `(x,y,w,h)`.
pub fn present_from_user_rect(buf: &[u8], x: u32, y: u32, w: u32, h: u32) -> Result<(), ()> {
    let mut guard = FB.lock();
    let Some(st) = guard.as_mut() else {
        return Err(());
    };
    let bpp = st.info.bytes_per_pixel;
    if bpp == 0 {
        return Err(());
    }
    let bpl = st.log_w * bpp;
    let x0 = x as usize;
    let y0 = y as usize;
    let rw = w as usize;
    let rh = h as usize;
    if rw == 0 || rh == 0 {
        return Ok(());
    }
    let row_bytes = rw * bpp;
    for row in 0..rh {
        let sy = y0 + row;
        if sy >= st.log_h {
            break;
        }
        let src_off = row * row_bytes;
        if src_off + row_bytes > buf.len() {
            return Err(());
        }
        let dst_off = sy * bpl + x0 * bpp;
        if dst_off + row_bytes > st.shadow.len() {
            return Err(());
        }
        st.shadow[dst_off..dst_off + row_bytes].copy_from_slice(&buf[src_off..src_off + row_bytes]);
    }
    flush_rect(st, x0, y0, rw, rh);
    Ok(())
}

/// F1: rellena el shadow (p. ej. CE desde VRAM) y vuelca al GOP en una sola
/// copia WC. `frame_bytes` no puede superar el shadow lógico.
#[cfg_attr(not(feature = "lxdde"), allow(dead_code))]
pub fn present_shadow_after<F, R>(frame_bytes: usize, fill: F) -> Result<R, ()>
where
    F: FnOnce(*mut u8, u64) -> Result<R, ()>,
{
    if frame_bytes == 0 || frame_bytes > 32 * 1024 * 1024 {
        return Err(());
    }
    let mut guard = FB.lock();
    let Some(st) = guard.as_mut() else {
        return Err(());
    };
    if frame_bytes > st.shadow.len() {
        return Err(());
    }
    let ptr = st.shadow.as_mut_ptr();
    let virt = ptr as u64;
    let out = fill(ptr, virt)?;
    flush_all(st);
    Ok(out)
}

/// Rellena un subrectángulo del shadow y vuelca sólo esa región al GOP.
#[cfg_attr(not(feature = "lxdde"), allow(dead_code))]
pub fn present_shadow_rect_after<F, R>(
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    fill: F,
) -> Result<R, ()>
where
    F: FnOnce(*mut u8, u64) -> Result<R, ()>,
{
    if w == 0 || h == 0 {
        return Err(());
    }
    let mut guard = FB.lock();
    let Some(st) = guard.as_mut() else {
        return Err(());
    };
    // `fill` escribe en el shadow con el pitch lógico: el rectángulo tiene que
    // caber entero, o escribiría fuera del Vec.
    let bpl = bytes_per_logical_line(st);
    let (x, y, w, h) = (x as usize, y as usize, w as usize, h as usize);
    if x + w > st.log_w || y + h > st.log_h {
        return Err(());
    }
    let fin = (y + h - 1) * bpl + (x + w) * st.info.bytes_per_pixel;
    if fin > st.shadow.len() {
        return Err(());
    }
    let ptr = st.shadow.as_mut_ptr();
    let virt = ptr as u64;
    let out = fill(ptr, virt)?;
    flush_rect(st, x, y, w, h);
    Ok(out)
}
