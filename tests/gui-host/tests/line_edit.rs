//! `widget::line_edit::LineEdit` — the reusable editing model behind the
//! shell's inline fields (desktop rename, widget editors) and the apps'
//! hand-drawn fields: caret movement, selection, word operations, the
//! clipboard, undo, the legacy byte stream, pointer hit-testing and the
//! multi-line wrap / vertical movement.

use mikro_gui_host_tests::canvas::Canvas;
use mikro_gui_host_tests::i18n::{self, Locale};
use mikro_gui_host_tests::sys::{self, KeyEvent};
use mikro_gui_host_tests::widget::line_edit::{Align, EditColors, EditResult, LineEdit};
use mikro_gui_host_tests::widget::Rect;
use mikro_gui_host_tests::{serial, ui_font};

const SHIFT: u8 = sys::KMOD_SHIFT;
const CTRL: u8 = sys::KMOD_CTRL;
const ALT: u8 = sys::KMOD_ALT;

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
    if mods & CTRL != 0 {
        e.ch = (c as u32) & 0x1f;
    } else {
        e.ch = c as u32;
    }
    e
}
fn typ(e: &mut LineEdit, s: &str) {
    for c in s.chars() {
        e.key_event(&ch(c));
    }
}
fn canvas() -> Canvas {
    let mut c = Canvas::new(400, 200);
    c.set_ttf(ui_font());
    c
}

#[test]
fn typing_inserts_at_the_caret() {
    let _g = serial();
    let mut e = LineEdit::with_text("New Folder");
    assert_eq!(e.caret, 10);
    e.key_event(&key(sys::KEY_HOME, 0));
    assert_eq!(e.caret, 0);
    typ(&mut e, "My ");
    assert_eq!(e.value(), "My New Folder");
    assert_eq!(e.caret, 3);
    e.key_event(&key(sys::KEY_END, 0));
    e.key_event(&key(sys::KEY_LEFT, 0));
    e.key_event(&key(sys::KEY_LEFT, 0));
    assert_eq!(e.key_event(&key(sys::KEY_BACKSPACE, 0)), EditResult::Changed);
    assert_eq!(e.value(), "My New Foler");
    assert_eq!(e.key_event(&key(sys::KEY_DELETE, 0)), EditResult::Changed);
    assert_eq!(e.value(), "My New Folr");
}

#[test]
fn shift_arrows_select_and_typing_replaces() {
    let _g = serial();
    let mut e = LineEdit::with_text("hello world");
    e.key_event(&key(sys::KEY_LEFT, SHIFT));
    e.key_event(&key(sys::KEY_LEFT, SHIFT));
    assert_eq!(e.selection(), Some((9, 11)));
    assert_eq!(e.selected_text(), "ld");
    typ(&mut e, "X");
    assert_eq!(e.value(), "hello worX");
    assert_eq!(e.selection(), None);
    // Shift+Home selects to the start; a plain arrow collapses to its side.
    e.key_event(&key(sys::KEY_HOME, SHIFT));
    assert_eq!(e.selection(), Some((0, 10)));
    e.key_event(&key(sys::KEY_LEFT, 0));
    assert_eq!((e.caret, e.selection()), (0, None));
    e.key_event(&key(sys::KEY_END, SHIFT));
    e.key_event(&key(sys::KEY_RIGHT, 0));
    assert_eq!((e.caret, e.selection()), (10, None));
}

#[test]
fn word_movement_and_word_delete() {
    let _g = serial();
    let mut e = LineEdit::with_text("one two  three");
    e.key_event(&key(sys::KEY_LEFT, CTRL));
    assert_eq!(e.caret, 9);
    e.key_event(&key(sys::KEY_LEFT, ALT));
    assert_eq!(e.caret, 4);
    e.key_event(&key(sys::KEY_RIGHT, CTRL));
    assert_eq!(e.caret, 9, "next word skips the word and the following spaces");
    e.key_event(&key(sys::KEY_END, 0));
    e.key_event(&key(sys::KEY_BACKSPACE, CTRL));
    assert_eq!(e.value(), "one two  ");
    e.key_event(&key(sys::KEY_HOME, 0));
    e.key_event(&key(sys::KEY_DELETE, CTRL));
    assert_eq!(e.value(), "two  ");
}

