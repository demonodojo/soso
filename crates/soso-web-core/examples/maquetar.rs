//! Maqueta un HTML local como lo haría soso-web y vuelca las cajas de texto.
//!
//! Sirve para mirar el motor (parser, cascada, layout) sin arrancar QEMU:
//!
//!     cargo run -p soso-web-core --example maquetar -- pagina.html [ancho] [url-base] [url=fichero.css …]
//!
//! Las hojas externas se buscan en los pares `url=fichero`; las que no estén se
//! ignoran (y se listan). El ancho por defecto es 1000 px.

use std::collections::HashMap;

use soso_web_core::gfx_layout::LaidKind;
use soso_web_core::html::{layout_gfx_document, parse_gfx_document_con_css};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(ruta) = args.first() else {
        eprintln!("uso: maquetar pagina.html [ancho] [url-base] [url=fichero.css …]");
        std::process::exit(2);
    };
    let ancho: f32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1000.0);
    let base = args
        .get(2)
        .filter(|s| !s.contains('='))
        .cloned()
        .unwrap_or_else(|| format!("file://{ruta}"));
    let mut hojas: HashMap<String, String> = HashMap::new();
    for a in &args {
        if let Some((u, f)) = a.split_once('=') {
            if let Ok(t) = std::fs::read(f) {
                hojas.insert(u.to_string(), String::from_utf8_lossy(&t).into_owned());
            }
        }
    }
    let bytes = std::fs::read(ruta).expect("no se pudo leer el HTML");
    let html = soso_web_core::decode::bytes_to_text(&bytes, None);
    let mut doc = parse_gfx_document_con_css(&html, &base, &mut |u| {
        let h = hojas.get(u).cloned();
        if h.is_none() {
            eprintln!("(hoja no disponible: {u})");
        }
        h
    });
    println!("título: {:?}", doc.page_title);
    let r = layout_gfx_document(&mut doc, ancho, 8.0);
    println!("fondo: {:08x}  alto: {:.0}  cajas: {}", doc.page_background, r.content_height, r.boxes.len());
    for b in &r.boxes {
        match &b.kind {
            LaidKind::Text { text, link_idx } => println!(
                "{:6.0} {:6.0} {:5.0}x{:<3.0} {:08x}{} {}{}",
                b.x,
                b.y,
                b.w,
                b.h,
                if link_idx.is_some() && b.style.link_color != 0 { b.style.link_color } else { b.style.color },
                if b.style.bold { " N" } else { "  " },
                if link_idx.is_some() { "[enlace] " } else { "" },
                text
            ),
            LaidKind::Block => println!(
                "{:6.0} {:6.0} {:5.0}x{:<3.0} bloque fondo={:08x} borde={}",
                b.x, b.y, b.w, b.h, b.style.background_color, b.style.border_width.top
            ),
            LaidKind::Image { alt, .. } => println!("{:6.0} {:6.0} {:5.0}x{:<3.0} imagen {alt:?}", b.x, b.y, b.w, b.h),
            LaidKind::FormInput { .. } => println!("{:6.0} {:6.0} {:5.0}x{:<3.0} campo", b.x, b.y, b.w, b.h),
            LaidKind::FormSubmit { label, .. } => {
                println!("{:6.0} {:6.0} {:5.0}x{:<3.0} botón {label:?}", b.x, b.y, b.w, b.h)
            }
        }
    }
}
