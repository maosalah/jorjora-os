//! Right-to-left behaviour of the toolkit widgets (apps/gui/src/widget/*):
//! mirrored layout, hit-testing that matches the drawn geometry, and arrow
//! keys that follow the visual direction. Each test switches the process
//! locale to Arabic and restores English before returning.

use mikro_gui_host_tests::canvas::Canvas;
use mikro_gui_host_tests::i18n::{self, Locale};
use mikro_gui_host_tests::widget::*;
use mikro_gui_host_tests::{pixels, serial, ui_font};

fn ev(mx: i32, my: i32, left_down: bool, pressed: bool, released: bool) -> EventCtx {
    EventCtx { mx, my, left_down, pressed, released, right_pressed: false, wheel: 0 }
}
fn press(x: i32, y: i32) -> EventCtx { ev(x, y, true, true, false) }
fn release(x: i32, y: i32) -> EventCtx { ev(x, y, false, false, true) }
fn keys(w: &mut dyn Widget, bytes: &[u8]) {
    for &b in bytes {
        w.on_key(b);
    }
}
const LEFT: &[u8] = b"\x1b[D";
const RIGHT: &[u8] = b"\x1b[C";

fn canvas(w: u32, h: u32) -> Canvas {
    let mut c = Canvas::new(w, h);
    c.set_ttf(ui_font());
    c
}
fn draw(w: &mut dyn Widget, c: &mut Canvas) {
    let theme = Theme::light();
    w.draw(&mut DrawCtx { canvas: c, theme: &theme });
}

/// Restores the English locale when dropped (also on a failed assert).
struct Rtl;
impl Rtl {
    fn on() -> Rtl {
        i18n::set_locale(Locale::Ar);
        Rtl
    }
}
impl Drop for Rtl {
    fn drop(&mut self) {
        i18n::set_locale(Locale::En);
    }
}

/// Does any pixel in columns `[x0, x1)` × rows `[y0, y1)` differ from `bg`?
fn ink(c: &Canvas, w: u32, (x0, x1): (i32, i32), (y0, y1): (i32, i32), bg: u32) -> bool {
    let px = pixels(c);
    (y0..y1).any(|y| (x0..x1).any(|x| px[(y as u32 * w + x as u32) as usize] & 0xFF_FFFF != bg & 0xFF_FFFF))
}

// ── Panel ────────────────────────────────────────────────────────────────────

#[test]
fn horizontal_panel_mirrors_by_default_and_ltr_opts_out() {
    let _g = serial();
    let _rtl = Rtl::on();
    let mut p = Panel::new(Layout::Horizontal).add(Spacer::fixed(50, 10)).add(Spacer::fixed(60, 10));
    p.pad = 0;
    p.gap = 0;
    p.set_bounds(Rect::new(0, 0, 200, 20));
    assert_eq!(p.children[0].bounds().x, 150, "first child on the right");
    assert_eq!(p.children[1].bounds().x, 90);

    let mut q = Panel::new(Layout::Horizontal).add(Spacer::fixed(50, 10)).add(Spacer::fixed(60, 10)).ltr();
    q.pad = 0;
    q.gap = 0;
    q.set_bounds(Rect::new(0, 0, 200, 20));
    assert_eq!(q.children[0].bounds().x, 0, ".ltr() keeps the LTR order");
    assert_eq!(q.children[1].bounds().x, 50);
}

#[test]
fn panel_relayouts_after_live_locale_switch() {
    let _g = serial();
    let mut p = Panel::new(Layout::Horizontal).add(Spacer::fixed(50, 10));
    p.pad = 0;
    p.set_bounds(Rect::new(0, 0, 200, 20));
    assert_eq!(p.children[0].bounds().x, 0);
    let mut c = canvas(200, 20);
    let _rtl = Rtl::on();
    draw(&mut *p, &mut c);
    assert_eq!(p.children[0].bounds().x, 150, "draw picks up the new direction");
}

