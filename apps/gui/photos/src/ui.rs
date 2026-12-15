//! Painting. Everything is drawn straight at window resolution (logical px
//! × the UI scale, no supersampling): thumbnails are cached at exactly
//! their device size and blitted as row copies, which keeps scrolling a
//! large grid smooth under emulation. Rects measured here (menu titles,
//! toolbar tools, filmstrip, banner) are what hit-testing uses.

use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::canvas::Canvas;
use mikro_gui::i18n::{self, is_rtl, mirror_x, tr};
use mikro_gui::icon::{self, Icon};
use mikro_gui::sys;
use mikro_gui::widget::{self, menu_style, tpx, DrawCtx, Widget};

use crate::app::*;
use crate::model::{self, GroupBy};
use crate::thumbs::DecodeErr;

// ── Palette ──────────────────────────────────────────────────────────────────
#[allow(non_snake_case)]
pub fn BG() -> u32 { mikro_gui::apptheme::pick(0xFFFFFF, 0x16181F) }
#[allow(non_snake_case)]
fn TOP_BG() -> u32 { mikro_gui::apptheme::pick(0xF6F7FA, 0x1B1E28) }
#[allow(non_snake_case)]
fn SIDE_BG() -> u32 { mikro_gui::apptheme::pick(0xF1F2F6, 0x1A1C25) }
#[allow(non_snake_case)]
fn VIEW_BG() -> u32 { mikro_gui::apptheme::pick(0xEDEEF2, 0x0F1016) }
#[allow(non_snake_case)]
fn FG() -> u32 { mikro_gui::apptheme::pick(0x1B2230, 0xE8E9F0) }
#[allow(non_snake_case)]
fn MUTED() -> u32 { mikro_gui::apptheme::pick(0x6A7286, 0x9498A8) }
#[allow(non_snake_case)]
fn FAINT() -> u32 { mikro_gui::apptheme::pick(0x9AA1B2, 0x5E6272) }
#[allow(non_snake_case)]
fn ACCENT() -> u32 { mikro_gui::design::color::accent() }
#[allow(non_snake_case)]
fn BTN_BG() -> u32 { mikro_gui::apptheme::pick(0xE8EAF0, 0x272B37) }
#[allow(non_snake_case)]
fn BTN_HOVER() -> u32 { mikro_gui::apptheme::pick(0xDDE0E8, 0x323748) }
#[allow(non_snake_case)]
fn SEL_ROW() -> u32 { mikro_gui::design::mix(SIDE_BG(), ACCENT(), if mikro_gui::apptheme::dark() { 90 } else { 56 }) }
#[allow(non_snake_case)]
fn DIVIDER() -> u32 { mikro_gui::apptheme::pick(0xE2E4EB, 0x262A36) }
#[allow(non_snake_case)]
fn PLACEHOLDER() -> u32 { mikro_gui::apptheme::pick(0xE9EBF0, 0x22252F) }
#[allow(non_snake_case)]
fn CHECK_A() -> u32 { mikro_gui::apptheme::pick(0xE3E5EB, 0x1C1F28) }
#[allow(non_snake_case)]
fn CHECK_B() -> u32 { mikro_gui::apptheme::pick(0xF4F5F8, 0x252935) }
const HEART: u32 = 0xF0436A;
const TIP_BG: u32 = 0x2B2D3A;
const WHITE: u32 = 0xFFFFFF;

/// Scaled text height for base size `px`.
pub fn th(px: i32) -> i32 {
    tpx(px as u32) as i32
}

// ── Pen: logical → device drawing ────────────────────────────────────────────
pub struct Pen<'a> {
    pub c: &'a mut Canvas,
    pub s: i32,
}

impl<'a> Pen<'a> {
    pub fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, col: u32) {
        self.c.fill_rect(x * self.s, y * self.s, (w * self.s).max(0) as u32, (h * self.s).max(0) as u32, col);
    }
    pub fn rr(&mut self, r: R, rad: i32, col: u32) {
        self.c.fill_round_rect_aa(r.x * self.s, r.y * self.s, (r.w * self.s).max(0) as u32, (r.h * self.s).max(0) as u32, (rad * self.s).max(0) as u32, col);
    }
    pub fn alpha(&mut self, r: R, argb: u32) {
        self.c.fill_rect_alpha(r.x * self.s, r.y * self.s, (r.w * self.s).max(0) as u32, (r.h * self.s).max(0) as u32, argb);
    }
    pub fn measure(&mut self, t: &str, px: i32) -> i32 {
        (self.c.measure_text_px(t, (th(px) * self.s).max(1) as u32) + self.s - 1) / self.s
    }
    pub fn text(&mut self, x: i32, y: i32, t: &str, col: u32, px: i32) {
        self.c.draw_text_px(x * self.s, y * self.s, t, col, (th(px) * self.s).max(1) as u32);
    }
    pub fn text_c(&mut self, cx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px);
        self.text(cx - w / 2, y, t, col, px);
    }
    /// Text at the leading edge of `[x, x+w)` (trailing-aligned in RTL).
    pub fn text_lead(&mut self, x: i32, w: i32, y: i32, t: &str, col: u32, px: i32) {
        let tw = self.measure(t, px);
        let tx = if is_rtl() { x + w - tw } else { x };
        self.text(tx, y, t, col, px);
    }
    /// Text at the trailing edge of `[x, x+w)`.
    pub fn text_trail(&mut self, x: i32, w: i32, y: i32, t: &str, col: u32, px: i32) {
        let tw = self.measure(t, px);
        let tx = if is_rtl() { x } else { x + w - tw };
        self.text(tx, y, t, col, px);
    }
    pub fn elide(&mut self, t: &str, px: i32, max_w: i32) -> String {
        if self.measure(t, px) <= max_w {
            return String::from(t);
        }
        let mut s = String::from(t);
        while !s.is_empty() && self.measure(&(s.clone() + "…"), px) > max_w {
            s.pop();
        }
        s + "…"
    }
    pub fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, w: i32, col: u32) {
        let s = self.s;
        self.c.stroke_line_aa(x0 * s, y0 * s, x1 * s, y1 * s, (w * s).max(1) as u32, col);
    }
    pub fn circle(&mut self, cx: i32, cy: i32, r: i32, col: u32) {
        self.c.fill_circle_aa(cx * self.s, cy * self.s, (r * self.s).max(1) as u32, col);
    }
}

// ── Glyphs (logical coordinates, centred in a box) ───────────────────────────

/// A heart filling about `size` px, centred at (cx, cy) (device-precise).
fn heart(p: &mut Pen, cx: i32, cy: i32, size: i32, col: u32) {
    let s = p.s;
    let (cx, cy, size) = (cx * s, cy * s, size * s);
    let r = (size * 27 / 100).max(2);
    let top = cy - size * 18 / 100;
    p.c.fill_circle_aa(cx - r + r / 5, top, r as u32, col);
    p.c.fill_circle_aa(cx + r - r / 5, top, r as u32, col);
    // The lower triangle, row by row.
    let half = r * 2 - r / 5;
    let h = size * 56 / 100;
    for j in 0..h {
        let w = half * (h - j) / h;
        p.c.fill_rect(cx - w, top + j, (2 * w).max(1) as u32, 1, col);
    }
}

