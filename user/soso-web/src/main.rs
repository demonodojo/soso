//! soso-web — navegador mínimo para soso (modo lectura y gráfico).

#![no_std]
#![no_main]
#![allow(static_mut_refs)]

extern crate alloc;

mod bookmarks;
mod fetch;
mod net;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use libsoso::linea::Lector;
use libsoso::{entry, print, println};
use soso_web::html::{reflow_html, ReflowOutput};

entry!(main);

const ANCHO_DEF: usize = 72;

struct Args {
    url: Option<String>,
    local: Option<String>,
    grafico: bool,
    ancho: usize,
    fuente: Option<String>,
}

fn parse_args(raw: &[String]) -> Args {
    let mut a = Args {
        url: None,
        local: None,
        grafico: false,
        ancho: ANCHO_DEF,
        fuente: None,
    };
    let mut it = raw.iter().map(|s| s.as_str());
    while let Some(tok) = it.next() {
        match tok {
            "--local" => a.local = it.next().map(String::from),
            "--grafico" | "-g" => a.grafico = true,
            "--ancho" => {
                if let Some(n) = it.next().and_then(|s| s.parse().ok()) {
                    a.ancho = n;
                }
            }
            "--fuente" => a.fuente = it.next().map(String::from),
            "--help" | "-h" => {}
            other if !other.starts_with('-') => a.url = Some(String::from(other)),
            _ => {}
        }
    }
    a
}

fn main(args: &[String]) -> u8 {
    let a = parse_args(args);
    if args.iter().any(|x| x == "--help" || x == "-h") {
        ayuda();
        return 0;
    }
    if a.grafico {
        return modo_grafico(a);
    }
    modo_lectura(a)
}

fn ayuda() {
    println!("soso-web — navegador mínimo");
    println!("  soso-web <url>           Abre URL HTTPS");
    println!("  soso-web --local <ruta>  HTML local (pruebas)");
    println!("  soso-web --grafico <url> Modo gráfico");
    println!("  soso-web --fuente <ruta>   TTF para modo gráfico (paquete o /lib/fonts/…)");
    println!("  --ancho N                Ancho de línea (modo lectura)");
    println!("Comandos: <n> enlace | u <url> | b atrás | q salir");
}

fn modo_lectura(a: Args) -> u8 {
    let mut hist: Vec<String> = Vec::new();
    if let Some(p) = a.local {
        match fetch::fetch_local(&p) {
            Ok(html) => {
                let out = reflow_html(&html, "file://local/", a.ancho);
                mostrar_pagina(&out, &format!("file://{p}"));
                unsafe { ULTIMO_REFLOW = Some(out); }
                hist.push(format!("file://{p}"));
                return repl_lectura(&mut hist, a.ancho);
            }
            Err(e) => {
                println!("soso-web: {} ({})", e.mensaje(), linea_err(&e));
                return 1;
            }
        }
    }
    let cur_url = match a.url {
        Some(u) => u,
        None => {
            println!("soso-web: falta URL o --local");
            return 2;
        }
    };

    if let Err(e) = cargar_y_mostrar(&cur_url, a.ancho) {
        println!("soso-web: {} ({})", e.mensaje(), linea_err(&e));
        return 1;
    }
    hist.push(cur_url);
    repl_lectura(&mut hist, a.ancho)
}

