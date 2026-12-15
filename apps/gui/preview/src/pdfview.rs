//! Preview's PDF viewer: continuous vertical scrolling over every page,
//! zoom (fit width / fit page / percentages, Ctrl+wheel anchored at the
//! pointer), quarter-turn rotation, a thumbnail sidebar, page navigation
//! (PgUp/PgDn, arrows, the "3 / 12" page field), text selection + copy from
//! the PDF's real text, Find (Ctrl+F) with highlighted matches, and a
//! document-info card.
//!
//! Rendering never blocks input: [`PdfView::pump`] does ONE unit of
//! background work per call (a low-resolution placeholder, a horizontal
//! band of a visible page, a sidebar thumbnail, a page of Find, a page's
//! text) and the main loop polls events between calls. Band height adapts
//! to the measured cost (~50 ms per unit), so under QEMU TCG a page fills in
//! top-down over a few frames while scrolling stays responsive. Rendered
//! pages are cached per (page, scale, rotation) under a memory budget; a
//! page at a new zoom first shows its last rendering (or its thumbnail)
//! scaled, then sharpens.
//!
//! Geometry: chrome is laid out in logical px (canvas scale = UI scale);
//! pages are placed and blitted in device px so they map 1:1 to the window.
//! Text overlays ([`TextLayer`]) live in page space, see `textlayer.rs`.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use hayro::kurbo::{Affine, Point};
use mikro_gui::canvas::Canvas;
use mikro_gui::i18n::{self, is_rtl, mirror_x, tr};
use mikro_gui::sys;
use mikro_gui::widget::{self, menu_style, tpx, EditColors, EditResult, LineEdit, Rect};
use mikro_gui::wsproto;

use crate::pdf::{image_size, view_transform, Doc};
use crate::textlayer::{self, TextLayer};

// ── Look ─────────────────────────────────────────────────────────────────────
fn pick(l: u32, d: u32) -> u32 {
    mikro_gui::apptheme::pick(l, d)
}
fn bg() -> u32 {
    pick(0xDDE0E7, 0x0E1016)
}
fn bar_bg() -> u32 {
    pick(0xF8F9FB, 0x1B1E28)
}
fn side_bg() -> u32 {
    pick(0xEEF0F4, 0x151821)
}
fn fg() -> u32 {
    pick(0x1B2230, 0xE8E9F0)
}
fn muted() -> u32 {
    pick(0x6A7286, 0x9498A8)
}
fn faint() -> u32 {
    pick(0x9AA1B2, 0x686C7C)
}
fn divider() -> u32 {
    pick(0xE1E4EB, 0x262A36)
}
fn btn_bg() -> u32 {
    pick(0xE6E8EF, 0x262A36)
}
fn btn_hover() -> u32 {
    pick(0xDADDE6, 0x323748)
}
fn field_bg() -> u32 {
    pick(0xFFFFFF, 0x12141B)
}
fn accent() -> u32 {
    mikro_gui::design::color::accent()
}

pub const TOOLBAR_H: i32 = 52;
const FIND_H: i32 = 44;
const SIDE_W: i32 = 168;
const THUMB_W: i32 = 112;
/// Gap between pages / around the page column (logical px).
const GAP: i32 = 14;
/// Wheel step (logical px per notch).
const WHEEL: i32 = 64;
const TIP_DELAY_MS: i64 = 500;
const DOUBLE_CLICK_MS: i64 = 450;
/// Rendered-page cache budget (bytes) — visible pages are always kept.
const IMG_BUDGET: usize = 48 << 20;
/// Largest page image rendered (pixels, 32 MiB): beyond this zoom a page is
/// rendered at the capped scale and shown upscaled (no tiling yet).
const MAX_PAGE_PX: f32 = 8.0 * 1024.0 * 1024.0;
const THUMB_BUDGET: usize = 10 << 20;
/// Text layers kept for pages that are no longer visible.
const TEXT_KEEP: usize = 48;
/// Target cost of one background work unit.
const UNIT_MS: i64 = 50;
/// Zoom presets (1.0 = 100% = 96 px per inch).
const ZOOMS: [f32; 9] = [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0];
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 6.0;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Zoom {
    FitWidth,
    FitPage,
    /// 1.0 = 100%.
    Scale(f32),
}

/// What the main loop should do after an input.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Act {
    None,
    Redraw,
    OpenDialog,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tb {
    Sidebar,
    Open,
    PrevPage,
    PageField,
    NextPage,
    ZoomOut,
    ZoomPill,
    ZoomIn,
    Rotate,
    Find,
    Info,
    // Find bar
    FindPrev,
    FindNext,
    FindDone,
    FindField,
}

impl Tb {
    fn tip(self) -> Option<(&'static str, &'static str)> {
        Some(match self {
            Tb::Sidebar => ("pv.sidebar", ""),
            Tb::Open => ("pv.open_tip", "Ctrl+O"),
            Tb::PrevPage => ("pv.prev_page", "PgUp"),
            Tb::NextPage => ("pv.next_page", "PgDn"),
            Tb::ZoomOut => ("preview.zoom_out", "−"),
            Tb::ZoomIn => ("preview.zoom_in", "+"),
            Tb::ZoomPill => ("pv.zoom", ""),
            Tb::Rotate => ("pv.rotate_right", "R"),
            Tb::Find => ("pv.find", "Ctrl+F"),
            Tb::Info => ("pv.doc_info", "Ctrl+I"),
            Tb::FindPrev => ("pv.find_prev", "Shift+Enter"),
            Tb::FindNext => ("pv.find_next", "Enter"),
            _ => return None,
        })
    }
}

/// A page's placement on screen (device px): maps page space ↔ screen.
#[derive(Clone, Copy, Debug)]
pub struct Place {
    pub x: f64,
    pub y: f64,
    /// Device px per page unit.
    pub scale: f64,
    pub rot: u8,
    /// Unrotated page size (page units).
    pub w: f64,
    pub h: f64,
}

impl Place {
    fn affine(&self) -> Affine {
        Affine::translate((self.x, self.y))
            * view_transform(self.w * self.scale, self.h * self.scale, self.rot)
            * Affine::scale(self.scale)
    }
    /// Page-space rect → screen rect (x, y, w, h), rounded outwards.
    pub fn rect_to_screen(&self, r: &textlayer::Rect) -> (i32, i32, i32, i32) {
        let a = self.affine();
        let p0 = a * Point::new(r.x0 as f64, r.y0 as f64);
        let p1 = a * Point::new(r.x1 as f64, r.y1 as f64);
        let (x0, x1) = (p0.x.min(p1.x), p0.x.max(p1.x));
        let (y0, y1) = (p0.y.min(p1.y), p0.y.max(p1.y));
        let (x0, y0) = (fl(x0), fl(y0));
        (x0, y0, (ce(x1) - x0).max(1), (ce(y1) - y0).max(1))
    }
    /// Screen point → page space.
    pub fn to_page(&self, x: f64, y: f64) -> (f32, f32) {
        let p = self.affine().inverse() * Point::new(x, y);
        (p.x as f32, p.y as f32)
    }
}

fn fl(v: f64) -> i32 {
    let i = v as i32;
    if (i as f64) > v { i - 1 } else { i }
}
fn ce(v: f64) -> i32 {
    let i = v as i32;
    if (i as f64) < v { i + 1 } else { i }
}

/// A rendered page (possibly still filling in: rows `0..done`).
struct PageImg {
    page: usize,
    key: u32,
    rot: u8,
    w: u32,
    h: u32,
    done: u32,
    px: Vec<u32>,
    used: u64,
}

struct Thumb {
    rot: u8,
    w: u32,
    h: u32,
    px: Vec<u32>,
    used: u64,
}

/// A match of the Find query: glyph range on a page.
#[derive(Clone)]
struct Match {
    page: usize,
    rects: Vec<textlayer::Rect>,
}

struct Find {
    edit: LineEdit,
    query: String,
    /// Next page to scan (== page count when complete).
    scan: usize,
    matches: Vec<Match>,
    cur: Option<usize>,
    focused: bool,
}

#[derive(Clone, Copy)]
struct Sel {
    page: usize,
    anchor: usize,
    caret: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    None,
    Select,
    Pan(i32, i32, i32, i32),
    PageField,
    FindField,
}

/// Layout (device px).
struct Lay {
    ds: f32,
    view: (i32, i32, i32, i32),
    side: Option<(i32, i32, i32, i32)>,
    sizes: Vec<(u32, u32)>,
    tops: Vec<i32>,
    total_h: i32,
    content_w: i32,
    /// Sidebar thumbnail boxes: (top, w, h) per page, device px within the
    /// sidebar's scrolled content; total height.
    thumbs: Vec<(i32, i32, i32)>,
    side_total: i32,
}

pub struct PdfView {
    pub doc: Doc,
    pub path: String,
    file_size: usize,
    zoom: Zoom,
    rot: u8,
    scroll_x: i32,
    scroll_y: i32,
    side_scroll: i32,
    sidebar: bool,
    // window
    ww: i32,
    wh: i32,
    us: i32,
    lay: Option<Lay>,
    // caches
    imgs: Vec<PageImg>,
    thumbs: Vec<Option<Thumb>>,
    texts: BTreeMap<usize, (TextLayer, u64)>,
    overlays: BTreeMap<usize, TextLayer>,
    tick: u64,
    band_rows: u32,
    // interaction
    sel: Option<Sel>,
    drag: Drag,
    last_click: (i64, i32, i32, u8),
    find: Option<Find>,
    page_edit: LineEdit,
    page_focus: bool,
    zoom_menu: Option<(Rect, i32)>,
    info: bool,
    hover: Option<Tb>,
    tip_since: i64,
    tip_shown: bool,
    mouse: (i32, i32),
    rects: Vec<(Tb, Rect)>,
    /// The current page shown in the field (updated as the view scrolls).
    cur_page: usize,
}

