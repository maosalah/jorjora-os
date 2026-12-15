//! Rendering + geometry for Files: the light palette, the supersampled [`Pen`],
//! every layout rectangle (shared by drawing and hit-testing so they can't
//! drift apart), and the render passes for sidebar, toolbar, list/grid, detail
//! pane, status bar, context menu and modal dialogs.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use mikro_gui::canvas::Canvas;
use mikro_gui::i18n::{self, tr, trf};
use mikro_gui::image::{self, Image};
use mikro_gui::sys;
use mikro_gui::widget::{self, DrawCtx, Theme, Widget};

use crate::app::{Act, DropAt, Menu, Modal, SortKey, State, Tip, View, MENUBAR};
use crate::fsops::{self, ext_of};
use crate::look::{self, Body};

/// Initial window size; the live size ([`vw`] / [`vh`]) follows RESIZE.
pub const W: u32 = 960; // fits a 1024x768 screen with its border (close button stays on-screen)
pub const H: u32 = 620;

static VW: AtomicI32 = AtomicI32::new(W as i32);
static VH: AtomicI32 = AtomicI32::new(H as i32);
/// Live window content width (logical px).
pub fn vw() -> i32 { VW.load(Ordering::Relaxed) }
/// Live window content height (logical px).
pub fn vh() -> i32 { VH.load(Ordering::Relaxed) }
pub fn set_size(w: i32, h: i32) {
    VW.store(w.max(1), Ordering::Relaxed);
    VH.store(h.max(1), Ordering::Relaxed);
}
/// Below this width the detail pane is hidden so the list stays usable.
pub const NARROW_W: i32 = 720;
static PREVIEW: AtomicBool = AtomicBool::new(true);
/// The preview / details pane is on (View → Show Preview Pane).
pub fn set_preview(on: bool) { PREVIEW.store(on, Ordering::Relaxed); }
pub fn show_detail() -> bool { vw() >= NARROW_W && PREVIEW.load(Ordering::Relaxed) }

// ── Zoom (View → Zoom In / Out, Ctrl+= / Ctrl+-, Ctrl+wheel) ────────────────
pub const ZOOM_MAX: i32 = 4;
pub const ZOOM_DEFAULT: i32 = 2;
static ZOOM: AtomicI32 = AtomicI32::new(ZOOM_DEFAULT);
pub fn zoom() -> i32 { ZOOM.load(Ordering::Relaxed) }
pub fn set_zoom(z: i32) { ZOOM.store(z.clamp(0, ZOOM_MAX), Ordering::Relaxed); }
fn zi() -> usize { zoom() as usize }
/// Icons view: icon size, tile width and height per zoom step.
fn grid_icon() -> i32 { [36, 44, 52, 72, 96][zi()] }
pub fn tile_w() -> i32 { grid_icon() + 52 }
pub fn tile_h() -> i32 { grid_icon() + 60 }
/// Details view row height / icon / text size.
fn row_hd() -> i32 { [30, 34, 38, 46, 56][zi()] }
fn row_icon() -> i32 { [16, 19, 22, 28, 34][zi()] }
fn row_px() -> i32 { [12, 13, 14, 15, 16][zi()] }
/// List (compact) view row height / icon.
fn row_hc() -> i32 { [24, 26, 30, 36, 44][zi()] }
fn crow_icon() -> i32 { [14, 16, 18, 24, 30][zi()] }

/// Toolkit theme for widgets drawn on the light Files window.
pub fn theme() -> Theme { mikro_gui::apptheme::theme() }

/// Run `f` with toolkit drawing at the pen's supersample scale (logical coords).
pub fn with_ctx(p: &mut Pen, f: impl FnOnce(&mut DrawCtx)) {
    let s = p.s;
    widget::with_scale(p.c, s, |c| {
        let th = theme();
        let mut ctx = DrawCtx { canvas: c, theme: &th };
        f(&mut ctx);
    });
}

/// Convert a Files rect tuple to a toolkit rect.
pub fn wrect(r: Rect) -> widget::Rect { widget::Rect::new(r.0, r.1, r.2.max(0) as u32, r.3.max(0) as u32) }

// ── Palette (light; mirrors Settings) ────────────────────────────────────────
#[allow(non_snake_case)]
pub fn MAIN_BG() -> u32 { mikro_gui::apptheme::pick(0xFFFFFF, 0x1C1F27) }
#[allow(non_snake_case)]
pub fn SIDEBAR_BG() -> u32 { mikro_gui::apptheme::pick(0xF4F5F9, 0x22252F) }
#[allow(non_snake_case)]
pub fn DETAIL_BG() -> u32 { mikro_gui::apptheme::pick(0xF7F8FB, 0x20232C) }
#[allow(non_snake_case)]
pub fn FG() -> u32 { mikro_gui::apptheme::pick(0x1B2230, 0xE8EAF1) }
#[allow(non_snake_case)]
pub fn MUTED() -> u32 { mikro_gui::apptheme::pick(0x6A7286, 0x9AA0B2) }
#[allow(non_snake_case)]
pub fn FAINT() -> u32 { mikro_gui::apptheme::pick(0x9AA1B2, 0x6E7387) }
#[allow(non_snake_case)]
pub fn DIVIDER() -> u32 { mikro_gui::apptheme::pick(0xE3E5EC, 0x323644) }
#[allow(non_snake_case)]
pub fn FIELD_BG() -> u32 { mikro_gui::apptheme::pick(0xF4F5F9, 0x272B36) }
#[allow(non_snake_case)]
pub fn FIELD_BORDER() -> u32 { mikro_gui::apptheme::pick(0xE3E5EC, 0x383C4A) }
#[allow(non_snake_case)]
pub fn BTN2_BG() -> u32 { mikro_gui::apptheme::pick(0xEEF0F5, 0x2D313D) }
#[allow(non_snake_case)]
pub fn HOVER_BG() -> u32 { mikro_gui::apptheme::pick(0xF4F5F9, 0x272A34) }
#[allow(non_snake_case)]
pub fn HEADER() -> u32 { mikro_gui::apptheme::pick(0x8A91A3, 0x8086A0) }
#[allow(non_snake_case)]
pub fn ICONC() -> u32 { mikro_gui::apptheme::pick(0x6A7286, 0x9AA0B2) }
#[allow(non_snake_case)]
pub fn DANGER() -> u32 { mikro_gui::apptheme::pick(0xE5484D, 0xF0605A) }
#[allow(non_snake_case)]
pub fn CARD() -> u32 { mikro_gui::apptheme::pick(0xFFFFFF, 0x252833) }
#[allow(non_snake_case)]
pub fn CHECK_LINE() -> u32 { mikro_gui::apptheme::pick(0xC5CAD6, 0x4A4F60) }

/// Secondary ink (sidebar labels, detail values, icons on buttons).
#[allow(non_snake_case)]
pub fn INK2() -> u32 { mikro_gui::apptheme::pick(0x3A4254, 0xC4C8D4) }
/// Fill of fields / cards that sit on the main background.
#[allow(non_snake_case)]
pub fn FIELD_FILL() -> u32 { mikro_gui::apptheme::pick(0xFFFFFF, 0x1A1D24) }

/// Theme accent (Settings → Theme), loaded from desktop.conf at startup.
pub fn accent() -> u32 { mikro_gui::design::color::accent() }

/// Blend `a` toward `b` by `t`/256.
pub fn mix(a: u32, b: u32, t: u32) -> u32 {
    let ch = |s: u32| {
        let x = (a >> s) & 0xFF;
        let y = (b >> s) & 0xFF;
        ((x * (256 - t) + y * t) >> 8) << s
    };
    ch(16) | ch(8) | ch(0)
}
/// Row / tile selection tint: a light wash of the accent.
pub fn sel_bg() -> u32 { mix(MAIN_BG(), accent(), if mikro_gui::apptheme::dark() { 70 } else { 34 }) }
/// Slightly stronger tint (active sidebar place, toggled toolbar button).
pub fn active_bg() -> u32 { mix(MAIN_BG(), accent(), if mikro_gui::apptheme::dark() { 90 } else { 44 }) }

// ── Layout ───────────────────────────────────────────────────────────────────
pub const SIDEBAR_W: i32 = 210;
pub const DETAIL_W: i32 = 260;
/// Menu bar (File Edit View Go Help) and tab strip, above everything else.
pub const MENUBAR_H: i32 = 30;
pub const TABBAR_H: i32 = 38;
pub const TOP: i32 = MENUBAR_H + TABBAR_H;
pub const TOPBAR_H: i32 = TOP + 116; // breadcrumb (14) + toolbar (46..80) + column header (~94)
pub const STATUS_H: i32 = 30;
pub const BANNER_H: i32 = 44; // Trash banner (Restore / Empty Trash)
const TB_Y: i32 = TOP + 46;
const CRUMB_Y: i32 = TOP + 14;

pub fn main_x() -> i32 { SIDEBAR_W }
pub fn main_r() -> i32 { if show_detail() { vw() - DETAIL_W } else { vw() } }
pub fn detail_x() -> i32 { main_r() }
pub fn list_bottom() -> i32 { (vh() - STATUS_H).max(TOPBAR_H + 40) }
pub fn list_top(st: &State) -> i32 { TOPBAR_H + panel_h(st) + if st.in_trash() { BANNER_H } else { 0 } }
/// Height of the search filter row (shown while searching).
pub const FILTER_H: i32 = 44;
pub fn panel_h(st: &State) -> i32 { if st.search_panel() { FILTER_H } else { 0 } }
/// Column-header baseline (below the filter row when it shows).
fn hdr_y(st: &State) -> i32 { TOPBAR_H - 22 + panel_h(st) }

// ── Search filter row ────────────────────────────────────────────────────────
const FILTER_Y: i32 = TOP + 90;
pub enum FilterHit { Scope(bool), Chip(usize), Clear }
fn scope_rect(sub: bool) -> Rect { (main_x() + 18 + if sub { 104 } else { 0 }, FILTER_Y, 104, 30) }
pub fn filter_chip_rect(i: usize) -> Rect {
    let x0 = main_x() + 18 + 2 * 104 + 12;
    let ws = [124, 124, 150];
    let mut x = x0;
    for k in 0..i { x += ws[k] + 8; }
    (x, FILTER_Y, ws[i.min(2)], 30)
}
fn clear_rect() -> Rect { let r = filter_chip_rect(2); (r.0 + r.2 + 8, FILTER_Y, 64, 30) }
pub fn filter_at(st: &State, x: i32, y: i32) -> Option<FilterHit> {
    if !st.search_panel() || y < FILTER_Y || y >= FILTER_Y + 30 { return None; }
    for sub in [false, true] { if hit(scope_rect(sub), x, y) { return Some(FilterHit::Scope(sub)); } }
    for i in 0..3 { if hit(filter_chip_rect(i), x, y) && filter_chip_rect(i).0 + filter_chip_rect(i).2 <= main_r() { return Some(FilterHit::Chip(i)); } }
    if hit(clear_rect(), x, y) && clear_rect().0 + clear_rect().2 <= main_r() { return Some(FilterHit::Clear); }
    None
}

pub type Rect = (i32, i32, i32, i32);
pub fn hit(r: Rect, x: i32, y: i32) -> bool { x >= r.0 && x < r.0 + r.2 && y >= r.1 && y < r.1 + r.3 }

pub fn grid_cols() -> i32 { ((main_r() - main_x() - 24) / tile_w()).max(1) }
fn grid_x0() -> i32 { main_x() + 12 + ((main_r() - main_x() - 24) - grid_cols() * tile_w()) / 2 }

