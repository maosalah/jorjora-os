//! Layout, painting and hit-testing. Everything is laid out in LEFT-TO-RIGHT
//! logical coordinates; the [`Pen`] mirrors every primitive for RTL locales
//! and [`hit_test`] mirrors the pointer the same way, so painting and
//! hit-testing share one geometry. Toolkit widgets (text field, dialog,
//! pickers) get mirrored bounds and real pointer coordinates — they handle
//! RTL themselves.

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, Ordering};

use mikro_gui::canvas::Canvas;
use mikro_gui::i18n::{self, is_rtl, tr};
use mikro_gui::pim::reminders::Reminder;
use mikro_gui::widget::{self, menu_style, tpx, DrawCtx, Rect, Widget};

use crate::{ds, now_ms, MAct, Row, State, View};

// ── Palette ─────────────────────────────────────────────────────────────────
fn pick(l: u32, d: u32) -> u32 {
    mikro_gui::apptheme::pick(l, d)
}
#[allow(non_snake_case)]
pub fn BG() -> u32 { pick(0xFFFFFF, 0x16181F) }
#[allow(non_snake_case)]
pub fn SIDEBAR() -> u32 { pick(0xF2F3F7, 0x1B1E28) }
#[allow(non_snake_case)]
pub fn TILE() -> u32 { pick(0xFFFFFF, 0x262A35) }
#[allow(non_snake_case)]
pub fn FG() -> u32 { pick(0x1B2230, 0xE6E8EF) }
#[allow(non_snake_case)]
pub fn MUTED() -> u32 { pick(0x6A7286, 0x9498A8) }
#[allow(non_snake_case)]
pub fn FAINT() -> u32 { pick(0xA0A6B5, 0x5A5E6E) }
#[allow(non_snake_case)]
pub fn DIVIDER() -> u32 { pick(0xE6E8EE, 0x272B36) }
#[allow(non_snake_case)]
pub fn HOVER() -> u32 { pick(0xF1F3F8, 0x20232D) }
#[allow(non_snake_case)]
pub fn ACCENT() -> u32 { mikro_gui::design::color::accent() }
#[allow(non_snake_case)]
pub fn SEL() -> u32 { mikro_gui::design::mix(BG(), ACCENT(), if mikro_gui::apptheme::dark() { 60 } else { 36 }) }
#[allow(non_snake_case)]
pub fn DANGER() -> u32 { pick(0xD93A3A, 0xF0716B) }
#[allow(non_snake_case)]
pub fn CARD() -> u32 { pick(0xFFFFFF, 0x23262F) }

const LIST_COLORS: [u32; 8] = [0x3478F6, 0xFF9500, 0x34C759, 0xAF52DE, 0xFF2D55, 0x30B0C7, 0xA2845E, 0xE5B400];
/// Colour of list #`i` (0 = the default list, then the user lists in order).
pub fn list_color(i: usize) -> u32 {
    LIST_COLORS[i % LIST_COLORS.len()]
}
pub fn list_index(st: &State, name: &str) -> usize {
    if name.is_empty() { 0 } else { st.lists.iter().position(|l| l == name).map_or(0, |i| i + 1) }
}
const SMART: [(&str, u32); 4] = [("rem.today", 0x3478F6), ("rem.scheduled", 0xF0443A), ("rem.all", 0x5B6170), ("rem.completed", 0x8A8F9C)];
fn smart_color(i: usize) -> u32 {
    if i == 2 && mikro_gui::apptheme::dark() { 0x8E95A6 } else { SMART[i].1 }
}
fn smart_view(i: usize) -> View {
    [View::Today, View::Scheduled, View::All, View::Completed][i].clone()
}
pub fn view_color(st: &State) -> u32 {
    match &st.view {
        View::Today => smart_color(0),
        View::Scheduled => smart_color(1),
        View::All => smart_color(2),
        View::Completed => smart_color(3),
        View::List(l) => list_color(list_index(st, l)),
    }
}
pub fn view_title(st: &State) -> String {
    match &st.view {
        View::Today => String::from(tr("rem.today")),
        View::Scheduled => String::from(tr("rem.scheduled")),
        View::All => String::from(tr("rem.all")),
        View::Completed => String::from(tr("rem.completed")),
        View::List(l) => crate::list_title(l),
    }
}