impl PdfView {
    pub fn new(doc: Doc, path: &str, file_size: usize) -> PdfView {
        let n = doc.page_count();
        let mut thumbs = Vec::with_capacity(n);
        thumbs.resize_with(n, || None);
        PdfView {
            doc,
            path: String::from(path),
            file_size,
            zoom: Zoom::FitWidth,
            rot: 0,
            scroll_x: 0,
            scroll_y: 0,
            side_scroll: 0,
            sidebar: true,
            ww: 0,
            wh: 0,
            us: 1,
            lay: None,
            imgs: Vec::new(),
            thumbs,
            texts: BTreeMap::new(),
            overlays: BTreeMap::new(),
            tick: 0,
            band_rows: 96,
            sel: None,
            drag: Drag::None,
            last_click: (0, 0, 0, 0),
            find: None,
            page_edit: LineEdit::with_text(&page_label(0)).max_bytes(8),
            page_focus: false,
            zoom_menu: None,
            info: false,
            hover: None,
            tip_since: 0,
            tip_shown: false,
            mouse: (0, 0),
            rects: Vec::new(),
            cur_page: 0,
        }
    }

    /// Replace page `page`'s selectable text with `layer` (e.g. OCR output for
    /// a scanned page). Coordinates are page space (PDF points, top-left
    /// origin, the page's /Rotate applied). See `textlayer.rs`.
    pub fn set_text_overlay(&mut self, page: usize, layer: TextLayer) {
        if page < self.doc.page_count() {
            self.overlays.insert(page, layer);
            self.texts.remove(&page);
            if let Some(f) = self.find.as_mut() {
                // Rescan with the new text.
                f.scan = 0;
                f.matches.clear();
                f.cur = None;
            }
        }
    }

    fn n(&self) -> usize {
        self.doc.page_count()
    }

    // ── Layout ───────────────────────────────────────────────────────────

    fn find_h(&self) -> i32 {
        if self.find.is_some() { FIND_H } else { 0 }
    }

    /// Recompute the layout for a `ww`×`wh` (logical) window at UI scale `us`.
    fn relayout(&mut self, ww: i32, wh: i32, us: i32) {
        // Keep the reading position across the relayout: page + fraction.
        let anchor = self.lay.as_ref().map(|l| self.anchor_at(l, l.view.1 + l.view.3 / 3));
        self.ww = ww;
        self.wh = wh;
        self.us = us;
        let top = (TOOLBAR_H + self.find_h()) * us;
        let side_w = if self.sidebar && ww >= 520 { SIDE_W * us } else { 0 };
        let (vx, sx) = if is_rtl() { (0, ww * us - side_w) } else { (side_w, 0) };
        let view = (vx, top, ww * us - side_w, (wh * us - top).max(1));
        let side = if side_w > 0 { Some((sx, top, side_w, view.3)) } else { None };
        let gap = GAP * us;
        // Largest (rotated) page dims in points decide the fit scales.
        let mut mw: f32 = 1.0;
        let mut mh: f32 = 1.0;
        for i in 0..self.n() {
            let (w, h) = self.doc.page_size(i);
            let (w, h) = if self.rot & 1 == 1 { (h, w) } else { (w, h) };
            mw = mw.max(w);
            mh = mh.max(h);
        }
        let avail_w = (view.2 - 2 * gap).max(16) as f32;
        let avail_h = (view.3 - 2 * gap).max(16) as f32;
        let per_pct = 96.0 / 72.0 * us as f32;
        let ds = match self.zoom {
            Zoom::FitWidth => avail_w / mw,
            Zoom::FitPage => fmin(avail_w / mw, avail_h / mh),
            Zoom::Scale(z) => z * per_pct,
        };
        let ds = ds.clamp(MIN_ZOOM * per_pct, MAX_ZOOM * per_pct);
        let mut sizes = Vec::with_capacity(self.n());
        let mut tops = Vec::with_capacity(self.n());
        let mut y = gap;
        let mut max_w = 0;
        for i in 0..self.n() {
            let s = image_size(self.doc.page_size(i), ds, self.rot);
            tops.push(y);
            y += s.1 as i32 + gap;
            max_w = max_w.max(s.0 as i32);
            sizes.push(s);
        }
        // Sidebar thumbnails.
        let mut thumbs = Vec::with_capacity(self.n());
        let mut ty = 12 * us;
        let tw = THUMB_W * us;
        let label = (tpx(12) as i32 + 10) * us;
        for i in 0..self.n() {
            let (w, h) = self.doc.page_size(i);
            let (w, h) = if self.rot & 1 == 1 { (h, w) } else { (w, h) };
            let th = ((tw as f32) * h / w).clamp(16.0, 4.0 * tw as f32) as i32;
            let bw = if th > tw * 3 / 2 { tw * 3 / 2 * w as i32 / (h as i32).max(1) } else { tw };
            let bh = th.min(tw * 3 / 2);
            thumbs.push((ty, bw.max(8), bh));
            ty += bh + label + 6 * us;
        }
        let lay = Lay {
            ds,
            view,
            side,
            sizes,
            tops,
            total_h: y,
            content_w: max_w + 2 * gap,
            thumbs,
            side_total: ty + 8 * us,
        };
        if let Some((page, frac)) = anchor {
            if page < lay.tops.len() {
                self.scroll_y = lay.tops[page] + (frac * lay.sizes[page].1 as f32) as i32 - lay.view.3 / 3;
            }
        }
        self.lay = Some(lay);
        self.clamp_scroll();
    }

    fn ensure_layout(&mut self) {
        if self.lay.is_none() && self.ww > 0 {
            let (ww, wh, us) = (self.ww, self.wh, self.us);
            self.relayout(ww, wh, us);
        }
    }

    fn invalidate_layout(&mut self) {
        if self.ww > 0 {
            let (ww, wh, us) = (self.ww, self.wh, self.us);
            self.relayout(ww, wh, us);
        }
    }

    /// The page and the fraction down it at device row `vy` of the window.
    fn anchor_at(&self, l: &Lay, vy: i32) -> (usize, f32) {
        let y = self.scroll_y + vy - l.view.1;
        for i in 0..l.tops.len() {
            let (t, h) = (l.tops[i], l.sizes[i].1 as i32);
            if y < t + h + GAP * self.us || i + 1 == l.tops.len() {
                return (i, ((y - t) as f32 / h.max(1) as f32).clamp(0.0, 1.0));
            }
        }
        (0, 0.0)
    }

    fn clamp_scroll(&mut self) {
        let Some(l) = self.lay.as_ref() else { return };
        let max_y = (l.total_h - l.view.3).max(0);
        self.scroll_y = self.scroll_y.clamp(0, max_y);
        let max_x = (l.content_w - l.view.2).max(0);
        self.scroll_x = self.scroll_x.clamp(0, max_x);
        if let Some(s) = l.side {
            self.side_scroll = self.side_scroll.clamp(0, (l.side_total - s.3).max(0));
        }
        let page = self.anchor_at(l, l.view.1 + l.view.3 / 3).0;
        if page != self.cur_page {
            self.cur_page = page;
            if !self.page_focus {
                self.page_edit.set_text(&page_label(page));
            }
        }
    }

    /// Device x of page `i`'s left edge.
    fn page_x(&self, l: &Lay, i: usize) -> i32 {
        let w = l.sizes[i].0 as i32;
        if l.content_w <= l.view.2 {
            l.view.0 + (l.view.2 - w) / 2
        } else {
            l.view.0 + GAP * self.us + (l.content_w - 2 * GAP * self.us - w) / 2 - self.scroll_x
        }
    }

    fn place(&self, l: &Lay, i: usize) -> Place {
        let (w, h) = self.doc.page_size(i);
        Place {
            x: self.page_x(l, i) as f64,
            y: (l.view.1 + l.tops[i] - self.scroll_y) as f64,
            scale: l.ds as f64,
            rot: self.rot,
            w: w as f64,
            h: h as f64,
        }
    }

    /// Pages intersecting the view, nearest to the reading line first.
    fn visible(&self, l: &Lay) -> Vec<usize> {
        let (y0, y1) = (self.scroll_y, self.scroll_y + l.view.3);
        let mid = self.scroll_y + l.view.3 / 3;
        let mut v: Vec<usize> = Vec::new();
        // Binary search the first page whose bottom is below y0.
        let mut lo = 0usize;
        let mut hi = l.tops.len();
        while lo < hi {
            let m = (lo + hi) / 2;
            if l.tops[m] + l.sizes[m].1 as i32 <= y0 { lo = m + 1 } else { hi = m }
        }
        let mut i = lo;
        while i < l.tops.len() && l.tops[i] < y1 {
            v.push(i);
            i += 1;
        }
        v.sort_by_key(|&i| {
            let c = l.tops[i] + l.sizes[i].1 as i32 / 2;
            (c - mid).abs()
        });
        v
    }

    fn page_at(&self, l: &Lay, dx: i32, dy: i32) -> Option<usize> {
        if dx < l.view.0 || dx >= l.view.0 + l.view.2 || dy < l.view.1 || dy >= l.view.1 + l.view.3 {
            return None;
        }
        self.visible(l).into_iter().find(|&i| {
            let x = self.page_x(l, i);
            let y = l.view.1 + l.tops[i] - self.scroll_y;
            dx >= x && dx < x + l.sizes[i].0 as i32 && dy >= y && dy < y + l.sizes[i].1 as i32
        })
    }

    fn key_of(ds: f32) -> u32 {
        (ds * 1024.0) as u32
    }

    /// The scale page `i` is rasterized at for display scale `ds`: `ds`,
    /// capped so the image stays under [`MAX_PAGE_PX`].
    fn rscale(&self, ds: f32, i: usize) -> f32 {
        let (w, h) = self.doc.page_size(i);
        let cap = sqrt(MAX_PAGE_PX / (w * h).max(1.0));
        fmin(ds, cap)
    }

    // ── Navigation ───────────────────────────────────────────────────────

    pub fn go_to_page(&mut self, p: usize) {
        self.ensure_layout();
        let us = self.us;
        if let Some(l) = self.lay.as_ref() {
            let p = p.min(l.tops.len().saturating_sub(1));
            self.scroll_y = l.tops[p] - GAP * us;
        }
        self.clamp_scroll();
        self.reveal_thumb(self.cur_page);
    }

    fn step_page(&mut self, d: i32) {
        let n = self.n() as i32;
        let p = (self.cur_page as i32 + d).clamp(0, n - 1) as usize;
        self.go_to_page(p);
    }

