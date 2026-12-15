//! `widget::TextArea` parity with `LineEdit`: multi-click / Shift+click
//! pointer presses, Alt word jumps, word deletes (Ctrl/Alt + Backspace /
//! Delete, both on the byte path and the `KeyEvent` path) and the full
//! `key_event` keyboard model.

use mikro_gui_host_tests::canvas::Canvas;
use mikro_gui_host_tests::sys::{self, KeyEvent};
use mikro_gui_host_tests::widget::*;
use mikro_gui_host_tests::{serial, ui_font};

const SHIFT: u8 = sys::KMOD_SHIFT;
const CTRL: u8 = sys::KMOD_CTRL;
const ALT: u8 = sys::KMOD_ALT;

fn ev(mx: i32, my: i32, left_down: bool, pressed: bool, released: bool) -> EventCtx {
    EventCtx { mx, my, left_down, pressed, released, right_pressed: false, wheel: 0 }
}
fn press(x: i32, y: i32) -> EventCtx {
    ev(x, y, true, true, false)
}
fn drag(x: i32, y: i32) -> EventCtx {
    ev(x, y, true, false, false)
}
fn release(x: i32, y: i32) -> EventCtx {
    ev(x, y, false, false, true)
}
fn keys(w: &mut dyn Widget, bytes: &[u8]) {
    for &b in bytes {
        w.on_key(b);
    }
}
fn key(code: u8, mods: u8) -> KeyEvent {
    let mut e = KeyEvent::zeroed();
    e.code = code;
    e.mods = mods;
    e.flags = sys::KEYF_DOWN;
    e
}
fn ch(c: char) -> KeyEvent {
    let mut e = key(sys::KEY_OTHER, 0);
    e.ch = c as u32;
    e
}
fn letter(c: char, mods: u8) -> KeyEvent {
    let mut e = key(sys::KEY_A + (c as u8 - b'a'), mods);
    e.ch = if mods & CTRL != 0 { (c as u32) & 0x1f } else { c as u32 };
    e
}
fn typ(a: &mut TextArea, s: &str) {
    for c in s.chars() {
        if c == '\n' {
            assert!(a.key_event(&key(sys::KEY_ENTER, 0)));
        } else {
            assert!(a.key_event(&ch(c)));
        }
    }
}

/// A focused, drawn area (layout cached for hit-testing).
fn area(text: &str) -> (Box<TextArea>, Canvas) {
    let mut c = Canvas::new(400, 200);
    c.set_ttf(ui_font());
    let mut a = TextArea::new();
    a.set_bounds(Rect::new(0, 0, 400, 200));
    a.set_text(text);
    a.set_focus(true);
    redraw(&mut a, &mut c);
    (a, c)
}
fn redraw(a: &mut TextArea, c: &mut Canvas) {
    let theme = Theme::light();
    a.draw(&mut DrawCtx { canvas: c, theme: &theme });
}

/// Screen point of the caret before (row, col): place the caret, draw and
/// probe by clicking candidates is overkill — estimate from a measured
/// prefix instead.
fn point(a: &mut TextArea, c: &mut Canvas, row: usize, col: usize) -> (i32, i32) {
    let line = a.lines()[row].clone();
    let prefix: String = line.chars().take(col).collect();
    let px = tpx(15);
    let lh = tpx(22) as i32;
    let x = 10 + c.measure_text_px(&prefix, px);
    redraw(a, c);
    (x, 4 + row as i32 * lh + lh / 2)
}

// ── Pointer ──────────────────────────────────────────────────────────────────

#[test]
fn textarea_double_click_selects_word_triple_selects_line() {
    let _g = serial();
    let (mut a, mut c) = area("alpha beta_gamma, delta\nsecond line");
    sys::set_uptime_ms(10_000);
    let (x, y) = point(&mut a, &mut c, 0, 9); // inside "beta_gamma"
    a.on_event(&press(x, y));
    assert!(a.is_dragging());
    a.on_event(&release(x, y));
    assert!(!a.has_selection());
    sys::set_uptime_ms(10_200);
    a.on_event(&press(x, y));
    assert_eq!(a.selected_text(), "beta_gamma");
    assert!(!a.is_dragging(), "a double click does not arm a drag");
    // Jitter while the button is held keeps the word.
    a.on_event(&drag(x + 1, y));
    a.on_event(&release(x + 1, y));
    assert_eq!(a.selected_text(), "beta_gamma");
    sys::set_uptime_ms(10_400);
    a.on_event(&press(x, y));
    a.on_event(&release(x, y));
    assert_eq!(a.selected_text(), "alpha beta_gamma, delta");
    assert_eq!(a.caret(), (0, 23));
    // A fourth click starts over (single click).
    sys::set_uptime_ms(10_600);
    a.on_event(&press(x, y));
    a.on_event(&release(x, y));
    assert!(!a.has_selection());
    // A slow second click is a single click again.
    sys::set_uptime_ms(20_000);
    a.on_event(&press(x, y));
    a.on_event(&release(x, y));
    assert!(!a.has_selection());

    // Explicit click counts on the second line.
    let (x2, y2) = point(&mut a, &mut c, 1, 2);
    a.press_n(x2, y2, false, 2);
    assert_eq!(a.selected_text(), "second");
    a.press_n(x2, y2, false, 3);
    assert_eq!(a.selected_text(), "second line");
}