/// An outlined heart (not a favorite).
fn heart_outline(p: &mut Pen, cx: i32, cy: i32, size: i32, col: u32, bg: u32) {
    heart(p, cx, cy, size, col);
    let s = p.s;
    // Inner heart in the background colour, slightly smaller and lower.
    let inner = (size - 4) * s;
    let (dcx, dcy) = (cx * s, cy * s + s);
    let r = (inner * 27 / 100).max(1);
    let top = dcy - inner * 18 / 100;
    p.c.fill_circle_aa(dcx - r + r / 5, top, r as u32, bg);
    p.c.fill_circle_aa(dcx + r - r / 5, top, r as u32, bg);
    let half = r * 2 - r / 5;
    let h = inner * 56 / 100;
    for j in 0..h {
        let w = half * (h - j) / h;
        p.c.fill_rect(dcx - w, top + j, (2 * w).max(1) as u32, 1, bg);
    }
}

fn trash_glyph(p: &mut Pen, cx: i32, cy: i32, col: u32) {
    p.rect(cx - 7, cy - 6, 14, 2, col);
    p.rect(cx - 3, cy - 8, 6, 2, col);
    p.rr(R::new(cx - 5, cy - 3, 10, 11), 2, col);
}

fn clock_glyph(p: &mut Pen, cx: i32, cy: i32, col: u32, bg: u32) {
    p.circle(cx, cy, 7, col);
    p.circle(cx, cy, 5, bg);
    p.line(cx, cy, cx, cy - 4, 1, col);
    p.line(cx, cy, cx + 3, cy + 1, 1, col);
}

fn play_glyph(p: &mut Pen, cx: i32, cy: i32, size: i32, col: u32) {
    let s = p.s;
    let (x0, y0, h) = ((cx - size / 2 + 1) * s, (cy - size / 2) * s, size * s);
    for r in 0..h {
        let half = h / 2;
        let len = (if r <= half { r } else { h - r }) * 2 * (size - 2) * s / h.max(1);
        p.c.fill_rect(x0, y0 + r, len.max(1) as u32, 1, col);
    }
}

fn pause_glyph(p: &mut Pen, cx: i32, cy: i32, size: i32, col: u32) {
    p.rect(cx - size / 2 + 1, cy - size / 2, size / 3, size, col);
    p.rect(cx + size / 2 - size / 3, cy - size / 2, size / 3, size, col);
}

/// A chevron pointing left (`left`) or right.
fn chevron(p: &mut Pen, cx: i32, cy: i32, size: i32, left: bool, w: i32, col: u32) {
    let d = if left { 1 } else { -1 };
    p.line(cx + d * size / 3, cy - size / 2, cx - d * size / 3, cy, w, col);
    p.line(cx - d * size / 3, cy, cx + d * size / 3, cy + size / 2, w, col);
}

fn info_glyph(p: &mut Pen, cx: i32, cy: i32, col: u32, bg: u32) {
    p.circle(cx, cy, 8, col);
    p.circle(cx, cy, 6, bg);
    p.rect(cx - 1, cy - 1, 2, 5, col);
    p.rect(cx - 1, cy - 4, 2, 2, col);
}

/// A curved arrow (rotate): an arc drawn as segments plus an arrow head.
fn rotate_glyph(p: &mut Pen, cx: i32, cy: i32, cw: bool, col: u32) {
    // 3/4 circle of radius 6 from angle 300° going round, as 10 segments.
    const PTS: [(i32, i32); 11] = [(5, -3), (6, 0), (5, 3), (3, 5), (0, 6), (-3, 5), (-5, 3), (-6, 0), (-5, -3), (-3, -5), (0, -6)];
    let m = if cw { -1 } else { 1 };
    for k in 0..PTS.len() - 1 {
        let (a, b) = (PTS[k], PTS[k + 1]);
        p.line(cx + m * a.0, cy + a.1, cx + m * b.0, cy + b.1, 1, col);
    }
    // Arrow head at the top end, pointing along the motion.
    let (hx, hy) = (cx, cy - 6);
    p.line(hx, hy, hx - m * 4, hy - 3, 1, col);
    p.line(hx, hy, hx - m * 4, hy + 3, 1, col);
}

fn check_badge(p: &mut Pen, cx: i32, cy: i32) {
    p.circle(cx, cy, 10, WHITE);
    p.circle(cx, cy, 8, ACCENT());
    p.line(cx - 4, cy, cx - 1, cy + 3, 2, WHITE);
    p.line(cx - 1, cy + 3, cx + 4, cy - 3, 2, WHITE);
}

// ── Top level ────────────────────────────────────────────────────────────────

pub fn render(c: &mut Canvas, st: &mut State) {
    let s = us();
    st.want.clear();
    if st.slide.is_some() {
        let mut p = Pen { c, s };
        render_slideshow(&mut p, st);
        render_toast(&mut p, st);
        return;
    }
    {
        let mut p = Pen { c: &mut *c, s };
        p.rect(0, 0, st.ww, st.wh, BG());
        if st.viewer.is_some() {
            render_viewer(&mut p, st);
        } else {
            render_grid(&mut p, st);
            render_sidebar(&mut p, st);
        }
        render_top(&mut p, st);
        render_toast(&mut p, st);
        if st.tip_shown && !st.modal() && st.popup.is_none() {
            if let Some(t) = st.tool_hover {
                if let Some(k) = t.tip() {
                    let sc = t.shortcut();
                    let text = if sc.is_empty() { String::from(tr(k)) } else { alloc::format!("{} ({})", tr(k), sc) };
                    render_tip(&mut p, st, &text);
                }
            }
        }
    }
    if st.popup.is_some() {
        render_popup(c, st);
    }
    if st.confirm.is_open() {
        st.confirm.set_bounds(R::new(0, 0, st.ww, st.wh).wr());
        let theme = mikro_gui::apptheme::theme();
        let confirm = &mut st.confirm;
        widget::with_scale(c, s, |c| {
            let mut ctx = DrawCtx { canvas: c, theme: &theme };
            confirm.draw_overlay(&mut ctx);
        });
    }
    if let Some(d) = st.dialog.as_mut() {
        d.render(c, s, st.ww, st.wh);
    }
}

// ── Top bar: menus, title, tools ─────────────────────────────────────────────

fn tool_w(p: &mut Pen, st: &State, t: Tool) -> i32 {
    match t {
        Tool::Slider => 96,
        Tool::Back => p.measure(&back_label(st), 13) + 30,
        _ => match tool_label(t) {
            Some(k) => p.measure(tr(k), 13) + 24,
            None => 34,
        },
    }
}

fn tool_label(t: Tool) -> Option<&'static str> {
    Some(match t {
        Tool::Import => "photos.import_short",
        Tool::EmptyTrash => "photos.empty_trash",
        Tool::Restore => "photos.restore",
        Tool::DeleteForever => "photos.delete",
        _ => return None,
    })
}

