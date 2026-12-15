//! Widget event → state tests (apps/gui/src/widget/*), driven through the
//! public `Widget` trait exactly as the window manager does: `on_event` with
//! edge-triggered `EventCtx` frames, `on_key` with raw key bytes (ASCII,
//! control codes, ANSI CSI sequences, UTF-8 one byte per call).

use mikro_gui_host_tests::canvas::Canvas;
use mikro_gui_host_tests::widget::*;
use mikro_gui_host_tests::{design, pixels, serial, sys, ui_font};

// ── input helpers ────────────────────────────────────────────────────────────

fn ev(mx: i32, my: i32, left_down: bool, pressed: bool, released: bool) -> EventCtx {
    EventCtx { mx, my, left_down, pressed, released, right_pressed: false, wheel: 0 }
}
fn hover(x: i32, y: i32) -> EventCtx { ev(x, y, false, false, false) }
fn press(x: i32, y: i32) -> EventCtx { ev(x, y, true, true, false) }
fn drag(x: i32, y: i32) -> EventCtx { ev(x, y, true, false, false) }
fn release(x: i32, y: i32) -> EventCtx { ev(x, y, false, false, true) }

fn keys(w: &mut dyn Widget, bytes: &[u8]) {
    for &b in bytes {
        w.on_key(b);
    }
}
const LEFT: &[u8] = b"\x1b[D";
const RIGHT: &[u8] = b"\x1b[C";
const HOME: &[u8] = b"\x1b[H";
const END: &[u8] = b"\x1b[F";
const DEL: &[u8] = b"\x1b[3~";
const SHIFT_LEFT: &[u8] = b"\x1b[1;2D";
const CTRL_LEFT: &[u8] = b"\x1b[1;5D";
const BACKSPACE: u8 = 0x7f;

// ── Rect ─────────────────────────────────────────────────────────────────────

#[test]
fn rect_helpers() {
    let r = Rect::new(10, 20, 30, 40);
    assert!(r.contains(10, 20));
    assert!(r.contains(39, 59));
    assert!(!r.contains(40, 20), "right edge is exclusive");
    assert!(!r.contains(10, 60), "bottom edge is exclusive");
    assert!(!r.contains(9, 20));
    let i = r.inset(5, 4);
    assert!(i == Rect::new(15, 24, 20, 32));
    assert!(Rect::new(0, 0, 6, 6).inset(4, 4) == Rect::new(4, 4, 0, 0), "inset saturates at zero size");
    assert!(r.union(Rect::new(0, 0, 5, 5)) == Rect::new(0, 0, 40, 60));
    assert!(r.expand(2) == Rect::new(8, 18, 34, 44));
    assert!(Rect::new(0, 0, 2, 2).expand(-3) == Rect::new(3, 3, 0, 0), "negative expand clamps to 0");
}

// ── Button ───────────────────────────────────────────────────────────────────

#[test]
fn button_click_inside() {
    let _g = serial();
    let mut b = Button::new("OK");
    b.set_bounds(Rect::new(10, 10, 100, 30));
    assert!(b.on_event(&hover(20, 20)) == WidgetEvent::None);
    assert!(b.on_event(&press(20, 20)) == WidgetEvent::None, "press alone is not a click");
    assert!(b.on_event(&drag(25, 25)) == WidgetEvent::None);
    assert!(b.on_event(&release(30, 20)) == WidgetEvent::Clicked);
    // Release without a preceding press: nothing.
    assert!(b.on_event(&release(30, 20)) == WidgetEvent::None);
}

#[test]
fn button_release_outside_cancels() {
    let _g = serial();
    let mut b = Button::new("OK");
    b.set_bounds(Rect::new(10, 10, 100, 30));
    b.on_event(&press(20, 20));
    assert!(b.on_event(&release(200, 200)) == WidgetEvent::None);
    // Press outside, release inside: also not a click.
    b.on_event(&press(0, 0));
    assert!(b.on_event(&release(20, 20)) == WidgetEvent::None);
    assert!(b.cursor_hint(20, 20) == CursorKind::Pointer);
    assert!(b.cursor_hint(0, 0) == CursorKind::Default);
}

