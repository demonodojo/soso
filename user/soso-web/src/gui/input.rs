//! Polling de ratón y teclado.

use alloc::vec::Vec;
use libsoso::sys;
use soso_abi::{INPUT_KEY, INPUT_MOUSE_BTN, INPUT_MOUSE_MOVE, InputEvent};

pub struct InputState {
    pub mouse_x: i32,
    pub mouse_y: i32,
    pub btn_left: bool,
    pub btn_left_prev: bool,
    /// Teclas crudas recibidas en esta vuelta, en orden. Antes era una sola y
    /// al escribir deprisa se perdían todas menos la última de cada tanda.
    pub keys: Vec<u32>,
    /// El WM pidió cerrar la ventana.
    pub close_requested: bool,
    /// Tras `Redimensionar` del WM hay que recomputar el layout HTML.
    pub layout_dirty: bool,
    /// Hay que repintar (tema, foco, visible…), sin recomputar.
    pub repaint: bool,
    pub tema_claro: bool,
    pub ui_scale: f32,
    key_decoder: KeyDecoder,
}

impl Default for InputState {
    fn default() -> Self {
        Self {
            mouse_x: 0,
            mouse_y: 0,
            btn_left: false,
            btn_left_prev: false,
            keys: Vec::new(),
            close_requested: false,
            layout_dirty: false,
            repaint: false,
            tema_claro: false,
            ui_scale: 1.0,
            key_decoder: KeyDecoder::default(),
        }
    }
}

impl InputState {
    pub fn end_frame(&mut self) {
        self.btn_left_prev = self.btn_left;
        self.keys.clear();
    }

    pub fn click_left(&self) -> bool {
        self.btn_left && !self.btn_left_prev
    }