#[test]
fn textarea_shift_click_extends_selection() {
    let _g = serial();
    let (mut a, mut c) = area("one two three\nfour five");
    sys::set_uptime_ms(50_000);
    a.set_caret(0, 4);
    let (x, y) = point(&mut a, &mut c, 1, 4);
    assert!(a.press_at(x, y, true));
    a.on_event(&release(x, y));
    assert_eq!(a.selected_text(), "two three\nfour");
    // Shift+click again keeps the original anchor.
    let (x, y) = point(&mut a, &mut c, 0, 8);
    a.press_at(x, y, true);
    a.on_event(&release(x, y));
    assert_eq!(a.selected_text(), "two ");
    // Presses outside unfocus and report it.
    assert!(!a.press_at(500, 500, false));
    assert!(!a.has_focus());
}

#[test]
fn textarea_selection_setter() {
    let _g = serial();
    let (mut a, _c) = area("abc\ndefg");
    a.set_selection((0, 1), (1, 2));
    assert_eq!(a.selected_text(), "bc\nde");
    assert_eq!(a.caret(), (1, 2));
    assert_eq!(a.selection(), Some(((0, 1), (1, 2))));
    a.set_selection((1, 99), (0, 0));
    assert_eq!(a.selected_text(), "abc\ndefg");
    a.set_selection((0, 2), (0, 2));
    assert!(!a.has_selection());
}

// ── Byte path additions ──────────────────────────────────────────────────────

#[test]
fn textarea_alt_word_jumps_and_word_deletes_bytes() {
    let _g = serial();
    let (mut a, _c) = area("one two three");
    keys(&mut *a, b"\x1b[F\x1b[1;3D"); // End, Alt+Left
    assert_eq!(a.caret(), (0, 8));
    keys(&mut *a, b"\x1b[1;4D"); // Shift+Alt+Left
    assert_eq!(a.selected_text(), "two ");
    keys(&mut *a, b"\x1b[1;3C\x1b[1;3C");
    assert_eq!(a.caret(), (0, 13));
    // Ctrl+W (0x17) deletes the word back; ESC DEL (Alt+Backspace) too.
    keys(&mut *a, &[0x17]);
    assert_eq!(a.text(), "one two ");
    keys(&mut *a, &[0x1b, 0x7f]);
    assert_eq!(a.text(), "one ");
    // Ctrl+Delete forward.
    a.set_text("alpha beta");
    a.set_focus(true);
    keys(&mut *a, b"\x1b[3;5~");
    assert_eq!(a.text(), "beta");
    keys(&mut *a, b"\x1b[3;3~"); // Alt+Delete
    assert_eq!(a.text(), "");
    // Each word delete is one undo step.
    assert!(a.undo());
    assert_eq!(a.text(), "beta");
    assert!(a.undo());
    assert_eq!(a.text(), "alpha beta");
}

// ── KeyEvent path ────────────────────────────────────────────────────────────

