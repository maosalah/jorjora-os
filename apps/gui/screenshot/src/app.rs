//! Editor state and behaviour: the document (base image + annotation
//! objects + crop), the full-resolution composite and the scaled display
//! cache the view shows, tools and gestures, files / clipboard, and damage.
//!
//! Rendering model: `comp` = base (cropped) + every annotation except the one
//! being dragged / edited, at image resolution; `disp` = `comp` area-averaged
//! to the view size (absent at 100 %). An edit re-renders only the image rect
//! it touched; the gesture in progress is drawn live over `disp` at view
//! resolution, so dragging never re-flattens the image.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::filedialog::{self, FileDialog, Outcome};
use mikro_gui::i18n::{self, tr, trf};
use mikro_gui::image::{self, Image};
use mikro_gui::sys;
use mikro_gui::widget::{self, ClipFormat, Dialog, Widget};
use mikro_gui::wsproto as ws;

use crate::geom::{self, Map, Rect};
use crate::model::{self, Annot, Doc, History, Shape, Snap, Tool};
use crate::raster::{self, Target};
use crate::render::{self, Scratch};

pub const TOP_H: i32 = 48;
pub const BOT_H: i32 = 46;
/// Largest image kept at full size (bigger ones are scaled down on load).
const MAX_PX: u64 = 3840 * 2400;
const TOAST_MS: i64 = 2600;

/// Palette: red, orange, yellow, green, blue, purple, black, white.
pub const COLORS: [u32; 8] = [0xFF3B30, 0xFF9500, 0xFFCC00, 0x34C759, 0x0A84FF, 0xAF52DE, 0x000000, 0xFFFFFF];

