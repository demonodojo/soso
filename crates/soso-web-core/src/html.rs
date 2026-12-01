//! Tokenizador HTML tolerante y reflow a texto plano.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use crate::box_tree::{BoxChild, BoxDocument, BoxNode};
use crate::css::{apply_stylesheet, parse_stylesheet, parse_stylesheet_full, CssRule, Stylesheet};
use crate::decode::decode_entities;

pub const TEXT_ALIGN_LEFT: u8 = 0;
pub const TEXT_ALIGN_CENTER: u8 = 1;
pub const TEXT_ALIGN_RIGHT: u8 = 2;

/// Fondo y texto por defecto: los de cualquier navegador. Las páginas reales se
/// diseñan sobre blanco; con el fondo oscuro de antes, un `color: #333` era ilegible.
pub const DEFAULT_PAGE_BG: u32 = 0xFF_FF_FF_FF;
pub const DEFAULT_TEXT_COLOR: u32 = 0xFF_20_21_24;

/// Enlace numerado para navegación por teclado.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub idx: usize,
    pub text: String,
    pub href: String,
}

/// Resultado del reflow de una página.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReflowOutput {
    pub text: String,
    pub links: Vec<Link>,
}

/// Estilo mínimo para layout gráfico (px / ARGB).
#[derive(Clone, Debug, PartialEq)]
pub struct GfxStyle {
    pub font_size: f32,
    pub color: u32,
    pub margin_top: f32,
    pub margin_bottom: f32,
    pub background_color: u32,
    pub padding: f32,
    pub text_align: u8,
    pub bold: bool,
}

impl Default for GfxStyle {
    fn default() -> Self {
        Self {
            font_size: 16.0,
            color: DEFAULT_TEXT_COLOR,
            margin_top: 0.0,
            margin_bottom: 4.0,
            background_color: 0,
            padding: 0.0,
            text_align: TEXT_ALIGN_LEFT,
            bold: false,
        }
    }
}

impl GfxStyle {
    pub fn for_tag(tag: &str) -> Self {
        tag_default_style(tag)
    }

    pub fn parse_inline(s: &str) -> Self {
        let mut st = Self::default();
        for part in s.split(';') {
            let Some((k, v)) = part.split_once(':') else {
                continue;
            };
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            match k.as_str() {
                "font-size" => {
                    if let Some(n) = v.strip_suffix("px").and_then(|x| x.parse().ok()) {
                        st.font_size = n;
                    }
                }
                "color" => {
                    if let Some(c) = parse_color_hex(v) {
                        st.color = c;
                    }
                }
                "margin-top" => {
                    if let Some(n) = v.strip_suffix("px").and_then(|x| x.parse().ok()) {
                        st.margin_top = n;
                    }
                }
                "margin-bottom" => {
                    if let Some(n) = v.strip_suffix("px").and_then(|x| x.parse().ok()) {
                        st.margin_bottom = n;
                    }
                }
                "background-color" => {
                    if let Some(c) = parse_color_hex(v) {
                        st.background_color = c;
                    }
                }
                "padding" => {
                    if let Some(n) = v.strip_suffix("px").and_then(|x| x.parse().ok()) {
                        st.padding = n;
                    }
                }
                "text-align" => {
                    if v.eq_ignore_ascii_case("center") {
                        st.text_align = TEXT_ALIGN_CENTER;
                    }
                }
                "font-weight" => {
                    if v.eq_ignore_ascii_case("bold") || v == "700" {
                        st.bold = true;
                    }
                }
                _ => {}
            }
        }
        st
    }
}

fn tag_default_style(tag: &str) -> GfxStyle {
        let mut st = GfxStyle::default();
        match tag {
            "h1" => {
                st.font_size = 28.0;
                st.margin_top = 12.0;
                st.margin_bottom = 8.0;
            }
            "h2" => {
                st.font_size = 24.0;
                st.margin_top = 10.0;
                st.margin_bottom = 6.0;
            }
            "h3" => {
                st.font_size = 20.0;
                st.margin_top = 8.0;
                st.margin_bottom = 4.0;
            }
            "pre" => {
                st.font_size = 14.0;
            }
            "li" => {
                st.margin_bottom = 2.0;
            }
            _ => {}
        }
        st
}