fn back_label(st: &State) -> String {
    st.source_title()
}

fn render_top(p: &mut Pen, st: &mut State) {
    let (ww, tb) = (st.ww, top_h());
    p.rect(0, 0, ww, tb, TOP_BG());
    p.rect(0, tb - 1, ww, 1, DIVIDER());
    // Menu titles from the leading edge.
    st.titles.clear();
    let mut x = 8;
    for k in MENU_TITLES {
        let w = p.measure(tr(k), 14) + 22;
        st.titles.push(R::new(x, 7, w, tb - 14).mir(ww));
        x += w;
    }
    let open = st.popup.as_ref().and_then(|pp| pp.bar).map_or(-1, |b| b as i32);
    let (s, titles, hover) = (p.s, st.titles.clone(), st.title_hover);
    let px14 = tpx(14);
    widget::with_scale(p.c, s, |c| {
        for (i, r) in titles.iter().enumerate() {
            menu_style::draw_bar_title(c, r.wr(), tr(MENU_TITLES[i]), px14, FG(), open == i as i32, open < 0 && hover == i as i32);
        }
    });
    let mut lead_end = x + 6;

    // Tools.
    let viewer = st.viewer.is_some();
    let trash = st.source == Source::Trash;
    let mut lead: Vec<Tool> = Vec::new();
    let mut trail: Vec<Tool> = Vec::new();
    if viewer {
        lead.push(Tool::Back);
        if !trash {
            trail.push(Tool::Fav);
        }
        trail.extend_from_slice(&[Tool::RotL, Tool::RotR, Tool::Info]);
        if trash {
            trail.extend_from_slice(&[Tool::Restore, Tool::DeleteForever]);
        } else {
            trail.extend_from_slice(&[Tool::Trash, Tool::Slideshow]);
        }
    } else {
        if trash {
            if !st.selected().is_empty() {
                trail.extend_from_slice(&[Tool::Restore, Tool::DeleteForever]);
            }
            trail.push(Tool::EmptyTrash);
        } else {
            trail.extend_from_slice(&[Tool::Import, Tool::Slideshow]);
        }
        trail.extend_from_slice(&[Tool::ZoomOut, Tool::Slider, Tool::ZoomIn]);
    }
    st.tools.clear();
    let bh = 32.min(tb - 12);
    let by = (tb - bh) / 2;
    for t in lead {
        let w = tool_w(p, st, t);
        st.tools.push((t, R::new(lead_end, by, w, bh).mir(ww)));
        lead_end += w + 6;
    }
    let mut xr = ww - 12;
    for &t in trail.iter().rev() {
        let w = tool_w(p, st, t);
        xr -= w;
        st.tools.push((t, R::new(xr, by, w, bh).mir(ww)));
        xr -= if matches!(t, Tool::ZoomOut) { 14 } else { 4 };
    }
    let tools = st.tools.clone();
    for (t, r) in tools {
        draw_tool(p, st, t, r);
    }
    // Title centred in the room between the groups.
    let title = match st.viewer.as_ref() {
        Some(v) => String::from(model::base_name(&v.path)),
        None => st.source_title(),
    };
    let half = (ww / 2 - lead_end).min(xr - ww / 2);
    let room = 2 * half - 16;
    if room > 40 {
        let t = p.elide(&title, 14, room);
        p.text_c(ww / 2, (tb - th(14)) / 2, &t, FG(), 14);
    }
}

fn draw_tool(p: &mut Pen, st: &mut State, t: Tool, r: R) {
    let hot = st.tool_hover == Some(t) && st.popup.is_none();
    let enabled = tool_enabled(st, t);
    let fg = if enabled { FG() } else { FAINT() };
    let (cx, cy) = (r.x + r.w / 2, r.y + r.h / 2);
    match t {
        Tool::Slider => {
            st.slider = r;
            let ty = cy - 2;
            p.rr(R::new(r.x + 4, ty, r.w - 8, 4), 2, BTN_HOVER());
            let f = (st.tile - TILE_MIN) as f32 / (TILE_MAX - TILE_MIN) as f32;
            let span = r.w - 8 - 14;
            let off = (f * span as f32) as i32;
            let kx = if is_rtl() { r.x + r.w - 4 - 14 - off } else { r.x + 4 + off };
            let fill = if is_rtl() { R::new(kx + 7, ty, r.x + r.w - 4 - kx - 7, 4) } else { R::new(r.x + 4, ty, kx + 7 - r.x - 4, 4) };
            p.rr(fill, 2, ACCENT());
            p.circle(kx + 7, cy, 8, mikro_gui::apptheme::pick(0xC9CDD8, 0x0B0C10));
            p.circle(kx + 7, cy, 7, WHITE);
        }
        _ => {
            if let Some(k) = tool_label(t) {
                p.rr(r, 8, if hot && enabled { BTN_HOVER() } else { BTN_BG() });
                let col = if t == Tool::DeleteForever && enabled { mikro_gui::apptheme::pick(0xC93636, 0xF0716B) } else { fg };
                p.text_c(cx, cy - th(13) / 2 - 1, tr(k), col, 13);
                return;
            }
            if hot && enabled {
                p.rr(r, 8, BTN_HOVER());
            }
            let bg = if hot && enabled { BTN_HOVER() } else { TOP_BG() };
            match t {
                Tool::Back => {
                    if !hot {
                        p.rr(r, 8, BTN_BG());
                    }
                    let lead = if is_rtl() { r.x + r.w - 14 } else { r.x + 14 };
                    chevron(p, lead, cy, 12, !is_rtl(), 2, fg);
                    let label = back_label(st);
                    let lw = p.measure(&label, 13);
                    let tx = if is_rtl() { r.x + r.w - 24 - lw } else { r.x + 24 };
                    p.text(tx, cy - th(13) / 2 - 1, &label, fg, 13);
                }
                Tool::Slideshow => play_glyph(p, cx, cy, 14, fg),
                Tool::ZoomOut => p.rect(cx - 6, cy - 1, 12, 2, fg),
                Tool::ZoomIn => {
                    p.rect(cx - 6, cy - 1, 12, 2, fg);
                    p.rect(cx - 1, cy - 6, 2, 12, fg);
                }
                Tool::Fav => {
                    let on = st.targets().first().map_or(false, |&i| st.lib.is_favorite(&st.photo(i).path));
                    if on {
                        heart(p, cx, cy + 1, 18, HEART);
                    } else {
                        heart_outline(p, cx, cy + 1, 18, fg, bg);
                    }
                }
                Tool::RotL => rotate_glyph(p, cx, cy + 1, false, fg),
                Tool::RotR => rotate_glyph(p, cx, cy + 1, true, fg),
                Tool::Info => {
                    if st.show_info {
                        p.rr(r, 8, SEL_ROW());
                    }
                    info_glyph(p, cx, cy, fg, if st.show_info { SEL_ROW() } else { bg });
                }
                Tool::Trash => trash_glyph(p, cx, cy, fg),
                _ => {}
            }
        }
    }
}