#[test]
fn select_all_clipboard_and_undo() {
    let _g = serial();
    sys::clip_reset();
    let mut e = LineEdit::with_text("abc def");
    e.key_event(&letter('a', CTRL));
    assert_eq!(e.selection(), Some((0, 7)));
    e.key_event(&letter('c', CTRL));
    assert_eq!(e.key_event(&letter('x', CTRL)), EditResult::Changed);
    assert_eq!(e.value(), "");
    assert_eq!(e.key_event(&letter('v', CTRL)), EditResult::Changed);
    assert_eq!(e.key_event(&letter('v', CTRL)), EditResult::Changed);
    assert_eq!(e.value(), "abc defabc def");
    assert_eq!(e.key_event(&letter('z', CTRL)), EditResult::Changed);
    assert_eq!(e.value(), "abc def");
    e.key_event(&letter('y', CTRL));
    assert_eq!(e.value(), "abc defabc def");
    // A single-line field flattens pasted newlines.
    sys::clip_set(b"x\ny");
    e.set_text("");
    e.key_event(&letter('v', CTRL));
    assert_eq!(e.value(), "x y");
    // Multi-line keeps them.
    let mut m = LineEdit::multiline("");
    m.key_event(&letter('v', CTRL));
    assert_eq!(m.value(), "x\ny");
    sys::clip_reset();
}

#[test]
fn enter_escape_and_ignored_keys() {
    let _g = serial();
    let mut e = LineEdit::with_text("x");
    assert_eq!(e.key_event(&key(sys::KEY_ENTER, 0)), EditResult::Submit);
    assert_eq!(e.key_event(&key(sys::KEY_ESC, 0)), EditResult::Cancel);
    assert_eq!(e.key_event(&key(sys::KEY_TAB, 0)), EditResult::Ignored);
    assert_eq!(e.key_event(&key(sys::KEY_UP, 0)), EditResult::Ignored, "a single line leaves Up/Down to the caller");
    let mut up = key(sys::KEY_A, 0);
    up.flags = 0;
    up.ch = 'a' as u32;
    assert_eq!(e.key_event(&up), EditResult::Ignored, "key-ups are ignored");
    let mut m = LineEdit::multiline("ab");
    assert_eq!(m.key_event(&key(sys::KEY_ENTER, 0)), EditResult::Changed);
    assert_eq!(m.value(), "ab\n");
    assert_eq!(m.key_event(&key(sys::KEY_ENTER, CTRL)), EditResult::Submit);
}

#[test]
fn max_bytes_and_filter() {
    let _g = serial();
    let mut e = LineEdit::new().max_bytes(4).filter(|c| if c == '/' { None } else { Some(c.to_ascii_uppercase()) });
    typ(&mut e, "a/bcdef");
    assert_eq!(e.value(), "ABCD");
    let mut u = LineEdit::new().max_bytes(3);
    typ(&mut u, "éé");
    assert_eq!(u.value(), "é", "never splits a multi-byte char over the limit");
}

#[test]
fn legacy_byte_stream() {
    let _g = serial();
    let mut e = LineEdit::new();
    for &b in "héllo wörld".as_bytes() {
        e.key_byte(b);
    }
    assert_eq!(e.value(), "héllo wörld");
    for &b in b"\x1b[1;5D" {
        e.key_byte(b);
    }
    assert_eq!(e.caret, 6, "Ctrl+Left by word");
    for &b in b"\x1b[1;2C\x1b[1;2C" {
        e.key_byte(b);
    }
    assert_eq!(e.selection(), Some((6, 8)));
    e.key_byte(0x7f);
    assert_eq!(e.value(), "héllo rld");
    for &b in b"\x1b[H\x1b[3~" {
        e.key_byte(b);
    }
    assert_eq!(e.value(), "éllo rld");
    e.key_byte(0x01);
    assert_eq!(e.selection(), Some((0, 8)));
    assert_eq!(e.key_byte(b'\r'), EditResult::Submit);
    e.key_byte(0x17); // Ctrl+W: delete the selection / word back
    assert_eq!(e.value(), "");
}