// ── Metrics (logical px; text-size aware) ───────────────────────────────────
pub const SB_W: i32 = 240;
pub fn th(px: i32) -> i32 {
    tpx(px as u32) as i32
}
fn tile_w() -> i32 {
    (SB_W - 24 - 10) / 2
}
fn tile_h() -> i32 {
    72.max(th(24) + th(13) + 30)
}
fn lists_head_y() -> i32 {
    12 + 2 * (tile_h() + 10) + 8
}
fn lists_head_h() -> i32 {
    th(12) + 16
}
fn lrow_h() -> i32 {
    36.max(th(14) + 18)
}
pub fn addbar_h() -> i32 {
    46.max(th(14) + 28)
}
pub fn head_h() -> i32 {
    66.max(th(26) + 34)
}
pub fn quick_h(st: &State) -> i32 {
    if st.view == View::Completed { 0 } else { 60.max(th(16) + 30) }
}
fn chip_h() -> i32 {
    th(12) + 6
}
fn rows_top() -> i32 {
    head_h()
}
fn rows_bottom(st: &State) -> i32 {
    st.vh - quick_h(st)
}
fn pane_x() -> i32 {
    SB_W
}
fn pane_w(st: &State) -> i32 {
    (st.vw - SB_W).max(80)
}

fn has_line2(st: &State, r: &Reminder) -> bool {
    r.due != 0 || r.notes.lines().any(|l| !l.trim().is_empty()) || show_list(st)
}
/// Smart views show which list a reminder is in (All groups by list instead).
fn show_list(st: &State) -> bool {
    matches!(st.view, View::Today | View::Scheduled | View::Completed)
}
fn row_height(st: &State, row: &Row, first: bool) -> i32 {
    match row {
        Row::Header(..) => th(13) + if first { 18 } else { 30 },
        Row::Item(i) => {
            let r = &st.items[*i];
            let base = 12 + th(15) + 12;
            if has_line2(st, r) { base + 5 + chip_h() } else { base.max(44) }
        }
    }
}
/// (content y, height) of every row.
pub fn layout(st: &State) -> Vec<(i32, i32)> {
    let mut y = 4;
    let mut out = Vec::with_capacity(st.rows.len());
    for (k, r) in st.rows.iter().enumerate() {
        let h = row_height(st, r, k == 0);
        out.push((y, h));
        y += h;
    }
    out
}
fn content_h(st: &State) -> i32 {
    layout(st).last().map_or(0, |(y, h)| y + h + 12)
}
pub fn max_scroll(st: &State) -> i32 {
    (content_h(st) - (rows_bottom(st) - rows_top())).max(0)
}
fn sb_content_h(st: &State) -> i32 {
    lists_head_y() + lists_head_h() + (st.lists.len() as i32 + 1) * lrow_h() + 8
}
pub fn max_sb_scroll(st: &State) -> i32 {
    (sb_content_h(st) - (st.vh - addbar_h())).max(0)
}
/// Scroll so the selected row is visible.
pub fn reveal(st: &mut State) {
    let Some(id) = st.sel else { return };
    let lay = layout(st);
    for (k, r) in st.rows.iter().enumerate() {
        if let Row::Item(i) = r {
            if st.items[*i].id == id {
                let (y, h) = lay[k];
                let view_h = rows_bottom(st) - rows_top();
                if y < st.scroll {
                    st.scroll = (y - 4).max(0);
                } else if y + h > st.scroll + view_h {
                    st.scroll = y + h - view_h + 4;
                }
                st.scroll = st.scroll.clamp(0, max_scroll(st));
                return;
            }
        }
    }
}

