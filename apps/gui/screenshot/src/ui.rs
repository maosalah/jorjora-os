//! Chrome (top action / tool bar, bottom options bar, empty state, toast,
//! tooltips) and the view renderer.
//!
//! The chrome is laid out once per change by [`layout`] (logical px, already
//! mirrored for right-to-left locales) and both the painter and the hit-
//! tester read that list. The view is rendered per damaged DEVICE rect: the
//! display cache is copied into a scratch buffer, the live overlays (the
//! shape being drawn or moved, the text being typed, the selection, the crop
//! frame) are drawn over it with the pure rasterizer, and the result is
//! blitted into the window canvas. The image is never mirrored.

use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::canvas::Canvas;
use mikro_gui::i18n::{self, is_rtl, tr};
use mikro_gui::icon::{self, Icon};
use mikro_gui::widget::tpx;

use crate::app::{App, Hit, BOT_H, COLORS, TOP_H};
use crate::geom::{self, Rect};
use crate::model::{self, Shape, Tool, TOOLS};
use crate::raster::{self, Target};
use crate::render;

// ── Palette ─────────────────────────────────────────────────────────────────
fn pick(l: u32, d: u32) -> u32 {
    mikro_gui::apptheme::pick(l, d)
}
pub fn bar_bg() -> u32 {
    pick(0xF8F9FB, 0x1B1E28)
}
fn fg() -> u32 {
    pick(0x1B2230, 0xE8E9F0)
}
fn muted() -> u32 {
    pick(0x9AA0AE, 0x5E6272)
}
fn divider() -> u32 {
    pick(0xE1E4EB, 0x262A36)
}
fn btn_bg() -> u32 {
    pick(0xECEEF3, 0x262A36)
}
fn btn_hover() -> u32 {
    pick(0xDFE3EC, 0x323748)
}
fn accent() -> u32 {
    mikro_gui::design::color::accent()
}
pub fn view_bg() -> u32 {
    pick(0xCFD3DB, 0x0E1015)
}
const TIP_BG: u32 = 0x2B2D3A;

/// Scaled text size for base `px`.
fn th(px: i32) -> i32 {
    tpx(px as u32) as i32
}

// ── Pen: logical drawing on a 1× canvas ─────────────────────────────────────
pub struct Pen<'a> {
    pub c: &'a mut Canvas,
    pub s: i32,
}

impl<'a> Pen<'a> {
    pub fn rect(&mut self, r: Rect, col: u32) {
        let s = self.s;
        self.c.fill_rect(r.x * s, r.y * s, (r.w * s).max(0) as u32, (r.h * s).max(0) as u32, col);
    }
    pub fn rrect(&mut self, r: Rect, rad: i32, col: u32) {
        let s = self.s;
        self.c.fill_round_rect_aa(r.x * s, r.y * s, (r.w * s).max(0) as u32, (r.h * s).max(0) as u32, (rad * s).max(0) as u32, col);
    }
    pub fn rrect_blend(&mut self, r: Rect, rad: i32, argb: u32) {
        let s = self.s;
        self.c.fill_round_rect_blend(r.x * s, r.y * s, (r.w * s).max(0) as u32, (r.h * s).max(0) as u32, (rad * s).max(0) as u32, argb);
    }
    pub fn circle(&mut self, cx: i32, cy: i32, r: i32, col: u32) {
        let s = self.s;
        self.c.fill_circle_aa(cx * s, cy * s, (r * s).max(1) as u32, col);
    }
    pub fn measure(&mut self, t: &str, px: i32) -> i32 {
        self.c.measure_text_px(t, (th(px) * self.s).max(1) as u32) / self.s
    }
    pub fn text(&mut self, x: i32, y: i32, t: &str, col: u32, px: i32) {
        self.c.draw_text_px(x * self.s, y * self.s, t, col, (th(px) * self.s).max(1) as u32);
    }
    pub fn text_c(&mut self, cx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px);
        self.text(cx - w / 2, y, t, col, px);
    }
    /// Text centred in `r`.
    pub fn text_in(&mut self, r: Rect, t: &str, col: u32, px: i32) {
        self.text_c(r.x + r.w / 2, r.y + (r.h - th(px)) / 2, t, col, px);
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
}