#[test]
fn button_keyboard_activation() {
    let _g = serial();
    let mut b = Button::new("Go");
    b.set_bounds(Rect::new(0, 0, 80, 30));
    assert!(!b.on_key(b' '), "unfocused button ignores keys");
    assert!(b.focusable());
    b.set_focus_state(true);
    assert!(b.has_focus());
    assert!(b.on_key(b'\n'));
    assert!(b.on_event(&hover(500, 500)) == WidgetEvent::Clicked, "key click reported on next event");
    assert!(b.on_event(&hover(500, 500)) == WidgetEvent::None);
}

// ── Switch / Checkbox / Radio ────────────────────────────────────────────────

#[test]
fn switch_toggles() {
    let _g = serial();
    let mut s = Switch::new("Wi-Fi", false);
    s.set_bounds(Rect::new(0, 0, 200, 32));
    assert!(s.on_event(&press(190, 16)) == WidgetEvent::Toggled(true));
    assert!(s.on);
    s.on_event(&release(190, 16));
    assert!(s.on_event(&press(10, 10)) == WidgetEvent::Toggled(false));
    assert!(!s.on);
    assert!(s.on_event(&press(300, 10)) == WidgetEvent::None, "click outside");
    assert!(!s.on);
    // Keyboard: Space toggles when focused.
    s.set_focus_state(true);
    assert!(s.on_key(b' '));
    assert!(s.on);
    assert!(s.on_event(&hover(300, 10)) == WidgetEvent::Toggled(true));
}

#[test]
fn checkbox_toggles() {
    let _g = serial();
    let mut c = Checkbox::new("Remember me", true);
    c.set_bounds(Rect::new(0, 0, 200, 28));
    assert!(c.on_event(&press(5, 5)) == WidgetEvent::Toggled(false));
    assert!(!c.checked);
    assert!(c.on_event(&press(5, 5)) == WidgetEvent::Toggled(true));
    assert!(c.on_event(&press(500, 5)) == WidgetEvent::None);
}

#[test]
fn radio_group_selects_row() {
    let _g = serial();
    let mut r = RadioGroup::new(&["Small", "Medium", "Large"], 0);
    r.set_bounds(Rect::new(0, 100, 150, 1));
    assert_eq!(r.bounds().h, 3 * 28, "height follows option count");
    assert!(r.on_event(&press(20, 100 + 28 + 5)) == WidgetEvent::Selected(1));
    assert_eq!(r.selected, 1);
    assert!(r.on_event(&press(20, 100 + 2 * 28 + 27)) == WidgetEvent::Selected(2));
    assert!(r.on_event(&press(20, 99)) == WidgetEvent::None);
    assert_eq!(r.selected, 2);
}

// ── Slider ───────────────────────────────────────────────────────────────────

#[test]
fn slider_drag_changes_and_clamps() {
    let _g = serial();
    assert_eq!(Slider::new("Vol", 150).value, 100, "constructor clamps");
    assert_eq!(Slider::new("Vol", -5).value, 0);
    let mut s = Slider::new("Volume", 10);
    // label column 110px; track = x 110 .. 110 + (310-120) = 300, 8px tall centred.
    s.set_bounds(Rect::new(0, 0, 310, 30));
    let (tx, tw) = (110, 190);
    assert!(s.on_event(&press(tx + tw / 2, 15)) == WidgetEvent::Changed);
    assert_eq!(s.value, 50);
    assert!(s.on_event(&drag(tx + 57, 15)) == WidgetEvent::Changed);
    assert_eq!(s.value, 30, "57/190 of the track");
    s.on_event(&drag(-1000, 300)); // far left (and off the band) while dragging
    assert_eq!(s.value, 0, "clamps at 0");
    s.on_event(&drag(5000, 15));
    assert_eq!(s.value, 100, "clamps at 100");
    s.on_event(&release(5000, 15));
    assert!(s.on_event(&hover(tx, 15)) == WidgetEvent::None, "no drag after release");
    assert_eq!(s.value, 100);
    // Press outside the track band does nothing.
    assert!(s.on_event(&press(10, 15)) == WidgetEvent::None);
    assert_eq!(s.value, 100);
}

// ── TextInput ────────────────────────────────────────────────────────────────

fn field() -> Box<TextInput> {
    let mut t = TextInput::new("Name");
    t.set_bounds(Rect::new(0, 0, 240, 32));
    t
}