fn tile_rect(st: &State, i: usize) -> Rect {
    let (c, r) = ((i % 2) as i32, (i / 2) as i32);
    Rect::new(12 + c * (tile_w() + 10), 12 + r * (tile_h() + 10) - st.sb_scroll, tile_w() as u32, tile_h() as u32)
}
fn list_row_rect(st: &State, i: usize) -> Rect {
    let y = lists_head_y() + lists_head_h() + i as i32 * lrow_h() - st.sb_scroll;
    Rect::new(8, y, (SB_W - 16) as u32, lrow_h() as u32)
}
fn quick_field(st: &State) -> Rect {
    let top = rows_bottom(st);
    let h = 36.max(th(16) + 16);
    Rect::new(pane_x() + 50, top + (quick_h(st) - h) / 2, (pane_w(st) - 50 - 20).max(40) as u32, h as u32)
}
static CLEAR_W: AtomicI32 = AtomicI32::new(70);
fn clear_rect(st: &State) -> Option<Rect> {
    if st.view != View::Completed || st.count(&View::Completed) == 0 {
        return None;
    }
    let w = CLEAR_W.load(Ordering::Relaxed);
    let h = 30.max(th(13) + 14);
    Some(Rect::new(pane_x() + pane_w(st) - 20 - w, (head_h() - h) / 2, w as u32, h as u32))
}
/// Mirror a left-to-right rect into window coordinates.
pub fn mirror(st: &State, r: Rect) -> Rect {
    i18n::mirror_rect(r, Rect::new(0, 0, st.vw.max(1) as u32, st.vh.max(1) as u32))
}

// ── Hit testing ─────────────────────────────────────────────────────────────
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hit {
    None,
    Smart(u8),
    /// 0 = the default list, i = user list i-1.
    List(usize),
    AddList,
    Check(u32),
    Row(u32),
    Clear,
    Quick,
}

pub fn hit_test(st: &State, mx: i32, my: i32) -> Hit {
    let x = st.rtl_x(mx);
    let y = my;
    if x < SB_W {
        if y >= st.vh - addbar_h() {
            return Hit::AddList;
        }
        for i in 0..4 {
            if tile_rect(st, i).contains(x, y) {
                return Hit::Smart(i as u8);
            }
        }
        for i in 0..=st.lists.len() {
            if list_row_rect(st, i).contains(x, y) {
                return Hit::List(i);
            }
        }
        return Hit::None;
    }
    if y >= rows_bottom(st) {
        return if quick_h(st) > 0 { Hit::Quick } else { Hit::None };
    }
    if y < rows_top() {
        if clear_rect(st).map_or(false, |r| r.contains(x, y)) {
            return Hit::Clear;
        }
        return Hit::None;
    }
    let cy = y - rows_top() + st.scroll;
    for (k, (ry, rh)) in layout(st).into_iter().enumerate() {
        if cy >= ry && cy < ry + rh {
            if let Row::Item(i) = &st.rows[k] {
                let id = st.items[*i].id;
                return if x < pane_x() + 48 { Hit::Check(id) } else { Hit::Row(id) };
            }
            return Hit::None;
        }
    }
    Hit::None
}

