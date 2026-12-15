//! Drawing helpers shared by the three pages. Layout is written in logical
//! left-to-right coordinates; these helpers mirror horizontally when the
//! locale is RTL, and pointer input is mirrored the same way
//! ([`logical_x`]), so painting and hit-testing share one geometry (the
//! hit regions are recorded by the painter itself, see `App::region`).

use alloc::string::String;
use core::sync::atomic::{AtomicU32, Ordering};

use mikro_gui::apptheme::{self, pick};
use mikro_gui::canvas::Canvas;
use mikro_gui::design::color as dcolor;
use mikro_gui::i18n::{self, is_rtl};
use mikro_gui::widget::Rect;

pub const MIN_W: u32 = 560;
pub const MIN_H: u32 = 380;

pub static CUR_W: AtomicU32 = AtomicU32::new(900);
pub static CUR_H: AtomicU32 = AtomicU32::new(600);

/// Logical window width / height (physical ÷ UI scale).
pub fn w() -> i32 {
    (CUR_W.load(Ordering::Relaxed) as i32 / apptheme::ui_scale()).max(MIN_W as i32)
}
pub fn h() -> i32 {
    (CUR_H.load(Ordering::Relaxed) as i32 / apptheme::ui_scale()).max(MIN_H as i32)
}

// ── Palette (follows the system appearance) ─────────────────────────────────
pub fn bg() -> u32 { pick(0xFFFFFF, 0x1C1F27) }
pub fn panel() -> u32 { pick(0xF5F6FA, 0x232631) }
pub fn card() -> u32 { pick(0xF5F6FA, 0x262A35) }
pub fn border() -> u32 { pick(0xE4E6EE, 0x343846) }
pub fn ink() -> u32 { pick(0x1B2230, 0xE8EAF1) }
pub fn muted() -> u32 { pick(0x6A7286, 0x9599AB) }
pub fn faint() -> u32 { pick(0x9AA1B2, 0x6B7083) }
pub fn field() -> u32 { pick(0xF1F2F6, 0x2A2E3A) }
pub fn track() -> u32 { pick(0xE3E6EE, 0x30343F) }
pub fn hover_bg() -> u32 { pick(0xEDEFF5, 0x2B2F3B) }
pub fn accent() -> u32 { dcolor::accent() }
pub fn sel_bg() -> u32 { mix(bg(), accent(), if apptheme::dark() { 70 } else { 40 }) }
pub const GREEN: u32 = 0x2FA86A;
pub const RED: u32 = 0xE0584F;
pub const AMBER: u32 = 0xD99A1E;
pub const VIOLET: u32 = 0x9B6FE8;
pub const TEAL: u32 = 0x1FA2B0;
pub const PINK: u32 = 0xD9568F;

/// Segment colours for partition maps / treemap folders.
pub fn series(i: usize) -> u32 {
    const S: [u32; 6] = [0, GREEN, AMBER, VIOLET, TEAL, PINK];
    match i % S.len() {
        0 => accent(),
        k => S[k],
    }
}

pub fn mix(a: u32, b: u32, t: u32) -> u32 {
    let ch = |s: u32| {
        let (x, y) = ((a >> s) & 0xFF, (b >> s) & 0xFF);
        ((x * (255 - t) + y * t) / 255) << s
    };
    ch(16) | ch(8) | ch(0)
}

// ── Mirroring ───────────────────────────────────────────────────────────────

/// Physical x of the logical span `[x, x+wd)`.
pub fn mx(x: i32, wd: i32) -> i32 {
    i18n::mirror_x(x, wd, 0, w())
}
/// Logical x of a physical pointer column.
pub fn logical_x(x: i32) -> i32 {
    mx(x, 1)
}

// ── Primitives (logical coordinates) ────────────────────────────────────────

pub fn rect(c: &mut Canvas, x: i32, y: i32, wd: i32, ht: i32, col: u32) {
    if wd > 0 && ht > 0 {
        c.fill_rect(mx(x, wd), y, wd as u32, ht as u32, col);
    }
}
pub fn rrect(c: &mut Canvas, x: i32, y: i32, wd: i32, ht: i32, r: i32, col: u32) {
    if wd > 0 && ht > 0 {
        c.fill_round_rect_aa(mx(x, wd), y, wd as u32, ht as u32, r.max(0) as u32, col);
    }
}
pub fn frame(c: &mut Canvas, x: i32, y: i32, wd: i32, ht: i32, r: i32, fill: u32, line: u32) {
    rrect(c, x, y, wd, ht, r, line);
    rrect(c, x + 1, y + 1, wd - 2, ht - 2, (r - 1).max(0), fill);
}
pub fn dot(c: &mut Canvas, cx: i32, cy: i32, r: u32, col: u32) {
    c.fill_circle_aa(mx(cx, 0), cy, r, col);
}