#[test]
fn text_input_typing_and_backspace() {
    let _g = serial();
    let mut t = field();
    assert!(!t.on_key(b'x'), "unfocused field ignores keys");
    assert_eq!(t.value(), "");
    // Click to focus.
    t.on_event(&press(20, 16));
    t.on_event(&release(20, 16));
    assert!(t.has_focus());
    keys(&mut *t, b"hello");
    assert_eq!(t.value(), "hello");
    assert!(t.on_key(BACKSPACE));
    assert!(t.on_key(8));
    assert_eq!(t.value(), "hel");
    keys(&mut *t, b" world\n");
    assert_eq!(t.value(), "hel world", "Enter is consumed, not inserted");
    // Click outside drops focus.
    t.on_event(&press(500, 500));
    assert!(!t.has_focus());
}

#[test]
fn text_input_cursor_keys() {
    let _g = serial();
    let mut t = field();
    t.set_focus(true);
    keys(&mut *t, b"abcd");
    keys(&mut *t, LEFT);
    keys(&mut *t, LEFT);
    keys(&mut *t, b"X");
    assert_eq!(t.value(), "abXcd");
    keys(&mut *t, HOME);
    keys(&mut *t, b"<");
    keys(&mut *t, END);
    keys(&mut *t, b">");
    assert_eq!(t.value(), "<abXcd>");
    keys(&mut *t, HOME);
    keys(&mut *t, RIGHT);
    keys(&mut *t, DEL);
    assert_eq!(t.value(), "<bXcd>", "Delete removes the char after the caret");
    keys(&mut *t, LEFT);
    keys(&mut *t, LEFT);
    keys(&mut *t, LEFT); // caret clamps at 0
    keys(&mut *t, b"!");
    assert_eq!(t.value(), "!<bXcd>");
    // Ctrl+Left jumps a word; Shift+Left selects, typing replaces the selection.
    t.set_text("one two three");
    keys(&mut *t, CTRL_LEFT);
    keys(&mut *t, b"_");
    assert_eq!(t.value(), "one two _three");
    t.set_text("abc");
    keys(&mut *t, SHIFT_LEFT);
    keys(&mut *t, SHIFT_LEFT);
    keys(&mut *t, b"Z");
    assert_eq!(t.value(), "aZ");
}

#[test]
fn text_input_utf8_select_all_undo() {
    let _g = serial();
    let mut t = field();
    t.set_focus(true);
    keys(&mut *t, "café ✓".as_bytes());
    assert_eq!(t.value(), "café ✓", "multi-byte chars assembled one byte at a time");
    t.on_key(BACKSPACE);
    assert_eq!(t.value(), "café ", "backspace removes a whole char");
    t.on_key(0x01); // Ctrl+A
    keys(&mut *t, b"new");
    assert_eq!(t.value(), "new");
    assert!(t.on_key(0x1a)); // Ctrl+Z
    assert_eq!(t.value(), "café ");
    assert!(t.on_key(0x19)); // Ctrl+Y
    assert_eq!(t.value(), "new");
}

#[test]
fn text_input_clipboard_copy_paste() {
    let _g = serial();
    sys::clip_reset();
    let mut t = field();
    t.set_focus(true);
    keys(&mut *t, b"copy me");
    t.on_key(0x01); // select all
    t.on_key(0x03); // copy
    let mut buf = [0u8; 64];
    let n = sys::clip_get(&mut buf) as usize;
    assert_eq!(&buf[..n], b"copy me");
    keys(&mut *t, END);
    keys(&mut *t, b" ");
    assert!(t.on_key(0x16)); // paste
    assert_eq!(t.value(), "copy me copy me");
    // Cut removes the selection and puts it on the clipboard.
    t.on_key(0x01);
    assert!(t.on_key(0x18));
    assert_eq!(t.value(), "");
    let n = sys::clip_get(&mut buf) as usize;
    assert_eq!(&buf[..n], b"copy me copy me");
    // Pasting text with newlines/tabs keeps the field single-line (they
    // become spaces).
    sys::clip_set(b"a\nb\tc");
    t.on_key(0x16);
    assert_eq!(t.value(), "a b c");
    // Password fields never copy.
    let mut p = field();
    p.mask = true;
    p.set_focus(true);
    keys(&mut *p, b"secret");
    sys::clip_set(b"before");
    p.on_key(0x01);
    p.on_key(0x03);
    let n = sys::clip_get(&mut buf) as usize;
    assert_eq!(&buf[..n], b"before");
    sys::clip_reset();
}

