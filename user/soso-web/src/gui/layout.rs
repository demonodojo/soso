//! Layout gráfico vía motor CSS en `soso-web-core`.

use alloc::string::String;
use alloc::vec::Vec;
use soso_web_core::gfx_layout::LaidKind;
use soso_web_core::html::{
    layout_gfx_document, parse_gfx_document, GfxDocument, GfxForm, GfxFormField, Link,
};

use crate::png::DecodedImage;

pub const TAB_ROW_HEIGHT: f32 = 22.0;
pub const BAR_ROW_HEIGHT: f32 = 36.0;
pub const CHROME_HEIGHT: f32 = TAB_ROW_HEIGHT + BAR_ROW_HEIGHT;
pub const SCROLLBAR_W: f32 = 12.0;

/// Zoom de la página (Ctrl +/− en el WM manda `ESCALA`). Guardado como bits
/// de `f32`; soso-web es de un solo hilo, el atómico sólo evita `static mut`.
static ZOOM: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0x3f80_0000);

pub fn zoom() -> f32 {
    f32::from_bits(ZOOM.load(core::sync::atomic::Ordering::Relaxed))
}

pub fn set_zoom(z: f32) {
    let z = z.clamp(0.5, 3.0);
    ZOOM.store(z.to_bits(), core::sync::atomic::Ordering::Relaxed);
}

#[derive(Clone, Debug, Default)]
pub struct Style {
    pub font_size: f32,
    pub color: u32,
    pub margin_top: f32,
    pub margin_bottom: f32,
    pub background_color: u32,
    pub padding: f32,
    pub text_align: u8,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub border_top: f32,
    pub border_right: f32,
    pub border_bottom: f32,
    pub border_left: f32,
    pub border_color: u32,
    /// Color de enlace que pide la hoja de estilos (0 = el del navegador).
    pub link_color: u32,
    pub mono: bool,
    pub tachado: bool,
}

impl Style {
    pub fn parse_inline(s: &str) -> Self {
        let mut c = soso_web_core::computed::ComputedStyle::default();
        for decl in s.split(';') {
            if let Some((k, v)) = decl.split_once(':') {
                c.apply_declaration(k, v, false);
            }
        }
        Self::from_computed(&c)
    }

