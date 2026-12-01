//! Cromo: pestañas, barra de navegación y marcadores.

use alloc::string::String;
use alloc::vec::Vec;

use super::layout::{CHROME_HEIGHT, TAB_ROW_HEIGHT};

pub const BACK_W: f32 = 52.0;
pub const GO_W: f32 = 36.0;
pub const NEW_TAB_W: f32 = 28.0;
pub const CLOSE_TAB_W: f32 = 28.0;
pub const BM_LIST_W: f32 = 36.0;
pub const BM_STAR_W: f32 = 36.0;
pub const TAB_W: f32 = 140.0;
pub const MAX_TABS: usize = 6;
/// URL de pestaña nueva; en runtime usar [`crate::rutas::demo_tab_url`].
pub const DEFAULT_TAB_URL: &str = "file:///var/paquetes/soso-web/share/ejemplo/web-prueba.html";

#[derive(Clone, Debug, Default)]
pub struct TabMeta {
    /// URL de la página que se ve (la barra la muestra cuando no se edita).
    pub url_text: String,
    /// `<title>` de la página, para la etiqueta de la pestaña.
    pub title: Option<String>,
    pub hist: Vec<String>,
    pub hist_pos: usize,
    pub error: Option<String>,
    pub scroll: f32,
}

impl TabMeta {
    pub fn new(url: String) -> Self {
        Self {
            url_text: url.clone(),
            hist: Vec::from([url]),
            hist_pos: 0,
            ..Self::default()
        }
    }

    pub fn can_back(&self) -> bool {
        self.hist_pos > 0
    }

    pub fn can_forward(&self) -> bool {
        self.hist_pos + 1 < self.hist.len()
    }

    pub fn go_back(&mut self) -> Option<String> {
        if !self.can_back() {
            return None;
        }
        self.hist_pos -= 1;
        let u = self.hist[self.hist_pos].clone();
        self.url_text = u.clone();
        self.error = None;
        Some(u)
    }

    pub fn go_forward(&mut self) -> Option<String> {
        if !self.can_forward() {
            return None;
        }
        self.hist_pos += 1;
        let u = self.hist[self.hist_pos].clone();
        self.url_text = u.clone();
        self.error = None;
        Some(u)
    }

    pub fn navigate(&mut self, url: String) {
        if self.hist_pos + 1 < self.hist.len() {
            self.hist.truncate(self.hist_pos + 1);
        }
        self.hist.push(url.clone());
        self.hist_pos = self.hist.len() - 1;
        self.url_text = url;
        self.error = None;
    }

    pub fn set_error(&mut self, msg: String) {
        self.error = Some(msg);
    }
}

#[derive(Clone, Debug, Default)]
pub struct Chrome {
    pub tema_claro: bool,
    /// Factor de escala UI (nivel WM → glifo_h / 16).
    pub ui_scale: f32,
    pub tabs: Vec<TabMeta>,
    pub active: usize,
    pub url_focus: bool,
    /// Texto que se está escribiendo en la barra (independiente de `url_text`:
    /// Escape o un clic fuera lo descartan sin tocar la URL de la página).
    pub url_edit: String,
    /// Posición del cursor en `url_edit`, en bytes y siempre en frontera de carácter.
    pub url_cursor: usize,
    /// Todo seleccionado (al enfocar): lo siguiente que se escriba lo sustituye.
    pub url_sel_all: bool,
    pub field_focus: Option<usize>,
}

impl Chrome {
    pub fn new(initial: String) -> Self {
        Self {
            tabs: Vec::from([TabMeta::new(initial)]),
            active: 0,
            ..Self::default()
        }
    }

    pub fn active_tab(&self) -> &TabMeta {
        &self.tabs[self.active]
    }

    pub fn active_tab_mut(&mut self) -> &mut TabMeta {
        &mut self.tabs[self.active]
    }

    pub fn can_new_tab(&self) -> bool {
        self.tabs.len() < MAX_TABS
    }

    pub fn new_tab(&mut self) -> bool {
        if !self.can_new_tab() {
            return false;
        }
        self.tabs
            .push(TabMeta::new(crate::rutas::demo_tab_url()));
        self.active = self.tabs.len() - 1;
        self.url_focus = false;
        self.field_focus = None;
        true
    }

    pub fn close_active_tab(&mut self) -> bool {
        if self.tabs.len() <= 1 {
            return false;
        }
        self.tabs.remove(self.active);
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        self.url_focus = false;
        self.field_focus = None;
        true
    }

    pub fn select_tab(&mut self, idx: usize) {
        if idx < self.tabs.len() {
            self.active = idx;
            self.url_focus = false;
            self.field_focus = None;
        }
    }

    /// Enfoca la barra con la URL actual seleccionada entera.
    pub fn url_enfocar(&mut self) {
        self.url_edit = self.active_tab().url_text.clone();
        self.url_cursor = self.url_edit.len();
        self.url_sel_all = true;
        self.url_focus = true;
        self.field_focus = None;
    }

    pub fn url_desenfocar(&mut self) {
        self.url_focus = false;
        self.url_sel_all = false;
    }