pub fn tool_enabled(st: &State, t: Tool) -> bool {
    match t {
        Tool::Back | Tool::Slider | Tool::Info => true,
        Tool::Import => st.act_enabled(Act::Import),
        Tool::Slideshow => st.act_enabled(Act::Slideshow),
        Tool::ZoomOut => st.tile > TILE_MIN,
        Tool::ZoomIn => st.tile < TILE_MAX,
        Tool::EmptyTrash => st.act_enabled(Act::EmptyTrash),
        Tool::Restore => st.act_enabled(Act::Restore),
        Tool::DeleteForever => st.act_enabled(Act::DeleteForever),
        Tool::Fav => st.act_enabled(Act::ToggleFav),
        Tool::RotL | Tool::RotR => st.act_enabled(Act::RotR),
        Tool::Trash => st.act_enabled(Act::Trash),
    }
}

// ── Sidebar ──────────────────────────────────────────────────────────────────

fn render_sidebar(p: &mut Pen, st: &mut State) {
    if !st.sidebar_visible() {
        return;
    }
    let t = top_h();
    let sb = R::new(0, t, SIDEBAR_W, st.wh - t).mir(st.ww);
    p.rect(sb.x, sb.y, sb.w, sb.h, SIDE_BG());
    let dx = if is_rtl() { sb.x } else { sb.x + sb.w - 1 };
    p.rect(dx, sb.y, 1, sb.h, DIVIDER());
    let rows = st.side.clone();
    for (i, (side, r)) in rows.iter().enumerate() {
        let hot = st.side_hover == Some(i);
        match side {
            Side::Header(k) => {
                p.text_lead(r.x + 8, r.w - 40, r.y + r.h - th(12) - 6, tr(k), MUTED(), 12);
            }
            Side::NewAlbum => {
                if hot {
                    p.rr(*r, 6, BTN_HOVER());
                }
                let (cx, cy) = (r.x + r.w / 2, r.y + r.h / 2);
                p.rect(cx - 5, cy - 1, 10, 2, MUTED());
                p.rect(cx - 1, cy - 5, 2, 10, MUTED());
            }
            Side::Item(src) => {
                let cur = *src == st.source;
                let drop = st.dnd_over == Some(Some(i));
                if cur {
                    p.rr(*r, 8, SEL_ROW());
                } else if hot || drop {
                    p.rr(*r, 8, BTN_HOVER());
                }
                if drop {
                    let s = p.s;
                    p.c.stroke_round_rect_aa(r.x * s, r.y * s, (r.w * s) as u32, (r.h * s) as u32, (8 * s) as u32, ACCENT());
                }
                let bg = if cur { SEL_ROW() } else if hot || drop { BTN_HOVER() } else { SIDE_BG() };
                let ic = if cur { ACCENT() } else { MUTED() };
                let icx = mirror_x(r.x + 10, 18, r.x, r.w) + 9;
                let cy = r.y + r.h / 2;
                let (label, count) = match src {
                    Source::Library => {
                        icon::draw(Icon::Image, p.c, (icx - 8) * p.s, (cy - 8) * p.s, 16 * p.s, ic);
                        (String::from(tr("photos.library")), Some(st.lib.photos.len()))
                    }
                    Source::Favorites => {
                        heart(p, icx, cy + 1, 15, if cur { HEART } else { ic });
                        (String::from(tr("photos.favorites")), None)
                    }
                    Source::Recents => {
                        clock_glyph(p, icx, cy, ic, bg);
                        (String::from(tr("photos.recents")), None)
                    }
                    Source::Album(path) => {
                        icon::draw(Icon::Folder, p.c, (icx - 8) * p.s, (cy - 8) * p.s, 16 * p.s, ic);
                        let n = st.lib.albums.iter().find(|a| a.path == *path).map(|a| a.count);
                        (String::from(model::base_name(path)), n)
                    }
                    Source::Trash => {
                        trash_glyph(p, icx, cy, ic);
                        (String::from(tr("photos.trash")), None)
                    }
                    Source::Single(path) => (String::from(model::base_name(path)), None),
                };
                let cnt = count.map(|n| i18n::fmt().int(n as i64)).unwrap_or_default();
                let cw = if cnt.is_empty() { 0 } else { p.measure(&cnt, 12) + 10 };
                let lx = r.x + 34;
                let lw = r.w - 34 - 8 - cw;
                let label = p.elide(&label, 13, lw);
                let ty = cy - th(13) / 2 - 1;
                p.text_lead(if is_rtl() { r.x + 8 + cw } else { lx }, lw, ty, &label, FG(), 13);
                if !cnt.is_empty() {
                    p.text_trail(r.x + 8, r.w - 16, cy - th(12) / 2, &cnt, MUTED(), 12);
                }
            }
        }
    }
}

// ── Grid ─────────────────────────────────────────────────────────────────────

fn section_label(st: &State, key: i64) -> String {
    let f = i18n::fmt();
    // Files with no real modification time (mtime 0, e.g. the read-only
    // system pictures) would otherwise group under 1 January 1970.
    const UNDATED_BEFORE: i64 = 20 * 365 * model::DAY; // ~1990
    let start = match st.group_by() {
        GroupBy::Day => key * model::DAY,
        GroupBy::Month => {
            let (y, _) = model::month_of_key(key);
            (y - 1970) * 365 * model::DAY
        }
    };
    if start < UNDATED_BEFORE {
        return String::from(tr("photos.undated"));
    }
    match st.group_by() {
        GroupBy::Day => {
            let today = st.local(sys::vdso_unix_secs()).div_euclid(model::DAY);
            if key == today {
                return String::from(tr("photos.today"));
            }
            if key == today - 1 {
                return String::from(tr("photos.yesterday"));
            }
            let dt = i18n::format::DateTime::from_unix(key * model::DAY);
            f.date_long(&dt)
        }
        GroupBy::Month => {
            let (y, m) = model::month_of_key(key);
            alloc::format!("{} {}", f.month_name(m), f.digits(&alloc::format!("{}", y)))
        }
    }
}