#[test]
fn text_input_click_places_caret_after_draw() {
    let _g = serial();
    let mut c = Canvas::new(260, 40);
    c.set_ttf(ui_font());
    let theme = Theme::light();
    let mut t = field();
    t.set_text("abcdef");
    t.set_focus(true);
    t.draw(&mut DrawCtx { canvas: &mut c, theme: &theme }); // caches caret geometry
    // Click far right of the text → caret at end; far left → caret at start.
    t.on_event(&press(235, 16));
    t.on_event(&release(235, 16));
    keys(&mut *t, b"!");
    assert_eq!(t.value(), "abcdef!");
    t.draw(&mut DrawCtx { canvas: &mut c, theme: &theme });
    t.on_event(&press(1, 16));
    t.on_event(&release(1, 16));
    keys(&mut *t, b"^");
    assert_eq!(t.value(), "^abcdef!");
}

// ── TextInput as a search field: the full LineEdit editing model ─────────────

/// A drawn, focused search-style field holding `text` (caret geometry cached).
fn search_field(c: &mut Canvas, theme: &Theme, text: &str) -> Box<TextInput> {
    let mut t = TextInput::new("Search");
    t.set_bounds(Rect::new(0, 0, 240, 32));
    t.set_text(text);
    t.set_focus(true);
    t.draw(&mut DrawCtx { canvas: c, theme });
    t
}

/// Screen x of the caret before char `i` (via a click-free probe: place the
/// caret with Home + Right×i and read it back from a fresh draw).
fn char_x(c: &mut Canvas, theme: &Theme, text: &str, i: usize) -> i32 {
    let mut t = search_field(c, theme, text);
    t.ed.set_caret(i, false);
    t.draw(&mut DrawCtx { canvas: c, theme });
    t.ed.caret_pos().unwrap().0
}

#[test]
fn search_input_shift_arrow_selection_and_insert_at_caret() {
    let _g = serial();
    let mut t = TextInput::new("Search");
    t.set_bounds(Rect::new(0, 0, 240, 32));
    t.set_focus(true);
    keys(&mut *t, b"hello world");
    // Shift+Left ×5 selects "world"; typing replaces it.
    for _ in 0..5 {
        keys(&mut *t, SHIFT_LEFT);
    }
    assert_eq!(t.selection(), Some((6, 11)));
    keys(&mut *t, b"there");
    assert_eq!(t.value(), "hello there");
    // Ctrl+Left jumps to the word start; insert in the middle.
    keys(&mut *t, CTRL_LEFT);
    assert_eq!(t.caret(), 6);
    keys(&mut *t, b"over ");
    assert_eq!(t.value(), "hello over there");
    // Shift+Home selects to the start, Backspace deletes it.
    keys(&mut *t, b"\x1b[1;2H");
    assert_eq!(t.selection(), Some((0, 11)));
    t.on_key(BACKSPACE);
    assert_eq!(t.value(), "there");
    // Ctrl+A selects everything.
    t.on_key(0x01);
    assert_eq!(t.selection(), Some((0, 5)));
    keys(&mut *t, RIGHT);
    assert_eq!(t.selection(), None);
    assert_eq!(t.caret(), 5);
    // Up/Down are not editing keys in a single-line field (a host can use
    // them to move a result list).
    assert!(!{ keys(&mut *t, b"\x1b["); t.on_key(b'B') });
}