fn repl_lectura(hist: &mut Vec<String>, ancho: usize) -> u8 {
    let mut lector = Lector::new();
    loop {
        print!("\n[soso-web] ");
        let linea = match lector.siguiente() {
            Ok(Some(l)) => l,
            Ok(None) => continue,
            Err(e) => {
                println!("soso-web: tty: {e}");
                return 1;
            }
        };
        let t = linea.trim();
        if t.is_empty() {
            continue;
        }
        if t == "q" || t == "salir" {
            return 0;
        }
        if t == "b" || t == "atras" {
            if hist.len() > 1 {
                hist.pop();
                let url = hist.last().unwrap().clone();
                if let Err(e) = cargar_y_mostrar(&url, ancho) {
                    println!("soso-web: {}", e.mensaje());
                }
            } else {
                println!("soso-web: no hay página anterior");
            }
            continue;
        }
        if let Some(rest) = t.strip_prefix("u ") {
            let url = normaliza_url(rest.trim());
            match cargar_y_mostrar(&url, ancho) {
                Ok(()) => hist.push(url),
                Err(e) => println!("soso-web: {}", e.mensaje()),
            }
            continue;
        }
        if let Ok(n) = t.parse::<usize>() {
            if let Some(url) = ultimo_enlace(n) {
                match cargar_y_mostrar(&url, ancho) {
                    Ok(()) => hist.push(url),
                    Err(e) => println!("soso-web: {}", e.mensaje()),
                }
            } else {
                println!("soso-web: enlace {n} no existe");
            }
            continue;
        }
        println!("soso-web: comando desconocido (n | u URL | b | q)");
    }
}

static mut ULTIMO_REFLOW: Option<ReflowOutput> = None;

fn cargar_y_mostrar(url: &str, ancho: usize) -> Result<(), fetch::FetchError> {
    let (html, final_url) = if url.starts_with("file://") {
        let demo = soso_web::rutas::demo_html_local();
        let path = url.strip_prefix("file://").unwrap_or(&demo);
        let html = fetch::fetch_local(path)?;
        (html, url.to_string())
    } else {
        fetch::fetch_https(url)?
    };
    let out = reflow_html(&html, &final_url, ancho);
    mostrar_pagina(&out, &final_url);
    unsafe {
        ULTIMO_REFLOW = Some(out);
    }
    Ok(())
}

fn mostrar_pagina(out: &ReflowOutput, url: &str) {
    println!("\n=== {url} ===\n");
    println!("{}", out.text);
    if !out.links.is_empty() {
        println!("\n--- enlaces ---");
        for l in &out.links {
            println!("[{}] {} -> {}", l.idx, l.text, l.href);
        }
    }
}

fn ultimo_enlace(n: usize) -> Option<String> {
    unsafe {
        ULTIMO_REFLOW
            .as_ref()?
            .links
            .iter()
            .find(|l| l.idx == n)
            .map(|l| l.href.clone())
    }
}

fn normaliza_url(s: &str) -> String {
    if s.starts_with("https://") || s.starts_with("http://") {
        s.to_string()
    } else {
        format!("https://{s}")
    }
}

#[derive(Clone)]
struct TabPage {
    doc: soso_web::gui::layout::Document,
    boxes: Vec<soso_web::gui::layout::LayoutBox>,
    content_h: f32,
    base_url: String,
    field_values: Vec<String>,
    /// Documento parseado (con sus hojas externas ya cargadas): permite volver a
    /// maquetar al redimensionar sin pedir otra vez la página.
    gfx: soso_web_core::html::GfxDocument,
    imgs: Vec<Option<soso_web::png::DecodedImage>>,
    /// Ancho y zoom para los que se maquetó.
    width: f32,
    zoom: f32,
}

/// ¿Hay que volver a maquetar la página para este ancho y el zoom actual?
fn necesita_relayout(p: &TabPage, fb_w: f32) -> bool {
    (p.width - fb_w).abs() > 0.5 || (p.zoom - soso_web::gui::layout::zoom()).abs() > 0.001
}

fn field_values_init(doc: &soso_web::gui::layout::Document) -> Vec<String> {
    let mut max = 0usize;
    for f in &doc.form_fields {
        max = max.max(f.field_idx);
    }
    let mut v = vec![String::new(); max + 1];
    for f in &doc.form_fields {
        if f.field_idx < v.len() {
            v[f.field_idx] = f.value.clone();
        }
    }
    v
}

