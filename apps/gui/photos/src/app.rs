//! Application state and behaviour: sources (Library / Favorites / Recents /
//! albums / Trash), the grid's view list and selection, the viewer and
//! slideshow, menus, dialogs, import, and the thumbnail work queue.
//! Painting lives in `ui.rs`; both share the geometry stored here (rects
//! measured at the last paint, the grid layout).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::filedialog::{self, FileDialog, Outcome};
use mikro_gui::i18n::{self, is_rtl, tr, trf};
use mikro_gui::image;
use mikro_gui::sys;
use mikro_gui::widget::{tpx, Dialog};

use crate::library::{self, Library, Photo};
use crate::model::{self, GroupBy, Grid, Section};
use crate::thumbs::{Build, Thumbs};
use crate::viewer::Viewer;

/// System UI scale (1 or 2): logical px = window px ÷ scale.
pub fn us() -> i32 {
    mikro_gui::apptheme::ui_scale()
}

// ── Geometry ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct R {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl R {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> R {
        R { x, y, w, h }
    }
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
    /// Mirrored inside the window (right-to-left locales).
    pub fn mir(self, ww: i32) -> R {
        R { x: i18n::mirror_x(self.x, self.w, 0, ww), ..self }
    }
    pub fn wr(self) -> mikro_gui::widget::Rect {
        mikro_gui::widget::Rect::new(self.x, self.y, self.w.max(0) as u32, self.h.max(0) as u32)
    }
}

pub fn top_h() -> i32 {
    46.max(tpx(14) as i32 + 30)
}
pub fn header_h() -> i32 {
    44.max(tpx(16) as i32 + 26)
}
pub fn side_row_h() -> i32 {
    30.max(tpx(13) as i32 + 14)
}
pub const SIDEBAR_W: i32 = 210;
pub const INFO_W: i32 = 270;
pub const FILM_H: i32 = 78;
pub const FILM_TILE: i32 = 54;
pub const GAP: i32 = 4;
pub const PAD: i32 = 20;
pub const FOOTER_H: i32 = 48;
pub const SCROLLBAR_W: i32 = 10;
pub const TILE_MIN: i32 = 72;
pub const TILE_MAX: i32 = 280;
pub const TILE_STEP: i32 = 8;
/// Slideshow interval.
pub const SLIDE_MS: i64 = 4000;
/// Slideshow controls stay visible this long after the pointer moves.
pub const SLIDE_CHROME_MS: i64 = 2500;
/// Recents: the most recently added/modified photos.
const RECENTS_MAX: usize = 120;
/// Thumbnail work per loop pass (ms) before yielding to input.
const THUMB_BUDGET_MS: i64 = 30;

// ── Sources & sidebar ────────────────────────────────────────────────────────

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Source {
    Library,
    Favorites,
    Recents,
    Album(String),
    Trash,
    /// One picture opened by path from outside the library.
    Single(String),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Side {
    Header(&'static str),
    Item(Source),
    NewAlbum,
}

// ── Toolbar ──────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tool {
    Back,
    Import,
    Slideshow,
    ZoomOut,
    ZoomIn,
    Slider,
    EmptyTrash,
    Restore,
    DeleteForever,
    Fav,
    RotL,
    RotR,
    Info,
    Trash,
}

impl Tool {
    /// Tooltip key (glyph tools) — text tools show their label.
    pub fn tip(self) -> Option<&'static str> {
        Some(match self {
            Tool::Slideshow => "photos.slideshow",
            Tool::ZoomOut => "photos.zoom_out",
            Tool::ZoomIn => "photos.zoom_in",
            Tool::Fav => "photos.favorite",
            Tool::RotL => "photos.rotate_left",
            Tool::RotR => "photos.rotate_right",
            Tool::Info => "photos.info",
            Tool::Trash => "photos.move_to_trash",
            _ => return None,
        })
    }
    pub fn shortcut(self) -> &'static str {
        match self {
            Tool::Slideshow => "F5",
            Tool::ZoomOut => "−",
            Tool::ZoomIn => "+",
            Tool::Fav => "F",
            Tool::RotL => "L",
            Tool::RotR => "R",
            Tool::Info => "I",
            Tool::Trash => "Del",
            _ => "",
        }
    }
}

// ── Menus ────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Act {
    Import,
    NewAlbum,
    NewAlbumWithSel,
    Slideshow,
    Close,
    SelectAll,
    SelectNone,
    ToggleFav,
    Trash,
    Restore,
    DeleteForever,
    EmptyTrash,
    GroupDay,
    GroupMonth,
    ZoomIn,
    ZoomOut,
    ToggleSidebar,
    ToggleInfo,
    Reload,
    Open,
    RotL,
    RotR,
    Wallpaper,
    Paint,
    Reveal,
    AddTo(usize),
    RemoveFromAlbum,
}

pub struct MItem {
    pub act: Act,
    pub label: String,
    pub hint: &'static str,
    pub enabled: bool,
    pub check: Option<bool>,
}
pub type MRow = Option<MItem>;

pub const MENU_TITLES: [&str; 4] = ["photos.menu_file", "photos.menu_edit", "photos.menu_view", "photos.menu_photo"];

pub struct Popup {
    /// The menu-bar menu this is (`None` = a context menu).
    pub bar: Option<usize>,
    pub items: Vec<MRow>,
    pub card: R,
    pub hover: i32,
    /// Anchor (context menus: the pointer; bar menus: the title rect).
    pub at: (i32, i32),
}

// ── Pending confirmations ────────────────────────────────────────────────────

pub enum Pending {
    DeleteForever(Vec<String>),
    EmptyTrash,
    Replace,
    NewAlbum(Vec<String>),
}

pub struct Band {
    /// Anchor and current point, content coordinates (left-to-right).
    pub a: (i32, i32),
    pub b: (i32, i32),
    /// Selection before the band started (kept with Ctrl/Shift).
    pub base: Vec<bool>,
}

pub struct Slide {
    pub playing: bool,
    pub next_at: i64,
    /// View indices shown, in order.
    pub list: Vec<usize>,
    pub pos: usize,
    pub chrome_until: i64,
    /// Whether the slideshow asked for full screen (toggled back at the end).
    pub fullscreen: bool,
    /// Return to the viewer (else the grid) when it ends.
    pub back_to_viewer: bool,
    /// Controls (prev, play/pause, next, close) measured at the last paint.
    pub btns: [R; 4],
}

/// Rotation banner buttons.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ban {
    Revert,
    Copy,
    Replace,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Drag {
    None,
    Slider,
    Scrollbar(i32),
}