fn mirror(r: Rect, ww: i32) -> Rect {
    Rect::new(i18n::mirror_x(r.x, r.w, 0, ww), r.y, r.w, r.h)
}

// ── Layout ──────────────────────────────────────────────────────────────────

const TOOL_B: i32 = 34;
const TOOL_GAP: i32 = 2;
const BTN_H: i32 = 32;

/// Show the text-size choice (Text tool, or a text being typed / selected).
fn wants_text_size(app: &App) -> bool {
    app.tool == Tool::Text
        || app.text.is_some()
        || app.sel.and_then(|i| app.doc.annots.get(i)).map_or(false, |a| matches!(a.shape, Shape::Text { .. }))
}

/// Every clickable chrome rect (logical px, mirrored for RTL).
pub fn layout(p: &mut Pen, app: &App) -> Vec<(Rect, Hit)> {
    let (ww, wh) = (app.ww, app.wh);
    let mut v: Vec<(Rect, Hit)> = Vec::new();
    // ── Top bar: Open, Undo, Redo | tools | Save As, Save, Copy.
    let by = (TOP_H - BTN_H) / 2;
    let mut x = 12;
    let ow = p.measure(tr("shot.open"), 13) + 26;
    v.push((Rect::new(x, by, ow, BTN_H), Hit::Open));
    x += ow + 10;
    v.push((Rect::new(x, by, 32, BTN_H), Hit::Undo));
    x += 34;
    v.push((Rect::new(x, by, 32, BTN_H), Hit::Redo));
    x += 32;
    let lead_end = x;
    let mut tx = ww - 12;
    let cw = p.measure(tr("shot.copy"), 13) + 30;
    tx -= cw;
    v.push((Rect::new(tx, by, cw, BTN_H), Hit::Copy));
    tx -= 8;
    let sw = p.measure(tr("common.save"), 13) + 26;
    tx -= sw;
    v.push((Rect::new(tx, by, sw, BTN_H), Hit::Save));
    tx -= 8;
    let aw = p.measure(tr("shot.save_as"), 13) + 26;
    tx -= aw;
    v.push((Rect::new(tx, by, aw, BTN_H), Hit::SaveAs));
    let trail_start = tx;
    let n = TOOLS.len() as i32;
    let gw = n * TOOL_B + (n - 1) * TOOL_GAP + 8;
    let mut gx = ((ww - gw) / 2).max(lead_end + 12);
    if gx + gw > trail_start - 12 {
        gx = (trail_start - 12 - gw).max(lead_end + 12);
    }
    for (i, t) in TOOLS.iter().enumerate() {
        v.push((Rect::new(gx + 4 + i as i32 * (TOOL_B + TOOL_GAP), (TOP_H - TOOL_B) / 2, TOOL_B, TOOL_B), Hit::Tool(*t)));
    }

    // ── Bottom bar: colours, thickness, text size | zoom or crop actions.
    let y0 = wh - BOT_H;
    let cy = y0 + BOT_H / 2;
    let mut x = 14;
    for i in 0..COLORS.len() {
        v.push((Rect::new(x + i as i32 * 28, cy - 13, 26, 26), Hit::Color(i)));
    }
    x += COLORS.len() as i32 * 28 + 16;
    for i in 0..3 {
        v.push((Rect::new(x + i * 36, cy - 14, 36, 28), Hit::Thick(i as usize)));
    }
    x += 3 * 36 + 16;
    if wants_text_size(app) {
        for i in 0..3 {
            v.push((Rect::new(x + i * 36, cy - 14, 36, 28), Hit::TextSize(i as usize)));
        }
    }
    let mut tx = ww - 14;
    if app.crop.is_some() {
        let aw = p.measure(tr("shot.crop_apply"), 13) + 28;
        tx -= aw;
        v.push((Rect::new(tx, cy - 15, aw, 30), Hit::CropApply));
        tx -= 8;
        let cw = p.measure(tr("common.cancel"), 13) + 24;
        tx -= cw;
        v.push((Rect::new(tx, cy - 15, cw, 30), Hit::CropCancel));
    } else {
        let aw = p.measure("100 %", 12) + 22;
        tx -= aw;
        v.push((Rect::new(tx, cy - 14, aw, 28), Hit::Actual));
        let fw = p.measure(tr("shot.fit"), 12) + 22;
        tx -= fw;
        v.push((Rect::new(tx, cy - 14, fw, 28), Hit::Fit));
    }

    // ── Empty state buttons (centred in the view).
    if app.base.is_none() {
        let vy = TOP_H;
        let vh = wh - TOP_H - BOT_H;
        let y = vy + vh / 2 + 48;
        let ow = p.measure(tr("shot.open"), 14) + 36;
        let pw = if app.clip_image { p.measure(tr("shot.paste"), 14) + 36 } else { 0 };
        let total = ow + if pw > 0 { pw + 12 } else { 0 };
        let x0 = (ww - total) / 2;
        v.push((Rect::new(x0, y, ow, 34), Hit::EmptyOpen));
        if pw > 0 {
            v.push((Rect::new(x0 + ow + 12, y, pw, 34), Hit::EmptyPaste));
        }
    }

    if is_rtl() {
        for (r, _) in v.iter_mut() {
            *r = mirror(*r, ww);
        }
    }
    v
}

