//! Tests for the wave-3 toolkit additions: Panel flex/measure layout,
//! TabView, TextArea, Dialog (input + keyboard), clipboard helpers and the
//! text-scale token.

use mikro_gui_host_tests::canvas::Canvas;
use mikro_gui_host_tests::widget::*;
use mikro_gui_host_tests::{serial, sys, ui_font};

fn ev(mx: i32, my: i32, left_down: bool, pressed: bool, released: bool) -> EventCtx {
    EventCtx { mx, my, left_down, pressed, released, right_pressed: false, wheel: 0 }
}
fn press(x: i32, y: i32) -> EventCtx { ev(x, y, true, true, false) }
fn drag(x: i32, y: i32) -> EventCtx { ev(x, y, true, false, false) }
fn release(x: i32, y: i32) -> EventCtx { ev(x, y, false, false, true) }
fn keys(w: &mut dyn Widget, bytes: &[u8]) {
    for &b in bytes {
        w.on_key(b);
    }
}
fn canvas(w: u32, h: u32) -> Canvas {
    let mut c = Canvas::new(w, h);
    c.set_ttf(ui_font());
    c
}
fn draw(w: &mut dyn Widget, c: &mut Canvas) {
    let theme = Theme::light();
    w.draw(&mut DrawCtx { canvas: c, theme: &theme });
}

// ── Panel measure / flex ─────────────────────────────────────────────────────

fn sized(w: u32, h: u32) -> Box<Spacer> {
    Spacer::fixed(w, h)
}

#[test]
fn panel_flex_shares_space_and_reflows() {
    let _g = serial();
    let mut p = Panel::new(Layout::Vertical)
        .add(sized(10, 40))
        .add_flex(sized(10, 0), 1)
        .add_flex(sized(10, 0), 3)
        .add(sized(10, 20));
    p.pad = 0;
    p.gap = 0;
    p.set_bounds(Rect::new(0, 0, 100, 300));
    let hs: Vec<u32> = p.children.iter().map(|c| c.bounds().h).collect();
    assert_eq!(hs[0], 40);
    assert_eq!(hs[3], 20);
    assert_eq!(hs[1] + hs[2], 240, "flex children take the rest");
    assert_eq!(hs[1], 60);
    assert_eq!(hs[2], 180);
    // Children are stacked without overlap and the last ends at the bottom.
    assert_eq!(p.children[3].bounds().y + 20, 300);
    // Reflow on resize: fixed children keep their size, flex ones change.
    p.set_bounds(Rect::new(0, 0, 100, 140));
    let hs: Vec<u32> = p.children.iter().map(|c| c.bounds().h).collect();
    assert_eq!((hs[0], hs[3]), (40, 20));
    assert_eq!(hs[1] + hs[2], 80);
    // And grows back.
    p.set_bounds(Rect::new(0, 0, 100, 300));
    assert_eq!(p.children[2].bounds().h, 180);
}

/// A widget with a minimum size, for the measure pass.
struct MinBox {
    b: Rect,
    min: (u32, u32),
}
impl Widget for MinBox {
    fn bounds(&self) -> Rect { self.b }
    fn set_bounds(&mut self, r: Rect) { self.b = r; }
    fn draw(&mut self, _ctx: &mut DrawCtx) {}
    fn min_size(&self) -> (u32, u32) { self.min }
}

#[test]
fn panel_flex_respects_min_and_measures() {
    let _g = serial();
    let mut p = Panel::new(Layout::Horizontal)
        .add(sized(100, 10))
        .add_flex(Box::new(MinBox { b: Rect::new(0, 0, 0, 0), min: (150, 0) }), 1)
        .add_flex(sized(0, 10), 1);
    p.pad = 0;
    p.gap = 10;
    p.set_bounds(Rect::new(0, 0, 300, 30));
    let ws: Vec<u32> = p.children.iter().map(|c| c.bounds().w).collect();
    assert_eq!(ws[0], 100);
    assert_eq!(ws[1], 150, "flex child pinned at its minimum");
    assert_eq!(ws[2], 30, "the other flex child gets what is left");
    let (mw, _) = p.min_size();
    assert_eq!(mw, 100 + 150 + 0 + 20);
    let (pw, ph) = p.pref_size();
    assert!(pw >= 270 && ph >= 10);
}

#[test]
fn panel_horizontal_rtl_mirroring() {
    let _g = serial();
    let mut p = Panel::new(Layout::Horizontal).add(sized(50, 10)).add(sized(60, 10)).mirrored();
    p.pad = 0;
    p.gap = 0;
    mikro_gui_host_tests::i18n::set_locale(mikro_gui_host_tests::i18n::Locale::Ar);
    p.set_bounds(Rect::new(0, 0, 200, 20));
    mikro_gui_host_tests::i18n::set_locale(mikro_gui_host_tests::i18n::Locale::En);
    assert_eq!(p.children[0].bounds().x, 150, "first child at the right edge in RTL");
    assert_eq!(p.children[1].bounds().x, 90);
}

