//! Motor de layout: flujo en línea, bloques, flex, grid, float y position.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::box_tree::{BoxChild, BoxDocument, BoxNode};
use crate::computed::{
    resolve_length_opt, ComputedStyle, Display, Float, FlexDirection,
    GridTrackSize, JustifyContent, Length, Position,
};
use crate::html::{TEXT_ALIGN_CENTER, TEXT_ALIGN_RIGHT};

pub const MAX_DEPTH: usize = 48;
pub const MAX_BOXES: usize = 4000;

/// Mide el ancho en píxeles de un texto a un tamaño. El navegador instala uno
/// que usa la fuente real; sin él se estima con un ancho medio por carácter.
/// Mide `texto` a `tamaño` px: (texto, tamaño, negrita, monoespaciada).
pub type Medidor = fn(&str, f32, bool, bool) -> f32;

static mut MEDIDOR: Option<Medidor> = None;

/// Instala el medidor de texto (una vez, al cargar la fuente).
pub fn set_medidor(m: Medidor) {
    // SAFETY: soso-web es de un solo hilo y lo instala antes de maquetar.
    unsafe { MEDIDOR = Some(m) }
}

pub fn medir(text: &str, size: f32, bold: bool) -> f32 {
    medir_con(text, size, bold, false)
}

pub fn medir_con(text: &str, size: f32, bold: bool, mono: bool) -> f32 {
    // SAFETY: ver `set_medidor`.
    match unsafe { MEDIDOR } {
        Some(m) => m(text, size, bold, mono),
        None => {
            let k = if mono { 0.6 } else { 0.55 };
            text.chars().count() as f32 * size * k + if bold { 1.0 } else { 0.0 }
        }
    }
}

/// Ancho del espacio entre palabras: el de la fuente si hay medidor.
fn ancho_espacio(size: f32, bold: bool, mono: bool) -> f32 {
    // SAFETY: ver `set_medidor`.
    match unsafe { MEDIDOR } {
        Some(m) => m(" ", size, bold, mono).max(size * 0.2),
        None => size * if mono { 0.6 } else { 0.28 },
    }
}

#[derive(Clone, Debug)]
pub enum LaidKind {
    Text {
        text: String,
        link_idx: Option<usize>,
    },
    Image {
        idx: usize,
        alt: String,
    },
    FormInput {
        form_idx: usize,
        field_idx: usize,
        password: bool,
    },
    FormSubmit {
        form_idx: usize,
        label: String,
    },
    Block,
}

#[derive(Clone, Debug)]
pub struct LaidBox {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub style: ComputedStyle,
    pub kind: LaidKind,
}

pub struct LayoutResult {
    pub boxes: Vec<LaidBox>,
    pub content_height: f32,
}

struct LayoutCtx<'a> {
    doc: &'a BoxDocument,
    out: Vec<LaidBox>,
    float_left: f32,
    float_right: f32,
    depth: usize,
}

pub fn layout_tree(doc: &BoxDocument, viewport_w: f32, pad_x: f32) -> LayoutResult {
    let content_w = (viewport_w - pad_x * 2.0).max(40.0);
    let mut ctx = LayoutCtx {
        doc,
        out: Vec::new(),
        float_left: 0.0,
        float_right: 0.0,
        depth: 0,
    };
    let root = doc.root;
    let h = layout_node(&mut ctx, root, pad_x, 0.0, content_w, None);
    LayoutResult {
        content_height: h + 16.0,
        boxes: ctx.out,
    }
}

/// Ancho y desplazamiento de un bloque: `width`/`max-width` y márgenes `auto`.
fn ancho_bloque(st: &ComputedStyle, avail: f32) -> (f32, f32) {
    let m = &st.margin;
    let libre = (avail - m.left - m.right).max(1.0);
    let mut w = match resolve_length_opt(st.width, avail, st.font_size) {
        // `width` es de la caja de contenido: se suman relleno y borde.
        Some(px) => px + st.padding.left + st.padding.right + st.border_width.left + st.border_width.right,
        None => libre,
    };
    if let Some(mx) = resolve_length_opt(st.max_width, avail, st.font_size) {
        let mx = mx + st.padding.left + st.padding.right;
        w = w.min(mx);
    }
    w = w.min(libre).max(1.0);
    let sobra = (libre - w).max(0.0);
    let dx = match (st.margin_left_auto, st.margin_right_auto) {
        (true, true) => sobra / 2.0,
        (true, false) => sobra,
        _ => 0.0,
    };
    (w, m.left + dx)
}

fn layout_node(
    ctx: &mut LayoutCtx,
    idx: usize,
    x: f32,
    mut y: f32,
    avail_w: f32,
    containing_h: Option<f32>,
) -> f32 {
    if ctx.depth >= MAX_DEPTH || ctx.out.len() >= MAX_BOXES {
        return y;
    }
    let Some(node) = ctx.doc.node(idx).cloned() else {
        return y;
    };
    if node.style.display == Display::None {
        return y;
    }

    ctx.depth += 1;
    let margin = &node.style.margin;
    y += margin.top;
    let (inner_w, dx) = ancho_bloque(&node.style, avail_w);
    let x0 = x + dx;

    if node.tag == "hr" {
        let mut st = node.style.clone();
        st.background_color = if st.border_color != 0 { st.border_color } else { 0xFF_C0_C4_CC };
        st.border_width = Default::default();
        push_laid(ctx, x0, y, inner_w, 1.0, st, LaidKind::Block);
        ctx.depth -= 1;
        return y + 1.0 + margin.bottom;
    }

    let taken = match node.style.display {
        Display::Block if node.tag == "table" => layout_table(ctx, &node, idx, x0, y, inner_w),
        Display::Flex => layout_flex(ctx, &node, idx, x0, y, inner_w),
        Display::Grid => layout_grid(ctx, &node, idx, x0, y, inner_w),
        Display::Inline | Display::InlineBlock | Display::Block | Display::None => {
            layout_block(ctx, &node, idx, x0, y, inner_w)
        }
    };

    let mut box_h = taken;
    if let Some(hh) = resolve_length_opt(node.style.height, containing_h.unwrap_or(0.0), node.style.font_size) {
        if hh > 0.0 && matches!(node.style.height, Length::Px(_)) {
            box_h = box_h.max(hh);
        }
    }
    if node.style.position == Position::Absolute || node.style.position == Position::Fixed {
        ctx.depth -= 1;
        return y - margin.top;
    }

    if node.style.float != Float::None {
        let w = box_w_for_node(&node, inner_w);
        if node.style.float == Float::Left {
            ctx.float_left = ctx.float_left.max(w);
        } else {
            ctx.float_right = ctx.float_right.max(w);
        }
    }

    y += box_h + margin.bottom;
    ctx.depth -= 1;
    y
}

fn box_w_for_node(node: &BoxNode, avail: f32) -> f32 {
    resolve_length_opt(node.style.width, avail, node.style.font_size).unwrap_or(avail)
}