    fn scroll_by(&mut self, dy: i32) {
        self.scroll_y += dy;
        self.clamp_scroll();
        self.reveal_thumb(self.cur_page);
    }

    /// Keep page `p`'s thumbnail inside the sidebar viewport.
    fn reveal_thumb(&mut self, p: usize) {
        let Some(l) = self.lay.as_ref() else { return };
        let Some(s) = l.side else { return };
        let Some(&(t, _, h)) = l.thumbs.get(p) else { return };
        let pad = 8 * self.us;
        if t - pad < self.side_scroll {
            self.side_scroll = t - pad;
        } else if t + h + 30 * self.us > self.side_scroll + s.3 {
            self.side_scroll = t + h + 30 * self.us - s.3;
        }
        self.clamp_scroll();
    }

    fn set_zoom(&mut self, z: Zoom, focus: Option<(i32, i32)>) {
        let z = match z {
            Zoom::Scale(s) => Zoom::Scale(s.clamp(MIN_ZOOM, MAX_ZOOM)),
            z => z,
        };
        // Keep the point under `focus` (device px, default: view centre) fixed.
        let before = self.lay.as_ref().map(|l| {
            let (fx, fy) = focus.unwrap_or((l.view.0 + l.view.2 / 2, l.view.1 + l.view.3 / 2));
            let (p, frac) = self.anchor_at(l, fy);
            let px = self.page_x(l, p);
            let fxr = (fx - px) as f32 / l.sizes[p].0.max(1) as f32;
            (p, frac, fx, fy, fxr)
        });
        self.zoom = z;
        self.invalidate_layout();
        if let (Some((p, frac, fx, fy, fxr)), Some(l)) = (before, self.lay.as_ref()) {
            let sy = l.tops[p] + (frac * l.sizes[p].1 as f32) as i32 - (fy - l.view.1);
            let new_px_unscrolled = if l.content_w <= l.view.2 {
                None
            } else {
                Some(l.view.0 + GAP * self.us + (l.content_w - 2 * GAP * self.us - l.sizes[p].0 as i32) / 2)
            };
            self.scroll_y = sy;
            if let Some(x0) = new_px_unscrolled {
                self.scroll_x = x0 + (fxr * l.sizes[p].0 as f32) as i32 - fx;
            } else {
                self.scroll_x = 0;
            }
        }
        self.clamp_scroll();
    }

    /// Current zoom as a percentage (for the pill and stepping).
    fn zoom_pct(&self) -> f32 {
        match (self.zoom, self.lay.as_ref()) {
            (Zoom::Scale(z), _) => z,
            (_, Some(l)) => l.ds / (96.0 / 72.0 * self.us as f32),
            _ => 1.0,
        }
    }

    fn zoom_step(&mut self, inc: bool, focus: Option<(i32, i32)>) {
        let cur = self.zoom_pct();
        let next = if inc {
            ZOOMS.iter().copied().find(|&z| z > cur * 1.01).unwrap_or(cur * 1.25)
        } else {
            ZOOMS.iter().rev().copied().find(|&z| z < cur * 0.99).unwrap_or(cur / 1.25)
        };
        self.set_zoom(Zoom::Scale(next), focus);
    }

    fn rotate(&mut self, d: i8) {
        self.rot = ((self.rot as i8 + d).rem_euclid(4)) as u8;
        let p = self.cur_page;
        self.invalidate_layout();
        self.go_to_page(p);
    }

    // ── Text ─────────────────────────────────────────────────────────────

    /// Page `i`'s text layer (an OCR overlay wins), extracting if needed.
    fn text(&mut self, i: usize) -> &TextLayer {
        self.tick += 1;
        let t = self.tick;
        if self.overlays.contains_key(&i) {
            return &self.overlays[&i];
        }
        if !self.texts.contains_key(&i) {
            let layer = self.doc.extract_text(i);
            self.texts.insert(i, (layer, t));
            if self.texts.len() > TEXT_KEEP {
                let vis: Vec<usize> = self.lay.as_ref().map(|l| self.visible(l)).unwrap_or_default();
                if let Some(old) = self.texts.iter().filter(|(k, _)| !vis.contains(k) && **k != i).min_by_key(|(_, v)| v.1).map(|(k, _)| *k) {
                    self.texts.remove(&old);
                }
            }
        }
        let e = self.texts.get_mut(&i).unwrap();
        e.1 = t;
        &e.0
    }

    fn text_ready(&self, i: usize) -> Option<&TextLayer> {
        self.overlays.get(&i).or_else(|| self.texts.get(&i).map(|e| &e.0))
    }

    pub fn copy_selection(&mut self) -> bool {
        let Some(s) = self.sel else { return false };
        let (a, b) = (s.anchor.min(s.caret), s.anchor.max(s.caret));
        if a == b {
            return false;
        }
        let txt = self.text(s.page).text_range(a, b);
        widget::clip_write_text(&txt)
    }

    fn select_all(&mut self) {
        let p = self.cur_page;
        let n = self.text(p).len();
        self.sel = if n > 0 { Some(Sel { page: p, anchor: 0, caret: n }) } else { None };
    }

    // ── Find ─────────────────────────────────────────────────────────────

    fn open_find(&mut self) {
        if self.find.is_none() {
            self.find = Some(Find {
                edit: LineEdit::new().max_bytes(120).placeholder(tr("pv.find_ph")),
                query: String::new(),
                scan: 0,
                matches: Vec::new(),
                cur: None,
                focused: true,
            });
            // Prefill with the selection, if any (short, single line).
            if let Some(s) = self.sel {
                let (a, b) = (s.anchor.min(s.caret), s.anchor.max(s.caret));
                let t = self.text(s.page).text_range(a, b);
                if !t.is_empty() && t.len() < 80 && !t.contains('\n') {
                    if let Some(f) = self.find.as_mut() {
                        f.edit.set_text(&t);
                    }
                }
            }
            self.invalidate_layout();
        }
        self.page_focus = false;
        if let Some(f) = self.find.as_mut() {
            f.focused = true;
            f.edit.select_all();
        }
        self.restart_find();
    }

    fn close_find(&mut self) {
        if self.find.take().is_some() {
            self.invalidate_layout();
        }
    }

    fn restart_find(&mut self) {
        if let Some(f) = self.find.as_mut() {
            let q = String::from(f.edit.value().trim());
            if q != f.query {
                f.query = q;
                f.scan = 0;
                f.matches.clear();
                f.cur = None;
            }
        }
    }

    /// Scan one page for the Find query. Returns whether anything changed.
    fn find_scan_one(&mut self) -> bool {
        let n = self.n();
        let cp = self.cur_page;
        let Some(f) = self.find.as_ref() else { return false };
        if f.query.is_empty() || f.scan >= n {
            return false;
        }
        let (page, q) = (f.scan, f.query.clone());
        let layer = self.text(page);
        let found: Vec<Match> = layer.find(&q).into_iter().map(|(a, b)| Match { page, rects: layer.range_rects(a, b) }).collect();
        let first_new = !found.is_empty();
        let Some(f) = self.find.as_mut() else { return false };
        f.matches.extend(found);
        f.scan += 1;
        if f.cur.is_none() && first_new {
            // First match at or after the current page.
            if let Some(i) = f.matches.iter().position(|m| m.page >= cp) {
                f.cur = Some(i);
                self.reveal_match();
            } else if f.scan >= n {
                f.cur = Some(0);
                self.reveal_match();
            }
        } else if f.cur.is_none() && f.scan >= n && !f.matches.is_empty() {
            f.cur = Some(0);
            self.reveal_match();
        }
        true
    }

    fn find_step(&mut self, d: i32) {
        let Some(f) = self.find.as_mut() else { return };
        let n = f.matches.len() as i32;
        if n == 0 {
            return;
        }
        let c = f.cur.map_or(if d > 0 { -1 } else { 0 }, |c| c as i32);
        f.cur = Some(((c + d).rem_euclid(n)) as usize);
        self.reveal_match();
    }

    /// Scroll so the current match is visible.
    fn reveal_match(&mut self) {
        let Some(m) = self.find.as_ref().and_then(|f| f.cur.and_then(|c| f.matches.get(c))).cloned() else { return };
        self.ensure_layout();
        let Some(l) = self.lay.as_ref() else { return };
        let Some(r) = m.rects.first() else { return };
        let pl = self.place(l, m.page);
        let (x, y, w, h) = pl.rect_to_screen(r);
        let (vy0, vy1) = (l.view.1, l.view.1 + l.view.3);
        if y < vy0 + 20 * self.us || y + h > vy1 - 20 * self.us {
            self.scroll_y += y - (l.view.1 + l.view.3 / 3);
        }
        let (vx0, vx1) = (l.view.0, l.view.0 + l.view.2);
        if x < vx0 || x + w > vx1 {
            self.scroll_x += x - (l.view.0 + l.view.2 / 3);
        }
        self.clamp_scroll();
        self.reveal_thumb(self.cur_page);
    }

    // ── Background work ──────────────────────────────────────────────────