// ── Chrome painting ─────────────────────────────────────────────────────────

/// Paint the top and bottom bars (and the empty state's view when no image).
pub fn paint_bars(p: &mut Pen, app: &mut App) {
    let (ww, wh) = (app.ww, app.wh);
    p.rect(Rect::new(0, 0, ww, TOP_H), bar_bg());
    p.rect(Rect::new(0, TOP_H - 1, ww, 1), divider());
    p.rect(Rect::new(0, wh - BOT_H, ww, BOT_H), bar_bg());
    p.rect(Rect::new(0, wh - BOT_H, ww, 1), divider());
    // Tools pill.
    let tools: Rect = app.hits.iter().filter(|(_, h)| matches!(h, Hit::Tool(_))).fold(Rect::EMPTY, |a, (r, _)| a.union(*r));
    if !tools.is_empty() {
        p.rrect(tools.inflate(4), 11, btn_bg());
    }
    // Thickness / text size / zoom segment backgrounds.
    for group in [0u8, 1, 2] {
        let g: Rect = app
            .hits
            .iter()
            .filter(|(_, h)| match group {
                0 => matches!(h, Hit::Thick(_)),
                1 => matches!(h, Hit::TextSize(_)),
                _ => matches!(h, Hit::Fit | Hit::Actual),
            })
            .fold(Rect::EMPTY, |a, (r, _)| a.union(*r));
        if !g.is_empty() {
            p.rrect(g, 8, btn_bg());
        }
    }
    let hits = app.hits.clone();
    for (r, h) in hits.iter().copied() {
        paint_hit(p, app, r, h);
    }
    // Size label in the bottom bar (before the trailing controls).
    if app.base.is_some() {
        let f = i18n::fmt();
        let label = match app.crop {
            Some(c) if c.w > 0 && c.h > 0 => alloc::format!("{} × {}", f.int(c.w as i64), f.int(c.h as i64)),
            _ => {
                let (w, h) = app.doc.size();
                alloc::format!("{} × {}", f.int(w as i64), f.int(h as i64))
            }
        };
        let trailing = app
            .hits
            .iter()
            .filter(|(_, h)| matches!(h, Hit::Fit | Hit::Actual | Hit::CropApply | Hit::CropCancel))
            .fold(Rect::EMPTY, |a, (r, _)| a.union(*r));
        let lead = app
            .hits
            .iter()
            .filter(|(_, h)| matches!(h, Hit::Color(_) | Hit::Thick(_) | Hit::TextSize(_)))
            .fold(Rect::EMPTY, |a, (r, _)| a.union(*r));
        let lw = p.measure(&label, 12);
        let y = wh - BOT_H + (BOT_H - th(12)) / 2;
        let (x, room) = if is_rtl() {
            (trailing.x1() + 14, lead.x - trailing.x1() - 28)
        } else {
            (trailing.x - 14 - lw, trailing.x - lead.x1() - 28)
        };
        if room >= lw {
            p.text(x, y, &label, muted_text(), 12);
        }
    }
}