fn layout_block(ctx: &mut LayoutCtx, node: &BoxNode, idx: usize, x: f32, y: f32, w: f32) -> f32 {
    let pad = &node.style.padding;
    let bw = &node.style.border_width;
    let cx = x + pad.left + bw.left;
    let cw = (w - pad.left - pad.right - bw.left - bw.right).max(1.0);
    let cy = y + pad.top + bw.top;

    let shell = if node.style.background_color != 0
        || bw.top > 0.0
        || bw.bottom > 0.0
        || bw.left > 0.0
        || bw.right > 0.0
    {
        let i = ctx.out.len();
        push_block_shell(ctx, node, x, y, w, 0.0);
        Some(i)
    } else {
        None
    };

    let end = layout_flow_children(ctx, node, idx, cx, cy, cw);
    let mut h = (end - y) + pad.bottom + bw.bottom;
    let vacio = end <= cy + 0.01;
    if vacio && shell.is_none() {
        h = 0.0;
    }
    if let Some(i) = shell {
        if let Some(b) = ctx.out.get_mut(i) {
            b.h = h;
        }
    }
    h
}

fn layout_flex(ctx: &mut LayoutCtx, node: &BoxNode, idx: usize, x: f32, y: f32, w: f32) -> f32 {
    let pad = &node.style.padding;
    let cx = x + pad.left;
    let cw = (w - pad.left - pad.right).max(1.0);
    let child_idxs: Vec<usize> = element_children(ctx, idx)
        .into_iter()
        .filter(|&c| ctx.doc.node(c).is_some_and(|n| n.style.display != Display::None))
        .collect();
    if child_idxs.is_empty() {
        return layout_block(ctx, node, idx, x, y, w);
    }
    let shell = if node.style.background_color != 0 {
        let i = ctx.out.len();
        push_block_shell(ctx, node, x, y, w, 0.0);
        Some(i)
    } else {
        None
    };

    let row = matches!(
        node.style.flex_direction,
        FlexDirection::Row | FlexDirection::RowReverse
    );
    let total = if row {
        let gap = node.style.column_gap;
        let n = child_idxs.len() as f32;
        let total_gap = gap * (n - 1.0).max(0.0);
        let mut widths: Vec<f32> = Vec::new();
        let mut grow_sum = 0.0f32;
        for &ci in &child_idxs {
            let st = &ctx.doc.node(ci).unwrap().style;
            grow_sum += st.flex_grow;
            let basis = resolve_length_opt(st.flex_basis, cw, st.font_size)
                .filter(|b| *b > 0.0 || st.flex_grow > 0.0)
                .or_else(|| resolve_length_opt(st.width, cw, st.font_size))
                .unwrap_or_else(|| contenido_preferido(ctx, ci, cw));
            widths.push(basis);
        }
        let fixed: f32 = widths.iter().sum();
        let free = cw - total_gap - fixed;
        if free > 0.0 && grow_sum > 0.0 {
            for (i, &ci) in child_idxs.iter().enumerate() {
                let st = &ctx.doc.node(ci).unwrap().style;
                if st.flex_grow > 0.0 {
                    widths[i] += free * (st.flex_grow / grow_sum);
                }
            }
        } else if free < 0.0 && node.style.flex_wrap == crate::computed::FlexWrap::Nowrap {
            // Encoger en proporción para que quepan.
            let escala = ((cw - total_gap) / fixed.max(1.0)).max(0.05);
            for wd in widths.iter_mut() {
                *wd *= escala;
            }
        }
        let usado: f32 = widths.iter().sum::<f32>() + total_gap;
        let mut cx2 = cx
            + match node.style.justify_content {
                JustifyContent::Center => ((cw - usado) / 2.0).max(0.0),
                JustifyContent::FlexEnd => (cw - usado).max(0.0),
                _ => 0.0,
            };
        let extra_gap = if node.style.justify_content == JustifyContent::SpaceBetween && n > 1.0 {
            ((cw - usado) / (n - 1.0)).max(0.0)
        } else {
            0.0
        };
        let mut max_h = 0.0f32;
        let mut fila_y = y + pad.top;
        let mut fila_x0 = cx2;
        for (i, &ci) in child_idxs.iter().enumerate() {
            let cw2 = widths.get(i).copied().unwrap_or(cw / n);
            if node.style.flex_wrap == crate::computed::FlexWrap::Wrap
                && cx2 > fila_x0
                && cx2 + cw2 > cx + cw + 0.5
            {
                fila_y += max_h + node.style.row_gap;
                max_h = 0.0;
                cx2 = cx;
                fila_x0 = cx;
            }
            let h = layout_node(ctx, ci, cx2, fila_y, cw2, None);
            max_h = max_h.max(h - fila_y);
            cx2 += cw2 + gap + extra_gap;
        }
        (fila_y - y) + max_h + pad.bottom
    } else {
        let gap = node.style.row_gap;
        let mut cy = y + pad.top;
        for &ci in &child_idxs {
            cy = layout_node(ctx, ci, cx, cy, cw, None) + gap;
        }
        cy - gap - y + pad.bottom
    };
    if let Some(i) = shell {
        if let Some(b) = ctx.out.get_mut(i) {
            b.h = total;
        }
    }
    total
}

/// Ancho que pediría un hijo de flex sin `flex-basis` ni `width`: su texto en
/// una línea, con tope en el ancho disponible.
fn contenido_preferido(ctx: &LayoutCtx, idx: usize, max: f32) -> f32 {
    fn rec(ctx: &LayoutCtx, idx: usize, depth: usize) -> f32 {
        let Some(n) = ctx.doc.node(idx) else {
            return 0.0;
        };
        if depth > 8 || n.style.display == Display::None {
            return 0.0;
        }
        let st = &n.style;
        let extra = st.padding.left + st.padding.right + st.margin.left + st.margin.right;
        if let Some(Length::Px(px)) = Some(st.width) {
            return px + extra;
        }
        let mut linea = 0.0f32;
        let mut mejor = 0.0f32;
        for c in &n.children {
            match c {
                BoxChild::Text(t) => {
                    for (k, l) in t.split('\n').enumerate() {
                        if k > 0 {
                            mejor = mejor.max(linea);
                            linea = 0.0;
                        }
                        linea += medir_con(l.trim(), st.font_size, st.bold, st.mono) + st.font_size * 0.3;
                    }
                }
                BoxChild::Link { idx, .. } => {
                    if let Some(l) = ctx.doc.links.iter().find(|l| l.idx == *idx) {
                        linea += medir_con(&l.text, st.font_size, st.bold, st.mono) + st.font_size * 0.3;
                    }
                }
                BoxChild::Image { idx } => {
                    linea += ctx.doc.images.iter().find(|i| i.idx == *idx).map(|i| i.width as f32).unwrap_or(64.0);
                }
                BoxChild::FormInput { .. } => linea += 200.0,
                BoxChild::FormSubmit { label, .. } => linea += medir(label, 14.0, false) + 20.0,
                BoxChild::Element(e) => {
                    let w = rec(ctx, *e, depth + 1);
                    // Las celdas de una fila van una al lado de otra.
                    let inline = n.tag == "tr"
                        || ctx
                            .doc
                            .node(*e)
                            .is_some_and(|x| matches!(x.style.display, Display::Inline | Display::InlineBlock));
                    if inline {
                        linea += w;
                        if n.tag == "tr" {
                            // Separación y holgura por celda de `layout_table`.
                            linea += 6.0;
                        }
                    } else {
                        mejor = mejor.max(linea).max(w);
                        linea = 0.0;
                    }
                }
            }
        }
        mejor.max(linea) + extra
    }
    rec(ctx, idx, 0).clamp(1.0, max)
}