    pub fn from_computed(c: &soso_web_core::computed::ComputedStyle) -> Self {
        Self {
            font_size: c.font_size,
            color: c.color,
            margin_top: c.margin.top,
            margin_bottom: c.margin.bottom,
            background_color: c.background_color,
            padding: c.padding.top,
            text_align: c.text_align,
            bold: c.bold,
            italic: c.italic,
            underline: c.underline,
            border_top: c.border_width.top,
            border_right: c.border_width.right,
            border_bottom: c.border_width.bottom,
            border_left: c.border_width.left,
            border_color: c.border_color,
            link_color: c.link_color,
            mono: c.mono,
            tachado: c.tachado,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Node {
    Text { text: String, style: Style },
    Link {
        idx: usize,
        text: String,
        href: String,
        style: Style,
    },
    Image {
        idx: usize,
        alt: String,
        display_w: f32,
        display_h: f32,
        /// Enlace que la contiene: (índice, destino).
        link: Option<(usize, String)>,
        style: Style,
    },
    FormInput {
        form_idx: usize,
        field_idx: usize,
        password: bool,
        style: Style,
    },
    FormSubmit {
        form_idx: usize,
        label: String,
        style: Style,
    },
    /// Caja de bloque con fondo o borde (se pinta antes que su contenido).
    Block { style: Style },
}

#[derive(Clone, Debug)]
pub struct Document {
    pub page_title: Option<String>,
    pub page_background: u32,
    pub nodes: Vec<Node>,
    pub links: Vec<Link>,
    pub forms: Vec<GfxForm>,
    pub form_fields: Vec<GfxFormField>,
    pub decoded_images: Vec<Option<DecodedImage>>,
}

#[derive(Clone, Debug)]
pub struct LayoutBox {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub node_idx: usize,
}

/// Layout unificado: documento + cajas en un solo paso (sin hojas externas).
pub fn layout_page(
    html: &str,
    base_url: &str,
    fb_width: f32,
    decoded_images: &[Option<DecodedImage>],
) -> (Document, Vec<LayoutBox>, f32) {
    layout_gfx(parse_gfx_document(html, base_url), fb_width, decoded_images)
}

/// Maqueta un documento ya parseado. Se guarda el `GfxDocument` de cada pestaña
/// para volver a maquetar al cambiar el tamaño sin pedir otra vez la página.
pub fn layout_gfx(
    mut gfx: GfxDocument,
    fb_width: f32,
    decoded_images: &[Option<DecodedImage>],
) -> (Document, Vec<LayoutBox>, f32) {
    // El contenido no se mete bajo la barra de desplazamiento. Con zoom se
    // maqueta a un ancho menor (o mayor) y luego se amplía todo: las líneas se
    // parten como en un navegador, no se recorta la página.
    let z = zoom();
    let mut laid = layout_gfx_document(&mut gfx, ((fb_width - SCROLLBAR_W) / z).max(120.0), 8.0);
    if (z - 1.0).abs() > 0.001 {
        for lb in laid.boxes.iter_mut() {
            lb.x *= z;
            lb.y *= z;
            lb.w *= z;
            lb.h *= z;
            let st = &mut lb.style;
            st.font_size *= z;
            st.border_width.top *= z;
            st.border_width.right *= z;
            st.border_width.bottom *= z;
            st.border_width.left *= z;
            st.padding.top *= z;
        }
        laid.content_height *= z;
    }
    let content_top = CHROME_HEIGHT + 8.0;
    let mut nodes = Vec::new();
    let mut boxes = Vec::new();
    for lb in &laid.boxes {
        let style = Style::from_computed(&lb.style);
        let node_idx = nodes.len();
        match &lb.kind {
            LaidKind::Block => {
                if lb.h <= 0.0 {
                    continue;
                }
                nodes.push(Node::Block { style });
            }
            LaidKind::Text { text, link_idx } => {
                if let Some(idx) = link_idx {
                    let href = gfx
                        .links
                        .iter()
                        .find(|l| l.idx == *idx)
                        .map(|l| l.href.clone())
                        .unwrap_or_default();
                    nodes.push(Node::Link {
                        idx: *idx,
                        text: text.clone(),
                        href,
                        style,
                    });
                } else {
                    nodes.push(Node::Text {
                        text: text.clone(),
                        style,
                    });
                }
            }
            LaidKind::Image { idx, alt } => {
                let link = gfx
                    .images
                    .iter()
                    .find(|i| i.idx == *idx)
                    .and_then(|i| i.link)
                    .and_then(|li| gfx.links.iter().find(|l| l.idx == li))
                    .map(|l| (l.idx, l.href.clone()));
                nodes.push(Node::Image {
                    idx: *idx,
                    alt: alt.clone(),
                    display_w: lb.w,
                    display_h: lb.h,
                    link,
                    style,
                });
            }
            LaidKind::FormInput {
                form_idx,
                field_idx,
                password,
            } => {
                nodes.push(Node::FormInput {
                    form_idx: *form_idx,
                    field_idx: *field_idx,
                    password: *password,
                    style,
                });
            }
            LaidKind::FormSubmit { form_idx, label } => {
                nodes.push(Node::FormSubmit {
                    form_idx: *form_idx,
                    label: label.clone(),
                    style,
                });
            }
        }
        boxes.push(LayoutBox {
            x: lb.x,
            y: lb.y + content_top,
            w: lb.w,
            h: lb.h,
            node_idx,
        });
    }

    let doc = Document {
        page_title: gfx.page_title,
        page_background: gfx.page_background,
        nodes,
        links: gfx.links,
        forms: gfx.forms,
        form_fields: gfx.form_fields,
        decoded_images: decoded_images.to_vec(),
    };
    (doc, boxes, laid.content_height + content_top)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_style_basico() {
        let st = Style::parse_inline("font-size: 20px; color: #ff0000; padding: 4px");
        assert_eq!(st.font_size, 20.0);
        assert_eq!(st.color, 0xFF00_0000 | 0xff0000);
        assert_eq!(st.padding, 4.0);
    }

    #[test]
    fn layout_flex_en_pagina() {
        let html = r#"<style>.row { display: flex; } .c { width: 40px; }</style><div class="row"><div class="c">A</div><div class="c">B</div></div>"#;
        let imgs: [Option<DecodedImage>; 0] = [];
        let (_, boxes, _) = layout_page(html, "https://a/", 400.0, &imgs);
        assert!(boxes.len() >= 2);
    }
}
