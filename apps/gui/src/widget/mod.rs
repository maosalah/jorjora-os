//! A small retained-mode widget toolkit for the MikroOS GUI.
//!
//! Widgets hold absolute-screen `Rect` bounds and draw themselves into a
//! `Canvas` via a `DrawCtx` (the drawing "context": canvas + theme). Input is
//! delivered through an `EventCtx` (mouse position + edge-triggered press/release)
//! and a widget reports back a `WidgetEvent`. A `Panel` is a container that lays
//! its children out and routes events to them.
//!
//! Allocation discipline: trait objects (`Box<dyn Widget>`) and widget trees are
//! built ONCE (the bump allocator never frees) — never per frame.

#![allow(dead_code)]


use crate::canvas::Canvas;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        Rect { x, y, w, h }
    }
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w as i32 && py < self.y + self.h as i32
    }
    pub fn inset(&self, dx: i32, dy: i32) -> Rect {
        Rect::new(
            self.x + dx,
            self.y + dy,
            self.w.saturating_sub((dx * 2) as u32),
            self.h.saturating_sub((dy * 2) as u32),
        )
    }
    /// Smallest rect covering both `self` and `o`.
    pub fn union(&self, o: Rect) -> Rect {
        let x0 = self.x.min(o.x);
        let y0 = self.y.min(o.y);
        let x1 = (self.x + self.w as i32).max(o.x + o.w as i32);
        let y1 = (self.y + self.h as i32).max(o.y + o.h as i32);
        Rect::new(x0, y0, (x1 - x0).max(0) as u32, (y1 - y0).max(0) as u32)
    }
    /// Grow by `d` pixels on every side.
    pub fn expand(&self, d: i32) -> Rect {
        Rect::new(self.x - d, self.y - d, (self.w as i32 + 2 * d).max(0) as u32, (self.h as i32 + 2 * d).max(0) as u32)
    }
}

/// Colors + metrics shared across the UI.
#[derive(Clone, Copy)]
pub struct Theme {
    pub fg: u32,
    pub muted: u32,
    pub panel: u32,
    pub border: u32,
    pub accent: u32,
    pub button: u32,
    pub button_hover: u32,
    pub button_press: u32,
    pub text_scale: u32,
    /// System-wide text size in percent (Settings → Accessibility → Text
    /// size; `DesktopConfig::text_scale`). Widgets size their text through
    /// [`Theme::px`] so one token scales every control.
    pub text_pct: u32,
}

// ── System-wide text scale token ────────────────────────────────────────────
use core::sync::atomic::{AtomicU32, Ordering as AtOrd};
/// 0 = not loaded yet (read `DesktopConfig::text_scale` on first use).
static TEXT_PCT: AtomicU32 = AtomicU32::new(0);

/// The system-wide text scale in percent (100 = default). Loaded lazily from
/// `/etc/system/desktop.conf`; Settings calls [`set_text_scale_pct`] so the
/// change is live in the compositor process, and external apps pick it up at
/// launch (or by calling [`reload_text_scale`]).
pub fn text_scale_pct() -> u32 {
    let v = TEXT_PCT.load(AtOrd::Relaxed);
    if v != 0 {
        return v;
    }
    reload_text_scale()
}
/// Re-read the text scale from `DesktopConfig`.
pub fn reload_text_scale() -> u32 {
    let v = (crate::desktop_config::DesktopConfig::load().text_scale as u32).clamp(80, 200);
    TEXT_PCT.store(v, AtOrd::Relaxed);
    v
}
/// Set the process's text scale (does not persist — `DesktopConfig` does).
pub fn set_text_scale_pct(pct: u32) {
    TEXT_PCT.store(pct.clamp(80, 200), AtOrd::Relaxed);
}
/// `base` text pixel height scaled by the system text size.
#[inline]
pub fn tpx(base: u32) -> u32 {
    (base * text_scale_pct() + 50) / 100
}