/// Ancho mínimo de un nodo: su palabra (o imagen) más ancha, sin partir.
fn contenido_minimo(ctx: &LayoutCtx, idx: usize) -> f32 {
    fn rec(ctx: &LayoutCtx, idx: usize, depth: usize) -> f32 {
        let Some(n) = ctx.doc.node(idx) else {
            return 0.0;
        };
        if depth > 8 || n.style.display == Display::None {
            return 0.0;
        }
        let st = &n.style;
        let extra = st.padding.left + st.padding.right + st.margin.left + st.margin.right;
        if let Length::Px(px) = st.width {
            return px + extra;
        }
        let palabras = |t: &str| -> f32 {
            if st.pre {
                return t.split('\n').map(|l| medir_con(l, st.font_size, st.bold, st.mono)).fold(0.0, f32::max);
            }
            t.split(crate::html::es_espacio)
                .filter(|w| !w.is_empty())
                .map(|w| medir_con(w, st.font_size, st.bold, st.mono))
                .fold(0.0, f32::max)
        };
        // El texto y los enlaces seguidos se juntan: «[<a>tarball</a>]» es una
        // sola palabra que no se puede partir.
        let mut m = 0.0f32;
        let mut seguido = String::new();
        for c in &n.children {
            let w = match c {
                BoxChild::Text(t) => {
                    seguido.push_str(t);
                    continue;
                }
                BoxChild::Link { idx, espacio } => {
                    if let Some(l) = ctx.doc.links.iter().find(|l| l.idx == *idx) {
                        if *espacio {
                            seguido.push(' ');
                        }
                        seguido.push_str(&l.text);
                    }
                    continue;
                }
                BoxChild::Image { idx } => ctx
                    .doc
                    .images
                    .iter()
                    .find(|i| i.idx == *idx)
                    .map(|i| i.width as f32)
                    .unwrap_or(64.0),
                BoxChild::FormInput { .. } => 60.0,
                BoxChild::FormSubmit { label, .. } => medir(label, 14.0, false) + 20.0,
                BoxChild::Element(e) => rec(ctx, *e, depth + 1),
            };
            m = m.max(w).max(palabras(&seguido));
            seguido.clear();
        }
        m = m.max(palabras(&seguido));
        m + extra
    }
    rec(ctx, idx, 0)
}

fn layout_grid(ctx: &mut LayoutCtx, node: &BoxNode, idx: usize, x: f32, y: f32, w: f32) -> f32 {
    let cols = &node.style.grid_columns.tracks;
    if cols.is_empty() {
        return layout_block(ctx, node, idx, x, y, w);
    }
    let col_gap = node.style.column_gap;
    let row_gap = node.style.row_gap;
    let inner_w = (w - node.style.padding.left - node.style.padding.right).max(1.0);
    let col_widths = resolve_tracks(cols, inner_w, col_gap);
    let ncols = col_widths.len().max(1);
    let child_idxs = element_children(ctx, idx);
    let shell = if node.style.background_color != 0 {
        let i = ctx.out.len();
        push_block_shell(ctx, node, x, y, w, 0.0);
        Some(i)
    } else {
        None
    };
    let mut cy = y + node.style.padding.top;
    let mut row_h = 0.0f32;
    let mut col = 0usize;
    let mut row_x = x + node.style.padding.left;
    for &ci in &child_idxs {
        let cw = col_widths[col];
        let bottom = layout_node(ctx, ci, row_x, cy, cw, None);
        row_h = row_h.max(bottom - cy);
        col += 1;
        if col >= ncols {
            col = 0;
            cy += row_h + row_gap;
            row_h = 0.0;
            row_x = x + node.style.padding.left;
        } else {
            row_x += cw + col_gap;
        }
    }
    if col != 0 {
        cy += row_h;
    } else if !child_idxs.is_empty() {
        cy -= row_gap;
    }
    let h = cy - y + node.style.padding.bottom;
    if let Some(i) = shell {
        if let Some(b) = ctx.out.get_mut(i) {
            b.h = h;
        }
    }
    h
}

/// Tabla: filas `<tr>` y celdas `<td>`/`<th>` en columnas. El ancho de cada
/// columna es el que pide su contenido más largo; si no caben, se reparten en
/// proporción. Antes cada celda iba en su propia línea.
fn layout_table(ctx: &mut LayoutCtx, node: &BoxNode, idx: usize, x: f32, y: f32, w: f32) -> f32 {
    // (fila, celdas): la fila se guarda para pintar su fondo (`tr:nth-child(odd)`).
    let filas: Vec<(usize, Vec<usize>)> = element_children(ctx, idx)
        .into_iter()
        .filter(|&r| ctx.doc.node(r).is_some_and(|n| n.tag == "tr" && n.style.display != Display::None))
        .map(|r| {
            let celdas = element_children(ctx, r)
                .into_iter()
                .filter(|&c| ctx.doc.node(c).is_some_and(|n| n.style.display != Display::None))
                .collect();
            (r, celdas)
        })
        .collect();
    // `colspan`: cada celda ocupa `span` columnas seguidas.
    let span = |ctx: &LayoutCtx, c: usize| -> usize {
        ctx.doc
            .node(c)
            .and_then(|n| n.attrs.iter().find(|(k, _)| k == "colspan"))
            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, 64)
    };
    let ncols = filas
        .iter()
        .map(|f| f.1.iter().map(|&c| span(ctx, c)).sum::<usize>())
        .max()
        .unwrap_or(0);
    if ncols == 0 {
        return layout_block(ctx, node, idx, x, y, w);
    }
    let st = &node.style;
    let bw = &st.border_width;
    let cx0 = x + st.padding.left + bw.left;
    let cw = (w - st.padding.left - st.padding.right - bw.left - bw.right).max(1.0);
    let sep = 4.0f32;
    let disponible = (cw - sep * (ncols as f32 - 1.0)).max(ncols as f32);
    // Por columna: mínimo (palabra más ancha) y preferido (todo en una línea).
    let mut minimos = alloc::vec![0.0f32; ncols];
    let mut anchos = alloc::vec![0.0f32; ncols];
    // Primero las celdas de una columna; luego las que abarcan varias reparten
    // lo que les falte entre sus columnas.
    let mut abarcan: Vec<(usize, usize, f32, f32)> = Vec::new();
    for (_, f) in &filas {
        let mut col = 0usize;
        for &c in f {
            let n = span(ctx, c);
            let pref = contenido_preferido(ctx, c, disponible) + 2.0;
            let min = (contenido_minimo(ctx, c) + 2.0).min(pref);
            if n == 1 {
                anchos[col] = anchos[col].max(pref);
                minimos[col] = minimos[col].max(min);
            } else {
                abarcan.push((col, n.min(ncols - col), pref, min));
            }
            col += n;
        }
    }
    for (col, n, pref, min) in abarcan {
        let tramo = col..col + n;
        let hueco = sep * (n as f32 - 1.0);
        let falta = pref - hueco - anchos[tramo.clone()].iter().sum::<f32>();
        if falta > 0.0 {
            anchos[tramo.clone()].iter_mut().for_each(|a| *a += falta / n as f32);
        }
        let falta = min - hueco - minimos[tramo.clone()].iter().sum::<f32>();
        if falta > 0.0 {
            minimos[tramo].iter_mut().for_each(|a| *a += falta / n as f32);
        }
    }
    let total: f32 = anchos.iter().sum();
    let total_min: f32 = minimos.iter().sum();
    let ancho_fijo = matches!(st.width, Length::Px(_) | Length::Percent(_));
    if total > disponible {
        if total_min >= disponible {
            // Ni el mínimo cabe: cada columna a su mínimo (la tabla se sale).
            anchos.clone_from(&minimos);
        } else {
            // Entre el mínimo y el preferido, en proporción a lo que sobra.
            let f = (disponible - total_min) / (total - total_min).max(1.0);
            for (a, m) in anchos.iter_mut().zip(&minimos) {
                *a = *m + (*a - *m) * f;
            }
        }
    } else if ancho_fijo && total > 0.0 {
        let k = disponible / total;
        for a in anchos.iter_mut() {
            *a *= k;
        }
    }
    let shell = if st.background_color != 0 || bw.top > 0.0 {
        let i = ctx.out.len();
        push_block_shell(ctx, node, x, y, w, 0.0);
        Some(i)
    } else {
        None
    };
    let mut cy = y + st.padding.top + bw.top;
    let ancho_filas = anchos.iter().sum::<f32>() + sep * (ncols as f32 - 1.0);
    for (fi, (tr, f)) in filas.iter().enumerate() {
        let mut cx = cx0;
        let mut alto = 0.0f32;
        // Fondo de la fila: caja de bloque bajo las celdas, con la altura de la fila.
        let fondo_fila = match ctx.doc.node(*tr) {
            Some(n) if n.style.background_color >> 24 != 0 => {
                let mut fila = n.clone();
                fila.style.border_width = Default::default();
                let i = ctx.out.len();
                push_block_shell(ctx, &fila, cx0, cy, ancho_filas, 0.0);
                Some(i)
            }
            _ => None,
        };
        let mut col = 0usize;
        for &c in f {
            let n = span(ctx, c).min(ncols.saturating_sub(col)).max(1);
            if col >= ncols {
                break;
            }
            let cw = anchos[col..col + n].iter().sum::<f32>() + sep * (n as f32 - 1.0);
            let fin = layout_node(ctx, c, cx, cy, cw, None);
            alto = alto.max(fin - cy);
            cx += cw + sep;
            col += n;
        }
        if let Some(b) = fondo_fila.and_then(|i| ctx.out.get_mut(i)) {
            b.h = alto;
        }
        cy += alto;
        if fi + 1 < filas.len() {
            cy += 2.0;
        }
    }
    let h = cy - y + st.padding.bottom + bw.bottom;
    if let Some(i) = shell {
        if let Some(b) = ctx.out.get_mut(i) {
            b.h = h;
            // La caja de una tabla sin ancho fijo abarca sus columnas, no la línea.
            if !ancho_fijo {
                b.w = (anchos.iter().sum::<f32>() + sep * (ncols as f32 - 1.0)
                    + st.padding.left + st.padding.right + bw.left + bw.right)
                    .min(w);
            }
        }
    }
    h
}