fn muted_text() -> u32 {
    pick(0x6A7286, 0x9498A8)
}

fn paint_hit(p: &mut Pen, app: &mut App, r: Rect, h: Hit) {
    let en = app.enabled(h);
    let hov = app.hover == Some(h) && en;
    match h {
        Hit::Open => text_btn(p, r, tr("shot.open"), false, hov, en),
        Hit::Copy => text_btn(p, r, tr("shot.copy"), true, hov, en),
        Hit::Save => text_btn(p, r, tr("common.save"), false, hov, en),
        Hit::SaveAs => text_btn(p, r, tr("shot.save_as"), false, hov, en),
        Hit::CropApply => text_btn(p, r, tr("shot.crop_apply"), true, hov, en),
        Hit::CropCancel => text_btn(p, r, tr("common.cancel"), false, hov, en),
        Hit::EmptyOpen => text_btn(p, r, tr("shot.open"), true, hov, en),
        Hit::EmptyPaste => text_btn(p, r, tr("shot.paste"), false, hov, en),
        Hit::Undo | Hit::Redo => {
            if hov {
                p.rrect(r, 8, btn_hover());
            }
            let col = if en { fg() } else { muted() };
            let g = if h == Hit::Undo { Glyph::Undo } else { Glyph::Redo };
            draw_glyph(p, g, r, col, bar_bg());
        }
        Hit::Tool(t) => {
            let active = app.tool == t && app.base.is_some();
            let bg = if active { accent() } else { btn_bg() };
            if active {
                p.rrect(r, 8, accent());
            } else if hov {
                p.rrect(r, 8, btn_hover());
            }
            let col = if active { 0xFFFFFF } else if en { fg() } else { muted() };
            draw_glyph(p, Glyph::Tool(t), r, col, if hov && !active { btn_hover() } else { bg });
        }
        Hit::Color(i) => {
            let c = COLORS[i];
            let (cx, cy) = (r.x + r.w / 2, r.y + r.h / 2);
            let selected = app.color == c && app.base.is_some();
            if selected {
                p.circle(cx, cy, 12, accent());
                p.circle(cx, cy, 10, bar_bg());
            } else if hov {
                p.circle(cx, cy, 12, btn_hover());
            }
            let rr = if selected { 8 } else { 9 };
            if c == 0xFFFFFF || (c == 0 && mikro_gui::apptheme::dark()) {
                p.circle(cx, cy, rr + 1, pick(0xC9CDD6, 0x4A4F60));
            }
            let shown = if en { c } else { raster::over(bar_bg(), c, 90) & 0xFF_FFFF };
            p.circle(cx, cy, rr, shown);
        }
        Hit::Thick(i) => {
            let on = app.thick == i && en;
            if on {
                p.rrect(r.inflate(-2), 6, pick(0xFFFFFF, 0x3A3F50));
            } else if hov {
                p.rrect(r.inflate(-2), 6, btn_hover());
            }
            let w = [1, 3, 5][i.min(2)];
            let col = if en { fg() } else { muted() };
            p.rrect(Rect::new(r.x + 9, r.y + r.h / 2 - w / 2 - (w & 1) / 2, r.w - 18, w.max(1)), (w / 2).max(0), col);
        }
        Hit::TextSize(i) => {
            let on = app.tsize == i && en;
            if on {
                p.rrect(r.inflate(-2), 6, pick(0xFFFFFF, 0x3A3F50));
            } else if hov {
                p.rrect(r.inflate(-2), 6, btn_hover());
            }
            let px = [10, 13, 17][i.min(2)];
            p.text_in(r, "A", if en { fg() } else { muted() }, px);
        }
        Hit::Fit | Hit::Actual => {
            let on = (h == Hit::Actual) == app.zoom100 && en;
            if on {
                p.rrect(r.inflate(-2), 6, pick(0xFFFFFF, 0x3A3F50));
            } else if hov {
                p.rrect(r.inflate(-2), 6, btn_hover());
            }
            let label = if h == Hit::Fit { String::from(tr("shot.fit")) } else { String::from("100 %") };
            p.text_in(r, &label, if !en { muted() } else if on { fg() } else { muted_text() }, 12);
        }
    }
}