fn page_from_gfx(
    gfx: soso_web_core::html::GfxDocument,
    imgs: Vec<Option<soso_web::png::DecodedImage>>,
    base: &str,
    fb_w: f32,
) -> TabPage {
    let (doc, boxes, content_h) = soso_web::gui::layout::layout_gfx(gfx.clone(), fb_w, &imgs);
    let field_values = field_values_init(&doc);
    TabPage {
        doc,
        boxes,
        content_h,
        base_url: base.to_string(),
        field_values,
        gfx,
        imgs,
        width: fb_w,
        zoom: soso_web::gui::layout::zoom(),
    }
}

/// Vuelve a maquetar para otro ancho conservando lo escrito en los formularios.
fn relayout(page: &mut TabPage, fb_w: f32) {
    let (doc, boxes, content_h) = soso_web::gui::layout::layout_gfx(page.gfx.clone(), fb_w, &page.imgs);
    page.doc = doc;
    page.boxes = boxes;
    page.content_h = content_h;
    page.width = fb_w;
    page.zoom = soso_web::gui::layout::zoom();
}

fn empty_page(fb_w: f32) -> TabPage {
    let gfx = soso_web_core::html::parse_gfx_document("", "about:blank");
    page_from_gfx(gfx, Vec::new(), "about:blank", fb_w)
}

fn build_tab_page_from_html(html: &str, base: &str, fb_w: f32) -> TabPage {
    let mut gfx = fetch::parse_con_hojas(html, base);
    let imgs = fetch::load_decoded_images(&gfx, base);
    soso_web_core::html::fijar_tamano_imagenes(&mut gfx, &|i| {
        imgs.get(i).and_then(|o| o.as_ref()).map(|d| (d.w, d.h))
    });
    page_from_gfx(gfx, imgs, base, fb_w)
}

fn build_tab_page(spec: &str, fb_w: f32) -> Result<TabPage, fetch::FetchError> {
    let page = fetch::fetch_page_ex(spec)?;
    if page.status != 200 {
        return Err(fetch::FetchError::Status(page.status));
    }
    Ok(build_tab_page_from_html(&page.html, &page.base, fb_w))
}

fn escapar_html(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '&' => o.push_str("&amp;"),
            '"' => o.push_str("&quot;"),
            _ => o.push(c),
        }
    }
    o
}