fn render_grid(p: &mut Pen, st: &mut State) {
    let c = st.content();
    let s = p.s;
    p.rect(c.x, c.y, c.w, c.h, BG());
    if st.view.is_empty() {
        render_empty(p, st, c);
        return;
    }
    p.c.set_clip(c.x * s, c.y * s, (c.w * s) as u32, (c.h * s) as u32);
    let scroll = st.scroll as i32;
    let pitch = st.grid.tile + st.grid.gap;
    let dev = (st.grid.tile * s) as u32;
    let secs = st.grid.secs.clone();
    let cols = st.grid.cols;
    for (si, &(sy, start, n)) in secs.iter().enumerate() {
        let top = c.y + sy - scroll;
        let rows = (n as i32 + cols - 1) / cols;
        let bottom = top + st.grid.header_h + rows * pitch;
        if bottom < c.y || top > c.y + c.h {
            continue;
        }
        // Header: the date on the leading side, the count on the trailing.
        let key = st.sections.get(si).map_or(0, |x| x.key);
        let label = section_label(st, key);
        let hx = c.x + st.grid.x0;
        let hw = cols * pitch - st.grid.gap;
        let (hx, hw) = if is_rtl() { (c.x + c.w - SCROLLBAR_W / 2 - st.grid.x0 - hw, hw) } else { (hx, hw) };
        let ly = top + st.grid.header_h - th(16) - 14;
        p.text_lead(hx, hw, ly, &label, FG(), 16);
        let cnt = count_label(n);
        p.text_trail(hx, hw, ly + th(16) - th(12) - 1, &cnt, MUTED(), 12);
        // Visible rows only.
        let body = top + st.grid.header_h;
        let r0 = ((c.y - body) / pitch).max(0);
        let r1 = ((c.y + c.h - body) / pitch).min(rows - 1);
        for r in r0..=r1 {
            for col in 0..cols {
                let j = (r * cols + col) as usize;
                if j >= n {
                    break;
                }
                draw_tile(p, st, start + j, dev);
            }
        }
    }
    // Footer: the total.
    let fy = c.y + st.grid.total_h - scroll + 10;
    if fy < c.y + c.h {
        let mut t = count_label(st.view.len());
        if st.lib.truncated && st.source == Source::Library {
            t = t + " · " + tr("photos.truncated");
        }
        p.text_c(c.x + c.w / 2, fy, &t, MUTED(), 12);
    }
    // Rubber band.
    if let Some(b) = st.band.as_ref() {
        let (x0, x1) = (b.a.0.min(b.b.0), b.a.0.max(b.b.0));
        let (y0, y1) = (b.a.1.min(b.b.1), b.a.1.max(b.b.1));
        let lx = if is_rtl() { c.x + c.w - SCROLLBAR_W / 2 - x1 } else { c.x + x0 };
        let r = R::new(lx, c.y + y0 - scroll, x1 - x0, y1 - y0);
        p.alpha(r, 0x30000000 | (ACCENT() & 0xFFFFFF));
        let col = ACCENT();
        p.rect(r.x, r.y, r.w, 1, col);
        p.rect(r.x, r.y + r.h - 1, r.w, 1, col);
        p.rect(r.x, r.y, 1, r.h, col);
        p.rect(r.x + r.w - 1, r.y, 1, r.h, col);
    }
    // Scrollbar.
    if let Some((_, thumb)) = st.scrollbar() {
        let active = st.drag != Drag::None || (st.scroll - st.scroll_to as f32).abs() > 0.5;
        let col = if active { 0x70000000 } else { 0x40000000 };
        let col = if mikro_gui::apptheme::dark() { col | 0xFFFFFF } else { col };
        let s2 = p.s;
        p.c.fill_round_rect_blend((thumb.x + 2) * s2, thumb.y * s2, ((thumb.w - 4) * s2) as u32, (thumb.h * s2) as u32, (3 * s2) as u32, col);
    }
    p.c.clear_clip();
    if st.dnd_over == Some(None) {
        let s = p.s;
        p.c.stroke_round_rect_aa((c.x + 3) * s, (c.y + 3) * s, ((c.w - 6) * s) as u32, ((c.h - 6) * s) as u32, (10 * s) as u32, ACCENT());
    }
}

fn draw_tile(p: &mut Pen, st: &mut State, vi: usize, dev: u32) {
    let Some(r) = st.item_rect(vi) else { return };
    let s = p.s;
    let (key, gif) = {
        let ph = st.photo(vi);
        (ph.key, model::Format::from_name(&ph.path) == model::Format::Gif)
    };
    let fav = st.source != Source::Trash && st.lib.is_favorite(&st.photo(vi).path);
    if let Some(ti) = st.thumbs.exact(key, dev) {
        let (px, sz) = st.thumbs.tile(ti);
        p.c.blit_rgb(r.x * s, r.y * s, sz, sz, sz, px);
    } else {
        st.want.push(vi);
        if let Some(ti) = st.thumbs.any(key, dev) {
            let (px, sz) = st.thumbs.tile(ti);
            p.c.blit_image_fit(r.x * s, r.y * s, dev, dev, px, sz, sz, None);
        } else {
            p.rect(r.x, r.y, r.w, r.h, PLACEHOLDER());
            if st.thumbs.is_failed(key) {
                let g = (r.w / 3).clamp(16, 48);
                icon::draw(Icon::Image, p.c, (r.x + (r.w - g) / 2) * s, (r.y + (r.h - g) / 2) * s, g * s, FAINT());
            }
        }
    }
    let selected = st.sel.get(vi) == Some(&true);
    if st.hover == Some(vi) && !selected {
        p.alpha(r, 0x1C000000);
    }
    if selected {
        let col = ACCENT();
        p.rect(r.x, r.y, r.w, 3, col);
        p.rect(r.x, r.y + r.h - 3, r.w, 3, col);
        p.rect(r.x, r.y, 3, r.h, col);
        p.rect(r.x + r.w - 3, r.y, 3, r.h, col);
        let bx = if is_rtl() { r.x + 14 } else { r.x + r.w - 14 };
        check_badge(p, bx, r.y + 14);
    } else if st.focus == Some(vi) {
        let col = ACCENT();
        p.rect(r.x, r.y, r.w, 2, col);
        p.rect(r.x, r.y + r.h - 2, r.w, 2, col);
        p.rect(r.x, r.y, 2, r.h, col);
        p.rect(r.x + r.w - 2, r.y, 2, r.h, col);
    }
    if fav && r.w >= 40 {
        let hx = if is_rtl() { r.x + r.w - 13 } else { r.x + 13 };
        heart(p, hx, r.y + r.h - 13, 17, 0x2A2D36);
        heart(p, hx, r.y + r.h - 13, 14, WHITE);
    }
    if gif && r.w >= 60 {
        let w = p.measure("GIF", 10) + 10;
        let h = th(10) + 6;
        let bx = if is_rtl() { r.x + 6 } else { r.x + r.w - 6 - w };
        let br = R::new(bx, r.y + r.h - 6 - h, w, h);
        let s2 = p.s;
        p.c.fill_round_rect_blend(br.x * s2, br.y * s2, (br.w * s2) as u32, (br.h * s2) as u32, (4 * s2) as u32, 0x99000000);
        p.text_c(br.x + w / 2, br.y + 3, "GIF", WHITE, 10);
    }
}

fn render_empty(p: &mut Pen, st: &State, c: R) {
    let (title, body) = match &st.source {
        Source::Library => ("photos.empty_library", "photos.empty_library_hint"),
        Source::Favorites => ("photos.empty_favorites", "photos.empty_favorites_hint"),
        Source::Recents => ("photos.empty_library", "photos.empty_library_hint"),
        Source::Album(_) => ("photos.empty_album", "photos.empty_album_hint"),
        Source::Trash => ("photos.empty_trash_view", "photos.empty_trash_hint"),
        Source::Single(_) => ("photos.unreadable", "photos.empty_library_hint"),
    };
    let cx = c.x + c.w / 2;
    let cy = c.y + c.h / 2 - 40;
    let s = p.s;
    match st.source {
        Source::Favorites => heart(p, cx, cy, 52, FAINT()),
        Source::Trash => {
            trash_glyph(p, cx, cy, FAINT());
        }
        _ => icon::draw(Icon::Image, p.c, (cx - 28) * s, (cy - 28) * s, 56 * s, FAINT()),
    }
    p.text_c(cx, cy + 44, tr(title), FG(), 17);
    p.text_c(cx, cy + 44 + th(17) + 10, tr(body), MUTED(), 13);
    if st.dnd_over == Some(None) {
        p.c.stroke_round_rect_aa((c.x + 3) * s, (c.y + 3) * s, ((c.w - 6) * s) as u32, ((c.h - 6) * s) as u32, (10 * s) as u32, ACCENT());
    }
}