// ── Pen ─────────────────────────────────────────────────────────────────────
/// Logical-unit drawing, mirrored horizontally for RTL.
pub struct Pen<'a> {
    pub c: &'a mut Canvas,
    pub s: i32,
    pub vw: i32,
    pub rtl: bool,
}
impl<'a> Pen<'a> {
    pub fn new(c: &'a mut Canvas, vw: i32) -> Pen<'a> {
        Pen { c, s: ds(), vw, rtl: is_rtl() }
    }
    fn mx(&self, x: i32, w: i32) -> i32 {
        if self.rtl { self.vw - x - w } else { x }
    }
    fn px(&self, x: i32) -> i32 {
        if self.rtl { self.vw - x } else { x }
    }
    pub fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, col: u32) {
        let s = self.s;
        self.c.fill_rect(self.mx(x, w) * s, y * s, (w * s).max(0) as u32, (h * s).max(0) as u32, col);
    }
    pub fn rrect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, col: u32) {
        let s = self.s;
        self.c.fill_round_rect_aa(self.mx(x, w) * s, y * s, (w * s).max(0) as u32, (h * s).max(0) as u32, (r * s).max(0) as u32, col);
    }
    pub fn rrect_blend(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, argb: u32) {
        let s = self.s;
        self.c.fill_round_rect_blend(self.mx(x, w) * s, y * s, (w * s).max(0) as u32, (h * s).max(0) as u32, (r * s).max(0) as u32, argb);
    }
    pub fn rr(&mut self, r: Rect, rad: i32, col: u32) {
        self.rrect(r.x, r.y, r.w as i32, r.h as i32, rad, col);
    }
    pub fn circle(&mut self, cx: i32, cy: i32, r: i32, col: u32) {
        let s = self.s;
        self.c.fill_circle_aa(self.px(cx) * s, cy * s, (r * s).max(1) as u32, col);
    }
    /// A circle of device radius `r * s * frac / 256` (animations).
    pub fn circle_frac(&mut self, cx: i32, cy: i32, r: i32, frac: i32, col: u32) {
        let s = self.s;
        let rad = r * s * frac / 256;
        if rad >= 1 {
            self.c.fill_circle_aa(self.px(cx) * s, cy * s, rad as u32, col);
        }
    }
    /// A ring (outline circle) on `bg`.
    pub fn ring(&mut self, cx: i32, cy: i32, r: i32, col: u32, inner: u32) {
        let s = self.s;
        let (x, y) = (self.px(cx) * s, cy * s);
        let rr = (r * s).max(2);
        self.c.fill_circle_aa(x, y, rr as u32, col);
        self.c.fill_circle_aa(x, y, (rr - (s * 3 / 2).max(2)).max(1) as u32, inner);
    }
    pub fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, col: u32) {
        let s = self.s;
        let (a, b) = (self.px(x0), self.px(x1));
        self.c.stroke_line_aa(a * s, y0 * s, b * s, y1 * s, (s * 3 / 2).max(1) as u32, col);
    }
    pub fn line_w(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, w: i32, col: u32) {
        let s = self.s;
        let (a, b) = (self.px(x0), self.px(x1));
        self.c.stroke_line_aa(a * s, y0 * s, b * s, y1 * s, (w * s / 2).max(1) as u32, col);
    }
    pub fn measure(&mut self, t: &str, px: i32) -> i32 {
        self.c.measure_text_px(t, (th(px) * self.s).max(1) as u32) / self.s
    }
    /// Text whose LEADING edge is at `x` (top at `y`).
    pub fn text(&mut self, x: i32, y: i32, t: &str, col: u32, px: i32) -> i32 {
        let w = self.measure(t, px);
        let s = self.s;
        self.c.draw_text_px(self.mx(x, w) * s, y * s, t, col, (th(px) * s).max(1) as u32);
        w
    }
    /// Text whose TRAILING edge is at `x`.
    pub fn text_end(&mut self, x: i32, y: i32, t: &str, col: u32, px: i32) -> i32 {
        let w = self.measure(t, px);
        self.text(x - w, y, t, col, px);
        w
    }
    pub fn text_c(&mut self, cx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px);
        self.text(cx - w / 2, y, t, col, px);
    }
    pub fn elide(&mut self, t: &str, px: i32, max_w: i32) -> String {
        if max_w <= 0 {
            return String::new();
        }
        if self.measure(t, px) <= max_w {
            return String::from(t);
        }
        // Binary search on the char count.
        let chars: Vec<(usize, char)> = t.char_indices().collect();
        let (mut lo, mut hi) = (0usize, chars.len());
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            let cand = String::from(&t[..chars[mid].0]) + "…";
            if self.measure(&cand, px) <= max_w {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let cut = chars.get(lo).map_or(t.len(), |c| c.0);
        String::from(t[..cut].trim_end()) + "…"
    }
    pub fn clip(&mut self, x: i32, y: i32, w: i32, h: i32) {
        let s = self.s;
        self.c.set_clip(self.mx(x, w) * s, y * s, (w * s).max(0) as u32, (h * s).max(0) as u32);
    }
    pub fn unclip(&mut self) {
        self.c.clear_clip();
    }
    /// White check mark centred at (cx, cy), `r` = the circle radius.
    pub fn check(&mut self, cx: i32, cy: i32, r: i32, col: u32) {
        let k = r * 10 / 22;
        self.line_w(cx - k, cy, cx - k / 3, cy + k * 2 / 3, 2, col);
        self.line_w(cx - k / 3, cy + k * 2 / 3, cx + k, cy - k * 2 / 3, 2, col);
    }
}