fn resolve_tracks(tracks: &[GridTrackSize], total_w: f32, gap: f32) -> Vec<f32> {
    let n = tracks.len().max(1);
    let gap_total = gap * (n as f32 - 1.0).max(0.0);
    let mut fr_sum = 0.0f32;
    let mut fixed = 0.0f32;
    for t in tracks {
        match t {
            GridTrackSize::Fr(fr) => fr_sum += fr,
            GridTrackSize::Px(px) => fixed += px,
            GridTrackSize::Percent(p) => fixed += total_w * p / 100.0,
        }
    }
    let free = (total_w - gap_total - fixed).max(0.0);
    tracks
        .iter()
        .map(|t| match t {
            GridTrackSize::Fr(fr) if fr_sum > 0.0 => free * (fr / fr_sum),
            GridTrackSize::Px(px) => *px,
            GridTrackSize::Percent(p) => total_w * p / 100.0,
            _ => free / n as f32,
        })
        .collect()
}

/// Contexto de formato en línea: coloca palabras, enlaces, imágenes y
/// controles uno detrás de otro y parte en líneas. Antes cada trozo empezaba
/// línea propia: «Hola <a>mundo</a>.» salía en tres renglones.
struct Linea {
    x0: f32,
    w: f32,
    y: f32,
    cur_x: f32,
    alto: f32,
    /// Cajas de la línea actual en `ctx.out`, para alinearlas al cerrar.
    desde: usize,
    align: u8,
    /// Hay que poner un espacio antes de lo siguiente.
    espacio: bool,
}

impl Linea {
    fn nueva(x: f32, y: f32, w: f32, align: u8, desde: usize) -> Self {
        Self {
            x0: x,
            w,
            y,
            cur_x: 0.0,
            alto: 0.0,
            desde,
            align,
            espacio: false,
        }
    }

    fn cerrar(&mut self, ctx: &mut LayoutCtx, min_alto: f32) {
        let hay = ctx.out.len() > self.desde;
        if hay {
            let ancho = self.cur_x;
            let dx = match self.align {
                TEXT_ALIGN_CENTER => ((self.w - ancho) / 2.0).max(0.0),
                TEXT_ALIGN_RIGHT => (self.w - ancho).max(0.0),
                _ => 0.0,
            };
            let alto = self.alto;
            for b in &mut ctx.out[self.desde..] {
                b.x += dx;
                // Alinear por abajo lo más bajo que la línea (texto junto a una imagen).
                if !matches!(b.kind, LaidKind::Block) && b.h < alto {
                    b.y += alto - b.h;
                }
            }
            self.y += self.alto;
        } else if min_alto > 0.0 {
            self.y += min_alto;
        }
        self.cur_x = 0.0;
        self.alto = 0.0;
        self.espacio = false;
        self.desde = ctx.out.len();
    }

    fn colocar(&mut self, ctx: &mut LayoutCtx, w: f32, h: f32, style: ComputedStyle, kind: LaidKind) {
        let sep = if self.espacio && self.cur_x > 0.0 {
            ancho_espacio(style.font_size, style.bold, style.mono)
        } else {
            0.0
        };
        if self.cur_x > 0.0 && self.cur_x + sep + w > self.w + 0.5 {
            self.cerrar(ctx, 0.0);
            return self.colocar(ctx, w, h, style, kind);
        }
        self.cur_x += sep;
        push_laid(ctx, self.x0 + self.cur_x, self.y, w, h, style, kind);
        self.cur_x += w;
        self.alto = self.alto.max(h);
        self.espacio = false;
    }