// ── Viewer ───────────────────────────────────────────────────────────────────

/// Draw the viewer's photo into the device rect `(vx, vy, vw, vh)`.
fn draw_photo(p: &mut Pen, st: &mut State, vx: i32, vy: i32, vw: i32, vh: i32, checker: bool) {
    let s = p.s;
    let Some(v) = st.viewer.as_mut() else { return };
    if v.img.is_none() {
        return;
    }
    let (ix, iy, iw, ih, scale) = v.place(vx, vy, vw, vh, s);
    let (ix, iy, iw, ih) = (ix as i32, iy as i32, (iw + 0.5) as i32, (ih + 0.5) as i32);
    p.c.set_clip(vx, vy, vw.max(0) as u32, vh.max(0) as u32);
    if v.has_alpha && checker {
        let x0 = ix.max(vx);
        let y0 = iy.max(vy);
        let x1 = (ix + iw).min(vx + vw);
        let y1 = (iy + ih).min(vy + vh);
        let cs = 10 * s;
        let mut yy = y0;
        while yy < y1 {
            let mut xx = x0;
            while xx < x1 {
                let odd = (((xx - ix) / cs) + ((yy - iy) / cs)) & 1 == 1;
                let w = (cs - (xx - ix) % cs).min(x1 - xx);
                let h = (cs - (yy - iy) % cs).min(y1 - yy);
                p.c.fill_rect(xx, yy, w as u32, h as u32, if odd { CHECK_A() } else { CHECK_B() });
                xx += w;
            }
            yy += cs - (yy - iy) % cs;
        }
    }
    if v.zoom <= 1.0 && iw > 0 && ih > 0 {
        let alpha = v.has_alpha;
        if let Some(d) = v.display(iw as u32, ih as u32) {
            if alpha {
                p.c.blit_image_fit(ix, iy, d.w, d.h, &d.px, d.w, d.h, None);
            } else {
                p.c.blit_rgb(ix, iy, d.w, d.h, d.w, &d.px);
            }
        }
    } else {
        // Zoomed: sample only the visible device pixels (nearest).
        let (rw, rh) = v.rot_size();
        let x0 = ix.max(vx);
        let y0 = iy.max(vy);
        let x1 = (ix + iw).min(vx + vw);
        let y1 = (iy + ih).min(vy + vh);
        if x1 > x0 && y1 > y0 {
            let inv = 1.0 / scale;
            let cols: Vec<u32> = (x0..x1).map(|x| (((x - ix) as f32 + 0.5) * inv) as u32).map(|u| u.min(rw - 1)).collect();
            let mut row = alloc::vec![0u32; (x1 - x0) as usize];
            for y in y0..y1 {
                let vv = ((((y - iy) as f32 + 0.5) * inv) as u32).min(rh - 1);
                for (k, &u) in cols.iter().enumerate() {
                    row[k] = v.sample(u, vv);
                }
                if v.has_alpha {
                    p.c.blit_image(x0, y, row.len() as u32, 1, &row);
                } else {
                    p.c.blit_rgb(x0, y, row.len() as u32, 1, row.len() as u32, &row);
                }
            }
        }
    }
    p.c.clear_clip();
}

fn render_viewer(p: &mut Pen, st: &mut State) {
    let vr = st.view_rect();
    let s = p.s;
    p.rect(vr.x, vr.y, vr.w, vr.h, VIEW_BG());
    let (loading, err, has_img, dims) = match st.viewer.as_ref() {
        Some(v) => (v.need_load, v.err, v.img.is_some(), v.dims),
        None => return,
    };
    if loading {
        p.text_c(vr.x + vr.w / 2, vr.y + vr.h / 2 - th(15) / 2, tr("photos.loading"), MUTED(), 15);
    } else if let Some(e) = err {
        let msg = match e {
            DecodeErr::TooLarge => "photos.too_large",
            DecodeErr::Unreadable => "photos.unreadable",
            DecodeErr::Corrupt => "photos.decode_failed",
        };
        let cy = vr.y + vr.h / 2;
        icon::draw(Icon::Image, p.c, (vr.x + vr.w / 2 - 28) * s, (cy - 80) * s, 56 * s, FAINT());
        p.text_c(vr.x + vr.w / 2, cy - th(15) / 2, tr(msg), FG(), 15);
        if dims.0 > 0 {
            let d = dims_label(dims);
            p.text_c(vr.x + vr.w / 2, cy + th(15), &d, MUTED(), 12);
        }
    } else if has_img {
        draw_photo(p, st, vr.x * s, vr.y * s, vr.w * s, vr.h * s, true);
    }
    // Previous / next (previous on the leading side).
    let idx = st.viewer.as_ref().map_or(0, |v| v.idx);
    let n = st.view.len();
    let cy = vr.y + vr.h / 2;
    let lead = if is_rtl() { vr.x + vr.w - 14 - 40 } else { vr.x + 14 };
    let trail = if is_rtl() { vr.x + 14 } else { vr.x + vr.w - 14 - 40 };
    st.nav_prev = if idx > 0 { R::new(lead, cy - 20, 40, 40) } else { R::default() };
    st.nav_next = if idx + 1 < n { R::new(trail, cy - 20, 40, 40) } else { R::default() };
    let in_view = vr.contains(st.mouse.0, st.mouse.1);
    for (r, back) in [(st.nav_prev, true), (st.nav_next, false)] {
        if r.w == 0 || !in_view {
            continue;
        }
        let hot = r.contains(st.mouse.0, st.mouse.1);
        let s2 = p.s;
        p.c.fill_circle_aa((r.x + 20) * s2, (r.y + 20) * s2, (20 * s2) as u32, if hot { 0xB0000000 } else { 0x70000000 });
        // Chevrons point toward the side they lead to.
        let left = back != is_rtl();
        chevron(p, r.x + 20 + if left { -1 } else { 1 }, r.y + 20, 14, left, 2, WHITE);
    }
    // Rotation banner / GIF pill at the bottom of the view.
    render_banner(p, st, vr);
    render_film(p, st);
    if let Some(ir) = st.info_rect() {
        render_info(p, st, ir);
    }
}

fn dims_label(d: (u32, u32)) -> String {
    let f = i18n::fmt();
    alloc::format!("{} × {}", f.int(d.0 as i64), f.int(d.1 as i64))
}