fn text_btn(p: &mut Pen, r: Rect, label: &str, primary: bool, hov: bool, en: bool) {
    let (bg, col) = if primary && en {
        (if hov { mikro_gui::design::mix(accent(), 0xFFFFFF, 30) } else { accent() }, 0xFFFFFF)
    } else {
        (if hov { btn_hover() } else { btn_bg() }, if en { fg() } else { muted() })
    };
    p.rrect(r, 8, bg);
    let t = p.elide(label, 13, r.w - 12);
    p.text_in(r, &t, col, 13);
}

/// The view area when no image is open.
pub fn paint_empty(p: &mut Pen, app: &mut App) {
    let (ww, wh) = (app.ww, app.wh);
    let vr = Rect::new(0, TOP_H, ww, (wh - TOP_H - BOT_H).max(0));
    p.rect(vr, view_bg());
    let cx = ww / 2;
    let cy = vr.y + vr.h / 2;
    let gs = 72;
    let s = p.s;
    icon::draw(Icon::Screenshot, p.c, (cx - gs / 2) * s, (cy - 100) * s, gs * s, pick(0x8A90A0, 0x47506A));
    let title = p.elide(tr("shot.empty_title"), 17, vr.w - 40);
    p.text_c(cx, cy - 12, &title, fg(), 17);
    let hint = p.elide(tr("shot.empty_hint"), 13, vr.w - 40);
    p.text_c(cx, cy + th(17) - 4, &hint, muted_text(), 13);
    let hits = app.hits.clone();
    for (r, h) in hits {
        if matches!(h, Hit::EmptyOpen | Hit::EmptyPaste) {
            paint_hit(p, app, r, h);
        }
    }
}

// ── Toast / tooltip ─────────────────────────────────────────────────────────

pub fn toast_rect(p: &mut Pen, app: &App) -> Option<(Rect, String)> {
    let (text, _) = app.toast.as_ref()?;
    let w = (p.measure(text, 13) + 28).min(app.ww - 32);
    let text = p.elide(text, 13, w - 28);
    let h = th(13) + 16;
    Some((Rect::new((app.ww - w) / 2, app.wh - BOT_H - h - 14, w, h), text))
}

pub fn paint_toast(p: &mut Pen, r: Rect, text: &str) {
    p.rrect_blend(r, r.h / 2, 0xE0202330);
    p.text_in(r, text, 0xFFFFFF, 13);
}

fn tip_text(h: Hit) -> Option<String> {
    let s = match h {
        Hit::Tool(t) => alloc::format!("{} ({})", tr(t.name_key()), t.key().to_ascii_uppercase()),
        Hit::Undo => alloc::format!("{} (Ctrl+Z)", tr("shot.undo")),
        Hit::Redo => alloc::format!("{} (Ctrl+Shift+Z)", tr("shot.redo")),
        Hit::Thick(i) => alloc::format!("{} ({})", tr("shot.thickness"), i + 1),
        Hit::TextSize(_) => String::from(tr("shot.text_size")),
        Hit::Copy => String::from("Ctrl+C"),
        Hit::Save => String::from("Ctrl+S"),
        Hit::SaveAs => String::from("Ctrl+Shift+S"),
        Hit::Open => String::from("Ctrl+O"),
        Hit::Fit => String::from("Ctrl+0"),
        Hit::Actual => String::from("Ctrl+1"),
        _ => return None,
    };
    Some(s)
}