    fn texto(&mut self, ctx: &mut LayoutCtx, style: &ComputedStyle, text: &str, link: Option<usize>) {
        let fs = style.font_size.max(8.0);
        let lh = (fs * style.line_height).max(fs);
        if style.pre {
            for (k, l) in text.split('\n').enumerate() {
                if k > 0 {
                    self.cerrar(ctx, lh);
                }
                if !l.is_empty() {
                    let w = medir_con(l, fs, style.bold, style.mono);
                    self.colocar(ctx, w, lh, style.clone(), LaidKind::Text { text: l.to_string(), link_idx: link });
                }
            }
            return;
        }
        let espacio_w = ancho_espacio(fs, style.bold, style.mono);
        for (k, parte) in text.split('\n').enumerate() {
            if k > 0 {
                self.cerrar(ctx, lh);
            }
            // Un texto suelto lleva delante el espacio del original si lo había
            // (lo pone el parser); sin él va pegado a lo anterior («<a>x</a>.»).
            if k == 0 && link.is_none() {
                self.espacio = parte.starts_with(crate::html::es_espacio);
            }
            if parte.trim_start().starts_with(['.', ',', ';', ':', '!', '?', ')', '»', '”', '…']) {
                self.espacio = false;
            }
            // Las palabras se agrupan en un único trozo por línea: menos cajas.
            let mut trozo = String::new();
            let mut trozo_w = 0.0f32;
            for word in parte.split(crate::html::es_espacio).filter(|w| !w.is_empty()) {
                let ww = medir_con(word, fs, style.bold, style.mono);
                // Separación que `colocar` pondrá delante del trozo.
                let sep0 = if self.espacio && self.cur_x > 0.0 { espacio_w } else { 0.0 };
                let fin = if trozo.is_empty() {
                    self.cur_x + sep0 + ww
                } else {
                    self.cur_x + sep0 + trozo_w + espacio_w + ww
                };
                if fin > self.w + 0.5 && (self.cur_x > 0.0 || !trozo.is_empty()) {
                    if !trozo.is_empty() {
                        let t = core::mem::take(&mut trozo);
                        self.colocar(ctx, trozo_w, lh, style.clone(), LaidKind::Text { text: t, link_idx: link });
                        trozo_w = 0.0;
                    }
                    self.cerrar(ctx, 0.0);
                }
                if !trozo.is_empty() {
                    trozo.push(' ');
                    trozo_w += espacio_w;
                }
                trozo.push_str(word);
                trozo_w += ww;
            }
            if !trozo.is_empty() {
                self.colocar(ctx, trozo_w, lh, style.clone(), LaidKind::Text { text: trozo, link_idx: link });
                self.espacio = true;
            }
        }
    }
}

fn es_en_linea(ctx: &LayoutCtx, ci: usize) -> bool {
    ctx.doc
        .node(ci)
        .is_some_and(|n| matches!(n.style.display, Display::Inline) && n.style.float == Float::None)
}

fn layout_flow_children(
    ctx: &mut LayoutCtx,
    node: &BoxNode,
    _idx: usize,
    x: f32,
    y: f32,
    w: f32,
) -> f32 {
    let mut linea = Linea::nueva(x, y, w, node.style.text_align, ctx.out.len());
    let mut float_y_max = y;
    // El fondo y el borde del bloque ya los pinta su caja: el texto suelto no
    // los repite (los de un elemento en línea sí van con su texto).
    let mut st = node.style.clone();
    st.background_color = 0;
    st.border_width = Default::default();
    hijos_en_flujo(ctx, node, &st, &mut linea, &mut float_y_max);
    linea.cerrar(ctx, 0.0);
    linea.y.max(float_y_max)
}

/// Contenido de un elemento `display: inline` dentro de la línea del padre, con
/// su propio estilo (negrita, color, fondo…).
fn flujo_en_linea(ctx: &mut LayoutCtx, node: &BoxNode, linea: &mut Linea, float_y_max: &mut f32) {
    if ctx.depth >= MAX_DEPTH {
        return;
    }
    ctx.depth += 1;
    let st = node.style.clone();
    // Relleno horizontal del elemento en línea (`li { display: inline; padding: 0 1em }`).
    if st.padding.left > 0.0 {
        if linea.espacio && linea.cur_x > 0.0 {
            linea.cur_x += ancho_espacio(st.font_size, st.bold, st.mono);
            linea.espacio = false;
        }
        linea.cur_x += st.padding.left;
    }
    hijos_en_flujo(ctx, node, &st, linea, float_y_max);
    if st.padding.right > 0.0 {
        linea.cur_x += st.padding.right;
    }
    ctx.depth -= 1;
}

/// Coloca los hijos de `node` en la línea en curso. Lo comparten los bloques y
/// los elementos en línea: un `<label>` con su `<input>` o un `<b>` con un
/// enlace siguen la misma regla que el texto suelto, y un bloque dentro de un
/// elemento en línea corta la línea como en un navegador.
fn hijos_en_flujo(
    ctx: &mut LayoutCtx,
    node: &BoxNode,
    st: &ComputedStyle,
    linea: &mut Linea,
    float_y_max: &mut f32,
) {
    // La viñeta de `<li>` va como texto: con `list-style: none` o `display:
    // inline` (no es `list-item`) se quita.
    let sin_vineta = node.tag == "li" && (st.list_none || st.display == Display::Inline);
    let (x, w) = (linea.x0, linea.w);
    for (k, child) in node.children.iter().enumerate() {
        match child {
            BoxChild::Text(t) if sin_vineta && k == 0 => {
                let resto = t.strip_prefix("• ").unwrap_or(t);
                if !resto.is_empty() {
                    linea.texto(ctx, st, resto, None);
                }
            }
            BoxChild::Text(t) => linea.texto(ctx, st, t, None),
            BoxChild::Element(ci) => {
                let ci = *ci;
                let Some(child_node) = ctx.doc.node(ci) else {
                    continue;
                };
                if child_node.style.display == Display::None
                    || child_node.style.position == Position::Absolute
                    || child_node.style.position == Position::Fixed
                {
                    continue;
                }
                if es_en_linea(ctx, ci) {
                    let hijo = child_node.clone();
                    flujo_en_linea(ctx, &hijo, linea, float_y_max);
                    continue;
                }
                linea.cerrar(ctx, 0.0);
                if child_node.style.float != Float::None {
                    // Un float sin ancho se ajusta a su contenido; con el ancho
                    // entero un `float: right` acababa a la izquierda.
                    let fw = resolve_length_opt(child_node.style.width, w, child_node.style.font_size)
                        .unwrap_or_else(|| contenido_preferido(ctx, ci, w))
                        .min(w);
                    let fx = if child_node.style.float == Float::Left {
                        x
                    } else {
                        x + w - fw
                    };
                    let fin = layout_node(ctx, ci, fx, linea.y, fw, None);
                    *float_y_max = float_y_max.max(fin);
                    // Sin flujo alrededor de floats: lo siguiente va debajo.
                    linea.y = fin;
                    linea.desde = ctx.out.len();
                    continue;
                }
                linea.y = layout_node(ctx, ci, x, linea.y, w, None);
                linea.desde = ctx.out.len();
            }
            BoxChild::Link { idx: li, espacio } => {
                if let Some(link) = ctx.doc.links.iter().find(|l| l.idx == *li) {
                    let text = link.text.clone();
                    linea.espacio = *espacio;
                    linea.texto(ctx, st, &text, Some(*li));
                }
            }
            BoxChild::Image { idx: ii } => {
                let (alt, dw, dh) = image_size(ctx, *ii, w);
                linea.colocar(ctx, dw, dh, st.clone(), LaidKind::Image { idx: *ii, alt });
                linea.espacio = true;
            }
            BoxChild::FormInput { form_idx, field_idx } => {
                let pw = ctx
                    .doc
                    .form_fields
                    .iter()
                    .find(|f| f.field_idx == *field_idx)
                    .is_some_and(|f| f.password);
                linea.espacio = true;
                linea.colocar(
                    ctx,
                    w.min(260.0),
                    28.0,
                    st.clone(),
                    LaidKind::FormInput { form_idx: *form_idx, field_idx: *field_idx, password: pw },
                );
                linea.espacio = true;
            }
            BoxChild::FormSubmit { form_idx, label } => {
                linea.espacio = true;
                let bw = (medir(label, 14.0, false) + 20.0).min(w);
                linea.colocar(
                    ctx,
                    bw,
                    28.0,
                    st.clone(),
                    LaidKind::FormSubmit { form_idx: *form_idx, label: label.clone() },
                );
                linea.espacio = true;
            }
        }
    }
}