    /// Do one unit of rendering / text work. Returns whether the screen changed.
    pub fn pump(&mut self) -> bool {
        self.ensure_layout();
        let Some(l) = self.lay.as_ref() else { return false };
        let ds = l.ds;
        let vis = self.visible(l);
        let side_vis = self.side_visible();
        // 1. A placeholder for every visible page with nothing to show.
        for &i in vis.iter() {
            let key = Self::key_of(self.rscale(ds, i));
            let has_any = self.imgs.iter().any(|m| m.page == i && m.rot == self.rot && (m.done == m.h || m.key == key));
            let has_thumb = self.thumbs[i].as_ref().map_or(false, |t| t.rot == self.rot);
            if !has_any && !has_thumb {
                self.render_thumb(i);
                return true;
            }
        }
        // 2. Full resolution, band by band.
        for &i in vis.iter() {
            let rs = self.rscale(ds, i);
            let key = Self::key_of(rs);
            let idx = match self.imgs.iter().position(|m| m.page == i && m.key == key && m.rot == self.rot) {
                Some(k) => k,
                None => {
                    let (w, h) = image_size(self.doc.page_size(i), rs, self.rot);
                    self.make_room((w * h) as usize * 4);
                    self.imgs.push(PageImg { page: i, key, rot: self.rot, w, h, done: 0, px: alloc::vec![0xFFFFFF; (w * h) as usize], used: 0 });
                    self.imgs.len() - 1
                }
            };
            self.tick += 1;
            self.imgs[idx].used = self.tick;
            if self.imgs[idx].done < self.imgs[idx].h {
                let (y0, rows) = (self.imgs[idx].done, self.band_rows);
                let t0 = sys::vdso_uptime_ms();
                let band = self.doc.render_band(i, rs, self.rot, y0, rows);
                let dt = sys::vdso_uptime_ms() - t0;
                let m = &mut self.imgs[idx];
                match band {
                    Some(b) if b.w == m.w => {
                        let off = (y0 * m.w) as usize;
                        let n = b.px.len().min(m.px.len() - off);
                        m.px[off..off + n].copy_from_slice(&b.px[..n]);
                        m.done = (y0 + b.h).min(m.h);
                        // Adapt the band to ~UNIT_MS per unit.
                        let r = (b.h as i64 * UNIT_MS / dt.max(1)) as u32;
                        self.band_rows = r.clamp(32, 4096);
                    }
                    _ => m.done = m.h, // render failure: leave it blank
                }
                return true;
            }
        }
        // 3. Sidebar thumbnails.
        for i in side_vis {
            if self.thumbs[i].as_ref().map_or(true, |t| t.rot != self.rot) {
                self.render_thumb(i);
                return true;
            }
        }
        // 4. Find, one page per unit.
        if self.find_scan_one() {
            return true;
        }
        // 5. Text of the visible pages (pointer feedback, selection).
        for &i in vis.iter() {
            if self.text_ready(i).is_none() {
                self.text(i);
                return false;
            }
        }
        false
    }

    fn side_visible(&self) -> Vec<usize> {
        let Some(l) = self.lay.as_ref() else { return Vec::new() };
        let Some(s) = l.side else { return Vec::new() };
        let (y0, y1) = (self.side_scroll, self.side_scroll + s.3);
        (0..l.thumbs.len()).filter(|&i| {
            let (t, _, h) = l.thumbs[i];
            t + h >= y0 && t < y1
        }).collect()
    }

    fn render_thumb(&mut self, i: usize) {
        let Some(l) = self.lay.as_ref() else { return };
        let (_, bw, _) = l.thumbs[i];
        let (w, h) = self.doc.page_size(i);
        let pw = if self.rot & 1 == 1 { h } else { w };
        let ts = bw as f32 / pw.max(1.0);
        // Thumbnail budget: drop the least recently used.
        let mut total: usize = self.thumbs.iter().flatten().map(|t| t.px.len() * 4).sum();
        while total > THUMB_BUDGET {
            let Some(old) = (0..self.thumbs.len()).filter(|&k| k != i && self.thumbs[k].is_some()).min_by_key(|&k| self.thumbs[k].as_ref().map_or(0, |t| t.used)) else { break };
            total -= self.thumbs[old].as_ref().map_or(0, |t| t.px.len() * 4);
            self.thumbs[old] = None;
        }
        self.tick += 1;
        let t = match self.doc.render_band(i, ts, self.rot, 0, u32::MAX) {
            Some(b) => Thumb { rot: self.rot, w: b.w, h: b.h, px: b.px, used: self.tick },
            None => Thumb { rot: self.rot, w: 1, h: 1, px: alloc::vec![0xFFFFFF], used: self.tick },
        };
        self.thumbs[i] = Some(t);
    }

    /// Evict cached renders (least recently used, never a visible page at the
    /// current scale) until `need` more bytes fit the budget.
    fn make_room(&mut self, need: usize) {
        let ds = self.lay.as_ref().map_or(0.0, |l| l.ds);
        let vis = self.lay.as_ref().map(|l| self.visible(l)).unwrap_or_default();
        let keep: Vec<(usize, u32)> = vis.iter().map(|&p| (p, Self::key_of(self.rscale(ds, p)))).collect();
        loop {
            let total: usize = self.imgs.iter().map(|m| m.px.len() * 4).sum();
            if total + need <= IMG_BUDGET {
                return;
            }
            let victim = self
                .imgs
                .iter()
                .enumerate()
                .filter(|(_, m)| !(m.rot == self.rot && keep.contains(&(m.page, m.key))))
                .min_by_key(|(_, m)| m.used)
                .map(|(k, _)| k);
            match victim {
                Some(k) => {
                    self.imgs.swap_remove(k);
                }
                None => return,
            }
        }
    }

    // ── Painting ─────────────────────────────────────────────────────────

    /// Paint the whole window (`ww`×`wh` logical at UI scale `us`).
    pub fn render(&mut self, c: &mut Canvas, ww: i32, wh: i32, us: i32) {
        if self.lay.is_none() || ww != self.ww || wh != self.wh || us != self.us {
            self.relayout(ww, wh, us);
        }
        self.rects.clear();
        widget::with_scale(c, 1, |c| self.paint_view(c));
        widget::with_scale(c, us, |c| {
            self.paint_sidebar(c);
            self.paint_toolbar(c);
            self.paint_findbar(c);
            self.paint_popups(c);
        });
    }

    fn paint_view(&mut self, c: &mut Canvas) {
        let Some(l) = self.lay.as_ref() else { return };
        let (vx, vy, vw, vh) = l.view;
        c.set_clip(vx, vy, vw as u32, vh as u32);
        c.fill_rect(vx, vy, vw as u32, vh as u32, bg());
        let us = self.us;
        let mut vis = self.visible(l);
        vis.sort();
        for &i in vis.iter() {
            let (w, h) = l.sizes[i];
            let x = self.page_x(l, i);
            let y = vy + l.tops[i] - self.scroll_y;
            // Frame / shadow.
            c.fill_rect(x - us, y - us, w + 2 * us as u32, h + 2 * us as u32, pick(0xC4C8D2, 0x05060A));
            c.fill_rect_alpha(x + us, y + h as i32 + us, w, 2 * us as u32, 0x2A00_0000);
            let key = Self::key_of(self.rscale(l.ds, i));
            let full = self.imgs.iter().find(|m| m.page == i && m.key == key && m.rot == self.rot);
            // A capped (smaller) rendering is shown scaled once complete.
            let exact = full.map_or(true, |m| m.w == w && m.h == h);
            let done = full.map_or(0, |m| if exact { m.done } else if m.done == m.h { h } else { 0 });
            if done < h {
                // Placeholder for the rows not rendered yet: an older render at
                // another zoom, else the thumbnail, else white.
                let clip = c.push_clip(x, y + done as i32, w, h - done);
                let older = self.imgs.iter().filter(|m| m.page == i && m.rot == self.rot && m.key != key && m.done == m.h).max_by_key(|m| m.w);
                if let Some(o) = older {
                    blit_fit(c, x, y, w, h, &o.px, o.w, o.h);
                } else if let Some(t) = self.thumbs[i].as_ref().filter(|t| t.rot == self.rot) {
                    blit_fit(c, x, y, w, h, &t.px, t.w, t.h);
                } else {
                    c.fill_rect(x, y, w, h, 0xFFFFFF);
                }
                c.restore_clip(clip);
            }
            if let Some(m) = full {
                if done > 0 && exact {
                    c.blit_rgb(x, y, m.w, done, m.w, &m.px);
                } else if done > 0 {
                    blit_fit(c, x, y, w, h, &m.px, m.w, m.h);
                }
            }
            // Find matches + selection on top.
            let pl = self.place(l, i);
            if let Some(f) = self.find.as_ref() {
                for (k, m) in f.matches.iter().enumerate().filter(|(_, m)| m.page == i) {
                    let cur = f.cur == Some(k);
                    for r in m.rects.iter() {
                        let (rx, ry, rw, rh) = pl.rect_to_screen(r);
                        c.fill_rect_alpha(rx, ry, rw as u32, rh as u32, if cur { 0x80FF8A00 } else { 0x60FFD400 });
                    }
                }
            }
            if let Some(s) = self.sel.filter(|s| s.page == i) {
                if let Some(t) = self.text_ready(i) {
                    let (a, b) = (s.anchor.min(s.caret), s.anchor.max(s.caret));
                    for r in t.range_rects(a, b) {
                        let (rx, ry, rw, rh) = pl.rect_to_screen(&r);
                        c.fill_rect_alpha(rx, ry, rw as u32, rh as u32, 0x5000_0000 | (accent() & 0xFF_FFFF));
                    }
                }
            }
        }
        // Scroll indicator (thin bar on the trailing edge).
        if l.total_h > vh {
            let bar_h = ((vh as i64 * vh as i64) / l.total_h as i64).max(24 * us as i64) as i32;
            let bar_y = vy + ((vh - bar_h) as i64 * self.scroll_y as i64 / (l.total_h - vh).max(1) as i64) as i32;
            let bx = if is_rtl() { vx + 3 * us } else { vx + vw - 7 * us };
            c.fill_round_rect_alpha(bx, bar_y, 4 * us as u32, bar_h as u32, 2 * us as u32, 0x5A00_0000 | (muted() & 0xFF_FFFF));
        }
        if l.content_w > vw {
            let bar_w = ((vw as i64 * vw as i64) / l.content_w as i64).max(24 * us as i64) as i32;
            let bar_x = vx + ((vw - bar_w) as i64 * self.scroll_x as i64 / (l.content_w - vw).max(1) as i64) as i32;
            c.fill_round_rect_alpha(bar_x, vy + vh - 7 * us, bar_w as u32, 4 * us as u32, 2 * us as u32, 0x5A00_0000 | (muted() & 0xFF_FFFF));
        }
        c.clear_clip();
    }