fn render_banner(p: &mut Pen, st: &mut State, vr: R) {
    st.banner.clear();
    st.gif_pill = R::default();
    let Some(v) = st.viewer.as_ref() else { return };
    let h = th(13) + 18;
    let y = vr.y + vr.h - h - 14;
    if v.rot != 0 && !v.is_animated() && v.img.is_some() {
        let gif = v.format == model::Format::Gif;
        let mut btns: Vec<(Ban, &'static str)> = alloc::vec![(Ban::Revert, "photos.revert"), (Ban::Copy, "photos.save_copy")];
        if !gif {
            btns.push((Ban::Replace, "photos.replace_btn"));
        }
        let label = tr("photos.rotated");
        let lw = p.measure(label, 13);
        let widths: Vec<i32> = btns.iter().map(|(_, k)| p.measure(tr(k), 13) + 22).collect();
        let total = 16 + lw + 14 + widths.iter().sum::<i32>() + 6 * (btns.len() as i32 - 1) + 8;
        let x = vr.x + (vr.w - total) / 2;
        let card = R::new(x, y, total, h);
        let s2 = p.s;
        p.c.fill_round_rect_blend(card.x * s2, card.y * s2, (card.w * s2) as u32, (card.h * s2) as u32, (h / 2 * s2) as u32, 0xE0202330);
        // Laid out in reading order inside the pill.
        let mut cx = 16;
        let lx = mirror_x(x + cx, lw, x, total);
        p.text(lx, y + (h - th(13)) / 2 - 1, label, WHITE, 13);
        cx += lw + 14;
        for (k, &(act, key)) in btns.iter().enumerate() {
            let w = widths[k];
            let r = R::new(mirror_x(x + cx, w, x, total), y + 4, w, h - 8);
            let hot = st.banner_hover == Some(act);
            p.rr(r, (h - 8) / 2, if hot { 0xFF4A4E60 } else { 0xFF363948 });
            p.text_c(r.x + w / 2, r.y + (r.h - th(13)) / 2 - 1, tr(key), WHITE, 13);
            st.banner.push((act, r));
            cx += w + 6;
        }
    } else if v.is_animated() {
        let playing = v.playing;
        let label = tr(if playing { "photos.pause" } else { "photos.play" });
        let lw = p.measure(label, 13);
        let w = 14 + 12 + 8 + lw + 14;
        let x = vr.x + (vr.w - w) / 2;
        let r = R::new(x, y, w, h);
        let hot = r.contains(st.mouse.0, st.mouse.1);
        let s2 = p.s;
        p.c.fill_round_rect_blend(r.x * s2, r.y * s2, (r.w * s2) as u32, (r.h * s2) as u32, (h / 2 * s2) as u32, if hot { 0xF0303446 } else { 0xD0202330 });
        let ix = mirror_x(x + 14, 12, x, w) + 6;
        if playing {
            pause_glyph(p, ix, y + h / 2, 12, WHITE);
        } else {
            play_glyph(p, ix, y + h / 2, 12, WHITE);
        }
        let tx = mirror_x(x + 14 + 12 + 8, lw, x, w);
        p.text(tx, y + (h - th(13)) / 2 - 1, label, WHITE, 13);
        st.gif_pill = r;
    }
}

fn render_film(p: &mut Pen, st: &mut State) {
    let fr = st.film_rect();
    p.rect(fr.x, fr.y, fr.w, fr.h, TOP_BG());
    p.rect(fr.x, fr.y, fr.w, 1, DIVIDER());
    st.film.clear();
    let Some(cur) = st.viewer.as_ref().map(|v| v.idx) else { return };
    let n = st.view.len();
    let pitch = FILM_TILE + 6;
    let per = ((fr.w - 24) / pitch).max(1) as usize;
    let start = cur.saturating_sub(per / 2).min(n.saturating_sub(per));
    let end = (start + per).min(n);
    let total = (end - start) as i32 * pitch - 6;
    let mut x = fr.x + (fr.w - total) / 2;
    let y = fr.y + (fr.h - FILM_TILE) / 2;
    let s = p.s;
    let dev = (FILM_TILE * s) as u32;
    for i in start..end {
        let r = R::new(mirror_x(x, FILM_TILE, fr.x, fr.w), y, FILM_TILE, FILM_TILE);
        let key = st.photo(i).key;
        if let Some(ti) = st.thumbs.exact(key, dev) {
            let (px, sz) = st.thumbs.tile(ti);
            p.c.blit_rgb(r.x * s, r.y * s, sz, sz, sz, px);
        } else {
            st.want.push(i);
            if let Some(ti) = st.thumbs.any(key, dev) {
                let (px, sz) = st.thumbs.tile(ti);
                p.c.blit_image_fit(r.x * s, r.y * s, dev, dev, px, sz, sz, None);
            } else {
                p.rect(r.x, r.y, r.w, r.h, PLACEHOLDER());
            }
        }
        if i == cur {
            let col = ACCENT();
            p.rect(r.x - 2, r.y - 2, r.w + 4, 2, col);
            p.rect(r.x - 2, r.y + r.h, r.w + 4, 2, col);
            p.rect(r.x - 2, r.y, 2, r.h, col);
            p.rect(r.x + r.w, r.y, 2, r.h, col);
        } else if r.contains(st.mouse.0, st.mouse.1) {
            p.alpha(r, 0x30FFFFFF);
        }
        st.film.push((i, r));
        x += pitch;
    }
}

fn render_info(p: &mut Pen, st: &mut State, ir: R) {
    p.rect(ir.x, ir.y, ir.w, ir.h, SIDE_BG());
    let dx = if is_rtl() { ir.x + ir.w - 1 } else { ir.x };
    p.rect(dx, ir.y, 1, ir.h, DIVIDER());
    let Some(v) = st.viewer.as_ref() else { return };
    let ph = st.photo(v.idx).clone();
    let (x, w) = (ir.x + 18, ir.w - 36);
    let mut y = ir.y + 18;
    p.text_lead(x, w, y, tr("photos.info"), FG(), 16);
    y += th(16) + 16;
    let f = i18n::fmt();
    let dt = i18n::format::DateTime::from_unix(st.local(ph.mtime));
    let h24 = mikro_gui::desktop_config::DesktopConfig::load().clock_24h;
    let date = alloc::format!("{} · {}", f.date_long(&dt), f.time(dt.hour, dt.minute, h24));
    let dims = if v.dims.0 > 0 { dims_label(if v.rot & 1 == 1 { (v.dims.1, v.dims.0) } else { v.dims }) } else { String::from("—") };
    let mut rows: Vec<(&'static str, String)> = alloc::vec![
        ("photos.info_name", String::from(ph.name())),
        ("photos.info_date", date),
        ("photos.info_dims", dims),
        ("photos.info_size", f.bytes(ph.size)),
        ("photos.info_kind", String::from(v.format.label())),
        ("photos.info_where", String::from(model::parent_dir(&ph.path))),
    ];
    if let Some(o) = &ph.orig {
        rows.push(("photos.info_from", o.clone()));
    }
    if v.is_animated() {
        rows.push(("photos.info_frames", f.int(v.frames as i64)));
    }
    for (k, val) in rows {
        p.text_lead(x, w, y, tr(k), MUTED(), 12);
        y += th(12) + 4;
        // Long values wrap by characters onto at most three lines.
        let mut rest: &str = &val;
        let mut lines = 0;
        while !rest.is_empty() && lines < 3 {
            let mut cut = rest.len();
            while cut > 0 && p.measure(&rest[..cut], 13) > w {
                cut -= 1;
                while cut > 0 && !rest.is_char_boundary(cut) {
                    cut -= 1;
                }
            }
            if cut == 0 {
                break;
            }
            let line = if lines == 2 && cut < rest.len() { p.elide(rest, 13, w) } else { String::from(&rest[..cut]) };
            p.text_lead(x, w, y, &line, FG(), 13);
            y += th(13) + 3;
            rest = &rest[cut..];
            lines += 1;
        }
        y += 12;
        if y > ir.y + ir.h - 20 {
            break;
        }
    }
}

// ── Slideshow ────────────────────────────────────────────────────────────────

fn render_slideshow(p: &mut Pen, st: &mut State) {
    let (ww, wh) = (st.ww, st.wh);
    p.rect(0, 0, ww, wh, 0x000000);
    let s = p.s;
    let loading = st.viewer.as_ref().map_or(true, |v| v.need_load);
    let err = st.viewer.as_ref().map_or(false, |v| v.err.is_some());
    if loading {
        p.text_c(ww / 2, wh / 2 - th(15) / 2, tr("photos.loading"), 0x8A8E9C, 15);
    } else if err {
        p.text_c(ww / 2, wh / 2 - th(15) / 2, tr("photos.decode_failed"), 0x8A8E9C, 15);
    } else {
        if let Some(v) = st.viewer.as_mut() {
            v.zoom = 1.0;
            v.pan = (0.0, 0.0);
        }
        draw_photo(p, st, 0, 0, ww * s, wh * s, false);
    }
    let now = sys::vdso_uptime_ms();
    let Some(sl) = st.slide.as_ref() else { return };
    if now >= sl.chrome_until && sl.playing {
        st.slide.as_mut().unwrap().btns = [R::default(); 4];
        return;
    }
    let counter = alloc::format!("{} / {}", i18n::fmt().int(sl.pos as i64 + 1), i18n::fmt().int(sl.list.len() as i64));
    let playing = sl.playing;
    let cw = p.measure(&counter, 13);
    let bw = 40;
    let h = 48;
    let w = 12 + 4 * bw + 3 * 4 + 16 + cw + 16;
    let x = (ww - w) / 2;
    let y = wh - h - 28;
    p.c.fill_round_rect_blend(x * s, y * s, (w * s) as u32, (h * s) as u32, (h / 2 * s) as u32, 0xD0202330);
    let mut btns = [R::default(); 4];
    let mut cx = 12;
    for (k, b) in btns.iter_mut().enumerate() {
        *b = R::new(mirror_x(x + cx, bw, x, w), y + 4, bw, h - 8);
        let r = *b;
        if r.contains(st.mouse.0, st.mouse.1) {
            p.rr(r, (h - 8) / 2, 0xFF3A3E50);
        }
        let (mx, my) = (r.x + r.w / 2, r.y + r.h / 2);
        match k {
            0 => chevron(p, mx, my, 14, !is_rtl(), 2, WHITE),
            1 => {
                if playing {
                    pause_glyph(p, mx, my, 14, WHITE)
                } else {
                    play_glyph(p, mx, my, 14, WHITE)
                }
            }
            2 => chevron(p, mx, my, 14, is_rtl(), 2, WHITE),
            _ => {
                p.line(mx - 6, my - 6, mx + 6, my + 6, 2, WHITE);
                p.line(mx + 6, my - 6, mx - 6, my + 6, 2, WHITE);
            }
        }
        cx += bw + 4;
    }
    let tx = mirror_x(x + cx + 12, cw, x, w);
    p.text(tx, y + (h - th(13)) / 2 - 1, &counter, 0xD8DAE2, 13);
    if let Some(sl) = st.slide.as_mut() {
        sl.btns = btns;
    }
}

// ── Popups, toast, tooltip ───────────────────────────────────────────────────

fn style_rows(items: &[MRow]) -> Vec<menu_style::Row<'_>> {
    items
        .iter()
        .map(|r| r.as_ref().map(|m| menu_style::Item { label: m.label.as_str(), hint: m.hint, enabled: m.enabled, check: m.check }))
        .collect()
}