fn element_children(ctx: &LayoutCtx, idx: usize) -> Vec<usize> {
    ctx.doc
        .node(idx)
        .map(|n| {
            n.children
                .iter()
                .filter_map(|c| match c {
                    BoxChild::Element(i) => Some(*i),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn image_size(ctx: &LayoutCtx, idx: usize, max_w: f32) -> (String, f32, f32) {
    let Some(img) = ctx.doc.images.iter().find(|i| i.idx == idx) else {
        return (String::new(), 64.0, 64.0);
    };
    let mut w = img.width as f32;
    let mut h = img.height as f32;
    if w == 0.0 && h == 0.0 {
        w = 64.0;
        h = 64.0;
    } else if w == 0.0 {
        w = h;
    } else if h == 0.0 {
        h = w;
    }
    if w > max_w {
        let s = max_w / w;
        w = max_w;
        h = (h * s).max(1.0);
    }
    (img.alt.clone(), w, h)
}

fn push_block_shell(ctx: &mut LayoutCtx, node: &BoxNode, x: f32, y: f32, w: f32, h: f32) {
    push_laid(
        ctx,
        x,
        y,
        w,
        h,
        node.style.clone(),
        LaidKind::Block,
    );
}

fn push_laid(ctx: &mut LayoutCtx, x: f32, y: f32, w: f32, h: f32, style: ComputedStyle, kind: LaidKind) {
    if ctx.out.len() >= MAX_BOXES {
        return;
    }
    ctx.out.push(LaidBox {
        x,
        y,
        w,
        h,
        style,
        kind,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::vec;
    use crate::box_tree::{BoxChild, BoxDocument, BoxNode};
    use crate::computed::{ComputedStyle, Display, Float, GridTrackSize, Length};

    fn simple_flex_doc() -> BoxDocument {
        let mut nodes = Vec::new();
        nodes.push(BoxNode {
            tag: String::from("body"),
            class: String::new(),
            id: String::new(),
            inline_css: String::new(),
            attrs: Vec::new(),
            style: ComputedStyle::default(),
            children: vec![BoxChild::Element(1)],
        });
        let mut flex_st = ComputedStyle::default();
        flex_st.display = Display::Flex;
        nodes.push(BoxNode {
            tag: String::from("div"),
            class: String::new(),
            id: String::new(),
            inline_css: String::new(),
            attrs: Vec::new(),
            style: flex_st,
            children: vec![BoxChild::Element(2), BoxChild::Element(3)],
        });
        for i in 0..2 {
            nodes.push(BoxNode {
                tag: String::from("div"),
                class: String::new(),
                id: String::new(),
                inline_css: String::new(),
                attrs: Vec::new(),
                style: ComputedStyle::default(),
                children: vec![BoxChild::Text(format!("c{i}"))],
            });
        }
        BoxDocument {
            page_title: None,
            page_background: 0,
            root: 0,
            nodes,
            links: Vec::new(),
            images: Vec::new(),
            forms: Vec::new(),
            form_fields: Vec::new(),
        }
    }

    fn maquetar(html: &str, vw: f32) -> LayoutResult {
        let mut doc = crate::html::parse_gfx_document(html, "https://e.org/");
        crate::html::layout_gfx_document(&mut doc, vw, 8.0)
    }

    fn textos(r: &LayoutResult) -> Vec<(f32, f32, String)> {
        r.boxes
            .iter()
            .filter_map(|b| match &b.kind {
                LaidKind::Text { text, .. } => Some((b.x, b.y, text.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn enlace_en_la_misma_linea_que_el_texto() {
        let r = maquetar("<p>Hola <a href=x>mundo</a>. Adiós</p>", 600.0);
        let t = textos(&r);
        assert!(t.len() >= 2, "{t:?}");
        let y0 = t[0].1;
        assert!(t.iter().all(|(_, y, _)| (*y - y0).abs() < 0.5), "{t:?}");
        assert!(t[1].0 > t[0].0);
    }

    #[test]
    fn el_texto_se_parte_en_lineas() {
        let largo = "palabra ".repeat(60);
        let r = maquetar(&format!("<p>{largo}</p>"), 300.0);
        let t = textos(&r);
        assert!(t.len() > 3);
        assert!(t.iter().all(|(x, _, s)| *x + medir(s, 16.0, false) <= 300.0), "{t:?}");
    }

    #[test]
    fn max_width_y_margin_auto_centran() {
        let r = maquetar(
            "<style>.c { max-width: 200px; margin: 0 auto; background: #eee; }</style><div class=c>x</div>",
            600.0,
        );
        let caja = r.boxes.iter().find(|b| matches!(b.kind, LaidKind::Block)).unwrap();
        assert_eq!(caja.w, 200.0);
        assert!((caja.x - (8.0 + (584.0 - 200.0) / 2.0)).abs() < 0.5, "{}", caja.x);
    }

    #[test]
    fn br_corta_linea_y_pre_conserva() {
        let r = maquetar("<p>a<br>b</p><pre>uno\n  dos</pre>", 600.0);
        let t = textos(&r);
        let ys: Vec<f32> = t.iter().map(|x| x.1).collect();
        assert_eq!(t.len(), 4, "{t:?}");
        assert!(ys[1] > ys[0] && ys[3] > ys[2]);
        assert_eq!(t[3].2, "  dos");
    }

    #[test]
    fn pagina_realista_sin_panico() {
        let html = r#"<!DOCTYPE html><html lang="es"><head><meta charset="utf-8">
<title>Blog &mdash; Inicio</title>
<style>
:root { --fg: #222; --acento: hsl(210, 60%, 40%); --ancho: 960px; }
* { box-sizing: border-box; }
body { font: 16px/1.5 system-ui, sans-serif; color: var(--fg); margin: 0; }
header { background: #f5f5f5; border-bottom: 1px solid #ddd; }
nav ul { display: flex; gap: 1rem; list-style: none; padding: 0; margin: 0 auto; max-width: var(--ancho); }
nav a:hover, nav a:focus { text-decoration: underline; }
main { max-width: min(100%, var(--ancho)); margin: 0 auto; padding: 0 16px; }
.tarjetas { display: grid; grid-template-columns: repeat(3, 1fr); gap: 12px; }
.tarjeta { border: 1px solid rgba(0,0,0,.1); padding: 12px; }
a { color: var(--acento); }
@media (max-width: 600px) { .tarjetas { grid-template-columns: 1fr; } }
@font-face { font-family: X; src: url(x.woff2); }
</style>
<script>for (var i = 0; i<10; i++) { document.write("<a href='x'>"); }</script>
</head><body>
<header><nav><ul><li><a href="/">Inicio</a><li><a href="/blog/">Blog</a><li><a href="../acerca">Acerca de</a></ul></nav></header>
<main>
<h1>Últimas entradas</h1>
<p>Texto con <em>énfasis</em>, <strong>negrita</strong>, <code>código</code> y un <a href="https://ejemplo.org/a?b=1&amp;c=2">enlace largo que debería partirse</a> en varias líneas si hace falta&hellip;</p>
<div class="tarjetas"><div class="tarjeta"><h3>Uno</h3><p>Café</p></div><div class="tarjeta"><h3>Dos</h3><p>Niño</p></div><div class="tarjeta"><h3>Tres</h3><p>Pingüino</p></div></div>
<table><tr><th>Nombre<th>Valor<tr><td>a<td>1<tr><td>b<td>2</table>
<pre>fn main() {
    println!("hola");
}</pre>
<hr>
<footer><p>&copy; 2026 · <a href="mailto:x@y.z">contacto</a></p></footer>
</main></body></html>"#;
        for vw in [320.0, 800.0, 1280.0] {
            let mut doc = crate::html::parse_gfx_document(html, "https://ejemplo.org/blog/post.html");
            assert_eq!(doc.page_title.as_deref(), Some("Blog — Inicio"));
            assert!(!doc.links.iter().any(|l| l.href.ends_with("/x")), "enlace del script");
            let r = crate::html::layout_gfx_document(&mut doc, vw, 8.0);
            let t: Vec<String> = textos(&r).into_iter().map(|x| x.2).collect();
            let todo = t.join(" ");
            for esperado in ["Inicio", "Últimas entradas", "énfasis", "Pingüino", "println!", "©"] {
                assert!(todo.contains(esperado), "falta {esperado:?} en {todo}");
            }
            assert!(!todo.contains("• Inicio"), "viñeta en menú sin list-style: {todo}");
            assert!(r.boxes.iter().all(|b| b.x.is_finite() && b.y.is_finite() && b.w >= 0.0));
        }
        let mut doc = crate::html::parse_gfx_document(html, "https://ejemplo.org/blog/post.html");
        let hrefs: Vec<&str> = doc.links.iter().map(|l| l.href.as_str()).collect();
        assert!(hrefs.contains(&"https://ejemplo.org/acerca"), "{hrefs:?}");
        assert!(hrefs.contains(&"https://ejemplo.org/a?b=1&c=2"), "{hrefs:?}");
        let _ = crate::html::layout_gfx_document(&mut doc, 800.0, 8.0);
        let h1 = doc.boxes.nodes.iter().find(|n| n.tag == "h1").unwrap();
        assert_eq!(h1.style.font_size, 32.0);
        assert!(h1.style.bold);
    }

    #[test]
    fn sin_espacio_inventado_ante_puntuacion() {
        let r = maquetar("<p>Hola desde <strong>soso-web</strong>. Ver <a href=x>esto</a>, y <b>a</b> <i>b</i></p>", 800.0);
        let t: Vec<String> = textos(&r).into_iter().map(|x| x.2).collect();
        assert_eq!(t, ["Hola desde", "soso-web", ". Ver", "esto", ", y", "a", "b"]);
        let caja = |s: &str| r.boxes.iter().find(|b| matches!(&b.kind, LaidKind::Text { text, .. } if text == s)).unwrap();
        // La puntuación va pegada a lo anterior; entre palabras hay un espacio.
        let fin = |s: &str| caja(s).x + caja(s).w;
        assert!((caja(". Ver").x - fin("soso-web")).abs() < 0.5);
        assert!((caja(", y").x - fin("esto")).abs() < 0.5);
        assert!(caja("soso-web").x > fin("Hola desde") + 1.0);
        assert!(caja("b").x > fin("a") + 1.0 && caja("a").x > fin(", y") + 1.0);
    }

    #[test]
    fn tabla_en_columnas() {
        let r = maquetar("<table><tr><th>Protocolo</th><th>Lugar</th></tr><tr><td>HTTP</td><td>https://x/</td></tr></table>", 800.0);
        let t = textos(&r);
        assert_eq!(t.len(), 4, "{t:?}");
        // Misma fila → misma y; columna 2 a la derecha de la 1 y alineada entre filas.
        assert!((t[0].1 - t[1].1).abs() < 0.5 && (t[2].1 - t[3].1).abs() < 0.5, "{t:?}");
        assert!(t[1].0 > t[0].0 && (t[1].0 - t[3].0).abs() < 0.5, "{t:?}");
        assert!(t[2].1 > t[0].1);
    }

    #[test]
    fn imagen_toma_su_tamano_real() {
        let mut doc = crate::html::parse_gfx_document("<p><img src=a.jpg><img src=b.gif height=10></p>", "https://e.org/");
        crate::html::fijar_tamano_imagenes(&mut doc, &|i| Some(if i == 1 { (96, 32) } else { (40, 20) }));
        let r = crate::html::layout_gfx_document(&mut doc, 800.0, 8.0);
        let imgs: Vec<_> = r.boxes.iter().filter(|b| matches!(b.kind, LaidKind::Image { .. })).map(|b| (b.w, b.h)).collect();
        assert_eq!(imgs, [(96.0, 32.0), (20.0, 10.0)]);
    }

    #[test]
    fn tabla_con_colspan() {
        let r = maquetar("<table><tr><td colspan=2>Una etiqueta bastante larga</td></tr><tr><td>a</td><td>b</td></tr></table>", 800.0);
        let t = textos(&r);
        assert_eq!(t[0].2, "Una etiqueta bastante larga", "{t:?}");
        assert!((t[1].1 - t[2].1).abs() < 0.5 && t[2].0 > t[1].0, "{t:?}");
    }

    #[test]
    fn tabla_ancha_reparte_sin_partir_palabras() {
        let fila = "<tr><td>[<a href=a>tarball</a>]</td><td>[<a href=b>inc.&nbsp;patch</a>]</td><td>2026-11-29</td><td>texto largo que sí puede partirse en varias líneas sin problema alguno</td></tr>";
        let r = maquetar(&format!("<table style=\"width:100%\">{fila}{fila}</table>"), 420.0);
        let t = textos(&r);
        let y0 = t[0].1;
        // Las tres primeras celdas caben en una línea cada una.
        let primera_fila: Vec<&str> = t.iter().filter(|x| (x.1 - y0).abs() < 0.5).map(|x| x.2.as_str()).collect();
        for w in ["[", "tarball", "]", "inc.\u{a0}patch", "2026-11-29"] {
            assert!(primera_fila.contains(&w), "{w:?} no está en la primera línea: {t:?}");
        }
        // «[tarball]» sin espacio inventado.
        let corchete = t.iter().find(|x| x.2 == "[").unwrap();
        let enlace = t.iter().find(|x| x.2 == "tarball").unwrap();
        assert!((enlace.0 - (corchete.0 + medir("[", 16.0, false))).abs() < 0.5, "{t:?}");
    }

    #[test]
    fn enlace_de_solo_imagen_sin_rotulo() {
        let html = "<p>Patrocina <a href=\"https://a.com/\"><img src=\"a.png\" alt=\"A\" width=\"40\" height=\"20\"></a> y <a href=x>texto</a></p>";
        let mut doc = crate::html::parse_gfx_document(html, "https://e.org/");
        assert_eq!(doc.images[0].link, Some(1));
        assert_eq!(doc.links[0].href, "https://a.com/");
        let r = crate::html::layout_gfx_document(&mut doc, 800.0, 8.0);
        let t = textos(&r);
        assert!(t.iter().all(|x| !x.2.contains("a.com")), "{t:?}");
        assert!(t.iter().any(|x| x.2 == "texto"), "{t:?}");
    }

    #[test]
    fn negrita_y_cursiva_en_linea() {
        let html = "<style>.r { color: #ff0000 }</style><p>Hola <b>mundo</b>. Es <em>muy</em> <span class=r>rojo</span> y <code>x()</code>.</p>";
        let mut doc = crate::html::parse_gfx_document(html, "https://e.org/");
        let r = crate::html::layout_gfx_document(&mut doc, 800.0, 8.0);
        let cajas: Vec<_> = r
            .boxes
            .iter()
            .filter_map(|b| match &b.kind {
                LaidKind::Text { text, .. } => Some((text.as_str(), b)),
                _ => None,
            })
            .collect();
        let por = |t: &str| cajas.iter().find(|(x, _)| *x == t).map(|(_, b)| *b).unwrap_or_else(|| panic!("falta {t:?}: {:?}", cajas.iter().map(|c| c.0).collect::<Vec<_>>()));
        assert!(!por("Hola").style.bold);
        assert!(por("mundo").style.bold);
        assert!(por("muy").style.italic && !por("muy").style.bold);
        assert_eq!(por("rojo").style.color, 0xFFFF_0000);
        assert!(por("x()").style.mono);
        // Todo en la misma línea, con su espacio: «Hola mundo.»
        let (hola, mundo, punto) = (por("Hola"), por("mundo"), por(". Es"));
        assert!((hola.y - mundo.y).abs() < 0.5);
        assert!(mundo.x > hola.x + hola.w + 1.0, "sin espacio entre Hola y mundo");
        assert!((punto.x - (mundo.x + mundo.w)).abs() < 0.5, "el punto va pegado");
    }

    #[test]
    fn label_conserva_su_campo() {
        let html = "<form action=/q><label>Buscar: <input type=text name=q></label><input type=submit value=Ir></form>";
        let mut doc = crate::html::parse_gfx_document(html, "https://e.org/");
        let r = crate::html::layout_gfx_document(&mut doc, 800.0, 8.0);
        assert!(r.boxes.iter().any(|b| matches!(b.kind, LaidKind::FormInput { .. })), "{:?}", r.boxes);
        assert!(r.boxes.iter().any(|b| matches!(b.kind, LaidKind::FormSubmit { .. })));
    }

    #[test]
    fn b_huerfano_no_cierra_el_bloque() {
        let html = "<div class=a><p>uno</b> dos</p><p>tres <b>cuatro</div><p>cinco</p>";
        let mut doc = crate::html::parse_gfx_document(html, "https://e.org/");
        let r = crate::html::layout_gfx_document(&mut doc, 800.0, 8.0);
        let t = textos(&r);
        let cinco = t.iter().find(|x| x.2 == "cinco").expect("cinco");
        assert!(!r.boxes.iter().any(|b| matches!(&b.kind, LaidKind::Text { text, .. } if text == "cinco") && b.style.bold), "{t:?}");
        assert!(cinco.1 > t[0].1);
    }

    #[test]
    fn li_en_linea_sin_vineta() {
        let r = maquetar("<style>li { display: inline; padding: 0 1em; }</style><ul><li><a href=a>Uno</a></li><li><a href=b>Dos</a></li></ul>", 800.0);
        let t = textos(&r);
        assert!(t.iter().all(|x| !x.2.contains('•')), "{t:?}");
        assert!((t[0].1 - t[1].1).abs() < 0.5 && t[1].0 > t[0].0 + 30.0, "{t:?}");
    }

    #[test]
    fn list_style_none_quita_vinetas() {
        let r = maquetar("<style>ul.m { list-style: none; }</style><ul class=m><li>Uno</li></ul><ul><li>Dos</li></ul>", 600.0);
        let t: Vec<String> = textos(&r).into_iter().map(|x| x.2).collect();
        assert_eq!(t, vec![String::from("Uno"), String::from("• Dos")]);
    }

    #[test]
    fn flex_row_side_by_side() {
        let doc = simple_flex_doc();
        let r = layout_tree(&doc, 400.0, 8.0);
        let texts: Vec<_> = r
            .boxes
            .iter()
            .filter_map(|b| match &b.kind {
                LaidKind::Text { text, .. } => Some((b.x, text.as_str())),
                _ => None,
            })
            .collect();
        assert!(texts.len() >= 2);
        assert!(texts[0].0 < texts[1].0);
    }

    #[test]
    fn grid_two_columns() {
        let mut nodes = Vec::new();
        nodes.push(BoxNode {
            tag: String::from("body"),
            class: String::new(),
            id: String::new(),
            inline_css: String::new(),
            attrs: Vec::new(),
            style: ComputedStyle::default(),
            children: vec![BoxChild::Element(1)],
        });
        let mut grid_st = ComputedStyle::default();
        grid_st.display = Display::Grid;
        grid_st.grid_columns.tracks = vec![GridTrackSize::Fr(1.0), GridTrackSize::Fr(1.0)];
        nodes.push(BoxNode {
            tag: String::from("div"),
            class: String::new(),
            id: String::new(),
            inline_css: String::new(),
            attrs: Vec::new(),
            style: grid_st,
            children: vec![BoxChild::Element(2), BoxChild::Element(3)],
        });
        for t in ["a", "b"] {
            nodes.push(BoxNode {
                tag: String::from("div"),
                class: String::new(),
                id: String::new(),
                inline_css: String::new(),
                attrs: Vec::new(),
                style: ComputedStyle::default(),
                children: vec![BoxChild::Text(String::from(t))],
            });
        }
        let doc = BoxDocument {
            page_title: None,
            page_background: 0,
            root: 0,
            nodes,
            links: Vec::new(),
            images: Vec::new(),
            forms: Vec::new(),
            form_fields: Vec::new(),
        };
        let r = layout_tree(&doc, 200.0, 0.0);
        let xs: Vec<f32> = r
            .boxes
            .iter()
            .filter_map(|b| match &b.kind {
                LaidKind::Text { .. } => Some(b.x),
                _ => None,
            })
            .collect();
        assert_eq!(xs.len(), 2);
        assert!((xs[0] - xs[1]).abs() > 10.0);
    }

    #[test]
    fn float_left_shifts_x() {
        let mut nodes = Vec::new();
        nodes.push(BoxNode {
            tag: String::from("body"),
            class: String::new(),
            id: String::new(),
            inline_css: String::new(),
            attrs: Vec::new(),
            style: ComputedStyle::default(),
            children: vec![BoxChild::Element(1), BoxChild::Element(2)],
        });
        let mut fl = ComputedStyle::default();
        fl.float = Float::Left;
        fl.width = Length::Px(80.0);
        nodes.push(BoxNode {
            tag: String::from("div"),
            class: String::new(),
            id: String::new(),
            inline_css: String::new(),
            attrs: Vec::new(),
            style: fl,
            children: vec![BoxChild::Text(String::from("f"))],
        });
        nodes.push(BoxNode {
            tag: String::from("p"),
            class: String::new(),
            id: String::new(),
            inline_css: String::new(),
            attrs: Vec::new(),
            style: ComputedStyle::default(),
            children: vec![BoxChild::Text(String::from("after"))],
        });
        let doc = BoxDocument {
            page_title: None,
            page_background: 0,
            root: 0,
            nodes,
            links: Vec::new(),
            images: Vec::new(),
            forms: Vec::new(),
            form_fields: Vec::new(),
        };
        let r = layout_tree(&doc, 300.0, 0.0);
        assert!(!r.boxes.is_empty());
    }
}