// ── Rendering ───────────────────────────────────────────────────────────────
pub fn render(canvas: &mut Canvas, st: &mut State) {
    let (vw, vh) = (st.vw, st.vh);
    {
        let mut p = Pen::new(canvas, vw);
        p.rect(0, 0, vw, vh, BG());
        sidebar(&mut p, st);
        pane(&mut p, st);
    }
    // Quick-add field.
    let theme = mikro_gui::apptheme::theme();
    if quick_h(st) > 0 {
        let r = mirror(st, quick_field(st));
        st.quick.set_bounds(r);
        widget::with_scale(canvas, ds(), |c| {
            let mut ctx = DrawCtx { canvas: c, theme: &theme };
            st.quick.draw(&mut ctx);
        });
    }
    if st.menu.is_some() {
        draw_menu(canvas, st);
    }
    if st.sheet.is_some() {
        let mut sh = st.sheet.take().unwrap();
        sh.render(canvas, st);
        st.sheet = Some(sh);
    }
    if st.dialog.is_open() {
        st.dialog.set_bounds(Rect::new(0, 0, vw as u32, vh as u32));
        widget::with_scale(canvas, ds(), |c| {
            let mut ctx = DrawCtx { canvas: c, theme: &theme };
            st.dialog.draw_overlay(&mut ctx);
        });
    }
}

fn smart_glyph(p: &mut Pen, i: usize, cx: i32, cy: i32) {
    let w = 0xFFFFFF;
    match i {
        0 => {
            // Calendar page.
            p.rrect(cx - 7, cy - 6, 14, 13, 3, w);
            p.rect(cx - 5, cy - 2, 10, 7, smart_color(0));
            p.rect(cx - 3, cy, 4, 3, w);
        }
        1 => {
            // Clock.
            p.circle(cx, cy, 8, w);
            p.circle(cx, cy, 6, smart_color(1));
            p.line(cx, cy, cx, cy - 4, w);
            p.line(cx, cy, cx + 3, cy + 1, w);
        }
        2 => {
            // Tray: three bars.
            for k in -1..=1 {
                p.rrect(cx - 6, cy + k * 4 - 1, 12, 2, 1, w);
            }
        }
        _ => p.check(cx, cy, 13, w),
    }
}