#[test]
fn search_input_mouse_drag_double_click_and_click_to_place() {
    let _g = serial();
    let mut c = Canvas::new(260, 40);
    c.set_ttf(ui_font());
    let theme = Theme::light();
    let text = "find these words";
    let x6 = char_x(&mut c, &theme, text, 5); // between "find " and "these"
    let x11 = char_x(&mut c, &theme, text, 10); // after "these"
    let mut t = search_field(&mut c, &theme, text);
    // Drag from before "these" to after it selects it.
    sys::set_uptime_ms(10_000);
    t.on_event(&press(x6, 16));
    assert!(t.is_dragging());
    t.on_event(&drag(x11, 16));
    t.on_event(&release(x11, 16));
    assert_eq!(t.selection(), Some((5, 10)));
    t.draw(&mut DrawCtx { canvas: &mut c, theme: &theme });
    // Click to place the caret, then type at it.
    sys::set_uptime_ms(20_000);
    t.on_event(&press(x6, 16));
    t.on_event(&release(x6, 16));
    assert_eq!(t.selection(), None);
    assert_eq!(t.caret(), 5);
    keys(&mut *t, b"all ");
    assert_eq!(t.value(), "find all these words");
    t.draw(&mut DrawCtx { canvas: &mut c, theme: &theme });
    // Double-click selects the word under the pointer.
    let xw = t.ed.caret_pos().unwrap().0 + 3; // inside "these"
    sys::set_uptime_ms(30_000);
    t.on_event(&press(xw, 16));
    t.on_event(&release(xw, 16));
    sys::set_uptime_ms(30_200);
    t.on_event(&press(xw, 16));
    t.on_event(&release(xw, 16));
    assert_eq!(t.selection(), Some((9, 14)));
    // A third quick click selects the whole value.
    sys::set_uptime_ms(30_400);
    t.on_event(&press(xw, 16));
    t.on_event(&release(xw, 16));
    assert_eq!(t.selection(), Some((0, 20)));
    // Clicking outside drops the focus and the selection.
    sys::set_uptime_ms(40_000);
    t.on_event(&press(500, 500));
    assert!(!t.has_focus());
    assert!(t.cursor_hint(10, 10) == CursorKind::Text);
    assert!(t.cursor_hint(300, 10) == CursorKind::Default);
    sys::set_uptime_ms(0);
}

#[test]
fn search_input_scrolls_long_value_to_the_caret() {
    let _g = serial();
    let mut c = Canvas::new(130, 40);
    c.set_ttf(ui_font());
    let theme = Theme::light();
    let mut t = TextInput::new("Search");
    t.set_bounds(Rect::new(0, 0, 120, 32));
    t.set_focus(true);
    keys(&mut *t, b"a rather long search query that overflows");
    t.draw(&mut DrawCtx { canvas: &mut c, theme: &theme });
    let (cx, _) = t.ed.caret_pos().unwrap();
    assert!(cx > 0 && cx < 120, "caret kept visible at the end: {cx}");
    keys(&mut *t, HOME);
    t.draw(&mut DrawCtx { canvas: &mut c, theme: &theme });
    let (cx, _) = t.ed.caret_pos().unwrap();
    assert!(cx >= 0 && cx < 20, "Home scrolls back to the start: {cx}");
}

#[test]
fn text_input_key_event_path() {
    let _g = serial();
    let mut t = TextInput::new("Search");
    t.set_bounds(Rect::new(0, 0, 240, 32));
    let mut k = sys::KeyEvent::zeroed();
    k.flags = sys::KEYF_DOWN;
    k.code = sys::KEY_OTHER;
    k.ch = 'x' as u32;
    assert_eq!(t.key_event(&k), EditResult::Ignored, "unfocused");
    t.set_focus(true);
    t.set_text("abc");
    let mut l = sys::KeyEvent::zeroed();
    l.flags = sys::KEYF_DOWN;
    l.code = sys::KEY_LEFT;
    l.mods = sys::KMOD_SHIFT;
    assert_eq!(t.key_event(&l), EditResult::Handled);
    assert_eq!(t.selection(), Some((2, 3)));
    assert_eq!(t.key_event(&k), EditResult::Changed);
    assert_eq!(t.value(), "abx");
}

// ── Dropdown / Panel ─────────────────────────────────────────────────────────

#[test]
fn dropdown_opens_and_selects() {
    let _g = serial();
    let mut d = Dropdown::new(&["Red", "Green", "Blue"], 0);
    d.set_bounds(Rect::new(0, 0, 120, 30));
    assert!(!d.overlay_active());
    assert!(d.on_event(&press(10, 10)) == WidgetEvent::None);
    assert!(d.overlay_active(), "click opens the list");
    d.on_event(&release(10, 10));
    // List starts at y = 30 + 2, rows 28px.
    assert!(d.on_event(&press(10, 32 + 2 * 28 + 5)) == WidgetEvent::Selected(2));
    assert_eq!(d.selected, 2);
    assert!(!d.overlay_active());
    // Open, click outside: closes without changing the selection.
    d.on_event(&press(10, 10));
    assert!(d.on_event(&press(500, 500)) == WidgetEvent::None);
    assert!(!d.overlay_active());
    assert_eq!(d.selected, 2);
}