pub struct State {
    pub ww: i32,
    pub wh: i32,
    pub lib: Library,
    pub trash: Vec<Photo>,
    pub source: Source,
    /// Indices into `lib.photos` (or `trash`), newest first.
    pub view: Vec<usize>,
    pub sections: Vec<Section>,
    pub grid: Grid,
    pub sel: Vec<bool>,
    pub anchor: Option<usize>,
    pub focus: Option<usize>,
    pub hover: Option<usize>,
    pub band: Option<Band>,
    pub scroll: f32,
    pub scroll_to: i32,
    pub tile: i32,
    pub group: GroupBy,
    pub show_sidebar: bool,
    pub show_info: bool,
    pub thumbs: Thumbs,
    /// View indices whose thumbnails were missing at the last paint.
    pub want: Vec<usize>,
    pub viewer: Option<Viewer>,
    pub slide: Option<Slide>,
    pub popup: Option<Popup>,
    pub titles: Vec<R>,
    pub title_hover: i32,
    pub tools: Vec<(Tool, R)>,
    pub tool_hover: Option<Tool>,
    pub slider: R,
    pub side: Vec<(Side, R)>,
    pub side_hover: Option<usize>,
    /// Viewer chrome measured at the last paint.
    pub nav_prev: R,
    pub nav_next: R,
    pub film: Vec<(usize, R)>,
    pub banner: Vec<(Ban, R)>,
    pub banner_hover: Option<Ban>,
    pub gif_pill: R,
    pub dialog: Option<FileDialog>,
    pub confirm: Box<Dialog>,
    pub pending: Option<Pending>,
    pub toast: Option<(String, i64)>,
    pub mods: u8,
    pub mouse: (i32, i32),
    pub last_click: (i64, usize),
    pub drag: Drag,
    pub tip_since: i64,
    pub tip_shown: bool,
    /// Drop target under a drag: an album row index in `side`, or the content.
    pub dnd_over: Option<Option<usize>>,
    pub tz_secs: i64,
    pub want_exit: bool,
    /// Ask the window manager to toggle full screen (slideshow).
    pub want_fullscreen: bool,
    pub import_dir: Option<String>,
}

// ── Preferences (~/.photos.conf) ─────────────────────────────────────────────

fn prefs_path(home: &str) -> String {
    model::join(home, ".photos.conf")
}

pub fn tz_secs() -> i64 {
    mikro_gui::desktop_config::DesktopConfig::load().tz_offset_min as i64 * 60
}

impl State {
    pub fn new(ww: i32, wh: i32) -> State {
        let home = filedialog::home_dir();
        let lib = Library::load(&home);
        let thumbs = Thumbs::new(&home);
        let mut st = State {
            ww,
            wh,
            lib,
            trash: Vec::new(),
            source: Source::Library,
            view: Vec::new(),
            sections: Vec::new(),
            grid: Grid::default(),
            sel: Vec::new(),
            anchor: None,
            focus: None,
            hover: None,
            band: None,
            scroll: 0.0,
            scroll_to: 0,
            tile: 136,
            group: GroupBy::Day,
            show_sidebar: true,
            show_info: false,
            thumbs,
            want: Vec::new(),
            viewer: None,
            slide: None,
            popup: None,
            titles: Vec::new(),
            title_hover: -1,
            tools: Vec::new(),
            tool_hover: None,
            slider: R::default(),
            side: Vec::new(),
            side_hover: None,
            nav_prev: R::default(),
            nav_next: R::default(),
            film: Vec::new(),
            banner: Vec::new(),
            banner_hover: None,
            gif_pill: R::default(),
            dialog: None,
            confirm: Dialog::new("", "", &[tr("common.ok")]),
            pending: None,
            toast: None,
            mods: 0,
            mouse: (0, 0),
            last_click: (0, usize::MAX),
            drag: Drag::None,
            tip_since: 0,
            tip_shown: false,
            dnd_over: None,
            tz_secs: tz_secs(),
            want_exit: false,
            want_fullscreen: false,
            import_dir: None,
        };
        st.load_prefs();
        st.rebuild_view();
        st
    }