#[test]
fn word_selection_helpers() {
    let _g = serial();
    let e = LineEdit::with_text("foo bar, baz");
    assert_eq!(e.word_at(1), (0, 3));
    assert_eq!(e.word_at(3), (3, 4), "on a space: the space run");
    assert_eq!(e.word_at(7), (7, 8), "punctuation is its own word");
    assert_eq!(e.word_at(12), (9, 12), "just past the end: the last word");
}

#[test]
fn click_drag_and_double_click_hit_the_drawn_text() {
    let _g = serial();
    let mut c = canvas();
    let mut e = LineEdit::with_text("alpha beta gamma");
    let r = Rect::new(10, 10, 300, 30);
    e.draw(&mut c, r, 16, &EditColors::new(0, 0x888888, 0x3366FF), true);
    // Click before the text: caret 0; far right: the end.
    e.press(r.x + 1, r.y + 10, false, 1000);
    e.release();
    assert_eq!((e.caret, e.selection()), (0, None));
    e.press(r.x + 290, r.y + 10, false, 5000);
    e.release();
    assert_eq!(e.caret, 16);
    // Drag from the start to the end of "alpha".
    let (x0, _) = {
        e.set_caret(0, false);
        e.draw(&mut c, r, 16, &EditColors::new(0, 0x888888, 0x3366FF), true);
        e.caret_pos().unwrap()
    };
    e.set_caret(5, false);
    e.draw(&mut c, r, 16, &EditColors::new(0, 0x888888, 0x3366FF), true);
    let (x5, _) = e.caret_pos().unwrap();
    assert!(x5 > x0);
    e.press(x0, r.y + 10, false, 10_000);
    assert!(e.drag(x5, r.y + 10));
    e.release();
    assert_eq!(e.selection(), Some((0, 5)));
    // Shift+click extends.
    e.press(r.x + 290, r.y + 10, true, 20_000);
    e.release();
    assert_eq!(e.selection(), Some((0, 16)));
    // Double click selects the word; a triple click everything.
    let xm = x0 + (x5 - x0) / 2;
    e.press(xm, r.y + 10, false, 30_000);
    e.release();
    e.press(xm, r.y + 10, false, 30_200);
    e.release();
    assert_eq!(e.selection(), Some((0, 5)));
    e.press(xm, r.y + 10, false, 30_400);
    e.release();
    assert_eq!(e.selection(), Some((0, 16)));
}

#[test]
fn long_text_scrolls_to_keep_the_caret_visible() {
    let _g = serial();
    let mut c = canvas();
    let long = "a fairly long file name that cannot fit.txt";
    let mut e = LineEdit::with_text(long);
    let r = Rect::new(0, 0, 80, 24);
    let col = EditColors::new(0, 0, 0x3366FF);
    e.draw(&mut c, r, 14, &col, true);
    assert!(e.scroll > 0, "the end of the text is in view");
    let (cx, _) = e.caret_pos().unwrap();
    assert!(cx >= r.x && cx <= r.x + r.w as i32, "caret inside the field: {cx}");
    e.key_event(&key(sys::KEY_HOME, 0));
    e.draw(&mut c, r, 14, &col, true);
    assert_eq!(e.scroll, 0);
    let (cx, _) = e.caret_pos().unwrap();
    assert!(cx >= r.x && cx <= r.x + 4);
    // Nothing is painted outside the field.
    let px = mikro_gui_host_tests::pixels(&c);
    let w = 400;
    assert!((0..200).all(|y| (r.w as usize + 2..400).all(|x| px[y * w + x] & 0xFF_FFFF == 0)), "text clipped to the field");
}

#[test]
fn centered_alignment_places_short_text_mid_field() {
    let _g = serial();
    let mut c = canvas();
    let mut e = LineEdit::with_text("ab").align(Align::Center);
    let r = Rect::new(0, 0, 200, 24);
    e.draw(&mut c, r, 14, &EditColors::new(0xFFFFFF, 0, 0x3366FF), true);
    e.set_caret(0, false);
    let (x0, _) = e.caret_pos().unwrap();
    assert!(x0 > 80 && x0 < 100, "x0 = {x0}");
}

