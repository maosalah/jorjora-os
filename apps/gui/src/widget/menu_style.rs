//! System-style menu cards for in-app menu bars.
//!
//! The compositor's context menus (`wm::draw_menu`) are the reference look:
//! a frosted card with a 12 px radius and a soft drop shadow, 30 px rows with
//! 16 px labels on the leading side and 13 px shortcut hints on the trailing
//! side, a translucent accent hover pill, hairline separators and 6 px of
//! vertical padding. Apps with their own menu bar (Terminal, Notepad, …)
//! draw their dropdowns through this module so every menu in the system
//! looks the same, in both themes and in right-to-left locales.
//!
//! Everything is in LOGICAL px on a canvas whose scale maps to device pixels
//! (wrap a supersampled draw in [`super::with_scale`]). Painting and
//! hit-testing share [`height`] / [`row_at`], so they cannot drift apart.
//!
//! Colours: [`MenuPalette::system`] mirrors the shell palette
//! (`wm::palette::PANEL_GLASS` / `SHELF_TEXT` / `SHELF_DIM`); the caller
//! passes the appearance (`apptheme::dark()`), since this module is also
//! built in the host test harness, which has no window manager.

use alloc::vec::Vec;

use super::{tpx, Rect};
use crate::canvas::Canvas;
use crate::i18n::{is_rtl, mirror_x};

/// Vertical padding above the first and below the last row.
pub const PAD_Y: i32 = 6;
/// Height of a separator row.
pub const SEP_H: i32 = 9;
/// Card corner radius.
pub const RADIUS: u32 = 12;
/// Base label / hint text sizes (before the system text scale).
pub const LABEL_PX: u32 = 16;
pub const HINT_PX: u32 = 13;
/// Leading inset of a label (and the extra column a check mark takes).
const INSET: i32 = 16;
const CHECK_COL: i32 = 18;
/// Trailing inset of a shortcut hint.
const HINT_INSET: i32 = 14;
/// Gap between a label and its hint when sizing a card.
const HINT_GAP: i32 = 28;

/// Row pitch: 30 px at the default text size, growing with larger text.
pub fn item_h() -> i32 {
    30.max(tpx(LABEL_PX) as i32 + 14)
}
pub fn label_px() -> u32 {
    tpx(LABEL_PX)
}
pub fn hint_px() -> u32 {
    tpx(HINT_PX)
}

/// Menu colours. `card`, `hover` and `sep` are `0xAARRGGBB` (blended).
#[derive(Clone, Copy)]
pub struct MenuPalette {
    pub card: u32,
    pub text: u32,
    pub dim: u32,
    pub hot_text: u32,
    pub hot_hint: u32,
    pub hover: u32,
    pub sep: u32,
    pub shadow_alpha: u32,
}

impl MenuPalette {
    /// The shell's menu palette (same values as `wm::palette`).
    pub fn system(dark: bool) -> MenuPalette {
        let pick = |l: u32, d: u32| if dark { d } else { l };
        MenuPalette {
            card: pick(0xF2FBFBFE, 0xF224272F),
            text: pick(0x2B2D3A, 0xE8EAF1),
            dim: pick(0x83869A, 0x959AAD),
            hot_text: 0xFFFFFF,
            hot_hint: 0xE6E8F0,
            hover: 0x6000_0000 | (crate::design::color::accent() & 0xFF_FFFF),
            sep: 0x1800_0000,
            shadow_alpha: 0x2A,
        }
    }
}

/// One dropdown row. `check: Some(on)` gives the row a check-mark column
/// (all rows of a menu with checks should pass `Some` so labels line up).
#[derive(Clone, Copy)]
pub struct Item<'a> {
    pub label: &'a str,
    pub hint: &'a str,
    pub enabled: bool,
    pub check: Option<bool>,
}

impl<'a> Item<'a> {
    pub fn new(label: &'a str, hint: &'a str) -> Item<'a> {
        Item { label, hint, enabled: true, check: None }
    }
}

/// A row: an item, or `None` for a separator.
pub type Row<'a> = Option<Item<'a>>;

/// Card height for `rows` (separators are `true` in `seps`).
pub fn height_of(seps: impl IntoIterator<Item = bool>) -> i32 {
    let ih = item_h();
    2 * PAD_Y + seps.into_iter().map(|s| if s { SEP_H } else { ih }).sum::<i32>()
}

/// Card height for `rows`.
pub fn height(rows: &[Row]) -> i32 {
    height_of(rows.iter().map(|r| r.is_none()))
}

/// Index of the (non-separator) row under `y` in a card at `card`, given
/// the rows' separator flags. `x` must be inside the card too.
pub fn row_at_of(card: Rect, seps: impl IntoIterator<Item = bool>, x: i32, y: i32) -> Option<usize> {
    if !card.contains(x, y) {
        return None;
    }
    let ih = item_h();
    let mut ry = card.y + PAD_Y;
    for (i, sep) in seps.into_iter().enumerate() {
        let h = if sep { SEP_H } else { ih };
        if !sep && y >= ry && y < ry + h {
            return Some(i);
        }
        ry += h;
    }
    None
}

/// [`row_at_of`] for `rows`.
pub fn row_at(card: Rect, rows: &[Row], x: i32, y: i32) -> Option<usize> {
    row_at_of(card, rows.iter().map(|r| r.is_none()), x, y)
}

/// Width a card needs to fit `label` + `hint` (with a check column when
/// `checks`); take the max over the rows (and a sensible minimum).
pub fn item_width(c: &mut Canvas, label: &str, hint: &str, checks: bool) -> i32 {
    let lw = c.measure_text_px(label, label_px());
    let hw = if hint.is_empty() { 0 } else { HINT_GAP + c.measure_text_px(hint, hint_px()) };
    INSET + if checks { CHECK_COL } else { 0 } + lw + hw + HINT_INSET + 4
}