fn sidebar(p: &mut Pen, st: &State) {
    let vh = st.vh;
    p.rect(0, 0, SB_W, vh, SIDEBAR());
    p.rect(SB_W - 1, 0, 1, vh, DIVIDER());
    let bar = addbar_h();
    p.clip(0, 0, SB_W - 1, vh - bar);
    // Smart tiles.
    for i in 0..4 {
        let r = tile_rect(st, i);
        let v = smart_view(i);
        let selected = st.view == v;
        let hot = st.hover == Hit::Smart(i as u8);
        let col = smart_color(i);
        let bg = if selected { col } else if hot { mikro_gui::design::mix(TILE(), FG(), 14) } else { TILE() };
        p.rr(r, 12, bg);
        let (cx, cy) = (r.x + 12 + 14, r.y + 12 + 14);
        if selected {
            p.circle(cx, cy, 14, 0xFFFFFF);
            // Glyph in the tile colour on white.
            p.circle(cx, cy, 13, col);
        } else {
            p.circle(cx, cy, 14, col);
        }
        smart_glyph(p, i, cx, cy);
        let n = i18n::fmt().int(st.count(&v) as i64);
        let fg = if selected { 0xFFFFFF } else { FG() };
        p.text_end(r.x + r.w as i32 - 12, r.y + 10, &n, fg, 24);
        let label = p.elide(tr(SMART[i].0), 13, r.w as i32 - 20);
        p.text(r.x + 12, r.y + r.h as i32 - 10 - th(13), &label, if selected { 0xFFFFFF } else { MUTED() }, 13);
    }
    // My Lists.
    let hy = lists_head_y() - st.sb_scroll;
    p.text(16, hy + (lists_head_h() - th(12)) / 2, tr("rem.my_lists"), MUTED(), 12);
    let mut names: Vec<String> = alloc::vec![String::new()];
    names.extend(st.lists.iter().cloned());
    for (i, name) in names.iter().enumerate() {
        let r = list_row_rect(st, i);
        if r.y > vh || r.y + (r.h as i32) < 0 {
            continue;
        }
        let selected = st.view == View::List(name.clone());
        if selected {
            p.rr(r, 8, mikro_gui::design::mix(SIDEBAR(), ACCENT(), if mikro_gui::apptheme::dark() { 70 } else { 46 }));
        } else if st.hover == Hit::List(i) {
            p.rr(r, 8, mikro_gui::design::mix(SIDEBAR(), FG(), 12));
        }
        let cy = r.y + r.h as i32 / 2;
        let col = list_color(i);
        p.circle(r.x + 8 + 12, cy, 12, col);
        for k in -1..=1 {
            p.circle(r.x + 8 + 7, cy + k * 4, 1, 0xFFFFFF);
            p.rect(r.x + 8 + 10, cy + k * 4 - 1, 8, 2, 0xFFFFFF);
        }
        let count = i18n::fmt().int(st.count(&View::List(name.clone())) as i64);
        let cw = p.text_end(r.x + r.w as i32 - 10, cy - th(13) / 2, &count, MUTED(), 13);
        let title = crate::list_title(name);
        let tx = r.x + 8 + 24 + 10;
        let t = p.elide(&title, 14, r.x + r.w as i32 - 10 - cw - 10 - tx);
        p.text(tx, cy - th(14) / 2, &t, FG(), 14);
    }
    p.unclip();
    // Add List.
    let y = vh - bar;
    p.rect(0, y, SB_W - 1, 1, DIVIDER());
    let hot = st.hover == Hit::AddList;
    let col = if hot { ACCENT() } else { MUTED() };
    let cy = y + bar / 2;
    p.circle(28, cy, 10, col);
    p.rect(23, cy - 1, 10, 2, SIDEBAR());
    p.rect(27, cy - 5, 2, 10, SIDEBAR());
    let label = p.elide(tr("rem.add_list"), 14, SB_W - 60);
    p.text(46, cy - th(14) / 2, &label, col, 14);
}

