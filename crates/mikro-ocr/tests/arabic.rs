//! Arabic recognition (PP-OCRv3 arabic rec + shared detector).
mod common;
use common::*;
use mikro_font::bidi::BaseDirection;
use mikro_ocr::RecArch;

const LINES: &[&str] = &["مرحبا بالعالم", "نظام التشغيل يقرأ النص", "كتاب جديد"];

#[test]
fn arabic_lines() {
    let ocr = ar();
    assert_eq!(ocr.arch(), RecArch::Ar);
    let mut img = canvas(700, 60 + 56 * LINES.len() as u32);
    let mut f = font("NotoSansArabic-Regular.ttf");
    for (i, l) in LINES.iter().enumerate() {
        // Right-aligned like real RTL text.
        let mut scratch = canvas(700, 60);
        let w = draw(&mut scratch, &mut f, l, 0, 0, 30, BaseDirection::Rtl);
        draw(&mut img, &mut f, l, 660 - w, 24 + 56 * i as i32, 30, BaseDirection::Rtl);
    }
    dump(&img, "arabic");
    let lines = ocr.run(&img, &mut |_| true);
    for l in &lines {
        eprintln!("{:.3} rtl={} {:?}", l.conf, l.rtl, l.text);
    }
    assert_eq!(lines.len(), LINES.len());
    let mut total = 0.0;
    for (l, want) in lines.iter().zip(LINES) {
        assert!(l.rtl);
        let c = cer(&norm(&l.text), want);
        total += c;
        assert!(c <= 0.15, "{:?} vs {:?} (CER {c})", l.text, want);
        // Logical order: the first char's box is at the right end.
        let first = l.chars.first().unwrap().quad.center().x;
        let last = l.chars.last().unwrap().quad.center().x;
        assert!(first > last, "chars not right-to-left");
    }
    eprintln!("mean CER {}", total / LINES.len() as f32);
}

#[test]
fn arabic_words_on_one_row_order_right_to_left() {
    let ocr = ar();
    let mut img = canvas(900, 90);
    let mut f = font("NotoSansArabic-Regular.ttf");
    draw(&mut img, &mut f, "كتاب", 650, 24, 32, BaseDirection::Rtl);
    draw(&mut img, &mut f, "قلم", 80, 24, 32, BaseDirection::Rtl);
    let lines = ocr.run(&img, &mut |_| true);
    let t: Vec<String> = lines.iter().map(|l| norm(&l.text)).collect();
    eprintln!("{t:?}");
    assert_eq!(t.len(), 2);
    assert!(cer(&t[0], "كتاب") <= 0.25 && cer(&t[1], "قلم") <= 0.34, "{t:?}");
}
