//! Timing + peak-heap measurement on a document-like page (prints a report;
//! asserts only accuracy). `cargo test --test bench -- --nocapture`.
mod common;
use common::*;
use mikro_font::bidi::BaseDirection;
use mikro_ocr::{JobState, OcrJob, Phase};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

struct Counting;
static CUR: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            let c = CUR.fetch_add(l.size(), Relaxed) + l.size();
            PEAK.fetch_max(c, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        CUR.fetch_sub(l.size(), Relaxed);
        System.dealloc(p, l)
    }
}
#[global_allocator]
static A: Counting = Counting;

const WORDS: &str = "the of and to in is that for it as was with be by on not he this are or his from at which but have an they you were her she there would their we him been has when who will more no if out so said what up its about into than them can only other new some could time these two may then do first any my now such like our over man me even most made after also did many before must through back years where much your way well down should because each just those people how too little state good very make world still own see men work long get here between both life being under never day same another know while last might us great old year off come since against go came right used take three";

#[test]
fn page_timings() {
    let t = Instant::now();
    let base = CUR.load(Relaxed);
    let ocr = en();
    let load_t = t.elapsed();
    let model_mem = CUR.load(Relaxed) - base;

    // A 1224x1584 "page" (8.5x11in at 144 dpi): title + 26 body lines.
    let (w, h) = (1224u32, 1584u32);
    let mut img = canvas(w, h);
    let mut body = font("NotoSans-Regular.ttf");
    let mut bold = font("NotoSans-Bold.ttf");
    draw(&mut img, &mut bold, "Quarterly Report 2026", 110, 90, 44, BaseDirection::Ltr);
    let words: Vec<&str> = WORDS.split(' ').collect();
    let mut want = vec!["Quarterly Report 2026".to_string()];
    let mut wi = 0;
    for i in 0..26 {
        let mut line = String::new();
        while line.len() < 70 {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(words[wi % words.len()]);
            wi += 1;
        }
        draw(&mut img, &mut body, &line, 110, 190 + 48 * i, 24, BaseDirection::Ltr);
        want.push(line);
    }
    dump(&img, "page");

    PEAK.store(CUR.load(Relaxed), Relaxed);
    let before = CUR.load(Relaxed);
    let mut job = OcrJob::new(img.clone());
    let mut det = Duration::ZERO;
    let mut rec = Duration::ZERO;
    let mut worst = Duration::ZERO;
    let mut worst_det = Duration::ZERO;
    let mut units = 0;
    let mut det_peak = 0;
    loop {
        let phase = job.progress().phase;
        let t = Instant::now();
        let st = job.step(ocr, 1);
        let d = t.elapsed();
        units += 1;
        if phase == Phase::Detect {
            det += d;
            worst_det = worst_det.max(d);
            det_peak = PEAK.load(Relaxed) - before;
        } else {
            rec += d;
            worst = worst.max(d);
        }
        if st == JobState::Done {
            break;
        }
    }
    let peak = PEAK.load(Relaxed) - before;
    let lines = job.lines();
    let chunks: usize = job.quads().iter().map(|q| ((48.0 * q.width() / q.height()) as usize).saturating_sub(96).div_ceil(224).max(1)).sum();
    let mut edits = 0;
    let mut chars = 0;
    for (l, w) in lines.iter().zip(&want) {
        edits += edit_distance(&l.text, w);
        chars += w.chars().count();
        if l.text != *w {
            eprintln!("  got  {:?}\n  want {:?}", l.text, w);
        }
    }
    eprintln!("--- mikro-ocr page benchmark (host, single thread) ---");
    eprintln!("model load            {load_t:?}, model heap {:.1} MiB", model_mem as f64 / 1048576.0);
    eprintln!("page                  {w}x{h}, det input {:?}", det_dims(w, h));
    eprintln!("detect (5 units)      {det:?} (slowest unit {worst_det:?}), peak heap {:.1} MiB", det_peak as f64 / 1048576.0);
    eprintln!("recognize             {rec:?} for {} lines / ~{chunks} chunks; {:?}/chunk; slowest unit {worst:?}", lines.len(), rec / chunks.max(1) as u32);
    eprintln!("units                 {units}");
    eprintln!("peak heap (job)       {:.1} MiB", peak as f64 / 1048576.0);
    eprintln!("accuracy              {} lines (want {}), CER {:.4}", lines.len(), want.len(), edits as f32 / chars as f32);
    assert_eq!(lines.len(), want.len());
    assert!((edits as f32 / chars as f32) < 0.01);
}

fn det_dims(w: u32, h: u32) -> (u32, u32) {
    let r = 960.0 / w.max(h) as f32;
    let f = |v: u32| (((v as f32 * r) / 32.0).round() as u32).max(1) * 32;
    (f(w), f(h))
}