pub fn tip_rect(p: &mut Pen, app: &App) -> Option<(Rect, String)> {
    if !app.tip_shown || app.modal() {
        return None;
    }
    let h = app.hover?;
    let text = tip_text(h)?;
    let hr = app.hit_rect(h)?;
    let w = p.measure(&text, 12) + 18;
    let ht = th(12) + 12;
    let x = (hr.x + hr.w / 2 - w / 2).clamp(4, (app.ww - w - 4).max(4));
    let y = if hr.y + hr.h + 8 + ht < app.wh - 4 { hr.y + hr.h + 6 } else { hr.y - ht - 6 };
    Some((Rect::new(x, y, w, ht), text))
}

pub fn paint_tip(p: &mut Pen, r: Rect, text: &str) {
    p.rrect(r, 7, TIP_BG);
    p.text_in(r, text, 0xFFFFFF, 12);
}

// ── Glyphs ──────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum Glyph {
    Tool(Tool),
    Undo,
    Redo,
}

/// Draws a 20-logical-px glyph centred in `r`; glyph coordinates are on a
/// 40-unit grid.
struct G<'a, 'b> {
    p: &'a mut Pen<'b>,
    x0: i32,
    y0: i32,
    size: i32,
    lw: u32,
    col: u32,
}

impl G<'_, '_> {
    fn d(&self, v: i32) -> i32 {
        v * self.size / 40
    }
    fn seg(&mut self, a: (i32, i32), b: (i32, i32)) {
        let (x0, y0, x1, y1) = (self.x0 + self.d(a.0), self.y0 + self.d(a.1), self.x0 + self.d(b.0), self.y0 + self.d(b.1));
        self.p.c.stroke_line_aa(x0, y0, x1, y1, self.lw, self.col);
    }
    fn poly(&mut self, pts: &[(i32, i32)], closed: bool) {
        for w in pts.windows(2) {
            self.seg(w[0], w[1]);
        }
        if closed && pts.len() > 2 {
            self.seg(pts[pts.len() - 1], pts[0]);
        }
    }
    /// Points of an ellipse (grid units) as a polyline, `from..to` of `n`.
    fn arc(&self, cx: i32, cy: i32, rx: i32, ry: i32, n: usize, from: usize, to: usize) -> Vec<(i32, i32)> {
        let pts = geom::ellipse_points(cx as i64 * 16, cy as i64 * 16, rx as i64 * 16, ry as i64 * 16, n);
        (from..=to).map(|i| pts[i % n]).map(|(x, y)| ((x / 16) as i32, (y / 16) as i32)).collect()
    }
}