// ── TabView ──────────────────────────────────────────────────────────────────

#[test]
fn tabview_switches_by_click_and_keys() {
    let _g = serial();
    let mut c = canvas(600, 400);
    let mut t = TabView::sidebar(160)
        .tab("One", Button::new("A"))
        .tab("Two", Button::new("B"))
        .header("Three");
    t.set_bounds(Rect::new(0, 0, 600, 400));
    draw(&mut *t, &mut c);
    assert_eq!(t.selected(), 0);
    let r = t.tab_rect(1);
    let e = t.on_event(&press(r.x + 20, r.y + 5));
    assert!(e == WidgetEvent::Selected(1));
    assert_eq!(t.take_changed(), Some(1));
    assert_eq!(t.take_changed(), None);
    // Content is beside the sidebar and the page was laid out there.
    let cr = t.content_rect();
    assert!(cr.x >= 160);
    assert!(t.page_mut(1).unwrap().bounds() == cr);
    // Ctrl+PageDown → next tab (reported on the next event).
    keys(&mut *t, b"\x1b[6;5~");
    assert!(t.on_event(&EventCtx::at(500, 300)) == WidgetEvent::Selected(2));
    assert!(t.page_mut(2).is_none(), "header-only tab");
    // Focused header: Up arrow goes back.
    t.set_focus_state(true);
    keys(&mut *t, b"\x1b[A");
    assert!(t.on_event(&EventCtx::at(500, 300)) == WidgetEvent::Selected(1));
    draw(&mut *t, &mut c);
}

#[test]
fn tabview_top_strip_and_scroll() {
    let _g = serial();
    let mut t = TabView::top().header("Alpha").header("Beta");
    t.set_bounds(Rect::new(0, 0, 400, 300));
    let r0 = t.tab_rect(0);
    let r1 = t.tab_rect(1);
    assert!(r1.x >= r0.x + r0.w as i32, "tabs laid out left to right");
    assert!(t.content_rect().y >= 40);
    assert!(t.on_event(&press(r1.x + 5, r1.y + 5)) == WidgetEvent::Selected(1));
    // Sidebar with many tabs scrolls with the wheel.
    let mut s = TabView::sidebar(120);
    for i in 0..30 {
        s = s.header(&format!("Tab {i}"));
    }
    s.set_bounds(Rect::new(0, 0, 400, 200));
    let y0 = s.tab_rect(0).y;
    s.on_event(&EventCtx::wheel_at(10, 50, -2));
    assert!(s.tab_rect(0).y < y0);
}

// ── TextArea ─────────────────────────────────────────────────────────────────

fn area(w: u32, h: u32) -> (Box<TextArea>, Canvas) {
    let c = canvas(w, h);
    let mut a = TextArea::new();
    a.set_bounds(Rect::new(0, 0, w, h));
    a.set_focus(true);
    (a, c)
}

#[test]
fn textarea_editing_undo_and_selection() {
    let _g = serial();
    let (mut a, mut c) = area(400, 200);
    keys(&mut *a, b"hello\rworld");
    assert_eq!(a.text(), "hello\nworld");
    assert_eq!(a.caret(), (1, 5));
    assert!(a.modified);
    // Shift+Up selects back to the first line.
    draw(&mut *a, &mut c);
    keys(&mut *a, b"\x1b[1;2A");
    assert_eq!(a.selected_text(), "\nworld");
    keys(&mut *a, &[0x7f]);
    assert_eq!(a.text(), "hello");
    // Undo restores; redo re-applies.
    assert!(a.undo());
    assert_eq!(a.text(), "hello\nworld");
    assert!(a.redo());
    assert_eq!(a.text(), "hello");
    // UTF-8 one byte per call.
    keys(&mut *a, "é".as_bytes());
    assert_eq!(a.text(), "helloé");
    // Ctrl+Left word navigation, Home/End.
    a.set_text("one two three");
    a.set_focus(true);
    keys(&mut *a, b"\x1b[F\x1b[1;5D");
    assert_eq!(a.caret(), (0, 8));
    keys(&mut *a, b"\x1b[H");
    assert_eq!(a.caret(), (0, 0));
    assert!(!a.modified, "set_text resets the modified flag");
}

#[test]
fn textarea_clipboard_full_size() {
    let _g = serial();
    sys::clip_reset();
    let (mut a, _c) = area(400, 200);
    let big: String = "abcdefghij\n".repeat(600); // 6600 bytes > old 4 KiB cap
    sys::clip_set(big.as_bytes());
    keys(&mut *a, &[0x16]);
    assert_eq!(a.text().len(), big.len());
    assert_eq!(a.line_count(), 601);
    // Copy of an over-limit selection is trimmed to CLIP_MAX and noted.
    let huge: String = "x".repeat(CLIP_MAX + 100);
    a.set_text(&huge);
    a.set_focus(true);
    a.select_all();
    a.copy();
    assert_eq!(a.note, Some("clip.truncated"));
    assert_eq!(clip_read_text().unwrap().len(), CLIP_MAX);
}