#[test]
fn textarea_key_event_typing_navigation_and_selection() {
    let _g = serial();
    let (mut a, _c) = area("");
    typ(&mut a, "hello world\nsecond");
    assert_eq!(a.text(), "hello world\nsecond");
    assert_eq!(a.caret(), (1, 6));
    assert!(a.modified);
    // Ctrl+Home / Ctrl+End = document start / end.
    assert!(a.key_event(&key(sys::KEY_HOME, CTRL)));
    assert_eq!(a.caret(), (0, 0));
    assert!(a.key_event(&key(sys::KEY_END, CTRL)));
    assert_eq!(a.caret(), (1, 6));
    // Home / End on the line; Shift+Home selects.
    a.key_event(&key(sys::KEY_HOME, SHIFT));
    assert_eq!(a.selected_text(), "second");
    a.key_event(&key(sys::KEY_END, 0));
    assert!(!a.has_selection());
    // Up / Down / Left / Right, Ctrl and Alt word jumps.
    a.key_event(&key(sys::KEY_UP, 0));
    assert_eq!(a.caret().0, 0);
    a.key_event(&key(sys::KEY_END, 0));
    a.key_event(&key(sys::KEY_LEFT, CTRL));
    assert_eq!(a.caret(), (0, 6));
    a.key_event(&key(sys::KEY_LEFT, ALT));
    assert_eq!(a.caret(), (0, 0));
    a.key_event(&key(sys::KEY_RIGHT, ALT | SHIFT));
    assert_eq!(a.selected_text(), "hello ");
    a.key_event(&key(sys::KEY_RIGHT, 0));
    assert_eq!(a.caret(), (0, 7));
    a.key_event(&key(sys::KEY_DOWN, SHIFT));
    assert_eq!(a.caret().0, 1);
    assert!(a.has_selection());
    // PgUp / PgDn.
    a.key_event(&key(sys::KEY_PGUP, 0));
    assert_eq!(a.caret().0, 0);
    a.key_event(&key(sys::KEY_PGDN, 0));
    assert_eq!(a.caret().0, 1);
    // Key-ups and unfocused events are ignored.
    let mut up = ch('x');
    up.flags = 0;
    assert!(!a.key_event(&up));
    a.set_focus(false);
    assert!(!a.key_event(&ch('x')));
    assert_eq!(a.text(), "hello world\nsecond");
}

#[test]
fn textarea_key_event_deletes_clipboard_undo() {
    let _g = serial();
    sys::clip_reset();
    let (mut a, _c) = area("one two three");
    a.key_event(&key(sys::KEY_END, 0));
    assert!(a.key_event(&key(sys::KEY_BACKSPACE, CTRL)));
    assert_eq!(a.text(), "one two ");
    assert!(a.key_event(&key(sys::KEY_BACKSPACE, ALT)));
    assert_eq!(a.text(), "one ");
    a.key_event(&key(sys::KEY_BACKSPACE, 0));
    assert_eq!(a.text(), "one");
    a.key_event(&key(sys::KEY_HOME, 0));
    a.key_event(&key(sys::KEY_DELETE, 0));
    assert_eq!(a.text(), "ne");
    // Word delete forward across a line join.
    a.set_text("ab\ncd ef");
    a.set_focus(true);
    a.key_event(&key(sys::KEY_END, 0));
    a.key_event(&key(sys::KEY_DELETE, CTRL));
    assert_eq!(a.text(), "abcd ef");
    a.key_event(&key(sys::KEY_DELETE, ALT));
    assert_eq!(a.text(), "abef");
    // Undo / redo with Ctrl+Z, Ctrl+Y and Ctrl+Shift+Z.
    assert!(a.key_event(&letter('z', CTRL)));
    assert_eq!(a.text(), "abcd ef");
    assert!(a.key_event(&letter('y', CTRL)));
    assert_eq!(a.text(), "abef");
    a.key_event(&letter('z', CTRL));
    assert!(a.key_event(&letter('z', CTRL | SHIFT)));
    assert_eq!(a.text(), "abef");
    // Select all, copy, cut, paste.
    a.set_text("x\ny");
    a.set_focus(true);
    assert!(a.key_event(&letter('a', CTRL)));
    assert_eq!(a.selected_text(), "x\ny");
    a.key_event(&letter('c', CTRL));
    assert_eq!(clip_read_text().as_deref(), Some("x\ny"));
    assert!(a.key_event(&letter('x', CTRL)));
    assert_eq!(a.text(), "");
    assert!(a.key_event(&letter('v', CTRL)));
    assert!(a.key_event(&letter('v', CTRL)));
    assert_eq!(a.text(), "x\nyx\ny");
    // Shift+Delete cuts.
    a.set_selection((0, 0), (0, 1));
    a.key_event(&key(sys::KEY_DELETE, SHIFT));
    assert_eq!(a.text(), "\nyx\ny");
    assert_eq!(clip_read_text().as_deref(), Some("x"));
}