fn draw_glyph(p: &mut Pen, g: Glyph, r: Rect, col: u32, bg: u32) {
    let s = p.s;
    let size = 20 * s;
    let x0 = (r.x + r.w / 2) * s - size / 2;
    let y0 = (r.y + r.h / 2) * s - size / 2;
    let lw = (s + 1) as u32;
    let mut q = G { p, x0, y0, size, lw, col };
    match g {
        Glyph::Undo | Glyph::Redo => {
            let n = 32;
            let mut pts = q.arc(21, 25, 11, 10, n, n / 2, n);
            let mut head = [(4, 18), (10, 25), (16, 18)];
            if matches!(g, Glyph::Redo) {
                for pt in pts.iter_mut() {
                    pt.0 = 40 - pt.0;
                }
                for pt in head.iter_mut() {
                    pt.0 = 40 - pt.0;
                }
            }
            q.poly(&pts, false);
            q.poly(&head, false);
        }
        Glyph::Tool(t) => match t {
            Tool::Select => q.poly(&[(12, 5), (12, 32), (18, 26), (23, 36), (27, 34), (22, 24), (30, 24)], true),
            Tool::Arrow => {
                q.seg((8, 32), (30, 10));
                q.poly(&[(17, 10), (30, 10), (30, 23)], false);
            }
            Tool::Pen => q.poly(&[(5, 30), (11, 19), (17, 27), (23, 14), (29, 22), (35, 9)], false),
            Tool::Highlight => {
                let (bx, by) = (q.x0 + q.d(5), q.y0 + q.d(15));
                let (bw, bh) = (q.d(30), q.d(11));
                let a = 0x8000_0000 | (col & 0xFF_FFFF);
                q.p.c.fill_round_rect_blend(bx, by, bw as u32, bh as u32, (2 * s) as u32, a);
                q.seg((7, 31), (33, 31));
            }
            Tool::Rect => q.poly(&[(7, 11), (33, 11), (33, 29), (7, 29)], true),
            Tool::Ellipse => {
                let pts = q.arc(20, 20, 15, 11, 32, 0, 32);
                q.poly(&pts, false);
            }
            Tool::Line => q.seg((8, 32), (32, 8)),
            Tool::Text => {
                q.lw = lw + 1;
                q.seg((10, 8), (30, 8));
                q.seg((20, 8), (20, 33));
            }
            Tool::Step => {
                let (cx, cy) = (q.x0 + q.d(20), q.y0 + q.d(20));
                q.p.c.fill_circle_aa(cx, cy, q.d(15).max(2) as u32, col);
                let px = (th(10) * s).max(6);
                let w = q.p.c.measure_text_px("1", px as u32);
                q.p.c.draw_text_px(cx - w / 2, cy - px * 6 / 10, "1", bg, px as u32);
            }
            Tool::Blur => {
                let c2 = raster::over(bg, col, 110) & 0xFF_FFFF;
                for j in 0..3 {
                    for i in 0..3 {
                        let c = if (i + j) % 2 == 0 { col } else { c2 };
                        let (x, y) = (q.x0 + q.d(7 + i * 9), q.y0 + q.d(7 + j * 9));
                        let w = q.d(9);
                        q.p.c.fill_rect(x, y, w as u32, w as u32, c);
                    }
                }
            }
            Tool::Crop => {
                q.poly(&[(12, 4), (12, 28), (36, 28)], false);
                q.poly(&[(4, 12), (28, 12), (28, 36)], false);
            }
        },
    }
}

// ── View ────────────────────────────────────────────────────────────────────