/// Items per visual row (1 in the list views).
pub fn per_row(st: &State) -> usize { if st.view == View::Grid { grid_cols() as usize } else { 1 } }
fn row_h(st: &State) -> i32 {
    match st.view { View::Grid => tile_h(), View::List => row_hd(), View::Compact => row_hc() }
}
/// Fully visible rows (list rows or grid tile-rows).
pub fn rows_visible(st: &State) -> usize { (((list_bottom() - list_top(st)) / row_h(st)).max(1)) as usize }
pub fn total_rows(st: &State) -> usize { let p = per_row(st); (st.vis.len() + p - 1) / p }

/// Rect of the item at visible position `pos`, if it's on screen.
pub fn item_rect(st: &State, pos: usize) -> Option<Rect> {
    let pr = per_row(st);
    let row = pos / pr;
    if row < st.scroll || row >= st.scroll + rows_visible(st) + 1 { return None; }
    let y = list_top(st) + (row - st.scroll) as i32 * row_h(st);
    if y >= list_bottom() { return None; }
    if st.view == View::Grid {
        let col = (pos % pr) as i32;
        Some((grid_x0() + col * tile_w(), y, tile_w(), tile_h()))
    } else {
        Some((main_x() + 12, y, main_r() - main_x() - 24, row_h(st)))
    }
}

fn checkbox_rect(st: &State, r: Rect) -> Rect {
    match st.view {
        View::Grid => (r.0 + 8, r.1 + 6, 18, 18),
        // The compact list has no checkbox column (Ctrl/Shift+click select).
        View::Compact => (r.0 - 1000, r.1, 0, 0),
        View::List => (r.0 + 10, r.1 + (r.3 - 18) / 2, 18, 18),
    }
}

/// Item under the pointer: `(visible position, clicked its checkbox)`.
pub fn item_at(st: &State, x: i32, y: i32) -> Option<(usize, bool)> {
    if x < main_x() || x >= main_r() || y < list_top(st) || y >= list_bottom() { return None; }
    let pr = per_row(st);
    let row = st.scroll + ((y - list_top(st)) / row_h(st)) as usize;
    let col = if st.view == View::Grid {
        let c = (x - grid_x0()) / tile_w();
        if x < grid_x0() || c >= pr as i32 { return None; }
        c as usize
    } else { 0 };
    let pos = row * pr + col;
    if pos >= st.vis.len() { return None; }
    let r = item_rect(st, pos)?;
    if !hit(r, x, y) { return None; }
    let cb = checkbox_rect(st, r);
    let on_cb = hit((cb.0 - 5, cb.1 - 5, cb.2 + 10, cb.3 + 10), x, y);
    Some((pos, on_cb))
}

/// Toolbar buttons, right to left. `List` = Details, `Compact` = List.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tb { More, Preview, List, Compact, Grid, NewFolder, NewFile }
const TBS: [Tb; 7] = [Tb::More, Tb::Preview, Tb::List, Tb::Compact, Tb::Grid, Tb::NewFolder, Tb::NewFile];
pub fn tb_rect(i: usize) -> Rect { (main_r() - 18 - 34 - i as i32 * 40, TB_Y, 34, 34) }
pub fn tb_index(tb: Tb) -> usize { TBS.iter().position(|&t| t == tb).unwrap_or(0) }
pub fn tb_at(x: i32, y: i32) -> Option<Tb> {
    (0..TBS.len()).find(|&i| hit(tb_rect(i), x, y)).map(|i| TBS[i])
}
/// Tooltip text for a toolbar button.
pub fn tb_tip(tb: Tb) -> &'static str {
    match tb {
        Tb::More => tr("files.tip.more"),
        Tb::Preview => tr("files.show_preview"),
        Tb::List => tr("files.view_details"),
        Tb::Compact => tr("files.view_compact"),
        Tb::Grid => tr("files.view_icons"),
        Tb::NewFolder => tr("files.tip.new_folder"),
        Tb::NewFile => tr("files.tip.new_file"),
    }
}
pub fn search_rect() -> Rect {
    let x = main_x() + 18;
    (x, TB_Y, (tb_rect(TBS.len() - 1).0 - 10 - x).max(0), 34)
}

/// Back / forward / up buttons left of the breadcrumb.
pub fn nav_rect(k: usize) -> Rect { (main_x() + 12 + k as i32 * 30, CRUMB_Y - 7, 26, 26) }
pub fn nav_at(x: i32, y: i32) -> Option<usize> { (0..3).find(|&k| hit(nav_rect(k), x, y)) }
fn crumbs_x() -> i32 { main_x() + 12 + 3 * 30 + 8 }

/// The breadcrumb row (click empty space there to type a location).
pub fn crumb_row(x: i32, y: i32) -> bool {
    x >= crumbs_x() && x < main_r() && y >= CRUMB_Y - 8 && y < CRUMB_Y + 22
}
/// The editable location field (replaces the breadcrumb while editing).
pub fn loc_rect() -> Rect { (crumbs_x() - 6, CRUMB_Y - 9, (main_r() - crumbs_x() - 12).max(40), 30) }

/// Trash banner buttons: (Restore, Empty Trash).
pub fn banner_rects(st: &State) -> (Rect, Rect) {
    let y = TOPBAR_H + panel_h(st) + 6;
    let empty = (main_r() - 18 - 140, y, 140, 32);
    ((empty.0 - 8 - 110, y, 110, 32), empty)
}

/// Detail-pane action buttons for a single selection: open, rename, copy, more.
pub fn detail_btn_rect(st: &State, i: usize) -> Rect {
    let cx = detail_x() + DETAIL_W / 2;
    (cx - 85 + i as i32 * 50, TOP + 176 + detail_shift(st), 40, 34)
}
/// Detail-pane buttons for a multi-selection: Copy, Cut, Trash/Delete.
pub fn detail_multi_rect(_st: &State, i: usize) -> Rect { (detail_x() + 20, TOP + 176 + i as i32 * 44, DETAIL_W - 40, 34) }
/// Height of the preview box at the top of the pane.
const PREV_H: i32 = 168;
/// Extra room the pane's preview box takes over the plain icon.
fn detail_shift(st: &State) -> i32 {
    let sel = st.selected();
    if sel.len() == 1 {
        let e = &st.entries[sel[0]];
        if look::previewable(&e.name, e.is_dir) { return PREV_H - 64 + 8; }
    }
    0
}

/// Clickable breadcrumb segment.
pub struct Crumb {
    pub x: i32,
    pub w: i32,
    pub label: String,
    pub path: String,
}

/// Lay out the breadcrumb for `cwd`, collapsing leading segments into "…"
/// when the path is too wide.
pub fn crumbs(p: &mut Pen, cwd: &str) -> Vec<Crumb> {
    let mut parts: Vec<(String, String)> = Vec::new();
    parts.push((String::from(tr("files.place.root")), String::from("/")));
    let mut acc = String::new();
    for s in cwd.split('/').filter(|s| !s.is_empty()) {
        acc.push('/');
        acc.push_str(s);
        parts.push((String::from(s), acc.clone()));
    }
    let avail = main_r() - crumbs_x() - 18;
    let widths: Vec<i32> = parts.iter().map(|(l, _)| p.measure(l, 13)).collect();
    let total = |skip: usize| -> i32 {
        let mut t = widths[0];
        if skip > 0 { t += 22 + p_ellipsis_w(); }
        for w in &widths[1 + skip..] { t += 22 + w; }
        t
    };
    let mut skip = 0;
    while skip + 2 < parts.len() && total(skip) > avail { skip += 1; }
    let mut out = Vec::new();
    let mut x = crumbs_x();
    for (i, (l, path)) in parts.into_iter().enumerate() {
        if i >= 1 && i <= skip {
            if i == skip {
                let w = p_ellipsis_w();
                out.push(Crumb { x, w, label: String::from("…"), path });
                x += w + 22;
            }
            continue;
        }
        let w = widths[i];
        out.push(Crumb { x, w, label: l, path });
        x += w + 22;
    }
    out
}
fn p_ellipsis_w() -> i32 { 14 }

pub fn crumb_at(p: &mut Pen, cwd: &str, x: i32, y: i32) -> Option<String> {
    if y < CRUMB_Y - 6 || y >= CRUMB_Y + 22 { return None; }
    crumbs(p, cwd).into_iter().find(|c| x >= c.x - 4 && x < c.x + c.w + 4).map(|c| c.path)
}

/// Menu-bar entry under the pointer (spans recorded at render).
pub fn menubar_at(st: &State, x: i32, y: i32) -> Option<usize> {
    if y < 0 || y >= MENUBAR_H { return None; }
    st.bar_x.iter().position(|&(bx, bw)| x >= bx - 8 && x < bx + bw + 8)
}

pub enum TabHit { Tab(usize), Close(usize), New }
fn tab_w(st: &State) -> i32 {
    let n = st.tabs.len().max(1) as i32;
    ((vw() - 24 - 40) / n).clamp(80, 220)
}
pub fn tab_rect(st: &State, i: usize) -> Rect { (10 + i as i32 * tab_w(st), MENUBAR_H + 5, tab_w(st) - 4, TABBAR_H - 5) }
fn tab_close_rect(st: &State, i: usize) -> Rect { let r = tab_rect(st, i); (r.0 + r.2 - 24, r.1 + (r.3 - 18) / 2, 18, 18) }
fn tab_new_rect(st: &State) -> Rect { (10 + st.tabs.len() as i32 * tab_w(st) + 2, MENUBAR_H + 8, 28, 26) }
pub fn tab_at(st: &State, x: i32, y: i32) -> Option<TabHit> {
    if y < MENUBAR_H || y >= TOP { return None; }
    for i in 0..st.tabs.len() {
        if st.tabs.len() > 1 && hit(tab_close_rect(st, i), x, y) { return Some(TabHit::Close(i)); }
        if hit(tab_rect(st, i), x, y) { return Some(TabHit::Tab(i)); }
    }
    if st.tabs.len() < crate::app::MAX_TABS && hit(tab_new_rect(st), x, y) { return Some(TabHit::New); }
    None
}

/// Details-view column header under the pointer (click to sort).
pub fn header_at(st: &State, x: i32, y: i32) -> Option<SortKey> {
    let hy = hdr_y(st);
    if st.view != View::List || y < hy - 6 || y >= hy + 22 || x < main_x() || x >= main_r() { return None; }
    if x >= col_mod_x() - 6 { return Some(SortKey::Modified); }
    if x >= col_size_x() - 6 { return Some(SortKey::Size); }
    if wide_list() && x >= col_type_x() - 6 { return Some(SortKey::Type); }
    if x >= main_x() + 70 { return Some(SortKey::Name); }
    None
}

// ── Quick Look geometry ──────────────────────────────────────────────────────
pub fn look_rect() -> Rect {
    let (w, h) = ((vw() * 82 / 100).clamp(320.min(vw() - 16), 1100), (vh() * 84 / 100).clamp(240.min(vh() - 16), 900));
    ((vw() - w) / 2, (vh() - h) / 2, w, h)
}
pub fn look_close_rect() -> Rect { let r = look_rect(); (r.0 + r.2 - 44, r.1 + 12, 30, 30) }
pub fn look_open_rect() -> Rect { let r = look_rect(); (r.0 + r.2 - 44 - 10 - 96, r.1 + 12, 96, 30) }