    fn load_prefs(&mut self) {
        let Some(b) = sys::read_file(&library::cpath(&prefs_path(&self.lib.home))) else { return };
        let text = String::from_utf8_lossy(&b);
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "tile" => self.tile = v.parse::<i32>().unwrap_or(136).clamp(TILE_MIN, TILE_MAX),
                "group" => self.group = if v == "month" { GroupBy::Month } else { GroupBy::Day },
                "sidebar" => self.show_sidebar = v != "0",
                "info" => self.show_info = v == "1",
                _ => {}
            }
        }
    }

    pub fn save_prefs(&self) {
        let s = alloc::format!(
            "tile={}\ngroup={}\nsidebar={}\ninfo={}\n",
            self.tile,
            if self.group == GroupBy::Month { "month" } else { "day" },
            self.show_sidebar as u8,
            self.show_info as u8
        );
        sys::write_file(&library::cpath(&prefs_path(&self.lib.home)), s.as_bytes());
    }

    // ── View list ────────────────────────────────────────────────────────────

    pub fn items(&self) -> &[Photo] {
        if matches!(self.source, Source::Trash | Source::Single(_)) { &self.trash } else { &self.lib.photos }
    }

    pub fn photo(&self, vi: usize) -> &Photo {
        &self.items()[self.view[vi]]
    }

    pub fn local(&self, t: i64) -> i64 {
        t + self.tz_secs
    }

    pub fn group_by(&self) -> GroupBy {
        if self.source == Source::Recents { GroupBy::Day } else { self.group }
    }

    /// Rebuild the view list for the current source (keeping the selection,
    /// focus and viewer on the same files).
    pub fn rebuild_view(&mut self) {
        let sel_paths: Vec<String> = (0..self.view.len()).filter(|&i| self.sel.get(i) == Some(&true)).map(|i| self.photo(i).path.clone()).collect();
        let focus_path = self.focus.filter(|&f| f < self.view.len()).map(|f| self.photo(f).path.clone());
        let lib = &self.lib;
        self.view = match &self.source {
            Source::Library => (0..lib.photos.len()).collect(),
            Source::Favorites => (0..lib.photos.len()).filter(|&i| lib.is_favorite(&lib.photos[i].path)).collect(),
            Source::Recents => (0..lib.photos.len().min(RECENTS_MAX)).collect(),
            Source::Album(dir) => (0..lib.photos.len()).filter(|&i| model::is_within(&lib.photos[i].path, dir)).collect(),
            Source::Trash => {
                self.trash = library::trash_photos(&lib.home);
                (0..self.trash.len()).collect()
            }
            Source::Single(p) => {
                self.trash = library::Photo::from_path(p).into_iter().collect();
                (0..self.trash.len()).collect()
            }
        };
        let times: Vec<i64> = (0..self.view.len()).map(|i| self.local(self.photo(i).mtime)).collect();
        self.sections = model::sections(&times, self.group_by());
        self.sel = (0..self.view.len()).map(|i| sel_paths.iter().any(|p| *p == self.photo(i).path)).collect();
        self.focus = focus_path.and_then(|fp| (0..self.view.len()).find(|&i| self.photo(i).path == fp));
        self.anchor = self.anchor.filter(|&a| a < self.view.len());
        self.hover = None;
        self.band = None;
        // Keep the viewer on its photo (or close it when the photo is gone).
        if let Some(v) = self.viewer.as_mut() {
            let path = v.path.clone();
            match (0..self.view.len()).find(|&i| self.items()[self.view[i]].path == path) {
                Some(i) => self.viewer.as_mut().unwrap().idx = i,
                None => self.viewer = None,
            }
        }
        self.relayout();
    }

    /// Rescan the disk (after a file operation) and rebuild the view.
    pub fn reload(&mut self) {
        let home = self.lib.home.clone();
        self.lib = Library::load(&home);
        if let Source::Album(p) = &self.source {
            if !library::is_dir(p) {
                self.source = Source::Library;
            }
        }
        self.rebuild_view();
    }

    pub fn set_source(&mut self, s: Source) {
        if self.source == s {
            return;
        }
        self.source = s;
        self.viewer = None;
        self.sel.clear();
        self.focus = None;
        self.anchor = None;
        self.scroll = 0.0;
        self.scroll_to = 0;
        self.rebuild_view();
    }

    pub fn source_title(&self) -> String {
        match &self.source {
            Source::Library => String::from(tr("photos.library")),
            Source::Favorites => String::from(tr("photos.favorites")),
            Source::Recents => String::from(tr("photos.recents")),
            Source::Album(p) => String::from(model::base_name(p)),
            Source::Trash => String::from(tr("photos.trash")),
            Source::Single(p) => String::from(model::base_name(p)),
        }
    }

    /// Open `path` in the viewer: inside the library when it is part of it
    /// (`~/Pictures` or the system pictures), else on its own.
    pub fn open_path(&mut self, path: &str) {
        let path = path.trim_end_matches('/');
        let in_lib = model::is_within(path, &self.lib.pictures) || model::is_within(path, library::SYSTEM_DIR);
        if in_lib {
            if let Some(k) = self.lib.photos.iter().position(|p| p.path == path) {
                self.set_source(Source::Library);
                if let Some(i) = self.view.iter().position(|&v| v == k) {
                    self.open_viewer(i);
                    return;
                }
            }
        }
        if library::Photo::from_path(path).is_none() {
            self.toast(String::from(tr("photos.unreadable")));
            return;
        }
        self.set_source(Source::Single(String::from(path)));
        if !self.view.is_empty() {
            self.open_viewer(0);
        }
    }

    // ── Layout ───────────────────────────────────────────────────────────────

    pub fn sidebar_visible(&self) -> bool {
        self.show_sidebar && self.viewer.is_none() && self.ww >= 560
    }

    /// The grid's area (window coordinates).
    pub fn content(&self) -> R {
        let t = top_h();
        let sw = if self.sidebar_visible() { SIDEBAR_W } else { 0 };
        R::new(sw, t, (self.ww - sw).max(1), (self.wh - t).max(1)).mir(self.ww)
    }

    /// The viewer's image area (window coordinates).
    pub fn view_rect(&self) -> R {
        let t = top_h();
        let iw = if self.show_info && self.ww >= 640 { INFO_W } else { 0 };
        R::new(0, t, (self.ww - iw).max(1), (self.wh - t - FILM_H).max(1)).mir(self.ww)
    }

    pub fn info_rect(&self) -> Option<R> {
        if !(self.show_info && self.ww >= 640) {
            return None;
        }
        let t = top_h();
        Some(R::new(self.ww - INFO_W, t, INFO_W, self.wh - t).mir(self.ww))
    }

    pub fn film_rect(&self) -> R {
        let vr = self.view_rect();
        R::new(vr.x, vr.y + vr.h, vr.w, FILM_H)
    }

    pub fn relayout(&mut self) {
        let c = self.content();
        let lens: Vec<usize> = self.sections.iter().map(|s| s.len).collect();
        self.grid = Grid::new(&lens, c.w - SCROLLBAR_W / 2, self.tile, GAP, PAD, header_h());
        self.clamp_scroll();
        self.layout_sidebar();
    }

    pub fn content_h(&self) -> i32 {
        self.grid.total_h + if self.view.is_empty() { 0 } else { FOOTER_H }
    }

    pub fn max_scroll(&self) -> i32 {
        (self.content_h() - self.content().h).max(0)
    }

    pub fn clamp_scroll(&mut self) {
        let m = self.max_scroll();
        self.scroll_to = self.scroll_to.clamp(0, m);
        if self.scroll > m as f32 {
            self.scroll = m as f32;
        }
        if self.scroll < 0.0 {
            self.scroll = 0.0;
        }
    }

    /// Advance smooth scrolling one step. True while moving.
    pub fn step_scroll(&mut self) -> bool {
        let d = self.scroll_to as f32 - self.scroll;
        if d.abs() < 0.5 {
            if self.scroll != self.scroll_to as f32 {
                self.scroll = self.scroll_to as f32;
                return true;
            }
            return false;
        }
        self.scroll += d * 0.4;
        if (self.scroll_to as f32 - self.scroll).abs() < 0.5 {
            self.scroll = self.scroll_to as f32;
        }
        true
    }

    fn layout_sidebar(&mut self) {
        self.side.clear();
        if !self.sidebar_visible() {
            return;
        }
        let rh = side_row_h();
        let hh = 28;
        let (x, w) = (10, SIDEBAR_W - 20);
        let mut y = top_h() + 10;
        let ww = self.ww;
        let push = |side: &mut Vec<(Side, R)>, s: Side, h: i32, y: &mut i32| {
            side.push((s, R::new(x, *y, w, h).mir(ww)));
            *y += h;
        };
        push(&mut self.side, Side::Header("photos.section_photos"), hh, &mut y);
        for s in [Source::Library, Source::Favorites, Source::Recents] {
            push(&mut self.side, Side::Item(s), rh, &mut y);
        }
        y += 8;
        push(&mut self.side, Side::Header("photos.section_albums"), hh, &mut y);
        // "+ New album" sits on the header row's trailing end.
        let hdr = self.side.last().unwrap().1;
        let nb = R::new(x + w - 26, hdr.y + (hh - 22) / 2, 22, 22).mir(ww);
        self.side.push((Side::NewAlbum, nb));
        let bottom = self.wh - rh - 14;
        for a in &self.lib.albums {
            if y + rh > bottom - 8 {
                break;
            }
            self.side.push((Side::Item(Source::Album(a.path.clone())), R::new(x, y, w, rh).mir(ww)));
            y += rh;
        }
        self.side.push((Side::Item(Source::Trash), R::new(x, bottom, w, rh).mir(ww)));
    }

    /// Item rect of view index `i` in window coordinates (mirrored, scrolled).
    pub fn item_rect(&self, i: usize) -> Option<R> {
        let (x, y, w, h) = self.grid.item_rect(i)?;
        let c = self.content();
        let r = R::new(c.x + x, c.y + y - self.scroll as i32, w, h);
        Some(if is_rtl() { R { x: c.x + c.w - (x + w) - SCROLLBAR_W / 2, ..r } } else { r })
    }

    /// Window point → content coordinates (left-to-right, unscrolled).
    pub fn to_content(&self, mx: i32, my: i32) -> (i32, i32) {
        let c = self.content();
        let lx = if is_rtl() { c.x + c.w - SCROLLBAR_W / 2 - 1 - mx } else { mx - c.x };
        (lx, my - c.y + self.scroll as i32)
    }

    pub fn item_at(&self, mx: i32, my: i32) -> Option<usize> {
        if !self.content().contains(mx, my) {
            return None;
        }
        let (x, y) = self.to_content(mx, my);
        self.grid.hit(x, y)
    }

    /// Scroll so view index `i` is fully visible.
    pub fn reveal(&mut self, i: usize) {
        let Some((_, y, _, h)) = self.grid.item_rect(i) else { return };
        let ch = self.content().h;
        let top = if self.grid.locate(i).map_or(false, |(_, j)| (j as i32) < self.grid.cols) { y - self.grid.header_h } else { y - 8 };
        if top < self.scroll_to {
            self.scroll_to = top.max(0);
        } else if y + h + 8 > self.scroll_to + ch {
            self.scroll_to = y + h + 8 - ch;
        }
        self.clamp_scroll();
    }

    pub fn scrollbar(&self) -> Option<(R, R)> {
        let c = self.content();
        let total = self.content_h();
        if total <= c.h {
            return None;
        }
        let track = R::new(c.x + c.w - SCROLLBAR_W, c.y + 4, SCROLLBAR_W, c.h - 8);
        let track = if is_rtl() { R { x: c.x, ..track } } else { track };
        let th = (track.h as i64 * c.h as i64 / total as i64).max(28) as i32;
        let ty = track.y + ((track.h - th) as i64 * self.scroll as i64 / self.max_scroll().max(1) as i64) as i32;
        Some((track, R::new(track.x, ty, track.w, th)))
    }

    // ── Selection ────────────────────────────────────────────────────────────

    pub fn selected(&self) -> Vec<usize> {
        (0..self.view.len()).filter(|&i| self.sel.get(i) == Some(&true)).collect()
    }

    pub fn select_only(&mut self, i: usize) {
        self.sel = alloc::vec![false; self.view.len()];
        if i < self.sel.len() {
            self.sel[i] = true;
        }
        self.anchor = Some(i);
        self.focus = Some(i);
    }

    pub fn select_range(&mut self, to: usize, keep: bool) {
        let a = self.anchor.unwrap_or(to);
        if !keep {
            self.sel = alloc::vec![false; self.view.len()];
        }
        let (lo, hi) = (a.min(to), a.max(to));
        for i in lo..=hi.min(self.view.len().saturating_sub(1)) {
            self.sel[i] = true;
        }
        self.focus = Some(to);
    }

    pub fn select_all(&mut self) {
        self.sel = alloc::vec![true; self.view.len()];
    }

    pub fn select_none(&mut self) {
        self.sel = alloc::vec![false; self.view.len()];
    }

    /// Photos an action applies to: the viewer's photo, else the selection.
    pub fn targets(&self) -> Vec<usize> {
        if let Some(v) = &self.viewer {
            return alloc::vec![v.idx];
        }
        self.selected()
    }

    fn target_paths(&self) -> Vec<String> {
        self.targets().into_iter().map(|i| self.photo(i).path.clone()).collect()
    }

    // ── Viewer ───────────────────────────────────────────────────────────────

    pub fn open_viewer(&mut self, i: usize) {
        if i >= self.view.len() {
            return;
        }
        let path = self.photo(i).path.clone();
        self.popup = None;
        self.select_only(i);
        match self.viewer.as_mut() {
            Some(v) => v.reset(i, &path),
            None => self.viewer = Some(Viewer::new(i, &path)),
        }
    }

    pub fn close_viewer(&mut self) {
        if let Some(v) = self.viewer.take() {
            self.select_only(v.idx);
            self.relayout();
            self.reveal(v.idx);
            self.scroll = self.scroll_to as f32;
        }
    }

    /// Next / previous photo in the viewer (`d` = ±1, reading order).
    pub fn step_viewer(&mut self, d: i32) {
        let n = self.view.len() as i32;
        let Some(v) = self.viewer.as_ref() else { return };
        if n == 0 {
            return;
        }
        let i = v.idx as i32 + d;
        if i < 0 || i >= n {
            return;
        }
        self.open_viewer(i as usize);
    }

    /// Decode a pending viewer photo; cache its thumbnail on the way.
    pub fn load_viewer(&mut self) {
        let Some(v) = self.viewer.as_mut() else { return };
        if !v.need_load {
            return;
        }
        v.load();
        let idx = v.idx;
        if idx < self.view.len() {
            let p = self.photo(idx).clone();
            if !self.thumbs.has_disk(p.key) {
                let (thumbs, viewer) = (&mut self.thumbs, &self.viewer);
                if let Some(img) = viewer.as_ref().and_then(|v| v.img.as_ref()) {
                    thumbs.store_from_image(&p, img, 0);
                }
            }
        }
        if let Some(s) = self.slide.as_mut() {
            s.next_at = sys::vdso_uptime_ms() + SLIDE_MS;
        }
    }

    // ── Slideshow ────────────────────────────────────────────────────────────

    pub fn start_slideshow(&mut self) {
        if self.view.is_empty() {
            return;
        }
        let sel = self.selected();
        let (list, pos) = if self.viewer.is_none() && sel.len() > 1 {
            (sel, 0)
        } else {
            let start = self.viewer.as_ref().map(|v| v.idx).or(self.focus).or(sel.first().copied()).unwrap_or(0);
            ((0..self.view.len()).collect(), start)
        };
        let back = self.viewer.is_some();
        self.popup = None;
        let now = sys::vdso_uptime_ms();
        self.slide = Some(Slide {
            playing: true,
            next_at: now + SLIDE_MS,
            list,
            pos,
            chrome_until: now + SLIDE_CHROME_MS,
            fullscreen: true,
            back_to_viewer: back,
            btns: [R::default(); 4],
        });
        self.want_fullscreen = true;
        self.show_slide();
    }

    fn show_slide(&mut self) {
        let Some(s) = self.slide.as_ref() else { return };
        let Some(&i) = s.list.get(s.pos) else { return };
        let path = self.photo(i).path.clone();
        match self.viewer.as_mut() {
            Some(v) => v.reset(i, &path),
            None => self.viewer = Some(Viewer::new(i, &path)),
        }
    }

    pub fn slide_step(&mut self, d: i32) {
        let Some(s) = self.slide.as_mut() else { return };
        let n = s.list.len() as i32;
        if n == 0 {
            return;
        }
        s.pos = ((s.pos as i32 + d).rem_euclid(n)) as usize;
        s.next_at = sys::vdso_uptime_ms() + SLIDE_MS;
        self.show_slide();
    }

    pub fn slide_toggle(&mut self) {
        if let Some(s) = self.slide.as_mut() {
            s.playing = !s.playing;
            s.next_at = sys::vdso_uptime_ms() + SLIDE_MS;
            s.chrome_until = sys::vdso_uptime_ms() + SLIDE_CHROME_MS;
        }
    }

    pub fn end_slideshow(&mut self) {
        let Some(s) = self.slide.take() else { return };
        if s.fullscreen {
            self.want_fullscreen = true;
        }
        if !s.back_to_viewer {
            let idx = self.viewer.as_ref().map(|v| v.idx);
            self.viewer = None;
            if let Some(i) = idx {
                self.select_only(i);
                self.reveal(i);
            }
        }
    }

    /// Timed advance. True when the slide changed.
    pub fn tick_slideshow(&mut self, now: i64) -> bool {
        let Some(s) = self.slide.as_ref() else { return false };
        let loading = self.viewer.as_ref().map_or(false, |v| v.need_load);
        if s.playing && !loading && now >= s.next_at {
            self.slide_step(1);
            return true;
        }
        false
    }

    // ── Thumbnails ───────────────────────────────────────────────────────────

    /// Build missing thumbnails within a time budget: cached ones first (cheap
    /// PNG decodes), then at most one full photo decode. True when any
    /// became ready.
    pub fn pump_thumbs(&mut self, film_size: u32) -> bool {
        if self.want.is_empty() || self.viewer.as_ref().map_or(false, |v| v.need_load) {
            return false;
        }
        let t0 = sys::vdso_uptime_ms();
        let tile = (self.grid.tile * us()) as u32;
        let want = core::mem::take(&mut self.want);
        let mut any = false;
        let mut decode_tried = false;
        let viewing = self.viewer.is_some();
        // Pass 1: no full decodes; pass 2: one full decode.
        for pass in 0..2 {
            for &vi in &want {
                if vi >= self.view.len() {
                    continue;
                }
                if sys::vdso_uptime_ms() - t0 > THUMB_BUDGET_MS && (pass == 0 || decode_tried) {
                    return any;
                }
                let size = if viewing { film_size } else { tile };
                let key = self.photo(vi).key;
                if self.thumbs.exact(key, size).is_some() || self.thumbs.is_failed(key) {
                    continue;
                }
                let p = self.photo(vi).clone();
                if pass == 1 {
                    if decode_tried {
                        return any;
                    }
                    decode_tried = true;
                }
                match self.thumbs.build(&p, size, pass == 1) {
                    Build::Ready | Build::Failed => any = true,
                    Build::NeedsDecode => {}
                }
            }
        }
        any
    }

    // ── Toasts ───────────────────────────────────────────────────────────────

    pub fn toast(&mut self, msg: String) {
        self.toast = Some((msg, sys::vdso_uptime_ms() + 2600));
    }

    pub fn fail(&mut self, what: &'static str, e: i64) {
        let msg = trf(what, &errstr(e));
        self.toast(msg);
    }

    // ── Actions ──────────────────────────────────────────────────────────────

    pub fn act_enabled(&self, a: Act) -> bool {
        let n = self.targets().len();
        let trash = self.source == Source::Trash;
        let viewer = self.viewer.is_some();
        let one = n == 1;
        let user_owned = || self.targets().iter().all(|&i| !self.photo(i).system);
        match a {
            Act::Import | Act::NewAlbum => !trash,
            Act::NewAlbumWithSel => !trash && n > 0 && !viewer,
            Act::Slideshow => !self.view.is_empty() && !trash,
            Act::SelectAll => !viewer && !self.view.is_empty(),
            Act::SelectNone => !viewer && n > 0,
            Act::ToggleFav => n > 0 && !trash,
            Act::Trash => n > 0 && !trash && user_owned(),
            Act::Restore | Act::DeleteForever => trash && n > 0,
            Act::EmptyTrash => trash && !self.view.is_empty(),
            Act::ZoomIn => if viewer { true } else { self.tile < TILE_MAX },
            Act::ZoomOut => if viewer { self.viewer.as_ref().map_or(false, |v| v.zoom > 1.0) } else { self.tile > TILE_MIN },
            Act::ToggleInfo => viewer,
            Act::ToggleSidebar => !viewer,
            Act::Open => n > 0 && !viewer,
            Act::RotL | Act::RotR => viewer && self.viewer.as_ref().map_or(false, |v| v.img.is_some()),
            Act::Wallpaper | Act::Paint | Act::Reveal => one && !trash,
            Act::AddTo(_) => n > 0 && !trash,
            Act::RemoveFromAlbum => n > 0 && matches!(self.source, Source::Album(_)),
            _ => true,
        }
    }

    fn item(&self, act: Act, key: &'static str, hint: &'static str) -> MRow {
        Some(MItem { act, label: String::from(tr(key)), hint, enabled: self.act_enabled(act), check: None })
    }

    fn check(&self, act: Act, key: &'static str, hint: &'static str, on: bool) -> MRow {
        Some(MItem { act, label: String::from(tr(key)), hint, enabled: self.act_enabled(act), check: Some(on) })
    }

    /// "Add to “Album”" rows (albums other than the current one).
    fn album_rows(&self, rows: &mut Vec<MRow>) {
        let cur = match &self.source {
            Source::Album(p) => Some(p.clone()),
            _ => None,
        };
        let mut n = 0;
        for (i, a) in self.lib.albums.iter().enumerate() {
            if cur.as_deref() == Some(a.path.as_str()) {
                continue;
            }
            if n == 8 {
                break;
            }
            n += 1;
            rows.push(Some(MItem { act: Act::AddTo(i), label: trf("photos.add_to", &a.name), hint: "", enabled: self.act_enabled(Act::AddTo(i)), check: None }));
        }
    }

    pub fn menu_items(&self, m: usize) -> Vec<MRow> {
        let mut v = Vec::new();
        match m {
            0 => {
                v.push(self.item(Act::Import, "photos.import", "Ctrl+I"));
                v.push(self.item(Act::NewAlbum, "photos.new_album", "Ctrl+Shift+N"));
                v.push(self.item(Act::NewAlbumWithSel, "photos.new_album_sel", ""));
                v.push(None);
                v.push(self.item(Act::Slideshow, "photos.slideshow", "F5"));
                v.push(None);
                v.push(self.item(Act::Close, "photos.close_window", "Ctrl+W"));
            }
            1 => {
                v.push(self.item(Act::SelectAll, "photos.select_all", "Ctrl+A"));
                v.push(self.item(Act::SelectNone, "photos.select_none", "Esc"));
                v.push(None);
                v.push(self.item(Act::ToggleFav, "photos.favorite", "F"));
                if self.source == Source::Trash {
                    v.push(self.item(Act::Restore, "photos.restore", ""));
                    v.push(self.item(Act::DeleteForever, "photos.delete_forever", "Del"));
                    v.push(None);
                    v.push(self.item(Act::EmptyTrash, "photos.empty_trash", ""));
                } else {
                    v.push(self.item(Act::Trash, "photos.move_to_trash", "Del"));
                }
            }
            2 => {
                let day = self.group == GroupBy::Day;
                v.push(self.check(Act::GroupDay, "photos.group_day", "", day));
                v.push(self.check(Act::GroupMonth, "photos.group_month", "", !day));
                v.push(None);
                v.push(self.check(Act::ZoomIn, "photos.zoom_in", "Ctrl+=", false));
                v.push(self.check(Act::ZoomOut, "photos.zoom_out", "Ctrl+-", false));
                v.push(None);
                v.push(self.check(Act::ToggleSidebar, "photos.show_sidebar", "", self.show_sidebar));
                v.push(self.check(Act::ToggleInfo, "photos.show_info", "I", self.show_info));
                v.push(None);
                v.push(self.check(Act::Reload, "photos.reload", "Ctrl+R", false));
            }
            _ => {
                v.push(self.item(Act::Open, "photos.open", "Enter"));
                v.push(self.item(Act::RotL, "photos.rotate_left", "L"));
                v.push(self.item(Act::RotR, "photos.rotate_right", "R"));
                v.push(None);
                v.push(self.item(Act::Wallpaper, "photos.set_wallpaper", ""));
                v.push(self.item(Act::Paint, "photos.open_in_paint", ""));
                v.push(self.item(Act::Reveal, "photos.show_in_files", ""));
                if !self.lib.albums.is_empty() && self.source != Source::Trash {
                    v.push(None);
                    self.album_rows(&mut v);
                }
                if matches!(self.source, Source::Album(_)) {
                    v.push(self.item(Act::RemoveFromAlbum, "photos.remove_from_album", ""));
                }
            }
        }
        v
    }

    /// The right-click menu for the current targets (or the empty area).
    pub fn context_items(&self) -> Vec<MRow> {
        let mut v = Vec::new();
        if self.targets().is_empty() {
            v.push(self.item(Act::Import, "photos.import", "Ctrl+I"));
            v.push(self.item(Act::NewAlbum, "photos.new_album", ""));
            v.push(None);
            v.push(self.item(Act::SelectAll, "photos.select_all", "Ctrl+A"));
            if self.source == Source::Trash {
                v.push(self.item(Act::EmptyTrash, "photos.empty_trash", ""));
            }
            return v;
        }
        if self.source == Source::Trash {
            v.push(self.item(Act::Restore, "photos.restore", ""));
            v.push(self.item(Act::DeleteForever, "photos.delete_forever", "Del"));
            return v;
        }
        let fav = self.targets().iter().all(|&i| self.lib.is_favorite(&self.photo(i).path));
        if self.viewer.is_none() {
            v.push(self.item(Act::Open, "photos.open", "Enter"));
        }
        v.push(self.item(Act::ToggleFav, if fav { "photos.unfavorite" } else { "photos.favorite" }, "F"));
        v.push(None);
        v.push(self.item(Act::Wallpaper, "photos.set_wallpaper", ""));
        v.push(self.item(Act::Paint, "photos.open_in_paint", ""));
        v.push(self.item(Act::Reveal, "photos.show_in_files", ""));
        if !self.lib.albums.is_empty() {
            v.push(None);
            self.album_rows(&mut v);
        }
        if self.viewer.is_none() {
            v.push(self.item(Act::NewAlbumWithSel, "photos.new_album_sel", ""));
        }
        if matches!(self.source, Source::Album(_)) {
            v.push(self.item(Act::RemoveFromAlbum, "photos.remove_from_album", ""));
        }
        v.push(None);
        v.push(self.item(Act::Trash, "photos.move_to_trash", "Del"));
        v
    }

    pub fn do_act(&mut self, a: Act) {
        if !self.act_enabled(a) {
            return;
        }
        self.popup = None;
        match a {
            Act::Import => self.open_import(),
            Act::NewAlbum => self.ask_new_album(Vec::new()),
            Act::NewAlbumWithSel => {
                let paths = self.target_paths();
                self.ask_new_album(paths);
            }
            Act::Slideshow => self.start_slideshow(),
            Act::Close => self.want_exit = true,
            Act::SelectAll => self.select_all(),
            Act::SelectNone => self.select_none(),
            Act::ToggleFav => self.toggle_fav(),
            Act::Trash => self.trash_targets(),
            Act::Restore => self.restore_targets(),
            Act::DeleteForever => {
                let paths = self.target_paths();
                let n = paths.len();
                self.ask(Pending::DeleteForever(paths), tr("photos.delete_forever_title"), &trf("photos.delete_forever_body", &count_label(n)), tr("photos.delete"), true);
            }
            Act::EmptyTrash => {
                let n = self.view.len();
                self.ask(Pending::EmptyTrash, tr("photos.empty_trash_title"), &trf("photos.delete_forever_body", &count_label(n)), tr("photos.empty_trash"), true);
            }
            Act::GroupDay | Act::GroupMonth => {
                self.group = if a == Act::GroupDay { GroupBy::Day } else { GroupBy::Month };
                self.save_prefs();
                self.rebuild_view();
            }
            Act::ZoomIn | Act::ZoomOut => self.zoom_step(a == Act::ZoomIn),
            Act::ToggleSidebar => {
                self.show_sidebar = !self.show_sidebar;
                self.save_prefs();
                self.relayout();
            }
            Act::ToggleInfo => {
                self.show_info = !self.show_info;
                self.save_prefs();
                if let Some(v) = self.viewer.as_mut() {
                    v.pan = (0.0, 0.0);
                    v.disp = None;
                }
            }
            Act::Reload => self.reload(),
            Act::Open => {
                let t = self.focus.filter(|f| self.sel.get(*f) == Some(&true)).or(self.selected().first().copied());
                if let Some(i) = t {
                    self.open_viewer(i);
                }
            }
            Act::RotL | Act::RotR => {
                if let Some(v) = self.viewer.as_mut() {
                    v.rotate(a == Act::RotR);
                }
            }
            Act::Wallpaper => {
                if let Some(&i) = self.targets().first() {
                    let path = self.photo(i).path.clone();
                    if library::set_wallpaper(&path) {
                        self.toast(String::from(tr("photos.wallpaper_set")));
                    } else {
                        self.toast(String::from(tr("photos.wallpaper_failed")));
                    }
                }
            }
            Act::Paint => {
                if let Some(&i) = self.targets().first() {
                    let path = self.photo(i).path.clone();
                    let r = library::open_in_paint(&path);
                    if r < 0 {
                        self.fail("photos.err_paint", r);
                    }
                }
            }
            Act::Reveal => {
                if let Some(&i) = self.targets().first() {
                    let path = self.photo(i).path.clone();
                    let r = library::reveal_in_files(&path);
                    if r < 0 {
                        self.fail("photos.err_files", r);
                    }
                }
            }
            Act::AddTo(k) => self.add_to_album(k),
            Act::RemoveFromAlbum => self.remove_from_album(),
        }
    }

    pub fn zoom_step(&mut self, inc: bool) {
        let r = self.view_rect();
        if let Some(v) = self.viewer.as_mut() {
            let s = us();
            let (cx, cy) = ((r.x + r.w / 2) * s, (r.y + r.h / 2) * s);
            v.zoom_at(if inc { 1.25 } else { 0.8 }, cx, cy, (r.x * s, r.y * s, r.w * s, r.h * s), s);
            return;
        }
        let t = if inc { self.tile + 2 * TILE_STEP } else { self.tile - 2 * TILE_STEP };
        self.set_tile(t);
    }

    /// Change the thumbnail size, keeping the first visible photo in place.
    pub fn set_tile(&mut self, t: i32) {
        let t = (t / TILE_STEP * TILE_STEP).clamp(TILE_MIN, TILE_MAX);
        if t == self.tile {
            return;
        }
        let anchor = self.grid.hit(self.grid.x0 + 1, self.scroll as i32 + self.grid.header_h + 1).or_else(|| self.focus);
        self.tile = t;
        self.relayout();
        if let Some(i) = anchor {
            if let Some((_, y, _, _)) = self.grid.item_rect(i) {
                self.scroll_to = y - self.grid.header_h;
                self.clamp_scroll();
                self.scroll = self.scroll_to as f32;
            }
        }
        self.save_prefs();
    }

    fn toggle_fav(&mut self) {
        let paths = self.target_paths();
        let all = paths.iter().all(|p| self.lib.is_favorite(p));
        for p in &paths {
            self.lib.set_favorite(p, !all);
        }
        if self.source == Source::Favorites && self.viewer.is_none() {
            self.rebuild_view();
        }
    }

    fn trash_targets(&mut self) {
        let paths = self.target_paths();
        let home = self.lib.home.clone();
        let mut done = 0;
        for p in &paths {
            match library::move_to_trash(&home, p) {
                Ok(()) => {
                    done += 1;
                    self.lib.set_favorite(p, false);
                }
                Err(e) => {
                    self.fail("photos.err_trash", e);
                    break;
                }
            }
        }
        if done > 0 {
            // In the viewer, move on to the neighbour.
            let next = self.viewer.as_ref().map(|v| v.idx);
            self.viewer = None;
            self.reload();
            if let Some(i) = next {
                if !self.view.is_empty() {
                    self.open_viewer(i.min(self.view.len() - 1));
                }
            }
            self.toast(trf("photos.toast_trashed", &count_label(done)));
        }
    }

    fn restore_targets(&mut self) {
        let paths = self.target_paths();
        let home = self.lib.home.clone();
        let fallback = self.lib.pictures.clone();
        let mut done = 0;
        for p in &paths {
            match library::restore(&home, p, &fallback) {
                Ok(_) => done += 1,
                Err(e) => {
                    self.fail("photos.err_restore", e);
                    break;
                }
            }
        }
        self.viewer = None;
        self.reload();
        if done > 0 {
            self.toast(trf("photos.toast_restored", &count_label(done)));
        }
    }

    fn add_to_album(&mut self, k: usize) {
        let Some(album) = self.lib.albums.get(k) else { return };
        let (dir, name) = (album.path.clone(), album.name.clone());
        let pictures = self.lib.pictures.clone();
        let mut done = 0;
        for i in self.targets() {
            let p = self.photo(i).clone();
            // Photos already in the library move; read-only ones are copied.
            let r = if p.system || !model::is_within(&p.path, &pictures) { library::copy_into(&p.path, &dir) } else { library::move_into(&p.path, &dir) };
            match r {
                Ok(newp) => {
                    if newp != p.path && !p.system && model::is_within(&p.path, &pictures) {
                        self.lib.rename_favorite(&p.path, &newp);
                    }
                    if let Some(v) = self.viewer.as_mut() {
                        if v.path == p.path {
                            v.path = newp.clone();
                        }
                    }
                    done += 1;
                }
                Err(e) => {
                    self.fail("photos.err_add", e);
                    break;
                }
            }
        }
        self.reload();
        if done > 0 {
            self.toast(i18n::tr("photos.toast_added").replacen("{}", &count_label(done), 1).replacen("{}", &name, 1));
        }
    }

    fn remove_from_album(&mut self) {
        let pictures = self.lib.pictures.clone();
        let mut done = 0;
        for i in self.targets() {
            let p = self.photo(i).clone();
            match library::move_into(&p.path, &pictures) {
                Ok(newp) => {
                    self.lib.rename_favorite(&p.path, &newp);
                    done += 1;
                }
                Err(e) => {
                    self.fail("photos.err_add", e);
                    break;
                }
            }
        }
        self.viewer = None;
        self.reload();
        if done > 0 {
            self.toast(trf("photos.toast_removed", &count_label(done)));
        }
    }

    // ── Dialogs ──────────────────────────────────────────────────────────────

    fn ask(&mut self, p: Pending, title: &str, body: &str, primary: &str, destructive: bool) {
        let mut d = Dialog::new(title, body, &[primary, tr("common.cancel")]);
        d.destructive = destructive;
        d.open();
        self.confirm = d;
        self.pending = Some(p);
        self.popup = None;
    }

    fn ask_new_album(&mut self, paths: Vec<String>) {
        let mut d = Dialog::input(tr("photos.new_album_title"), tr("photos.new_album_body"), tr("photos.untitled_album"), &[tr("photos.create"), tr("common.cancel")]);
        d.open();
        self.confirm = d;
        self.pending = Some(Pending::NewAlbum(paths));
        self.popup = None;
    }

    pub fn ask_replace(&mut self) {
        let name = self.viewer.as_ref().map(|v| String::from(model::base_name(&v.path))).unwrap_or_default();
        self.ask(Pending::Replace, tr("photos.replace_title"), &trf("photos.replace_body", &name), tr("photos.replace"), true);
    }

    /// A confirmation dialog closed with button `i` (0 = the primary action).
    pub fn on_confirm(&mut self, i: usize) {
        let value = String::from(self.confirm.input_value());
        let Some(p) = self.pending.take() else { return };
        if i != 0 {
            return;
        }
        match p {
            Pending::DeleteForever(paths) => {
                let home = self.lib.home.clone();
                let mut done = 0;
                for p in &paths {
                    match library::delete_forever(&home, p) {
                        Ok(()) => done += 1,
                        Err(e) => {
                            self.fail("photos.err_delete", e);
                            break;
                        }
                    }
                }
                self.reload();
                if done > 0 {
                    self.toast(trf("photos.toast_deleted", &count_label(done)));
                }
            }
            Pending::EmptyTrash => {
                let home = self.lib.home.clone();
                let paths: Vec<String> = self.trash.iter().map(|p| p.path.clone()).collect();
                let mut done = 0;
                for p in &paths {
                    if library::delete_forever(&home, p).is_ok() {
                        done += 1;
                    }
                }
                self.reload();
                self.toast(trf("photos.toast_deleted", &count_label(done)));
            }
            Pending::Replace => self.save_rotation(true),
            Pending::NewAlbum(paths) => {
                let Some(name) = model::clean_album_name(&value) else {
                    self.toast(String::from(tr("photos.bad_album_name")));
                    return;
                };
                match library::make_album(&self.lib.pictures.clone(), &name) {
                    Ok(dir) => {
                        let pictures = self.lib.pictures.clone();
                        for p in &paths {
                            let system = !model::is_within(p, &pictures);
                            let r = if system { library::copy_into(p, &dir) } else { library::move_into(p, &dir) };
                            match r {
                                Ok(newp) => {
                                    if !system {
                                        self.lib.rename_favorite(p, &newp);
                                    }
                                }
                                Err(e) => {
                                    self.fail("photos.err_add", e);
                                    break;
                                }
                            }
                        }
                        self.reload();
                        self.set_source(Source::Album(dir));
                    }
                    Err(e) => self.fail("photos.err_album", e),
                }
            }
        }
    }

    // ── Rotation ─────────────────────────────────────────────────────────────

    pub fn revert_rotation(&mut self) {
        if let Some(v) = self.viewer.as_mut() {
            v.rot = 0;
            v.zoom = 1.0;
            v.pan = (0.0, 0.0);
            v.disp = None;
        }
    }

    /// Write the rotated photo: over the original (`replace`) or as a copy
    /// next to it. GIFs are saved as PNG copies.
    pub fn save_rotation(&mut self, replace: bool) {
        let Some(v) = self.viewer.as_mut() else { return };
        if v.rot == 0 || v.is_animated() {
            return;
        }
        let path = v.path.clone();
        // Make room: tiles and the display copy can be rebuilt.
        v.disp = None;
        self.thumbs.clear();
        let Some(img) = self.viewer.as_ref().and_then(|v| v.rotated_image()) else {
            self.toast(String::from(tr("photos.rotate_too_large")));
            return;
        };
        let ext = model::ext_of(&path);
        let (data, ext_out) = match ext.as_str() {
            "jpg" | "jpeg" => (image::jpeg::encode(&img, 90), ext.clone()),
            "bmp" => (image::bmp::encode(&img), ext.clone()),
            _ => (image::png::encode(&img), String::from("png")),
        };
        drop(img);
        let replace = replace && ext_out == ext;
        let dest = if replace {
            path.clone()
        } else {
            let dir = model::parent_dir(&path);
            let base = model::base_name(&path);
            let stem = match base.rfind('.') {
                Some(i) if i > 0 => &base[..i],
                _ => base,
            };
            let name = alloc::format!("{} {}.{}", stem, tr("photos.rotated_suffix"), ext_out).replace('/', "-");
            model::join(dir, &library::unique_name(dir, &name))
        };
        match library::write_all(&dest, &data) {
            Ok(()) => {
                self.toast(String::from(tr(if replace { "photos.toast_replaced" } else { "photos.toast_copy_saved" })));
                if let Some(v) = self.viewer.as_mut() {
                    let (idx, p) = (v.idx, v.path.clone());
                    v.reset(idx, &p);
                }
                self.reload();
            }
            Err(e) => self.fail("photos.err_save", e),
        }
    }

    // ── Import ───────────────────────────────────────────────────────────────

    fn open_import(&mut self) {
        let dir = self.import_dir.clone().or_else(FileDialog::last_dir).unwrap_or_else(|| self.lib.home.clone());
        let mut d = FileDialog::open(&dir, model::PHOTO_EXTS);
        d.set_title(tr("photos.import_title"));
        d.set_image_preview(true);
        self.dialog = Some(d);
        self.popup = None;
    }

    /// Where imports land: the album being shown, else `~/Pictures`.
    pub fn import_target(&self) -> String {
        match &self.source {
            Source::Album(p) => p.clone(),
            _ => self.lib.pictures.clone(),
        }
    }

    /// Copy picture files into `dir` (photos already in the library are
    /// moved there instead — dragging one onto an album files it).
    pub fn import_paths(&mut self, paths: &[String], dir: &str) {
        let pictures = self.lib.pictures.clone();
        let (mut done, mut skipped) = (0, 0);
        let mut last = None;
        for p in paths {
            if !model::is_photo_name(p) || library::is_dir(p) {
                skipped += 1;
                continue;
            }
            let r = if model::is_within(p, &pictures) {
                library::move_into(p, dir).map(|n| {
                    self.lib.rename_favorite(p, &n);
                    n
                })
            } else {
                library::copy_into(p, dir)
            };
            match r {
                Ok(n) => {
                    done += 1;
                    last = Some(n);
                }
                Err(e) => {
                    self.fail("photos.err_import", e);
                    return;
                }
            }
        }
        self.reload();
        if done > 0 {
            self.toast(trf("photos.toast_imported", &count_label(done)));
            if let Some(n) = last {
                if let Some(i) = (0..self.view.len()).find(|&i| self.photo(i).path == n) {
                    self.select_only(i);
                    self.reveal(i);
                }
            }
        } else if skipped > 0 {
            self.toast(String::from(tr("photos.not_images")));
        }
    }

    /// Apply a file-dialog outcome. True when a repaint is needed.
    pub fn apply_outcome(&mut self, out: Outcome) -> bool {
        match out {
            Outcome::Pending(r) => r,
            Outcome::Cancel => {
                self.dialog = None;
                true
            }
            Outcome::Accept(path) => {
                self.dialog = None;
                self.import_dir = Some(String::from(model::parent_dir(&path)));
                let dir = self.import_target();
                self.import_paths(&[path], &dir);
                true
            }
        }
    }

    pub fn modal(&self) -> bool {
        self.dialog.is_some() || self.confirm.is_open()
    }
}

/// "1 photo" / "3 photos" in the UI language.
pub fn count_label(n: usize) -> String {
    let num = i18n::fmt().int(n as i64);
    if n == 1 { String::from(tr("photos.count_one")) } else { trf("photos.count_many", &num) }
}

/// Short text for a negative errno.
pub fn errstr(e: i64) -> String {
    let k = match e {
        -1 | -13 => "photos.err.eacces",
        -2 => "photos.err.enoent",
        -17 => "photos.err.eexist",
        -28 => "photos.err.enospc",
        -30 => "photos.err.erofs",
        _ => return i18n::fmt().int(e),
    };
    String::from(tr(k))
}