fn pane(p: &mut Pen, st: &State) {
    let (x0, pw) = (pane_x(), pane_w(st));
    let col = view_color(st);
    // Header: title (leading), count + Clear (trailing).
    let hh = head_h();
    let count = if st.view == View::Completed { st.count(&View::Completed) } else { st.count(&st.view) };
    let mut trail = x0 + pw - 24;
    if let Some(r) = clear_rect(st) {
        let w = p.measure(tr("rem.clear"), 13) + 28;
        CLEAR_W.store(w, Ordering::Relaxed);
        let r = Rect::new(x0 + pw - 20 - w, r.y, w as u32, r.h);
        let hot = st.hover == Hit::Clear;
        p.rr(r, 8, if hot { mikro_gui::design::mix(BG(), FG(), 20) } else { HOVER() });
        p.text_c(r.x + w / 2, r.y + (r.h as i32 - th(13)) / 2, tr("rem.clear"), FG(), 13);
        trail = r.x - 14;
    }
    let n = i18n::fmt().int(count as i64);
    let nw = p.text_end(trail, (hh - th(26)) / 2, &n, col, 26);
    let title = view_title(st);
    let t = p.elide(&title, 26, trail - nw - 16 - (x0 + 24));
    p.text(x0 + 24, (hh - th(26)) / 2, &t, col, 26);

    // Rows.
    let (top, bottom) = (rows_top(), rows_bottom(st));
    p.clip(x0, top, pw, bottom - top);
    let lay = layout(st);
    let now = st.clock.now();
    let t_ms = now_ms();
    for (k, row) in st.rows.iter().enumerate() {
        let (ry, rh) = lay[k];
        let y = top + ry - st.scroll;
        if y + rh < top || y > bottom {
            continue;
        }
        match row {
            Row::Header(text, alert, c) => {
                let hc = if *alert { DANGER() } else if *c != 0 { *c } else { FG() };
                let t = p.elide(text, 15, pw - 48);
                p.text(x0 + 24, y + rh - th(15) - 6, &t, hc, 15);
            }
            Row::Item(i) => draw_item(p, st, &st.items[*i], y, rh, now, t_ms),
        }
    }
    if st.rows.is_empty() {
        let (title, hint) = match st.view {
            View::Completed => (tr("rem.empty_completed"), ""),
            View::Today => (tr("rem.empty_today"), tr("rem.empty_hint")),
            View::Scheduled => (tr("rem.empty_scheduled"), tr("rem.empty_hint")),
            _ => (tr("rem.empty"), tr("rem.empty_hint")),
        };
        let cy = (top + bottom) / 2 - th(18);
        let cx = x0 + pw / 2;
        let t = p.elide(title, 18, pw - 40);
        p.text_c(cx, cy, &t, FAINT(), 18);
        if !hint.is_empty() {
            let h = p.elide(hint, 13, pw - 40);
            p.text_c(cx, cy + th(18) + 8, &h, FAINT(), 13);
        }
    }
    p.unclip();

    // Quick-add bar (the text field itself is a toolkit widget).
    if quick_h(st) > 0 {
        let qy = bottom;
        p.rect(x0, qy, pw, 1, DIVIDER());
        let f = quick_field(st);
        let cy = f.y + f.h as i32 / 2;
        let hot = st.hover == Hit::Quick || st.quick_focus;
        let c = if hot { col } else { FAINT() };
        p.circle(x0 + 28, cy, 11, c);
        p.rect(x0 + 23, cy - 1, 10, 2, BG());
        p.rect(x0 + 27, cy - 5, 2, 10, BG());
    }
}