#[test]
fn panel_routes_events_and_tab_focus() {
    let _g = serial();
    let mut p = Panel::new(Layout::Vertical)
        .add(TextInput::new("first"))
        .add(Button::new("Submit"))
        .add(Label::new("not focusable"));
    p.set_bounds(Rect::new(0, 0, 300, 200));
    // Vertical layout: pad 10, children stacked with gap 8 (min height 16).
    let kids: Vec<Rect> = p.children.iter().map(|c| c.bounds()).collect();
    assert_eq!((kids[0].x, kids[0].y, kids[0].w), (10, 10, 280));
    assert_eq!(kids[1].y, kids[0].y + kids[0].h as i32 + 8);
    // Tab focuses the text field, typing goes to it, Tab moves to the button.
    assert!(p.on_key(b'\t'));
    assert!(p.children[0].has_focus());
    keys(&mut *p, b"hi");
    assert!(p.on_key(b'\t'));
    assert!(p.children[1].has_focus() && !p.children[0].has_focus());
    assert!(p.on_key(b' '));
    assert!(p.on_event(&hover(-5, -5)) == WidgetEvent::Clicked);
}

// ── Drawing smoke test ───────────────────────────────────────────────────────

/// Every widget draws into a canvas without panicking, puts ink inside its own
/// bounds, and stays inside them (popups excepted).
#[test]
fn widgets_draw_without_panicking() {
    let _g = serial();
    let theme = Theme::light();
    for with_font in [false, true] {
        let mut ws: Vec<Box<dyn Widget>> = vec![
            Label::new("Label"),
            Button::new("Button"),
            Button::new("Primary").primary(),
            Button::with_icon("Files", mikro_gui_host_tests::icon::Icon::Folder),
            TextInput::new("placeholder"),
            Checkbox::new("Check", true),
            Checkbox::new("Check", false),
            RadioGroup::new(&["A", "B"], 1),
            Switch::new("Switch", true),
            Switch::new("Switch", false),
            Slider::new("Slider", 40),
            Dropdown::new(&["One", "Two"], 1),
            ProgressBar::new(Some(60)),
            ProgressBar::indeterminate(),
        ];
        for (i, w) in ws.iter_mut().enumerate() {
            let mut c = Canvas::new(320, 64);
            if with_font {
                c.set_ttf(ui_font());
            }
            c.clear(design::color::CLIENT);
            let r = Rect::new(8, 8, 300, 40);
            w.set_bounds(r);
            w.draw(&mut DrawCtx { canvas: &mut c, theme: &theme });
            let b = w.bounds();
            let px = pixels(&c);
            let mut inside = 0;
            for y in 0..64 {
                for x in 0..320 {
                    if px[(y * 320 + x) as usize] != design::color::CLIENT {
                        if b.expand(4).contains(x, y) {
                            inside += 1;
                        } else {
                            panic!("widget #{i} drew outside its bounds at ({x},{y})");
                        }
                    }
                }
            }
            assert!(inside > 20, "widget #{i} (font={with_font}) drew almost nothing ({inside} px)");
        }
        // Open dropdown overlay draws too.
        let mut d = Dropdown::new(&["One", "Two"], 0);
        let mut c = Canvas::new(200, 140);
        d.set_bounds(Rect::new(4, 4, 150, 28));
        d.on_event(&press(10, 10));
        d.draw(&mut DrawCtx { canvas: &mut c, theme: &theme });
        d.draw_overlay(&mut DrawCtx { canvas: &mut c, theme: &theme });
    }
}

// ── design tokens ────────────────────────────────────────────────────────────

#[test]
fn design_mix_shade_rgb() {
    assert_eq!(design::mix(0x102030, 0xF0E0D0, 0), 0x102030);
    assert_eq!(design::mix(0x102030, 0xF0E0D0, 255), 0xF0E0D0);
    assert_eq!(design::mix(0x102030, 0xF0E0D0, 999), 0xF0E0D0, "t clamps to 255");
    assert_eq!(design::mix(0x000000, 0xFFFFFF, 128), 0x808080);
    assert_eq!(design::shade(0x804020, 50), 0x402010);
    assert_eq!(design::shade(0x804020, 300), 0xFFC060, "shade clamps per channel");
    assert_eq!(design::rgb(0x123456), (0x12, 0x34, 0x56));
    assert_eq!(design::color::accent_preset(200), design::color::ACCENT_PRESETS[4].0, "out-of-range preset clamps");
}
