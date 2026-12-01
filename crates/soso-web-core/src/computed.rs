//! Estilos calculados para layout gráfico.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::html::{DEFAULT_TEXT_COLOR, TEXT_ALIGN_CENTER, TEXT_ALIGN_LEFT, TEXT_ALIGN_RIGHT};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Display {
    #[default]
    Block,
    Inline,
    InlineBlock,
    Flex,
    Grid,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Float {
    #[default]
    None,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Clear {
    #[default]
    None,
    Left,
    Right,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Position {
    #[default]
    Static,
    Relative,
    Absolute,
    Fixed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FlexDirection {
    #[default]
    Row,
    Column,
    RowReverse,
    ColumnReverse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FlexWrap {
    #[default]
    Nowrap,
    Wrap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum JustifyContent {
    #[default]
    FlexStart,
    Center,
    FlexEnd,
    SpaceBetween,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AlignItems {
    #[default]
    Stretch,
    FlexStart,
    Center,
    FlexEnd,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Length {
    Auto,
    Px(f32),
    Percent(f32),
}

impl Default for Length {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Clone, Debug, Default)]
pub struct Edges {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

#[derive(Clone, Debug, Default)]
pub struct GridTrack {
    pub tracks: alloc::vec::Vec<GridTrackSize>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GridTrackSize {
    Px(f32),
    Fr(f32),
    Percent(f32),
}

#[derive(Clone, Debug)]
pub struct ComputedStyle {
    pub display: Display,
    pub float: Float,
    pub clear: Clear,
    pub position: Position,
    pub top: Length,
    pub right: Length,
    pub bottom: Length,
    pub left: Length,
    pub width: Length,
    pub height: Length,
    pub margin: Edges,
    pub padding: Edges,
    pub border_width: Edges,
    pub border_color: u32,
    pub font_size: f32,
    pub color: u32,
    pub background_color: u32,
    pub text_align: u8,
    pub bold: bool,
    pub flex_direction: FlexDirection,
    pub flex_wrap: FlexWrap,
    pub justify_content: JustifyContent,
    pub align_items: AlignItems,
    pub gap: f32,
    pub flex_grow: f32,
    pub flex_shrink: f32,
    pub flex_basis: Length,
    pub grid_columns: GridTrack,
    pub grid_rows: GridTrack,
    pub column_gap: f32,
    pub row_gap: f32,
    /// `max-width` (las páginas centran el contenido con esto y `margin: 0 auto`).
    pub max_width: Length,
    pub margin_left_auto: bool,
    pub margin_right_auto: bool,
    /// Altura de línea en múltiplos de `font_size`.
    pub line_height: f32,
    /// `white-space: pre`: sin plegado de líneas.
    pub pre: bool,
    /// Color de los enlaces dentro de este nodo (0 = el del navegador).
    pub link_color: u32,
    pub italic: bool,
    pub underline: bool,
    /// `text-decoration: line-through` (`<s>`, `<del>`).
    pub tachado: bool,
    /// Letra de ancho fijo (`font-family: monospace`, `<code>`, `<pre>`).
    pub mono: bool,
    /// `list-style: none` (heredable): los `<li>` sin viñeta.
    pub list_none: bool,
    /// Tamaño de letra del padre: base de `em` y `%` en `font-size`.
    pub parent_font_size: f32,
    /// Propiedades personalizadas (`--x: …`), heredadas.
    pub vars: Vec<(String, String)>,
}

/// Etiquetas que son `display: inline` y crean su propio nodo (su estilo se
/// aplica al texto de dentro). `<a>` va aparte: es un enlace.
pub fn es_etiqueta_en_linea(tag: &str) -> bool {
    matches!(
        tag,
        "span" | "strong" | "b" | "em" | "i" | "u" | "s" | "strike" | "del" | "ins" | "code" | "kbd"
            | "samp" | "tt" | "var" | "small" | "big" | "sub" | "sup" | "mark" | "abbr" | "acronym"
            | "cite" | "q" | "dfn" | "time" | "label" | "font" | "bdi" | "bdo" | "data" | "nobr"
    )
}

/// ¿La lista de `font-family` pide ancho fijo? Cuenta la primera familia que se
/// reconoce, como haría un navegador con sólo dos fuentes.
fn familia_mono(v: &str) -> bool {
    for fam in v.split(',') {
        let f = fam.trim().trim_matches(['"', '\'']).to_ascii_lowercase();
        if f.contains("mono") || f.contains("courier") || f.contains("consolas") || f == "menlo" {
            return true;
        }
        if f.contains("sans") || f.contains("serif") || f.contains("arial") || f.contains("helvetica")
            || f == "system-ui" || f.contains("verdana") || f.contains("georgia") || f.contains("times")
        {
            return false;
        }
    }
    false
}

impl Default for ComputedStyle {
    fn default() -> Self {
        Self {
            display: Display::Block,
            float: Float::None,
            clear: Clear::None,
            position: Position::Static,
            top: Length::Auto,
            right: Length::Auto,
            bottom: Length::Auto,
            left: Length::Auto,
            width: Length::Auto,
            height: Length::Auto,
            margin: Edges::default(),
            padding: Edges::default(),
            border_width: Edges::default(),
            border_color: 0,
            font_size: 16.0,
            color: DEFAULT_TEXT_COLOR,
            background_color: 0,
            text_align: TEXT_ALIGN_LEFT,
            bold: false,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Nowrap,
            justify_content: JustifyContent::FlexStart,
            align_items: AlignItems::Stretch,
            gap: 0.0,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            flex_basis: Length::Auto,
            grid_columns: GridTrack::default(),
            grid_rows: GridTrack::default(),
            column_gap: 0.0,
            row_gap: 0.0,
            max_width: Length::Auto,
            margin_left_auto: false,
            margin_right_auto: false,
            line_height: 1.4,
            pre: false,
            link_color: 0,
            italic: false,
            underline: false,
            tachado: false,
            mono: false,
            list_none: false,
            parent_font_size: 16.0,
            vars: Vec::new(),
        }
    }
}

impl ComputedStyle {

    pub fn for_tag(tag: &str) -> Self {
        Self::for_tag_heredado(tag, &Self::default())
    }

    /// Valores iniciales de `tag` con lo heredable copiado de `parent` y la hoja
    /// de estilos del navegador (tamaños de títulos, márgenes de párrafo…).
    pub fn for_tag_heredado(tag: &str, parent: &ComputedStyle) -> Self {
        let mut s = Self::default();
        let fs = parent.font_size;
        s.font_size = fs;
        s.parent_font_size = fs;
        s.color = parent.color;
        s.text_align = parent.text_align;
        s.bold = parent.bold;
        s.italic = parent.italic;
        // `text-decoration` no se hereda, pero se propaga a lo de dentro al pintar.
        s.underline = parent.underline;
        s.tachado = parent.tachado;
        s.mono = parent.mono;
        s.line_height = parent.line_height;
        s.pre = parent.pre;
        s.link_color = parent.link_color;
        s.list_none = parent.list_none;
        s.vars = parent.vars.clone();
        let (sz, mt, mb) = match tag {
            "h1" => (2.0, 0.67, 0.67),
            "h2" => (1.5, 0.83, 0.83),
            "h3" => (1.17, 1.0, 1.0),
            "h4" => (1.0, 1.33, 1.33),
            "h5" => (0.83, 1.67, 1.67),
            "h6" => (0.67, 2.33, 2.33),
            _ => (0.0, 0.0, 0.0),
        };
        if sz > 0.0 {
            s.font_size = fs * sz;
            s.margin.top = s.font_size * mt;
            s.margin.bottom = s.font_size * mb;
            s.bold = true;
        }
        match tag {
            t if es_etiqueta_en_linea(t) || t == "a" => {
                s.display = Display::Inline;
                match t {
                    "strong" | "b" => s.bold = true,
                    "em" | "i" | "cite" | "var" | "dfn" => s.italic = true,
                    "u" | "ins" => s.underline = true,
                    "s" | "strike" | "del" => s.tachado = true,
                    "code" | "kbd" | "samp" | "tt" => {
                        s.mono = true;
                        s.font_size = fs * 0.875;
                    }
                    "small" => s.font_size = fs * 0.83,
                    "big" => s.font_size = fs * 1.2,
                    "sub" | "sup" => s.font_size = fs * 0.75,
                    "mark" => {
                        s.background_color = 0xFF_FF_F0_8A;
                        s.color = 0xFF_20_21_24;
                    }
                    _ => {}
                }
            }
            "img" | "input" | "button" => s.display = Display::InlineBlock,
            "p" | "dl" => {
                s.margin.top = fs;
                s.margin.bottom = fs;
            }
            "ul" | "ol" => {
                s.margin.top = fs * 0.5;
                s.margin.bottom = fs * 0.5;
                s.padding.left = 24.0;
            }
            "li" => s.margin.bottom = 2.0,
            "dd" => s.margin.left = 32.0,
            "blockquote" | "figure" => {
                s.margin.top = fs;
                s.margin.bottom = fs;
                s.margin.left = 32.0;
                s.margin.right = 32.0;
            }
            "pre" => {
                s.font_size = fs * 0.875;
                s.margin.top = fs;
                s.margin.bottom = fs;
                s.pre = true;
                s.mono = true;
            }
            "dt" => s.bold = true,
            "td" | "th" => {
                s.bold |= tag == "th";
                s.padding.top = 2.0;
                s.padding.bottom = 2.0;
                s.padding.right = 8.0;
            }
            "hr" => {
                s.margin.top = 8.0;
                s.margin.bottom = 8.0;
                s.border_width.top = 1.0;
                s.border_color = 0xFF_C0_C4_CC;
            }
            "center" => s.text_align = TEXT_ALIGN_CENTER,
            "address" => s.italic = true,
            "fieldset" => {
                s.margin.top = 8.0;
                s.margin.bottom = 8.0;
                s.padding = Edges { top: 6.0, right: 10.0, bottom: 8.0, left: 10.0 };
                s.border_width = Edges { top: 1.0, right: 1.0, bottom: 1.0, left: 1.0 };
                s.border_color = 0xFF_C0_C4_CC;
            }
            _ => {}
        }
        s
    }

    pub fn set_var(&mut self, name: &str, value: &str) {
        if let Some(v) = self.vars.iter_mut().find(|(k, _)| k == name) {
            v.1 = value.to_string();
        } else if self.vars.len() < 512 {
            self.vars.push((name.to_string(), value.to_string()));
        }
    }

    /// Sustituye `var(--x, respaldo)` (anidadas, con límite).
    pub fn resolve_vars(&self, v: &str) -> String {
        let mut cur = v.to_string();
        for _ in 0..8 {
            let Some(p) = cur.find("var(") else {
                break;
            };
            let bytes = cur.as_bytes();
            let mut d = 0;
            let mut end = cur.len();
            for (k, &b) in bytes.iter().enumerate().skip(p + 3) {
                if b == b'(' {
                    d += 1;
                } else if b == b')' {
                    d -= 1;
                    if d == 0 {
                        end = k;
                        break;
                    }
                }
            }
            let inner = &cur[p + 4..end.min(cur.len())];
            let (name, fallback) = match inner.find(',') {
                Some(c) => (inner[..c].trim(), Some(inner[c + 1..].trim())),
                None => (inner.trim(), None),
            };
            let val = self
                .vars
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
                .or(fallback)
                .unwrap_or("")
                .to_string();
            let tail = if end < cur.len() { &cur[end + 1..] } else { "" };
            cur = alloc::format!("{}{}{}", &cur[..p], val, tail);
        }
        cur
    }

    pub fn apply_declaration(&mut self, name: &str, value: &str, important: bool) {
        let _ = important;
        let k = name.trim().to_ascii_lowercase();
        let v = value.trim();
        let vl = v.to_ascii_lowercase();
        if matches!(vl.as_str(), "inherit" | "initial" | "unset" | "revert" | "") {
            return;
        }
        let fs = self.font_size;
        match k.as_str() {
            "display" => {
                self.display = match vl.as_str() {
                    "none" => Display::None,
                    "inline" => Display::Inline,
                    "inline-block" | "inline-flex" | "inline-grid" | "inline-table" => {
                        Display::InlineBlock
                    }
                    "flex" => Display::Flex,
                    "grid" => Display::Grid,
                    _ => Display::Block,
                };
            }
            "float" => {
                self.float = match vl.as_str() {
                    "left" => Float::Left,
                    "right" => Float::Right,
                    _ => Float::None,
                };
            }
            "clear" => {
                self.clear = match vl.as_str() {
                    "left" => Clear::Left,
                    "right" => Clear::Right,
                    "both" => Clear::Both,
                    _ => Clear::None,
                };
            }
            "position" => {
                self.position = match vl.as_str() {
                    "relative" => Position::Relative,
                    "absolute" => Position::Absolute,
                    "fixed" => Position::Fixed,
                    "sticky" => Position::Relative,
                    _ => Position::Static,
                };
            }
            "top" | "right" | "bottom" | "left" => {
                let len = parse_length(v, fs);
                match k.as_str() {
                    "top" => self.top = len,
                    "right" => self.right = len,
                    "bottom" => self.bottom = len,
                    _ => self.left = len,
                }
            }
            "width" => self.width = parse_length(v, fs),
            "height" => self.height = parse_length(v, fs),
            "max-width" => {
                self.max_width = if vl == "none" {
                    Length::Auto
                } else {
                    parse_length(v, fs)
                }
            }
            "margin" => {
                apply_shorthand_edges(&mut self.margin, v, fs);
                let p: Vec<&str> = vl.split_whitespace().collect();
                let (l, r) = match p.len() {
                    1 => (p[0], p[0]),
                    2 | 3 => (p[1], p[1]),
                    4 => (p[3], p[1]),
                    _ => ("", ""),
                };
                self.margin_left_auto = l == "auto";
                self.margin_right_auto = r == "auto";
            }
            "margin-top" => self.margin.top = parse_length_px(v, fs),
            "margin-right" => {
                self.margin_right_auto = vl == "auto";
                self.margin.right = parse_length_px(v, fs)
            }
            "margin-bottom" => self.margin.bottom = parse_length_px(v, fs),
            "margin-left" => {
                self.margin_left_auto = vl == "auto";
                self.margin.left = parse_length_px(v, fs)
            }
            "margin-inline" => {
                apply_pair(&mut self.margin.left, &mut self.margin.right, v, fs);
                let p: Vec<&str> = vl.split_whitespace().collect();
                self.margin_left_auto = p.first() == Some(&"auto");
                self.margin_right_auto = p.last() == Some(&"auto");
            }
            "margin-block" => apply_pair(&mut self.margin.top, &mut self.margin.bottom, v, fs),
            "padding" => apply_shorthand_edges(&mut self.padding, v, fs),
            "padding-top" => self.padding.top = parse_length_px(v, fs),
            "padding-right" => self.padding.right = parse_length_px(v, fs),
            "padding-bottom" => self.padding.bottom = parse_length_px(v, fs),
            "padding-left" => self.padding.left = parse_length_px(v, fs),
            "padding-inline" => apply_pair(&mut self.padding.left, &mut self.padding.right, v, fs),
            "padding-block" => apply_pair(&mut self.padding.top, &mut self.padding.bottom, v, fs),
            "border-width" => apply_shorthand_edges(&mut self.border_width, v, fs),
            "border-color" => {
                if let Some(c) = v.split_whitespace().next().and_then(parse_color) {
                    self.border_color = c;
                }
            }
            "border" | "border-top" | "border-right" | "border-bottom" | "border-left" => {
                let (w, c) = parse_border(v, fs);
                let lados: &mut [&mut f32] = match k.as_str() {
                    "border" => &mut [
                        &mut self.border_width.top,
                        &mut self.border_width.right,
                        &mut self.border_width.bottom,
                        &mut self.border_width.left,
                    ],
                    "border-top" => &mut [&mut self.border_width.top],
                    "border-right" => &mut [&mut self.border_width.right],
                    "border-bottom" => &mut [&mut self.border_width.bottom],
                    _ => &mut [&mut self.border_width.left],
                };
                for l in lados.iter_mut() {
                    **l = w;
                }
                if let Some(c) = c {
                    self.border_color = c;
                }
            }
            "border-top-width" => self.border_width.top = parse_length_px(v, fs),
            "border-bottom-width" => self.border_width.bottom = parse_length_px(v, fs),
            "border-left-width" => self.border_width.left = parse_length_px(v, fs),
            "border-right-width" => self.border_width.right = parse_length_px(v, fs),
            "border-top-color" | "border-bottom-color" | "border-left-color" | "border-right-color" => {
                if let Some(c) = parse_color(v) {
                    self.border_color = c;
                }
            }
            "border-style" => {
                if vl == "none" || vl == "hidden" {
                    self.border_width = Edges::default();
                }
            }
            "font-size" => {
                if let Some(n) = parse_font_size(&vl, self.parent_font_size) {
                    self.font_size = n.clamp(6.0, 120.0);
                }
            }
            "font" => {
                // `[style] [weight] size[/line-height] family`
                for tok in vl.split_whitespace() {
                    let (size, lh) = match tok.split_once('/') {
                        Some((a, b)) => (a, Some(b)),
                        None => (tok, None),
                    };
                    if let Some(n) = parse_font_size(size, self.parent_font_size) {
                        if size.chars().next().is_some_and(|c| c.is_ascii_digit() || c == '.') {
                            self.font_size = n.clamp(6.0, 120.0);
                            if let Some(lh) = lh {
                                self.apply_declaration("line-height", lh, false);
                            }
                            continue;
                        }
                    }
                    match tok {
                        "bold" | "bolder" | "600" | "700" | "800" | "900" => self.bold = true,
                        "italic" | "oblique" => self.italic = true,
                        _ => {}
                    }
                }
                // La familia va al final: «… 13px/1.4 "SF Mono", monospace».
                if vl.contains(',') || vl.contains("mono") || vl.contains("courier") {
                    self.mono = familia_mono(&vl);
                }
            }
            "font-weight" => {
                self.bold = match vl.as_str() {
                    "bold" | "bolder" => true,
                    "normal" | "lighter" => false,
                    n => n.parse::<u32>().map(|w| w >= 600).unwrap_or(self.bold),
                };
            }
            "font-style" => self.italic = vl == "italic" || vl == "oblique",
            "text-decoration" | "text-decoration-line" => {
                self.underline = vl.contains("underline");
                self.tachado = vl.contains("line-through");
            }
            "font-family" => self.mono = familia_mono(&vl),
            "line-height" => {
                if vl == "normal" {
                    self.line_height = 1.3;
                } else if let Ok(n) = vl.parse::<f32>() {
                    self.line_height = n.clamp(0.8, 4.0);
                } else if let Some(px) = parse_font_size(&vl, self.font_size) {
                    self.line_height = (px / self.font_size.max(1.0)).clamp(0.8, 4.0);
                }
            }
            "list-style" | "list-style-type" => {
                self.list_none = vl.split_whitespace().any(|t| t == "none")
            }
            "white-space" => self.pre = vl.starts_with("pre") && vl != "pre-line",
            "color" => {
                if let Some(c) = parse_color(v) {
                    if c != 0 {
                        self.color = c;
                    }
                }
            }
            "background-color" => {
                if let Some(c) = parse_color(v) {
                    self.background_color = c;
                }
            }
            "background" => {
                // El color puede ir en cualquier posición; sin color es transparente.
                let mut col = None;
                for tok in split_ws_fuera_de_parentesis(v) {
                    if let Some(c) = parse_color(tok) {
                        col = Some(c);
                    }
                }
                self.background_color = col.unwrap_or(0);
            }
            "text-align" => {
                self.text_align = match vl.as_str() {
                    "center" | "-webkit-center" => TEXT_ALIGN_CENTER,
                    "right" | "end" => TEXT_ALIGN_RIGHT,
                    _ => TEXT_ALIGN_LEFT,
                };
            }
            "flex-direction" => {
                self.flex_direction = match vl.as_str() {
                    "column" => FlexDirection::Column,
                    "column-reverse" => FlexDirection::ColumnReverse,
                    "row-reverse" => FlexDirection::RowReverse,
                    _ => FlexDirection::Row,
                };
            }
            "flex-wrap" => {
                if vl == "wrap" {
                    self.flex_wrap = FlexWrap::Wrap;
                }
            }
            "flex-flow" => {
                for t in vl.split_whitespace() {
                    self.apply_declaration(
                        if t.contains("wrap") { "flex-wrap" } else { "flex-direction" },
                        t,
                        false,
                    );
                }
            }
            "flex" => {
                // `flex: 1`, `flex: 1 1 0`, `flex: auto`, `flex: none`.
                let p: Vec<&str> = vl.split_whitespace().collect();
                match p.as_slice() {
                    ["none"] => {
                        self.flex_grow = 0.0;
                        self.flex_shrink = 0.0;
                    }
                    ["auto"] => {
                        self.flex_grow = 1.0;
                        self.flex_shrink = 1.0;
                    }
                    [g, rest @ ..] => {
                        if let Ok(n) = g.parse::<f32>() {
                            self.flex_grow = n;
                            self.flex_basis = Length::Px(0.0);
                        } else {
                            self.flex_basis = parse_length(g, fs);
                        }
                        if let Some(sh) = rest.first().and_then(|x| x.parse::<f32>().ok()) {
                            self.flex_shrink = sh;
                        }
                        if let Some(b) = rest.get(1) {
                            self.flex_basis = parse_length(b, fs);
                        }
                    }
                    _ => {}
                }
            }
            "justify-content" => {
                self.justify_content = match vl.as_str() {
                    "center" => JustifyContent::Center,
                    "flex-end" | "end" | "right" => JustifyContent::FlexEnd,
                    "space-between" | "space-around" | "space-evenly" => JustifyContent::SpaceBetween,
                    _ => JustifyContent::FlexStart,
                };
            }
            "align-items" => {
                self.align_items = match vl.as_str() {
                    "center" => AlignItems::Center,
                    "flex-start" | "start" => AlignItems::FlexStart,
                    "flex-end" | "end" => AlignItems::FlexEnd,
                    _ => AlignItems::Stretch,
                };
            }
            "gap" => {
                let p: Vec<&str> = v.split_whitespace().collect();
                self.row_gap = p.first().map(|x| parse_length_px(x, fs)).unwrap_or(0.0);
                self.column_gap = p.get(1).map(|x| parse_length_px(x, fs)).unwrap_or(self.row_gap);
                self.gap = self.column_gap;
            }
            "column-gap" => self.column_gap = parse_length_px(v, fs),
            "row-gap" => self.row_gap = parse_length_px(v, fs),
            "flex-grow" => {
                if let Ok(n) = v.parse::<f32>() {
                    self.flex_grow = n;
                }
            }
            "flex-shrink" => {
                if let Ok(n) = v.parse::<f32>() {
                    self.flex_shrink = n;
                }
            }
            "flex-basis" => self.flex_basis = parse_length(v, fs),
            "grid-template-columns" => self.grid_columns = parse_grid_tracks(v),
            "grid-template-rows" => self.grid_rows = parse_grid_tracks(v),
            _ => {}
        }
    }

    pub fn merge_over(&mut self, over: &ComputedStyle) {
        *self = over.clone();
    }
}

pub fn parse_color(v: &str) -> Option<u32> {
    let v = v.trim();
    let vl = v.to_ascii_lowercase();
    if vl == "transparent" || vl == "none" {
        return Some(0);
    }
    if let Some(c) = color_con_nombre(&vl) {
        return Some(c);
    }
    if let Some(c) = parse_color_hex_local(&vl) {
        return Some(c);
    }
    // `light-dark(claro, oscuro)`: el navegador va en claro.
    if let Some(inner) = vl.strip_prefix("light-dark(").and_then(|x| x.strip_suffix(')')) {
        let (claro, _) = split_coma_externa(inner);
        return parse_color(claro);
    }
    let (f, inner) = vl.split_once('(')?;
    let inner = inner.strip_suffix(')')?;
    // `rgb(1, 2, 3)`, `rgb(1 2 3 / 50%)`, `rgba(…)`, `hsl(…)`.
    let norm = inner.replace(['/', ','], " ");
    let p: Vec<&str> = norm.split_whitespace().collect();
    if p.len() < 3 {
        return None;
    }
    let alfa = p.get(3).map(|a| canal_alfa(a)).unwrap_or(1.0);
    if alfa < 0.15 {
        return Some(0);
    }
    let (r, g, b) = match f.trim() {
        "rgb" | "rgba" => (canal_rgb(p[0])?, canal_rgb(p[1])?, canal_rgb(p[2])?),
        "hsl" | "hsla" => {
            let h = p[0].trim_end_matches("deg").parse::<f32>().ok()?;
            let s = p[1].trim_end_matches('%').parse::<f32>().ok()? / 100.0;
            let l = p[2].trim_end_matches('%').parse::<f32>().ok()? / 100.0;
            hsl_a_rgb(h, s, l)
        }
        _ => return None,
    };
    // Sin fondo conocido, un color semitransparente se mezcla con blanco.
    let mezcla = |c: u32| -> u32 { (c as f32 * alfa + 255.0 * (1.0 - alfa)) as u32 };
    let (r, g, b) = if alfa < 0.99 {
        (mezcla(r), mezcla(g), mezcla(b))
    } else {
        (r, g, b)
    };
    Some(0xFF00_0000 | (r.min(255) << 16) | (g.min(255) << 8) | b.min(255))
}

/// Parte por la primera coma fuera de paréntesis.
fn split_coma_externa(s: &str) -> (&str, &str) {
    let mut d = 0i32;
    for (i, c) in s.char_indices() {
        match c {
            '(' => d += 1,
            ')' => d -= 1,
            ',' if d == 0 => return (s[..i].trim(), s[i + 1..].trim()),
            _ => {}
        }
    }
    (s.trim(), "")
}

fn canal_rgb(s: &str) -> Option<u32> {
    if let Some(p) = s.strip_suffix('%') {
        return p.parse::<f32>().ok().map(|x| (x * 2.55).clamp(0.0, 255.0) as u32);
    }
    s.parse::<f32>().ok().map(|x| x.clamp(0.0, 255.0) as u32)
}

fn canal_alfa(s: &str) -> f32 {
    if let Some(p) = s.strip_suffix('%') {
        return p.parse::<f32>().map(|x| x / 100.0).unwrap_or(1.0);
    }
    s.parse::<f32>().unwrap_or(1.0)
}

fn hsl_a_rgb(h: f32, s: f32, l: f32) -> (u32, u32, u32) {
    let h = ((h % 360.0) + 360.0) % 360.0 / 360.0;
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let f = |mut t: f32| {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        let v = if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        };
        (v * 255.0 + 0.5).clamp(0.0, 255.0) as u32
    };
    (f(h + 1.0 / 3.0), f(h), f(h - 1.0 / 3.0))
}

fn color_con_nombre(n: &str) -> Option<u32> {
    let rgb = match n {
        "black" => 0x000000,
        "white" => 0xffffff,
        "red" => 0xff0000,
        "green" => 0x008000,
        "lime" => 0x00ff00,
        "blue" => 0x0000ff,
        "navy" => 0x000080,
        "yellow" => 0xffff00,
        "orange" => 0xffa500,
        "purple" => 0x800080,
        "fuchsia" | "magenta" => 0xff00ff,
        "aqua" | "cyan" => 0x00ffff,
        "teal" => 0x008080,
        "maroon" => 0x800000,
        "olive" => 0x808000,
        "gray" | "grey" => 0x808080,
        "silver" => 0xc0c0c0,
        "darkgray" | "darkgrey" => 0xa9a9a9,
        "lightgray" | "lightgrey" => 0xd3d3d3,
        "gainsboro" => 0xdcdcdc,
        "whitesmoke" => 0xf5f5f5,
        "dimgray" | "dimgrey" => 0x696969,
        "darkred" => 0x8b0000,
        "darkblue" => 0x00008b,
        "darkgreen" => 0x006400,
        "steelblue" => 0x4682b4,
        "royalblue" => 0x4169e1,
        "dodgerblue" => 0x1e90ff,
        "skyblue" => 0x87ceeb,
        "lightblue" => 0xadd8e6,
        "pink" => 0xffc0cb,
        "brown" => 0xa52a2a,
        "gold" => 0xffd700,
        "beige" => 0xf5f5dc,
        "ivory" => 0xfffff0,
        "linen" => 0xfaf0e6,
        "crimson" => 0xdc143c,
        "tomato" => 0xff6347,
        "coral" => 0xff7f50,
        "salmon" => 0xfa8072,
        "indigo" => 0x4b0082,
        "violet" => 0xee82ee,
        "tan" => 0xd2b48c,
        "khaki" => 0xf0e68c,
        "slategray" | "slategrey" => 0x708090,
        "darkslategray" | "darkslategrey" => 0x2f4f4f,
        "lightyellow" => 0xffffe0,
        "aliceblue" => 0xf0f8ff,
        "ghostwhite" => 0xf8f8ff,
        "honeydew" => 0xf0fff0,
        "lavender" => 0xe6e6fa,
        "seagreen" => 0x2e8b57,
        "forestgreen" => 0x228b22,
        "darkorange" => 0xff8c00,
        "firebrick" => 0xb22222,
        "midnightblue" => 0x191970,
        "cornflowerblue" => 0x6495ed,
        "currentcolor" => return None,
        _ => return None,
    };
    Some(0xFF00_0000 | rgb)
}

fn split_ws_fuera_de_parentesis(v: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut d = 0i32;
    let mut start = None;
    for (i, c) in v.char_indices() {
        match c {
            '(' => d += 1,
            ')' => d -= 1,
            _ => {}
        }
        if c.is_whitespace() && d == 0 {
            if let Some(s) = start.take() {
                out.push(&v[s..i]);
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start {
        out.push(&v[s..]);
    }
    out
}

/// `border: 1px solid #ccc` → (ancho, color).
fn parse_border(v: &str, fs: f32) -> (f32, Option<u32>) {
    let vl = v.to_ascii_lowercase();
    if vl.trim() == "none" || vl.trim() == "0" {
        return (0.0, None);
    }
    let mut w = 1.0f32;
    let mut c = None;
    let mut estilo_visible = true;
    for tok in split_ws_fuera_de_parentesis(&vl) {
        match tok {
            "thin" => w = 1.0,
            "medium" => w = 3.0,
            "thick" => w = 5.0,
            "none" | "hidden" => estilo_visible = false,
            "solid" | "dashed" | "dotted" | "double" | "groove" | "ridge" | "inset" | "outset" => {}
            t if t.starts_with(|ch: char| ch.is_ascii_digit() || ch == '.') => w = parse_length_px(t, fs),
            t => {
                if let Some(col) = parse_color(t) {
                    c = Some(col);
                }
            }
        }
    }
    if !estilo_visible {
        return (0.0, c);
    }
    (w.min(16.0), c)
}

fn apply_pair(a: &mut f32, b: &mut f32, v: &str, fs: f32) {
    let p: Vec<&str> = v.split_whitespace().collect();
    if let Some(x) = p.first() {
        *a = parse_length_px(x, fs);
        *b = p.get(1).map(|y| parse_length_px(y, fs)).unwrap_or(*a);
    }
}

/// `font-size`: px, pt, em, rem, %, y las palabras clave.
fn parse_font_size(v: &str, parent: f32) -> Option<f32> {
    let v = v.trim();
    let kw = match v {
        "xx-small" => Some(9.0),
        "x-small" => Some(10.0),
        "small" => Some(13.0),
        "medium" => Some(16.0),
        "large" => Some(18.0),
        "x-large" => Some(24.0),
        "xx-large" => Some(32.0),
        "smaller" => Some(parent * 0.83),
        "larger" => Some(parent * 1.2),
        _ => None,
    };
    if kw.is_some() {
        return kw;
    }
    if let Some(n) = v.strip_suffix('%') {
        return n.parse::<f32>().ok().map(|x| parent * x / 100.0);
    }
    if let Some(n) = v.strip_suffix("rem") {
        return n.parse::<f32>().ok().map(|x| x * 16.0);
    }
    if let Some(n) = v.strip_suffix("em") {
        return n.parse::<f32>().ok().map(|x| x * parent);
    }
    match parse_length(v, parent) {
        Length::Px(n) => Some(n),
        _ => None,
    }
}

pub fn parse_length(v: &str, font_size: f32) -> Length {
    let v = v.trim();
    if v.eq_ignore_ascii_case("auto") {
        return Length::Auto;
    }
    if let Some(n) = v.strip_suffix("px").and_then(|x| x.parse().ok()) {
        return Length::Px(n);
    }
    if let Some(n) = v.strip_suffix('%').and_then(|x| x.parse().ok()) {
        return Length::Percent(n);
    }
    if let Some(n) = v.strip_suffix("rem").and_then(|x| x.parse::<f32>().ok()) {
        return Length::Px(16.0 * n);
    }
    if let Some(n) = v.strip_suffix("em").and_then(|x| x.parse::<f32>().ok()) {
        return Length::Px(font_size * n);
    }
    if let Some(n) = v.strip_suffix("pt").and_then(|x| x.parse::<f32>().ok()) {
        return Length::Px(n * 4.0 / 3.0);
    }
    if let Some(n) = v.strip_suffix("ch").and_then(|x| x.parse::<f32>().ok()) {
        return Length::Px(n * font_size * 0.55);
    }
    // vw/vh: sin el viewport aquí; se aproximan con 1280×800.
    if let Some(n) = v.strip_suffix("vw").and_then(|x| x.parse::<f32>().ok()) {
        return Length::Percent(n);
    }
    if let Some(n) = v.strip_suffix("vh").and_then(|x| x.parse::<f32>().ok()) {
        return Length::Px(n * 8.0);
    }
    if v == "0" {
        return Length::Px(0.0);
    }
    if let Some(inner) = v.strip_prefix("calc(").and_then(|x| x.strip_suffix(')')) {
        // calc() sencillo: nos quedamos con el primer término con unidad.
        if let Some(t) = inner.split_whitespace().next() {
            return parse_length(t, font_size);
        }
    }
    if let Some(inner) = v
        .strip_prefix("min(")
        .or_else(|| v.strip_prefix("max("))
        .or_else(|| v.strip_prefix("clamp("))
        .and_then(|x| x.strip_suffix(')'))
    {
        // min(100%, 800px) es el caso típico: se toma el valor fijo.
        let partes: Vec<&str> = inner.split(',').map(str::trim).collect();
        for p in &partes {
            if let Length::Px(n) = parse_length(p, font_size) {
                return Length::Px(n);
            }
        }
        if let Some(p) = partes.first() {
            return parse_length(p, font_size);
        }
    }
    Length::Auto
}

pub fn parse_length_px(v: &str, font_size: f32) -> f32 {
    match parse_length(v, font_size) {
        Length::Px(n) => n,
        Length::Percent(p) => p,
        Length::Auto => 0.0,
    }
}

pub fn resolve_length(len: Length, containing: f32, _font_size: f32) -> f32 {
    match len {
        Length::Auto => 0.0,
        Length::Px(n) => n,
        Length::Percent(p) => containing * p / 100.0,
    }
    .max(0.0)
}

pub fn resolve_length_opt(len: Length, containing: f32, _font_size: f32) -> Option<f32> {
    match len {
        Length::Auto => None,
        Length::Px(n) => Some(n),
        Length::Percent(p) => Some(containing * p / 100.0),
    }
}

fn apply_shorthand_edges(edges: &mut Edges, v: &str, font_size: f32) {
    let parts: alloc::vec::Vec<_> = v.split_whitespace().collect();
    let px = |s: &str| parse_length_px(s, font_size);
    match parts.len() {
        1 => {
            let n = px(parts[0]);
            edges.top = n;
            edges.right = n;
            edges.bottom = n;
            edges.left = n;
        }
        2 => {
            edges.top = px(parts[0]);
            edges.bottom = px(parts[0]);
            edges.left = px(parts[1]);
            edges.right = px(parts[1]);
        }
        3 => {
            edges.top = px(parts[0]);
            edges.left = px(parts[1]);
            edges.right = px(parts[1]);
            edges.bottom = px(parts[2]);
        }
        4 => {
            edges.top = px(parts[0]);
            edges.right = px(parts[1]);
            edges.bottom = px(parts[2]);
            edges.left = px(parts[3]);
        }
        _ => {}
    }
}

fn parse_grid_tracks(v: &str) -> GridTrack {
    let mut tracks = alloc::vec::Vec::new();
    let v = v.trim();
    if let Some(inner) = v.strip_prefix("repeat(") {
        if let Some((n_s, rest)) = inner.split_once(',') {
            if let Some(count_s) = n_s.trim().strip_suffix(')') {
                if let Ok(count) = count_s.trim().parse::<usize>() {
                    let part = rest.trim().trim_end_matches(')');
                    let sz = parse_one_track(part);
                    for _ in 0..count.min(32) {
                        tracks.push(sz);
                    }
                    return GridTrack { tracks };
                }
            }
        }
    }
    for part in v.split_whitespace() {
        tracks.push(parse_one_track(part));
    }
    GridTrack { tracks }
}

fn parse_color_hex_local(v: &str) -> Option<u32> {
    let v = v.trim();
    if let Some(hex) = v.strip_prefix('#') {
        if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        if hex.len() == 8 {
            let n = u32::from_str_radix(&hex[..6], 16).ok()?;
            let a = u32::from_str_radix(&hex[6..], 16).ok()?;
            if a < 0x26 {
                return Some(0);
            }
            return Some(0xFF00_0000 | n);
        }
        if hex.len() == 4 {
            return parse_color_hex_local(&alloc::format!("#{}", &hex[..3]));
        }
        if hex.len() == 6 {
            let n = u32::from_str_radix(hex, 16).ok()?;
            return Some(0xFF00_0000 | n);
        }
        if hex.len() == 3 {
            let r = u32::from_str_radix(&hex[0..1], 16).ok()?;
            let g = u32::from_str_radix(&hex[1..2], 16).ok()?;
            let b = u32::from_str_radix(&hex[2..3], 16).ok()?;
            return Some(0xFF00_0000 | (r * 17 << 16) | (g * 17 << 8) | (b * 17));
        }
    }
    None
}

fn parse_one_track(part: &str) -> GridTrackSize {
    if let Some(n) = part.strip_suffix("fr").and_then(|x| x.parse().ok()) {
        GridTrackSize::Fr(n)
    } else if let Some(n) = part.strip_suffix("px").and_then(|x| x.parse().ok()) {
        GridTrackSize::Px(n)
    } else if let Some(n) = part.strip_suffix('%').and_then(|x| x.parse().ok()) {
        GridTrackSize::Percent(n)
    } else {
        GridTrackSize::Fr(1.0)
    }
}