/// Render device rect `r` of the image view into the canvas.
pub fn render_view(app: &mut App, c: &mut Canvas, r: Rect, buf: &mut Vec<u32>) {
    let r = r.intersect(app.view_rect());
    if r.is_empty() || app.base.is_none() {
        return;
    }
    let caret_x = if app.text.is_some() { app.caret_x() } else { 0 };
    let u = app.u;
    let bg = view_bg() | 0xFF00_0000;
    let n = (r.w * r.h) as usize;
    buf.clear();
    buf.resize(n, bg);
    let m = app.map;
    let img = m.image_dev().intersect(r);
    {
        let (src, sw, sh): (&[u32], i32, i32) = if m.is_unit() { (&app.comp, m.iw, m.ih) } else { (&app.disp, m.dw, m.dh) };
        if src.len() >= (sw * sh) as usize {
            for y in img.y..img.y1() {
                let sy = y - m.oy;
                if sy < 0 || sy >= sh {
                    continue;
                }
                let sx = (img.x - m.ox).max(0);
                let len = (img.w).min(sw - sx).max(0) as usize;
                let s0 = (sy * sw + sx) as usize;
                let d0 = ((y - r.y) * r.w + img.x - r.x) as usize;
                buf[d0..d0 + len].copy_from_slice(&src[s0..s0 + len]);
            }
        }
    }
    let live: Vec<model::Annot> = {
        let (d, l) = app.live_annots();
        l.into_iter().chain(d).cloned().collect()
    };
    let ac = accent() & 0xFF_FFFF;
    {
        let mut t = Target::new(buf, r.w, r.h, r.x, r.y, r);
        // A hairline around the image.
        let border = pick(0xB4B9C4, 0x2A2E3A);
        let ir = m.image_dev();
        raster::fill_rect(&mut t, Rect::new(ir.x - 1, ir.y - 1, ir.w + 2, 1), border);
        raster::fill_rect(&mut t, Rect::new(ir.x - 1, ir.y1(), ir.w + 2, 1), border);
        raster::fill_rect(&mut t, Rect::new(ir.x - 1, ir.y, 1, ir.h), border);
        raster::fill_rect(&mut t, Rect::new(ir.x1(), ir.y, 1, ir.h), border);
        let (iw, ih) = (m.iw, m.ih);
        for a in live.iter() {
            if !m.dev_rect(a.bbox()).inflate(2).intersects(r) {
                continue;
            }
            if let Shape::Blur(br) = a.shape {
                render::blur_preview(&mut t, &m, &app.comp, iw, ih, br);
                raster::dashed_rect(&mut t, m.dev_rect(br), 0xFFFFFF, 0x202020);
            } else {
                render::draw(&mut t, a, &m, &mut app.sc);
            }
        }
        // Text being typed.
        if let Some(te) = app.text.as_ref() {
            let bx = m.dev_rect(Rect::new(te.x, te.y, te.w.max(te.px), te.h));
            if bx.intersects(r) {
                render::draw_text(&mut t, &m, te.x, te.y, &te.text, te.px, te.color, &mut app.sc);
            }
            raster::dashed_rect(&mut t, bx.inflate(2 * u), ac, 0xFFFFFF);
            let cx = (m.x_q4((te.x + caret_x) as i64 * 16) / 16) as i32;
            raster::fill_rect(&mut t, Rect::new(cx, bx.y + 2, u.max(1) + 1, (bx.h - 4).max(2)), ac);
        }
        // Selection.
        if let (Some(bb), true) = (app.selected_bbox(), app.text.is_none()) {
            let d = m.dev_rect(bb).inflate(3 * u);
            raster::dashed_rect(&mut t, d, ac, 0xFFFFFF);
            let hs = 6 * u;
            for (hx, hy) in [(d.x, d.y), (d.x1(), d.y), (d.x, d.y1()), (d.x1(), d.y1())] {
                let h = Rect::new(hx - hs / 2, hy - hs / 2, hs, hs);
                raster::fill_rect(&mut t, h, 0xFFFFFF);
                raster::frame(&mut t, h, 1, ac);
            }
        }
        // Crop frame: dim outside, white frame, thirds, corner handles.
        if let Some(cr) = app.crop {
            let d = m.dev_rect(cr).intersect(ir);
            let dim = |t: &mut Target, rr: Rect| raster::blend_rect(t, rr, 0x000000, 130);
            dim(&mut t, Rect::from_edges(ir.x, ir.y, ir.x1(), d.y));
            dim(&mut t, Rect::from_edges(ir.x, d.y1(), ir.x1(), ir.y1()));
            dim(&mut t, Rect::from_edges(ir.x, d.y, d.x, d.y1()));
            dim(&mut t, Rect::from_edges(d.x1(), d.y, ir.x1(), d.y1()));
            if !d.is_empty() {
                for k in 1..3 {
                    let x = d.x + d.w * k / 3;
                    let y = d.y + d.h * k / 3;
                    raster::blend_rect(&mut t, Rect::new(x, d.y, 1, d.h), 0xFFFFFF, 90);
                    raster::blend_rect(&mut t, Rect::new(d.x, y, d.w, 1), 0xFFFFFF, 90);
                }
                raster::frame(&mut t, d.inflate(1), u.max(1), 0xFFFFFF);
                let (hl, hw) = (14 * u, 3 * u);
                for (cx, cy, sx, sy) in [(d.x, d.y, 1, 1), (d.x1(), d.y, -1, 1), (d.x, d.y1(), 1, -1), (d.x1(), d.y1(), -1, -1)] {
                    let hx = if sx > 0 { cx - hw } else { cx - hl + hw };
                    let vy = if sy > 0 { cy - hw } else { cy - hl + hw };
                    let hy = if sy > 0 { cy - hw } else { cy };
                    let vx = if sx > 0 { cx - hw } else { cx };
                    raster::fill_rect(&mut t, Rect::new(hx, hy, hl, hw), 0xFFFFFF);
                    raster::fill_rect(&mut t, Rect::new(vx, vy, hw, hl), 0xFFFFFF);
                }
            }
        }
    }
    for p in buf.iter_mut() {
        *p &= 0xFF_FFFF;
    }
    c.blit_rgb(r.x, r.y, r.w as u32, r.h as u32, r.w as u32, buf);
}