    fn paint_sidebar(&mut self, c: &mut Canvas) {
        let Some(l) = self.lay.as_ref() else { return };
        let Some((sx, sy, sw, sh)) = l.side else { return };
        let us = self.us;
        let (x, y, w, h) = (sx / us, sy / us, sw / us, sh / us);
        let saved = c.push_clip(x, y, w as u32, h as u32);
        c.fill_rect(x, y, w as u32, h as u32, side_bg());
        let edge = if is_rtl() { x } else { x + w - 1 };
        c.fill_rect(edge, y, 1, h as u32, divider());
        let px = tpx(12);
        for i in self.side_visible() {
            let (t, bw, bh) = l.thumbs[i];
            let (bw_l, bh_l) = (bw / us, bh / us);
            let tx = x + (w - bw_l) / 2;
            let ty = y + (t - self.side_scroll) / us;
            let cur = i == self.cur_page;
            if cur {
                c.fill_round_rect_aa(tx - 5, ty - 5, (bw_l + 10) as u32, (bh_l + 10) as u32, 6, accent());
            }
            c.fill_rect(tx - 1, ty - 1, (bw_l + 2) as u32, (bh_l + 2) as u32, pick(0xC4C8D2, 0x05060A));
            match self.thumbs[i].as_ref().filter(|t| t.rot == self.rot) {
                Some(tm) => {
                    // Device-exact blit (the thumbnail was rendered at device size).
                    let (dx, dy) = (tx * us, ty * us);
                    widget::with_scale(c, 1, |c| blit_fit(c, dx, dy, bw as u32, bh as u32, &tm.px, tm.w, tm.h));
                }
                None => c.fill_rect(tx, ty, bw_l as u32, bh_l as u32, 0xFFFFFF),
            }
            let label = page_label(i);
            let lw = c.measure_text_px(&label, px);
            let ly = ty + bh_l + 6;
            if cur {
                c.fill_round_rect_aa(x + w / 2 - lw / 2 - 7, ly - 2, (lw + 14) as u32, px + 4, (px + 4) / 2, accent());
            }
            c.draw_text_px(x + w / 2 - lw / 2, ly, &label, if cur { 0xFFFFFF } else { muted() }, px);
        }
        c.restore_clip(saved);
    }

    fn btn(&mut self, c: &mut Canvas, b: Tb, r: Rect, label: &str, px: u32) {
        let hov = self.hover == Some(b) || (b == Tb::ZoomPill && self.zoom_menu.is_some()) || (b == Tb::Info && self.info)
            || (b == Tb::Find && self.find.is_some()) || (b == Tb::Sidebar && self.sidebar);
        c.fill_round_rect_aa(r.x, r.y, r.w, r.h, 8, if hov { btn_hover() } else { btn_bg() });
        if !label.is_empty() {
            let w = c.measure_text_px(label, px);
            c.draw_text_px(r.x + (r.w as i32 - w) / 2, r.y + (r.h as i32 - px as i32) / 2 - 1, label, fg(), px);
        }
        self.rects.push((b, r));
    }

    fn paint_toolbar(&mut self, c: &mut Canvas) {
        let ww = self.ww;
        c.fill_rect(0, 0, ww as u32, TOOLBAR_H as u32, bar_bg());
        c.fill_rect(0, TOOLBAR_H - 1, ww as u32, 1, divider());
        let (bh, by) = (32, (TOOLBAR_H - 32) / 2);
        let px = tpx(14);
        let gpx = tpx(18);
        let m = |c: &mut Canvas, s: &str| c.measure_text_px(s, px);
        // Leading group: sidebar, open, ‹ [page] / N ›.
        let mut x = 12;
        let place = |x: i32, w: i32| Rect::new(mirror_x(x, w, 0, ww), by, w as u32, bh as u32);
        let r = place(x, 36);
        self.btn(c, Tb::Sidebar, r, "", px);
        icon_sidebar(c, r, fg());
        x += 40;
        let open = tr("common.open");
        let ow = (m(c, open) + 20).max(52);
        let r = place(x, ow);
        self.btn(c, Tb::Open, r, open, px);
        x += ow + 12;
        // ‹ › are bidi-mirrored by the text engine in RTL (neutral-only label).
        let r = place(x, 30);
        self.btn(c, Tb::PrevPage, r, "‹", gpx);
        x += 32;
        // Page field: [ 3 ] / 12
        let total = alloc::format!("/ {}", i18n::fmt().int(self.n() as i64));
        let fw = (m(c, &page_label(self.n().saturating_sub(1))) + 22).max(44);
        let fr = place(x, fw);
        c.fill_round_rect_aa(fr.x, fr.y + 3, fr.w, fr.h - 6, 6, field_bg());
        if self.page_focus {
            c.stroke_round_rect_aa(fr.x, fr.y + 3, fr.w, fr.h - 6, 6, accent());
        }
        let er = Rect::new(fr.x + 6, fr.y + 3, fr.w - 12, fr.h - 6);
        let col = EditColors::new(fg(), faint(), accent());
        let page_focus = self.page_focus;
        self.page_edit.draw(c, er, px, &col, page_focus);
        self.rects.push((Tb::PageField, fr));
        x += fw + 6;
        let tw = m(c, &total);
        c.draw_text_px(mirror_x(x, tw, 0, ww), by + (bh - px as i32) / 2, &total, muted(), px);
        x += tw + 6;
        let r = place(x, 30);
        self.btn(c, Tb::NextPage, r, "›", gpx);
        x += 30;
        let lead_end = x;

        // Trailing group (from the far edge): info, find, rotate | + zoom −.
        let mut x = ww - 12;
        let put = |x: &mut i32, w: i32| {
            *x -= w;
            let r = Rect::new(mirror_x(*x, w, 0, ww), by, w as u32, bh as u32);
            *x -= 4;
            r
        };
        let r = put(&mut x, 36);
        self.btn(c, Tb::Info, r, "", px);
        icon_info(c, r, fg());
        let r = put(&mut x, 36);
        self.btn(c, Tb::Find, r, "", px);
        icon_search(c, r, fg());
        let r = put(&mut x, 36);
        self.btn(c, Tb::Rotate, r, "", px);
        icon_rotate(c, r, fg());
        x -= 8;
        let r = put(&mut x, 34);
        self.btn(c, Tb::ZoomIn, r, "+", gpx);
        let zl = self.zoom_label();
        let zw = m(c, &zl).max(m(c, "400%")) + 40;
        let r = put(&mut x, zw);
        self.btn(c, Tb::ZoomPill, r, "", px);
        let lw = m(c, &zl);
        // Label + chevron (the chevron on the trailing side).
        let lx = if is_rtl() { r.x + 22 + (r.w as i32 - 34 - lw) / 2 } else { r.x + 12 + (r.w as i32 - 34 - lw) / 2 };
        c.draw_text_px(lx, r.y + (bh - px as i32) / 2 - 1, &zl, fg(), px);
        let chx = if is_rtl() { r.x + 13 } else { r.x + r.w as i32 - 13 };
        chevron_down(c, chx, r.y + bh / 2, muted());
        let r = put(&mut x, 34);
        self.btn(c, Tb::ZoomOut, r, "−", gpx);
        let trail_start = x;

        // Title in the space between the groups.
        let title = if self.doc.info.title.trim().is_empty() { String::from(base_name(&self.path)) } else { self.doc.info.title.clone() };
        let room = trail_start - lead_end - 24;
        if room > 60 {
            let t = elide(c, &title, px, room);
            let w = m(c, &t);
            let cx = (lead_end + trail_start) / 2;
            let cx = if is_rtl() { ww - cx } else { cx };
            c.draw_text_px(cx - w / 2, (TOOLBAR_H - px as i32) / 2, &t, muted(), px);
        }
    }

    fn zoom_label(&self) -> String {
        match self.zoom {
            Zoom::FitWidth => String::from(tr("pv.fit_width")),
            Zoom::FitPage => String::from(tr("pv.fit_page")),
            Zoom::Scale(z) => i18n::fmt().percent((z * 100.0 + 0.5) as i64),
        }
    }

    fn paint_findbar(&mut self, c: &mut Canvas) {
        let ww = self.ww;
        let Some(f) = self.find.as_ref() else { return };
        let y = TOOLBAR_H;
        c.fill_rect(0, y, ww as u32, FIND_H as u32, bar_bg());
        c.fill_rect(0, y + FIND_H - 1, ww as u32, 1, divider());
        let px = tpx(14);
        let (bh, by) = (30, y + (FIND_H - 30) / 2);
        let fw = 280.min(ww / 2);
        let fr = Rect::new(mirror_x(12, fw, 0, ww), by, fw as u32, bh as u32);
        c.fill_round_rect_aa(fr.x, fr.y, fr.w, fr.h, 8, field_bg());
        c.stroke_round_rect_aa(fr.x, fr.y, fr.w, fr.h, 8, if f.focused { accent() } else { divider() });
        let focused = f.focused;
        let status = if f.query.is_empty() {
            String::new()
        } else if f.matches.is_empty() {
            String::from(tr(if f.scan < self.n() { "pv.find_searching" } else { "pv.find_none" }))
        } else {
            let cur = f.cur.map_or(0, |c| c + 1);
            let mut s = tr("pv.find_of").replacen("{}", &i18n::fmt().int(cur as i64), 1).replacen("{}", &i18n::fmt().int(f.matches.len() as i64), 1);
            if f.scan < self.n() {
                s.push('…');
            }
            s
        };
        let col = EditColors::new(fg(), faint(), accent());
        if let Some(f) = self.find.as_mut() {
            f.edit.draw(c, Rect::new(fr.x + 10, fr.y, fr.w - 20, fr.h), px, &col, focused);
        }
        self.rects.push((Tb::FindField, fr));
        let mut x = 12 + fw + 8;
        let gpx = tpx(18);
        let r = Rect::new(mirror_x(x, 30, 0, ww), by, 30, bh as u32);
        self.btn(c, Tb::FindPrev, r, "‹", gpx);
        x += 34;
        let r = Rect::new(mirror_x(x, 30, 0, ww), by, 30, bh as u32);
        self.btn(c, Tb::FindNext, r, "›", gpx);
        x += 42;
        let sw = c.measure_text_px(&status, px);
        c.draw_text_px(mirror_x(x, sw, 0, ww), by + (bh - px as i32) / 2, &status, muted(), px);
        let done = tr("pv.done");
        let dw = c.measure_text_px(done, px) + 24;
        let r = Rect::new(mirror_x(ww - 12 - dw, dw, 0, ww), by, dw as u32, bh as u32);
        self.btn(c, Tb::FindDone, r, done, px);
    }

