//! Rasterizado software con fontdue (TTF cargada en runtime).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use fontdue::Font;
use fontdue::FontSettings;
use fontdue::Metrics;
use libsoso::sys;

use super::chrome::{
    tab_label, Chrome, BACK_W, BM_LIST_W, BM_STAR_W, CLOSE_TAB_W, GO_W, NEW_TAB_W, TAB_W,
};
use super::fb::Framebuffer;
use super::layout::{
    Document, LayoutBox, Node, BAR_ROW_HEIGHT, CHROME_HEIGHT, SCROLLBAR_W, TAB_ROW_HEIGHT,
};

pub const DEFAULT_FONT: &str = "/lib/fonts/DejaVuSans.ttf";
/// Letra de ancho fijo (`<code>`, `<pre>`, `font-family: monospace`).
pub const MONO_FONT: &str = "/lib/fonts/DejaVuSansMono.ttf";

/// Ojo: `soso-wm --prueba-web` lee el píxel (10,10) de la ventana y espera el
/// `shell`, la `tab_row` o el `btn` de uno de los dos temas (`prueba_web_color_chrome`).
struct TemaCromo {
    shell: (u8, u8, u8),
    tab_row: (u8, u8, u8),
    tab: (u8, u8, u8),
    tab_activa: (u8, u8, u8),
    btn: (u8, u8, u8),
    text: (u8, u8, u8),
    text_tenue: (u8, u8, u8),
    url_bg: (u8, u8, u8),
    url_bg_focus: (u8, u8, u8),
    url_borde_focus: (u8, u8, u8),
    seleccion: (u8, u8, u8),
    acento: (u8, u8, u8),
    scroll_pista: (u8, u8, u8),
    scroll_pulgar: (u8, u8, u8),
}

impl TemaCromo {
    fn for_tema(claro: bool) -> Self {
        if claro {
            Self {
                shell: (0xf3, 0xf4, 0xf6),
                tab_row: (0xe8, 0xea, 0xef),
                tab: (0xd6, 0xda, 0xe2),
                tab_activa: (0xf3, 0xf4, 0xf6),
                btn: (0xd8, 0xdc, 0xe4),
                text: (0x1f, 0x24, 0x30),
                text_tenue: (0x60, 0x66, 0x72),
                url_bg: (0xff, 0xff, 0xff),
                url_bg_focus: (0xff, 0xff, 0xff),
                url_borde_focus: (0x3b, 0x6e, 0xd8),
                seleccion: (0xb4, 0xcc, 0xf4),
                acento: (0x3b, 0x6e, 0xd8),
                scroll_pista: (0xe8, 0xea, 0xee),
                scroll_pulgar: (0xb0, 0xb6, 0xc0),
            }
        } else {
            Self {
                shell: (0x28, 0x2c, 0x38),
                tab_row: (0x20, 0x22, 0x28),
                tab: (0x2a, 0x2e, 0x38),
                tab_activa: (0x28, 0x2c, 0x38),
                btn: (0x40, 0x48, 0x58),
                text: (0xe0, 0xe4, 0xec),
                text_tenue: (0x98, 0xa0, 0xb0),
                url_bg: (0x1c, 0x20, 0x28),
                url_bg_focus: (0x14, 0x17, 0x1e),
                url_borde_focus: (0x6a, 0x9c, 0xf0),
                seleccion: (0x2c, 0x4c, 0x86),
                acento: (0x50, 0x70, 0xa0),
                scroll_pista: (0x20, 0x22, 0x28),
                scroll_pulgar: (0x50, 0x58, 0x68),
            }
        }
    }
}

/// Colores del contenido según el fondo de la página (claro u oscuro).
struct TemaPagina {
    enlace: (u8, u8, u8),
    enlace_hover: (u8, u8, u8),
    campo_bg: (u8, u8, u8),
    campo_bg_focus: (u8, u8, u8),
    campo_borde: (u8, u8, u8),
    campo_borde_focus: (u8, u8, u8),
    campo_texto: (u8, u8, u8),
    boton_bg: (u8, u8, u8),
    boton_texto: (u8, u8, u8),
}

