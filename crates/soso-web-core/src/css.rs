//! Parser CSS y cascada para layout gráfico.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::computed::ComputedStyle;
use crate::html::GfxStyle;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Specificity {
    pub ids: u32,
    pub classes: u32,
    pub tags: u32,
}

impl Specificity {
    fn cmp_key(&self) -> (u32, u32, u32) {
        (self.ids, self.classes, self.tags)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Combinator {
    Descendant,
    Child,
    Adjacent,
    Sibling,
}

/// Selector compuesto (`a.b#c:link`): todo lo que va sin espacios.
#[derive(Clone, Debug, Default)]
pub struct Compound {
    /// `None` = cualquier etiqueta (`*` o sin etiqueta).
    pub tag: Option<String>,
    pub classes: Vec<String>,
    pub ids: Vec<String>,
    pub link: bool,
    /// Lleva algo que no sabemos evaluar (`:hover`, `[type=x]`, `::before`…): no
    /// casa nunca. Antes se ignoraba ese trozo y `nav a:hover` pintaba el `nav`.
    pub never: bool,
}

/// Compat: parte simple de un selector.
#[derive(Clone, Debug)]
pub enum SelectorPart {
    Tag(String),
    Class(String),
    Id(String),
    PseudoLink,
}

#[derive(Clone, Debug)]
pub struct SelectorChain {
    /// Cada compuesto con el combinador que lo une al anterior.
    pub parts: Vec<(Combinator, Compound)>,
    pub specificity: Specificity,
}

#[derive(Clone, Debug, Default)]
pub struct MediaQuery {
    pub min_width: Option<f32>,
    pub max_width: Option<f32>,
    /// `@media print`, modo oscuro… nunca aplica en pantalla.
    pub never: bool,
}

#[derive(Clone, Debug)]
pub struct StyleRule {
    pub selectors: Vec<SelectorChain>,
    pub declarations: Vec<(String, String, bool)>,
    pub media: Option<MediaQuery>,
}

#[derive(Clone, Debug, Default)]
pub struct Stylesheet {
    pub rules: Vec<StyleRule>,
}

/// Compat: regla simple para tests antiguos.
#[derive(Clone, Debug, PartialEq)]
pub enum CssSelector {
    Tag(String),
    Class(String),
    Id(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CssRule {
    pub selector: CssSelector,
    pub style: GfxStyle,
}

pub fn parse_stylesheet(css: &str) -> Vec<CssRule> {
    let sheet = parse_stylesheet_full(css);
    let mut legacy = Vec::new();
    for rule in sheet.rules {
        if rule.media.is_some() {
            continue;
        }
        for sel in rule.selectors {
            if sel.parts.len() != 1 {
                continue;
            }
            let c = &sel.parts[0].1;
            if c.never || c.link {
                continue;
            }
            let simple = match (&c.tag, c.classes.len(), c.ids.len()) {
                (Some(t), 0, 0) => CssSelector::Tag(t.clone()),
                (None, 1, 0) => CssSelector::Class(c.classes[0].clone()),
                (None, 0, 1) => CssSelector::Id(c.ids[0].clone()),
                _ => continue,
            };
            let mut tmp = ComputedStyle::default();
            for (k, v, imp) in &rule.declarations {
                tmp.apply_declaration(k, v, *imp);
            }
            legacy.push(CssRule {
                selector: simple,
                style: gfx_from_computed(&tmp),
            });
        }
    }
    legacy
}

fn gfx_from_computed(c: &ComputedStyle) -> GfxStyle {
    GfxStyle {
        font_size: c.font_size,
        color: c.color,
        margin_top: c.margin.top,
        margin_bottom: c.margin.bottom,
        background_color: c.background_color,
        padding: c.padding.top,
        text_align: c.text_align,
        bold: c.bold,
    }
}

/// Quita los comentarios `/* … */` (respetando cadenas).
fn strip_comments(css: &str) -> String {
    let b = css.as_bytes();
    let mut out = String::with_capacity(css.len());
    let mut i = 0;
    let mut last = 0;
    let mut quote: Option<u8> = None;
    while i < b.len() {
        let c = b[i];
        if let Some(q) = quote {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if c == b'"' || c == b'\'' {
            quote = Some(c);
            i += 1;
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            out.push_str(&css[last..i]);
            out.push(' ');
            i = match css[i + 2..].find("*/") {
                Some(e) => i + 2 + e + 2,
                None => b.len(),
            };
            last = i;
            continue;
        }
        i += 1;
    }
    if last < b.len() {
        out.push_str(&css[last..]);
    }
    out
}

pub fn parse_stylesheet_full(css: &str) -> Stylesheet {
    let css = strip_comments(css);
    let mut sheet = Stylesheet::default();
    parse_rules_into(&css, None, &mut sheet.rules);
    sheet
}

/// Parsea una lista de reglas (también el interior de `@media`/`@supports`).
fn parse_rules_into(css: &str, media: Option<MediaQuery>, out: &mut Vec<StyleRule>) {
    let bytes = css.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b';') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'@' {
            i = parse_at_rule(css, i, media.as_ref(), out);
            continue;
        }
        if bytes[i] == b'}' {
            // Llave suelta (CSS roto): se salta.
            i += 1;
            continue;
        }
        match parse_rule(css, i, media.clone()) {
            (Some(rule), next) => {
                out.push(rule);
                i = next;
            }
            // Un selector que no se entiende no tira el resto de la hoja.
            (None, next) if next > i => i = next,
            _ => break,
        }
    }
}

/// Devuelve dónde sigue el parseo tras la regla `@`.
fn parse_at_rule(css: &str, start: usize, outer: Option<&MediaQuery>, out: &mut Vec<StyleRule>) -> usize {
    let rest = &css[start..];
    let semi = rest.find(';');
    let open = rest.find('{');
    // `@import url(x);`, `@charset "…";`, `@layer a, b;`: sin bloque.
    if let Some(sc) = semi {
        if open.is_none_or(|o| sc < o) {
            return start + sc + 1;
        }
    }
    let Some(open) = open else {
        return css.len();
    };
    let close = matching_brace(css, start + open);
    let inner = &css[start + open + 1..close.min(css.len())];
    let next = (close + 1).min(css.len());
    let name: String = rest[1..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect::<String>()
        .to_ascii_lowercase();
    match name.as_str() {
        "media" => {
            let mut mq = parse_media(rest[6..open].trim());
            if let Some(o) = outer {
                mq.never |= o.never;
                mq.min_width = mq.min_width.or(o.min_width);
                mq.max_width = mq.max_width.or(o.max_width);
            }
            parse_rules_into(inner, Some(mq), out);
        }
        "supports" | "layer" | "container" | "document" | "-moz-document" | "scope" => {
            parse_rules_into(inner, outer.cloned(), out);
        }
        _ => {} // @font-face, @keyframes, @page…
    }
    next
}

/// Índice de la `}` que cierra la `{` en `open`.
fn matching_brace(css: &str, open: usize) -> usize {
    let bytes = css.as_bytes();
    let mut depth = 0i32;
    let mut i = open;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let c = bytes[i];
        if let Some(q) = quote {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
        } else if c == b'"' || c == b'\'' {
            quote = Some(c);
        } else if c == b'{' {
            depth += 1;
        } else if c == b'}' {
            depth -= 1;
            if depth == 0 {
                return i;
            }
        }
        i += 1;
    }
    bytes.len()
}

fn media_len(v: &str) -> Option<f32> {
    let v = v.trim().trim_end_matches(')').trim();
    if let Some(n) = v.strip_suffix("px") {
        return n.trim().parse().ok();
    }
    if let Some(n) = v.strip_suffix("rem").or_else(|| v.strip_suffix("em")) {
        return n.trim().parse::<f32>().ok().map(|x| x * 16.0);
    }
    v.parse().ok()
}

fn parse_media(cond: &str) -> MediaQuery {
    let c = cond.to_ascii_lowercase();
    let mut mq = MediaQuery::default();
    // Lista con comas: basta con que aplique una; nos quedamos con la primera
    // que no sea de impresión.
    let rama = c
        .split(',')
        .map(str::trim)
        .find(|r| !media_never(r))
        .unwrap_or("print");
    if media_never(rama) {
        mq.never = true;
        return mq;
    }
    for part in rama.split("and") {
        let part = part.trim().trim_start_matches('(').trim();
        let Some((k, v)) = part.split_once(':') else {
            continue;
        };
        match k.trim() {
            "min-width" => mq.min_width = media_len(v),
            "max-width" => mq.max_width = media_len(v),
            _ => {}
        }
    }
    mq
}

fn media_never(r: &str) -> bool {
    let r = r.trim();
    (r.starts_with("print") || r.starts_with("only print") || r.starts_with("speech"))
        || r.contains("prefers-color-scheme: dark")
        || r.contains("prefers-color-scheme:dark")
        || r.starts_with("not all")
        || r.starts_with("not screen")
}

/// Devuelve la regla (si el selector se entiende) y dónde sigue el parseo.
fn parse_rule(css: &str, start: usize, media: Option<MediaQuery>) -> (Option<StyleRule>, usize) {
    let bytes = css.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i] != b'{' {
        i += 1;
    }
    if i >= bytes.len() {
        return (None, start);
    }
    let selector_text = css[start..i].trim();
    let close = matching_brace(css, i);
    let decls = css[i + 1..close.min(css.len())].trim();
    let next = (close + 1).min(css.len());
    let Some(selectors) = parse_selector_list(selector_text) else {
        return (None, next);
    };
    let declarations = parse_declarations(decls);
    (
        Some(StyleRule {
            selectors,
            declarations,
            media,
        }),
        next,
    )
}

fn parse_selector_list(s: &str) -> Option<Vec<SelectorChain>> {
    let mut out = Vec::new();
    for part in split_top_level(s, ',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(chain) = parse_selector_chain(part) {
            out.push(chain);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Parte por `sep` fuera de paréntesis, corchetes y cadenas.
fn split_top_level(s: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            _ if c == sep && depth <= 0 => {
                out.push(&s[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

fn parse_selector_chain(s: &str) -> Option<SelectorChain> {
    let tokens = tokenize_selector(s);
    if tokens.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut spec = Specificity::default();
    let mut comb = Combinator::Descendant;
    for tok in tokens {
        match tok.as_str() {
            ">" => comb = Combinator::Child,
            "+" => comb = Combinator::Adjacent,
            "~" => comb = Combinator::Sibling,
            _ => {
                let c = parse_compound(&tok, &mut spec);
                parts.push((comb, c));
                comb = Combinator::Descendant;
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(SelectorChain {
        parts,
        specificity: spec,
    })
}

fn es_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '-' || c == '_' || !c.is_ascii()
}

/// Lee un identificador CSS (con escapes `\:`) desde `i`.
fn leer_ident(ch: &[char], mut i: usize) -> (String, usize) {
    let mut out = String::new();
    while i < ch.len() {
        if ch[i] == '\\' && i + 1 < ch.len() {
            out.push(ch[i + 1]);
            i += 2;
        } else if es_ident(ch[i]) {
            out.push(ch[i]);
            i += 1;
        } else {
            break;
        }
    }
    (out, i)
}

fn parse_compound(tok: &str, spec: &mut Specificity) -> Compound {
    let ch: Vec<char> = tok.chars().collect();
    let mut c = Compound::default();
    let mut i = 0;
    if i < ch.len() && ch[i] == '*' {
        i += 1;
    } else if i < ch.len() && es_ident(ch[i]) {
        let (t, ni) = leer_ident(&ch, i);
        i = ni;
        spec.tags += 1;
        c.tag = Some(t.to_ascii_lowercase());
    }
    while i < ch.len() {
        match ch[i] {
            '.' => {
                let (n, ni) = leer_ident(&ch, i + 1);
                i = ni;
                spec.classes += 1;
                c.classes.push(n);
            }
            '#' => {
                let (n, ni) = leer_ident(&ch, i + 1);
                i = ni;
                spec.ids += 1;
                c.ids.push(n);
            }
            '[' => {
                spec.classes += 1;
                c.never = true;
                while i < ch.len() && ch[i] != ']' {
                    i += 1;
                }
                i += 1;
            }
            ':' => {
                let dos = ch.get(i + 1) == Some(&':');
                let (n, ni) = leer_ident(&ch, i + if dos { 2 } else { 1 });
                i = ni;
                if ch.get(i) == Some(&'(') {
                    let mut d = 0;
                    while i < ch.len() {
                        if ch[i] == '(' {
                            d += 1;
                        } else if ch[i] == ')' {
                            d -= 1;
                            if d == 0 {
                                i += 1;
                                break;
                            }
                        }
                        i += 1;
                    }
                }
                let n = n.to_ascii_lowercase();
                match (dos, n.as_str()) {
                    (false, "link") | (false, "any-link") => {
                        spec.classes += 1;
                        c.link = true;
                    }
                    (false, "root") => {
                        spec.classes += 1;
                        c.tag = Some(String::from("html"));
                    }
                    // `:where()`/`:is()` sin evaluar: mejor no casar que casar mal.
                    _ => {
                        if dos {
                            spec.tags += 1;
                        } else {
                            spec.classes += 1;
                        }
                        c.never = true;
                    }
                }
            }
            _ => {
                c.never = true;
                i += 1;
            }
        }
    }
    c
}

fn tokenize_selector(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut esc = false;
    for c in s.chars() {
        if esc {
            cur.push(c);
            esc = false;
            continue;
        }
        if c == '\\' {
            cur.push(c);
            esc = true;
            continue;
        }
        if c == '(' || c == '[' {
            depth += 1;
        } else if c == ')' || c == ']' {
            depth -= 1;
        }
        if depth > 0 {
            cur.push(c);
            continue;
        }
        if c == '>' || c == '+' || c == '~' {
            if !cur.trim().is_empty() {
                out.push(cur.trim().to_string());
            }
            cur.clear();
            out.push(c.to_string());
        } else if c.is_whitespace() {
            if !cur.trim().is_empty() {
                out.push(cur.trim().to_string());
            }
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

fn parse_declarations(s: &str) -> Vec<(String, String, bool)> {
    let mut out = Vec::new();
    for part in split_top_level(s, ';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (k, v) = if let Some(i) = part.find(':') {
            (&part[..i], part[i + 1..].trim())
        } else {
            continue;
        };
        let mut important = false;
        let mut val = v.to_string();
        if let Some(p) = val.to_ascii_lowercase().rfind("!important") {
            important = true;
            val = val[..p].trim().to_string();
        }
        let k = k.trim();
        // Las propiedades personalizadas distinguen mayúsculas.
        let k = if k.starts_with("--") {
            k.to_string()
        } else {
            k.to_ascii_lowercase()
        };
        out.push((k, val, important));
    }
    out
}

pub fn apply_stylesheet(
    mut base: GfxStyle,
    tag: &str,
    class: &str,
    id: &str,
    rules: &[CssRule],
) -> GfxStyle {
    for rule in rules {
        let matches = match &rule.selector {
            CssSelector::Tag(t) => t == tag,
            CssSelector::Class(c) => class.split_whitespace().any(|x| x == c.as_str()),
            CssSelector::Id(i) => id == i.as_str(),
        };
        if matches {
            base = merge_sheet(base, &rule.style);
        }
    }
    base
}

fn merge_sheet(base: GfxStyle, over: &GfxStyle) -> GfxStyle {
    let mut s = base;
    if over.font_size > 0.0 {
        s.font_size = over.font_size;
    }
    if over.color != 0 && over.color != GfxStyle::default().color {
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

/// Antepasado para casar selectores: (etiqueta, clases, id).
pub type Ancestro = (String, String, String);

/// Estilo calculado de un elemento: hoja de estilos en orden de cascada
/// (importancia, especificidad, orden de aparición) sobre lo heredado del padre.
pub fn cascade_node(
    tag: &str,
    class: &str,
    id: &str,
    inline_attr: Option<&str>,
    sheet: &Stylesheet,
    viewport_w: f32,
    ancestors: &[Ancestro],
) -> ComputedStyle {
    cascade_node_heredado(tag, class, id, inline_attr, sheet, viewport_w, ancestors, None)
}

#[allow(clippy::too_many_arguments)]
pub fn cascade_node_heredado(
    tag: &str,
    class: &str,
    id: &str,
    inline_attr: Option<&str>,
    sheet: &Stylesheet,
    viewport_w: f32,
    ancestors: &[Ancestro],
    parent: Option<&ComputedStyle>,
) -> ComputedStyle {
    let mut style = match parent {
        Some(p) => ComputedStyle::for_tag_heredado(tag, p),
        None => ComputedStyle::for_tag(tag),
    };
    // (importante, en línea, especificidad, orden) → se aplica en orden creciente
    // y la última gana. Antes se ordenaba al revés y ganaba la menos específica.
    let mut winning: Vec<((bool, bool, (u32, u32, u32), usize), &str, &str)> = Vec::new();
    let mut orden = 0usize;
    for rule in &sheet.rules {
        if let Some(ref mq) = rule.media {
            if mq.never {
                continue;
            }
            if mq.min_width.is_some_and(|min| viewport_w < min) {
                continue;
            }
            if mq.max_width.is_some_and(|max| viewport_w > max) {
                continue;
            }
        }
        // De los selectores de la regla que casan, cuenta el más específico.
        let mut mejor: Option<(u32, u32, u32)> = None;
        for sel in &rule.selectors {
            if selector_matches(sel, tag, class, id, ancestors) {
                let k = sel.specificity.cmp_key();
                if mejor.is_none_or(|m| k > m) {
                    mejor = Some(k);
                }
            }
        }
        if let Some(spec) = mejor {
            for (k, v, imp) in &rule.declarations {
                orden += 1;
                winning.push(((*imp, false, spec, orden), k.as_str(), v.as_str()));
            }
        }
    }
    let inline_decls = inline_attr.map(parse_declarations).unwrap_or_default();
    for (k, v, imp) in &inline_decls {
        orden += 1;
        winning.push(((*imp, true, (0, 0, 0), orden), k.as_str(), v.as_str()));
    }
    winning.sort_by(|a, b| {
        let (ia, la, sa, oa) = a.0;
        let (ib, lb, sb, ob) = b.0;
        ia.cmp(&ib)
            .then(la.cmp(&lb))
            .then(sa.cmp(&sb))
            .then(oa.cmp(&ob))
    });

    // Primero las propiedades personalizadas, que pueden usarse en cualquier otra.
    for (_, k, v) in &winning {
        if k.starts_with("--") {
            style.set_var(k, v);
        }
    }
    for (_, k, v) in &winning {
        if k.starts_with("--") {
            continue;
        }
        if v.contains("var(") {
            let r = style.resolve_vars(v);
            style.apply_declaration(k, &r, false);
        } else {
            style.apply_declaration(k, v, false);
        }
    }
    style
}

fn selector_matches(
    chain: &SelectorChain,
    tag: &str,
    class: &str,
    id: &str,
    ancestors: &[Ancestro],
) -> bool {
    if chain.parts.is_empty() {
        return false;
    }
    // ctx[0] = el elemento; ctx[1] = su padre; …
    let mut ctx: Vec<(&str, &str, &str)> = Vec::with_capacity(ancestors.len() + 1);
    ctx.push((tag, class, id));
    for a in ancestors.iter().rev() {
        ctx.push((a.0.as_str(), a.1.as_str(), a.2.as_str()));
    }
    match_desde(chain, chain.parts.len() - 1, &ctx, 0)
}

/// ¿Casa `parts[..=pi]` con el elemento `ctx[ni]` como sujeto de `parts[pi]`?
fn match_desde(chain: &SelectorChain, pi: usize, ctx: &[(&str, &str, &str)], ni: usize) -> bool {
    let Some(&(t, c, i)) = ctx.get(ni) else {
        return false;
    };
    let (comb, ref comp) = chain.parts[pi];
    if !compound_matches(comp, t, c, i) {
        return false;
    }
    if pi == 0 {
        return true;
    }
    match comb {
        Combinator::Child => match_desde(chain, pi - 1, ctx, ni + 1),
        // Descendiente: cualquier antepasado, con vuelta atrás.
        Combinator::Descendant => (ni + 1..ctx.len()).any(|k| match_desde(chain, pi - 1, ctx, k)),
        // No guardamos hermanos: mejor no aplicar que aplicar mal.
        Combinator::Adjacent | Combinator::Sibling => false,
    }
}

fn compound_matches(c: &Compound, tag: &str, class: &str, id: &str) -> bool {
    if c.never {
        return false;
    }
    if let Some(t) = &c.tag {
        if t != tag {
            return false;
        }
    }
    if c.link && tag != "a" {
        return false;
    }
    if !c.ids.iter().all(|i| i == id) {
        return false;
    }
    c.classes
        .iter()
        .all(|want| class.split_whitespace().any(|x| x == want))
}

/// ¿Hay reglas cuyo sujeto pueda ser un enlace? Sólo entonces se calcula el
/// color de enlace por nodo.
fn hoja_tiene_reglas_de_enlace(sheet: &Stylesheet) -> bool {
    sheet.rules.iter().any(|r| {
        r.selectors.iter().any(|s| {
            s.parts
                .last()
                .is_some_and(|(_, c)| !c.never && (c.link || c.tag.as_deref() == Some("a")))
        })
    })
}

pub fn cascade_document(doc: &mut crate::box_tree::BoxDocument, sheet: &Stylesheet, viewport_w: f32) {
    struct Ctx<'a> {
        sheet: &'a Stylesheet,
        viewport_w: f32,
        enlaces: bool,
    }
    fn walk(
        nodes: &mut [crate::box_tree::BoxNode],
        idx: usize,
        cx: &Ctx,
        ancestors: &mut Vec<Ancestro>,
        parent: Option<&ComputedStyle>,
        depth: usize,
    ) {
        if idx >= nodes.len() || depth > 256 {
            return;
        }
        let (tag, class, id, inline_css) = {
            let n = &nodes[idx];
            (n.tag.clone(), n.class.clone(), n.id.clone(), n.inline_css.clone())
        };
        let inline = if inline_css.is_empty() {
            None
        } else {
            Some(inline_css.as_str())
        };
        let mut style = cascade_node_heredado(
            &tag, &class, &id, inline, cx.sheet, cx.viewport_w, ancestors, parent,
        );
        ancestors.push((tag, class, id));
        if cx.enlaces {
            // Color de los `<a>` que cuelgan directamente de este nodo.
            let a = cascade_node_heredado("a", "", "", None, cx.sheet, cx.viewport_w, ancestors, Some(&style));
            if a.color != style.color {
                style.link_color = a.color;
            }
        }
        nodes[idx].style = style.clone();
        let children: Vec<usize> = nodes[idx]
            .children
            .iter()
            .filter_map(|c| match c {
                crate::box_tree::BoxChild::Element(i) => Some(*i),
                _ => None,
            })
            .collect();
        for child in children {
            walk(nodes, child, cx, ancestors, Some(&style), depth + 1);
        }
        ancestors.pop();
    }
    let cx = Ctx {
        sheet,
        viewport_w,
        enlaces: hoja_tiene_reglas_de_enlace(sheet),
    };
    let root = doc.root;
    let mut ancestors = Vec::new();
    walk(&mut doc.nodes, root, &cx, &mut ancestors, None, 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn h1_color_from_sheet() {
        let rules = parse_stylesheet("h1 { color: #ffffff; font-size: 22px; }");
        let st = apply_stylesheet(GfxStyle::for_tag("h1"), "h1", "", "", &rules);
        assert_eq!(st.font_size, 22.0);
        assert_eq!(st.color, 0xFF00_0000 | 0xffffff);
    }

    #[test]
    fn inline_wins_over_sheet() {
        let rules = parse_stylesheet("p { font-size: 30px; }");
        let mut st = apply_stylesheet(GfxStyle::for_tag("p"), "p", "", "", &rules);
        st = crate::html::merge_gfx_style(st, &GfxStyle::parse_inline("font-size: 12px"));
        assert_eq!(st.font_size, 12.0);
    }

    #[test]
    fn comma_selectors() {
        let sheet = parse_stylesheet_full("h1, .nota { color: #ff0000; }");
        assert!(!sheet.rules.is_empty());
    }

    #[test]
    fn child_selector() {
        let sheet = parse_stylesheet_full("div > p { color: #0000ff; }");
        let ancestors = vec![(String::from("div"), String::new(), String::new())];
        let st = cascade_node("p", "", "", None, &sheet, 800.0, &ancestors);
        assert_eq!(st.color, 0xFF00_0000 | 0x0000ff);
    }

    fn estilo(html: &str, tag: &str, vw: f32) -> ComputedStyle {
        let mut doc = crate::html::parse_gfx_document(html, "https://e.org/");
        let _ = crate::html::layout_gfx_document(&mut doc, vw, 8.0);
        doc.boxes.nodes.iter().rev().find(|n| n.tag == tag).unwrap().style.clone()
    }

    #[test]
    fn gana_la_mas_especifica_y_la_ultima() {
        let css = "<style>p { color: #111111; } .a { color: #222222; } p { color: #333333; }</style><p class=a>x</p>";
        assert_eq!(estilo(css, "p", 800.0).color, 0xFF22_2222);
        let css = "<style>p { color: #111111; } p { color: #333333; }</style><p>x</p>";
        assert_eq!(estilo(css, "p", 800.0).color, 0xFF33_3333);
        let css = "<style>p { color: #111111 !important; } #i { color: #333333; }</style><p id=i>x</p>";
        assert_eq!(estilo(css, "p", 800.0).color, 0xFF11_1111);
    }

    #[test]
    fn herencia_de_color_y_letra() {
        let html = "<style>body { color: #123456; font-size: 20px; } h2 { font-size: 1.5em; }</style><body><div><p>x</p><h2>t</h2></div></body>";
        let p = estilo(html, "p", 800.0);
        assert_eq!(p.color, 0xFF12_3456);
        assert_eq!(p.font_size, 20.0);
        assert_eq!(estilo(html, "h2", 800.0).font_size, 30.0);
    }

    #[test]
    fn descendiente_no_es_solo_padre() {
        let html = "<style>.caja p { color: #ff0000; }</style><div class=caja><section><p>x</p></section></div>";
        assert_eq!(estilo(html, "p", 800.0).color, 0xFFFF_0000);
    }

    #[test]
    fn compuesto_y_pseudoclase_no_casan_mal() {
        // `p.nota` sólo a <p class=nota>; `nav a:hover` nunca pinta el <nav>.
        let html = "<style>p.nota { color: #ff0000; } div:hover { color: #00ff00; }</style><div><p>x</p></div>";
        assert_eq!(estilo(html, "p", 800.0).color, crate::html::DEFAULT_TEXT_COLOR);
        assert_eq!(estilo(html, "div", 800.0).color, crate::html::DEFAULT_TEXT_COLOR);
        let html = "<style>p.nota { color: #ff0000; }</style><p class=\"x nota\">x</p>";
        assert_eq!(estilo(html, "p", 800.0).color, 0xFFFF_0000);
    }

    #[test]
    fn comentarios_import_y_selector_raro_no_rompen_la_hoja() {
        let html = "<style>@import url(x.css); /* h1 { color: red } */ input[type=text]{color:#00ff00} p { color: #0000ff; }</style><p>x</p>";
        assert_eq!(estilo(html, "p", 800.0).color, 0xFF00_00FF);
    }

    #[test]
    fn variables_y_atajos() {
        let html = "<style>:root { --fg: #abcdef; } body { --bg: #fafafa; } p { color: var(--fg); background: var(--bg) url(x.png) no-repeat; border: 2px solid rgb(10, 20, 30); }</style><body><p>x</p></body>";
        let p = estilo(html, "p", 800.0);
        assert_eq!(p.background_color, 0xFFFA_FAFA);
        assert_eq!(p.border_width.top, 2.0);
        assert_eq!(p.border_color, 0xFF0A_141E);
        let html = "<style>body { --fg: #abcdef; } p { color: var(--fg); }</style><body><p>x</p></body>";
        assert_eq!(estilo(html, "p", 800.0).color, 0xFFAB_CDEF);
    }

    #[test]
    fn media_print_y_oscuro_no_aplican() {
        let html = "<style>@media print { p { color: #ff0000; } } @media (prefers-color-scheme: dark) { p { color: #00ff00; } } @media screen and (min-width: 600px) { p { font-size: 30px; } }</style><p>x</p>";
        let p = estilo(html, "p", 800.0);
        assert_eq!(p.color, crate::html::DEFAULT_TEXT_COLOR);
        assert_eq!(p.font_size, 30.0);
    }

    #[test]
    fn color_de_enlace_desde_la_hoja() {
        let html = "<style>a { color: #cc0000; }</style><p>ver <a href=x>esto</a></p>";
        assert_eq!(estilo(html, "p", 800.0).link_color, 0xFFCC_0000);
    }

    #[test]
    fn light_dark_toma_el_claro() {
        let html = "<style>html{color-scheme:light dark;background:light-dark(#eee,#222)}</style><body><p>x</p></body>";
        let mut doc = crate::html::parse_gfx_document(html, "https://e.org/");
        let _ = crate::html::layout_gfx_document(&mut doc, 800.0, 8.0);
        assert_eq!(doc.page_background, 0xFFEE_EEEE);
        assert_eq!(crate::computed::parse_color("light-dark(rgb(1,2,3), #000)"), Some(0xFF01_0203));
    }

    #[test]
    fn media_min_width() {
        let sheet = parse_stylesheet_full("@media (min-width: 400px) { p { color: #00ff00; } }");
        let st_n = cascade_node("p", "", "", None, &sheet, 300.0, &[]);
        let st_y = cascade_node("p", "", "", None, &sheet, 500.0, &[]);
        assert_ne!(st_y.color, st_n.color);
    }
}