impl Theme {
    /// Flat dark theme: light text + dark controls, to read on the dark window
    /// body. (Kept named `light` so existing call sites are unchanged.)
    pub fn light() -> Self {
        // The in-process window body is a light card (WIN_BODY ≈ 0xF7F8FB), so the
        // toolkit is a LIGHT theme: dark ink text + frosted light-grey controls that
        // read on white. (A dark fg here made labels invisible on the card.)
        Theme {
            fg: 0x2B2D3A,    // ink — primary text on the light card
            muted: 0x787E92, // secondary text
            panel: 0xF7F8FB,
            border: 0xCFD5E3, // soft hairline that defines wells on white
            accent: crate::design::color::accent(), // theme accent (Settings → Theme)
            button: 0xEBEEF5,       // light frosted control surface
            button_hover: 0xDFE4EF,
            button_press: 0xCDD3E3,
            text_scale: 2,
            text_pct: text_scale_pct(),
        }
    }
    /// `base` px scaled by this theme's text size (e.g. `px(16)` for body text).
    #[inline]
    pub fn px(&self, base: u32) -> u32 {
        (base * self.text_pct.max(1) + 50) / 100
    }
    /// True for a dark palette (light text) — dialogs and popups pick their
    /// card colour from this so they match the host window.
    pub fn is_dark(&self) -> bool {
        let (r, g, b) = ((self.fg >> 16) & 0xFF, (self.fg >> 8) & 0xFF, self.fg & 0xFF);
        r * 3 + g * 6 + b > 1300
    }
    /// A dark variant (light text on dark controls) for apps with dark chrome
    /// (Notepad, Paint, the file dialog) — same tokens `wm::palette::theme`
    /// uses in dark mode.
    pub fn dark() -> Self {
        let mut t = Theme::light();
        t.fg = 0xE8EAF1;
        t.muted = 0x9AA0B2;
        t.panel = 0x1F222B;
        t.border = 0x3A3E4B;
        t.button = 0x2C303B;
        t.button_hover = 0x363A47;
        t.button_press = 0x424757;
        t
    }
}

/// Drawing context handed to `Widget::draw`.
pub struct DrawCtx<'a> {
    pub canvas: &'a mut Canvas,
    pub theme: &'a Theme,
}

/// Input context handed to `Widget::on_event` (edge-triggered).
#[derive(Clone, Copy)]
pub struct EventCtx {
    pub mx: i32,
    pub my: i32,
    pub left_down: bool,
    pub pressed: bool,        // left button just went down this frame
    pub released: bool,       // left button just went up this frame
    pub right_pressed: bool,  // right button just went down this frame
    pub wheel: i32,           // scroll-wheel delta this frame (+ = up/away), 0 if none
}

impl EventCtx {
    /// An idle context at (mx, my): no buttons, no edges.
    pub fn at(mx: i32, my: i32) -> EventCtx {
        EventCtx { mx, my, left_down: false, pressed: false, released: false, right_pressed: false, wheel: 0 }
    }
    /// Translate a window-server `MOUSE` message (`kind`, logical x/y,
    /// `buttons` mask) into an edge-triggered context — lets external apps
    /// drive toolkit widgets straight from their event loop.
    pub fn from_ws_mouse(kind: u8, mx: i32, my: i32, buttons: u8) -> EventCtx {
        use crate::wsproto as ws;
        let mut e = EventCtx::at(mx, my);
        e.left_down = buttons & ws::MOUSE_LEFT != 0;
        match kind {
            ws::MOUSE_PRESS => {
                e.pressed = true;
                e.left_down = true;
            }
            ws::MOUSE_RELEASE => {
                e.released = true;
                e.left_down = false;
            }
            ws::MOUSE_AUX_PRESS => e.right_pressed = buttons & ws::MOUSE_RIGHT != 0 || buttons == 0,
            _ => {}
        }
        e
    }
    /// A wheel event (`delta` > 0 = up/away) at (mx, my).
    pub fn wheel_at(mx: i32, my: i32, delta: i32) -> EventCtx {
        let mut e = EventCtx::at(mx, my);
        e.wheel = delta;
        e
    }
}

/// Run `f` with `canvas` set to supersample scale `ss` (logical coordinates
/// in, device pixels out) — how an external app that renders at 2x draws
/// toolkit widgets (dialogs, tooltips, text areas) on its own canvas.
pub fn with_scale<R>(canvas: &mut Canvas, ss: i32, f: impl FnOnce(&mut Canvas) -> R) -> R {
    let old = canvas.scale();
    canvas.set_scale(ss);
    let r = f(canvas);
    canvas.set_scale(old);
    r
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WidgetEvent {
    None,
    Clicked,
    Changed,        // value edited (text input, slider)
    Submitted,      // form submitted / Enter in a field
    Toggled(bool),  // checkbox / switch flipped
    Selected(usize),// radio / dropdown choice
}

/// The pointer shape a widget wants under it (mapped to an SVG cursor by the
/// compositor — see the cursor system).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CursorKind {
    Default,
    Pointer,
    Text,
    ResizeNS,
    ResizeEW,
    ResizeNWSE,
    ResizeNESW,
    /// Precise targeting (area selection, drawing tools).
    Crosshair,
}