    fn url_quitar_seleccion(&mut self) {
        if self.url_sel_all {
            self.url_edit.clear();
            self.url_cursor = 0;
            self.url_sel_all = false;
        }
    }

    pub fn url_insertar(&mut self, c: char) {
        self.url_quitar_seleccion();
        let cur = self.url_cursor.min(self.url_edit.len());
        self.url_edit.insert(cur, c);
        self.url_cursor = cur + c.len_utf8();
    }

    pub fn url_borrar_atras(&mut self) {
        if self.url_sel_all {
            return self.url_quitar_seleccion();
        }
        if let Some((i, _)) = self.url_edit[..self.url_cursor].char_indices().next_back() {
            self.url_edit.remove(i);
            self.url_cursor = i;
        }
    }

    pub fn url_borrar_delante(&mut self) {
        if self.url_sel_all {
            return self.url_quitar_seleccion();
        }
        if self.url_cursor < self.url_edit.len() {
            self.url_edit.remove(self.url_cursor);
        }
    }

    /// Borra la palabra anterior al cursor (Ctrl+W).
    pub fn url_borrar_palabra(&mut self) {
        if self.url_sel_all {
            return self.url_quitar_seleccion();
        }
        let antes = &self.url_edit[..self.url_cursor];
        let sin_sep = antes.trim_end_matches(['/', '.', '?', '&', '=', ' ']);
        let inicio = sin_sep
            .rfind(['/', '.', '?', '&', '=', ' '])
            .map(|i| i + 1)
            .unwrap_or(0);
        self.url_edit.replace_range(inicio..self.url_cursor, "");
        self.url_cursor = inicio;
    }

    pub fn url_izquierda(&mut self) {
        if self.url_sel_all {
            self.url_sel_all = false;
            self.url_cursor = 0;
            return;
        }
        if let Some((i, _)) = self.url_edit[..self.url_cursor].char_indices().next_back() {
            self.url_cursor = i;
        }
    }

    pub fn url_derecha(&mut self) {
        self.url_sel_all = false;
        if let Some(c) = self.url_edit[self.url_cursor..].chars().next() {
            self.url_cursor += c.len_utf8();
        }
    }

    pub fn url_inicio(&mut self) {
        self.url_sel_all = false;
        self.url_cursor = 0;
    }

    pub fn url_fin(&mut self) {
        self.url_sel_all = false;
        self.url_cursor = self.url_edit.len();
    }

    pub fn url_seleccionar_todo(&mut self) {
        self.url_sel_all = true;
        self.url_cursor = self.url_edit.len();
    }

    /// Coloca el cursor (índice en bytes; se ajusta a frontera de carácter).
    pub fn url_poner_cursor(&mut self, idx: usize) {
        let mut i = idx.min(self.url_edit.len());
        while !self.url_edit.is_char_boundary(i) {
            i -= 1;
        }
        self.url_cursor = i;
        self.url_sel_all = false;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromeHit {
    NewTab,
    CloseTab,
    Tab(usize),
    Back,
    UrlField,
    Go,
    BookmarkStar,
    BookmarkList,
    None,
}

pub fn hit_chrome(mx: i32, my: i32, fb_w: f32) -> ChromeHit {
    let y = my as f32;
    let x = mx as f32;
    if y >= CHROME_HEIGHT {
        return ChromeHit::None;
    }
    if y < TAB_ROW_HEIGHT {
        if x < NEW_TAB_W {
            return ChromeHit::NewTab;
        }
        if x < NEW_TAB_W + CLOSE_TAB_W {
            return ChromeHit::CloseTab;
        }
        let tab_w = TAB_W;
        let start = NEW_TAB_W + CLOSE_TAB_W;
        let mut i = 0usize;
        let mut tx = start;
        while tx + tab_w <= fb_w - BM_LIST_W - BM_STAR_W && i < MAX_TABS {
            if x >= tx && x < tx + tab_w {
                return ChromeHit::Tab(i);
            }
            tx += tab_w;
            i += 1;
        }
        if x >= fb_w - BM_LIST_W {
            return ChromeHit::BookmarkList;
        }
        if x >= fb_w - BM_LIST_W - BM_STAR_W {
            return ChromeHit::BookmarkStar;
        }
        return ChromeHit::None;
    }
    if x < BACK_W {
        ChromeHit::Back
    } else if x >= fb_w - GO_W {
        ChromeHit::Go
    } else if x >= BACK_W {
        ChromeHit::UrlField
    } else {
        ChromeHit::None
    }
}

/// Etiqueta de pestaña: el título de la página o, sin él, la URL sin esquema.
/// (Antes se cortaba en el byte 10 y una tilde en esa posición tumbaba el proceso.)
pub fn tab_label(tab: &TabMeta) -> &str {
    if let Some(t) = tab.title.as_deref().filter(|t| !t.trim().is_empty()) {
        return t.trim();
    }
    let s = tab.url_text.as_str();
    s.split_once("://").map(|(_, r)| r).unwrap_or(s)
}

pub fn url_bar_y() -> f32 {
    TAB_ROW_HEIGHT + 6.0
}