/// Text whose leading edge is at logical `x`; returns its width.
pub fn t(c: &mut Canvas, x: i32, y: i32, s: &str, col: u32, px: u32) -> i32 {
    let tw = c.measure_text_px(s, px);
    c.draw_text_px(mx(x, tw), y, s, col, px);
    tw
}
/// Text whose trailing edge is at logical `rx`.
pub fn t_end(c: &mut Canvas, rx: i32, y: i32, s: &str, col: u32, px: u32) {
    let tw = c.measure_text_px(s, px);
    c.draw_text_px(mx(rx - tw, tw), y, s, col, px);
}
/// Text centred in the logical span `[x, x+wd)`.
pub fn t_mid(c: &mut Canvas, x: i32, wd: i32, y: i32, s: &str, col: u32, px: u32) {
    let tw = c.measure_text_px(s, px);
    c.draw_text_px(mx(x + (wd - tw) / 2, tw), y, s, col, px);
}

/// `s` elided with "…" to fit `maxw`.
pub fn fit(c: &mut Canvas, s: &str, px: u32, maxw: i32) -> String {
    if c.measure_text_px(s, px) <= maxw {
        return String::from(s);
    }
    let mut out = String::new();
    for ch in s.chars() {
        out.push(ch);
        if c.measure_text_px(&out, px) > maxw - 12 {
            out.pop();
            break;
        }
    }
    out.push('…');
    out
}

/// Clip to a logical rect (mirrored); returns the old clip.
pub fn clip(c: &mut Canvas, x: i32, y: i32, wd: i32, ht: i32) -> (i32, i32, i32, i32) {
    c.push_clip(mx(x, wd.max(0)), y, wd.max(0) as u32, ht.max(0) as u32)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Btn {
    Normal,
    Primary,
    Danger,
}

/// A push button; `enabled` false draws it dimmed.
pub fn button(c: &mut Canvas, r: Rect, label: &str, kind: Btn, enabled: bool, hover: bool) {
    let (x, y, wd, ht) = (r.x, r.y, r.w as i32, r.h as i32);
    let (fill, fg) = match (kind, enabled) {
        (_, false) => (field(), faint()),
        (Btn::Primary, true) => (if hover { mix(accent(), 0xFFFFFF, 30) } else { accent() }, 0xFFFFFF),
        (Btn::Danger, true) => (if hover { mix(RED, 0xFFFFFF, 30) } else { RED }, 0xFFFFFF),
        (Btn::Normal, true) => (if hover { hover_bg() } else { card() }, ink()),
    };
    if kind == Btn::Normal || !enabled {
        frame(c, x, y, wd, ht, 8, fill, border());
    } else {
        rrect(c, x, y, wd, ht, 8, fill);
    }
    let label = fit(c, label, 13, wd - 12);
    t_mid(c, x, wd, y + (ht - 15) / 2, &label, fg, 13);
}

/// Width a button needs for `label`.
pub fn button_w(c: &mut Canvas, label: &str) -> i32 {
    c.measure_text_px(label, 13) + 28
}

/// A check box (16×16) at logical (x, y).
pub fn checkbox(c: &mut Canvas, x: i32, y: i32, on: bool, enabled: bool) {
    if on {
        rrect(c, x, y, 16, 16, 4, if enabled { accent() } else { faint() });
        // Tick: two strokes (mirroring keeps it a tick).
        let (px, py) = (mx(x, 16), y);
        let (a, b, d) = if is_rtl() { ((px + 12, py + 8), (px + 9, py + 11), (px + 4, py + 5)) } else { ((px + 4, py + 8), (px + 7, py + 11), (px + 12, py + 5)) };
        c.stroke_line_aa(a.0, a.1, b.0, b.1, 2, 0xFFFFFF);
        c.stroke_line_aa(b.0, b.1, d.0, d.1, 2, 0xFFFFFF);
    } else {
        frame(c, x, y, 16, 16, 4, bg(), if enabled { faint() } else { border() });
    }
}

/// A horizontal progress / capacity track with the filled share in permille.
pub fn meter(c: &mut Canvas, x: i32, y: i32, wd: i32, ht: i32, permille: u32, col: u32) {
    rrect(c, x, y, wd, ht, ht / 2, track());
    let fw = (wd as i64 * permille.min(1000) as i64 / 1000) as i32;
    if fw > 0 {
        rrect(c, x, y, fw.max(ht.min(wd)), ht, ht / 2, col);
    }
}

/// An indeterminate progress stripe (animated by `phase` ms).
pub fn busy_bar(c: &mut Canvas, x: i32, y: i32, wd: i32, ht: i32, phase: i64) {
    rrect(c, x, y, wd, ht, ht / 2, track());
    let seg = (wd / 4).max(ht);
    let span = wd + seg;
    let off = ((phase / 4) % span as i64) as i32 - seg;
    let (a, b) = (off.max(0), (off + seg).min(wd));
    if b > a {
        let old = clip(c, x, y, wd, ht);
        rrect(c, x + a, y, b - a, ht, ht / 2, accent());
        c.restore_clip(old);
    }
}