fn parse_color_hex(v: &str) -> Option<u32> {
    let v = v.trim();
    if let Some(hex) = v.strip_prefix('#') {
        let n = u32::from_str_radix(hex, 16).ok()?;
        if hex.len() == 6 {
            return Some(0xFF00_0000 | n);
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GfxInline {
    Text(String),
    Link { idx: usize },
    Image { idx: usize },
    FormInput {
        form_idx: usize,
        field_idx: usize,
    },
    FormSubmit {
        form_idx: usize,
        label: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct GfxImage {
    pub idx: usize,
    pub src: String,
    pub alt: String,
    pub width: u32,
    pub height: u32,
    /// Enlace que la contiene (`<a><img></a>`): la imagen es clicable.
    pub link: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GfxFormField {
    pub form_idx: usize,
    pub field_idx: usize,
    pub name: String,
    pub password: bool,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GfxForm {
    pub idx: usize,
    pub action: String,
    pub method: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GfxBlock {
    pub tag: String,
    pub class: String,
    pub id: String,
    pub style: GfxStyle,
    pub inlines: Vec<GfxInline>,
}

/// Árbol plano de bloques para el modo gráfico (sin reflow de consola).
#[derive(Clone, Debug)]
pub struct GfxDocument {
    pub page_title: Option<String>,
    pub page_background: u32,
    pub blocks: Vec<GfxBlock>,
    pub boxes: BoxDocument,
    pub stylesheet: Stylesheet,
    pub links: Vec<Link>,
    pub images: Vec<GfxImage>,
    pub forms: Vec<GfxForm>,
    pub form_fields: Vec<GfxFormField>,
    /// URLs absolutas de los `<link rel="stylesheet">`, en orden de aparición.
    pub stylesheet_urls: Vec<String>,
}

/// Máximo de hojas de estilo externas que se cargan por página.
pub const MAX_EXTERNAL_CSS: usize = 8;

/// Completa el tamaño de las `<img>` sin `width`/`height` con el de la imagen
/// ya decodificada (`tam(idx)` = ancho, alto), conservando la proporción si
/// sólo traen uno. Sin esto toda imagen sin atributos salía de 64×64.
pub fn fijar_tamano_imagenes(doc: &mut GfxDocument, tam: &dyn Fn(usize) -> Option<(u32, u32)>) {
    let ajustar = |img: &mut GfxImage| {
        let Some((w, h)) = tam(img.idx).filter(|&(w, h)| w > 0 && h > 0) else {
            return;
        };
        match (img.width, img.height) {
            (0, 0) => (img.width, img.height) = (w, h),
            (0, ah) => img.width = ((ah as u64 * w as u64) / h as u64).max(1) as u32,
            (aw, 0) => img.height = ((aw as u64 * h as u64) / w as u64).max(1) as u32,
            _ => {}
        }
    };
    doc.images.iter_mut().for_each(ajustar);
    doc.boxes.images.iter_mut().for_each(ajustar);
}

/// Tope de nodos de elementos en línea (páginas enormes o maliciosas).
const MAX_BOX_NODES: usize = 20_000;

/// Atributos que pueden usar los selectores (`[type=text]`, `[lang|=es]`…).
/// `style` no: ya va en `inline_css`.
fn attrs_para_css(attrs: &[(String, String)]) -> Vec<(String, String)> {
    attrs
        .iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("style"))
        .take(16)
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect()
}

const GFX_SKIP_TAGS: &[&str] = &["script", "head", "noscript", "template"];

/// Parsea HTML en bloques con enlaces resueltos para layout en píxeles.
///
/// Sólo usa las hojas de estilo internas; para cargar también las de
/// `<link rel="stylesheet">` usa [`parse_gfx_document_con_css`].
pub fn parse_gfx_document(html: &str, base_url: &str) -> GfxDocument {
    parse_gfx_document_con_css(html, base_url, &mut |_| None)
}

/// Como [`parse_gfx_document`], pidiendo a `cargar_css` el texto de cada hoja
/// externa (URL absoluta). Todas las hojas se suman en orden de documento: antes
/// cada `<style>` sustituía al anterior y sólo valía el último.
pub fn parse_gfx_document_con_css(
    html: &str,
    base_url: &str,
    cargar_css: &mut dyn FnMut(&str) -> Option<String>,
) -> GfxDocument {
    let tokens = tokenize(html);
    let mut ctx = GfxCtx::new(base_url);
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Token::Text(t) => ctx.push_text(t),
            Token::TagOpen { name, attrs, self_closing } => {
                let tag = name.to_ascii_lowercase();
                if tag == "link" {
                    ctx.handle_link(attrs, cargar_css);
                } else if tag == "style" {
                    ctx.in_style = true;
                    ctx.style_buf.clear();
                } else if tag == "title" {
                    ctx.in_title = true;
                    ctx.title_buf.clear();
                } else if tag == "head" {
                    ctx.skip_depth += 1;
                    ctx.in_head = true;
                } else if GFX_SKIP_TAGS.contains(&tag.as_str()) {
                    ctx.skip_depth += 1;
                } else if tag == "body" && ctx.in_head {
                    // `<body>` sin `</head>`: el head acaba aquí.
                    ctx.skip_depth = ctx.skip_depth.saturating_sub(1);
                    ctx.in_head = false;
                    ctx.open_block(&tag, attrs);
                } else if tag == "br" || *self_closing && tag == "br" {
                    ctx.push_inline_text("\n");
                } else if tag == "a" {
                    ctx.in_anchor = true;
                    ctx.anchor_href = attr_value(attrs, "href");
                    ctx.anchor_text.clear();
                    ctx.anchor_ws = ctx.ws_tras_ultimo;
                    ctx.anchor_img = false;
                } else if tag == "form" {
                    ctx.open_form(attrs);
                } else if tag == "input" || *self_closing && tag == "input" {
                    ctx.handle_input(attrs);
                } else if tag == "textarea" {
                    ctx.in_textarea = true;
                    ctx.textarea_name = attr_value(attrs, "name").unwrap_or_default();
                    ctx.textarea_value.clear();
                } else if tag == "button" {
                    ctx.handle_button(attrs, "");
                } else if tag == "img" || *self_closing && tag == "img" {
                    ctx.handle_img(attrs);
                } else if crate::computed::es_etiqueta_en_linea(&tag) && !*self_closing {
                    ctx.open_inline(&tag, attrs);
                } else if tag == "hr" {
                    // Elemento vacío: con o sin `/>` no debe quedar abierto.
                    ctx.open_block("hr", attrs);
                    ctx.close_block("hr");
                } else if BLOCK_TAGS.contains(&tag.as_str()) || heading_tag(&tag) || tag == "body" {
                    ctx.open_block(&tag, attrs);
                    if tag == "pre" {
                        ctx.pre_depth += 1;
                    }
                    if tag == "li" {
                        ctx.push_inline_text("• ");
                    }
                }
            }
            Token::TagClose { name } => {
                let tag = name.to_ascii_lowercase();
                if tag == "head" && ctx.in_head {
                    ctx.skip_depth = ctx.skip_depth.saturating_sub(1);
                    ctx.in_head = false;
                } else if GFX_SKIP_TAGS.contains(&tag.as_str()) && ctx.skip_depth > 0 {
                    ctx.skip_depth -= 1;
                } else if tag == "style" {
                    ctx.in_style = false;
                    let css = core::mem::take(&mut ctx.style_buf);
                    ctx.add_css(&css);
                } else if tag == "title" {
                    ctx.in_title = false;
                    let t = ctx.title_buf.trim().to_string();
                    if !t.is_empty() {
                        ctx.page_title = Some(t);
                    }
                    ctx.title_buf.clear();
                } else if tag == "form" {
                    ctx.current_form = None;
                } else if tag == "textarea" {
                    ctx.finish_textarea();
                } else if tag == "a" {
                    ctx.close_anchor();
                } else if crate::computed::es_etiqueta_en_linea(&tag) {
                    ctx.close_inline(&tag);
                } else if BLOCK_TAGS.contains(&tag.as_str()) || heading_tag(&tag) || tag == "body" {
                    if tag == "pre" {
                        ctx.pre_depth = ctx.pre_depth.saturating_sub(1);
                    }
                    ctx.close_block(&tag);
                }
            }
            Token::Comment => {}
        }
        i += 1;
    }
    ctx.finish()
}

fn heading_tag(tag: &str) -> bool {
    matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

struct GfxCtx<'a> {
    base_url: &'a str,
    blocks: Vec<GfxBlock>,
    links: Vec<Link>,
    images: Vec<GfxImage>,
    forms: Vec<GfxForm>,
    form_fields: Vec<GfxFormField>,
    css_rules: Vec<CssRule>,
    full_sheet: Stylesheet,
    box_nodes: Vec<BoxNode>,
    box_stack: Vec<usize>,
    skip_depth: usize,
    /// Hubo espacio en blanco tras el último texto (o antes del siguiente): sin
    /// él, «<b>x</b>.» no debe dar «x .».
    ws_tras_ultimo: bool,
    /// Había espacio antes del `<a>` abierto.
    anchor_ws: bool,
    /// El `<a>` abierto contiene una imagen.
    anchor_img: bool,
    /// Se acaba de abrir un elemento en línea y aún no tiene texto.
    inline_recien_abierto: bool,
    /// Lo siguiente que entre en `push_inline_text` se pega sin espacio.
    pegar: bool,
    in_head: bool,
    pre_depth: usize,
    stylesheet_urls: Vec<String>,
    in_style: bool,
    style_buf: String,
    in_title: bool,
    title_buf: String,
    page_title: Option<String>,
    page_background: u32,
    current: Option<GfxBlock>,
    in_anchor: bool,
    anchor_href: Option<String>,
    anchor_text: String,
    current_form: Option<usize>,
    in_textarea: bool,
    textarea_name: String,
    textarea_value: String,
}

impl<'a> GfxCtx<'a> {
    fn new(base_url: &'a str) -> Self {
        // Raíz = `<html>`; el `<body>` real cuelga de ella (ver `finish`).
        let body = BoxNode {
            tag: String::from("html"),
            class: String::new(),
            id: String::new(),
            inline_css: String::new(),
            attrs: Vec::new(),
            style: crate::computed::ComputedStyle::default(),
            children: Vec::new(),
        };
        let mut box_nodes = Vec::new();
        box_nodes.push(body);
        Self {
            base_url,
            blocks: Vec::new(),
            links: Vec::new(),
            images: Vec::new(),
            forms: Vec::new(),
            form_fields: Vec::new(),
            css_rules: Vec::new(),
            full_sheet: Stylesheet::default(),
            box_nodes,
            box_stack: vec![0],
            skip_depth: 0,
            ws_tras_ultimo: false,
            anchor_ws: true,
            anchor_img: false,
            inline_recien_abierto: false,
            pegar: false,
            in_head: false,
            pre_depth: 0,
            stylesheet_urls: Vec::new(),
            in_style: false,
            style_buf: String::new(),
            in_title: false,
            title_buf: String::new(),
            page_title: None,
            page_background: DEFAULT_PAGE_BG,
            current: None,
            in_anchor: false,
            anchor_href: None,
            anchor_text: String::new(),
            current_form: None,
            in_textarea: false,
            textarea_name: String::new(),
            textarea_value: String::new(),
        }
    }

    fn add_css(&mut self, css: &str) {
        let sheet = parse_stylesheet_full(css);
        self.full_sheet.rules.extend(sheet.rules);
        self.css_rules.extend(parse_stylesheet(css));
    }

    fn handle_link(
        &mut self,
        attrs: &[(String, String)],
        cargar_css: &mut dyn FnMut(&str) -> Option<String>,
    ) {
        let rel = attr_value(attrs, "rel").unwrap_or_default().to_ascii_lowercase();
        if !rel.split_whitespace().any(|r| r == "stylesheet") || rel.contains("alternate") {
            return;
        }
        if let Some(media) = attr_value(attrs, "media") {
            let m = media.to_ascii_lowercase();
            if m.contains("print") && !m.contains("screen") && !m.contains("all") {
                return;
            }
        }
        let Some(href) = attr_value(attrs, "href").filter(|h| !h.trim().is_empty()) else {
            return;
        };
        if self.stylesheet_urls.len() >= MAX_EXTERNAL_CSS {
            return;
        }
        let url = resolve_url(self.base_url, &href);
        self.stylesheet_urls.push(url.clone());
        if let Some(css) = cargar_css(&url) {
            self.add_css(&css);
        }
    }

    fn push_text(&mut self, raw: &str) {
        if self.in_style {
            self.style_buf.push_str(raw);
            return;
        }
        if self.in_textarea {
            self.textarea_value.push_str(&decode_entities(raw));
            return;
        }
        if self.in_title {
            let t = collapse_ws(&decode_entities(raw));
            if !t.is_empty() {
                self.title_buf.push_str(&t);
                self.title_buf.push(' ');
            }
            return;
        }
        if self.skip_depth > 0 {
            return;
        }
        let text = decode_entities(raw);
        if self.pre_depth > 0 && !self.in_anchor {
            // `<pre>`: se conservan los saltos; cada línea va como texto aparte.
            let mut first = true;
            for line in text.trim_matches('\n').split('\n') {
                if !first {
                    self.push_inline_text("\n");
                }
                first = false;
                let l = line.replace('\t', "    ");
                if !l.trim().is_empty() {
                    self.push_inline_text(&l);
                }
            }
            return;
        }
        let collapsed = collapse_ws(&text);
        let hubo_ws = self.ws_tras_ultimo || text.starts_with(es_espacio);
        if collapsed.is_empty() {
            self.ws_tras_ultimo = hubo_ws || !text.is_empty();
            return;
        }
        self.ws_tras_ultimo = text.ends_with(es_espacio);
        if self.in_anchor {
            if hubo_ws && !self.anchor_text.is_empty() {
                self.anchor_text.push(' ');
            }
            self.anchor_text.push_str(&collapsed);
            return;
        }
        self.pegar = !hubo_ws;
        self.push_inline_text(&collapsed);
        self.pegar = false;
    }

    fn push_inline_text(&mut self, text: &str) {
        self.ensure_flow_block();
        let Some(block) = self.current.as_mut() else {
            return;
        };
        if let Some(GfxInline::Text(last)) = block.inlines.last_mut() {
            if text == "\n" {
                last.push('\n');
            } else {
                if !self.pegar && !last.ends_with('\n') && !last.is_empty() {
                    last.push(' ');
                }
                last.push_str(text);
            }
        } else {
            block.inlines.push(GfxInline::Text(text.to_string()));
        }
        self.box_push_text(text);
    }

    fn box_push_text(&mut self, text: &str) {
        let Some(&idx) = self.box_stack.last() else {
            return;
        };
        let pegar = self.pegar;
        let node = &mut self.box_nodes[idx];
        if let Some(BoxChild::Text(last)) = node.children.last_mut() {
            if !pegar && text != "\n" && !last.ends_with('\n') && !last.is_empty() {
                last.push(' ');
            }
            last.push_str(text);
            return;
        }
        // Tras un enlace o una imagen, el espacio del original va delante para
        // que el layout sepa si separar. Un `<br>` también corta la línea. Lo
        // mismo con el primer texto de un elemento en línea («Hola <b>x</b>»).
        let recien = core::mem::take(&mut self.inline_recien_abierto);
        let mut t = String::new();
        if !pegar && text != "\n" && (!node.children.is_empty() || recien) {
            t.push(' ');
        }
        t.push_str(text);
        node.children.push(BoxChild::Text(t));
    }

    fn ensure_flow_block(&mut self) {
        if self.current.is_none() {
            self.current = Some(GfxBlock {
                tag: String::from("p"),
                class: String::new(),
                id: String::new(),
                style: styled_tag(self, "p", "", ""),
                inlines: Vec::new(),
            });
        }
    }

    /// Etiqueta del bloque abierto más interno (sin contar la raíz).
    fn top_tag(&self) -> Option<&str> {
        if self.box_stack.len() <= 1 {
            return None;
        }
        self.box_stack
            .last()
            .map(|&i| self.box_nodes[i].tag.as_str())
    }

    /// Cierres implícitos de HTML: un bloque cierra el `<p>` abierto, un `<li>`
    /// cierra el `<li>` hermano, etc. Sin esto el árbol se iba anidando.
    fn cierres_implicitos(&mut self, tag: &str) {
        if self.top_tag() == Some("p") && tag != "body" {
            self.close_block("p");
        }
        let hermanos: &[&str] = match tag {
            "li" => &["li"],
            "dt" | "dd" => &["dt", "dd"],
            "tr" => &["tr", "td", "th"],
            "td" | "th" => &["td", "th"],
            _ => &[],
        };
        let limite: &[&str] = match tag {
            "li" => &["ul", "ol"],
            "dt" | "dd" => &["dl"],
            "tr" | "td" | "th" => &["table"],
            _ => &[],
        };
        while let Some(top) = self.top_tag() {
            if limite.contains(&top) || !hermanos.contains(&top) {
                break;
            }
            let t = top.to_string();
            self.close_block(&t);
            if tag != "tr" {
                break;
            }
        }
    }

    fn open_block(&mut self, tag: &str, attrs: &[(String, String)]) {
        if self.skip_depth > 0 {
            return;
        }
        self.cierres_implicitos(tag);
        self.flush_current();
        let class = attr_value(attrs, "class").unwrap_or_default();
        let id = attr_value(attrs, "id").unwrap_or_default();
        let mut style = styled_tag(self, tag, &class, &id);
        if let Some(s) = attr_value(attrs, "style") {
            style = merge_gfx_style(style, &GfxStyle::parse_inline(&s));
        }
        self.current = Some(GfxBlock {
            tag: tag.to_string(),
            class: class.clone(),
            id: id.clone(),
            style,
            inlines: Vec::new(),
        });
        let inline_css = attr_value(attrs, "style").unwrap_or_default();
        let idx = self.box_nodes.len();
        self.box_nodes.push(BoxNode {
            tag: tag.to_string(),
            class,
            id,
            inline_css,
            attrs: attrs_para_css(attrs),
            style: crate::computed::ComputedStyle::default(),
            children: Vec::new(),
        });
        if let Some(&parent) = self.box_stack.last() {
            self.box_nodes[parent]
                .children
                .push(BoxChild::Element(idx));
        }
        self.box_stack.push(idx);
    }

    /// Elemento en línea (`<b>`, `<span class=…>`): nodo propio en el árbol de
    /// cajas para que su estilo (negrita, color, CSS) llegue a su texto. No corta
    /// el bloque del modo texto.
    fn open_inline(&mut self, tag: &str, attrs: &[(String, String)]) {
        if self.skip_depth > 0 || self.box_stack.is_empty() || self.box_nodes.len() >= MAX_BOX_NODES {
            return;
        }
        let class = attr_value(attrs, "class").unwrap_or_default();
        let id = attr_value(attrs, "id").unwrap_or_default();
        let mut inline_css = attr_value(attrs, "style").unwrap_or_default();
        // `<font color=…>` de las páginas viejas.
        if tag == "font" {
            if let Some(c) = attr_value(attrs, "color") {
                inline_css = format!("color: {c}; {inline_css}");
            }
        }
        let idx = self.box_nodes.len();
        self.box_nodes.push(BoxNode {
            tag: tag.to_string(),
            class,
            id,
            inline_css,
            attrs: attrs_para_css(attrs),
            style: crate::computed::ComputedStyle::default(),
            children: Vec::new(),
        });
        if let Some(&parent) = self.box_stack.last() {
            self.box_nodes[parent].children.push(BoxChild::Element(idx));
        }
        self.box_stack.push(idx);
        // El primer texto de dentro decide si hay espacio delante (`box_push_text`).
        self.inline_recien_abierto = true;
    }

    /// Cierra el elemento en línea más cercano con esa etiqueta, sin cruzar un
    /// bloque: un `</b>` huérfano no puede cerrar el `<p>` que lo contiene.
    fn close_inline(&mut self, tag: &str) {
        if self.skip_depth > 0 {
            return;
        }
        let mut pos = None;
        for (k, &i) in self.box_stack.iter().enumerate().rev() {
            let t = self.box_nodes[i].tag.as_str();
            if t == tag {
                pos = Some(k);
                break;
            }
            if !crate::computed::es_etiqueta_en_linea(t) {
                break;
            }
        }
        if let Some(p) = pos {
            if p > 0 {
                self.box_stack.truncate(p);
            }
        }
    }

    fn open_form(&mut self, attrs: &[(String, String)]) {
        if self.skip_depth > 0 {
            return;
        }
        let action = attr_value(attrs, "action").unwrap_or_default();
        let method = attr_value(attrs, "method")
            .unwrap_or_else(|| String::from("get"))
            .to_ascii_lowercase();
        let idx = self.forms.len() + 1;
        let action = if action.is_empty() {
            self.base_url.to_string()
        } else {
            resolve_url(self.base_url, &action)
        };
        self.forms.push(GfxForm {
            idx,
            action,
            method,
        });
        self.current_form = Some(idx);
    }

    fn handle_input(&mut self, attrs: &[(String, String)]) {
        if self.skip_depth > 0 {
            return;
        }
        let form_idx = self.current_form.unwrap_or(1);
        let typ = attr_value(attrs, "type")
            .unwrap_or_else(|| String::from("text"))
            .to_ascii_lowercase();
        if typ == "submit" {
            let label = attr_value(attrs, "value").unwrap_or_else(|| String::from("Enviar"));
            self.ensure_flow_block();
            if let Some(block) = self.current.as_mut() {
                block.inlines.push(GfxInline::FormSubmit {
                    form_idx,
                    label: label.clone(),
                });
            }
            if let Some(&bi) = self.box_stack.last() {
                self.box_nodes[bi].children.push(BoxChild::FormSubmit {
                    form_idx,
                    label,
                });
            }
            return;
        }
        if typ != "text" && typ != "password" {
            return;
        }
        let name = attr_value(attrs, "name").unwrap_or_default();
        let value = attr_value(attrs, "value").unwrap_or_default();
        let field_idx = self.form_fields.len() + 1;
        self.form_fields.push(GfxFormField {
            form_idx,
            field_idx,
            name,
            password: typ == "password",
            value,
        });
        self.ensure_flow_block();
        if let Some(block) = self.current.as_mut() {
            block.inlines.push(GfxInline::FormInput {
                form_idx,
                field_idx,
            });
        }
        if let Some(&bi) = self.box_stack.last() {
            self.box_nodes[bi].children.push(BoxChild::FormInput {
                form_idx,
                field_idx,
            });
        }
    }

    fn handle_button(&mut self, attrs: &[(String, String)], inner: &str) {
        if self.skip_depth > 0 {
            return;
        }
        let form_idx = self.current_form.unwrap_or(1);
        let label = if inner.trim().is_empty() {
            attr_value(attrs, "value").unwrap_or_else(|| String::from("OK"))
        } else {
            inner.trim().to_string()
        };
        self.ensure_flow_block();
        if let Some(block) = self.current.as_mut() {
            block.inlines.push(GfxInline::FormSubmit {
                form_idx,
                label: label.clone(),
            });
        }
        if let Some(&bi) = self.box_stack.last() {
            self.box_nodes[bi].children.push(BoxChild::FormSubmit {
                form_idx,
                label,
            });
        }
    }

    fn finish_textarea(&mut self) {
        if self.skip_depth > 0 {
            self.in_textarea = false;
            return;
        }
        let form_idx = self.current_form.unwrap_or(1);
        let field_idx = self.form_fields.len() + 1;
        self.form_fields.push(GfxFormField {
            form_idx,
            field_idx,
            name: self.textarea_name.clone(),
            password: false,
            value: self.textarea_value.trim().to_string(),
        });
        self.ensure_flow_block();
        if let Some(block) = self.current.as_mut() {
            block.inlines.push(GfxInline::FormInput {
                form_idx,
                field_idx,
            });
        }
        if let Some(&bi) = self.box_stack.last() {
            self.box_nodes[bi].children.push(BoxChild::FormInput {
                form_idx,
                field_idx,
            });
        }
        self.in_textarea = false;
        self.textarea_value.clear();
    }

    fn handle_img(&mut self, attrs: &[(String, String)]) {
        if self.skip_depth > 0 {
            return;
        }
        let src = attr_value(attrs, "src").unwrap_or_default();
        if src.is_empty() {
            return;
        }
        let alt = attr_value(attrs, "alt").unwrap_or_default();
        let width = attr_value(attrs, "width")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let height = attr_value(attrs, "height")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let idx = self.images.len() + 1;
        self.images.push(GfxImage {
            idx,
            src: resolve_url(self.base_url, &src),
            alt,
            width,
            height,
            link: self.in_anchor.then(|| self.links.len() + 1),
        });
        if self.in_anchor {
            self.anchor_img = true;
        }
        self.ensure_flow_block();
        if let Some(block) = self.current.as_mut() {
            block.inlines.push(GfxInline::Image { idx });
        }
        if let Some(&bi) = self.box_stack.last() {
            self.box_nodes[bi].children.push(BoxChild::Image { idx });
        }
    }

    fn close_block(&mut self, tag: &str) {
        if self.skip_depth > 0 {
            return;
        }
        if tag == "body" {
            if let Some(b) = &self.current {
                if b.style.background_color != 0 {
                    self.page_background = b.style.background_color;
                }
            }
        }
        self.flush_current();
        // Se cierra hasta el bloque abierto con esa etiqueta; un cierre huérfano
        // (`</p>` sin `<p>`) no desmonta el padre.
        let Some(pos) = self.box_stack[1..]
            .iter()
            .rposition(|&i| self.box_nodes[i].tag == tag)
        else {
            return;
        };
        self.box_stack.truncate(pos + 1);
    }

    fn close_anchor(&mut self) {
        if self.skip_depth > 0 {
            self.in_anchor = false;
            self.anchor_href = None;
            self.anchor_text.clear();
            return;
        }
        if let Some(href) = self.anchor_href.take() {
            // Un enlace que sólo es una imagen no lleva rótulo: la imagen es el enlace.
            let solo_imagen = self.anchor_text.trim().is_empty() && self.anchor_img;
            let text = if solo_imagen {
                String::new()
            } else if self.anchor_text.trim().is_empty() {
                href.clone()
            } else {
                self.anchor_text.trim().to_string()
            };
            let resolved = resolve_url(self.base_url, &href);
            let idx = self.links.len() + 1;
            self.links.push(Link {
                idx,
                text: text.clone(),
                href: resolved,
            });
            self.ensure_flow_block();
            if let Some(block) = self.current.as_mut() {
                block.inlines.push(GfxInline::Link { idx });
            }
            if let Some(&bi) = self.box_stack.last().filter(|_| !solo_imagen) {
                let espacio = self.anchor_ws;
                self.box_nodes[bi].children.push(BoxChild::Link { idx, espacio });
            }
        }
        self.in_anchor = false;
        self.anchor_text.clear();
    }

    fn flush_current(&mut self) {
        let Some(block) = self.current.take() else {
            return;
        };
        if block.inlines.is_empty() {
            return;
        }
        self.blocks.push(block);
    }

    fn finish(mut self) -> GfxDocument {
        self.flush_current();
        // Sin `<body>` explícito, la raíz hace de body para que `body { … }` aplique.
        if !self.box_nodes.iter().skip(1).any(|n| n.tag == "body") {
            self.box_nodes[0].tag = String::from("body");
        }
        let boxes = BoxDocument {
            page_title: self.page_title.clone(),
            page_background: self.page_background,
            root: 0,
            nodes: self.box_nodes,
            links: self.links.clone(),
            images: self.images.clone(),
            forms: self.forms.clone(),
            form_fields: self.form_fields.clone(),
        };
        GfxDocument {
            page_title: self.page_title,
            page_background: self.page_background,
            blocks: self.blocks,
            boxes,
            stylesheet: self.full_sheet,
            links: self.links,
            images: self.images,
            forms: self.forms,
            form_fields: self.form_fields,
            stylesheet_urls: self.stylesheet_urls,
        }
    }
}

/// Cascada + layout del árbol de cajas.
pub fn layout_gfx_document(
    doc: &mut GfxDocument,
    viewport_w: f32,
    pad_x: f32,
) -> crate::gfx_layout::LayoutResult {
    crate::css::cascade_document(&mut doc.boxes, &doc.stylesheet, viewport_w);
    // Fondo de la página: el de `<html>`/`<body>` según la cascada; si no hay, el
    // que dejó el parser (atributo o estilo antiguo) o el blanco por defecto.
    let root = doc.boxes.root;
    let mut fondo = 0u32;
    if let Some(r) = doc.boxes.node(root) {
        fondo = r.style.background_color;
        if fondo == 0 {
            for c in &r.children {
                if let BoxChild::Element(i) = c {
                    if let Some(n) = doc.boxes.node(*i) {
                        if n.tag == "body" && n.style.background_color != 0 {
                            fondo = n.style.background_color;
                        }
                    }
                }
            }
        }
    }
    if fondo != 0 {
        doc.page_background = fondo;
        doc.boxes.page_background = fondo;
    }
    crate::gfx_layout::layout_tree(&doc.boxes, viewport_w, pad_x)
}

fn styled_tag(ctx: &GfxCtx<'_>, tag: &str, class: &str, id: &str) -> GfxStyle {
    let base = GfxStyle::for_tag(tag);
    apply_stylesheet(base, tag, class, id, &ctx.css_rules)
}

pub fn merge_gfx_style(base: GfxStyle, over: &GfxStyle) -> GfxStyle {
    let mut s = base;
    if over.font_size > 0.0 {
        s.font_size = over.font_size;
    }
    if over.color != 0 {
        s.color = over.color;
    }
    if over.margin_top > 0.0 {
        s.margin_top = over.margin_top;
    }
    if over.margin_bottom > 0.0 {
        s.margin_bottom = over.margin_bottom;
    }
    if over.background_color != 0 {
        s.background_color = over.background_color;
    }
    if over.padding > 0.0 {
        s.padding = over.padding;
    }
    if over.text_align != 0 {
        s.text_align = over.text_align;
    }
    if over.bold {
        s.bold = true;
    }
    s
}

const SKIP_TAGS: &[&str] = &["script", "style", "head", "noscript", "template"];

const BLOCK_TAGS: &[&str] = &[
    "p", "div", "section", "article", "header", "footer", "main", "nav",
    "h1", "h2", "h3", "h4", "h5", "h6", "li", "ul", "ol", "dl", "dt", "dd",
    "blockquote", "figure", "figcaption", "hr", "pre", "table", "tr", "td", "th",
    "aside", "address", "center", "details", "summary", "fieldset", "legend", "menu", "hgroup",
    "search",
];

/// Convierte HTML en texto con word-wrap y lista de enlaces.
pub fn reflow_html(html: &str, base_url: &str, width: usize) -> ReflowOutput {
    let width = width.max(20);
    let mut ctx = ReflowCtx::new(width);
    let tokens = tokenize(html);
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Token::Text(t) => ctx.push_text(t),
            Token::TagOpen { name, attrs, self_closing } => {
                let tag = name.to_ascii_lowercase();
                if SKIP_TAGS.contains(&tag.as_str()) {
                    ctx.skip_depth += 1;
                } else if tag == "br" || *self_closing && tag == "br" {
                    ctx.newline();
                } else if tag == "a" {
                    ctx.in_anchor = true;
                    ctx.anchor_href = attr_value(attrs, "href");
                    ctx.anchor_text.clear();
                } else if tag == "li" {
                    ctx.push_text("• ");
                } else if BLOCK_TAGS.contains(&tag.as_str()) {
                    ctx.ensure_blank_line();
                }
                if *self_closing && tag == "hr" {
                    ctx.newline();
                    ctx.push_line_of_dashes(width);
                }
            }
            Token::TagClose { name } => {
                let tag = name.to_ascii_lowercase();
                if SKIP_TAGS.contains(&tag.as_str()) && ctx.skip_depth > 0 {
                    ctx.skip_depth -= 1;
                } else if tag == "a" {
                    if let Some(href) = ctx.anchor_href.take() {
                        let text = if ctx.anchor_text.is_empty() {
                            href.clone()
                        } else {
                            ctx.anchor_text.clone()
                        };
                        let resolved = resolve_url(base_url, &href);
                        ctx.links.push(Link {
                            idx: ctx.links.len() + 1,
                            text,
                            href: resolved,
                        });
                        ctx.push_text(&format!("[{}]", ctx.links.last().unwrap().idx));
                    }
                    ctx.in_anchor = false;
                    ctx.anchor_text.clear();
                } else if BLOCK_TAGS.contains(&tag.as_str()) {
                    ctx.newline();
                }
            }
            Token::Comment => {}
        }
        i += 1;
    }
    ctx.finish()
}

struct ReflowCtx {
    width: usize,
    out: String,
    line: String,
    links: Vec<Link>,
    skip_depth: usize,
    in_anchor: bool,
    anchor_href: Option<String>,
    anchor_text: String,
}

impl ReflowCtx {
    fn new(width: usize) -> Self {
        Self {
            width,
            out: String::new(),
            line: String::new(),
            links: Vec::new(),
            skip_depth: 0,
            in_anchor: false,
            anchor_href: None,
            anchor_text: String::new(),
        }
    }

    fn push_text(&mut self, raw: &str) {
        if self.skip_depth > 0 {
            return;
        }
        let text = decode_entities(raw);
        let collapsed = collapse_ws(&text);
        if collapsed.is_empty() {
            return;
        }
        if self.in_anchor {
            self.anchor_text.push_str(&collapsed);
            self.anchor_text.push(' ');
        }
        self.wrap_words(&collapsed);
    }

    fn wrap_words(&mut self, text: &str) {
        for word in text.split_whitespace() {
            let extra = if self.line.is_empty() {
                word.len()
            } else {
                1 + word.len()
            };
            if !self.line.is_empty() && self.line.len() + extra > self.width {
                self.flush_line();
            }
            if !self.line.is_empty() {
                self.line.push(' ');
            }
            self.line.push_str(word);
        }
    }

    fn flush_line(&mut self) {
        if self.line.is_empty() {
            return;
        }
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
        self.out.push_str(&self.line);
        self.out.push('\n');
        self.line.clear();
    }

    fn newline(&mut self) {
        self.flush_line();
    }

    fn ensure_blank_line(&mut self) {
        self.flush_line();
        if !self.out.ends_with("\n\n") && !self.out.is_empty() {
            self.out.push('\n');
        }
    }

    fn push_line_of_dashes(&mut self, width: usize) {
        for _ in 0..width.min(40) {
            self.line.push('-');
        }
        self.flush_line();
    }

    fn finish(mut self) -> ReflowOutput {
        self.flush_line();
        while self.out.ends_with('\n') {
            self.out.pop();
        }
        ReflowOutput {
            text: self.out,
            links: self.links,
        }
    }
}

/// Espacio en blanco HTML (sin el de no separación).
pub fn es_espacio(c: char) -> bool {
    c.is_whitespace() && c != '\u{a0}'
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        // `&nbsp;` no es espacio colapsable: se conserva (y no parte línea).
        if ch.is_whitespace() && ch != '\u{a0}' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim_matches(es_espacio).to_string()
}

fn attr_value(attrs: &[(String, String)], key: &str) -> Option<String> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.clone())
}

/// Resuelve URL relativa contra la base (RFC 3986, lo habitual).
pub fn resolve_url(base: &str, href: &str) -> String {
    let href = href.trim();
    if href.is_empty() {
        return quitar_fragmento(base).to_string();
    }
    if let Some(p) = href.find(':') {
        let esquema = &href[..p];
        if !esquema.is_empty()
            && esquema
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
            && !esquema.chars().next().unwrap().is_ascii_digit()
        {
            return href.to_string();
        }
    }
    let base = quitar_fragmento(base);
    let (esquema, resto) = match base.find("://") {
        Some(p) => (&base[..p + 3], &base[p + 3..]),
        None => ("", base),
    };
    let fin_host = resto.find(['/', '?']).unwrap_or(resto.len());
    let host = &resto[..fin_host];
    let ruta_base = &resto[fin_host..];
    if let Some(r) = href.strip_prefix("//") {
        let esq = if esquema.is_empty() { "https://" } else { esquema };
        return format!("{esq}{r}");
    }
    if href.starts_with('#') {
        return base.to_string();
    }
    if href.starts_with('?') {
        let sin_q = ruta_base.split('?').next().unwrap_or("");
        return format!("{esquema}{host}{sin_q}{href}");
    }
    let (ruta_href, cola) = match href.find(['?', '#']) {
        Some(p) => (&href[..p], &href[p..]),
        None => (href, ""),
    };
    let cola = cola.split('#').next().unwrap_or("");
    let ruta = if ruta_href.starts_with('/') {
        ruta_href.to_string()
    } else {
        let dir = ruta_base.split('?').next().unwrap_or("");
        let dir = match dir.rfind('/') {
            Some(p) => &dir[..=p],
            None => "/",
        };
        format!("{dir}{ruta_href}")
    };
    format!("{esquema}{host}{}{cola}", normalizar_puntos(&ruta))
}

fn quitar_fragmento(u: &str) -> &str {
    u.split('#').next().unwrap_or(u)
}

/// Quita los segmentos `.` y `..` de una ruta absoluta.
fn normalizar_puntos(ruta: &str) -> String {
    let mut segs: Vec<&str> = Vec::new();
    let termina_en_dir = ruta.ends_with('/') || ruta.ends_with("/.") || ruta.ends_with("/..");
    for seg in ruta.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            s => segs.push(s),
        }
    }
    let mut out = String::from("/");
    out.push_str(&segs.join("/"));
    if termina_en_dir && !segs.is_empty() {
        out.push('/');
    }
    out
}