pub trait Widget {
    fn bounds(&self) -> Rect;
    fn set_bounds(&mut self, r: Rect);
    fn draw(&mut self, ctx: &mut DrawCtx);
    fn on_event(&mut self, _ev: &EventCtx) -> WidgetEvent {
        WidgetEvent::None
    }
    /// Handle a keyboard byte; return true if consumed (needs redraw).
    fn on_key(&mut self, _b: u8) -> bool {
        false
    }
    /// Per-frame poll for widgets backed by asynchronous work (e.g. a terminal
    /// draining a running child's output). Return true if anything changed and
    /// the widget needs redrawing. Called every compositor frame.
    fn tick(&mut self) -> bool {
        false
    }
    /// True if this widget holds keyboard focus (a text field being edited). Used
    /// to route `on_key` to the right field inside a container.
    fn has_focus(&self) -> bool {
        false
    }
    /// True if the widget can take keyboard focus via Tab traversal (text
    /// fields, buttons, checkboxes, switches, lists — or a container holding
    /// any of them).
    fn focusable(&self) -> bool {
        false
    }
    /// Give (`true`) or take (`false`) keyboard focus programmatically — used by
    /// Tab traversal in [`Panel`]. Leaf widgets draw a focus ring while focused.
    fn set_focus_state(&mut self, _f: bool) {}
    /// Containers: advance focus among their own children (`dir` = +1 Tab,
    /// -1 Shift+Tab). Returns false when focus runs off the end, so the
    /// enclosing container moves on. Leaves return false.
    fn focus_traverse(&mut self, _dir: i32) -> bool {
        false
    }
    /// True while the widget owns an open popup (dropdown list, picker calendar)
    /// — its container then routes pointer input to it exclusively.
    fn overlay_active(&self) -> bool {
        false
    }
    /// Draw a popup layer ABOVE sibling widgets (open dropdown list, etc).
    fn draw_overlay(&mut self, _ctx: &mut DrawCtx) {}
    /// The pointer shape this widget wants at (mx, my).
    fn cursor_hint(&self, _mx: i32, _my: i32) -> CursorKind {
        CursorKind::Default
    }
    /// Switch a multi-page widget (e.g. Settings) to page `page`; returns true
    /// if it changed. Lets the window manager re-use an open window ("open
    /// Settings on Sound") without knowing the widget's concrete type.
    fn show_page(&mut self, _page: u8) -> bool {
        false
    }
    /// Set the logical content size (for surfaces sized independently of bounds,
    /// e.g. an external window's shared-memory surface). Default: no-op.
    fn set_content_size(&mut self, _w: u32, _h: u32) {}
    /// Composite this content translucently at `alpha` (255 = opaque). Only
    /// external (client) surfaces implement it.
    fn set_glass(&mut self, _alpha: u32) {}
    /// Layout measure pass: the smallest size this widget can be laid out at
    /// (logical px). Containers never shrink a child below it. Default: a
    /// widget is happy at any size.
    fn min_size(&self) -> (u32, u32) {
        (0, 0)
    }
    /// Layout measure pass: the size this widget would like. Containers give
    /// it this along the main axis unless the child has a flex weight.
    /// Default: its current bounds (what callers set before adding it).
    fn pref_size(&self) -> (u32, u32) {
        let b = self.bounds();
        (b.w, b.h)
    }
}

const FIELD_BG: u32 = 0xEFF1F7; // recessed frosted input well (light card)
const FIELD_BORDER: u32 = 0xCFD5E3; // soft edge that defines wells on white
const TRACK_OFF: u32 = 0xDBDFEA; // unfilled track / off state (light)

// Frosted-glass control fills: drawn with `fill_round_rect_blend` so the surface
// behind bleeds through (like the greeter's frosted pills). Neutral fills are 80%
// opaque (clearly translucent but contrast preserved); accent/active fills stay
// 94% so the brand color reads vivid. Glassiness is supersampled in 2× windows.
const GLASS_A: u32 = 0xCC00_0000; // 80% — button/field/track
const GLASS_ACCENT_A: u32 = 0xF000_0000; // 94% — primary/active/checked
/// Combine a `0x00RRGGBB` color with a glass alpha for `fill_round_rect_blend`.
#[inline]
pub(crate) fn glass(color: u32, alpha: u32) -> u32 {
    alpha | (color & 0x00ff_ffff)
}

/// Small check-mark stroke (for checkboxes).
fn draw_check(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    let t = (s / 7).max(2) as u32;
    // short up-stroke
    for k in 0..(s / 3).max(2) {
        canvas.fill_rect(x + s / 4 + k, y + s / 2 + k, t, t, col);
    }
    // long down-stroke
    for k in 0..(s / 2).max(3) {
        canvas.fill_rect(x + s / 4 + (s / 3).max(2) + k, y + s / 2 + (s / 3).max(2) - k, t, t, col);
    }
}

/// Down/▾ chevron used by dropdowns/pickers.
fn draw_chevron(canvas: &mut Canvas, cx: i32, cy: i32, col: u32) {
    for k in 0..5 {
        canvas.fill_rect(cx - 4 + k, cy - 2 + k, 1, 1, col);
        canvas.fill_rect(cx + 4 - k, cy - 2 + k, 1, 1, col);
    }
}