/// Card width for `rows`, at least `min_w`.
pub fn width(c: &mut Canvas, rows: &[Row], min_w: i32) -> i32 {
    let checks = rows.iter().flatten().any(|r| r.check.is_some());
    rows.iter().flatten().map(|r| item_width(c, r.label, r.hint, checks)).fold(min_w, i32::max)
}

/// The card itself: soft shadow + frosted fill.
pub fn draw_card(c: &mut Canvas, card: Rect, pal: &MenuPalette) {
    c.soft_shadow_round(card.x, card.y, card.w, card.h, RADIUS, 4, 18, pal.shadow_alpha);
    c.fill_round_rect_blend(card.x, card.y, card.w, card.h, RADIUS, pal.card);
}

/// A separator row whose top is at `y`.
pub fn draw_separator(c: &mut Canvas, card: Rect, y: i32, pal: &MenuPalette) {
    c.fill_rect_alpha(card.x + 10, y + SEP_H / 2, card.w.saturating_sub(20), 1, pal.sep);
}

/// An item row whose top is at `y`; `hot` = hovered / keyboard-selected.
pub fn draw_item(c: &mut Canvas, card: Rect, y: i32, it: &Item, hot: bool, pal: &MenuPalette) {
    let ih = item_h();
    let (cx, cw) = (card.x, card.w as i32);
    let hot = hot && it.enabled;
    if hot {
        c.fill_round_rect_blend(cx + 5, y + 2, card.w.saturating_sub(10), (ih - 4).max(1) as u32, 7, pal.hover);
    }
    let col = if !it.enabled { pal.dim } else if hot { pal.hot_text } else { pal.text };
    let (lpx, hpx) = (label_px(), hint_px());
    let ty = y + (ih - lpx as i32) / 2;
    let mut lead = INSET;
    if let Some(on) = it.check {
        if on {
            let kx = mirror_x(cx + 13, 12, cx, cw);
            let ky = y + ih / 2 - 5;
            c.stroke_line_aa(kx, ky + 5, kx + 4, ky + 9, 2, col);
            c.stroke_line_aa(kx + 4, ky + 9, kx + 11, ky, 2, col);
        }
        lead += CHECK_COL;
    }
    let hw = if it.hint.is_empty() { 0 } else { c.measure_text_px(it.hint, hpx) };
    // Keep a long label clear of the hint column.
    let avail = (cw - lead - HINT_INSET - if hw > 0 { hw + 12 } else { 0 }).max(8);
    let lw = c.measure_text_px(it.label, lpx).min(avail);
    let lx = mirror_x(cx + lead, lw, cx, cw);
    let clip = c.push_clip(lx, y, lw.max(0) as u32, ih as u32);
    // An RTL label measured wider than `avail` keeps its start (right) edge.
    let full = c.measure_text_px(it.label, lpx);
    let draw_x = if is_rtl() && full > lw { lx + lw - full } else { lx };
    c.draw_text_px(draw_x, ty, it.label, col, lpx);
    c.restore_clip(clip);
    if hw > 0 {
        let hcol = if hot { pal.hot_hint } else { pal.dim };
        c.draw_text_px(mirror_x(cx + cw - HINT_INSET - hw, hw, cx, cw), ty + 1, it.hint, hcol, hpx);
    }
}

/// The whole card: shadow, fill and every row; `hot` is the hovered row
/// index (or -1).
pub fn draw(c: &mut Canvas, card: Rect, rows: &[Row], hot: i32, pal: &MenuPalette) {
    draw_card(c, card, pal);
    let ih = item_h();
    let mut y = card.y + PAD_Y;
    for (i, r) in rows.iter().enumerate() {
        match r {
            None => {
                draw_separator(c, card, y, pal);
                y += SEP_H;
            }
            Some(it) => {
                draw_item(c, card, y, it, hot == i as i32, pal);
                y += ih;
            }
        }
    }
}

/// Next actionable row from `cur` in direction `dir` (±1), wrapping; -1 when
/// the menu has none. `enabled[i]` is false for separators and disabled rows.
pub fn step(enabled: &[bool], cur: i32, dir: i32) -> i32 {
    let n = enabled.len() as i32;
    if n == 0 || !enabled.iter().any(|&e| e) {
        return -1;
    }
    let mut i = if cur < 0 { if dir > 0 { -1 } else { n } } else { cur };
    for _ in 0..n {
        i = (i + dir).rem_euclid(n);
        if enabled[i as usize] {
            return i;
        }
    }
    -1
}

/// `enabled` flags for [`step`] from `rows`.
pub fn enabled_flags(rows: &[Row]) -> Vec<bool> {
    rows.iter().map(|r| r.map_or(false, |i| i.enabled)).collect()
}

/// A menu-bar title button: a soft pill (the text colour blended over the
/// bar) while its menu is open or hovered, the label centred.
pub fn draw_bar_title(c: &mut Canvas, r: Rect, label: &str, px: u32, fg: u32, open: bool, hover: bool) {
    if open || hover {
        let a: u32 = if open { 0x24 } else { 0x14 };
        c.fill_round_rect_blend(r.x, r.y, r.w, r.h, 6, (a << 24) | (fg & 0xFF_FFFF));
    }
    let w = c.measure_text_px(label, px);
    c.draw_text_px(r.x + (r.w as i32 - w) / 2, r.y + (r.h as i32 - px as i32) / 2, label, fg, px);
}