enum Token {
    Text(String),
    TagOpen {
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
    },
    TagClose {
        name: String,
    },
    Comment,
}

fn tokenize(html: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if bytes[i..].starts_with(b"<!--") {
                if let Some(end) = html[i..].find("-->") {
                    out.push(Token::Comment);
                    i += end + 3;
                    continue;
                }
            }
            if bytes[i..].starts_with(b"<!") || bytes[i..].starts_with(b"<?") {
                // DOCTYPE, CDATA o instrucción: se salta hasta `>`.
                if let Some(end) = html[i..].find('>') {
                    i += end + 1;
                    continue;
                }
            }
            if let Some((tok, consumed)) = parse_tag(&html[i..]) {
                i += consumed;
                // Texto crudo: dentro de <script> y <style> un `<` no abre etiqueta
                // (`if (a<b)` creaba etiquetas falsas, a veces un `<a` que abría enlace).
                let crudo = match &tok {
                    Token::TagOpen { name, self_closing: false, .. } => {
                        let n = name.to_ascii_lowercase();
                        if matches!(n.as_str(), "script" | "style" | "textarea" | "title") {
                            Some(n)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                out.push(tok);
                if let Some(n) = crudo {
                    let cierre = format!("</{n}");
                    let resto = &html[i..];
                    let fin = buscar_sin_mayusculas(resto, &cierre).unwrap_or(resto.len());
                    if fin > 0 {
                        out.push(Token::Text(resto[..fin].to_string()));
                    }
                    i += fin;
                }
                continue;
            }
        }
        let start = i;
        while i < bytes.len() && bytes[i] != b'<' {
            i += 1;
        }
        if i > start {
            out.push(Token::Text(html[start..i].to_string()));
        } else {
            i += 1;
        }
    }
    out
}

fn buscar_sin_mayusculas(hay: &str, aguja: &str) -> Option<usize> {
    let h = hay.as_bytes();
    let a = aguja.as_bytes();
    if a.len() > h.len() {
        return None;
    }
    (0..=h.len() - a.len()).find(|&i| h[i..i + a.len()].eq_ignore_ascii_case(a))
}

fn parse_tag(rest: &str) -> Option<(Token, usize)> {
    if !rest.starts_with('<') {
        return None;
    }
    let close = rest.starts_with("</");
    let mut i = if close { 2 } else { 1 };
    let bytes = rest.as_bytes();
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let name_start = i;
    while i < bytes.len() && is_name_char(bytes[i]) {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    let name = rest[name_start..i].to_string();
    if close {
        while i < bytes.len() && bytes[i] != b'>' {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        i += 1;
        return Some((Token::TagClose { name }, i));
    }
    let mut attrs = Vec::new();
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        if bytes[i] == b'>' || (bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'>') {
            break;
        }
        let key_start = i;
        while i < bytes.len() && is_attr_name_char(bytes[i]) {
            i += 1;
        }
        if i == key_start {
            return None;
        }
        let key = rest[key_start..i].to_string();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut val = String::new();
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let vstart = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                val = rest[vstart..i].to_string();
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                let vstart = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                val = rest[vstart..i].to_string();
            }
        }
        // Los atributos llevan entidades como el texto (`href="?a=1&amp;b=2"`).
        attrs.push((key, decode_entities(&val)));
    }
    let self_closing = bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'>';
    if self_closing {
        i += 2;
    } else {
        if bytes[i] != b'>' {
            return None;
        }
        i += 1;
    }
    Some((Token::TagOpen { name, attrs, self_closing }, i))
}