#[test]
fn absolute_panel_mirrors_children() {
    let _g = serial();
    let _rtl = Rtl::on();
    let mut a = Spacer::fixed(30, 10);
    a.set_bounds(Rect::new(10, 5, 30, 10));
    let mut p = Panel::new(Layout::Absolute).add(a);
    p.pad = 0;
    p.set_bounds(Rect::new(100, 0, 200, 50));
    // LTR x = 100 + 10; mirrored: right edge 300 - 10 - 30.
    assert!(p.children[0].bounds() == Rect::new(260, 5, 30, 10));
    p.set_bounds(Rect::new(100, 0, 200, 50));
    assert!(p.children[0].bounds() == Rect::new(260, 5, 30, 10), "idempotent");
}

// ── Slider ───────────────────────────────────────────────────────────────────

#[test]
fn slider_fills_from_the_right_in_rtl() {
    let _g = serial();
    let _rtl = Rtl::on();
    let mut s = Slider::new("Volume", 50);
    // LTR track: x 110..290 (label column 110, 10px end pad) → mirrored 10..190.
    s.set_bounds(Rect::new(0, 0, 300, 28));
    assert!(s.on_event(&press(190, 14)) == WidgetEvent::Changed);
    s.on_event(&release(190, 14));
    assert_eq!(s.value, 0, "right end of the track is the minimum");
    s.on_event(&press(10, 14));
    s.on_event(&release(10, 14));
    assert_eq!(s.value, 100, "left end is the maximum");
    s.on_event(&press(100, 14));
    s.on_event(&release(100, 14));
    assert_eq!(s.value, 50);
}

#[test]
fn slider_arrow_keys_follow_visual_direction() {
    let _g = serial();
    let mut s = Slider::new("Volume", 50);
    s.set_bounds(Rect::new(0, 0, 300, 28));
    assert!(s.focusable());
    s.set_focus_state(true);
    keys(&mut *s, RIGHT);
    assert_eq!(s.value, 55, "LTR: Right increases");
    assert!(s.on_event(&EventCtx::at(0, 100)) == WidgetEvent::Changed, "key change is reported");
    let _rtl = Rtl::on();
    keys(&mut *s, LEFT);
    assert_eq!(s.value, 60, "RTL: Left increases");
    keys(&mut *s, RIGHT);
    keys(&mut *s, RIGHT);
    assert_eq!(s.value, 50);
}

// ── Switch / Checkbox ────────────────────────────────────────────────────────

#[test]
fn switch_track_moves_to_the_left_in_rtl() {
    let _g = serial();
    let mut c = canvas(300, 30);
    let mut s = Switch::new("", false);
    s.set_bounds(Rect::new(0, 0, 300, 30));
    let bg = 0x000000;
    c.clear(bg);
    draw(&mut *s, &mut c);
    assert!(ink(&c, 300, (254, 300), (0, 30), bg), "LTR: track on the right");
    assert!(!ink(&c, 300, (0, 46), (0, 30), bg));
    let _rtl = Rtl::on();
    c.clear(bg);
    draw(&mut *s, &mut c);
    assert!(ink(&c, 300, (0, 46), (0, 30), bg), "RTL: track on the left");
    assert!(!ink(&c, 300, (254, 300), (0, 30), bg));
}

#[test]
fn checkbox_box_on_the_right_in_rtl() {
    let _g = serial();
    let _rtl = Rtl::on();
    let mut c = canvas(200, 30);
    let mut cb = Checkbox::new("", true);
    cb.set_bounds(Rect::new(0, 0, 200, 30));
    let bg = 0x000000;
    c.clear(bg);
    draw(&mut *cb, &mut c);
    assert!(ink(&c, 200, (180, 200), (0, 30), bg));
    assert!(!ink(&c, 200, (0, 150), (0, 30), bg));
}

// ── DatePicker ───────────────────────────────────────────────────────────────

#[test]
fn date_picker_nav_arrows_swap_in_rtl() {
    let _g = serial();
    let _rtl = Rtl::on();
    let mut d = DatePicker::new(2026, 6, 16);
    d.set_bounds(Rect::new(0, 0, 230, 32));
    d.on_event(&press(10, 10));
    assert!(d.overlay_active());
    // Popup at y = 34, x 0..230. In RTL the left arrow is "next month".
    d.on_event(&press(10, 44));
    // July 2026 starts on a Wednesday: column 4 from Saturday, mirrored to
    // x 68..98 on the first grid row (y 92..118).
    assert!(d.on_event(&press(80, 100)) == WidgetEvent::Changed);
    assert_eq!((d.year, d.month, d.day), (2026, 7, 1));
}