    fn zoom_rows(&self) -> Vec<(String, Option<Zoom>, bool)> {
        let mut v: Vec<(String, Option<Zoom>, bool)> = Vec::new();
        v.push((String::from(tr("pv.fit_width")), Some(Zoom::FitWidth), self.zoom == Zoom::FitWidth));
        v.push((String::from(tr("pv.fit_page")), Some(Zoom::FitPage), self.zoom == Zoom::FitPage));
        v.push((String::new(), None, false));
        for z in ZOOMS {
            let on = matches!(self.zoom, Zoom::Scale(s) if (s - z).abs() < 0.001);
            v.push((i18n::fmt().percent((z * 100.0 + 0.5) as i64), Some(Zoom::Scale(z)), on));
        }
        v
    }

    fn paint_popups(&mut self, c: &mut Canvas) {
        let pal = menu_style::MenuPalette::system(mikro_gui::apptheme::dark());
        if let Some((_, hot)) = self.zoom_menu {
            let rows = self.zoom_rows();
            let items: Vec<menu_style::Row> = rows
                .iter()
                .map(|(l, z, on)| z.map(|_| menu_style::Item { label: l.as_str(), hint: "", enabled: true, check: Some(*on) }))
                .collect();
            let pill = self.rects.iter().find(|(b, _)| *b == Tb::ZoomPill).map(|r| r.1).unwrap_or(Rect::new(0, 0, 0, 0));
            let w = menu_style::width(c, &items, 150);
            let h = menu_style::height(&items);
            let x = (pill.x + pill.w as i32 / 2 - w / 2).clamp(4, (self.ww - w - 4).max(4));
            let card = Rect::new(x, pill.y + pill.h as i32 + 4, w as u32, h as u32);
            menu_style::draw(c, card, &items, hot, &pal);
            self.zoom_menu = Some((card, hot));
        }
        if self.info {
            self.paint_info(c);
        }
        if self.tip_shown && self.zoom_menu.is_none() && !self.info {
            if let Some((key, sc)) = self.hover.and_then(|h| h.tip()) {
                let text = if sc.is_empty() { String::from(tr(key)) } else { alloc::format!("{} ({})", tr(key), sc) };
                let px = tpx(13);
                let w = c.measure_text_px(&text, px) + 20;
                let h = px as i32 + 14;
                let (mx, my) = self.mouse;
                let x = if is_rtl() { mx - 12 - w } else { mx + 12 };
                let x = x.min(self.ww - w - 4).max(4);
                let y = (my + 22).min(self.wh - h - 4);
                c.fill_round_rect_aa(x, y, w as u32, h as u32, 8, 0x2B2D3A);
                c.draw_text_px(x + 10, y + (h - px as i32) / 2, &text, 0xFFFFFF, px);
            }
        }
    }

    fn info_rows(&self) -> Vec<(&'static str, String)> {
        let i = &self.doc.info;
        let mut v: Vec<(&'static str, String)> = Vec::new();
        let mut add = |k: &'static str, s: &str| {
            if !s.trim().is_empty() {
                v.push((k, String::from(s.trim())));
            }
        };
        add("pv.title", &i.title);
        add("pv.author", &i.author);
        add("pv.subject", &i.subject);
        add("pv.keywords", &i.keywords);
        add("pv.creator", &i.creator);
        add("pv.producer", &i.producer);
        add("pv.created", &i.created);
        add("pv.modified", &i.modified);
        add("pv.version", &i.version);
        add("pv.pages", &i18n::fmt().int(self.n() as i64));
        let (w, h) = self.doc.page_size(self.cur_page);
        let mm = |pt: f32| ((pt * 25.4 / 72.0) + 0.5) as i64;
        add("pv.page_size", &alloc::format!("{} × {} mm ({} × {} pt)", mm(w), mm(h), (w + 0.5) as i64, (h + 0.5) as i64));
        add("pv.file_size", &human_size(self.file_size));
        add("pv.file", base_name(&self.path));
        v
    }

    fn info_card(&self, c: &mut Canvas) -> Rect {
        let rows = self.info_rows();
        let (kpx, vpx) = (tpx(13), tpx(14));
        let kw = rows.iter().map(|(k, _)| c.measure_text_px(tr(k), kpx)).max().unwrap_or(0);
        let vw = rows.iter().map(|(_, v)| c.measure_text_px(v, vpx)).max().unwrap_or(0).min(360);
        let w = (kw + vw + 64).clamp(260, (self.ww - 40).max(200));
        let lh = vpx as i32 + 12;
        let h = 56 + rows.len() as i32 * lh + 16;
        let x = (self.ww - w) / 2;
        let y = TOOLBAR_H + 24;
        Rect::new(x, y, w as u32, h as u32)
    }

    fn paint_info(&mut self, c: &mut Canvas) {
        let card = self.info_card(c);
        let pal = menu_style::MenuPalette::system(mikro_gui::apptheme::dark());
        menu_style::draw_card(c, card, &pal);
        let (kpx, vpx) = (tpx(13), tpx(14));
        let title = tr("pv.doc_info");
        let tpx_ = tpx(16);
        let tw = c.measure_text_px(title, tpx_);
        c.draw_text_px(card.x + (card.w as i32 - tw) / 2, card.y + 16, title, pal.text, tpx_);
        let rows = self.info_rows();
        let kw = rows.iter().map(|(k, _)| c.measure_text_px(tr(k), kpx)).max().unwrap_or(0);
        let lh = vpx as i32 + 12;
        let mut y = card.y + 52;
        let (cx, cw) = (card.x, card.w as i32);
        for (k, v) in rows.iter() {
            let kt = tr(k);
            let kwi = c.measure_text_px(kt, kpx);
            // Keys right-aligned against the value column (mirrored in RTL).
            let kx = mirror_x(cx + 20 + kw - kwi, kwi, cx, cw);
            c.draw_text_px(kx, y + 1, kt, pal.dim, kpx);
            let room = cw - kw - 52;
            let vt = elide(c, v, vpx, room);
            let vwi = c.measure_text_px(&vt, vpx);
            c.draw_text_px(mirror_x(cx + 32 + kw, vwi, cx, cw), y, &vt, pal.text, vpx);
            y += lh;
        }
    }

    // ── Input ────────────────────────────────────────────────────────────

    pub fn key(&mut self, k: &sys::KeyEvent) -> Act {
        let ctrl = k.mods & sys::KMOD_CTRL != 0;
        let shift = k.mods & sys::KMOD_SHIFT != 0;
        let letter = |c: u8| k.code == sys::KEY_A + (c - b'a');
        self.tip_shown = false;
        self.tip_since = i64::MAX / 2;
        // Popups first.
        if self.info {
            if k.code == sys::KEY_ESC || k.code == sys::KEY_ENTER || (ctrl && letter(b'i')) {
                self.info = false;
            }
            return Act::Redraw;
        }
        if let Some((card, hot)) = self.zoom_menu {
            let rows = self.zoom_rows();
            let en: Vec<bool> = rows.iter().map(|r| r.1.is_some()).collect();
            match k.code {
                sys::KEY_ESC => self.zoom_menu = None,
                sys::KEY_UP => self.zoom_menu = Some((card, menu_style::step(&en, hot, -1))),
                sys::KEY_DOWN => self.zoom_menu = Some((card, menu_style::step(&en, hot, 1))),
                sys::KEY_ENTER | sys::KEY_SPACE => {
                    if let Some(z) = rows.get(hot.max(0) as usize).and_then(|r| r.1) {
                        self.set_zoom(z, None);
                    }
                    self.zoom_menu = None;
                }
                _ => {}
            }
            return Act::Redraw;
        }
        // Page field.
        if self.page_focus {
            match self.page_edit.key_event(k) {
                EditResult::Submit => {
                    let v = parse_num(self.page_edit.value());
                    self.page_focus = false;
                    if let Some(p) = v {
                        self.go_to_page(p.clamp(1, self.n()) - 1);
                    }
                    self.page_edit.set_text(&page_label(self.cur_page));
                    return Act::Redraw;
                }
                EditResult::Cancel => {
                    self.page_focus = false;
                    self.page_edit.set_text(&page_label(self.cur_page));
                    return Act::Redraw;
                }
                EditResult::Ignored => {}
                _ => return Act::Redraw,
            }
        }
        // Find field.
        if self.find.as_ref().map_or(false, |f| f.focused) && !(ctrl && (letter(b'f') || letter(b'g') || letter(b'o'))) {
            let r = self.find.as_mut().map(|f| f.edit.key_event(k)).unwrap_or(EditResult::Ignored);
            match r {
                EditResult::Submit => {
                    self.restart_find();
                    self.find_step(if shift { -1 } else { 1 });
                    return Act::Redraw;
                }
                EditResult::Cancel => {
                    self.close_find();
                    return Act::Redraw;
                }
                EditResult::Changed => {
                    self.restart_find();
                    return Act::Redraw;
                }
                EditResult::Handled => return Act::Redraw,
                EditResult::Ignored => {}
            }
        }
        if ctrl {
            if letter(b'f') {
                self.open_find();
            } else if letter(b'g') {
                if self.find.is_none() {
                    self.open_find();
                } else {
                    self.find_step(if shift { -1 } else { 1 });
                }
            } else if letter(b'c') {
                self.copy_selection();
                return Act::None;
            } else if letter(b'a') {
                self.select_all();
            } else if letter(b'o') {
                return Act::OpenDialog;
            } else if letter(b'i') {
                self.info = !self.info;
            } else if letter(b'r') {
                self.rotate(if shift { -1 } else { 1 });
            } else if k.ch == '=' as u32 || k.ch == '+' as u32 {
                self.zoom_step(true, None);
            } else if k.ch == '-' as u32 || k.ch == 0x1f {
                self.zoom_step(false, None);
            } else if k.ch == '0' as u32 || k.code == sys::KEY_0 {
                self.set_zoom(Zoom::Scale(1.0), None);
            } else if k.code == sys::KEY_HOME {
                self.go_to_page(0);
            } else if k.code == sys::KEY_END {
                self.go_to_page(self.n() - 1);
            } else {
                return Act::None;
            }
            return Act::Redraw;
        }
        let vh = self.lay.as_ref().map_or(400, |l| l.view.3);
        let line = WHEEL * self.us;
        let fwd = if is_rtl() { -1 } else { 1 };
        let wide = self.lay.as_ref().map_or(false, |l| l.content_w > l.view.2);
        match k.code {
            sys::KEY_ESC => {
                if self.find.is_some() {
                    self.close_find();
                } else if self.sel.is_some() {
                    self.sel = None;
                } else {
                    return Act::None;
                }
            }
            sys::KEY_PGDN => self.step_page(1),
            sys::KEY_PGUP => self.step_page(-1),
            sys::KEY_HOME => self.go_to_page(0),
            sys::KEY_END => self.go_to_page(self.n() - 1),
            sys::KEY_DOWN => self.scroll_by(line),
            sys::KEY_UP => self.scroll_by(-line),
            sys::KEY_SPACE => self.scroll_by(if shift { -(vh - line) } else { vh - line }),
            sys::KEY_RIGHT | sys::KEY_LEFT => {
                let d = if k.code == sys::KEY_RIGHT { fwd } else { -fwd };
                if wide {
                    self.scroll_x += d * line * if is_rtl() { -1 } else { 1 };
                    self.clamp_scroll();
                } else {
                    self.step_page(d);
                }
            }
            _ => match char::from_u32(k.ch).unwrap_or('\0') {
                '+' | '=' => self.zoom_step(true, None),
                '-' | '_' => self.zoom_step(false, None),
                'r' => self.rotate(1),
                'R' | 'l' | 'L' => self.rotate(-1),
                'f' | 'F' => self.set_zoom(Zoom::FitPage, None),
                'w' | 'W' => self.set_zoom(Zoom::FitWidth, None),
                '1' => self.set_zoom(Zoom::Scale(1.0), None),
                'n' | 'j' => self.step_page(1),
                'p' | 'k' => self.step_page(-1),
                _ => return Act::None,
            },
        }
        Act::Redraw
    }