/// Sidebar row index (into `st.places`, then quick places) at y.
pub fn sidebar_at(st: &State, x: i32, y: i32) -> Option<usize> {
    if x >= SIDEBAR_W || y < TOP { return None; }
    let mut yy = TOP + 40;
    for i in 0..st.places.len() {
        if i == st.n_main_places { yy += 12 + 22; }
        if y >= yy - 4 && y < yy + 26 { return Some(i); }
        yy += 34;
    }
    None
}

// ── Context menu geometry ────────────────────────────────────────────────────
pub const MENU_W: i32 = 256;
const MENU_ITEM_H: i32 = 30;
const MENU_SEP_H: i32 = 9;
const MENU_PAD: i32 = 6;

pub fn menu_height(m: &Menu) -> i32 {
    MENU_PAD * 2 + m.items.iter().map(|it| MENU_ITEM_H + if it.sep_before { MENU_SEP_H } else { 0 }).sum::<i32>()
}
pub fn menu_rect(m: &Menu) -> Rect {
    let h = menu_height(m);
    let x = m.x.min(vw() - MENU_W - 8).max(8);
    let y = if m.y + h > vh() - 8 { (m.y - h).max(8) } else { m.y };
    (x, y, MENU_W, h)
}
pub fn menu_item_at(m: &Menu, x: i32, y: i32) -> Option<usize> {
    let r = menu_rect(m);
    if !hit(r, x, y) { return None; }
    let mut yy = r.1 + MENU_PAD;
    for (i, it) in m.items.iter().enumerate() {
        if it.sep_before { yy += MENU_SEP_H; }
        if y >= yy && y < yy + MENU_ITEM_H { return Some(i); }
        yy += MENU_ITEM_H;
    }
    None
}

// ── Modal geometry ───────────────────────────────────────────────────────────
// Properties card: title block, info rows, the 3×3 permission grid, the owner
// row (editable uid for root), a result line and Close / Apply.
const PROPS_W: i32 = 480;
const PROW_H: i32 = 22;
const PGRID_H: i32 = 26;

pub fn modal_rect(st: &State) -> Rect {
    let (w, h) = match &st.modal {
        Modal::None | Modal::Look(_) | Modal::Help => (0, 0),
        Modal::Props(pr) => (PROPS_W.min(vw() - 16), 304 + PROW_H * pr.rows.len() as i32),
    };
    ((vw() - w) / 2, ((vh() - h) / 2 - 10).max(4), w, h)
}

/// Top of the permission grid (its header row).
fn props_grid_y(st: &State) -> i32 {
    let r = modal_rect(st);
    let n = match &st.modal { Modal::Props(pr) => pr.rows.len() as i32, _ => 0 };
    r.1 + 22 + 68 + n * PROW_H + 8
}
fn props_col_x(st: &State, bit: usize) -> i32 { modal_rect(st).0 + 24 + 120 + bit as i32 * 84 }
/// Checkbox for class `cls` (0 owner, 1 group, 2 others) × `bit` (0 r, 1 w, 2 x).
pub fn props_cb_rect(st: &State, cls: usize, bit: usize) -> Rect {
    let y = props_grid_y(st) + PGRID_H * (cls as i32 + 1);
    (props_col_x(st, bit), y - 2, 18, 18)
}
/// Mode bit toggled by checkbox (`cls`, `bit`).
pub fn props_bit(cls: usize, bit: usize) -> u32 { 1 << ((2 - cls as u32) * 3 + (2 - bit as u32)) }
fn props_owner_y(st: &State) -> i32 { props_grid_y(st) + PGRID_H * 4 + 4 }
/// The root-only uid field.
pub fn props_uid_rect(st: &State) -> Rect { (modal_rect(st).0 + 24 + 120, props_owner_y(st) - 7, 92, 30) }

/// Modal buttons: (rect, id) where id 0 = close / cancel, 1 = apply.
pub fn modal_buttons(st: &State) -> Vec<(Rect, u8)> {
    let r = modal_rect(st);
    let by = r.1 + r.3 - 54;
    let ok = (r.0 + r.2 - 20 - 112, by, 112, 34);
    match st.modal {
        Modal::None | Modal::Look(_) | Modal::Help => Vec::new(),
        Modal::Props(_) => alloc::vec![((ok.0 - 10 - 112, by, 112, 34), 0), (ok, 1)],
    }
}

// ── Icons ────────────────────────────────────────────────────────────────────
pub struct Icons {
    pub home: Image,
    pub document: Image,
    pub download: Image,
    pub folder: Image,
    pub drive: Image,
    pub trash: Image,
    pub star: Image,
    pub picture: Image,
    pub search: Image,
    pub view_list: Image,
    pub view_grid: Image,
    pub view_columns: Image,
    pub dots: Image,
    pub edit: Image,
    pub copy: Image,
    pub external: Image,
    pub plus: Image,
    pub check: Image,
}

fn dec(path: &[u8]) -> Image {
    sys::read_file_all(path)
        .and_then(|b| image::svg::decode_size(&b, 40).ok())
        .unwrap_or_else(|| Image::new(1, 1))
}

pub fn load_icons() -> Icons {
    Icons {
        home: dec(b"/etc/system/assets/icons/home.svg\0"),
        document: dec(b"/etc/system/assets/icons/document.svg\0"),
        download: dec(b"/etc/system/assets/icons/download.svg\0"),
        folder: dec(b"/etc/system/assets/icons/folder-flat.svg\0"),
        drive: dec(b"/etc/system/assets/icons/drive.svg\0"),
        trash: dec(b"/etc/system/assets/icons/trash.svg\0"),
        star: dec(b"/etc/system/assets/icons/star.svg\0"),
        picture: dec(b"/etc/system/assets/icons/picture.svg\0"),
        search: dec(b"/etc/system/assets/icons/search.svg\0"),
        view_list: dec(b"/etc/system/assets/icons/view-list.svg\0"),
        view_grid: dec(b"/etc/system/assets/icons/view-grid.svg\0"),
        view_columns: dec(b"/etc/system/assets/icons/view-columns.svg\0"),
        dots: dec(b"/etc/system/assets/icons/dots.svg\0"),
        edit: dec(b"/etc/system/assets/icons/edit.svg\0"),
        copy: dec(b"/etc/system/assets/icons/copy.svg\0"),
        external: dec(b"/etc/system/assets/icons/external.svg\0"),
        plus: dec(b"/etc/system/assets/icons/plus.svg\0"),
        check: dec(b"/etc/system/assets/icons/check.svg\0"),
    }
}

/// Sidebar icon ids (see `Place::icon`).
pub const I_HOME: u8 = 0;
pub const I_DOC: u8 = 1;
pub const I_DL: u8 = 2;
pub const I_APP: u8 = 3;
pub const I_SYS: u8 = 4;
pub const I_TRASH: u8 = 5;
pub const I_STAR: u8 = 6;

fn place_icon(ic: &Icons, id: u8) -> &Image {
    match id {
        I_HOME => &ic.home,
        I_DOC => &ic.document,
        I_DL => &ic.download,
        I_APP => &ic.folder,
        I_TRASH => &ic.trash,
        I_STAR => &ic.star,
        _ => &ic.drive,
    }
}

// ── Supersampled drawing pen (logical 1× coords) ─────────────────────────────
// All layout is computed left-to-right; in a right-to-left locale the pen
// mirrors every x on the way to the canvas, and `main.rs` mirrors pointer x
// on the way in (`lx`), so drawing and hit-testing share one geometry.
// Image / icon artwork and digit order are never flipped.

/// Pointer x (logical window px) → layout x: identity in LTR, mirrored in RTL.
/// Its own inverse, so it also maps a layout x back to the window.
pub fn lx(x: i32) -> i32 { if i18n::is_rtl() { vw() - 1 - x } else { x } }
/// A layout rect → where it is on screen (toolkit widgets get real bounds).
pub fn screen_rect(r: Rect) -> Rect { if i18n::is_rtl() { (vw() - r.0 - r.2, r.1, r.2, r.3) } else { r } }