fn es_claro(argb: u32) -> bool {
    let (r, g, b) = color_rgb(argb);
    (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000 > 128
}

impl TemaPagina {
    fn para_fondo(bg: u32) -> Self {
        if es_claro(bg) {
            Self {
                enlace: (0x1a, 0x0d, 0xab),
                enlace_hover: (0x3b, 0x6e, 0xd8),
                campo_bg: (0xff, 0xff, 0xff),
                campo_bg_focus: (0xff, 0xff, 0xff),
                campo_borde: (0x9a, 0xa0, 0xa6),
                campo_borde_focus: (0x3b, 0x6e, 0xd8),
                campo_texto: (0x20, 0x21, 0x24),
                boton_bg: (0xe8, 0xea, 0xed),
                boton_texto: (0x20, 0x21, 0x24),
            }
        } else {
            Self {
                enlace: (0x8a, 0xb4, 0xf8),
                enlace_hover: (0xb0, 0xcc, 0xff),
                campo_bg: (0x22, 0x24, 0x30),
                campo_bg_focus: (0x30, 0x34, 0x40),
                campo_borde: (0x60, 0x68, 0x78),
                campo_borde_focus: (0x8a, 0xb4, 0xf8),
                campo_texto: (0xe0, 0xe4, 0xec),
                boton_bg: (0x50, 0x70, 0xa0),
                boton_texto: (0xff, 0xff, 0xff),
            }
        }
    }
}

/// Fuente para medir texto desde el layout (que sólo admite un `fn`). Vive lo
/// que el proceso: se carga una vez.
static mut FUENTE_MEDIDA: Option<&'static Font> = None;
static mut FUENTE_MEDIDA_MONO: Option<&'static Font> = None;
/// Avance por carácter a 1 px (normal, mono); la métrica escala linealmente con el tamaño.
static mut AVANCES: Option<BTreeMap<(char, bool), f32>> = None;

fn medir_con_fuente(text: &str, size: f32, bold: bool, mono: bool) -> f32 {
    // SAFETY: soso-web es de un solo hilo; se rellenan en `Renderer::open`.
    let fuente = unsafe { if mono { FUENTE_MEDIDA_MONO.or(FUENTE_MEDIDA) } else { FUENTE_MEDIDA } };
    let (Some(font), Some(cache)) = (fuente, unsafe { (*core::ptr::addr_of_mut!(AVANCES)).as_mut() }) else {
        return text.chars().count() as f32 * size * 0.55;
    };
    let mut w = 0.0f32;
    for ch in text.chars() {
        let a = *cache
            .entry((ch, mono))
            .or_insert_with(|| font.metrics(ch, 64.0).advance_width / 64.0);
        w += a;
    }
    w * size + if bold { 1.0 } else { 0.0 }
}

/// Cómo se pinta un trozo de texto de la página.
#[derive(Clone, Copy, Default)]
pub struct Trazo {
    pub mono: bool,
    pub italic: bool,
    pub bold: bool,
}

pub struct Renderer {
    font: Font,
    mono: Option<Font>,
    cache: BTreeMap<(u32, u32, bool), (Metrics, Vec<u8>)>,
}

impl Renderer {
    pub fn open(path: &str) -> Option<Self> {
        let bytes = read_file(path)?;
        let font = Font::from_bytes(bytes.clone(), FontSettings::default()).ok()?;
        if let Ok(f) = Font::from_bytes(bytes, FontSettings::default()) {
            // SAFETY: un solo hilo; antes de maquetar nada.
            unsafe {
                FUENTE_MEDIDA = Some(alloc::boxed::Box::leak(alloc::boxed::Box::new(f)));
                AVANCES = Some(BTreeMap::new());
            }
            soso_web_core::gfx_layout::set_medidor(medir_con_fuente);
        }
        // Sin la mono se mide y pinta todo con la normal.
        let mono_bytes = read_file(MONO_FONT);
        let mono = mono_bytes
            .clone()
            .and_then(|b| Font::from_bytes(b, FontSettings::default()).ok());
        if let Some(f) = mono_bytes.and_then(|b| Font::from_bytes(b, FontSettings::default()).ok()) {
            // SAFETY: igual que `FUENTE_MEDIDA`.
            unsafe { FUENTE_MEDIDA_MONO = Some(alloc::boxed::Box::leak(alloc::boxed::Box::new(f))) }
        }
        Some(Self {
            font,
            mono,
            cache: BTreeMap::new(),
        })
    }

    /// Ancho en píxeles de `text` a `size`.
    pub fn medir(&self, text: &str, size: f32) -> f32 {
        medir_con_fuente(text, size, false, false)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_frame(
        &mut self,
        fb: &mut Framebuffer,
        doc: &Document,
        boxes: &[LayoutBox],
        scroll_y: f32,
        content_h: f32,
        hover_link: Option<usize>,
        chrome: &Chrome,
        field_values: &[String],
        bookmarked: bool,
    ) {
        let (pr, pg, pb) = color_rgb(doc.page_background);
        fill_bg(fb, pr, pg, pb);
        let tp = TemaPagina::para_fondo(doc.page_background);
        let view_h = fb.info.height as f32 - CHROME_HEIGHT;
        for lb in boxes {
            let screen_y = lb.y - scroll_y;
            if screen_y + lb.h < CHROME_HEIGHT || screen_y > fb.info.height as f32 {
                continue;
            }
            let node = &doc.nodes[lb.node_idx];
            match node {
                Node::Block { style } => {
                    if style.background_color != 0 {
                        let (br, bgc, bb) = color_rgb(style.background_color);
                        fill_rect(fb, lb.x, screen_y, lb.w, lb.h, br, bgc, bb);
                    }
                    if style.border_color != 0
                        || style.border_top + style.border_bottom + style.border_left + style.border_right > 0.0
                    {
                        let c = if style.border_color != 0 { style.border_color } else { style.color };
                        let (r, g, b) = color_rgb(c);
                        fill_rect(fb, lb.x, screen_y, lb.w, style.border_top, r, g, b);
                        fill_rect(fb, lb.x, screen_y + lb.h - style.border_bottom, lb.w, style.border_bottom, r, g, b);
                        fill_rect(fb, lb.x, screen_y, style.border_left, lb.h, r, g, b);
                        fill_rect(fb, lb.x + lb.w - style.border_right, screen_y, style.border_right, lb.h, r, g, b);
                    }
                }
                Node::Image {
                    idx,
                    alt,
                    display_w,
                    display_h,
                    style,
                    ..
                } => {
                    if let Some(Some(img)) = doc.decoded_images.get(*idx) {
                        draw_rgba(
                            fb,
                            lb.x,
                            screen_y,
                            *display_w,
                            *display_h,
                            &img.rgba,
                            img.w,
                            img.h,
                        );
                    } else {
                        // Hueco con borde y el texto alternativo, como los navegadores.
                        let (r, g, b) = color_rgb(style.color);
                        let (br, bg, bb) = tp.campo_borde;
                        marco(fb, lb.x, screen_y, lb.w, lb.h, br, bg, bb);
                        let size = 12.0f32.min(lb.h - 2.0).max(8.0);
                        draw_text_ttf(self, fb, alt, lb.x + 3.0, screen_y + 2.0, size, r, g, b);
                    }
                }
                Node::FormInput {
                    field_idx,
                    password,
                    ..
                } => {
                    let focused = chrome.field_focus == Some(*field_idx);
                    let (r, g, b) = if focused { tp.campo_bg_focus } else { tp.campo_bg };
                    fill_rect(fb, lb.x, screen_y, lb.w, lb.h, r, g, b);
                    let (r, g, b) = if focused { tp.campo_borde_focus } else { tp.campo_borde };
                    marco(fb, lb.x, screen_y, lb.w, lb.h, r, g, b);
                    let val = field_values
                        .get(*field_idx)
                        .cloned()
                        .unwrap_or_default();
                    let show = if *password {
                        "•".repeat(val.chars().count().min(32))
                    } else {
                        val
                    };
                    // Los campos miden 28 px a zoom 1: la letra va con el zoom.
                    let z = super::layout::zoom();
                    let (r, g, b) = tp.campo_texto;
                    let tx = lb.x + 6.0 * z;
                    draw_text_ttf(self, fb, &show, tx, screen_y + 6.0 * z, 14.0 * z, r, g, b);
                    if focused {
                        let cx = tx + self.medir(&show, 14.0 * z) + 1.0;
                        fill_rect(fb, cx, screen_y + 5.0 * z, 1.0, lb.h - 10.0 * z, r, g, b);
                    }
                }
                Node::FormSubmit { label, .. } => {
                    let (r, g, b) = tp.boton_bg;
                    fill_rect(fb, lb.x, screen_y, lb.w, lb.h, r, g, b);
                    let (r, g, b) = tp.campo_borde;
                    marco(fb, lb.x, screen_y, lb.w, lb.h, r, g, b);
                    let z = super::layout::zoom();
                    let (r, g, b) = tp.boton_texto;
                    let tw = self.medir(label, 14.0 * z);
                    let tx = lb.x + ((lb.w - tw) / 2.0).max(4.0);
                    draw_text_ttf(self, fb, label, tx, screen_y + 6.0 * z, 14.0 * z, r, g, b);
                }
                Node::Text { text, style } | Node::Link { text, style, .. } => {
                    let size = style.font_size.max(8.0);
                    let (r, g, b) = match node {
                        Node::Link { idx, .. } if hover_link == Some(*idx) => tp.enlace_hover,
                        Node::Link { .. } if style.link_color != 0 => color_rgb(style.link_color),
                        Node::Link { .. } => tp.enlace,
                        _ => color_rgb(style.color),
                    };
                    // Fondo de un elemento en línea (`<mark>`, `<code>` con fondo…).
                    if style.background_color >> 24 != 0 {
                        let (br, bg, bb) = color_rgb(style.background_color);
                        fill_rect(fb, lb.x - 1.0, screen_y, lb.w + 2.0, lb.h, br, bg, bb);
                    }
                    // La línea tiene la altura de `line-height`: el texto va centrado en ella.
                    let ty = screen_y + ((lb.h - size * 1.2) / 2.0).max(0.0);
                    let trazo = Trazo { mono: style.mono, italic: style.italic, bold: style.bold };
                    draw_text_trazo(self, fb, text, lb.x, ty, size, (r, g, b), trazo);
                    let subrayar = style.underline
                        || matches!(node, Node::Link { idx, .. } if hover_link == Some(*idx));
                    if subrayar {
                        let uy = ty + size * 1.05;
                        fill_rect(fb, lb.x, uy, lb.w, 1.0, r, g, b);
                    }
                    if style.tachado {
                        fill_rect(fb, lb.x, ty + size * 0.62, lb.w, 1.0, r, g, b);
                    }
                }
            }
        }
        self.draw_chrome(fb, chrome, bookmarked);
        self.draw_scrollbar(fb, scroll_y, content_h, view_h, chrome.tema_claro);
    }

    fn draw_chrome(&mut self, fb: &mut Framebuffer, chrome: &Chrome, bookmarked: bool) {
        let tema = TemaCromo::for_tema(chrome.tema_claro);
        let w = fb.info.width as f32;
        let (sr, sg, sb) = tema.shell;
        fill_rect(fb, 0.0, 0.0, w, CHROME_HEIGHT, sr, sg, sb);
        let (tr, tg, tb) = tema.tab_row;
        fill_rect(fb, 0.0, 0.0, w, TAB_ROW_HEIGHT, tr, tg, tb);
        let (br, bg, bb) = tema.btn;

        // Fila de pestañas: [+] [x] pestañas… [☆] [Bm]
        fill_rect(fb, 2.0, 4.0, NEW_TAB_W - 4.0, TAB_ROW_HEIGHT - 8.0, br, bg, bb);
        // «+» con dos trazos y no con la letra: `soso-wm --prueba-web` lee el píxel
        // (10,10) y debe ser el color del botón, no el del glifo.
        let (xr, xg, xb) = tema.text;
        fill_rect(fb, 9.0, 11.0, 10.0, 2.0, xr, xg, xb);
        fill_rect(fb, 13.0, 7.0, 2.0, 10.0, xr, xg, xb);
        fill_rect(fb, NEW_TAB_W + 2.0, 4.0, CLOSE_TAB_W - 4.0, TAB_ROW_HEIGHT - 8.0, br, bg, bb);
        self.texto_centrado(fb, "×", NEW_TAB_W, CLOSE_TAB_W, 3.0, 14.0, tema.text);
        let tab_w = TAB_W;
        let mut tx = NEW_TAB_W + CLOSE_TAB_W;
        for (i, tab) in chrome.tabs.iter().enumerate() {
            if tx + tab_w > w - BM_LIST_W - BM_STAR_W {
                break;
            }
            let active = i == chrome.active;
            let (r, g, b) = if active { tema.tab_activa } else { tema.tab };
            fill_rect(fb, tx + 1.0, 3.0, tab_w - 2.0, TAB_ROW_HEIGHT - 3.0, r, g, b);
            let (r, g, b) = if active { tema.text } else { tema.text_tenue };
            let etiqueta = recortar_a_ancho(self, tab_label(tab), 12.0, tab_w - 10.0);
            draw_text_ttf(self, fb, &etiqueta, tx + 5.0, 5.0, 12.0, r, g, b);
            tx += tab_w;
        }
        let star_x = w - BM_LIST_W - BM_STAR_W;
        let (r, g, b) = if bookmarked { (0x70, 0x60, 0x20) } else { tema.btn };
        fill_rect(fb, star_x + 2.0, 4.0, BM_STAR_W - 4.0, TAB_ROW_HEIGHT - 8.0, r, g, b);
        self.texto_centrado(fb, if bookmarked { "★" } else { "☆" }, star_x, BM_STAR_W, 4.0, 12.0, tema.text);
        fill_rect(fb, w - BM_LIST_W + 2.0, 4.0, BM_LIST_W - 4.0, TAB_ROW_HEIGHT - 8.0, br, bg, bb);
        self.texto_centrado(fb, "Bm", w - BM_LIST_W, BM_LIST_W, 4.0, 12.0, tema.text);

        // Barra: [<] [ URL ] [Ir]
        let bar_y = TAB_ROW_HEIGHT;
        let tab = chrome.active_tab();
        let atras = if tab.can_back() { tema.text } else { tema.text_tenue };
        fill_rect(fb, 4.0, bar_y + 6.0, BACK_W - 8.0, BAR_ROW_HEIGHT - 12.0, br, bg, bb);
        self.texto_centrado(fb, "←", 0.0, BACK_W, bar_y + 9.0, 14.0, atras);

        let (ux, uy, uw, uh) = url_field_rect(w);
        let (r, g, b) = if chrome.url_focus { tema.url_bg_focus } else { tema.url_bg };
        fill_rect(fb, ux, uy, uw, uh, r, g, b);
        if chrome.url_focus {
            let (r, g, b) = tema.url_borde_focus;
            marco(fb, ux, uy, uw, uh, r, g, b);
        }
        let size = URL_FONT;
        let inner_x = ux + URL_PAD;
        let inner_w = uw - URL_PAD * 2.0;
        let ty = uy + (uh - size * 1.2) / 2.0;
        if chrome.url_focus {
            let texto = chrome.url_edit.as_str();
            let cur = chrome.url_cursor.min(texto.len());
            let ancho_cur = self.medir(&texto[..cur], size);
            // Desplazamiento horizontal para que el cursor quede a la vista.
            let total = self.medir(texto, size);
            let mut off = 0.0f32;
            if ancho_cur > inner_w - 4.0 {
                off = ancho_cur - (inner_w - 4.0);
            }
            if total - off < inner_w - 4.0 {
                off = (total - (inner_w - 4.0)).max(0.0).min(off);
            }
            if chrome.url_sel_all && !texto.is_empty() {
                let (r, g, b) = tema.seleccion;
                fill_rect(fb, inner_x, uy + 4.0, total.min(inner_w), uh - 8.0, r, g, b);
            }
            draw_text_clip(self, fb, texto, inner_x - off, ty, size, tema.text, inner_x, inner_x + inner_w);
            let cx = inner_x + ancho_cur - off;
            let (r, g, b) = tema.text;
            fill_rect(fb, cx, uy + 5.0, 1.0, uh - 10.0, r, g, b);
        } else {
            let texto = tab.url_text.as_str();
            draw_text_clip(self, fb, texto, inner_x, ty, size, tema.text, inner_x, inner_x + inner_w);
        }

        let (r, g, b) = tema.acento;
        fill_rect(fb, w - GO_W - 4.0, bar_y + 6.0, GO_W - 4.0, BAR_ROW_HEIGHT - 12.0, r, g, b);
        self.texto_centrado(fb, "Ir", w - GO_W - 4.0, GO_W - 4.0, bar_y + 9.0, 14.0, (0xff, 0xff, 0xff));
    }

    fn texto_centrado(
        &mut self,
        fb: &mut Framebuffer,
        t: &str,
        x: f32,
        w: f32,
        y: f32,
        size: f32,
        c: (u8, u8, u8),
    ) {
        let tw = self.medir(t, size);
        draw_text_ttf(self, fb, t, x + ((w - tw) / 2.0).max(0.0), y, size, c.0, c.1, c.2);
    }

    /// Índice (en bytes) del carácter del campo de URL más cercano a `mx`.
    pub fn url_indice_en(&self, texto: &str, fb_w: f32, mx: f32) -> usize {
        let (ux, _, _, _) = url_field_rect(fb_w);
        let rel = mx - ux - URL_PAD;
        if rel <= 0.0 {
            return 0;
        }
        let mut prev = 0.0f32;
        for (i, ch) in texto.char_indices() {
            let w = self.medir(&texto[..i + ch.len_utf8()], URL_FONT);
            if rel < (prev + w) / 2.0 {
                return i;
            }
            prev = w;
        }
        texto.len()
    }

    fn draw_scrollbar(
        &mut self,
        fb: &mut Framebuffer,
        scroll_y: f32,
        content_h: f32,
        view_h: f32,
        claro: bool,
    ) {
        let tema = TemaCromo::for_tema(claro);
        let w = fb.info.width as f32;
        let x = w - SCROLLBAR_W;
        let track_top = CHROME_HEIGHT;
        let track_h = fb.info.height as f32 - track_top;
        let (r, g, b) = tema.scroll_pista;
        fill_rect(fb, x, track_top, SCROLLBAR_W, track_h, r, g, b);
        let max_scroll = (content_h - view_h).max(0.0);
        if max_scroll <= 0.0 {
            return;
        }
        let thumb_h = (view_h / content_h * track_h).max(24.0);
        let t = scroll_y / max_scroll;
        let thumb_y = track_top + t * (track_h - thumb_h);
        let (r, g, b) = tema.scroll_pulgar;
        fill_rect(fb, x + 2.0, thumb_y, SCROLLBAR_W - 4.0, thumb_h, r, g, b);
    }

    fn lookup_glyph(&mut self, ch: char, size: f32) -> (Metrics, Vec<u8>) {
        self.lookup_glyph_en(ch, size, false)
    }

    fn lookup_glyph_en(&mut self, ch: char, size: f32, mono: bool) -> (Metrics, Vec<u8>) {
        let mono = mono && self.mono.is_some();
        let key = (ch as u32, size.to_bits(), mono);
        if self.cache.len() > 4096 {
            self.cache.clear();
        }
        let font = match (&self.mono, mono) {
            (Some(m), true) => m,
            _ => &self.font,
        };
        self.cache.entry(key).or_insert_with(|| font.rasterize(ch, size));
        let (m, b) = self.cache.get(&key).unwrap();
        (*m, b.clone())
    }
}

pub const URL_FONT: f32 = 14.0;
const URL_PAD: f32 = 8.0;

/// Rectángulo del campo de URL (x, y, w, h).
pub fn url_field_rect(fb_w: f32) -> (f32, f32, f32, f32) {
    let x = BACK_W + 2.0;
    let y = TAB_ROW_HEIGHT + 5.0;
    (x, y, (fb_w - BACK_W - GO_W - 8.0).max(40.0), BAR_ROW_HEIGHT - 10.0)
}

/// Recorta con «…» para que quepa en `max_w`.
fn recortar_a_ancho(r: &Renderer, s: &str, size: f32, max_w: f32) -> String {
    if r.medir(s, size) <= max_w {
        return String::from(s);
    }
    let mut out = String::new();
    for ch in s.chars() {
        out.push(ch);
        if r.medir(&out, size) + r.medir("…", size) > max_w {
            out.pop();
            break;
        }
    }
    out.push('…');
    out
}

fn marco(fb: &mut Framebuffer, x: f32, y: f32, w: f32, h: f32, r: u8, g: u8, b: u8) {
    fill_rect(fb, x, y, w, 1.0, r, g, b);
    fill_rect(fb, x, y + h - 1.0, w, 1.0, r, g, b);
    fill_rect(fb, x, y, 1.0, h, r, g, b);
    fill_rect(fb, x + w - 1.0, y, 1.0, h, r, g, b);
}

fn read_file(path: &str) -> Option<Vec<u8>> {
    let fd = sys::open(path, soso_abi::O_RDONLY);
    if fd < 0 {
        return None;
    }
    let fd = fd as u64;
    let mut st = soso_abi::Stat::default();
    if sys::stat(path, &mut st) < 0 || st.size <= 0 || st.size > 4 * 1024 * 1024 {
        let _ = sys::close(fd);
        return None;
    }
    let mut buf = vec![0u8; st.size as usize];
    let n = sys::read(fd, &mut buf);
    let _ = sys::close(fd);
    if n != st.size as i64 {
        return None;
    }
    Some(buf)
}

fn fill_rect(fb: &mut Framebuffer, x: f32, y: f32, w: f32, h: f32, r: u8, g: u8, b: u8) {
    let x0 = x.max(0.0) as i32;
    let y0 = y.max(0.0) as i32;
    let x1 = (x + w).min(fb.info.width as f32) as i32;
    let y1 = (y + h).min(fb.info.height as f32) as i32;
    for py in y0..y1 {
        for px in x0..x1 {
            let bpp = fb.info.bytes_per_pixel as usize;
            let stride = fb.info.stride as usize;
            let off = py as usize * stride * bpp + px as usize * bpp;
            put_px(fb, off, bpp, r, g, b);
        }
    }
}

fn fill_bg(fb: &mut Framebuffer, r: u8, g: u8, b: u8) {
    let bpp = fb.info.bytes_per_pixel as usize;
    let stride = fb.info.stride as usize;
    let w = fb.info.width as usize;
    let h = fb.info.height as usize;
    for y in 0..h {
        for x in 0..w {
            let off = y * stride * bpp + x * bpp;
            if off + bpp > fb.back_mut().len() {
                continue;
            }
            put_px(fb, off, bpp, r, g, b);
        }
    }
}

fn put_px(fb: &mut Framebuffer, off: usize, bpp: usize, r: u8, g: u8, b: u8) {
    if off + bpp > fb.back_mut().len() {
        return;
    }
    match fb.info.pixel_format {
        soso_abi::FB_FMT_BGR => {
            let back = fb.back_mut();
            back[off] = b;
            back[off + 1] = g;
            back[off + 2] = r;
        }
        _ => {
            let back = fb.back_mut();
            back[off] = r;
            if bpp > 1 {
                back[off + 1] = g;
            }
            if bpp > 2 {
                back[off + 2] = b;
            }
        }
    }
}

fn put_px_alpha(fb: &mut Framebuffer, x: i32, y: i32, r: u8, g: u8, b: u8, alpha: u8) {
    if alpha == 0 {
        return;
    }
    let bpp = fb.info.bytes_per_pixel as usize;
    let stride = fb.info.stride as usize;
    let w = fb.info.width as i32;
    let h = fb.info.height as i32;
    if x < 0 || y < 0 || x >= w || y >= h {
        return;
    }
    let off = y as usize * stride * bpp + x as usize * bpp;
    if alpha >= 250 {
        put_px(fb, off, bpp, r, g, b);
        return;
    }
    let a = alpha as u16;
    let inv = 255 - a;
    let back = fb.back_mut();
    let br = back[off] as u16;
    let bg = if bpp > 1 { back[off + 1] as u16 } else { br };
    let bb = if bpp > 2 { back[off + 2] as u16 } else { br };
    let nr = ((r as u16 * a + br * inv) / 255) as u8;
    let ng = ((g as u16 * a + bg * inv) / 255) as u8;
    let nb = ((b as u16 * a + bb * inv) / 255) as u8;
    put_px(fb, off, bpp, nr, ng, nb);
}

fn draw_text_ttf(
    renderer: &mut Renderer,
    fb: &mut Framebuffer,
    text: &str,
    x: f32,
    y: f32,
    size: f32,
    r: u8,
    g: u8,
    b: u8,
) {
    draw_text_trazo(renderer, fb, text, x, y, size, (r, g, b), Trazo::default());
}

/// Texto de la página: fuente normal o mono, cursiva inclinando cada fila del
/// glifo (no hay DejaVu Oblique en el rootfs) y negrita repitiendo a +1 px.
#[allow(clippy::too_many_arguments)]
fn draw_text_trazo(
    renderer: &mut Renderer,
    fb: &mut Framebuffer,
    text: &str,
    mut x: f32,
    y: f32,
    size: f32,
    (r, g, b): (u8, u8, u8),
    trazo: Trazo,
) {
    // `y` es el borde superior de la caja de texto. En fontdue `ymin` es la
    // distancia del borde inferior del glifo a la línea base (positiva hacia
    // arriba) y la fila 0 del bitmap es la de arriba: sin la línea base todas las
    // letras quedaban pegadas al techo de la línea.
    let ascent = renderer
        .font
        .horizontal_line_metrics(size)
        .map(|m| m.ascent)
        .unwrap_or(size * 0.8);
    let baseline = y + ascent;
    let pasadas = if trazo.bold { 2 } else { 1 };
    for ch in text.chars() {
        let (metrics, bitmap) = renderer.lookup_glyph_en(ch, size, trazo.mono);
        let base_x = x + metrics.xmin as f32;
        let base_y = baseline - metrics.ymin as f32 - metrics.height as f32;
        let w = metrics.width;
        for row in 0..metrics.height {
            let py = base_y as i32 + row as i32;
            // Inclinación de ~12°: lo que está sobre la línea base va a la derecha.
            let sesgo = if trazo.italic {
                let v = (baseline - py as f32) * 0.21;
                (if v >= 0.0 { v + 0.5 } else { v - 0.5 }) as i32
            } else {
                0
            };
            for col in 0..w {
                let alpha = bitmap[row * w + col];
                if alpha == 0 {
                    continue;
                }
                for p in 0..pasadas {
                    put_px_alpha(fb, base_x as i32 + col as i32 + sesgo + p, py, r, g, b, alpha);
                }
            }
        }
        x += metrics.advance_width;
    }
}

/// Como `draw_text_ttf` pero sólo pinta las columnas entre `x_min` y `x_max`.
#[allow(clippy::too_many_arguments)]
fn draw_text_clip(
    renderer: &mut Renderer,
    fb: &mut Framebuffer,
    text: &str,
    mut x: f32,
    y: f32,
    size: f32,
    c: (u8, u8, u8),
    x_min: f32,
    x_max: f32,
) {
    let ascent = renderer
        .font
        .horizontal_line_metrics(size)
        .map(|m| m.ascent)
        .unwrap_or(size * 0.8);
    let baseline = y + ascent;
    for ch in text.chars() {
        if x > x_max {
            break;
        }
        let (metrics, bitmap) = renderer.lookup_glyph(ch, size);
        let base_x = x + metrics.xmin as f32;
        let base_y = baseline - metrics.ymin as f32 - metrics.height as f32;
        for row in 0..metrics.height {
            for col in 0..metrics.width {
                let px = base_x as i32 + col as i32;
                if (px as f32) < x_min || (px as f32) >= x_max {
                    continue;
                }
                let alpha = bitmap[row * metrics.width + col];
                put_px_alpha(fb, px, base_y as i32 + row as i32, c.0, c.1, c.2, alpha);
            }
        }
        x += metrics.advance_width;
    }
}

fn draw_rgba(
    fb: &mut Framebuffer,
    x: f32,
    y: f32,
    dw: f32,
    dh: f32,
    rgba: &[u8],
    sw: u32,
    sh: u32,
) {
    if sw == 0 || sh == 0 {
        return;
    }
    let scale_x = dw / sw as f32;
    let scale_y = dh / sh as f32;
    for py in 0..dh as i32 {
        for px in 0..dw as i32 {
            let sx = ((px as f32 / scale_x) as u32).min(sw - 1);
            let sy = ((py as f32 / scale_y) as u32).min(sh - 1);
            let si = (sy as usize * sw as usize + sx as usize) * 4;
            if si + 3 >= rgba.len() {
                continue;
            }
            put_px_alpha(
                fb,
                x as i32 + px,
                y as i32 + py,
                rgba[si],
                rgba[si + 1],
                rgba[si + 2],
                rgba[si + 3],
            );
        }
    }
}

fn color_rgb(argb: u32) -> (u8, u8, u8) {
    let r = ((argb >> 16) & 0xFF) as u8;
    let g = ((argb >> 8) & 0xFF) as u8;
    let b = (argb & 0xFF) as u8;
    (r, g, b)
}