    fn hit(&self, x: i32, y: i32) -> Option<Tb> {
        self.rects.iter().rev().find(|(_, r)| r.contains(x, y)).map(|(b, _)| *b)
    }

    fn do_button(&mut self, b: Tb) -> Act {
        match b {
            Tb::Sidebar => {
                self.sidebar = !self.sidebar;
                self.invalidate_layout();
            }
            Tb::Open => return Act::OpenDialog,
            Tb::PrevPage => self.step_page(-1),
            Tb::NextPage => self.step_page(1),
            Tb::ZoomOut => self.zoom_step(false, None),
            Tb::ZoomIn => self.zoom_step(true, None),
            Tb::ZoomPill => {
                self.zoom_menu = if self.zoom_menu.is_some() { None } else { Some((Rect::new(0, 0, 0, 0), -1)) };
            }
            Tb::Rotate => self.rotate(1),
            Tb::Find => {
                if self.find.is_some() {
                    self.close_find();
                } else {
                    self.open_find();
                }
            }
            Tb::Info => self.info = !self.info,
            Tb::FindPrev => {
                self.restart_find();
                self.find_step(-1);
            }
            Tb::FindNext => {
                self.restart_find();
                self.find_step(1);
            }
            Tb::FindDone => self.close_find(),
            Tb::PageField | Tb::FindField => {}
        }
        Act::Redraw
    }

    /// Pointer input (`x`, `y` logical). `mods` = KMOD_* held.
    pub fn mouse(&mut self, kind: u8, x: i32, y: i32, mods: u8) -> Act {
        let us = self.us;
        let (dx, dy) = (x * us, y * us);
        let shift = mods & sys::KMOD_SHIFT != 0;
        let now = sys::vdso_uptime_ms();
        match kind {
            wsproto::MOUSE_MOVE => {
                self.mouse = (x, y);
                let mut redraw = false;
                match self.drag {
                    Drag::Select => {
                        if let Some(s) = self.sel {
                            if let Some(l) = self.lay.as_ref() {
                                let pl = self.place(l, s.page);
                                let (px, py) = pl.to_page(dx as f64, dy as f64);
                                let caret = self.text_ready(s.page).map_or(s.caret, |t| t.caret_at(px, py));
                                if caret != s.caret {
                                    self.sel = Some(Sel { caret, ..s });
                                    redraw = true;
                                }
                                // Auto-scroll at the view edges.
                                if dy < l.view.1 {
                                    self.scroll_by(-(l.view.1 - dy).min(40 * us));
                                    redraw = true;
                                } else if dy > l.view.1 + l.view.3 {
                                    self.scroll_by((dy - l.view.1 - l.view.3).min(40 * us));
                                    redraw = true;
                                }
                            }
                        }
                    }
                    Drag::Pan(mx0, my0, sx0, sy0) => {
                        self.scroll_x = sx0 - (dx - mx0);
                        self.scroll_y = sy0 - (dy - my0);
                        self.clamp_scroll();
                        redraw = true;
                    }
                    Drag::PageField => {
                        redraw = self.page_edit.drag(x, y);
                    }
                    Drag::FindField => {
                        redraw = self.find.as_mut().map_or(false, |f| f.edit.drag(x, y));
                    }
                    Drag::None => {}
                }
                if let Some((card, hot)) = self.zoom_menu {
                    let rows = self.zoom_rows();
                    let h = menu_style::row_at_of(card, rows.iter().map(|r| r.1.is_none()), x, y).map_or(-1, |i| i as i32);
                    if h != hot {
                        self.zoom_menu = Some((card, h));
                        redraw = true;
                    }
                }
                let hv = if self.drag == Drag::None { self.hit(x, y).filter(|b| b.tip().is_some()) } else { None };
                if hv != self.hover {
                    self.hover = hv;
                    self.tip_since = now;
                    self.tip_shown = false;
                    redraw = true;
                }
                if redraw { Act::Redraw } else { Act::None }
            }
            wsproto::MOUSE_PRESS => {
                self.tip_shown = false;
                self.tip_since = i64::MAX / 2;
                if self.info {
                    self.info = false;
                    return Act::Redraw;
                }
                if let Some((card, _)) = self.zoom_menu {
                    let rows = self.zoom_rows();
                    if let Some(i) = menu_style::row_at_of(card, rows.iter().map(|r| r.1.is_none()), x, y) {
                        if let Some(z) = rows[i].1 {
                            self.set_zoom(z, None);
                        }
                        self.zoom_menu = None;
                        return Act::Redraw;
                    }
                    self.zoom_menu = None;
                    if self.hit(x, y) == Some(Tb::ZoomPill) {
                        return Act::Redraw;
                    }
                }
                // Click count (double-click selects a word).
                let clicks = if now - self.last_click.0 <= DOUBLE_CLICK_MS && (x - self.last_click.1).abs() < 5 && (y - self.last_click.2).abs() < 5 {
                    self.last_click.3.saturating_add(1)
                } else {
                    1
                };
                self.last_click = (now, x, y, clicks);
                if let Some(b) = self.hit(x, y) {
                    match b {
                        Tb::PageField => {
                            if !self.page_focus {
                                self.page_focus = true;
                                if let Some(f) = self.find.as_mut() {
                                    f.focused = false;
                                }
                                self.page_edit.select_all();
                            } else {
                                self.page_edit.press(x, y, shift, now);
                                self.drag = Drag::PageField;
                            }
                            return Act::Redraw;
                        }
                        Tb::FindField => {
                            self.page_focus = false;
                            if let Some(f) = self.find.as_mut() {
                                f.focused = true;
                                f.edit.press(x, y, shift, now);
                            }
                            self.drag = Drag::FindField;
                            return Act::Redraw;
                        }
                        _ => {
                            self.unfocus_fields();
                            return self.do_button(b);
                        }
                    }
                }
                self.unfocus_fields();
                if y < TOOLBAR_H + self.find_h() {
                    return Act::Redraw;
                }
                let Some(l) = self.lay.as_ref() else { return Act::None };
                // Sidebar: jump to the clicked page.
                if let Some((sx, sy, sw, sh)) = l.side {
                    if dx >= sx && dx < sx + sw && dy >= sy && dy < sy + sh {
                        let cy = dy - sy + self.side_scroll;
                        if let Some(i) = l.thumbs.iter().position(|&(t, _, h)| cy >= t - 6 * us && cy < t + h + 26 * us) {
                            self.go_to_page(i);
                        }
                        return Act::Redraw;
                    }
                }
                // Text selection, or panning off text.
                if let Some(p) = self.page_at(l, dx, dy) {
                    let pl = self.place(l, p);
                    let (px, py) = pl.to_page(dx as f64, dy as f64);
                    let t = self.text(p);
                    if t.over_text(px, py) {
                        let caret = t.caret_at(px, py);
                        let sel = if clicks >= 3 {
                            t.lines.iter().find(|ln| caret >= ln.first && caret <= ln.end).map(|ln| (ln.first, ln.end))
                        } else if clicks == 2 {
                            t.glyph_at(px, py).map(|g| t.word_at(g))
                        } else {
                            None
                        };
                        self.sel = Some(match (sel, self.sel) {
                            (Some((a, b)), _) => Sel { page: p, anchor: a, caret: b },
                            (None, Some(s)) if shift && s.page == p => Sel { caret, ..s },
                            _ => Sel { page: p, anchor: caret, caret },
                        });
                        self.drag = Drag::Select;
                        return Act::Redraw;
                    }
                }
                let had = self.sel.take().is_some();
                self.drag = Drag::Pan(dx, dy, self.scroll_x, self.scroll_y);
                if had { Act::Redraw } else { Act::None }
            }
            wsproto::MOUSE_RELEASE => {
                match self.drag {
                    Drag::PageField => self.page_edit.release(),
                    Drag::FindField => {
                        if let Some(f) = self.find.as_mut() {
                            f.edit.release();
                        }
                    }
                    _ => {}
                }
                // A click without a drag leaves no (empty) selection behind.
                if let Some(s) = self.sel {
                    if s.anchor == s.caret {
                        self.sel = None;
                    }
                }
                self.drag = Drag::None;
                Act::Redraw
            }
            _ => Act::None,
        }
    }