// ── TextInput ────────────────────────────────────────────────────────────────

// ── controls (split by group) ─────────────────────────────────────────────────
mod basic;
mod clipboard;
mod container;
mod dialog;
mod list;
mod pickers;
mod progress;
mod scroll;
mod scrollview;
mod tabs;
mod text;
mod textarea;
mod tooltip;
pub mod menu_style;
pub mod line_edit;
pub use line_edit::{EditColors, EditResult, LineEdit};

pub use basic::*;
pub use clipboard::*;
pub use container::*;
pub use dialog::*;
pub use list::*;
pub use pickers::*;
pub use progress::*;
pub use scroll::*;
pub use scrollview::*;
pub use tabs::*;
pub use text::*;
pub use textarea::*;
pub use tooltip::*;

/// Keyboard focus ring drawn around a focused control (Tab traversal cue):
/// a 2px accent outline just outside `r`.
pub(crate) fn draw_focus_ring(canvas: &mut Canvas, r: Rect, radius: u32, accent: u32) {
    let o = r.expand(2);
    canvas.stroke_round_rect_aa(o.x, o.y, o.w, o.h, radius + 2, accent);
    let o2 = r.expand(3);
    canvas.stroke_round_rect_aa(o2.x, o2.y, o2.w, o2.h, radius + 3, crate::design::mix(accent, 0xFFFFFF, 120));
}

/// Base direction of a paragraph: its first strong character decides; a
/// paragraph with none (empty, digits, punctuation) follows the UI locale.
pub fn para_is_rtl(text: &str) -> bool {
    use crate::text_layout::bidi::{bidi_class, BidiClass};
    for c in text.chars() {
        match bidi_class(c as u32) {
            BidiClass::L => return false,
            BidiClass::R | BidiClass::AL => return true,
            _ => {}
        }
    }
    crate::i18n::is_rtl()
}

/// `text` shortened with a trailing ellipsis so it measures at most `max_w`
/// px at glyph height `px` (the px-based twin of `Canvas::fit_text`).
pub fn fit_px(canvas: &mut Canvas, text: &str, px: u32, max_w: i32) -> alloc::string::String {
    if canvas.measure_text_px(text, px) <= max_w {
        return alloc::string::String::from(text);
    }
    let mut base: alloc::string::String = text.into();
    while !base.is_empty() {
        base.pop();
        let cand = alloc::format!("{}…", base.trim_end());
        if canvas.measure_text_px(&cand, px) <= max_w {
            return cand;
        }
    }
    alloc::string::String::from("…")
}

/// [`wrap_text`] at glyph height `px` instead of a bitmap scale.
pub fn wrap_text_px(canvas: &mut Canvas, text: &str, px: u32, max_w: i32) -> alloc::vec::Vec<alloc::string::String> {
    use alloc::string::String;
    let mut out = alloc::vec::Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for word in para.split(' ') {
            let cand = if line.is_empty() { String::from(word) } else { alloc::format!("{} {}", line, word) };
            if canvas.measure_text_px(&cand, px) <= max_w {
                line = cand;
                continue;
            }
            if !line.is_empty() {
                out.push(core::mem::take(&mut line));
            }
            let mut piece = String::new();
            for ch in word.chars() {
                piece.push(ch);
                if canvas.measure_text_px(&piece, px) > max_w && piece.chars().count() > 1 {
                    let last = piece.pop().unwrap_or(' ');
                    out.push(core::mem::take(&mut piece));
                    piece.push(last);
                }
            }
            line = piece;
        }
        out.push(line);
    }
    out
}

/// Split `text` into lines that fit `max_w` px at text `scale` (greedy word
/// wrap; a single over-long word is hard-broken). Explicit `\n` is honoured.
pub fn wrap_text(canvas: &mut Canvas, text: &str, scale: u32, max_w: i32) -> alloc::vec::Vec<alloc::string::String> {
    use alloc::string::String;
    let mut out = alloc::vec::Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for word in para.split(' ') {
            let cand = if line.is_empty() { String::from(word) } else { alloc::format!("{} {}", line, word) };
            if canvas.measure_text(&cand, scale) <= max_w {
                line = cand;
                continue;
            }
            if !line.is_empty() {
                out.push(core::mem::take(&mut line));
            }
            // Hard-break a word wider than the line.
            let mut piece = String::new();
            for ch in word.chars() {
                piece.push(ch);
                if canvas.measure_text(&piece, scale) > max_w && piece.chars().count() > 1 {
                    let last = piece.pop().unwrap_or(' ');
                    out.push(core::mem::take(&mut piece));
                    piece.push(last);
                }
            }
            line = piece;
        }
        out.push(line);
    }
    out
}