fn render_popup(c: &mut Canvas, st: &mut State) {
    let s = us();
    let (ww, wh) = (st.ww, st.wh);
    let Some(pp) = st.popup.as_mut() else { return };
    let rows = style_rows(&pp.items);
    let w = widget::with_scale(c, s, |c| menu_style::width(c, &rows, 200));
    let h = menu_style::height(&rows);
    let (ax, ay) = pp.at;
    let mut x = match pp.bar {
        // Bar menus open under their title, aligned to its leading edge.
        Some(b) => {
            let t = st.titles.get(b).copied().unwrap_or_default();
            if is_rtl() { t.x + t.w - w } else { t.x }
        }
        None => if is_rtl() { ax - w } else { ax },
    };
    x = x.clamp(4, (ww - w - 4).max(4));
    let mut y = if pp.bar.is_some() { top_h() - 4 } else { ay };
    if y + h > wh - 4 {
        y = (if pp.bar.is_some() { wh - h - 4 } else { ay - h }).max(4);
    }
    pp.card = R::new(x, y, w, h);
    let pal = menu_style::MenuPalette::system(mikro_gui::apptheme::dark());
    let (card, hot) = (pp.card.wr(), pp.hover);
    widget::with_scale(c, s, |c| menu_style::draw(c, card, &rows, hot, &pal));
}

fn render_toast(p: &mut Pen, st: &mut State) {
    let Some((msg, until)) = st.toast.as_ref() else { return };
    if sys::vdso_uptime_ms() >= *until {
        return;
    }
    let w = (p.measure(msg, 13) + 32).min(st.ww - 24);
    let h = th(13) + 18;
    let x = (st.ww - w) / 2;
    let bottom = if st.slide.is_some() { st.wh - 96 } else if st.viewer.is_some() { st.wh - FILM_H - 70 } else { st.wh - 24 };
    let y = bottom - h;
    p.rr(R::new(x, y, w, h), h / 2, TIP_BG);
    let t = p.elide(msg, 13, w - 24);
    p.text_c(x + w / 2, y + (h - th(13)) / 2 - 1, &t, WHITE, 13);
}

fn render_tip(p: &mut Pen, st: &State, text: &str) {
    let w = p.measure(text, 12) + 20;
    let h = th(12) + 12;
    let (mx, my) = st.mouse;
    let x = if is_rtl() { mx - 12 - w } else { mx + 12 };
    let x = x.min(st.ww - w - 4).max(4);
    let y = (my + 22).min(st.wh - h - 4);
    p.rr(R::new(x, y, w, h), 7, TIP_BG);
    p.text(x + 10, y + (h - th(12)) / 2 - 1, text, WHITE, 12);
}