    fn unfocus_fields(&mut self) {
        if self.page_focus {
            self.page_focus = false;
            self.page_edit.set_text(&page_label(self.cur_page));
        }
        if let Some(f) = self.find.as_mut() {
            f.focused = false;
        }
    }

    /// Mouse wheel at (`x`, `y`) logical; `delta` > 0 = up.
    pub fn scroll(&mut self, x: i32, y: i32, delta: i16, mods: u8) -> Act {
        let us = self.us;
        if self.zoom_menu.is_some() || self.info {
            return Act::None;
        }
        let d = delta as i32;
        if mods & sys::KMOD_CTRL != 0 {
            let f = if d > 0 { 1.1f32 } else { 1.0 / 1.1 };
            let mut z = self.zoom_pct();
            for _ in 0..d.unsigned_abs().min(5) {
                z *= f;
            }
            self.set_zoom(Zoom::Scale(z), Some((x * us, y * us)));
            return Act::Redraw;
        }
        if let Some(l) = self.lay.as_ref() {
            if let Some((sx, sy, sw, sh)) = l.side {
                let (dx, dy) = (x * us, y * us);
                if dx >= sx && dx < sx + sw && dy >= sy && dy < sy + sh {
                    self.side_scroll -= d * WHEEL * us;
                    self.clamp_scroll();
                    return Act::Redraw;
                }
            }
        }
        if mods & sys::KMOD_SHIFT != 0 {
            self.scroll_x -= d * WHEEL * us;
            self.clamp_scroll();
        } else {
            self.scroll_by(-d * WHEEL * us);
        }
        Act::Redraw
    }

    /// Pointer shape at (`x`, `y`) logical.
    pub fn cursor_at(&self, x: i32, y: i32) -> u8 {
        if self.zoom_menu.is_some() || self.info {
            return wsproto::CURSOR_ARROW;
        }
        if let Some(b) = self.hit(x, y) {
            return if matches!(b, Tb::PageField | Tb::FindField) { wsproto::CURSOR_TEXT } else { wsproto::CURSOR_ARROW };
        }
        if self.drag == Drag::Select {
            return wsproto::CURSOR_TEXT;
        }
        let us = self.us;
        let Some(l) = self.lay.as_ref() else { return wsproto::CURSOR_ARROW };
        if let Some(p) = self.page_at(l, x * us, y * us) {
            let (px, py) = self.place(l, p).to_page((x * us) as f64, (y * us) as f64);
            if self.text_ready(p).map_or(false, |t| t.over_text(px, py)) {
                return wsproto::CURSOR_TEXT;
            }
        }
        wsproto::CURSOR_ARROW
    }

    /// Timers (tooltips). Returns whether a repaint is needed.
    pub fn tick(&mut self, now: i64) -> bool {
        if self.hover.is_some() && !self.tip_shown && self.drag == Drag::None && now - self.tip_since >= TIP_DELAY_MS {
            self.tip_shown = true;
            return true;
        }
        false
    }

    /// Force a relayout at the next paint (theme / text size changed).
    pub fn dirty_layout(&mut self) {
        self.lay = None;
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

fn fmin(a: f32, b: f32) -> f32 {
    if a < b { a } else { b }
}

/// Square root by Newton's method (no libm in core).
fn sqrt(v: f32) -> f32 {
    if v <= 0.0 {
        return 0.0;
    }
    let mut x = if v > 1.0 { v / 2.0 } else { 1.0 };
    for _ in 0..24 {
        x = 0.5 * (x + v / x);
    }
    x
}

fn page_label(i: usize) -> String {
    i18n::fmt().int(i as i64 + 1)
}

/// Parse a page number typed with ASCII or Arabic-Indic digits.
fn parse_num(s: &str) -> Option<usize> {
    let mut v: usize = 0;
    let mut any = false;
    for c in s.trim().chars() {
        let d = match c {
            '0'..='9' => c as u32 - '0' as u32,
            '\u{660}'..='\u{669}' => c as u32 - 0x660,
            '\u{6F0}'..='\u{6F9}' => c as u32 - 0x6F0,
            _ => return None,
        };
        v = v.saturating_mul(10).saturating_add(d as usize);
        any = true;
    }
    if any { Some(v) } else { None }
}

pub fn base_name(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

fn human_size(n: usize) -> String {
    let f = i18n::fmt();
    if n < 1024 {
        alloc::format!("{} B", f.int(n as i64))
    } else if n < 1024 * 1024 {
        alloc::format!("{} KB", f.int(((n + 512) / 1024) as i64))
    } else {
        let tenths = (n as u64 * 10 + 524288) / 1048576;
        alloc::format!("{}.{} MB", f.int((tenths / 10) as i64), tenths % 10)
    }
}

fn elide(c: &mut Canvas, t: &str, px: u32, max_w: i32) -> String {
    if c.measure_text_px(t, px) <= max_w {
        return String::from(t);
    }
    let mut s = String::from(t);
    while !s.is_empty() && c.measure_text_px(&(s.clone() + "…"), px) > max_w {
        s.pop();
    }
    s + "…"
}

/// Scaled blit of an opaque `0x00RRGGBB` image into `(x, y, w, h)` (device
/// px, canvas scale 1). Same size → row copies; otherwise nearest-neighbour
/// (it only stands in for a page until its sharp rendering arrives), and only
/// for the rows inside the clip.
fn blit_fit(c: &mut Canvas, x: i32, y: i32, w: u32, h: u32, px: &[u32], sw: u32, sh: u32) {
    if sw == 0 || sh == 0 || w == 0 || h == 0 || px.len() < (sw * sh) as usize {
        return;
    }
    if sw == w && sh == h {
        c.blit_rgb(x, y, w, h, w, px);
        return;
    }
    let cols: Vec<usize> = (0..w).map(|i| ((i as u64 * sw as u64) / w as u64) as usize).collect();
    let mut row: Vec<u32> = alloc::vec![0; w as usize];
    let mut last_sy = usize::MAX;
    for j in 0..h {
        if !c.clip_intersects(x, y + j as i32, w, 1) {
            continue;
        }
        let sy = ((j as u64 * sh as u64) / h as u64) as usize;
        if sy != last_sy {
            let src = &px[sy * sw as usize..(sy + 1) * sw as usize];
            for (d, &sx) in row.iter_mut().zip(cols.iter()) {
                *d = src[sx];
            }
            last_sy = sy;
        }
        c.blit_rgb(x, y + j as i32, w, 1, w, &row);
    }
}

fn icon_sidebar(c: &mut Canvas, r: Rect, col: u32) {
    let (cx, cy) = (r.x + r.w as i32 / 2, r.y + r.h as i32 / 2);
    let (w, h) = (18, 14);
    c.stroke_round_rect_aa(cx - w / 2, cy - h / 2, w as u32, h as u32, 3, col);
    let lx = if is_rtl() { cx + w / 2 - 6 } else { cx - w / 2 + 5 };
    c.fill_rect(lx, cy - h / 2 + 1, 1, (h - 2) as u32, col);
}

fn icon_search(c: &mut Canvas, r: Rect, col: u32) {
    let (cx, cy) = (r.x + r.w as i32 / 2 - 2, r.y + r.h as i32 / 2 - 2);
    c.stroke_round_rect_aa(cx - 6, cy - 6, 12, 12, 6, col);
    c.stroke_line_aa(cx + 4, cy + 4, cx + 9, cy + 9, 2, col);
}

fn icon_info(c: &mut Canvas, r: Rect, col: u32) {
    let (cx, cy) = (r.x + r.w as i32 / 2, r.y + r.h as i32 / 2);
    c.stroke_round_rect_aa(cx - 8, cy - 8, 16, 16, 8, col);
    c.fill_rect(cx - 1, cy - 1, 2, 6, col);
    c.fill_rect(cx - 1, cy - 5, 2, 2, col);
}

fn icon_rotate(c: &mut Canvas, r: Rect, col: u32) {
    // A clockwise arrow: three quarters of a circle + an arrowhead.
    let (cx, cy) = (r.x + r.w as i32 / 2, r.y + r.h as i32 / 2 + 1);
    let rad = 7.0f32;
    let pt = |deg: f32| {
        let a = deg * core::f32::consts::PI / 180.0;
        (cx + (rad * cosf(a)) as i32, cy - (rad * sinf(a)) as i32)
    };
    let mut prev = pt(300.0);
    for k in 1..=18 {
        // From 300° anticlockwise in maths angles = clockwise on screen… we
        // sweep 300° → 30° going down through 180°.
        let p = pt(300.0 - k as f32 * 15.0);
        c.stroke_line_aa(prev.0, prev.1, p.0, p.1, 2, col);
        prev = p;
    }
    // Arrowhead at the 300° end, pointing clockwise.
    let (ex, ey) = pt(300.0);
    c.stroke_line_aa(ex, ey, ex - 5, ey - 1, 2, col);
    c.stroke_line_aa(ex, ey, ex + 1, ey - 5, 2, col);
}

/// sin for the icon geometry (no libm in core): Taylor series after folding.
fn sinf(x: f32) -> f32 {
    let pi = core::f32::consts::PI;
    let mut x = x % (2.0 * pi);
    if x > pi {
        x -= 2.0 * pi;
    } else if x < -pi {
        x += 2.0 * pi;
    }
    if x > pi / 2.0 {
        x = pi - x;
    } else if x < -pi / 2.0 {
        x = -pi - x;
    }
    let x2 = x * x;
    x * (1.0 - x2 / 6.0 * (1.0 - x2 / 20.0 * (1.0 - x2 / 42.0)))
}

fn cosf(x: f32) -> f32 {
    sinf(x + core::f32::consts::PI / 2.0)
}

fn chevron_down(c: &mut Canvas, x: i32, y: i32, col: u32) {
    c.stroke_line_aa(x - 4, y - 2, x, y + 2, 1, col);
    c.stroke_line_aa(x, y + 2, x + 4, y - 2, 1, col);
}