pub struct Pen<'a> {
    pub c: &'a mut Canvas,
    pub s: i32,
    /// Mirror x (RTL). Cleared temporarily for content that keeps its own
    /// direction (file text previews).
    pub flip: bool,
}
impl<'a> Pen<'a> {
    pub fn new(c: &'a mut Canvas, s: i32) -> Pen<'a> { Pen { c, s, flip: i18n::is_rtl() } }
    /// Canvas x of the span `[x, x+w)` (canvas px, `w` canvas px).
    fn cx(&self, x: i32, w: i32) -> i32 { if self.flip { vw() * self.s - x * self.s - w } else { x * self.s } }
    /// Canvas x of a point.
    fn px(&self, x: i32) -> i32 { if self.flip { (vw() - x) * self.s } else { x * self.s } }
    pub fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, col: u32) {
        let w = (w * self.s).max(0);
        self.c.fill_rect(self.cx(x, w), y * self.s, w as u32, (h * self.s).max(0) as u32, col);
    }
    pub fn rrect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, col: u32) {
        let w = (w * self.s).max(0);
        self.c.fill_round_rect_aa(self.cx(x, w), y * self.s, w as u32, (h * self.s).max(0) as u32, (r * self.s).max(0) as u32, col);
    }
    /// Translucent fill (`argb`).
    pub fn alpha_rect(&mut self, r: Rect, argb: u32) {
        let w = (r.2 * self.s).max(0);
        self.c.fill_rect_alpha(self.cx(r.0, w), r.1 * self.s, w as u32, (r.3 * self.s).max(0) as u32, argb);
    }
    /// Soft drop shadow under a rounded card.
    pub fn shadow(&mut self, r: Rect, radius: i32, dy: i32, spread: i32, alpha: u32) {
        let s = self.s;
        let w = (r.2 * s).max(0);
        self.c.soft_shadow_round(self.cx(r.0, w), r.1 * s, w as u32, (r.3 * s).max(0) as u32, (radius * s) as u32, dy * s, spread * s, alpha);
    }
    pub fn clip(&mut self, r: Rect) {
        let w = (r.2 * self.s).max(0);
        self.c.set_clip(self.cx(r.0, w), r.1 * self.s, w as u32, (r.3 * self.s).max(0) as u32);
    }
    /// `img` scaled into (x, y, w, h); the picture itself is never mirrored.
    pub fn blit(&mut self, x: i32, y: i32, w: i32, h: i32, img: &Image, tint: Option<u32>) {
        let w = (w * self.s).max(1);
        self.c.blit_image_fit(self.cx(x, w), y * self.s, w as u32, (h * self.s).max(1) as u32, &img.px, img.w, img.h, tint);
    }
    /// Rounded rect with a 1px border.
    pub fn frame(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, fill: u32, border: u32) {
        self.rrect(x, y, w, h, r, border);
        self.rrect(x + 1, y + 1, w - 2, h - 2, (r - 1).max(0), fill);
    }
    /// Anti-aliased line (logical coords, `w` px wide).
    pub fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, w: i32, col: u32) {
        let s = self.s;
        let (a, b) = (self.px(x0), self.px(x1));
        self.c.stroke_line_aa(a, y0 * s, b, y1 * s, (w * s).max(1) as u32, col);
    }
    /// A chevron centred at (cx, cy): `dir` 0 left, 1 right, 2 up, 3 down
    /// (left / right swap in RTL with the rest of the layout).
    pub fn chevron(&mut self, cx: i32, cy: i32, r: i32, dir: u8, col: u32) {
        let (a, b, c) = match dir {
            0 => ((cx + r / 2, cy - r), (cx - r / 2, cy), (cx + r / 2, cy + r)),
            1 => ((cx - r / 2, cy - r), (cx + r / 2, cy), (cx - r / 2, cy + r)),
            2 => ((cx - r, cy + r / 2), (cx, cy - r / 2), (cx + r, cy + r / 2)),
            _ => ((cx - r, cy - r / 2), (cx, cy + r / 2), (cx + r, cy - r / 2)),
        };
        self.line(a.0, a.1, b.0, b.1, 2, col);
        self.line(b.0, b.1, c.0, c.1, 2, col);
    }
    pub fn icon(&mut self, img: &Image, x: i32, y: i32, size: i32, tint: Option<u32>) {
        let d = (size * self.s).max(1);
        self.c.blit_image_fit(self.cx(x, d), y * self.s, d as u32, d as u32, &img.px, img.w, img.h, tint);
    }
    /// Text size `px` (logical) scaled by the system text size (Settings →
    /// Accessibility); identity at 100%.
    pub fn tpx(px: i32) -> i32 { widget::tpx(px.max(1) as u32) as i32 }
    pub fn measure(&mut self, t: &str, px: i32) -> i32 {
        self.c.measure_text_px(t, (Self::tpx(px) * self.s).max(1) as u32) / self.s
    }
    pub fn text(&mut self, x: i32, y: i32, t: &str, col: u32, px: i32) {
        // Larger text sizes grow downward from the same baseline box: shift up
        // by half the growth so labels stay centred in fixed-height rows.
        let grow = Self::tpx(px) - px;
        let size = (Self::tpx(px) * self.s).max(1) as u32;
        // RTL: the text's leading edge sits at the mirrored x (right-aligned).
        let x = if self.flip { let w = self.c.measure_text_px(t, size); self.cx(x, w) } else { x * self.s };
        self.c.draw_text_px(x, (y - grow / 2) * self.s, t, col, size);
    }
    /// Unscaled text (glyph badges: their size is tied to the icon, not the UI text).
    pub fn text_fixed_c(&mut self, cx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.c.measure_text_px(t, (px * self.s).max(1) as u32);
        let cx = self.px(cx);
        self.c.draw_text_px(cx - w / 2, y * self.s, t, col, (px * self.s).max(1) as u32);
    }
    pub fn text_r(&mut self, rx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px);
        self.text(rx - w, y, t, col, px);
    }
    pub fn text_c(&mut self, cx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px);
        self.text(cx - w / 2, y, t, col, px);
    }
    /// Truncate `t` with an ellipsis so it fits within `max_w` logical px.
    pub fn elide(&mut self, t: &str, px: i32, max_w: i32) -> String {
        if self.measure(t, px) <= max_w { return String::from(t); }
        let mut s = String::from(t);
        while !s.is_empty() && self.measure(&(s.clone() + "…"), px) > max_w {
            s.pop();
        }
        s + "…"
    }
    /// Push-button: primary = accent fill + white text, danger = red fill,
    /// secondary = light grey fill + dark text. Radius 10 (as Settings).
    pub fn button(&mut self, r: Rect, label: &str, primary: bool, danger: bool) {
        let (bg, fg) = if danger { (DANGER(), 0xFFFFFF) } else if primary { (accent(), 0xFFFFFF) } else { (BTN2_BG(), FG()) };
        self.rrect(r.0, r.1, r.2, r.3, 10, bg);
        let l = self.elide(label, 13, r.2 - 16);
        self.text_c(r.0 + r.2 / 2, r.1 + (r.3 - 13) / 2 - 1, &l, fg, 13);
    }
    pub fn checkbox(&mut self, r: Rect, on: bool, ic: &Icons) {
        if on {
            self.rrect(r.0, r.1, r.2, r.3, 5, accent());
            self.icon(&ic.check, r.0 + 3, r.1 + 3, r.2 - 6, Some(0xFFFFFF));
        } else {
            self.frame(r.0, r.1, r.2, r.3, 5, FIELD_FILL(), CHECK_LINE());
        }
    }
}

// ── File classification ──────────────────────────────────────────────────────
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    Folder, // SVG folder icon (tinted)
    Image,  // SVG picture icon (tinted)
    Badge,  // colored badge + text glyph
}

pub struct Kind {
    pub glyph: Glyph,
    pub color: u32,
    pub text: &'static str, // badge glyph
    pub dark_text: bool,    // draw the badge glyph in dark ink (light badges)
    pub label: &'static str,
}

pub fn classify(name: &str, is_dir: bool, mode: u32) -> Kind {
    if is_dir {
        return Kind { glyph: Glyph::Folder, color: 0x7C8CF8, text: "", dark_text: false, label: tr("files.kind.folder") };
    }
    match ext_of(name) {
        "html" | "htm" => Kind { glyph: Glyph::Badge, color: 0xE8552D, text: "</>", dark_text: false, label: tr("files.kind.html") },
        "css" => Kind { glyph: Glyph::Badge, color: 0x2D6FE8, text: "#", dark_text: false, label: tr("files.kind.css") },
        "js" => Kind { glyph: Glyph::Badge, color: 0xE8C020, text: "JS", dark_text: true, label: tr("files.kind.js") },
        "json" => Kind { glyph: Glyph::Badge, color: 0x3FA66A, text: "{}", dark_text: false, label: tr("files.kind.json") },
        "md" => Kind { glyph: Glyph::Badge, color: 0x5B708A, text: "M", dark_text: false, label: tr("files.kind.md") },
        "sh" => Kind { glyph: Glyph::Badge, color: 0x3FA66A, text: "$", dark_text: false, label: tr("files.kind.sh") },
        "rs" => Kind { glyph: Glyph::Badge, color: 0xC8673A, text: "Rs", dark_text: false, label: tr("files.kind.rs") },
        "toml" | "conf" | "cfg" | "ini" => Kind { glyph: Glyph::Badge, color: 0x8A6FE8, text: "=", dark_text: false, label: tr("files.kind.config") },
        "ttf" | "otf" => Kind { glyph: Glyph::Badge, color: 0x9B6FE8, text: "Aa", dark_text: false, label: tr("files.kind.font") },
        "txt" | "log" => Kind { glyph: Glyph::Badge, color: 0x6A6E7E, text: "T", dark_text: false, label: tr("files.kind.text") },
        "svg" | "png" | "jpg" | "jpeg" | "bmp" | "ico" | "gif" => Kind { glyph: Glyph::Image, color: 0xD15B9E, text: "", dark_text: false, label: tr("files.kind.image") },
        "pdf" => Kind { glyph: Glyph::Badge, color: 0xD8402F, text: "PDF", dark_text: false, label: tr("files.kind.pdf") },
        "mko" => Kind { glyph: Glyph::Badge, color: 0x2BB3C0, text: "<>", dark_text: false, label: tr("files.kind.bytecode") },
        _ => {
            if mode & 0o111 != 0 {
                Kind { glyph: Glyph::Badge, color: 0x2BB3C0, text: ">_", dark_text: false, label: tr("files.kind.program") }
            } else {
                Kind { glyph: Glyph::Badge, color: 0x8C93A6, text: "", dark_text: false, label: tr("files.kind.file") }
            }
        }
    }
}

pub fn draw_badge(p: &mut Pen, x: i32, y: i32, sz: i32, k: &Kind, ic: &Icons) {
    match k.glyph {
        Glyph::Folder => p.icon(&ic.folder, x, y, sz, Some(k.color)),
        Glyph::Image => p.icon(&ic.picture, x, y, sz, Some(k.color)),
        Glyph::Badge => {
            let r = (sz / 4).max(2);
            p.rrect(x, y, sz, sz, r, k.color);
            if !k.text.is_empty() {
                let gpx = if k.text.len() >= 3 { sz * 7 / 16 } else { sz / 2 };
                let tc = if k.dark_text { 0x1A1A22 } else { 0xFFFFFF };
                p.text_fixed_c(x + sz / 2, y + (sz - gpx) / 2 - gpx / 8, k.text, tc, gpx);
            }
        }
    }
}

// ── Formatting ───────────────────────────────────────────────────────────────
pub fn fmt_size(n: u64) -> String { i18n::fmt().bytes(n) }

/// "Oct 14 14:05" / "14 oct. 14:05" / "١٤ أكتوبر ١٤:٠٥" (UTC). 0 → "—".
pub fn fmt_time(secs: u32) -> String {
    if secs == 0 { return String::from("—"); }
    let d = i18n::DateTime::from_unix(secs as i64);
    let f = i18n::fmt();
    let (day, mo) = (f.int(d.day as i64), f.month_short(d.month));
    let date = if f.loc == i18n::Locale::En { format!("{} {}", mo, day) } else { format!("{} {}", day, mo) };
    date + " " + &f.time(d.hour, d.minute, true)
}

/// Medium date + 24 h time, marked as UTC (localized). 0 → "—".
pub fn fmt_time_full(secs: u32) -> String {
    if secs == 0 { return String::from("—"); }
    let d = i18n::DateTime::from_unix(secs as i64);
    let f = i18n::fmt();
    crate::app::tr2("files.datetime_utc", &f.date_medium(&d), &f.time(d.hour, d.minute, true))
}

/// Localized integer (Arabic-Indic digits in Arabic).
pub fn n(v: usize) -> String { i18n::fmt().int(v as i64) }

/// "1 item" / "N items" style counts: `one` for 1, `many` (with `{}`) otherwise.
pub fn count(v: usize, one: &'static str, many: &'static str) -> String {
    if v == 1 { String::from(tr(one)) } else { trf(many, &n(v)) }
}