#[test]
fn textarea_wrap_and_mouse() {
    let _g = serial();
    let (mut a, mut c) = area(200, 300);
    a.wrap = true;
    a.set_text("the quick brown fox jumps over the lazy dog again and again");
    a.set_focus(true);
    draw(&mut *a, &mut c);
    // A click on the second visual row lands past the first row's text.
    a.on_event(&press(14, 4 + 22 + 5));
    a.on_event(&release(14, 4 + 22 + 5));
    let (row, col) = a.caret();
    assert_eq!(row, 0);
    assert!(col > 5, "second visual row starts mid-line (col {col})");
    // Drag-select on the first row.
    a.on_event(&press(12, 10));
    a.on_event(&drag(80, 10));
    a.on_event(&release(80, 10));
    assert!(a.has_selection());
    assert!(a.selected_text().starts_with("the"));
    // Down arrow moves by visual row (still logical line 0).
    keys(&mut *a, b"\x1b[H\x1b[B");
    assert_eq!(a.caret().0, 0);
    assert!(a.caret().1 > 0);
}

#[test]
fn textarea_read_only() {
    let _g = serial();
    let (mut a, _c) = area(300, 100);
    a.set_text("fixed");
    a.read_only = true;
    a.set_focus(true);
    keys(&mut *a, b"abc\x7f");
    assert_eq!(a.text(), "fixed");
}

// ── Dialog ───────────────────────────────────────────────────────────────────

#[test]
fn dialog_input_and_keys() {
    let _g = serial();
    let mut c = canvas(600, 400);
    let mut d = Dialog::input("New File", "Name:", "untitled.txt", &["Create", "Cancel"]);
    d.set_bounds(Rect::new(0, 0, 600, 400));
    d.open();
    let theme = Theme::light();
    d.draw_overlay(&mut DrawCtx { canvas: &mut c, theme: &theme });
    // The field starts fully selected: typing replaces the value.
    keys(&mut *d, b"notes.md");
    assert_eq!(d.input_value(), "notes.md");
    // Arrow keys reach the field (ESC [ D is not a cancel).
    keys(&mut *d, b"\x1b[D");
    assert_eq!(d.take_choice(), None);
    assert!(d.is_open());
    keys(&mut *d, b"\r");
    assert_eq!(d.take_choice(), Some(0));
    assert!(!d.is_open());
    // Esc cancels (last button).
    d.open();
    keys(&mut *d, b"\x1b");
    assert!(d.on_event(&EventCtx::at(0, 0)) == WidgetEvent::Selected(1));
}

#[test]
fn dialog_buttons_by_mouse() {
    let _g = serial();
    let mut c = canvas(600, 400);
    let mut d = Dialog::new("Delete?", "This cannot be undone.", &["Delete", "Cancel"]);
    d.destructive = true;
    d.set_bounds(Rect::new(0, 0, 600, 400));
    d.open();
    let theme = Theme::light();
    d.draw_overlay(&mut DrawCtx { canvas: &mut c, theme: &theme });
    // The primary button is the right-most one in LTR: find it by scanning.
    let mut hit = None;
    for x in (300..600).rev().step_by(4) {
        for y in (200..400).step_by(4) {
            if d.cursor_hint(x, y) == CursorKind::Pointer {
                hit = Some((x, y));
                break;
            }
        }
        if hit.is_some() {
            break;
        }
    }
    let (x, y) = hit.expect("a button");
    d.on_event(&press(x, y));
    assert!(d.on_event(&release(x, y)) == WidgetEvent::Selected(0));
}

// ── text scale token ─────────────────────────────────────────────────────────

#[test]
fn text_scale_token() {
    let _g = serial();
    set_text_scale_pct(150);
    assert_eq!(tpx(16), 24);
    let t = Theme::light();
    assert_eq!(t.px(16), 24);
    set_text_scale_pct(100);
    assert_eq!(tpx(16), 16);
    assert!(Theme::dark().is_dark());
    assert!(!Theme::light().is_dark());
}

#[test]
fn utf8_complete_len_never_splits() {
    let s = "aé€😀".as_bytes();
    assert_eq!(utf8_complete_len(&s[..2]), 1);
    assert_eq!(utf8_complete_len(&s[..3]), 3);
    assert_eq!(utf8_complete_len(&s[..5]), 3);
    assert_eq!(utf8_complete_len(&s[..6]), 6);
    assert_eq!(utf8_complete_len(&s[..8]), 6);
    assert_eq!(utf8_complete_len(s), s.len());
}