#[test]
fn multiline_wraps_and_moves_vertically() {
    let _g = serial();
    let mut c = canvas();
    let mut e = LineEdit::multiline("first line\nthe second paragraph is long enough to wrap around");
    let r = Rect::new(0, 0, 120, 200);
    let col = EditColors::new(0, 0, 0x3366FF);
    e.set_caret(0, false);
    e.draw(&mut c, r, 14, &col, true);
    let (_, y0) = e.caret_pos().unwrap();
    e.key_event(&key(sys::KEY_DOWN, 0));
    e.draw(&mut c, r, 14, &col, true);
    let (_, y1) = e.caret_pos().unwrap();
    assert!(y1 > y0, "Down moves to the next line");
    assert!(e.caret >= 11, "into the second paragraph: {}", e.caret);
    e.key_event(&key(sys::KEY_DOWN, 0));
    e.draw(&mut c, r, 14, &col, true);
    let (_, y2) = e.caret_pos().unwrap();
    assert!(y2 > y1, "the long paragraph wrapped onto a further line");
    assert!(e.caret < e.char_count());
    // End of a soft-wrapped line stays on it; Ctrl+End goes to the end.
    e.key_event(&key(sys::KEY_END, 0));
    e.draw(&mut c, r, 14, &col, true);
    assert_eq!(e.caret_pos().unwrap().1, y2);
    e.key_event(&key(sys::KEY_END, CTRL));
    assert_eq!(e.caret, e.char_count());
    e.key_event(&key(sys::KEY_UP, SHIFT));
    assert!(e.selection().is_some());
    // Clicking on the first line puts the caret there.
    e.draw(&mut c, r, 14, &col, true);
    e.press(1, y0 + 4, false, 0);
    e.release();
    assert_eq!(e.caret, 0);
}

#[test]
fn multiline_scrolls_vertically_to_the_caret() {
    let _g = serial();
    let mut c = canvas();
    let text: String = (0..20).map(|i| format!("line {i}\n")).collect();
    let mut e = LineEdit::multiline(&text);
    let r = Rect::new(0, 0, 200, 60);
    let col = EditColors::new(0, 0, 0x3366FF);
    e.draw(&mut c, r, 12, &col, true);
    assert!(e.scroll > 0, "caret at the end: scrolled down");
    let (_, y) = e.caret_pos().unwrap();
    assert!(y >= 0 && y < 60);
    e.key_event(&key(sys::KEY_HOME, CTRL));
    e.draw(&mut c, r, 12, &col, true);
    assert_eq!(e.scroll, 0);
}

#[test]
fn rtl_arrows_follow_the_visual_direction() {
    let _g = serial();
    i18n::set_locale(Locale::En);
    let mut e = LineEdit::with_text("مرحبا");
    e.set_caret(0, false);
    // In an RTL paragraph ← moves forward (towards the end of the text).
    e.key_event(&key(sys::KEY_LEFT, 0));
    assert_eq!(e.caret, 1);
    e.key_event(&key(sys::KEY_RIGHT, 0));
    assert_eq!(e.caret, 0);
    let mut l = LineEdit::with_text("abc");
    l.set_caret(0, false);
    l.key_event(&key(sys::KEY_RIGHT, 0));
    assert_eq!(l.caret, 1);
}

#[test]
fn rtl_field_is_right_aligned_and_hit_tests() {
    let _g = serial();
    let mut c = canvas();
    let mut e = LineEdit::with_text("مرحبا");
    let r = Rect::new(0, 0, 200, 24);
    let col = EditColors::new(0, 0, 0x3366FF);
    e.set_caret(0, false);
    e.draw(&mut c, r, 16, &col, true);
    let (x0, _) = e.caret_pos().unwrap();
    assert!(x0 > 150, "logical start of an RTL value is at the right: {x0}");
    // Clicking at the far left lands on the logical end.
    e.press(1, 10, false, 0);
    e.release();
    assert_eq!(e.caret, 5);
}

#[test]
fn password_mask_refuses_copy() {
    let _g = serial();
    sys::clip_reset();
    let mut e = LineEdit::with_text("secret");
    e.mask = true;
    e.select_all();
    assert!(!e.copy());
    assert!(!e.cut());
    assert_eq!(e.value(), "secret");
}