// ── ListView ─────────────────────────────────────────────────────────────────

#[test]
fn list_view_text_right_aligned_in_rtl() {
    let _g = serial();
    let mut c = canvas(300, 120);
    let mut l = ListView::new(&["a"]);
    l.set_bounds(Rect::new(0, 0, 300, 120));
    let _rtl = Rtl::on();
    draw(&mut *l, &mut c);
    let px = pixels(&c);
    // The single glyph sits near the right edge of row 0 (y 0..34).
    let dark = |x: i32, y: i32| (px[(y * 300 + x) as usize] & 0xFF) < 0x80;
    assert!((8..30).any(|y| (250..292).any(|x| dark(x, y))), "row text near the right edge");
    assert!(!(8..30).any(|y| (8..60).any(|x| dark(x, y))), "nothing at the left");
}

// ── TextInput ────────────────────────────────────────────────────────────────

#[test]
fn text_input_scrolls_long_rtl_text_to_the_caret() {
    let _g = serial();
    let _rtl = Rtl::on();
    let mut c = canvas(160, 40);
    let mut t = TextInput::new("");
    t.set_bounds(Rect::new(0, 0, 160, 32));
    let s = "مرحبا بالعالم هذا نص طويل جدا لا يتسع في الحقل";
    t.set_text(s);
    t.set_focus(true); // caret at the logical end = the visual left end
    draw(&mut *t, &mut c);
    // The caret is scrolled into view at the left inner edge, so a click
    // there keeps it at the end: typing appends.
    t.on_event(&press(10, 16));
    t.on_event(&release(10, 16));
    keys(&mut *t, "ب".as_bytes());
    assert_eq!(t.value(), alloc_concat(s, "ب"));
}

fn alloc_concat(a: &str, b: &str) -> String {
    let mut s = String::from(a);
    s.push_str(b);
    s
}

// ── TextArea ─────────────────────────────────────────────────────────────────

#[test]
fn textarea_right_aligns_rtl_paragraphs() {
    let _g = serial();
    let (w, h) = (400u32, 120u32);
    let mut c = canvas(w, h);
    let mut a = TextArea::new();
    a.set_bounds(Rect::new(0, 0, w, h));
    a.set_text("مرحبا\nhello");
    let bg = a.style.bg;
    draw(&mut *a, &mut c);
    let lh = (h as i32 - 8) / 4; // generous: first row only
    let row0 = (4, 4 + lh.min(20));
    assert!(ink(&c, w, (300, 395), row0, bg), "Arabic paragraph is right-aligned");
    assert!(!ink(&c, w, (0, 150), row0, bg));
    // The caret maps to the drawn position: a click at the right end of the
    // Arabic row is its logical start; Left (visual) moves forward.
    a.set_focus(true);
    draw(&mut *a, &mut c);
    a.on_event(&press(389, 10));
    a.on_event(&release(389, 10));
    assert_eq!(a.caret(), (0, 0));
    keys(&mut *a, LEFT);
    assert_eq!(a.caret(), (0, 1), "Left moves toward the end in an RTL paragraph");
    keys(&mut *a, RIGHT);
    assert_eq!(a.caret(), (0, 0));
}

#[test]
fn textarea_empty_line_follows_locale() {
    let _g = serial();
    let (w, h) = (300u32, 60u32);
    let mut c = canvas(w, h);
    let mut a = TextArea::new();
    a.set_bounds(Rect::new(0, 0, w, h));
    a.set_focus(true);
    let _rtl = Rtl::on();
    draw(&mut *a, &mut c);
    // Typing a digit (no strong direction) in an RTL locale starts at the right.
    keys(&mut *a, b"1");
    let bg = a.style.bg;
    a.set_focus(false);
    draw(&mut *a, &mut c);
    assert!(ink(&c, w, (240, 295), (4, 24), bg));
    assert!(!ink(&c, w, (0, 100), (4, 24), bg));
}