fn draw_item(p: &mut Pen, st: &State, r: &Reminder, y: i32, h: i32, now: i64, t_ms: i64) {
    let (x0, pw) = (pane_x(), pane_w(st));
    let li = list_index(st, &r.list);
    let col = list_color(li);
    let selected = st.sel == Some(r.id);
    let hot = matches!(st.hover, Hit::Row(id) | Hit::Check(id) if id == r.id);
    if selected {
        p.rrect(x0 + 8, y + 1, pw - 16, h - 2, 10, SEL());
    } else if hot {
        p.rrect(x0 + 8, y + 1, pw - 16, h - 2, 10, HOVER());
    }
    let bg = if selected { SEL() } else if hot { HOVER() } else { BG() };
    // Completion progress (0..256): checkbox fill, then the strike-through.
    let since = st.completing.iter().find(|(i, _)| *i == r.id).map(|(_, s)| t_ms - s);
    let fill = match since {
        Some(d) => ((d * 256) / 180).clamp(0, 256) as i32,
        None => if r.done { 256 } else { 0 },
    };
    let strike = match since {
        Some(d) => (((d - 120) * 256) / 260).clamp(0, 256) as i32,
        None => if r.done { 256 } else { 0 },
    };
    let l1 = y + 12;
    let cy = l1 + th(15) / 2;
    let cx = x0 + 28;
    let check_hot = st.hover == Hit::Check(r.id);
    let ring = if r.done || check_hot { col } else { pick(0xC2C7D2, 0x4A4F5E) };
    p.ring(cx, cy, 11, ring, bg);
    if check_hot && !r.done {
        p.circle(cx, cy, 6, mikro_gui::design::mix(bg, col, 90));
    }
    if fill > 0 {
        p.circle_frac(cx, cy, 11, fill, col);
        if fill >= 200 {
            p.check(cx, cy, 11, 0xFFFFFF);
        }
    }
    // Title line: priority marks, then the title.
    let tx = x0 + 52;
    let right = x0 + pw - 20;
    let mut x = tx;
    if r.priority > 0 {
        let marks = ["!", "!!", "!!!"][(r.priority as usize - 1).min(2)];
        let w = p.text(x, l1, marks, if r.done { MUTED() } else { col }, 15);
        x += w + 6;
    }
    let title_col = if r.done { MUTED() } else { FG() };
    let t = p.elide(r.title.lines().next().unwrap_or(""), 15, right - x);
    let tw = p.text(x, l1, &t, title_col, 15);
    if strike > 0 {
        let sy = l1 + th(15) / 2 + 1;
        p.line(x, sy, x + tw * strike / 256, sy, MUTED());
    }
    // Second line: due chip · list · notes preview.
    if has_line2(st, r) {
        let l2 = l1 + th(15) + 5;
        let mut x = tx;
        if r.due != 0 {
            let overdue = !r.done && r.due < now;
            let c = if overdue { DANGER() } else { MUTED() };
            let label = st.clock.due_label(r.due);
            let w = p.measure(&label, 12) + 14;
            let w = w.min(right - x);
            let tint = (if overdue { 0x2E00_0000 } else { 0x1C00_0000 }) | (c & 0xFF_FFFF);
            p.rrect_blend(x, l2, w, chip_h(), chip_h() / 2, tint);
            let lt = p.elide(&label, 12, w - 14);
            p.text(x + 7, l2 + 3, &lt, c, 12);
            x += w + 10;
        }
        if show_list(st) && x < right - 30 {
            p.circle(x + 4, l2 + chip_h() / 2, 4, col);
            let name = crate::list_title(&r.list);
            let n = p.elide(&name, 12, (right - x - 12).min(160));
            let w = p.text(x + 12, l2 + 3, &n, MUTED(), 12);
            x += 12 + w + 10;
        }
        if let Some(first) = r.notes.lines().map(str::trim).find(|l| !l.is_empty()) {
            if x < right - 30 {
                let n = p.elide(first, 12, right - x);
                p.text(x, l2 + 3, &n, FAINT(), 12);
            }
        }
    }
    p.rect(tx, y + h - 1, right - tx, 1, DIVIDER());
}

// ── Context menu ────────────────────────────────────────────────────────────
pub fn menu_card(st: &State) -> (Rect, Vec<Option<(&'static str, MAct)>>) {
    let Some(m) = st.menu.as_ref() else { return (Rect::new(0, 0, 0, 0), Vec::new()) };
    let items = st.menu_items(&m.target);
    let h = menu_style::height_of(items.iter().map(|r| r.is_none()));
    let w = m.w;
    let x = if is_rtl() { m.at.0 - w } else { m.at.0 };
    let x = x.min(st.vw - w - 4).max(4);
    let y = m.at.1.min(st.vh - h - 4).max(4);
    (Rect::new(x, y, w as u32, h as u32), items)
}

fn draw_menu(canvas: &mut Canvas, st: &mut State) {
    let items = match st.menu.as_ref() {
        Some(m) => st.menu_items(&m.target),
        None => return,
    };
    let rows: Vec<menu_style::Row> = items.iter().map(|o| o.map(|(k, _)| menu_style::Item::new(tr(k), ""))).collect();
    let w = widget::with_scale(canvas, ds(), |c| menu_style::width(c, &rows, 200));
    if let Some(m) = st.menu.as_mut() {
        m.w = w;
    }
    let (card, _) = menu_card(st);
    let hot = st.menu.as_ref().map_or(-1, |m| m.hot);
    let pal = menu_style::MenuPalette::system(mikro_gui::apptheme::dark());
    widget::with_scale(canvas, ds(), |c| menu_style::draw(c, card, &rows, hot, &pal));
}