pub const OPEN_EXTS: &[&str] = &["png", "jpg", "jpeg", "bmp", "gif"];
pub const SAVE_EXTS: &[&str] = &["png", "jpg", "jpeg", "bmp"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hit {
    Tool(Tool),
    Color(usize),
    Thick(usize),
    TextSize(usize),
    Open,
    Undo,
    Redo,
    Copy,
    Save,
    SaveAs,
    Fit,
    Actual,
    CropApply,
    CropCancel,
    EmptyOpen,
    EmptyPaste,
}

/// What to do once the unsaved-changes prompt resolves.
#[derive(Clone, PartialEq, Eq)]
pub enum After {
    Exit,
    Open,
    Paste,
}

#[derive(Clone, PartialEq, Eq)]
enum Drag {
    None,
    /// Drawing `draft`; `anchor` is where the press happened.
    Draw { anchor: (i32, i32) },
    /// Moving the lifted selection.
    Move { last: (i32, i32), moved: bool, before: Snap },
    Crop { anchor: (i32, i32) },
    Pan { start: (i32, i32), pan0: (i32, i32) },
}

/// A text annotation being typed.
pub struct TextEdit {
    pub x: i32,
    pub y: i32,
    pub text: String,
    /// Byte index of the caret.
    pub caret: usize,
    pub px: i32,
    pub color: u32,
    /// Measured box (image px).
    pub w: i32,
    pub h: i32,
    /// Where the edited annotation sat in the list (None = new).
    idx: Option<usize>,
    orig: Option<Annot>,
    before: Snap,
}

#[derive(Default)]
pub struct Damage {
    pub full: bool,
    /// Device rects.
    pub rects: Vec<Rect>,
}

pub struct App {
    // ── document ──
    pub base: Option<Image>,
    pub doc: Doc,
    pub comp: Vec<u32>,
    pub disp: Vec<u32>,
    disp_stale: bool,
    pub map: Map,
    pub pan: (i32, i32),
    pub zoom100: bool,
    pub hist: History,
    pub path: Option<String>,
    pub modified: bool,
    // ── tools ──
    pub tool: Tool,
    pub color: u32,
    pub thick: usize,
    pub tsize: usize,
    pub sel: Option<usize>,
    pub lifted: Option<usize>,
    pub draft: Option<Annot>,
    pub crop: Option<Rect>,
    pub text: Option<TextEdit>,
    drag: Drag,
    pub sc: Scratch,
    acc: Vec<u32>,
    // ── chrome ──
    pub ww: i32,
    pub wh: i32,
    pub u: i32,
    pub hits: Vec<(Rect, Hit)>,
    pub hover: Option<Hit>,
    pub tip_since: i64,
    pub tip_shown: bool,
    pub toast: Option<(String, i64)>,
    pub dialog: Option<FileDialog>,
    pub confirm: Box<Dialog>,
    after: Option<After>,
    pub want_exit: bool,
    pub dmg: Damage,
    pub layout_dirty: bool,
    /// Pointer (device px).
    pub mouse: (i32, i32),
    shift: bool,
    ctrl: bool,
    /// The clipboard holds an image (empty-state Paste button).
    pub clip_image: bool,
    /// Device bounds of the live overlays last drawn.
    overlay: Rect,
}

fn now_ms() -> i64 {
    sys::vdso_uptime_ms()
}

fn cstr(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

fn exists(path: &str) -> bool {
    let fd = sys::open(&cstr(path), sys::O_RDONLY, 0);
    if fd >= 0 {
        sys::close(fd);
        true
    } else {
        false
    }
}

pub fn base_name(p: &str) -> &str {
    match p.rfind('/') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

fn ext_of(p: &str) -> Option<String> {
    let b = base_name(p);
    match b.rfind('.') {
        Some(i) if i > 0 => Some(b[i + 1..].to_ascii_lowercase()),
        _ => None,
    }
}

fn dir_of(p: &str) -> String {
    match p.trim_end_matches('/').rfind('/') {
        Some(0) | None => String::from("/"),
        Some(i) => String::from(&p[..i]),
    }
}

/// `~/…` for paths in the home folder.
pub fn display_path(path: &str) -> String {
    let home = filedialog::home_dir();
    match path.strip_prefix(home.as_str()) {
        Some(rest) if rest.starts_with('/') => String::from("~") + rest,
        _ => String::from(path),
    }
}

fn pictures_dir() -> String {
    filedialog::home_dir() + "/Pictures"
}

/// Local `YYYY-MM-DD-HHMMSS`.
fn timestamp() -> String {
    let tz = mikro_gui::desktop_config::DesktopConfig::load().tz_offset_min as i64;
    let d = i18n::DateTime::from_unix(sys::gettime() + tz * 60);
    alloc::format!("{:04}-{:02}-{:02}-{:02}{:02}{:02}", d.year, d.month, d.day, d.hour, d.minute, d.second)
}

/// Opaque copy of `img` (translucent pixels flattened on white), scaled down
/// to the editor's limit.
fn normalize(mut img: Image) -> Image {
    let n = img.w as u64 * img.h as u64;
    if n > MAX_PX {
        // Scale both sides by sqrt(MAX_PX / n) (Q16 roots).
        let k = geom::isqrt(MAX_PX << 32);
        let a = geom::isqrt(n << 32);
        let nw = ((img.w as u64 * k / a) as u32).max(1);
        let nh = ((img.h as u64 * k / a) as u32).max(1);
        img = image::scale(&img, nw, nh);
    }
    for p in img.px.iter_mut() {
        let a = *p >> 24;
        if a != 255 {
            *p = raster::over(0xFFFF_FFFF, *p & 0xFF_FFFF, a);
        }
    }
    img
}

impl App {
    pub fn new(ww: i32, wh: i32, u: i32) -> App {
        App {
            base: None,
            doc: Doc::new(1, 1),
            comp: Vec::new(),
            disp: Vec::new(),
            disp_stale: true,
            map: Map::identity(1, 1),
            pan: (0, 0),
            zoom100: false,
            hist: History::new(200),
            path: None,
            modified: false,
            tool: Tool::Arrow,
            color: COLORS[0],
            thick: 1,
            tsize: 1,
            sel: None,
            lifted: None,
            draft: None,
            crop: None,
            text: None,
            drag: Drag::None,
            sc: Scratch::new(),
            acc: Vec::new(),
            ww,
            wh,
            u,
            hits: Vec::new(),
            hover: None,
            tip_since: i64::MAX / 2,
            tip_shown: false,
            toast: None,
            dialog: None,
            confirm: Dialog::new("", "", &[tr("common.ok")]),
            after: None,
            want_exit: false,
            dmg: Damage::default(),
            layout_dirty: true,
            mouse: (-1, -1),
            shift: false,
            ctrl: false,
            clip_image: false,
            overlay: Rect::EMPTY,
        }
    }

    // ── Damage ───────────────────────────────────────────────────────────────

    pub fn full(&mut self) {
        self.dmg.full = true;
    }
    pub fn damage(&mut self, r: Rect) {
        let r = r.intersect(Rect::new(0, 0, self.ww * self.u, self.wh * self.u));
        if !r.is_empty() {
            self.dmg.rects.push(r);
        }
    }
    /// Damage a logical rect.
    pub fn damage_l(&mut self, r: Rect) {
        let u = self.u;
        self.damage(Rect::new(r.x * u, r.y * u, r.w * u, r.h * u).inflate(2 * u));
    }
    fn damage_view(&mut self) {
        let v = self.view_rect();
        self.damage(v);
    }
    fn damage_hit(&mut self, h: Option<Hit>) {
        if let Some(h) = h {
            if let Some(r) = self.hit_rect(h) {
                self.damage_l(r);
            }
        }
    }
    /// The chrome changes shape (tool / options / enabled state): re-layout
    /// and repaint the bars.
    pub fn chrome_changed(&mut self) {
        self.layout_dirty = true;
        let (u, ww, wh) = (self.u, self.ww, self.wh);
        self.damage(Rect::new(0, 0, ww * u, TOP_H * u));
        self.damage(Rect::new(0, (wh - BOT_H) * u, ww * u, BOT_H * u));
    }

    // ── Geometry ─────────────────────────────────────────────────────────────

    /// The image viewport (device px).
    pub fn view_rect(&self) -> Rect {
        let u = self.u;
        Rect::new(0, TOP_H * u, self.ww * u, (self.wh - TOP_H - BOT_H).max(0) * u)
    }
    pub fn in_view(&self, dx: i32, dy: i32) -> bool {
        self.view_rect().contains(dx, dy)
    }
    pub fn hit_rect(&self, h: Hit) -> Option<Rect> {
        self.hits.iter().find(|(_, x)| *x == h).map(|(r, _)| *r)
    }
    pub fn hit_at(&self, lx: i32, ly: i32) -> Option<Hit> {
        self.hits.iter().find(|(r, _)| r.contains(lx, ly)).map(|(_, h)| *h)
    }
    /// Pick tolerance in image px (≈ 6 device px).
    fn tol(&self) -> i32 {
        self.map.img_len(6 * self.u)
    }
    fn img_pt(&self, dx: i32, dy: i32) -> (i32, i32) {
        self.map.to_image(dx, dy)
    }
    fn clamp_pt(&self, p: (i32, i32)) -> (i32, i32) {
        let (w, h) = self.doc.size();
        (p.0.clamp(0, (w - 1).max(0)), p.1.clamp(0, (h - 1).max(0)))
    }

    pub fn enabled(&self, h: Hit) -> bool {
        let img = self.base.is_some();
        match h {
            Hit::Undo => img && (self.hist.can_undo() || self.text.is_some()),
            Hit::Redo => img && self.hist.can_redo(),
            Hit::Open | Hit::EmptyOpen | Hit::EmptyPaste => true,
            Hit::CropApply => self.crop.map_or(false, |r| r.w >= 2 && r.h >= 2),
            _ => img,
        }
    }

    // ── Loading ──────────────────────────────────────────────────────────────

    /// Make `img` the document.
    pub fn load_image(&mut self, img: Image, path: Option<String>) {
        let img = normalize(img);
        let (w, h) = (img.w as i32, img.h as i32);
        self.drag = Drag::None;
        self.draft = None;
        self.text = None;
        self.crop = None;
        self.sel = None;
        self.lifted = None;
        self.doc = Doc::new(w, h);
        self.hist.clear();
        self.base = Some(img);
        self.path = path;
        self.modified = false;
        self.zoom100 = false;
        self.pan = (0, 0);
        self.comp = Vec::new();
        self.rebuild_all();
        self.layout_dirty = true;
        self.full();
    }

    /// Open an image file. False (with a toast) if it can't be read.
    pub fn open_path(&mut self, p: &str) -> bool {
        let img = sys::read_file_all(&cstr(p)).and_then(|b| image::decode(&b).ok());
        match img {
            Some(img) if img.w > 0 && img.h > 0 => {
                self.load_image(img, Some(String::from(p)));
                true
            }
            _ => {
                self.show_toast(trf("shot.open_failed", base_name(p)));
                false
            }
        }
    }

    /// Load the clipboard's image. False if there is none.
    pub fn paste_clip(&mut self) -> bool {
        match widget::clip_read_image() {
            Some(img) if img.w > 0 && img.h > 0 => {
                self.load_image(img, None);
                true
            }
            _ => {
                self.show_toast(String::from(tr("shot.no_clip_image")));
                false
            }
        }
    }

    pub fn refresh_clip(&mut self) {
        let has = matches!(widget::clip_format(), ClipFormat::Image { .. });
        if has != self.clip_image {
            self.clip_image = has;
            if self.base.is_none() {
                self.layout_dirty = true;
                self.full();
            }
        }
    }

    // ── Composite / display ──────────────────────────────────────────────────

    /// Re-render the whole composite (new image, crop, undo of a crop).
    fn rebuild_all(&mut self) {
        let (w, h) = self.doc.size();
        let n = (w.max(0) * h.max(0)) as usize;
        if self.comp.len() != n {
            self.comp = Vec::new();
            self.comp.resize(n, 0);
        }
        self.disp_stale = true;
        self.rebuild(Rect::new(0, 0, w, h));
        self.relayout_view();
    }

    /// Re-render image rect `r` of the composite (grown to whole pixelate
    /// regions), refresh the display there and damage it.
    fn rebuild(&mut self, r: Rect) {
        let Some(base) = self.base.as_ref() else { return };
        let img = self.doc.image_rect();
        let mut r = r.intersect(img);
        if r.is_empty() {
            return;
        }
        // A pixelation depends on everything under its whole rect.
        loop {
            let mut grown = r;
            for (i, a) in self.doc.annots.iter().enumerate() {
                if Some(i) == self.lifted {
                    continue;
                }
                if let Shape::Blur(b) = a.shape {
                    let b = b.intersect(img);
                    if b.intersects(grown) && !grown.contains_rect(b) {
                        grown = grown.union(b);
                    }
                }
            }
            if grown == r {
                break;
            }
            r = grown;
        }
        let (cw, ch) = self.doc.size();
        let bw = base.w as i32;
        let crop = self.doc.crop;
        for y in r.y..r.y1() {
            let s = ((crop.y + y) * bw + crop.x + r.x) as usize;
            let d = (y * cw + r.x) as usize;
            self.comp[d..d + r.w as usize].copy_from_slice(&base.px[s..s + r.w as usize]);
        }
        let m = Map::identity(cw, ch);
        {
            let mut t = Target::new(&mut self.comp, cw, ch, 0, 0, r);
            for (i, a) in self.doc.annots.iter().enumerate() {
                if Some(i) == self.lifted {
                    continue;
                }
                if a.bbox().intersects(r) {
                    render::draw(&mut t, a, &m, &mut self.sc);
                }
            }
        }
        self.update_disp(r);
    }

    /// Draw a new topmost annotation straight onto the composite.
    fn add_top(&mut self, a: Annot) {
        let (cw, ch) = self.doc.size();
        let r = a.bbox().intersect(self.doc.image_rect());
        if !r.is_empty() && self.lifted.is_none() {
            let m = Map::identity(cw, ch);
            let mut t = Target::new(&mut self.comp, cw, ch, 0, 0, r);
            render::draw(&mut t, &a, &m, &mut self.sc);
        }
        let bb = a.bbox();
        self.doc.annots.push(a);
        if self.lifted.is_some() {
            self.rebuild(bb);
        } else {
            self.update_disp(r);
        }
    }

    fn update_disp(&mut self, r: Rect) {
        if self.base.is_none() || r.is_empty() {
            return;
        }
        let m = self.map;
        if self.disp_stale || (m.iw, m.ih) != self.doc.size() {
            // A new size: `relayout_view` rebuilds and repaints everything.
            return;
        }
        if !m.is_unit() && self.disp.len() == (m.dw * m.dh) as usize {
            let dr = m.disp_rect(r).inflate(1);
            raster::downscale(&self.comp, m.iw, m.ih, &mut self.disp, m.dw, m.dh, dr, &mut self.acc);
        }
        self.damage(m.dev_rect(r).inflate(2));
    }

    /// Place the image in the view (fit / 100 %, pan) and rebuild the display
    /// cache if its size changed.
    pub fn relayout_view(&mut self) {
        if self.base.is_none() {
            self.full();
            return;
        }
        let vr = self.view_rect();
        let (iw, ih) = self.doc.size();
        let (m, pan) = geom::place(vr, iw, ih, self.zoom100, 12 * self.u, self.pan);
        self.pan = pan;
        let resized = (m.dw, m.dh, m.iw, m.ih) != (self.map.dw, self.map.dh, self.map.iw, self.map.ih);
        self.map = m;
        if m.is_unit() {
            self.disp = Vec::new();
        } else if resized || self.disp_stale || self.disp.len() != (m.dw * m.dh) as usize {
            self.disp = Vec::new();
            self.disp.resize((m.dw * m.dh) as usize, 0);
            raster::downscale(&self.comp, iw, ih, &mut self.disp, m.dw, m.dh, Rect::new(0, 0, m.dw, m.dh), &mut self.acc);
        }
        self.disp_stale = false;
        self.overlay = Rect::EMPTY;
        self.damage_view();
    }

    /// Window resized / scale changed.
    pub fn relayout(&mut self, ww: i32, wh: i32, u: i32) {
        self.ww = ww;
        self.wh = wh;
        self.u = u;
        self.layout_dirty = true;
        self.relayout_view();
        self.full();
    }

    // ── Live overlays ────────────────────────────────────────────────────────

    /// Device bounds of everything drawn live over the display.
    fn overlay_rect(&self) -> Rect {
        let m = &self.map;
        let mut r = Rect::EMPTY;
        let pad = 3 * self.u;
        if let Some(a) = &self.draft {
            r = r.union(m.dev_rect(a.bbox()).inflate(pad));
        }
        if let Some(i) = self.lifted.filter(|&i| i < self.doc.annots.len()) {
            r = r.union(m.dev_rect(self.doc.annots[i].bbox()).inflate(pad));
        }
        if let Some(i) = self.sel.filter(|&i| i < self.doc.annots.len()) {
            r = r.union(m.dev_rect(self.doc.annots[i].bbox()).inflate(pad + 6 * self.u));
        }
        if let Some(t) = &self.text {
            r = r.union(m.dev_rect(Rect::new(t.x, t.y, t.w.max(t.px), t.h)).inflate(pad + 4 * self.u));
        }
        if let Some(c) = self.crop {
            r = r.union(m.dev_rect(c).inflate(pad + 6 * self.u));
        }
        r.intersect(self.view_rect())
    }

    /// Damage what changed in the live overlays.
    fn refresh_overlay(&mut self) {
        let new = self.overlay_rect();
        let old = core::mem::replace(&mut self.overlay, new);
        self.damage(old);
        self.damage(new);
    }

    // ── Editing primitives ───────────────────────────────────────────────────

    fn set_modified(&mut self) {
        if !self.modified {
            self.modified = true;
        }
        self.chrome_changed();
    }

    /// Re-render the image region where the annotation lists differ.
    fn rebuild_diff(&mut self, old: &[Annot]) {
        let new = &self.doc.annots;
        let mut r = Rect::EMPTY;
        for i in 0..old.len().max(new.len()) {
            match (old.get(i), new.get(i)) {
                (Some(a), Some(b)) if a == b => {}
                (a, b) => {
                    if let Some(a) = a {
                        r = r.union(a.bbox());
                    }
                    if let Some(b) = b {
                        r = r.union(b.bbox());
                    }
                }
            }
        }
        self.rebuild(r);
    }

    fn restore(&mut self, s: Snap) {
        let crop_changed = s.crop != self.doc.crop;
        let old = core::mem::take(&mut self.doc.annots);
        self.doc.restore(s);
        self.sel = None;
        self.lifted = None;
        self.crop = None;
        if crop_changed {
            self.pan = (0, 0);
            self.rebuild_all();
        } else {
            self.rebuild_diff(&old);
        }
        self.set_modified();
        self.refresh_overlay();
    }

    pub fn undo(&mut self) {
        if self.text.is_some() {
            self.commit_text();
        }
        self.cancel_drag();
        let cur = self.doc.snapshot();
        if let Some(s) = self.hist.undo(cur) {
            self.restore(s);
        }
    }

    pub fn redo(&mut self) {
        self.commit_text();
        self.cancel_drag();
        let cur = self.doc.snapshot();
        if let Some(s) = self.hist.redo(cur) {
            self.restore(s);
        }
    }

    /// Change annotation `i` (recording undo) and re-render where it was / is.
    fn edit_annot(&mut self, i: usize, f: impl FnOnce(&mut Annot, &mut Scratch)) {
        if i >= self.doc.annots.len() {
            return;
        }
        let before = self.doc.snapshot();
        let old = self.doc.annots[i].bbox();
        f(&mut self.doc.annots[i], &mut self.sc);
        if self.doc.annots[i] == before.annots[i] {
            return;
        }
        let new = self.doc.annots[i].bbox();
        self.hist.push(before);
        self.rebuild(old.union(new));
        self.set_modified();
        self.refresh_overlay();
    }

    pub fn delete_selected(&mut self) {
        let Some(i) = self.sel.filter(|&i| i < self.doc.annots.len()) else { return };
        let before = self.doc.snapshot();
        self.sel = None;
        self.lifted = None;
        let a = self.doc.annots.remove(i);
        self.hist.push(before);
        self.rebuild(a.bbox());
        self.set_modified();
        self.refresh_overlay();
    }

    fn nudge(&mut self, dx: i32, dy: i32) {
        if let Some(i) = self.sel {
            self.edit_annot(i, |a, _| a.offset(dx, dy));
        }
    }

    pub fn set_color(&mut self, c: u32) {
        self.color = c;
        if let Some(t) = self.text.as_mut() {
            t.color = c;
            self.refresh_overlay();
        } else if let Some(i) = self.sel {
            self.edit_annot(i, |a, _| {
                if !matches!(a.shape, Shape::Blur(_)) {
                    a.color = c;
                }
            });
        }
        self.chrome_changed();
    }

    pub fn set_thick(&mut self, k: usize) {
        self.thick = k.min(2);
        if let Some(i) = self.sel {
            let t = model::THICK[self.thick];
            self.edit_annot(i, |a, _| a.thick = t);
        }
        self.chrome_changed();
    }

    pub fn set_tsize(&mut self, k: usize) {
        self.tsize = k.min(2);
        let px = model::TEXT_PX[self.tsize];
        if let Some(t) = self.text.as_mut() {
            t.px = px;
            self.measure_text();
            self.refresh_overlay();
        } else if let Some(i) = self.sel {
            self.edit_annot(i, |a, sc| {
                if let Shape::Text { w, h, text, px: p, .. } = &mut a.shape {
                    *p = px;
                    let (nw, nh) = sc.tr.box_size(text, px);
                    *w = nw;
                    *h = nh;
                }
            });
        }
        self.chrome_changed();
    }

    pub fn set_tool(&mut self, t: Tool) {
        self.commit_text();
        self.cancel_drag();
        if t != Tool::Crop && self.crop.is_some() {
            self.crop = None;
            self.damage_view();
        }
        if t != Tool::Select {
            self.sel = None;
        }
        self.tool = t;
        self.chrome_changed();
        self.refresh_overlay();
    }

    // ── Crop ─────────────────────────────────────────────────────────────────

    pub fn apply_crop(&mut self) {
        let Some(r) = self.crop.take() else { return };
        let before = self.doc.snapshot();
        if self.doc.apply_crop(r) {
            self.hist.push(before);
            self.sel = None;
            self.pan = (0, 0);
            self.rebuild_all();
            self.set_modified();
            self.show_toast(String::from(tr("shot.cropped")));
        }
        self.overlay = Rect::EMPTY;
        self.damage_view();
        self.chrome_changed();
    }

    pub fn cancel_crop(&mut self) {
        if self.crop.take().is_some() {
            self.damage_view();
            self.chrome_changed();
        }
    }

    // ── Text ─────────────────────────────────────────────────────────────────

    fn measure_text(&mut self) {
        if let Some(t) = self.text.as_mut() {
            let (w, h) = self.sc.tr.box_size(&t.text, t.px);
            t.w = w;
            t.h = h;
        }
    }

    fn begin_text(&mut self, p: (i32, i32)) {
        let px = model::TEXT_PX[self.tsize];
        let y = p.1 - render::line_h(px) / 2;
        let x = p.0 - render::text_pad(px);
        self.text = Some(TextEdit {
            x,
            y,
            text: String::new(),
            caret: 0,
            px,
            color: self.color,
            w: 0,
            h: 0,
            idx: None,
            orig: None,
            before: self.doc.snapshot(),
        });
        self.measure_text();
        self.refresh_overlay();
    }

    /// Re-open text annotation `i` for editing.
    fn edit_text(&mut self, i: usize) {
        let before = self.doc.snapshot();
        let a = self.doc.annots.remove(i);
        self.sel = None;
        self.rebuild(a.bbox());
        if let Shape::Text { x, y, w, h, text, px } = &a.shape {
            let caret = text.len();
            self.text = Some(TextEdit {
                x: *x,
                y: *y,
                text: text.clone(),
                caret,
                px: *px,
                color: a.color,
                w: *w,
                h: *h,
                idx: Some(i),
                orig: Some(a.clone()),
                before,
            });
            if let Some(k) = model::TEXT_PX.iter().position(|&v| v == *px) {
                self.tsize = k;
            }
            self.color = a.color;
            self.chrome_changed();
        }
        self.refresh_overlay();
    }

    /// Finish the text being typed (an empty one is dropped).
    pub fn commit_text(&mut self) {
        let Some(t) = self.text.take() else { return };
        let annot = if t.text.is_empty() {
            None
        } else {
            Some(Annot::new(Shape::Text { x: t.x, y: t.y, w: t.w, h: t.h, text: t.text.clone(), px: t.px }, t.color, model::THICK[self.thick]))
        };
        let changed = match (&annot, &t.orig) {
            (Some(a), Some(o)) => a != o,
            (None, None) => false,
            _ => true,
        };
        if let Some(a) = annot {
            let bb = a.bbox();
            let i = t.idx.unwrap_or(self.doc.annots.len()).min(self.doc.annots.len());
            if i == self.doc.annots.len() {
                self.add_top(a);
            } else {
                self.doc.annots.insert(i, a);
                self.rebuild(bb);
            }
        }
        if changed {
            self.hist.push(t.before);
            self.set_modified();
        }
        self.refresh_overlay();
        self.chrome_changed();
    }

    fn text_key(&mut self, ev: &sys::KeyEvent) {
        use mikro_gui::sys as k;
        let Some(t) = self.text.as_mut() else { return };
        let prev = |s: &str, i: usize| s[..i].char_indices().last().map_or(0, |(j, _)| j);
        let next = |s: &str, i: usize| s[i..].chars().next().map_or(i, |c| i + c.len_utf8());
        match ev.code {
            k::KEY_ENTER | k::KEY_ESC => {
                self.commit_text();
                return;
            }
            k::KEY_BACKSPACE => {
                if t.caret > 0 {
                    let p = prev(&t.text, t.caret);
                    t.text.replace_range(p..t.caret, "");
                    t.caret = p;
                }
            }
            k::KEY_DELETE => {
                if t.caret < t.text.len() {
                    let n = next(&t.text, t.caret);
                    t.text.replace_range(t.caret..n, "");
                }
            }
            k::KEY_LEFT => t.caret = prev(&t.text, t.caret),
            k::KEY_RIGHT => t.caret = next(&t.text, t.caret),
            k::KEY_HOME | k::KEY_UP => t.caret = 0,
            k::KEY_END | k::KEY_DOWN => t.caret = t.text.len(),
            _ => {
                let c = char::from_u32(ev.ch).filter(|c| !c.is_control());
                if c.is_none() || ev.mods & (k::KMOD_CTRL | k::KMOD_ALT) != 0 {
                    return;
                }
                let s = match core::str::from_utf8(ev.text()) {
                    Ok(s) if !s.is_empty() && !s.chars().any(|c| c.is_control()) => String::from(s),
                    _ => {
                        let mut s = String::new();
                        if let Some(c) = c {
                            s.push(c);
                        }
                        s
                    }
                };
                if t.text.len() + s.len() <= 500 {
                    t.text.insert_str(t.caret, &s);
                    t.caret += s.len();
                }
            }
        }
        self.measure_text();
        self.refresh_overlay();
    }

    /// Caret byte index nearest to image x inside the text being edited.
    fn caret_at(&mut self, ix: i32) -> usize {
        let Some(t) = self.text.as_ref() else { return 0 };
        let (text, px, x0) = (t.text.clone(), t.px, t.x + render::text_pad(t.px));
        let mut best = (i32::MAX, 0usize);
        let mut idx: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
        idx.push(text.len());
        for i in idx {
            let w = self.sc.tr.measure(&text[..i], px);
            let d = (x0 + w - ix).abs();
            if d < best.0 {
                best = (d, i);
            }
        }
        best.1
    }

    /// Caret x offset (image px, from the box's left) for the text being edited.
    pub fn caret_x(&mut self) -> i32 {
        let Some(t) = self.text.as_ref() else { return 0 };
        let (s, px) = (String::from(&t.text[..t.caret]), t.px);
        render::text_pad(px) + self.sc.tr.measure(&s, px)
    }

    // ── Gestures ─────────────────────────────────────────────────────────────

    fn cancel_drag(&mut self) {
        match core::mem::replace(&mut self.drag, Drag::None) {
            Drag::Draw { .. } => {
                self.draft = None;
            }
            Drag::Move { moved, before, .. } => {
                if moved {
                    let old = core::mem::take(&mut self.doc.annots);
                    self.doc.annots = before.annots;
                    self.lifted = None;
                    self.rebuild_diff(&old);
                } else {
                    self.unlift();
                }
            }
            Drag::Crop { .. } => {
                self.crop = None;
                self.damage_view();
            }
            Drag::Pan { .. } | Drag::None => {}
        }
        self.unlift();
        self.refresh_overlay();
    }

    fn lift(&mut self, i: usize) {
        self.lifted = Some(i);
        let bb = self.doc.annots[i].bbox();
        self.rebuild(bb);
    }

    fn unlift(&mut self) {
        if let Some(i) = self.lifted.take() {
            if i < self.doc.annots.len() {
                let bb = self.doc.annots[i].bbox();
                self.rebuild(bb);
            }
        }
    }

    fn view_press(&mut self, dx: i32, dy: i32) {
        if self.base.is_none() {
            return;
        }
        let raw = self.img_pt(dx, dy);
        let p = self.clamp_pt(raw);
        if let Some(t) = self.text.as_ref() {
            if Rect::new(t.x, t.y, t.w.max(t.px), t.h).inflate(self.tol()).contains(raw.0, raw.1) {
                let c = self.caret_at(raw.0);
                if let Some(t) = self.text.as_mut() {
                    t.caret = c;
                }
                self.refresh_overlay();
                return;
            }
            self.commit_text();
            if self.tool == Tool::Text {
                // A click away just finishes the text.
                return;
            }
        }
        let tol = self.tol();
        let (color, thick) = (self.color, model::THICK[self.thick]);
        if self.tool != Tool::Select && self.sel.is_some() {
            self.sel = None;
        }
        match self.tool {
            Tool::Select => {
                let old = self.sel;
                self.sel = self.doc.hit_top(raw.0, raw.1, tol, None);
                if self.sel != old {
                    self.chrome_changed();
                }
                if let Some(i) = self.sel {
                    let before = self.doc.snapshot();
                    self.drag = Drag::Move { last: raw, moved: false, before };
                    self.lift(i);
                }
            }
            Tool::Arrow => {
                self.draft = Some(Annot::new(Shape::Arrow { a: p, b: p }, color, thick));
                self.drag = Drag::Draw { anchor: p };
            }
            Tool::Line => {
                self.draft = Some(Annot::new(Shape::Line { a: p, b: p }, color, thick));
                self.drag = Drag::Draw { anchor: p };
            }
            Tool::Rect => {
                self.draft = Some(Annot::new(Shape::Rect(Rect::new(p.0, p.1, 0, 0)), color, thick));
                self.drag = Drag::Draw { anchor: p };
            }
            Tool::Ellipse => {
                self.draft = Some(Annot::new(Shape::Ellipse(Rect::new(p.0, p.1, 0, 0)), color, thick));
                self.drag = Drag::Draw { anchor: p };
            }
            Tool::Blur => {
                self.draft = Some(Annot::new(Shape::Blur(Rect::new(p.0, p.1, 0, 0)), color, thick));
                self.drag = Drag::Draw { anchor: p };
            }
            Tool::Pen => {
                self.draft = Some(Annot::new(Shape::Pen(alloc::vec![p]), color, thick));
                self.drag = Drag::Draw { anchor: p };
            }
            Tool::Highlight => {
                self.draft = Some(Annot::new(Shape::Highlight(alloc::vec![p]), color, thick));
                self.drag = Drag::Draw { anchor: p };
            }
            Tool::Text => {
                let hit = self.doc.hit_top(raw.0, raw.1, tol, None).filter(|&i| matches!(self.doc.annots[i].shape, Shape::Text { .. }));
                match hit {
                    Some(i) => self.edit_text(i),
                    None => self.begin_text(p),
                }
            }
            Tool::Step => {
                let n = self.doc.next_step();
                let before = self.doc.snapshot();
                self.add_top(Annot::new(Shape::Step { x: p.0, y: p.1, n }, color, thick));
                self.hist.push(before);
                self.set_modified();
            }
            Tool::Crop => {
                self.crop = Some(Rect::new(p.0, p.1, 0, 0));
                self.drag = Drag::Crop { anchor: p };
                self.damage_view();
                self.chrome_changed();
            }
        }
        self.refresh_overlay();
    }

    fn drag_move(&mut self, dx: i32, dy: i32) {
        let raw = self.img_pt(dx, dy);
        let p = self.clamp_pt(raw);
        let shift = self.shift;
        match self.drag.clone() {
            Drag::None => return,
            Drag::Draw { anchor } => {
                let Some(a) = self.draft.as_mut() else { return };
                match &mut a.shape {
                    Shape::Arrow { b, .. } | Shape::Line { b, .. } => {
                        *b = if shift { snap45(anchor, p) } else { p };
                    }
                    Shape::Rect(r) | Shape::Ellipse(r) | Shape::Blur(r) => {
                        let mut q = p;
                        if shift {
                            let d = (q.0 - anchor.0).abs().max((q.1 - anchor.1).abs());
                            q = (anchor.0 + d * (q.0 - anchor.0).signum(), anchor.1 + d * (q.1 - anchor.1).signum());
                        }
                        // Both end pixels are inside.
                        *r = Rect::from_edges(anchor.0.min(q.0), anchor.1.min(q.1), anchor.0.max(q.0) + 1, anchor.1.max(q.1) + 1);
                    }
                    Shape::Pen(pts) | Shape::Highlight(pts) => {
                        if !model::push_point(pts, p) {
                            return;
                        }
                    }
                    _ => {}
                }
            }
            Drag::Move { last, before, .. } => {
                let (ddx, ddy) = (raw.0 - last.0, raw.1 - last.1);
                if ddx == 0 && ddy == 0 {
                    return;
                }
                if let Some(i) = self.lifted {
                    self.doc.annots[i].offset(ddx, ddy);
                }
                self.drag = Drag::Move { last: raw, moved: true, before };
            }
            Drag::Crop { anchor } => {
                let (w, h) = self.doc.size();
                let q = (raw.0.clamp(0, w), raw.1.clamp(0, h));
                self.crop = Some(Rect::from_corners(anchor, q));
            }
            Drag::Pan { start, pan0 } => {
                self.pan = (pan0.0 - (dx - start.0), pan0.1 - (dy - start.1));
                self.relayout_view();
                return;
            }
        }
        self.refresh_overlay();
    }

    fn drag_end(&mut self) {
        match core::mem::replace(&mut self.drag, Drag::None) {
            Drag::Draw { .. } => {
                if let Some(a) = self.draft.take() {
                    if !a.degenerate() {
                        let before = self.doc.snapshot();
                        self.add_top(a);
                        self.hist.push(before);
                        self.set_modified();
                    }
                }
            }
            Drag::Move { moved, before, .. } => {
                self.unlift();
                if moved {
                    self.hist.push(before);
                    self.set_modified();
                }
            }
            Drag::Crop { .. } => {
                if self.crop.map_or(true, |r| r.w < 2 || r.h < 2) {
                    self.crop = None;
                    self.damage_view();
                }
                self.chrome_changed();
            }
            Drag::Pan { .. } | Drag::None => {}
        }
        self.refresh_overlay();
    }

    // ── Mouse / keyboard ─────────────────────────────────────────────────────

    pub fn on_mouse(&mut self, kind: u8, dx: i32, dy: i32, buttons: u8) {
        let u = self.u;
        let (lx, ly) = (dx / u, dy / u);
        self.mouse = (dx, dy);
        if self.confirm.is_open() {
            let ev = widget::EventCtx::from_ws_mouse(kind, lx, ly, buttons);
            match self.confirm.on_event(&ev) {
                widget::WidgetEvent::Selected(i) => {
                    self.confirm.close();
                    self.on_confirm(i);
                    self.full();
                }
                widget::WidgetEvent::None => {}
                _ => self.full(),
            }
            return;
        }
        if self.dialog.is_some() {
            let (ww, wh, shift) = (self.ww, self.wh, self.shift);
            if let Some(o) = self.dialog.as_mut().map(|d| d.on_mouse_mods(kind, lx, ly, ww, wh, shift)) {
                self.apply_outcome(o);
            }
            return;
        }
        match kind {
            ws::MOUSE_MOVE => {
                if !matches!(self.drag, Drag::None) {
                    // (Middle drags arrive as button-less moves; they end on
                    // MOUSE_AUX_RELEASE.)
                    if buttons & ws::MOUSE_LEFT == 0 && !matches!(self.drag, Drag::Pan { .. }) {
                        // The release happened outside the window.
                        self.drag_end();
                    } else {
                        self.drag_move(dx, dy);
                    }
                    return;
                }
                let h = self.hit_at(lx, ly);
                if h != self.hover {
                    let old = self.hover;
                    self.hover = h;
                    self.damage_hit(old);
                    self.damage_hit(h);
                    self.tip_since = now_ms();
                    self.tip_shown = false;
                }
            }
            ws::MOUSE_PRESS => {
                self.tip_since = i64::MAX / 2;
                self.tip_shown = false;
                if let Some(h) = self.hit_at(lx, ly) {
                    if self.enabled(h) {
                        self.activate(h);
                    }
                } else if self.in_view(dx, dy) {
                    self.view_press(dx, dy);
                }
            }
            ws::MOUSE_RELEASE => self.drag_end(),
            ws::MOUSE_AUX_PRESS => {
                if buttons & ws::MOUSE_MIDDLE != 0 && self.zoom100 && matches!(self.drag, Drag::None) && self.in_view(dx, dy) {
                    self.drag = Drag::Pan { start: (dx, dy), pan0: self.pan };
                }
            }
            ws::MOUSE_AUX_RELEASE => {
                if matches!(self.drag, Drag::Pan { .. }) {
                    self.drag = Drag::None;
                }
            }
            _ => {}
        }
    }

    pub fn on_wheel(&mut self, dx: i32, dy: i32, delta: i32) {
        if let Some(d) = self.dialog.as_mut() {
            if d.on_scroll(delta as i16) {
                self.full();
            }
            return;
        }
        if self.confirm.is_open() || !self.zoom100 || !self.in_view(dx, dy) {
            return;
        }
        let step = 60 * self.u * delta.signum();
        if self.shift {
            self.pan.0 -= step;
        } else {
            self.pan.1 -= step;
        }
        self.relayout_view();
    }

    pub fn activate(&mut self, h: Hit) {
        match h {
            Hit::Tool(t) => self.set_tool(t),
            Hit::Color(i) => self.set_color(COLORS[i.min(COLORS.len() - 1)]),
            Hit::Thick(i) => self.set_thick(i),
            Hit::TextSize(i) => self.set_tsize(i),
            Hit::Open | Hit::EmptyOpen => self.guard(After::Open),
            Hit::EmptyPaste => self.guard(After::Paste),
            Hit::Undo => self.undo(),
            Hit::Redo => self.redo(),
            Hit::Copy => self.copy(),
            Hit::Save => {
                self.save();
            }
            Hit::SaveAs => self.save_as(),
            Hit::Fit => self.set_zoom(false),
            Hit::Actual => self.set_zoom(true),
            Hit::CropApply => self.apply_crop(),
            Hit::CropCancel => self.cancel_crop(),
        }
    }

    pub fn set_zoom(&mut self, unit: bool) {
        if self.zoom100 != unit {
            self.zoom100 = unit;
            self.pan = (0, 0);
            if unit {
                // Start centred.
                let v = self.view_rect();
                let (w, h) = self.doc.size();
                self.pan = ((w - v.w) / 2, (h - v.h) / 2);
            }
            self.relayout_view();
            self.chrome_changed();
        }
    }

    pub fn on_key(&mut self, ev: &sys::KeyEvent) {
        use mikro_gui::sys as k;
        self.ctrl = ev.mods & k::KMOD_CTRL != 0;
        self.shift = ev.mods & k::KMOD_SHIFT != 0;
        if !ev.down() {
            return;
        }
        self.tip_shown = false;
        self.tip_since = i64::MAX / 2;
        if self.dialog.is_some() {
            if let Some(o) = self.dialog.as_mut().map(|d| d.key_event(ev)) {
                self.apply_outcome(o);
            }
            return;
        }
        if self.confirm.is_open() {
            self.confirm.key_event(ev);
            if let Some(i) = self.confirm.take_choice() {
                self.confirm.close();
                self.on_confirm(i);
            }
            self.full();
            return;
        }
        if matches!(ev.code, k::KEY_SHIFT | k::KEY_CTRL | k::KEY_ALT | k::KEY_SUPER | k::KEY_ALTGR) {
            return;
        }
        if self.ctrl {
            self.ctrl_key(ev);
            return;
        }
        if self.text.is_some() {
            self.text_key(ev);
            return;
        }
        match ev.code {
            k::KEY_ESC => {
                if !matches!(self.drag, Drag::None) {
                    self.cancel_drag();
                } else if self.crop.is_some() {
                    self.cancel_crop();
                } else if self.sel.is_some() {
                    self.sel = None;
                    self.refresh_overlay();
                    self.chrome_changed();
                }
            }
            k::KEY_ENTER => {
                if self.crop.is_some() && matches!(self.drag, Drag::None) {
                    self.apply_crop();
                }
            }
            k::KEY_DELETE | k::KEY_BACKSPACE => {
                if matches!(self.drag, Drag::None) {
                    self.delete_selected();
                }
            }
            k::KEY_LEFT | k::KEY_RIGHT | k::KEY_UP | k::KEY_DOWN => {
                if matches!(self.drag, Drag::None) && self.sel.is_some() {
                    let d = if self.shift { 10 } else { 1 };
                    let (mx, my) = match ev.code {
                        k::KEY_LEFT => (-d, 0),
                        k::KEY_RIGHT => (d, 0),
                        k::KEY_UP => (0, -d),
                        _ => (0, d),
                    };
                    self.nudge(mx, my);
                }
            }
            _ => {
                if self.base.is_none() || !matches!(self.drag, Drag::None) {
                    return;
                }
                // The typed letter when it is Latin, else the key's QWERTY position.
                let ch = char::from_u32(ev.ch).filter(|c| c.is_ascii_alphanumeric());
                let letter = ch.or_else(|| {
                    if (k::KEY_A..k::KEY_A + 26).contains(&ev.code) {
                        Some((b'a' + (ev.code - k::KEY_A)) as char)
                    } else {
                        None
                    }
                });
                match letter {
                    Some('1') => self.set_thick(0),
                    Some('2') => self.set_thick(1),
                    Some('3') => self.set_thick(2),
                    Some(c) => {
                        if let Some(t) = Tool::from_key(c) {
                            self.set_tool(t);
                        }
                    }
                    None => {}
                }
            }
        }
    }

    fn ctrl_key(&mut self, ev: &sys::KeyEvent) {
        use mikro_gui::sys as k;
        let code = ev.code;
        let letter = if (k::KEY_A..k::KEY_A + 26).contains(&code) { Some((b'a' + (code - k::KEY_A)) as char) } else { None };
        // Ctrl+V while typing pastes text into the box.
        if self.text.is_some() && letter == Some('v') && !self.shift {
            if let Some(s) = widget::clip_read_text() {
                let line: String = s.chars().take_while(|c| *c != '\n' && *c != '\r').filter(|c| !c.is_control()).collect();
                if let Some(t) = self.text.as_mut() {
                    if t.text.len() + line.len() <= 500 {
                        t.text.insert_str(t.caret, &line);
                        t.caret += line.len();
                    }
                }
                self.measure_text();
                self.refresh_overlay();
            }
            return;
        }
        match (letter, self.shift) {
            (Some('z'), false) => self.undo(),
            (Some('z'), true) | (Some('y'), _) => self.redo(),
            (Some('c'), _) => self.copy(),
            (Some('s'), false) => {
                self.save();
            }
            (Some('s'), true) => self.save_as(),
            (Some('o'), _) => self.guard(After::Open),
            (Some('v'), _) => self.guard(After::Paste),
            (Some('w'), _) | (Some('q'), _) => self.on_close_request(),
            _ => {
                if code == k::KEY_0 {
                    self.set_zoom(false);
                } else if code == k::KEY_1 {
                    self.set_zoom(true);
                }
            }
        }
    }

    // ── Export ───────────────────────────────────────────────────────────────

    /// End anything in progress so `comp` is the finished picture.
    fn settle(&mut self) {
        self.commit_text();
        if !matches!(self.drag, Drag::None) {
            self.drag_end();
        }
    }

    /// Run `f` with the flattened image (borrowing the composite).
    fn with_image<R>(&mut self, f: impl FnOnce(&Image) -> R) -> Option<R> {
        self.base.as_ref()?;
        let (w, h) = self.doc.size();
        let img = Image { w: w as u32, h: h as u32, px: core::mem::take(&mut self.comp) };
        let r = f(&img);
        self.comp = img.px;
        Some(r)
    }

    pub fn copy(&mut self) {
        if self.base.is_none() {
            return;
        }
        self.settle();
        let ok = self.with_image(|img| widget::clip_write_image(img)).unwrap_or(false);
        if ok {
            self.show_toast(String::from(tr("shot.copied")));
            self.clip_image = true;
        } else {
            self.show_toast(String::from(tr("shot.copy_failed")));
        }
    }

    /// Encode for the file's extension (PNG unless .jpg / .jpeg / .bmp).
    fn encode_for(&mut self, path: &str) -> Vec<u8> {
        let ext = ext_of(path).unwrap_or_default();
        self.with_image(|img| match ext.as_str() {
            "jpg" | "jpeg" => image::jpeg::encode(img, 92),
            "bmp" => image::bmp::encode(img),
            _ => image::png::encode(img),
        })
        .unwrap_or_default()
    }

    fn write_to(&mut self, path: &str) -> bool {
        let bytes = self.encode_for(path);
        !bytes.is_empty() && sys::write_file(&cstr(path), &bytes)
    }

    /// A fresh `~/Pictures/Screenshot-<date>-<time>.png`.
    fn default_path() -> String {
        let dir = pictures_dir();
        let _ = sys::mkdir(&cstr(&dir), 0o755);
        let base = alloc::format!("{}/Screenshot-{}", dir, timestamp());
        let mut path = base.clone() + ".png";
        let mut k = 2;
        while exists(&path) && k < 1000 {
            path = alloc::format!("{}-{}.png", base, k);
            k += 1;
        }
        path
    }

    /// Save: back to the opened file when it is a PNG in ~/Pictures, else a
    /// new file there. True on success.
    pub fn save(&mut self) -> bool {
        if self.base.is_none() {
            return false;
        }
        self.settle();
        let pics = pictures_dir() + "/";
        let mut target = match self.path.as_deref() {
            Some(p) if p.starts_with(pics.as_str()) && ext_of(p).as_deref() == Some("png") => String::from(p),
            _ => Self::default_path(),
        };
        let mut ok = self.write_to(&target);
        if !ok && self.path.as_deref() == Some(target.as_str()) {
            target = Self::default_path();
            ok = self.write_to(&target);
        }
        self.finish_save(&target, ok)
    }

    fn finish_save(&mut self, path: &str, ok: bool) -> bool {
        if ok {
            self.path = Some(String::from(path));
            self.modified = false;
            self.show_toast(trf("shot.saved_to", &display_path(path)));
        } else {
            self.show_toast(trf("shot.save_failed", &display_path(path)));
        }
        self.chrome_changed();
        ok
    }

    pub fn save_as(&mut self) {
        if self.base.is_none() {
            return;
        }
        self.settle();
        let (dir, name) = match self.path.as_deref() {
            Some(p) => (dir_of(p), String::from(base_name(p))),
            None => (pictures_dir(), alloc::format!("Screenshot-{}.png", timestamp())),
        };
        let mut d = FileDialog::save(&dir, &name, SAVE_EXTS);
        d.set_title(tr("shot.save_as_title"));
        self.dialog = Some(d);
        self.full();
    }

    fn open_dialog(&mut self) {
        let dir = match self.path.as_deref() {
            Some(p) => dir_of(p),
            None => pictures_dir(),
        };
        let mut d = FileDialog::open(&dir, OPEN_EXTS);
        d.set_image_preview(true);
        self.dialog = Some(d);
        self.full();
    }

    pub fn apply_outcome(&mut self, out: Outcome) {
        match out {
            Outcome::Pending(r) => {
                if r {
                    self.full();
                }
            }
            Outcome::Cancel => {
                self.dialog = None;
                self.after = None;
                self.full();
            }
            Outcome::Accept(path) => {
                let save = self.dialog.as_ref().map_or(false, |d| d.is_save());
                self.dialog = None;
                self.full();
                if save {
                    let mut p = path;
                    if ext_of(&p).map_or(true, |e| !SAVE_EXTS.contains(&e.as_str())) {
                        p.push_str(".png");
                    }
                    let ok = self.write_to(&p);
                    self.finish_save(&p, ok);
                    if ok {
                        if let Some(a) = self.after.take() {
                            self.perform(a);
                        }
                    } else {
                        self.after = None;
                    }
                } else {
                    self.open_path(&path);
                }
            }
        }
    }

    // ── Unsaved changes ──────────────────────────────────────────────────────

    pub fn guard(&mut self, a: After) {
        self.settle();
        if self.modified && self.base.is_some() {
            let name = match self.path.as_deref() {
                Some(p) => String::from(base_name(p)),
                None => String::from(tr("app.screenshot")),
            };
            let title = trf("fd.save_changes", &name);
            self.confirm.open_tagged(0, &title, tr("fd.unsaved_body"), &[tr("common.save"), tr("fd.dont_save"), tr("common.cancel")]);
            self.after = Some(a);
            self.full();
        } else {
            self.perform(a);
        }
    }

    fn perform(&mut self, a: After) {
        self.after = None;
        match a {
            After::Exit => self.want_exit = true,
            After::Open => self.open_dialog(),
            After::Paste => {
                self.paste_clip();
            }
        }
    }

    fn on_confirm(&mut self, i: usize) {
        let Some(a) = self.after.take() else { return };
        match i {
            0 => {
                if self.save() {
                    self.perform(a);
                }
            }
            1 => self.perform(a),
            _ => {}
        }
    }

    pub fn on_close_request(&mut self) {
        if self.dialog.is_some() || self.confirm.is_open() {
            return;
        }
        self.cancel_drag();
        self.guard(After::Exit);
    }

    pub fn on_blur(&mut self) {
        self.shift = false;
        self.ctrl = false;
    }

    // ── Timers ───────────────────────────────────────────────────────────────

    pub fn show_toast(&mut self, text: String) {
        self.toast = Some((text, now_ms() + TOAST_MS));
    }

    pub fn tick(&mut self, now: i64) {
        if let Some(o) = self.dialog.as_mut().map(|d| d.tick()) {
            self.apply_outcome(o);
        }
        if let Some((_, until)) = &self.toast {
            if now >= *until {
                self.toast = None;
            }
        }
        if self.hover.is_some() && !self.tip_shown && self.dialog.is_none() && !self.confirm.is_open() && now - self.tip_since >= 500 {
            self.tip_shown = true;
        }
    }

    // ── Pointer shape ────────────────────────────────────────────────────────

    pub fn want_cursor(&self) -> u8 {
        let (dx, dy) = self.mouse;
        let (lx, ly) = (dx / self.u, dy / self.u);
        if let Some(d) = self.dialog.as_ref() {
            return if d.is_text_at(lx, ly, self.ww, self.wh) { ws::CURSOR_TEXT } else { ws::CURSOR_ARROW };
        }
        if self.confirm.is_open() {
            return ws::CURSOR_ARROW;
        }
        match self.drag {
            Drag::Pan { .. } | Drag::Move { .. } => return ws::CURSOR_POINTER,
            Drag::Draw { .. } | Drag::Crop { .. } => return ws::CURSOR_CROSSHAIR,
            Drag::None => {}
        }
        if let Some(h) = self.hit_at(lx, ly) {
            return if self.enabled(h) { ws::CURSOR_POINTER } else { ws::CURSOR_ARROW };
        }
        if !self.in_view(dx, dy) || self.base.is_none() {
            return ws::CURSOR_ARROW;
        }
        let p = self.img_pt(dx, dy);
        if let Some(t) = self.text.as_ref() {
            if Rect::new(t.x, t.y, t.w.max(t.px), t.h).contains(p.0, p.1) {
                return ws::CURSOR_TEXT;
            }
        }
        match self.tool {
            Tool::Select => {
                if self.doc.hit_top(p.0, p.1, self.tol(), None).is_some() {
                    ws::CURSOR_POINTER
                } else {
                    ws::CURSOR_ARROW
                }
            }
            Tool::Text => ws::CURSOR_TEXT,
            _ => ws::CURSOR_CROSSHAIR,
        }
    }

    // ── Accessors for the view renderer ──────────────────────────────────────

    pub fn live_annots(&self) -> (Option<&Annot>, Option<&Annot>) {
        (self.draft.as_ref(), self.lifted.and_then(|i| self.doc.annots.get(i)))
    }
    pub fn selected_bbox(&self) -> Option<Rect> {
        self.sel.and_then(|i| self.doc.annots.get(i)).map(|a| a.bbox())
    }
    pub fn modal(&self) -> bool {
        self.dialog.is_some() || self.confirm.is_open()
    }
}

/// Constrain `p` to the nearest 45° direction from `a`.
fn snap45(a: (i32, i32), p: (i32, i32)) -> (i32, i32) {
    let (dx, dy) = (p.0 - a.0, p.1 - a.1);
    let (ax, ay) = (dx.abs(), dy.abs());
    // tan(22.5°) ≈ 0.414 ≈ 53/128.
    if ay * 128 < ax * 53 {
        (p.0, a.1)
    } else if ax * 128 < ay * 53 {
        (a.0, p.1)
    } else {
        let d = (ax + ay) / 2;
        (a.0 + d * dx.signum(), a.1 + d * dy.signum())
    }
}
