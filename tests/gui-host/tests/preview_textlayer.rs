//! Preview's selectable-text overlay (`apps/gui/preview/src/textlayer.rs`,
//! compiled verbatim): line grouping, space inference, caret hit-testing,
//! extraction, highlight rects and Find — the machinery shared by PDF text
//! and OCR overlays.

#![allow(dead_code)]

extern crate alloc;

#[path = "../../../apps/gui/preview/src/textlayer.rs"]
mod textlayer;

use textlayer::*;

/// Glyph boxes as a PDF extractor produces them: one per char, 6 pt advance,
/// a 10 pt line box; `gap` = extra space before word starts (no space glyph).
fn pdf_line(b: &mut TextBuilder, text: &str, x0: f32, y0: f32) {
    let mut x = x0;
    for c in text.chars() {
        if c == ' ' {
            x += 3.0; // a word gap with no space glyph
            continue;
        }
        let mut buf = [0u8; 4];
        b.push(Rect::new(x, y0, x + 6.0, y0 + 10.0), c.encode_utf8(&mut buf));
        x += 6.0;
    }
}

#[test]
fn infers_spaces_and_lines_from_geometry() {
    let mut b = TextBuilder::new();
    pdf_line(&mut b, "Hello PDF", 10.0, 10.0);
    pdf_line(&mut b, "second line", 10.0, 24.0);
    let l = b.finish();
    assert_eq!(l.lines.len(), 2);
    assert_eq!(l.text_range(0, l.len()), "Hello PDF\nsecond line");
}

#[test]
fn explicit_space_glyphs_become_separators() {
    let mut b = TextBuilder::new();
    b.push(Rect::new(0.0, 0.0, 6.0, 10.0), "a");
    b.push(Rect::new(6.0, 0.0, 9.0, 10.0), " ");
    b.push(Rect::new(9.0, 0.0, 15.0, 10.0), "b");
    // A ligature glyph carries two characters.
    b.push(Rect::new(15.0, 0.0, 25.0, 10.0), "fi");
    let l = b.finish();
    assert_eq!(l.len(), 3);
    assert_eq!(l.text_range(0, 3), "a bfi");
    assert_eq!(l.find("BFI"), vec![(1, 3)]);
}

#[test]
fn caret_and_drag_selection() {
    let mut b = TextBuilder::new();
    pdf_line(&mut b, "abcdef", 0.0, 0.0);
    pdf_line(&mut b, "ghij", 0.0, 20.0);
    let l = b.finish();
    // Left half of 'c' → before it; right half → after it.
    assert_eq!(l.caret_at(13.0, 5.0), 2);
    assert_eq!(l.caret_at(16.0, 5.0), 3);
    // Past the end of the first line, and above everything.
    assert_eq!(l.caret_at(500.0, 5.0), 6);
    assert_eq!(l.caret_at(0.0, -50.0), 0);
    // Below the last line → the last line.
    assert_eq!(l.caret_at(500.0, 300.0), 10);
    // A drag from 'c' to 'h' spans both lines with one rect per line.
    let rects = l.range_rects(2, 8);
    assert_eq!(rects.len(), 2);
    assert_eq!(l.text_range(2, 8), "cdef\ngh");
    assert!(l.over_text(3.0, 5.0));
    assert!(!l.over_text(3.0, 15.5));
}

#[test]
fn word_selection() {
    let mut b = TextBuilder::new();
    pdf_line(&mut b, "one two, three", 0.0, 0.0);
    let l = b.finish();
    // Glyph 4 is 'w' of "two".
    assert_eq!(l.word_at(4), (3, 6));
    assert_eq!(l.text_range(3, 6), "two");
}

#[test]
fn find_is_case_insensitive_and_spans_lines() {
    let mut b = TextBuilder::new();
    pdf_line(&mut b, "Find the needle", 0.0, 0.0);
    pdf_line(&mut b, "in the haystack", 0.0, 20.0);
    let l = b.finish();
    assert_eq!(l.find("THE").len(), 2);
    // "needle in" crosses the line break (a newline matches a space).
    let m = l.find("needle in");
    assert_eq!(m.len(), 1);
    let (s, e) = m[0];
    assert_eq!(l.text_range(s, e), "needle\nin");
    assert!(l.find("absent").is_empty());
    assert!(l.find("   ").is_empty());
}

#[test]
fn ocr_words_overlay() {
    // OCR output: word boxes in image pixels.
    let l = TextLayer::from_words(vec![
        (Rect::new(10.0, 10.0, 70.0, 30.0), String::from("Scanned")),
        (Rect::new(80.0, 10.0, 120.0, 30.0), String::from("page")),
        (Rect::new(10.0, 40.0, 50.0, 60.0), String::from("ٱلنص")),
    ]);
    assert_eq!(l.text_range(0, l.len()), "Scanned page\nٱلنص");
    // Partial selection inside a word works on the evenly split boxes.
    let c0 = l.caret_at(11.0, 20.0);
    let c1 = l.caret_at(42.0, 20.0);
    assert_eq!(l.text_range(c0, c1), "Scan");
    assert_eq!(l.find("PAGE"), vec![(7, 11)]);
}
