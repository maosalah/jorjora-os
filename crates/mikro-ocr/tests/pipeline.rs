//! End-to-end OCR on rendered text with the shipped models.
mod common;
use common::*;
use mikro_font::bidi::BaseDirection;
use mikro_ocr::{JobState, OcrJob, Phase};
use std::time::Instant;

const PARA: &[&str] = &[
    "The quick brown fox jumps over the lazy dog.",
    "MikroOS reads text from images, offline.",
    "Invoice #2041: total $1,234.56 due 2026-11-30",
    "PLEASE READ THIS LICENSE. IF YOU DO NOT AGREE, STOP.",
];

fn page() -> mikro_ocr::Image {
    let mut img = canvas(900, 60 + 48 * PARA.len() as u32);
    let mut f = font("NotoSans-Regular.ttf");
    for (i, l) in PARA.iter().enumerate() {
        draw(&mut img, &mut f, l, 30, 30 + 48 * i as i32, 26, BaseDirection::Ltr);
    }
    img
}

#[test]
fn paragraph_end_to_end() {
    let ocr = en();
    let img = page();
    dump(&img, "paragraph");
    let t = Instant::now();
    let lines = ocr.run(&img, &mut |_| true);
    eprintln!("run: {:?}", t.elapsed());
    for l in &lines {
        eprintln!("{:.3} {:?} {:?}", l.conf, l.text, l.quad.bbox());
    }
    assert_eq!(lines.len(), PARA.len(), "line count");
    let mut total = 0f32;
    for (l, want) in lines.iter().zip(PARA) {
        let c = cer(&norm(&l.text), want);
        total += c;
        assert!(c <= 0.05, "{:?} vs {:?} (CER {c})", l.text, want);
        assert!(!l.rtl);
        assert_eq!(l.chars.len(), l.text.chars().count());
    }
    eprintln!("mean CER {}", total / PARA.len() as f32);
}

#[test]
fn job_is_incremental_and_matches_run() {
    let ocr = en();
    let img = page();
    let mut job = OcrJob::new(img.clone());
    let mut steps = 0;
    let mut last = 0.0f32;
    let mut saw_rec = false;
    let mut worst = std::time::Duration::ZERO;
    loop {
        let t = Instant::now();
        let st = job.step(ocr, 1);
        worst = worst.max(t.elapsed());
        steps += 1;
        match st {
            JobState::Done => break,
            JobState::Running(p) => {
                assert!(p.fraction >= last - 1e-6, "progress went backwards");
                last = p.fraction;
                saw_rec |= p.phase == Phase::Recognize;
            }
        }
    }
    eprintln!("{steps} steps, slowest {worst:?}");
    assert!(saw_rec);
    assert!(steps > 10);
    let a: Vec<String> = job.lines().iter().map(|l| l.text.clone()).collect();
    let b: Vec<String> = ocr.run(&img, &mut |_| true).into_iter().map(|l| l.text).collect();
    assert_eq!(a, b);
}

#[test]
fn cancel_keeps_partial_results() {
    let ocr = en();
    let img = page();
    let mut n = 0;
    let lines = ocr.run(&img, &mut |p| {
        n += 1;
        !(p.phase == Phase::Recognize && p.lines_done >= 2)
    });
    assert!(lines.len() >= 1 && lines.len() < PARA.len(), "{} lines", lines.len());
}

#[test]
fn detect_and_recognize_api() {
    let ocr = en();
    let img = page();
    let quads = ocr.detect(&img);
    assert_eq!(quads.len(), PARA.len());
    // Top-to-bottom order.
    for w in quads.windows(2) {
        assert!(w[0].center().y < w[1].center().y);
    }
    let l = ocr.recognize(&img, &quads[1]).expect("line");
    assert_eq!(norm(&l.text), PARA[1]);
}

#[test]
fn char_boxes_select_partial_line() {
    let ocr = en();
    let mut img = canvas(700, 80);
    let mut f = font("NotoSans-Regular.ttf");
    let x0 = 20;
    let w = draw(&mut img, &mut f, "alpha beta gamma", x0, 20, 30, BaseDirection::Ltr);
    let lines = ocr.run(&img, &mut |_| true);
    assert_eq!(lines.len(), 1);
    let l = &lines[0];
    assert_eq!(l.text, "alpha beta gamma");
    // Character boxes are monotonic left to right and inside the line.
    let (lx0, _, lx1, _) = l.quad.bbox();
    let mut prev = f32::MIN;
    for c in &l.chars {
        let (a, _, b, _) = c.quad.bbox();
        assert!(a >= lx0 - 1.0 && b <= lx1 + 1.0);
        assert!(a + 0.5 >= prev, "{:?}", c);
        prev = a;
    }
    // Select the middle word by its rendered x range.
    let _ = w;
    let mut scratch = canvas(700, 80);
    let a = draw(&mut scratch, &mut f, "alpha ", 0, 0, 30, BaseDirection::Ltr);
    let b = draw(&mut scratch, &mut f, "alpha beta", 0, 0, 30, BaseDirection::Ltr);
    let mid0 = (x0 + a) as f32 + 3.0;
    let mid1 = (x0 + b) as f32 - 3.0;
    let r = l.byte_range_in_x(mid0, mid1);
    assert_eq!(l.text[r].trim(), "beta");
}

#[test]
fn very_long_line_is_chunked() {
    let ocr = en();
    let text = "Chunked recognition keeps every step small: this sentence is far wider than three hundred and twenty pixels.";
    let mut img = canvas(1500, 70);
    let mut f = font("NotoSans-Regular.ttf");
    draw(&mut img, &mut f, text, 10, 20, 22, BaseDirection::Ltr);
    dump(&img, "long");
    let lines = ocr.run(&img, &mut |_| true);
    assert_eq!(lines.len(), 1);
    let c = cer(&norm(&lines[0].text), text);
    eprintln!("{:?} CER {c}", lines[0].text);
    assert!(c <= 0.03, "{:?}", lines[0].text);
}

#[test]
fn two_columns_same_row_order_left_to_right() {
    let ocr = en();
    let mut img = canvas(800, 80);
    let mut f = font("NotoSans-Regular.ttf");
    draw(&mut img, &mut f, "Left side", 20, 22, 26, BaseDirection::Ltr);
    draw(&mut img, &mut f, "Right side", 520, 26, 26, BaseDirection::Ltr);
    let lines = ocr.run(&img, &mut |_| true);
    let t: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(t, ["Left side", "Right side"]);
}

#[test]
fn empty_and_tiny_images() {
    let ocr = en();
    assert!(ocr.run(&canvas(1, 1), &mut |_| true).is_empty());
    assert!(ocr.run(&canvas(200, 100), &mut |_| true).is_empty());
    assert!(ocr.run(&mikro_ocr::Image::new(0, 0), &mut |_| true).is_empty());
}