    /// Decodifica las teclas de esta vuelta (secuencias de escape y UTF-8).
    pub fn decoded_keys(&mut self) -> Vec<DecodedKey> {
        let raw = core::mem::take(&mut self.keys);
        let mut out = Vec::new();
        for k in raw {
            if let Some(d) = self.key_decoder.feed(k) {
                out.push(d);
            }
        }
        // Un ESC solo al final de la tanda es la tecla Escape, no el inicio de
        // una secuencia (las flechas llegan juntas en el mismo envío).
        if let Some(d) = self.key_decoder.flush_escape() {
            out.push(d);
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodedKey {
    Char(char),
    /// Ctrl+letra (`'a'`…`'z'`).
    Ctrl(char),
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Delete,
    Space,
    Escape,
    Backspace,
    Enter,
    Tab,
}

#[derive(Default)]
struct KeyDecoder {
    stage: u8,
    /// Parámetro numérico de `ESC [ n ~`.
    num: u32,
    /// Bytes UTF-8 pendientes y los que faltan.
    utf8: [u8; 4],
    utf8_len: u8,
    utf8_falta: u8,
}

impl KeyDecoder {
    fn flush_escape(&mut self) -> Option<DecodedKey> {
        if self.stage == 1 {
            self.stage = 0;
            return Some(DecodedKey::Escape);
        }
        None
    }

    fn feed(&mut self, raw: u32) -> Option<DecodedKey> {
        // Un código > 0xFF ya es un carácter Unicode entero.
        if raw > 0xFF {
            self.stage = 0;
            return char::from_u32(raw).map(DecodedKey::Char);
        }
        let b = raw as u8;
        if self.utf8_falta > 0 {
            if b & 0xC0 == 0x80 {
                self.utf8[self.utf8_len as usize] = b;
                self.utf8_len += 1;
                self.utf8_falta -= 1;
                if self.utf8_falta == 0 {
                    let n = self.utf8_len as usize;
                    self.utf8_len = 0;
                    return core::str::from_utf8(&self.utf8[..n])
                        .ok()
                        .and_then(|s| s.chars().next())
                        .map(DecodedKey::Char);
                }
                return None;
            }
            // Secuencia rota: se descarta y se procesa el byte de nuevo.
            self.utf8_falta = 0;
            self.utf8_len = 0;
        }
        match self.stage {
            0 => {
                if b == 0x1b {
                    self.stage = 1;
                    return None;
                }
                let falta = if b & 0xE0 == 0xC0 {
                    1
                } else if b & 0xF0 == 0xE0 {
                    2
                } else if b & 0xF8 == 0xF0 {
                    3
                } else {
                    0
                };
                if falta > 0 {
                    self.utf8[0] = b;
                    self.utf8_len = 1;
                    self.utf8_falta = falta;
                    return None;
                }
                map_plain_key(b)
            }
            1 => {
                if b == b'[' || b == b'O' {
                    self.stage = 2;
                    self.num = 0;
                    return None;
                }
                self.stage = 0;
                if b == 0x1b {
                    self.stage = 1;
                }
                Some(DecodedKey::Escape)
            }
            2 => {
                if b.is_ascii_digit() {
                    self.num = self.num * 10 + (b - b'0') as u32;
                    return None;
                }
                if b == b';' {
                    // Modificadores (`ESC [ 1 ; 5 C`): se ignoran.
                    self.stage = 3;
                    return None;
                }
                self.stage = 0;
                final_csi(b, self.num)
            }
            3 => {
                if b.is_ascii_digit() {
                    return None;
                }
                self.stage = 0;
                final_csi(b, self.num)
            }
            _ => {
                self.stage = 0;
                None
            }
        }
    }
}

fn final_csi(b: u8, num: u32) -> Option<DecodedKey> {
    match b {
        b'A' => Some(DecodedKey::Up),
        b'B' => Some(DecodedKey::Down),
        b'C' => Some(DecodedKey::Right),
        b'D' => Some(DecodedKey::Left),
        b'H' => Some(DecodedKey::Home),
        b'F' => Some(DecodedKey::End),
        b'~' => match num {
            1 | 7 => Some(DecodedKey::Home),
            4 | 8 => Some(DecodedKey::End),
            3 => Some(DecodedKey::Delete),
            5 => Some(DecodedKey::PageUp),
            6 => Some(DecodedKey::PageDown),
            _ => None,
        },
        _ => None,
    }
}

fn map_plain_key(b: u8) -> Option<DecodedKey> {
    match b {
        8 | 127 => Some(DecodedKey::Backspace),
        b'\n' | b'\r' => Some(DecodedKey::Enter),
        b'\t' => Some(DecodedKey::Tab),
        b' ' => Some(DecodedKey::Space),
        0x1b => Some(DecodedKey::Escape),
        1..=26 => Some(DecodedKey::Ctrl((b'a' + b - 1) as char)),
        c if c.is_ascii_graphic() => Some(DecodedKey::Char(c as char)),
        c if c >= 0xA0 => Some(DecodedKey::Char(c as char)),
        _ => None,
    }
}

pub fn poll_input_from_wm(st: &mut InputState, fb: &mut super::fb::Framebuffer) -> bool {
    let Ok(Some(ev)) = fb.poll_wm_event() else {
        return false;
    };
    use libsoso::ventana::Evento;
    match ev {
        Evento::Raton { x, y, botones } => {
            st.mouse_x = x;
            st.mouse_y = y;
            st.btn_left = botones & 1 != 0;
        }
        Evento::Tecla { key, .. } => {
            st.keys.push(key);
        }
        Evento::CerrarPedido => {
            st.close_requested = true;
        }
        Evento::Redimensionar { w, h, shm_id } => {
            let _ = fb.inner_mut().aplicar_redimension(w, h, shm_id);
            fb.info = fb.inner_mut().fb_info();
            st.layout_dirty = true;
        }
        Evento::Foco => st.repaint = true,
        Evento::Visible { visible } => {
            // Volver a verse sólo pide repintar: antes recargaba la página de la
            // red con lo que hubiera a medio escribir en la barra.
            if visible {
                st.repaint = true;
            }
        }
        Evento::Tema { claro } => {
            st.tema_claro = claro;
            st.repaint = true;
        }
        Evento::Escala { glifo_h, .. } => {
            st.ui_scale = (glifo_h as f32 / 16.0).max(0.5).min(4.0);
            st.layout_dirty = true;
        }
    }
    true
}

pub fn poll_input(st: &mut InputState) {
    let mut buf = [InputEvent::default(); 8];
    let n = sys::input_poll(&mut buf);
    if n <= 0 {
        return;
    }
    for ev in &buf[..n as usize] {
        match ev.kind {
            INPUT_MOUSE_MOVE => {
                st.mouse_x = ev.x;
                st.mouse_y = ev.y;
                st.btn_left = ev.button & 1 != 0;
            }
            INPUT_MOUSE_BTN => {
                st.btn_left = ev.button & 1 != 0;
            }
            INPUT_KEY => {
                if ev.pressed != 0 {
                    st.keys.push(ev.key);
                }
            }
            _ => {}
        }
    }
}