/// Página de error: antes el mensaje sustituía a la URL en la barra y no
/// quedaba forma de corregirla sin borrarlo todo.
fn error_page(url: &str, e: &fetch::FetchError, fb_w: f32) -> TabPage {
    let html = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Error</title>\
         <style>body {{ background: #ffffff; color: #202124; }} .c {{ max-width: 640px; margin: 40px auto; }} \
         h1 {{ font-size: 24px; }} .u {{ color: #5f6368; }} .d {{ color: #c5221f; }}</style></head>\
         <body><div class=\"c\"><h1>No se pudo abrir la página</h1>\
         <p class=\"u\">{}</p><p class=\"d\">{} ({})</p>\
         <p>Comprueba la dirección y la red, y pulsa Intro en la barra para reintentar.</p></div></body></html>",
        escapar_html(url),
        escapar_html(e.mensaje()),
        escapar_html(&linea_err(e)),
    );
    build_tab_page_from_html(&html, "about:error", fb_w)
}

fn gfx_navigate(
    spec: &str,
    chrome_st: &mut soso_web::gui::chrome::Chrome,
    fb_w: f32,
    fb: &soso_web::gui::fb::Framebuffer,
    record_hist: bool,
) -> TabPage {
    let norm = normaliza_url_grafico(spec);
    let res = build_tab_page(&norm, fb_w);
    if record_hist {
        chrome_st.active_tab_mut().navigate(norm.clone());
    } else {
        let t = chrome_st.active_tab_mut();
        t.url_text = norm.clone();
        t.error = None;
    }
    match res {
        Ok(p) => {
            chrome_st.active_tab_mut().title = p.doc.page_title.clone();
            actualizar_titulo_wm(fb, &p.doc, norm.as_str());
            p
        }
        Err(e) => {
            let msg = format!("{} ({})", e.mensaje(), linea_err(&e));
            let t = chrome_st.active_tab_mut();
            t.set_error(msg);
            t.title = Some(String::from("Error"));
            let p = error_page(&norm, &e, fb_w);
            actualizar_titulo_wm(fb, &p.doc, norm.as_str());
            p
        }
    }
}

enum ContentHit {
    None,
    Link(String),
    Field(usize),
    Submit(usize),
}

/// Caja de contenido bajo el puntero (mira x e y: en una línea hay varias).
fn caja_en(page: &TabPage, mx: i32, my: i32, scroll: f32) -> Option<&soso_web::gui::layout::LayoutBox> {
    use soso_web::gui::layout::{Node, CHROME_HEIGHT};
    if (my as f32) < CHROME_HEIGHT {
        return None;
    }
    let doc_y = my as f32 + scroll;
    let x = mx as f32;
    // Lo pintado después queda encima: se busca de atrás adelante.
    page.boxes.iter().rev().find(|lb| {
        !matches!(page.doc.nodes[lb.node_idx], Node::Block { .. })
            && doc_y >= lb.y
            && doc_y < lb.y + lb.h
            && x >= lb.x - 2.0
            && x < lb.x + lb.w + 2.0
    })
}

fn content_hit(page: &TabPage, mx: i32, my: i32, scroll: f32) -> ContentHit {
    use soso_web::gui::layout::Node;
    let Some(lb) = caja_en(page, mx, my, scroll) else {
        return ContentHit::None;
    };
    match &page.doc.nodes[lb.node_idx] {
        Node::Link { href, .. } => ContentHit::Link(href.clone()),
        Node::Image { link: Some((_, href)), .. } => ContentHit::Link(href.clone()),
        Node::FormInput { field_idx, .. } => ContentHit::Field(*field_idx),
        Node::FormSubmit { form_idx, .. } => ContentHit::Submit(*form_idx),
        _ => ContentHit::None,
    }
}

fn gfx_submit_form(
    page: &TabPage,
    form_idx: usize,
    chrome_st: &mut soso_web::gui::chrome::Chrome,
    fb_w: f32,
    fb: &soso_web::gui::fb::Framebuffer,
) -> TabPage {
    let Some(form) = fetch::form_for_submit(&page.doc.forms, form_idx) else {
        return page.clone();
    };
    let method = form.method.to_ascii_lowercase();
    if method == "post" {
        let url = soso_web_core::html::resolve_url(&page.base_url, &form.action);
        let body = fetch::build_form_post_body(
            &page.doc.form_fields,
            &page.field_values,
            form_idx,
        );
        match fetch::submit_form_post(&url, &body) {
            Ok(resp) if resp.status == 200 => {
                let p = build_tab_page_from_html(&resp.html, &resp.base, fb_w);
                chrome_st.active_tab_mut().navigate(url.clone());
                chrome_st.active_tab_mut().title = p.doc.page_title.clone();
                actualizar_titulo_wm(fb, &p.doc, url.as_str());
                p
            }
            Ok(resp) => {
                chrome_st.active_tab_mut().navigate(url.clone());
                error_page(&url, &fetch::FetchError::Status(resp.status), fb_w)
            }
            Err(e) => {
                chrome_st.active_tab_mut().navigate(url.clone());
                error_page(&url, &e, fb_w)
            }
        }
    } else {
        let url = fetch::build_form_get_url(
            &form.action,
            &page.base_url,
            &page.doc.form_fields,
            &page.field_values,
            form_idx,
        );
        gfx_navigate(&url, chrome_st, fb_w, fb, true)
    }
}

fn linea_err(e: &fetch::FetchError) -> String {
    match e {
        fetch::FetchError::Io(code) => format!("errno {}", -code),
        fetch::FetchError::Status(st) => format!("HTTP {st}"),
        fetch::FetchError::Http(soso_http::HttpError::Parse)
        | fetch::FetchError::Http(soso_http::HttpError::ParseDetail(_)) => String::from("parse"),
        fetch::FetchError::Http(soso_http::HttpError::Tls(_)) => String::from("tls"),
        fetch::FetchError::Http(soso_http::HttpError::Io(_)) => String::from("http-io"),
        fetch::FetchError::Http(soso_http::HttpError::Dns) => String::from("dns"),
        fetch::FetchError::Http(soso_http::HttpError::Clock) => String::from("reloj"),
        fetch::FetchError::Http(soso_http::HttpError::Interrupted) => String::from("interrumpido"),
    }
}

fn modo_grafico(a: Args) -> u8 {
    use soso_web::gui::input::DecodedKey;
    use soso_web::gui::{chrome, fb, input, layout, render};

    let initial_spec = match (&a.local, &a.url) {
        (Some(p), _) => format!("file://{p}"),
        (None, Some(u)) => u.clone(),
        _ => {
            println!("soso-web: --grafico requiere URL o --local");
            return 2;
        }
    };
    let (cw, ch) = fb::Framebuffer::tamaño_inicial_cliente();
    let titulo = titulo_corto(&initial_spec);
    let mut fb_dev = match fb::Framebuffer::open_with_title(cw, ch, titulo) {
        Ok(f) => f,
        Err(e) => {
            println!(
                "soso-web: superficie gráfica no disponible ({})",
                libsoso::errno_str(e)
            );
            return 1;
        }
    };
    let font_default = soso_web::rutas::fuente_por_defecto();
    let font_path = a.fuente.as_deref().unwrap_or(&font_default);
    let mut renderer = match render::Renderer::open(font_path) {
        Some(r) => r,
        None => {
            println!("soso-web: no se pudo cargar fuente {font_path}");
            return 1;
        }
    };
    let mut chrome_st = chrome::Chrome::new(initial_spec.clone());
    let mut fb_w = fb_dev.info.width as f32;
    let mut tab_cache: Vec<Option<TabPage>> = vec![None; chrome_st.tabs.len()];
    let mut page = gfx_navigate(&initial_spec, &mut chrome_st, fb_w, &fb_dev, false);
    tab_cache[0] = Some(page.clone());
    let mut input_st = input::InputState::default();
    let mut scroll = 0.0f32;
    let mut dirty = true;
    let mut hover_prev: Option<usize> = None;
    let wm = fb_dev.es_wm();

    // Cambia a la página `nueva` en la pestaña activa (desde arriba).
    macro_rules! ir_a {
        ($nueva:expr) => {{
            page = $nueva;
            if tab_cache.len() < chrome_st.tabs.len() {
                tab_cache.resize(chrome_st.tabs.len(), None);
            }
            tab_cache[chrome_st.active] = Some(page.clone());
            scroll = 0.0;
            dirty = true;
        }};
    }

    loop {
        if wm {
            while input::poll_input_from_wm(&mut input_st, &mut fb_dev) {}
        } else {
            input::poll_input(&mut input_st);
        }
        if input_st.close_requested {
            return 0;
        }
        let fb_h = fb_dev.info.height as f32;
        let view_h = fb_h - layout::CHROME_HEIGHT;
        if input_st.layout_dirty {
            // Redimensionar o cambiar la escala: se maqueta otra vez lo que ya
            // está cargado. Antes se volvía a pedir la página a la red.
            fb_w = fb_dev.info.width as f32;
            soso_web::gui::layout::set_zoom(input_st.ui_scale);
            if necesita_relayout(&page, fb_w) {
                // Mantiene a la vista la misma parte de la página.
                let antes = page.content_h.max(1.0);
                relayout(&mut page, fb_w);
                scroll *= page.content_h / antes;
            }
            tab_cache[chrome_st.active] = Some(page.clone());
            scroll = scroll.min((page.content_h - view_h).max(0.0));
            input_st.layout_dirty = false;
            dirty = true;
        }
        if input_st.repaint {
            input_st.repaint = false;
            dirty = true;
        }
        let max_s = (page.content_h - view_h).max(0.0);

        for dec in input_st.decoded_keys() {
            dirty = true;
            if chrome_st.url_focus {
                match dec {
                    DecodedKey::Enter => {
                        let texto = chrome_st.url_edit.trim().to_string();
                        chrome_st.url_desenfocar();
                        if !texto.is_empty() {
                            ir_a!(gfx_navigate(&texto, &mut chrome_st, fb_w, &fb_dev, true));
                        }
                    }
                    DecodedKey::Escape | DecodedKey::Tab => chrome_st.url_desenfocar(),
                    DecodedKey::Backspace => chrome_st.url_borrar_atras(),
                    DecodedKey::Delete => chrome_st.url_borrar_delante(),
                    DecodedKey::Left => chrome_st.url_izquierda(),
                    DecodedKey::Right => chrome_st.url_derecha(),
                    DecodedKey::Home | DecodedKey::Ctrl('a') => {
                        if dec == DecodedKey::Ctrl('a') && !chrome_st.url_sel_all {
                            chrome_st.url_seleccionar_todo();
                        } else {
                            chrome_st.url_inicio();
                        }
                    }
                    DecodedKey::End | DecodedKey::Ctrl('e') => chrome_st.url_fin(),
                    DecodedKey::Ctrl('u') => {
                        chrome_st.url_edit.clear();
                        chrome_st.url_poner_cursor(0);
                    }
                    DecodedKey::Ctrl('w') => chrome_st.url_borrar_palabra(),
                    DecodedKey::Space => chrome_st.url_insertar(' '),
                    DecodedKey::Char(c) => chrome_st.url_insertar(c),
                    _ => {}
                }
            } else if let Some(field_idx) = chrome_st.field_focus {
                match dec {
                    DecodedKey::Enter => {
                        let form = page
                            .doc
                            .form_fields
                            .iter()
                            .find(|f| f.field_idx == field_idx)
                            .map(|f| f.form_idx);
                        chrome_st.field_focus = None;
                        if let Some(form_idx) = form {
                            ir_a!(gfx_submit_form(&page, form_idx, &mut chrome_st, fb_w, &fb_dev));
                        }
                    }
                    DecodedKey::Escape | DecodedKey::Tab => chrome_st.field_focus = None,
                    DecodedKey::Backspace => {
                        if let Some(v) = page.field_values.get_mut(field_idx) {
                            v.pop();
                        }
                    }
                    DecodedKey::Ctrl('u') => {
                        if let Some(v) = page.field_values.get_mut(field_idx) {
                            v.clear();
                        }
                    }
                    DecodedKey::Char(_) | DecodedKey::Space => {
                        let c = if let DecodedKey::Char(c) = dec { c } else { ' ' };
                        if field_idx >= page.field_values.len() {
                            page.field_values.resize(field_idx + 1, String::new());
                        }
                        page.field_values[field_idx].push(c);
                    }
                    _ => {}
                }
            } else {
                match dec {
                    DecodedKey::Char('q') | DecodedKey::Char('Q') => return 0,
                    DecodedKey::Ctrl('l') | DecodedKey::Char('/') => chrome_st.url_enfocar(),
                    DecodedKey::Char('b') | DecodedKey::Char('B') | DecodedKey::Backspace => {
                        if let Some(u) = chrome_st.active_tab_mut().go_back() {
                            ir_a!(gfx_navigate(&u, &mut chrome_st, fb_w, &fb_dev, false));
                        }
                    }
                    DecodedKey::Char('f') | DecodedKey::Char('F') => {
                        if let Some(u) = chrome_st.active_tab_mut().go_forward() {
                            ir_a!(gfx_navigate(&u, &mut chrome_st, fb_w, &fb_dev, false));
                        }
                    }
                    DecodedKey::Char('r') | DecodedKey::Char('R') => {
                        // Recargar conserva la posición.
                        let u = chrome_st.active_tab().url_text.clone();
                        page = gfx_navigate(&u, &mut chrome_st, fb_w, &fb_dev, false);
                        tab_cache[chrome_st.active] = Some(page.clone());
                        scroll = scroll.min((page.content_h - view_h).max(0.0));
                    }
                    DecodedKey::Up | DecodedKey::Char('k') => scroll = (scroll - 40.0).max(0.0),
                    DecodedKey::Down | DecodedKey::Char('j') => scroll = (scroll + 40.0).min(max_s),
                    DecodedKey::Space | DecodedKey::PageDown => {
                        scroll = (scroll + view_h * 0.85).min(max_s)
                    }
                    DecodedKey::PageUp => scroll = (scroll - view_h * 0.85).max(0.0),
                    DecodedKey::Home => scroll = 0.0,
                    DecodedKey::End => scroll = max_s,
                    _ => dirty = false,
                }
            }
        }

        let hover = hover_enlace(&page, input_st.mouse_x, input_st.mouse_y, scroll);
        if hover != hover_prev {
            hover_prev = hover;
            dirty = true;
        }

        if input_st.click_left() {
            dirty = true;
            let hit = chrome::hit_chrome(input_st.mouse_x, input_st.mouse_y, fb_w);
            if hit != chrome::ChromeHit::UrlField {
                chrome_st.url_desenfocar();
            }
            match hit {
                chrome::ChromeHit::NewTab => {
                    if chrome_st.new_tab() {
                        let u = soso_web::rutas::demo_tab_url();
                        ir_a!(gfx_navigate(&u, &mut chrome_st, fb_w, &fb_dev, false));
                        // Pestaña nueva: la barra lista para escribir.
                        chrome_st.url_enfocar();
                    }
                }
                chrome::ChromeHit::CloseTab => {
                    chrome_st.active_tab_mut().scroll = scroll;
                    tab_cache[chrome_st.active] = Some(page.clone());
                    let cerrada = chrome_st.active;
                    if chrome_st.close_active_tab() {
                        tab_cache.remove(cerrada);
                        page = tab_cache[chrome_st.active]
                            .clone()
                            .unwrap_or_else(|| empty_page(fb_w));
                        if necesita_relayout(&page, fb_w) {
                            relayout(&mut page, fb_w);
                        }
                        scroll = chrome_st.active_tab().scroll;
                    }
                }
                chrome::ChromeHit::Tab(i) => {
                    if i != chrome_st.active && i < chrome_st.tabs.len() {
                        chrome_st.active_tab_mut().scroll = scroll;
                        tab_cache[chrome_st.active] = Some(page.clone());
                        chrome_st.select_tab(i);
                        page = match tab_cache[i].clone() {
                            Some(mut p) => {
                                if necesita_relayout(&p, fb_w) {
                                    relayout(&mut p, fb_w);
                                }
                                p
                            }
                            None => {
                                let u = chrome_st.active_tab().url_text.clone();
                                gfx_navigate(&u, &mut chrome_st, fb_w, &fb_dev, false)
                            }
                        };
                        let t = page.doc.page_title.clone();
                        actualizar_titulo_wm(&fb_dev, &page.doc, chrome_st.active_tab().url_text.as_str());
                        chrome_st.active_tab_mut().title = t;
                        scroll = chrome_st.active_tab().scroll;
                    }
                }
                chrome::ChromeHit::BookmarkList => {
                    ir_a!(gfx_navigate(bookmarks::SCHEME, &mut chrome_st, fb_w, &fb_dev, true));
                }
                chrome::ChromeHit::BookmarkStar => {
                    let url = chrome_st.active_tab().url_text.clone();
                    let title = page
                        .doc
                        .page_title
                        .clone()
                        .unwrap_or_else(|| url.clone());
                    let _ = bookmarks::toggle(&title, &url);
                }
                chrome::ChromeHit::Back => {
                    chrome_st.field_focus = None;
                    if let Some(u) = chrome_st.active_tab_mut().go_back() {
                        ir_a!(gfx_navigate(&u, &mut chrome_st, fb_w, &fb_dev, false));
                    }
                }
                chrome::ChromeHit::UrlField => {
                    if chrome_st.url_focus {
                        // Ya enfocada: el clic coloca el cursor.
                        let idx = renderer.url_indice_en(&chrome_st.url_edit, fb_w, input_st.mouse_x as f32);
                        chrome_st.url_poner_cursor(idx);
                    } else {
                        chrome_st.url_enfocar();
                    }
                }
                chrome::ChromeHit::Go => {
                    chrome_st.field_focus = None;
                    let u = if chrome_st.url_edit.trim().is_empty() {
                        chrome_st.active_tab().url_text.clone()
                    } else {
                        chrome_st.url_edit.trim().to_string()
                    };
                    ir_a!(gfx_navigate(&u, &mut chrome_st, fb_w, &fb_dev, true));
                }
                chrome::ChromeHit::None => {
                    if input_st.mouse_y as f32 >= layout::CHROME_HEIGHT {
                        match content_hit(&page, input_st.mouse_x, input_st.mouse_y, scroll) {
                            ContentHit::Link(href) => {
                                chrome_st.field_focus = None;
                                ir_a!(gfx_navigate(&href, &mut chrome_st, fb_w, &fb_dev, true));
                            }
                            ContentHit::Field(idx) => chrome_st.field_focus = Some(idx),
                            ContentHit::Submit(form_idx) => {
                                chrome_st.field_focus = None;
                                ir_a!(gfx_submit_form(&page, form_idx, &mut chrome_st, fb_w, &fb_dev));
                            }
                            ContentHit::None => {
                                chrome_st.field_focus = None;
                                if scroll_en_barra(fb_w, input_st.mouse_x, input_st.mouse_y) {
                                    let rel = (input_st.mouse_y as f32 - layout::CHROME_HEIGHT)
                                        / view_h.max(1.0);
                                    scroll = (rel * max_s).clamp(0.0, max_s);
                                }
                            }
                        }
                    }
                }
            }
        }

        if dirty || !wm {
            let bookmarked =
                bookmarks::contains_url(chrome_st.active_tab().url_text.as_str());
            chrome_st.tema_claro = input_st.tema_claro;
            chrome_st.ui_scale = input_st.ui_scale;
            renderer.draw_frame(
                &mut fb_dev,
                &page.doc,
                &page.boxes,
                scroll,
                page.content_h,
                hover,
                &chrome_st,
                &page.field_values,
                bookmarked,
            );
            let _ = fb_dev.present();
            dirty = false;
        }
        input_st.end_frame();
        libsoso::sys::sleep_ms(16);
    }
}

fn titulo_corto(spec: &str) -> &str {
    // Corte por caracteres: por bytes, una tilde en la posición 16 era un pánico.
    match spec.char_indices().nth(32) {
        Some((i, _)) => &spec[..i],
        None => spec,
    }
}

fn normaliza_url_grafico(s: &str) -> String {
    let s = s.trim();
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("file://")
        || lower.starts_with("soso:")
        || lower.starts_with("about:")
    {
        s.to_string()
    } else if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("https://{s}")
    }
}

fn actualizar_titulo_wm(
    fb: &soso_web::gui::fb::Framebuffer,
    doc: &soso_web::gui::layout::Document,
    spec: &str,
) {
    let t = doc
        .page_title
        .as_deref()
        .unwrap_or(spec);
    let _ = fb.enviar_titulo_wm(t);
}

fn hover_enlace(page: &TabPage, mx: i32, my: i32, scroll: f32) -> Option<usize> {
    let lb = caja_en(page, mx, my, scroll)?;
    match &page.doc.nodes[lb.node_idx] {
        soso_web::gui::layout::Node::Link { idx, .. } => Some(*idx),
        soso_web::gui::layout::Node::Image { link: Some((idx, _)), .. } => Some(*idx),
        _ => None,
    }
}

fn scroll_en_barra(fb_w: f32, mx: i32, my: i32) -> bool {
    use soso_web::gui::layout;
    (my as f32) >= layout::CHROME_HEIGHT && (mx as f32) >= fb_w - layout::SCROLLBAR_W
}