#[test]
fn textarea_key_event_tab_enter_text_and_read_only() {
    let _g = serial();
    let (mut a, _c) = area("");
    assert!(a.key_event(&key(sys::KEY_TAB, 0)));
    assert_eq!(a.text(), "    ");
    // Modified Tab / Esc / unknown Ctrl chords are left to the host.
    assert!(!a.key_event(&key(sys::KEY_TAB, SHIFT)));
    assert!(!a.key_event(&key(sys::KEY_TAB, CTRL)));
    assert!(!a.key_event(&key(sys::KEY_ESC, 0)));
    assert!(!a.key_event(&letter('s', CTRL)));
    assert!(!a.key_event(&letter('f', ALT)));
    assert_eq!(a.text(), "    ");
    // Typed text via `ch`, and via `bytes` when there is no `ch`.
    a.key_event(&ch('é'));
    let mut e = key(sys::KEY_OTHER, 0);
    let s = "ع".as_bytes();
    e.bytes[..s.len()].copy_from_slice(s);
    e.len = s.len() as u8;
    assert!(a.key_event(&e));
    assert_eq!(a.text(), "    éع");
    // AltGr text still types.
    let mut g = ch('@');
    g.mods = sys::KMOD_ALTGR | CTRL | ALT;
    g.code = sys::KEY_OTHER;
    assert!(a.key_event(&g));
    assert_eq!(a.text(), "    éع@");
    assert!(a.key_event(&key(sys::KEY_ENTER, 0)));
    assert_eq!(a.line_count(), 2);
    // Read-only: navigation and copy work, edits don't.
    a.read_only = true;
    assert!(!a.key_event(&ch('z')));
    assert!(!a.key_event(&key(sys::KEY_BACKSPACE, 0)));
    assert!(!a.key_event(&key(sys::KEY_DELETE, CTRL)));
    assert!(!a.key_event(&key(sys::KEY_ENTER, 0)));
    assert!(a.key_event(&key(sys::KEY_UP, 0)));
    assert!(a.key_event(&letter('a', CTRL)));
    assert_eq!(a.text(), "    éع@\n");
}

#[test]
fn textarea_key_event_rtl_arrows_are_visual() {
    let _g = serial();
    // An Arabic paragraph: Right moves visually right = logically back.
    let (mut a, _c) = area("مرحبا بالعالم");
    a.set_caret(0, 3);
    a.key_event(&key(sys::KEY_RIGHT, 0));
    assert_eq!(a.caret(), (0, 2));
    a.key_event(&key(sys::KEY_LEFT, 0));
    assert_eq!(a.caret(), (0, 3));
    // Alt+Left jumps a word logically forward.
    a.key_event(&key(sys::KEY_LEFT, ALT));
    assert_eq!(a.caret(), (0, 6));
}

// ── Dialog: KeyEvent forwarding + Shift-aware press ──────────────────────────

#[test]
fn dialog_key_event_and_shift_press() {
    let _g = serial();
    let mut c = Canvas::new(600, 400);
    c.set_ttf(ui_font());
    let theme = Theme::light();
    let mut d = Dialog::input("New File", "Name:", "untitled.txt", &["Create", "Cancel"]);
    d.set_bounds(Rect::new(0, 0, 600, 400));
    d.open();
    d.draw_overlay(&mut DrawCtx { canvas: &mut c, theme: &theme });
    // Typing replaces the selected value; word delete back; undo / redo.
    for ch_ in "my notes".chars() {
        assert!(d.key_event(&ch(ch_)));
    }
    assert_eq!(d.input_value(), "my notes");
    assert!(d.key_event(&key(sys::KEY_BACKSPACE, CTRL)));
    assert_eq!(d.input_value(), "my ");
    d.key_event(&letter('z', CTRL));
    assert_eq!(d.input_value(), "my notes");
    d.key_event(&letter('z', CTRL | SHIFT));
    assert_eq!(d.input_value(), "my ");
    // Arrows don't choose a button.
    d.key_event(&key(sys::KEY_LEFT, ALT));
    assert_eq!(d.take_choice(), None);
    // Shift+press in the field extends from the caret (now at 0).
    d.draw_overlay(&mut DrawCtx { canvas: &mut c, theme: &theme });
    let fb = d.input_mut().expect("input").bounds();
    sys::set_uptime_ms(90_000);
    d.press_at(fb.x + fb.w as i32 - 4, fb.y + fb.h as i32 / 2, true);
    assert_eq!(d.input_mut().unwrap().ed.selected_text(), "my ");
    d.on_event(&release(fb.x + fb.w as i32 - 4, fb.y + fb.h as i32 / 2));
    // Enter = first button, Esc = last; key-ups are ignored.
    let mut up = key(sys::KEY_ENTER, 0);
    up.flags = 0;
    assert!(!d.key_event(&up));
    assert!(d.key_event(&key(sys::KEY_ENTER, 0)));
    assert_eq!(d.take_choice(), Some(0));
    d.open();
    assert!(d.key_event(&key(sys::KEY_ESC, 0)));
    assert!(d.on_event(&EventCtx::at(0, 0)) == WidgetEvent::Selected(1));
    // Closed: nothing consumed.
    assert!(!d.key_event(&ch('x')));
}