pub fn mode_str(mode: u32) -> String {
    let mut s = String::new();
    for sh in [2u32, 1, 0] {
        let bits = (mode >> (sh * 3)) & 0o7;
        s.push(if bits & 4 != 0 { 'r' } else { '-' });
        s.push(if bits & 2 != 0 { 'w' } else { '-' });
        s.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    s
}

pub fn octal(mode: u32) -> String {
    let m = mode & 0o7777;
    let mut s = String::new();
    for sh in [9u32, 6, 3, 0] {
        if sh == 9 && (m >> 9) == 0 { continue; }
        s.push((b'0' + ((m >> sh) & 7) as u8) as char);
    }
    s
}

// ── Render ───────────────────────────────────────────────────────────────────
/// Draw the whole window. While the Properties card is open and the (dimmed)
/// backdrop is already on the canvas, only the card is redrawn — dimming the
/// full 2× canvas is a per-pixel blend we don't want to repeat on every
/// keystroke. Toolkit dialogs (`st.dlg`) dim themselves, so they always get a
/// full frame.
pub fn render(p: &mut Pen, st: &mut State, ic: &Icons) {
    if matches!(st.modal, Modal::Props(_)) && !st.full_redraw && st.dlg.is_none() {
        render_modal(p, st, ic);
        return;
    }
    st.full_redraw = false;
    let (w, h) = (vw(), vh());
    p.rect(0, 0, w, h, MAIN_BG());
    p.rect(0, TOP, SIDEBAR_W, h - TOP, SIDEBAR_BG());
    p.rect(SIDEBAR_W, TOP, 1, h - TOP, DIVIDER());
    if show_detail() {
        p.rect(detail_x(), TOP, DETAIL_W, h - TOP, DETAIL_BG());
        p.rect(detail_x(), TOP, 1, h - TOP, DIVIDER());
    }

    render_menubar(p, st);
    render_tabbar(p, st, ic);
    render_sidebar(p, st, ic);
    render_topbar(p, st, ic);
    if st.in_trash() { render_banner(p, st, ic); }
    render_items(p, st, ic);
    if show_detail() { render_detail(p, st, ic); }
    render_status(p, st);
    if let Some(m) = &st.menu { render_menu(p, m, ic); }
    if matches!(st.modal, Modal::Look(_)) {
        let s = p.s;
        p.c.fill_rect_alpha(0, 0, (w * s) as u32, (h * s) as u32, 0x8C10121A);
        render_look(p, st, ic);
    } else if matches!(st.modal, Modal::Help) {
        let s = p.s;
        p.c.fill_rect_alpha(0, 0, (w * s) as u32, (h * s) as u32, 0x3A1B2230);
        render_help(p);
    } else if !matches!(st.modal, Modal::None) {
        // Subtle dim over the window, then the dialog card.
        let s = p.s;
        p.c.fill_rect_alpha(0, 0, (w * s) as u32, (h * s) as u32, 0x3A1B2230);
        render_modal(p, st, ic);
    } else if st.dlg.is_none() && st.menu.is_none() {
        render_tip(p, st);
    }
    if let Some(d) = st.dlg.as_mut() {
        d.set_bounds(widget::Rect::new(0, 0, w as u32, h as u32));
        with_ctx(p, |ctx| d.draw_overlay(ctx));
    }
}

/// File · Edit · View · Go · Help.
fn render_menubar(p: &mut Pen, st: &mut State) {
    p.rect(0, 0, vw(), MENUBAR_H, SIDEBAR_BG());
    p.rect(0, MENUBAR_H - 1, vw(), 1, DIVIDER());
    let open = st.menu.as_ref().map_or(-1, |m| m.bar);
    let mut x = 14;
    st.bar_x.clear();
    for (i, key) in MENUBAR.iter().enumerate() {
        let label = tr(key);
        let lw = p.measure(label, 13);
        if open == i as i32 {
            p.rrect(x - 8, 4, lw + 16, MENUBAR_H - 8, 6, active_bg());
        }
        p.text(x, (MENUBAR_H - 13) / 2 - 1, label, FG(), 13);
        st.bar_x.push((x, lw));
        x += lw + 22;
    }
}

/// Browser-style tabs: one per open folder, plus "+".
fn render_tabbar(p: &mut Pen, st: &State, ic: &Icons) {
    p.rect(0, MENUBAR_H, vw(), TABBAR_H, SIDEBAR_BG());
    p.rect(0, TOP - 1, vw(), 1, DIVIDER());
    let n = st.tabs.len();
    for i in 0..n {
        let r = tab_rect(st, i);
        let active = i == st.tab;
        if st.drop_hover == Some(DropAt::Tab(i)) {
            p.rrect(r.0, r.1, r.2, r.3, 9, accent());
            p.rrect(r.0 + 2, r.1 + 2, r.2 - 4, r.3 - 4, 7, mix(SIDEBAR_BG(), accent(), 70));
        } else if active {
            // The active tab merges into the window body below it.
            p.rrect(r.0, r.1, r.2, r.3 + 8, 9, MAIN_BG());
            p.rect(r.0 + 4, TOP - 1, r.2 - 8, 1, MAIN_BG());
        } else if i + 1 < n && i + 1 != st.tab {
            p.rect(r.0 + r.2 + 1, r.1 + 8, 1, r.3 - 14, DIVIDER());
        }
        p.icon(&ic.folder, r.0 + 10, r.1 + (r.3 - 16) / 2, 16, Some(if active { accent() } else { ICONC() }));
        let close_w = if n > 1 { 26 } else { 4 };
        let title = st.tab_title(i);
        let t = p.elide(&title, 13, r.2 - 34 - close_w);
        p.text(r.0 + 32, r.1 + (r.3 - 13) / 2 - 1, &t, if active { FG() } else { MUTED() }, 13);
        if n > 1 {
            let c = tab_close_rect(st, i);
            let (cx, cy) = (c.0 + c.2 / 2, c.1 + c.3 / 2);
            let col = if active { MUTED() } else { FAINT() };
            p.line(cx - 4, cy - 4, cx + 4, cy + 4, 1, col);
            p.line(cx + 4, cy - 4, cx - 4, cy + 4, 1, col);
        }
    }
    if n < crate::app::MAX_TABS {
        let r = tab_new_rect(st);
        p.icon(&ic.plus, r.0 + 7, r.1 + 6, 14, Some(MUTED()));
    }
}

fn render_sidebar(p: &mut Pen, st: &State, ic: &Icons) {
    let mut y = TOP + 18;
    p.text(20, y, tr("files.sidebar.locations"), HEADER(), 11);
    y += 22;
    for (i, pl) in st.places.iter().enumerate() {
        if i == st.n_main_places {
            y += 12;
            p.text(20, y, tr("files.sidebar.quick"), HEADER(), 11);
            y += 22;
        }
        let active = st.cwd == pl.path;
        let x = 12;
        if st.drop_hover == Some(DropAt::Place(i)) {
            p.rrect(x, y - 4, SIDEBAR_W - x - 12, 30, 8, accent());
            p.rrect(x + 2, y - 2, SIDEBAR_W - x - 16, 26, 7, mix(SIDEBAR_BG(), accent(), 70));
        } else if active { p.rrect(x, y - 4, SIDEBAR_W - x - 12, 30, 8, active_bg()); }
        let tint = if active { accent() } else { ICONC() };
        let tcol = if active { FG() } else { INK2() };
        p.icon(place_icon(ic, pl.icon), x + 10, y, 19, Some(tint));
        let label = p.elide(tr(pl.label), 14, SIDEBAR_W - x - 52);
        p.text(x + 40, y + 1, &label, tcol, 14);
        y += 34;
    }
}

fn render_topbar(p: &mut Pen, st: &mut State, ic: &Icons) {
    let mx = main_x();
    // Back / forward / up.
    let can = [!st.back.is_empty(), !st.fwd.is_empty(), st.cwd != "/"];
    for k in 0..3 {
        let r = nav_rect(k);
        let hov = hit(r, st.mouse.0, st.mouse.1) && can[k];
        if hov { p.rrect(r.0, r.1, r.2, r.3, 7, HOVER_BG()); }
        let col = if can[k] { INK2() } else { CHECK_LINE() };
        p.chevron(r.0 + r.2 / 2, r.1 + r.3 / 2, 5, [0u8, 1, 2][k], col);
    }
    if let Some(f) = st.loc_edit.as_mut() {
        // Editable location field in place of the breadcrumb.
        f.set_bounds(wrect(screen_rect(loc_rect())));
        with_ctx(p, |ctx| f.draw(ctx));
    } else {
        // Breadcrumb (each segment clickable).
        let cs = crumbs(p, &st.cwd);
        let n = cs.len();
        for (i, c) in cs.iter().enumerate() {
            let last = i + 1 == n;
            p.text(c.x, CRUMB_Y, &c.label, if last { FG() } else { MUTED() }, 13);
            // Separator: points along the reading direction (flips in RTL).
            if !last { p.chevron(c.x + c.w + 11, CRUMB_Y + 7, 4, 1, FAINT()); }
        }
        st.crumb_end = cs.last().map_or(mx, |c| c.x + c.w);
    }

    // Search field.
    let sr = search_rect();
    if sr.2 > 60 {
        if st.search_focus {
            p.frame(sr.0, sr.1, sr.2, sr.3, 10, FIELD_FILL(), accent());
        } else {
            p.frame(sr.0, sr.1, sr.2, sr.3, 10, FIELD_BG(), FIELD_BORDER());
        }
        p.icon(&ic.search, sr.0 + 10, sr.1 + 8, 18, Some(MUTED()));
        let tx = sr.0 + 36;
        let maxw = sr.2 - 46;
        if st.search.is_empty() && !st.search_focus {
            let ph = trf("files.search_in", fsops::base_name(&st.cwd));
            let ph = p.elide(&ph, 13, maxw);
            p.text(tx, sr.1 + 9, &ph, FAINT(), 13);
        } else {
            // The editable query: caret, selection, scrolled to the caret.
            let r = wrect(screen_rect((tx - 2, sr.1 + 4, maxw + 4, sr.3 - 8)));
            let col = mikro_gui::widget::EditColors::new(FG(), FAINT(), accent());
            let (focused, s, px) = (st.search_focus, p.s, Pen::tpx(13) as u32);
            widget::with_scale(p.c, s, |c| st.search_ed.draw(c, r, px, &col, focused));
        }
    }

    // Toolbar toggles.
    for (i, tb) in TBS.iter().enumerate() {
        let r = tb_rect(i);
        let on = match tb {
            Tb::List => st.view == View::List,
            Tb::Grid => st.view == View::Grid,
            Tb::Compact => st.view == View::Compact,
            Tb::Preview => st.show_preview,
            Tb::More => st.menu.as_ref().map_or(false, |m| m.from_toolbar),
            Tb::NewFolder | Tb::NewFile => false,
        };
        let hov = st.tip == Some(Tip::Tb(*tb));
        if on { p.rrect(r.0, r.1, r.2, r.3, 9, active_bg()); } else if hov { p.rrect(r.0, r.1, r.2, r.3, 9, HOVER_BG()); }
        let tint = if on { accent() } else { ICONC() };
        match tb {
            Tb::NewFolder | Tb::NewFile => {
                // Folder / document with a small "+" badge.
                let img = if *tb == Tb::NewFolder { &ic.folder } else { &ic.document };
                p.icon(img, r.0 + 7, r.1 + 7, 18, Some(tint));
                p.rrect(r.0 + 19, r.1 + 19, 11, 11, 6, MAIN_BG());
                p.icon(&ic.plus, r.0 + 20, r.1 + 20, 9, Some(accent()));
            }
            Tb::Preview => {
                // A window with its right-hand pane.
                let (x, y) = (r.0 + 8, r.1 + 9);
                p.frame(x, y, 18, 16, 3, if on { active_bg() } else { MAIN_BG() }, tint);
                p.rect(x + 11, y + 1, 1, 14, tint);
                p.rect(x + 12, y + 1, 5, 14, tint);
            }
            _ => {
                let img = match tb { Tb::List => &ic.view_columns, Tb::Compact => &ic.view_list, Tb::Grid => &ic.view_grid, _ => &ic.dots };
                p.icon(img, r.0 + 8, r.1 + 8, 18, Some(tint));
            }
        }
    }

    if st.search_panel() { render_filter_row(p, st); }

    // Column header (list view).
    let hy = hdr_y(st);
    if st.view == View::List {
        // Sortable column headers: the active one is darker with an arrow.
        let mut cols: Vec<(i32, &str, SortKey)> = alloc::vec![(mx + 76, tr("files.col.name"), SortKey::Name)];
        if wide_list() { cols.push((col_type_x(), tr(if st.results { "files.col.location" } else { "files.col.type" }), SortKey::Type)); }
        cols.push((col_size_x(), tr("files.col.size"), SortKey::Size));
        cols.push((col_mod_x(), tr("files.col.modified"), SortKey::Modified));
        for (x, label, key) in cols {
            let active = st.sort == key;
            p.text(x, hy, label, if active { FG() } else { HEADER() }, 12);
            if active {
                let lw = p.measure(label, 12);
                p.chevron(x + lw + 9, hy + 7, 3, if st.sort_desc { 3 } else { 2 }, accent());
            }
        }
    } else {
        let label = count(st.vis.len(), "files.item_one", "files.items");
        p.text(mx + 20, hy, &label, HEADER(), 12);
    }
    p.rect(mx + 16, hy + 21, (main_r() - mx) - 28, 1, DIVIDER());
}

/// Scope toggle, Kind / Size / Modified chips, Clear, and the result count.
fn render_filter_row(p: &mut Pen, st: &State) {
    use crate::search::{DATE_LABELS, KIND_LABELS, SIZE_LABELS};
    // Scope: segmented control.
    let a = scope_rect(false);
    let b = scope_rect(true);
    p.frame(a.0 - 3, a.1 - 3, a.2 + b.2 + 6, a.3 + 6, 10, FIELD_BG(), FIELD_BORDER());
    for (r, sub, label) in [(a, false, tr("files.scope_here")), (b, true, tr("files.scope_sub"))] {
        let on = st.search_rec == sub;
        if on { p.rrect(r.0, r.1, r.2, r.3, 8, accent()); }
        let l = p.elide(label, 12, r.2 - 12);
        p.text_c(r.0 + r.2 / 2, r.1 + 8, &l, if on { 0xFFFFFF } else { MUTED() }, 12);
    }
    let vals = [(KIND_LABELS[st.filters.kind as usize], "files.filter_kind"), (SIZE_LABELS[st.filters.size as usize], "files.filter_size"), (DATE_LABELS[st.filters.date as usize], "files.filter_date")];
    let cur = [st.filters.kind, st.filters.size, st.filters.date];
    for i in 0..3 {
        let r = filter_chip_rect(i);
        if r.0 + r.2 > main_r() - 8 { break; }
        let on = cur[i] != 0;
        if on { p.frame(r.0, r.1, r.2, r.3, 15, mix(MAIN_BG(), accent(), 40), accent()); } else { p.frame(r.0, r.1, r.2, r.3, 15, MAIN_BG(), FIELD_BORDER()); }
        let text = crate::app::tr2("files.filter_chip", tr(vals[i].1), tr(vals[i].0));
        let t = p.elide(&text, 12, r.2 - 30);
        p.text(r.0 + 12, r.1 + 8, &t, if on { FG() } else { MUTED() }, 12);
        p.chevron(r.0 + r.2 - 14, r.1 + 15, 3, 3, if on { accent() } else { FAINT() });
    }
    let c = clear_rect();
    if c.0 + c.2 <= main_r() - 8 && (st.filters.active() || !st.search.is_empty() || st.search_rec) {
        p.text_c(c.0 + c.2 / 2, c.1 + 8, tr("files.clear"), accent(), 12);
    }
    if st.results {
        let mut t = count(st.vis.len(), "files.result_one", "files.results");
        if st.results_truncated { t = t + " · " + tr("files.results_limit"); }
        let room = main_r() - (c.0 + c.2) - 24;
        if room > 60 {
            let t = p.elide(&t, 11, room);
            p.text_r(main_r() - 18, c.1 + 9, &t, FAINT(), 11);
        }
    }
}

/// The list has room for the Type column.
fn wide_list() -> bool { main_r() - main_x() >= 560 }
fn col_type_x() -> i32 { main_r() - 290 }
fn col_size_x() -> i32 { main_r() - 168 }
fn col_mod_x() -> i32 { main_r() - 92 }
fn name_col_end() -> i32 { if wide_list() { col_type_x() } else { col_size_x() } }

fn render_banner(p: &mut Pen, st: &State, ic: &Icons) {
    let y = TOPBAR_H + panel_h(st);
    p.rect(main_x() + 1, y, main_r() - main_x() - 1, BANNER_H, SIDEBAR_BG());
    p.rect(main_x() + 16, y + BANNER_H - 1, main_r() - main_x() - 28, 1, DIVIDER());
    p.icon(&ic.trash, main_x() + 20, y + 13, 18, Some(MUTED()));
    p.text(main_x() + 46, y + 14, tr("files.place.trash"), FG(), 13);
    let (rr, er) = banner_rects(st);
    let any = !st.selected().is_empty();
    p.button(rr, tr("files.restore"), false, false);
    if !any { p.alpha_rect(rr, 0x99FBFBFD); }
    p.button(er, tr("files.empty_trash"), false, !st.vis.is_empty());
}

fn render_items(p: &mut Pen, st: &mut State, ic: &Icons) {
    st.thumb_want.clear();
    let mx = main_x();
    let top = list_top(st);
    p.clip((mx, top, main_r() - mx, list_bottom() - top));
    let pr = per_row(st);
    let first = st.scroll * pr;
    let last = (first + (rows_visible(st) + 1) * pr).min(st.vis.len());
    let mut wants: Vec<(String, u64)> = Vec::new();
    for pos in first..last {
        let Some(r) = item_rect(st, pos) else { continue };
        let ei = st.vis[pos];
        let e = &st.entries[ei];
        let marked = st.marked.get(ei).copied().unwrap_or(false);
        let is_cursor = st.cursor == Some(pos);
        let hovered = st.hover == pos as i32;
        let faded = st.is_cut(&e.name);
        let k = classify(&e.name, e.is_dir, e.mode);
        if st.view == View::Grid {
            let (x, y) = (r.0 + 4, r.1 + 4);
            let (w, h) = (r.2 - 8, r.3 - 8);
            if marked { p.rrect(x, y, w, h, 12, sel_bg()); } else if hovered { p.rrect(x, y, w, h, 12, HOVER_BG()); }
            if is_cursor && st.multi() { p.frame(x, y, w, h, 12, if marked { sel_bg() } else { MAIN_BG() }, mix(MAIN_BG(), accent(), 120)); }
            let gi = grid_icon();
            let (ix, iy) = (r.0 + (r.2 - gi) / 2, r.1 + 12);
            let mut drew = false;
            if look::is_image(&e.name) {
                let path = fsops::join_path(&st.cwd, &e.name);
                match st.thumb(&path) {
                    Some(Some(t)) => {
                        draw_image_fit(p, t, ix - 4, iy - 4, gi + 8, gi + 8);
                        drew = true;
                    }
                    Some(None) => {}
                    None => wants.push((path, e.size)),
                }
            }
            if !drew { draw_badge(p, ix, iy, gi, &k, ic); }
            let npx = if zoom() >= 3 { 13 } else { 12 };
            let name = p.elide(fsops::base_name(&e.name), npx, r.2 - 14);
            let ny = r.1 + 12 + gi + 10;
            p.text_c(r.0 + r.2 / 2, ny, &name, if faded { FAINT() } else { FG() }, npx);
            if !e.is_dir { p.text_c(r.0 + r.2 / 2, ny + npx + 4, &fmt_size(e.size), FAINT(), 10); }
            if marked || hovered || st.multi() { p.checkbox(checkbox_rect(st, r), marked, ic); }
        } else if st.view == View::Compact {
            if marked {
                p.rrect(r.0, r.1 + 1, r.2, r.3 - 2, 6, sel_bg());
            } else if hovered {
                p.rrect(r.0, r.1 + 1, r.2, r.3 - 2, 6, HOVER_BG());
            }
            if is_cursor { p.rect(r.0, r.1 + 5, 3, r.3 - 10, accent()); }
            let ci = crow_icon();
            draw_badge(p, r.0 + 12, r.1 + (r.3 - ci) / 2, ci, &k, ic);
            let px = row_px() - 1;
            let sw = if e.is_dir { 0 } else { p.measure(&fmt_size(e.size), 12) + 16 };
            let name = p.elide(fsops::base_name(&e.name), px, r.2 - ci - 36 - sw);
            p.text(r.0 + 12 + ci + 10, r.1 + (r.3 - px) / 2 - 1, &name, if faded { FAINT() } else { FG() }, px);
            if !e.is_dir { p.text_r(r.0 + r.2 - 12, r.1 + (r.3 - 12) / 2 - 1, &fmt_size(e.size), FAINT(), 12); }
        } else {
            if marked {
                p.rrect(r.0, r.1 + 2, r.2, r.3 - 4, 8, sel_bg());
            } else if hovered {
                p.rrect(r.0, r.1 + 2, r.2, r.3 - 4, 8, HOVER_BG());
            }
            let rh = r.3;
            if is_cursor { p.rect(r.0, r.1 + 8, 3, rh - 16, accent()); }
            p.checkbox(checkbox_rect(st, r), marked, ic);
            let ri = row_icon();
            draw_badge(p, mx + 44 + (22 - ri) / 2, r.1 + (rh - ri) / 2, ri, &k, ic);
            let px = row_px();
            let name = p.elide(fsops::base_name(&e.name), px, name_col_end() - (mx + 76) - 12);
            if st.results && e.name.contains('/') {
                // Search result: the name, with the folder it is in below.
                let ny = r.1 + (rh - px - 13) / 2;
                p.text(mx + 76, ny, &name, if faded { FAINT() } else { FG() }, px);
                let dir = &e.name[..e.name.rfind('/').unwrap_or(0)];
                let loc = p.elide(dir, 10, name_col_end() - (mx + 76) - 12);
                p.text(mx + 76, ny + px + 2, &loc, FAINT(), 10);
            } else {
                p.text(mx + 76, r.1 + (rh - px) / 2, &name, if faded { FAINT() } else { FG() }, px);
            }
            if wide_list() {
                // Search results: where the item lives instead of its type.
                let loc = if st.results { fsops::parent_path(&format!("/{}", e.name)) } else { String::new() };
                let kl = p.elide(if st.results { loc.trim_start_matches('/') } else { k.label }, 13, col_size_x() - col_type_x() - 8);
                p.text(col_type_x(), r.1 + (rh - 13) / 2, &kl, MUTED(), 13);
            }
            if !e.is_dir { p.text(col_size_x(), r.1 + (rh - 13) / 2, &fmt_size(e.size), MUTED(), 13); }
            p.text(col_mod_x(), r.1 + (rh - 13) / 2, &fmt_time(e.mtime), MUTED(), 13);
        }
    }
    // A drag hovering a folder: outline it as the drop target.
    if let Some(DropAt::Item(pos)) = st.drop_hover {
        if let Some(r) = item_rect(st, pos) {
            let col = accent();
            p.rrect(r.0, r.1 + 1, r.2, r.3 - 2, 9, col);
            p.rrect(r.0 + 2, r.1 + 3, r.2 - 4, r.3 - 6, 7, mix(MAIN_BG(), col, 50));
            let ei = st.vis[pos];
            let name = String::from(fsops::base_name(&st.entries[ei].name));
            let k = classify(&name, true, 0);
            if st.view == View::Grid {
                let gi = grid_icon();
                draw_badge(p, r.0 + (r.2 - gi) / 2, r.1 + 12, gi, &k, ic);
                let n = p.elide(&name, 12, r.2 - 14);
                p.text_c(r.0 + r.2 / 2, r.1 + 12 + gi + 10, &n, FG(), 12);
            } else {
                let ri = if st.view == View::List { row_icon() } else { crow_icon() };
                let ix = if st.view == View::List { main_x() + 44 } else { r.0 + 12 };
                draw_badge(p, ix, r.1 + (r.3 - ri) / 2, ri, &k, ic);
                let n = p.elide(&name, row_px(), r.2 - 120);
                let tx = if st.view == View::List { main_x() + 76 } else { r.0 + 22 + ri };
                p.text(tx, r.1 + (r.3 - row_px()) / 2, &n, FG(), row_px());
            }
        }
    }
    p.c.clear_clip();
    // Decode from the top of the window down (popped from the end).
    wants.reverse();
    st.thumb_want = wants;
    if st.vis.is_empty() {
        let msg = if let Some(e) = &st.load_err {
            e.as_str()
        } else if !st.search.is_empty() {
            tr("files.empty.no_matches")
        } else if st.in_trash() {
            tr("files.empty.trash")
        } else {
            tr("files.empty.folder")
        };
        p.text_c((mx + main_r()) / 2, (top + list_bottom()) / 2 - 8, msg, FAINT(), 14);
    }
    // Scroll indicator.
    let tr_ = total_rows(st);
    let rv = rows_visible(st);
    if tr_ > rv {
        let track = list_bottom() - top - 8;
        let th = (track * rv as i32 / tr_ as i32).max(24);
        let ty = top + 4 + (track - th) * st.scroll as i32 / (tr_ - rv) as i32;
        p.rrect(main_r() - 8, ty, 4, th, 2, CHECK_LINE());
    }
}

fn render_detail(p: &mut Pen, st: &mut State, ic: &Icons) {
    let dx = detail_x();
    let cx = dx + DETAIL_W / 2;
    let sel = st.selected();
    if sel.len() > 1 {
        // Multi-selection summary + bulk actions.
        let bytes: u64 = sel.iter().map(|&i| if st.entries[i].is_dir { 0 } else { st.entries[i].size }).sum();
        p.rrect(cx - 34, TOP + 46, 58, 58, 12, active_bg());
        p.icon(&ic.copy, cx - 22, TOP + 58, 34, Some(accent()));
        p.text_c(cx, TOP + 120, &trf("files.n_selected_items", &n(sel.len())), FG(), 16);
        p.text_c(cx, TOP + 146, &trf("files.size_in_files", &fmt_size(bytes)), MUTED(), 12);
        let del = if st.in_trash() { tr("files.delete_forever") } else { tr("files.move_to_trash") };
        for (i, l) in [tr("files.copy"), tr("files.cut"), del].iter().enumerate() {
            p.button(detail_multi_rect(st, i), l, false, i == 2 && st.in_trash());
        }
        if st.in_trash() {
            p.button(detail_multi_rect(st, 3), tr("files.restore"), true, false);
        }
        return;
    }
    if sel.is_empty() {
        // Current folder summary.
        p.icon(&ic.folder, cx - 30, TOP + 56, 60, Some(mix(MAIN_BG(), accent(), 110)));
        let name = p.elide(fsops::base_name(&st.cwd), 16, DETAIL_W - 40);
        p.text_c(cx, TOP + 130, &name, FG(), 16);
        p.text_c(cx, TOP + 154, &count(st.vis.len(), "files.item_one", "files.items"), MUTED(), 12);
        let hint = p.elide(tr("files.detail.hint"), 12, DETAIL_W - 24);
        p.text_c(cx, TOP + 200, &hint, FAINT(), 12);
        let hints = [
            format!("{}  {}", tr("files.key.space"), tr("files.quick_look")),
            format!("Ctrl+T  {}", tr("files.new_tab")),
            format!("Ctrl+N  {}", tr("files.new_folder")),
            format!("Ctrl+L  {}", tr("files.location")),
            format!("Ctrl+=  {}", tr("files.zoom_in")),
            String::from(tr("files.detail.right_click")),
        ];
        let mut y = TOP + 236;
        for h in hints.iter() {
            let h = p.elide(h, 11, DETAIL_W - 24);
            p.text_c(cx, y, &h, FAINT(), 11);
            y += 20;
        }
        return;
    }
    // One item: a preview box (image / text) or its big icon, then facts.
    let shift = detail_shift(st);
    let ei = sel[0];
    let (name_s, is_dir, size, mode, mtime) = {
        let e = &st.entries[ei];
        (e.name.clone(), e.is_dir, e.size, e.mode, e.mtime)
    };
    let k = classify(&name_s, is_dir, mode);
    if shift > 0 {
        let (bx, by, bw, bh) = (dx + 16, TOP + 16, DETAIL_W - 32, PREV_H);
        p.frame(bx, by, bw, bh, 12, FIELD_FILL(), FIELD_BORDER());
        st.pane_preview();
        match st.preview.as_ref().map(|l| &l.body) {
            Some(Body::Image(img)) => draw_image_fit(p, img, bx + 8, by + 8, bw - 16, bh - 16),
            Some(Body::Text(lines, _)) => {
                // File content keeps its own (left-to-right) layout.
                let x0 = screen_rect((bx, by, bw, bh)).0;
                let flip = core::mem::replace(&mut p.flip, false);
                let mut y = by + 10;
                for l in lines.iter() {
                    if y + 12 > by + bh - 8 { break; }
                    let t = p.elide(l, 10, bw - 20);
                    p.text(x0 + 10, y, &t, INK2(), 10);
                    y += 13;
                }
                p.flip = flip;
            }
            _ => draw_badge(p, cx - 32, by + (bh - 64) / 2, 64, &k, ic),
        }
    } else {
        draw_badge(p, cx - 32, TOP + 40, 64, &k, ic);
    }
    let name = p.elide(fsops::base_name(&name_s), 17, DETAIL_W - 40);
    p.text_c(cx, TOP + 120 + shift, &name, FG(), 17);
    let sub = if is_dir { String::from(k.label) } else { String::from(k.label) + " — " + &fmt_size(size) };
    let sub = p.elide(&sub, 12, DETAIL_W - 24);
    p.text_c(cx, TOP + 146 + shift, &sub, MUTED(), 12);

    for (i, img) in [&ic.external, &ic.edit, &ic.copy, &ic.dots].iter().enumerate() {
        let r = detail_btn_rect(st, i);
        p.rrect(r.0, r.1, r.2, r.3, 10, BTN2_BG());
        p.icon(img, r.0 + (r.2 - 18) / 2, r.1 + 8, 18, Some(INK2()));
    }
    let labels = [tr("common.open"), tr("files.rename"), tr("files.copy"), tr("files.more")];
    for (i, l) in labels.iter().enumerate() {
        let r = detail_btn_rect(st, i);
        let l = p.elide(l, 10, 48);
        p.text_c(r.0 + r.2 / 2, r.1 + r.3 + 4, &l, FAINT(), 10);
    }

    p.rect(dx + 20, TOP + 238 + shift, DETAIL_W - 40, 1, DIVIDER());
    let mut y = TOP + 254 + shift;
    let bottom = list_bottom() + STATUS_H - 20;
    if st.in_trash() {
        let o = st.trash.original(&name_s).unwrap_or_else(|| String::from(tr("files.unknown")));
        detail_row(p, dx, y, tr("files.col.from"), &o); y += 26;
    } else {
        let c = st.cwd.clone();
        detail_row(p, dx, y, tr("files.col.location"), &c); y += 26;
    }
    if y < bottom { detail_row(p, dx, y, tr("files.col.modified"), &fmt_time(mtime)); y += 26; }
    if y < bottom { detail_row(p, dx, y, tr("files.col.type"), k.label); y += 26; }
    if !is_dir && y < bottom { detail_row(p, dx, y, tr("files.col.size"), &fmt_size(size)); y += 26; }
    if y < bottom { detail_row(p, dx, y, tr("files.col.permissions"), &(mode_str(mode) + " (" + &octal(mode) + ")")); }
}

/// Draw `img` scaled to fit (x, y, w, h), centred, keeping its aspect ratio.
fn draw_image_fit(p: &mut Pen, img: &Image, x: i32, y: i32, w: i32, h: i32) {
    if img.w == 0 || img.h == 0 || w <= 0 || h <= 0 { return; }
    let (iw, ih) = (img.w as i64, img.h as i64);
    // Never upscale tiny images past 2x (they'd just blur).
    let fit_w = (w as i64).min(iw * 2);
    let fit_h = (h as i64).min(ih * 2);
    let (dw, dh) = if fit_w * ih <= fit_h * iw { (fit_w, fit_w * ih / iw) } else { (fit_h * iw / ih, fit_h) };
    let (dx, dy) = (x + (w - dw as i32) / 2, y + (h - dh as i32) / 2);
    p.blit(dx, dy, dw as i32, dh as i32, img, None);
}

fn detail_row(p: &mut Pen, dx: i32, y: i32, label: &str, value: &str) {
    p.text(dx + 20, y, label, FAINT(), 12);
    let lw = p.measure(label, 12);
    let val = p.elide(value, 12, DETAIL_W - 52 - lw);
    p.text_r(dx + DETAIL_W - 20, y, &val, INK2(), 12);
}

fn render_status(p: &mut Pen, st: &State) {
    let y = list_bottom();
    p.rect(main_x() + 1, y, main_r() - main_x() - 1, STATUS_H, MAIN_BG());
    p.rect(main_x(), y, main_r() - main_x(), 1, DIVIDER());
    let mut label = count(st.vis.len(), "files.item_one", "files.items");
    if st.hidden_count > 0 && !st.show_hidden { label = label + " · " + &trf("files.status.hidden", &n(st.hidden_count)); }
    if !st.clip.is_empty() {
        let k = if st.clip_cut { "files.status.cut" } else { "files.status.copied" };
        label = label + " · " + &trf(k, &n(st.clip.len()));
    }
    p.text(main_x() + 18, y + 9, &label, MUTED(), 12);
    let lw = p.measure(&label, 12);
    let room = main_r() - main_x() - 54 - lw;
    if let Some(s) = &st.status {
        let t = p.elide(&s.text, 12, room);
        p.text_r(main_r() - 18, y + 9, &t, if s.err { DANGER() } else { 0x2F8F5E }, 12);
    } else {
        let sel = st.selected();
        if !sel.is_empty() {
            let t = if sel.len() == 1 { trf("files.status.one_selected", &st.entries[sel[0]].name) } else { trf("files.status.n_selected", &n(sel.len())) };
            let t = p.elide(&t, 12, room);
            p.text_r(main_r() - 18, y + 9, &t, FAINT(), 12);
        }
    }
}

fn render_menu(p: &mut Pen, m: &Menu, ic: &Icons) {
    let r = menu_rect(m);
    p.shadow(r, 12, 4, 14, 34);
    p.frame(r.0, r.1, r.2, r.3, 12, CARD(), FIELD_BORDER());
    let mut y = r.1 + MENU_PAD;
    for (i, it) in m.items.iter().enumerate() {
        if it.sep_before {
            p.rect(r.0 + 12, y + 4, r.2 - 24, 1, DIVIDER());
            y += MENU_SEP_H;
        }
        if m.sel == i as i32 && it.enabled {
            p.rrect(r.0 + 6, y + 1, r.2 - 12, MENU_ITEM_H - 2, 7, sel_bg());
        }
        let col = if !it.enabled { FAINT() } else if it.act == Act::DeleteForever || it.act == Act::EmptyTrash { DANGER() } else { FG() };
        if it.check {
            p.icon(&ic.check, r.0 + 14, y + 8, 14, Some(accent()));
        }
        let hw = if it.hint.is_empty() { 0 } else { p.measure(it.hint, 11) + 12 };
        let label = p.elide(it.label, 13, r.2 - 36 - 14 - hw);
        p.text(r.0 + 36, y + (MENU_ITEM_H - 13) / 2 - 1, &label, col, 13);
        if !it.hint.is_empty() { p.text_r(r.0 + r.2 - 14, y + (MENU_ITEM_H - 11) / 2, it.hint, FAINT(), 11); }
        y += MENU_ITEM_H;
    }
}

/// Hover tooltip bubble (toolkit `Tooltip` look: dark pill, white text).
fn render_tip(p: &mut Pen, st: &State) {
    let Some(t) = st.tip else { return };
    if !st.tip_shown { return; }
    let (text, a): (&str, Rect) = match t {
        Tip::Tb(tb) => (tb_tip(tb), tb_rect(tb_index(tb))),
        Tip::Loc => (tr("files.tip.location"), (st.mouse.0 - 10, CRUMB_Y - 8, 20, 30)),
    };
    let px = 12;
    let th = Pen::tpx(px);
    let tw = p.measure(text, px);
    let (w, h) = (tw + 20, th + 12);
    let x = (a.0 + a.2 / 2 - w / 2).clamp(4, (vw() - w - 4).max(4));
    let mut y = a.1 + a.3 + 6;
    if y + h > vh() - 4 { y = a.1 - h - 6; }
    p.shadow((x, y, w, h), 8, 3, 8, 50);
    p.rrect(x, y, w, h, 8, 0x2B2D3A);
    p.text(x + 10, y + 6 + (th - px) / 2, text, 0xFFFFFF, px);
}

fn render_modal(p: &mut Pen, st: &mut State, ic: &Icons) {
    let r = modal_rect(st);
    let gy = props_grid_y(st);
    let oy = props_owner_y(st);
    let uid_r = props_uid_rect(st);
    let cbs: Vec<(Rect, bool)> = match &st.modal {
        Modal::Props(pr) => (0..3).flat_map(|c| (0..3).map(move |b| (c, b))).map(|(c, b)| (props_cb_rect(st, c, b), pr.new_mode & props_bit(c, b) != 0)).collect(),
        _ => Vec::new(),
    };
    let buttons = modal_buttons(st);
    let col_x: Vec<i32> = (0..3).map(|b| props_col_x(st, b)).collect();
    let Modal::Props(pr) = &mut st.modal else { return };
    p.frame(r.0, r.1, r.2, r.3, 14, CARD(), FIELD_BORDER());
    let (x, y, w) = (r.0 + 24, r.1 + 22, r.2 - 48);
    let k = &pr.kind;
    draw_badge(p, x, y - 2, 40, k, ic);
    let t = p.elide(&pr.title, 17, w - 56);
    p.text(x + 54, y, &t, FG(), 17);
    p.text(x + 54, y + 24, k.label, MUTED(), 12);
    p.rect(x, y + 56, w, 1, DIVIDER());
    let mut ry = y + 68;
    for (label, val) in &pr.rows {
        let l = p.elide(label, 12, 112);
        p.text(x, ry, &l, FAINT(), 12);
        let v = p.elide(val, 12, w - 120);
        p.text(x + 120, ry, &v, FG(), 12);
        ry += PROW_H;
    }

    // Permission grid: header, then owner / group / others × read / write / execute.
    p.text(x, gy, tr("files.props.permissions"), FAINT(), 12);
    for (b, key) in ["files.props.read", "files.props.write", "files.props.exec"].iter().enumerate() {
        let l = p.elide(tr(key), 11, 80);
        p.text_c(col_x[b] + 9, gy + 1, &l, HEADER(), 11);
    }
    let summary = mode_str(pr.new_mode) + "  (" + &octal(pr.new_mode) + ")";
    p.text_r(x + w, gy, &summary, if pr.new_mode & 0o777 != pr.mode & 0o777 { accent() } else { MUTED() }, 12);
    for (c, key) in ["files.props.class_owner", "files.props.class_group", "files.props.class_other"].iter().enumerate() {
        let l = p.elide(tr(key), 12, 112);
        p.text(x, gy + PGRID_H * (c as i32 + 1), &l, FG(), 12);
    }
    for (cr, on) in &cbs { p.checkbox(*cr, *on, ic); }

    // Owner: editable uid for root, read-only otherwise.
    p.text(x, oy, tr("files.props.owner"), FAINT(), 12);
    if let Some(f) = pr.uid_field.as_mut() {
        f.set_bounds(wrect(screen_rect(uid_r)));
        with_ctx(p, |ctx| f.draw(ctx));
        let nm = p.elide(&pr.owner, 12, x + w - (uid_r.0 + uid_r.2 + 12));
        p.text(uid_r.0 + uid_r.2 + 12, oy, &nm, MUTED(), 12);
    } else {
        let nm = p.elide(&pr.owner, 12, w - 120);
        p.text(x + 120, oy, &nm, FG(), 12);
    }
    if let Some((msg, err)) = &pr.result {
        let m = p.elide(msg, 12, w);
        p.text(x, oy + 28, &m, if *err { DANGER() } else { 0x2F8F5E }, 12);
    }
    let dirty = pr.dirty();
    for (br, id) in buttons {
        if id == 0 {
            p.button(br, tr("common.close"), false, false);
        } else {
            p.button(br, tr("common.apply"), true, false);
            if !dirty { p.alpha_rect(br, 0x88FFFFFF); }
        }
    }
}

/// Quick Look (Space): a large preview of the cursor item over a dark scrim.
fn render_look(p: &mut Pen, st: &State, ic: &Icons) {
    let Modal::Look(lk) = &st.modal else { return };
    let r = look_rect();
    p.shadow(r, 16, 8, 28, 60);
    p.frame(r.0, r.1, r.2, r.3, 16, CARD(), FIELD_BORDER());

    // Header: icon, name, facts, Open + close.
    let name = String::from(fsops::base_name(&lk.path));
    let entry = st.entries.iter().find(|e| e.name == name);
    let (is_dir, size, mode) = entry.map_or((false, 0, 0), |e| (e.is_dir, e.size, e.mode));
    let k = classify(&name, is_dir, mode);
    draw_badge(p, r.0 + 18, r.1 + 15, 26, &k, ic);
    let facts = match &lk.body {
        Body::Image(img) => format!("{} · {} × {} · {}", k.label, n(img.w as usize), n(img.h as usize), fmt_size(size)),
        Body::Folder(nn) => format!("{} · {}", k.label, count(*nn, "files.item_one", "files.items")),
        _ if is_dir => String::from(k.label),
        _ => format!("{} · {}", k.label, fmt_size(size)),
    };
    let tw = r.2 - 56 - 160;
    let t = p.elide(&name, 15, tw);
    p.text(r.0 + 56, r.1 + 12, &t, FG(), 15);
    let f = p.elide(&facts, 11, tw);
    p.text(r.0 + 56, r.1 + 32, &f, MUTED(), 11);
    p.button(look_open_rect(), tr("common.open"), true, false);
    let c = look_close_rect();
    p.rrect(c.0, c.1, c.2, c.3, 8, BTN2_BG());
    let (ccx, ccy) = (c.0 + c.2 / 2, c.1 + c.3 / 2);
    p.line(ccx - 5, ccy - 5, ccx + 5, ccy + 5, 2, INK2());
    p.line(ccx + 5, ccy - 5, ccx - 5, ccy + 5, 2, INK2());
    p.rect(r.0 + 1, r.1 + 56, r.2 - 2, 1, DIVIDER());

    // Body.
    let (bx, by, bw, bh) = (r.0 + 16, r.1 + 68, r.2 - 32, r.3 - 68 - 34);
    match &lk.body {
        Body::Image(img) => {
            p.rrect(bx, by, bw, bh, 10, SIDEBAR_BG());
            draw_image_fit(p, img, bx + 8, by + 8, bw - 16, bh - 16);
        }
        Body::Text(lines, more) => {
            p.rrect(bx, by, bw, bh, 10, SIDEBAR_BG());
            // File content (with its line-number gutter) stays left-to-right.
            let bx = screen_rect((bx, by, bw, bh)).0;
            let flip = core::mem::replace(&mut p.flip, false);
            let px = 13;
            let lh = 19;
            let mut y = by + 12;
            for (i, l) in lines.iter().enumerate() {
                if y + lh > by + bh - 6 { break; }
                p.text_r(bx + 40, y, &n(i + 1), FAINT(), 11);
                let t = p.elide(l, px, bw - 64);
                p.text(bx + 52, y - 1, &t, FG(), px);
                y += lh;
            }
            if *more && y + lh <= by + bh {
                p.text(bx + 52, y, "…", FAINT(), px);
            }
            p.flip = flip;
        }
        Body::Folder(nn) => {
            let cx = bx + bw / 2;
            p.icon(&ic.folder, cx - 48, by + bh / 2 - 70, 96, Some(0x7C8CF8));
            p.text_c(cx, by + bh / 2 + 36, &count(*nn, "files.item_one", "files.items"), MUTED(), 14);
        }
        Body::None | Body::Error(_) => {
            let cx = bx + bw / 2;
            draw_badge(p, cx - 48, by + bh / 2 - 70, 96, &k, ic);
            let msg = match &lk.body { Body::Error(key) => tr(key), _ => tr("files.no_preview") };
            p.text_c(cx, by + bh / 2 + 40, msg, MUTED(), 13);
        }
    }
    p.text_c(r.0 + r.2 / 2, r.1 + r.3 - 24, tr("files.look_hint"), FAINT(), 11);
}

/// Help → Keyboard Shortcuts.
fn render_help(p: &mut Pen) {
    // Key names that differ per language are catalog keys themselves.
    let rows: [(&'static str, &'static str); 22] = [
        ("files.key.enter", "common.open"),
        ("files.key.space", "files.quick_look"),
        ("F2", "files.rename"),
        ("files.key.del", "files.move_to_trash"),
        ("Ctrl+C / X / V", "files.shortcut.clipboard"),
        ("Ctrl+A", "files.select_all"),
        ("Ctrl+N", "files.new_folder"),
        ("Ctrl+E", "files.new_file"),
        ("Ctrl+F", "files.shortcut.search"),
        ("Ctrl+L", "files.location"),
        ("Ctrl+T", "files.new_tab"),
        ("Ctrl+W", "files.close_tab"),
        ("Ctrl+Tab", "files.shortcut.next_tab"),
        ("files.key.history", "files.shortcut.history"),
        ("files.key.up", "files.up"),
        ("Ctrl+1 / 2 / 3", "files.shortcut.views"),
        ("Ctrl+= / - / 0", "files.shortcut.zoom"),
        ("Ctrl+H", "files.show_hidden"),
        ("Ctrl+P", "files.props.title"),
        ("F5", "files.refresh"),
        ("F11", "files.full_screen"),
        ("files.key.multi_click", "files.shortcut.multi"),
    ];
    let half = (rows.len() + 1) / 2;
    let w = (vw() - 40).min(720);
    let h = (half as i32) * 26 + 96;
    let (x, y) = ((vw() - w) / 2, ((vh() - h) / 2).max(8));
    p.shadow((x, y, w, h), 14, 6, 20, 50);
    p.frame(x, y, w, h, 14, CARD(), FIELD_BORDER());
    p.text(x + 24, y + 20, tr("files.shortcuts"), FG(), 17);
    let colw = (w - 48) / 2;
    for (i, &(keys, what)) in rows.iter().enumerate() {
        let keys = if keys.starts_with("files.") { tr(keys) } else { keys };
        let (c, r) = ((i / half) as i32, (i % half) as i32);
        let (cx, cy) = (x + 24 + c * colw, y + 60 + r * 26);
        let kw = p.measure(keys, 11) + 14;
        p.rrect(cx, cy - 3, kw, 20, 5, BTN2_BG());
        p.text(cx + 7, cy, keys, INK2(), 11);
        let l = p.elide(tr(what), 12, colw - kw - 20);
        p.text(cx + kw + 10, cy, &l, FG(), 12);
    }
    p.text_c(x + w / 2, y + h - 26, tr("files.help_close"), FAINT(), 11);
}