fn is_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-'
}

fn is_attr_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b':'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reflow_enlaces_y_bloques() {
        let html = r#"<html><body><h1>Titulo</h1><p>Hola <a href="/x">mundo</a>.</p></body></html>"#;
        let out = reflow_html(html, "https://ejemplo.org/", 40);
        assert!(out.text.contains("Titulo"));
        assert!(out.text.contains("[1]"));
        assert_eq!(out.links.len(), 1);
        assert_eq!(out.links[0].href, "https://ejemplo.org/x");
    }

    #[test]
    fn omite_script() {
        let html = "<p>ok</p><script>alert(1)</script><p>fin</p>";
        let out = reflow_html(html, "https://a/", 80);
        assert!(!out.text.contains("alert"));
        assert!(out.text.contains("ok"));
        assert!(out.text.contains("fin"));
    }

    #[test]
    fn resolve_url_relativa() {
        assert_eq!(resolve_url("https://host/a/b", "../c"), "https://host/c");
        assert_eq!(resolve_url("https://host/a/b", "c"), "https://host/a/c");
        assert_eq!(resolve_url("https://host", "c"), "https://host/c");
        assert_eq!(resolve_url("https://host/a/b?x=1", "?y=2"), "https://host/a/b?y=2");
        assert_eq!(resolve_url("https://host/a/", "//cdn.org/s.css"), "https://cdn.org/s.css");
        assert_eq!(resolve_url("http://host/a/", "/r"), "http://host/r");
        assert_eq!(resolve_url("https://host/a#f", "#g"), "https://host/a");
        assert_eq!(resolve_url("https://host/a", "mailto:x@y"), "mailto:x@y");
        assert_eq!(
            resolve_url("file:///var/p/e/web.html", "/etc/x.png"),
            "file:///etc/x.png"
        );
        assert_eq!(
            resolve_url("file:///var/p/e/web.html", "img/x.png"),
            "file:///var/p/e/img/x.png"
        );
    }

    #[test]
    fn gfx_varias_hojas_y_link() {
        let html = r#"<html><head><title>T&iacute;tulo</title>
<link rel="stylesheet" href="/a.css"><style>h1 { color: #ff0000; }</style></head>
<body><style>p { color: #00ff00; }</style><h1>H</h1><p>P</p></body></html>"#;
        let mut pedidas = Vec::new();
        let doc = parse_gfx_document_con_css(html, "https://e.org/x/", &mut |u| {
            pedidas.push(u.to_string());
            Some(String::from("body { background-color: #0000ff; }"))
        });
        assert_eq!(pedidas, vec![String::from("https://e.org/a.css")]);
        assert_eq!(doc.page_title.as_deref(), Some("Título"));
        // Las tres hojas cuentan, no sólo la última.
        assert_eq!(doc.stylesheet.rules.len(), 3);
    }

    #[test]
    fn gfx_script_con_menor_que() {
        let html = "<p>a</p><script>if (x<a) { y = '<a href=z>'; }</script><p>b</p>";
        let doc = parse_gfx_document(html, "https://e.org/");
        assert!(doc.links.is_empty());
    }

    #[test]
    fn gfx_texto_consecutivo_en_arbol() {
        // Antes sólo el primer trozo de texto de un bloque llegaba al árbol de cajas.
        let doc = parse_gfx_document("<p>Hola <b>mundo</b> feliz</p>", "https://e.org/");
        let mut todo = String::new();
        for n in &doc.boxes.nodes {
            for c in &n.children {
                if let BoxChild::Text(t) = c {
                    todo.push_str(t);
                }
            }
        }
        assert!(todo.contains("Hola") && todo.contains("mundo") && todo.contains("feliz"), "{todo}");
    }

    #[test]
    fn gfx_li_sin_cierre_no_anida() {
        let doc = parse_gfx_document("<ul><li>a<li>b<li>c</ul><p>x", "https://e.org/");
        let ul = doc.boxes.nodes.iter().position(|n| n.tag == "ul").unwrap();
        let hijos = doc.boxes.nodes[ul]
            .children
            .iter()
            .filter(|c| matches!(c, BoxChild::Element(_)))
            .count();
        assert_eq!(hijos, 3);
    }

    #[test]
    fn gfx_enlace_absoluto() {
        let html = r#"<p><a href="/x">ir</a></p>"#;
        let doc = parse_gfx_document(html, "https://ejemplo.org/p");
        assert_eq!(doc.links.len(), 1);
        assert_eq!(doc.links[0].href, "https://ejemplo.org/x");
        assert_eq!(doc.links[0].text, "ir");
        assert!(doc.blocks.iter().any(|b| {
            b.inlines
                .iter()
                .any(|i| matches!(i, GfxInline::Link { idx: 1 }))
        }));
    }

    #[test]
    fn gfx_h1_no_es_reflow() {
        let html = "<h1>Titulo</h1><p>cuerpo</p>";
        let doc = parse_gfx_document(html, "https://a/");
        assert_eq!(doc.blocks.len(), 2);
        assert_eq!(doc.blocks[0].tag, "h1");
        assert_eq!(doc.blocks[0].style.font_size, 28.0);
        assert!(doc.blocks[0]
            .inlines
            .iter()
            .any(|i| matches!(i, GfxInline::Text(t) if t.contains("Titulo"))));
    }

    #[test]
    fn gfx_img_src_absoluta() {
        let html = r#"<p><img src="/i.png" alt="x" width="10" height="10"></p>"#;
        let doc = parse_gfx_document(html, "https://host/a/");
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "https://host/i.png");
        let iidx = doc.images[0].idx;
        assert!(doc.blocks[0]
            .inlines
            .iter()
            .any(|i| matches!(i, GfxInline::Image { idx } if *idx == iidx)));
    }

    #[test]
    fn gfx_form_action() {
        let html = r#"<form action="/go" method="get"><input name="q" type="text"></form>"#;
        let doc = parse_gfx_document(html, "https://host/");
        assert_eq!(doc.forms.len(), 1);
        assert_eq!(doc.forms[0].action, "https://host/go");
        assert_eq!(doc.forms[0].method, "get");
    }

    #[test]
    fn gfx_omite_script() {
        let html = "<p>ok</p><script>alert(1)</script><p>fin</p>";
        let doc = parse_gfx_document(html, "https://a/");
        let flat: String = doc
            .blocks
            .iter()
            .flat_map(|b| &b.inlines)
            .filter_map(|i| match i {
                GfxInline::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(!flat.contains("alert"));
        assert!(flat.contains("ok"));
        assert!(flat.contains("fin"));
    }
}
