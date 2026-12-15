//! Unit tests for the pure post-processing pieces (host only).
extern crate std;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::geom::{convex_hull, min_area_rect, Point, Quad};
use crate::rec::{self, ctc_greedy, merge_chunks, plan_chunks, Chunk, Emit, Join, Piece, Strip};
use crate::{order_indices, parse_dict, Config};

fn table() -> Vec<String> {
    parse_dict("a\nb\nc\n.\n")
}

/// One-hot probability rows for a class sequence (0 = blank).
fn rows(seq: &[u32], classes: usize) -> Vec<f32> {
    let mut v = vec![0f32; seq.len() * classes];
    for (t, &c) in seq.iter().enumerate() {
        v[t * classes + c as usize] = 1.0;
    }
    v
}

#[test]
fn dict_table_has_blank_and_space() {
    let t = table();
    assert_eq!(t.len(), 6);
    assert_eq!(t[0], "");
    assert_eq!(t[1], "a");
    assert_eq!(t[5], " ");
    // CRLF dictionaries and a missing final newline.
    assert_eq!(parse_dict("x\r\ny"), vec!["", "x", "y", " "]);
}

#[test]
fn ctc_collapses_repeats_and_blanks() {
    // a a _ a b b _ _ c
    let p = rows(&[1, 1, 0, 1, 2, 2, 0, 0, 3], 6);
    let e = ctc_greedy(&p, 6, 8.0, 100.0, &[], 0.0);
    let s: Vec<u32> = e.iter().map(|e| e.class).collect();
    assert_eq!(s, [1, 1, 2, 3]);
    // Positions: centre of each symbol's timestep run, in pixels + offset.
    assert_eq!(e[0].x, 100.0 + 1.0 * 8.0); // run t=0..2 -> centre 1.0
    assert_eq!(e[1].x, 100.0 + 3.5 * 8.0);
    assert_eq!(e[2].x, 100.0 + 5.0 * 8.0); // run t=4..6
    assert_eq!(e[3].x, 100.0 + 8.5 * 8.0);
}

#[test]
fn ctc_inserts_space_from_blank_run_evidence() {
    let classes = 6;
    let mut p = rows(&[1, 0, 0, 0, 2], classes);
    // Weak space evidence at t=2.
    p[2 * classes + 5] = 0.04;
    let e = ctc_greedy(&p, classes, 8.0, 0.0, &[5], 0.03);
    assert_eq!(e.iter().map(|e| e.class).collect::<Vec<_>>(), [1, 5, 2]);
    assert_eq!(e[1].x, 2.5 * 8.0);
    // Below threshold: no space.
    let e = ctc_greedy(&p, classes, 8.0, 0.0, &[5], 0.05);
    assert_eq!(e.iter().map(|e| e.class).collect::<Vec<_>>(), [1, 2]);
    // Never a leading space.
    let mut p = rows(&[0, 0, 2], classes);
    p[classes + 5] = 0.5;
    let e = ctc_greedy(&p, classes, 8.0, 0.0, &[5], 0.03);
    assert_eq!(e.iter().map(|e| e.class).collect::<Vec<_>>(), [2]);
}

#[test]
fn chunk_plan_covers_with_overlap() {
    assert_eq!(plan_chunks(100, 320, 96), [(0, 100)]);
    assert_eq!(plan_chunks(320, 320, 96), [(0, 320)]);
    for w in [321usize, 500, 544, 1000, 4096] {
        let c = plan_chunks(w, 320, 96);
        assert_eq!(c[0].0, 0);
        assert_eq!(c.last().map(|l| l.0 + l.1), Some(w), "w={w} {c:?}");
        for p in c.windows(2) {
            assert!(p[1].0 > p[0].0, "progress");
            assert!(p[0].0 + p[0].1 >= p[1].0 + 96, "overlap w={w} {c:?}");
        }
        assert!(c.iter().all(|x| x.1 == 320));
    }
}

fn ov2() -> [Chunk; 2] {
    [Chunk { start: 0, width: 320, join: Join::Overlap }, Chunk { start: 224, width: 320, join: Join::End }]
}

/// A 48-px strip with "ink" columns everywhere except the given blank runs.
fn strip(w: usize, blanks: &[(usize, usize)]) -> Strip {
    let h = 48;
    let mut data = vec![1.0f32; 3 * w * h];
    for x in 0..w {
        if blanks.iter().any(|&(a, b)| x >= a && x < b) {
            continue;
        }
        for c in 0..3 {
            data[c * w * h + 20 * w + x] = -1.0; // one dark pixel per column
        }
    }
    Strip { w, h, data, quad: Quad::rect(0.0, 0.0, w as f32, 48.0), bg: [1.0; 3] }
}

#[test]
fn plan_cuts_in_blank_gaps_with_context() {
    // Word gaps (12 px) at 250 and 450, a letter gap (3 px) at 650.
    let st = strip(900, &[(250, 262), (450, 462), (650, 653)]);
    let c = plan(&st);
    assert_eq!(
        c,
        [
            Chunk { start: 0, width: 256 + 32, join: Join::Gap { a: 250, b: 262 } },
            Chunk { start: 224, width: 456 + 32 - 224, join: Join::Gap { a: 450, b: 462 } },
            Chunk { start: 424, width: 651 + 32 - 424, join: Join::Gap { a: 650, b: 653 } },
            Chunk { start: 619, width: 900 - 619, join: Join::End },
        ]
    );
    for k in 0..c.len() {
        assert!(c[k].width <= 320);
        let (data, pw, x0) = rec::chunk_input(&st, &c, k);
        assert!(pw <= 320 && pw % 8 == 0);
        assert_eq!(data.len(), 3 * 48 * pw);
        assert_eq!(x0, c[k].start as f32);
    }
    // No blank columns at all: overlapping fallback.
    let st = strip(700, &[]);
    let c = plan(&st);
    assert!(c.iter().rev().skip(1).all(|c| c.join == Join::Overlap && c.width == 320));
    assert_eq!(c.last().map(|l| l.start + l.width), Some(700));
    // Short lines are a single chunk.
    assert_eq!(plan(&strip(320, &[])), [Chunk { start: 0, width: 320, join: Join::End }]);
}

fn plan(st: &Strip) -> Vec<Chunk> {
    rec::plan(st, 320, 96, 32)
}

#[test]
fn merge_gap_chunks_resolves_spaces() {
    let sp = 9;
    // Chunk 0 [0,288) cut at 256 in gap 250..262; chunk 1 [224,..) cut at
    // 526 in gap 520..532 (letter gap, nobody decodes a space there).
    let chunks = [
        Chunk { start: 0, width: 288, join: Join::Gap { a: 250, b: 262 } },
        Chunk { start: 224, width: 334, join: Join::Gap { a: 520, b: 532 } },
        Chunk { start: 494, width: 100, join: Join::End },
    ];
    let e = vec![
        // Context glyph 3@270 past the cut is ignored; the space at 255 is
        // kept as the single gap space.
        vec![em(1, 100.0), em(2, 240.0), em(sp, 255.0), em(3, 270.0)],
        // Re-reads 2@238 (left of cut: ignored) and the gap space at 258.
        vec![em(2, 238.0), em(sp, 258.0), em(3, 272.0), em(4, 510.0), em(5, 540.0)],
        vec![em(4, 509.0), em(5, 541.0), em(1, 570.0)],
    ];
    let m = merge_chunks(&chunks, &e, 24.0, 7.0, 12.0, &[sp]);
    assert_eq!(m.iter().map(|e| e.class).collect::<Vec<_>>(), [1, 2, sp, 3, 4, 5, 1]);
    assert_eq!(m[2].x, 256.0);
}

fn em(class: u32, x: f32) -> Emit {
    Emit { class, x, p: 0.9 }
}

#[test]
fn merge_keeps_glyph_whose_estimates_straddle_the_cut() {
    // Two chunks: [0,320) and [224,544); both see [248,296] unclipped. The
    // widest gap there is 266..300, so the cut is at 283: glyph 3 comes from
    // the left chunk, glyph 4 from the right one, nothing twice.
    let chunks = ov2();
    let a = vec![em(1, 200.0), em(2, 240.0), em(3, 266.0), em(4, 300.0), em(1, 318.0)];
    let b = vec![em(9, 226.0), em(2, 244.0), em(3, 274.0), em(4, 302.0), em(1, 330.0), em(2, 360.0)];
    let m = merge_chunks(&chunks, &[a, b], 24.0, 7.0, 12.0, &[]);
    let s: Vec<u32> = m.iter().map(|e| e.class).collect();
    assert_eq!(s, [1, 2, 3, 4, 1, 2]);
    // Strictly increasing positions.
    assert!(m.windows(2).all(|w| w[0].x < w[1].x));
}

#[test]
fn merge_drops_duplicate_after_cut() {
    let chunks = ov2();
    // Narrow glyphs: the cut lands mid-way between 5@262 and 6@274 (268);
    // the right chunk's estimate of glyph 5 (268.5) falls past the cut.
    let a = vec![em(1, 100.0), em(5, 262.0), em(6, 274.0)];
    let b = vec![em(5, 268.5), em(6, 276.0), em(7, 300.0)];
    let m = merge_chunks(&chunks, &[a, b], 24.0, 7.0, 12.0, &[]);
    assert_eq!(m.iter().map(|e| e.class).collect::<Vec<_>>(), [1, 5, 6, 7]);
}

#[test]
fn rtl_reverse_keeps_latin_runs() {
    let p = |s: &str| Piece { s: String::from(s), x0: 0.0, x1: 0.0, p: 1.0 };
    // Visual (left-to-right) order as the recognizer reads it.
    let vis = vec![p("ب"), p("ا"), p(" "), p("1"), p("2"), p(" "), p("ك")];
    let s: String = rec::reverse_rtl(vis).into_iter().map(|p| p.s).collect();
    assert_eq!(s, "ك 12 اب");
}

#[test]
fn hull_and_min_area_rect() {
    let pts = [Point::new(0.0, 0.0), Point::new(10.0, 0.0), Point::new(10.0, 4.0), Point::new(0.0, 4.0), Point::new(5.0, 2.0)];
    assert_eq!(convex_hull(&pts).len(), 4);
    let r = min_area_rect(&pts).unwrap();
    assert!((r.half_u - 5.0).abs() < 1e-4 && (r.half_v - 2.0).abs() < 1e-4);
    let q = r.to_quad();
    assert_eq!(q.pts[0], Point::new(0.0, 0.0));
    assert_eq!(q.pts[2], Point::new(10.0, 4.0));
    // A rotated rectangle (30°): the long axis stays the reading direction.
    let (c, s) = (libm::cosf(0.5236), libm::sinf(0.5236));
    let rot: Vec<Point> = pts.iter().map(|p| Point::new(p.x * c - p.y * s + 50.0, p.x * s + p.y * c + 50.0)).collect();
    let r = min_area_rect(&rot).unwrap();
    assert!((r.half_u - 5.0).abs() < 1e-3 && (r.half_v - 2.0).abs() < 1e-3, "{r:?}");
    assert!((r.u.x - c).abs() < 1e-3 && (r.u.y - s).abs() < 1e-3);
}

#[test]
fn reading_order_groups_rows() {
    let q = |x: f32, y: f32| Quad::rect(x, y, 80.0, 20.0);
    // Row 1: two boxes with a slight baseline wobble; row 2 below.
    let v = [q(300.0, 12.0), q(10.0, 10.0), q(10.0, 60.0), q(150.0, 8.0)];
    assert_eq!(order_indices(&v, &|_| false), [1, 3, 0, 2]);
    // Right-to-left rows.
    assert_eq!(order_indices(&v, &|_| true), [0, 3, 1, 2]);
}

#[test]
fn space_gap_heuristic_skips_numbers() {
    let t = parse_dict("1\n2\n.\nA\n");
    let cfg = Config { insert_spaces: true, ..Config::default() };
    // "1.2" with a wide gap after the point: stays a number.
    let e = [em(1, 10.0), em(3, 30.0), em(2, 60.0)];
    let s: String = rec::assemble(&e, &t, 100.0, 48.0, &cfg).into_iter().map(|p| p.s).collect();
    assert_eq!(s, "1.2");
    // "A.A" with a wide gap: sentence break.
    let e = [em(4, 10.0), em(3, 30.0), em(4, 60.0)];
    let s: String = rec::assemble(&e, &t, 100.0, 48.0, &cfg).into_iter().map(|p| p.s).collect();
    assert_eq!(s, "A. A");
}

// --- Model-level checks (need the shipped weights) ---

fn asset(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps/gui/assets/ocr").join(name);
    std::fs::read(p).unwrap()
}

#[test]
fn staged_forward_matches_one_shot() {
    use burn::tensor::{Tensor, TensorData};
    let dict = String::from_utf8(asset("en_dict.txt")).unwrap();
    for (rec_file, dict) in [("en_rec.bpk", dict), ("ar_rec.bpk", String::from_utf8(asset("ar_dict.txt")).unwrap())] {
        let ocr = crate::Ocr::from_vecs(asset("en_det.bpk"), asset(rec_file), &dict).unwrap();
        let x: Vec<f32> = (0..3 * 48 * 96).map(|i| ((i * 37 % 101) as f32 / 50.0) - 1.0).collect();
        let t = || Tensor::<4>::from_data(TensorData::new(x.clone(), [1, 3, 48, 96]), &ocr.dev);
        let one = crate::to_vec(ocr.rec.forward(t()));
        let mut r = ocr.rec.begin(t());
        let mut n = 0;
        let staged = loop {
            n += 1;
            match ocr.rec.step(r) {
                Ok(o) => break crate::to_vec(o),
                Err(s) => r = s,
            }
        };
        assert_eq!(n, ocr.rec.stages());
        assert_eq!(one, staged);
    }
    let ocr = crate::Ocr::from_vecs(asset("en_det.bpk"), asset("en_rec.bpk"), &String::from_utf8(asset("en_dict.txt")).unwrap()).unwrap();
    let x: Vec<f32> = (0..3 * 64 * 96).map(|i| ((i * 13 % 97) as f32 / 48.0) - 1.0).collect();
    let t = || Tensor::<4>::from_data(TensorData::new(x.clone(), [1, 3, 64, 96]), &ocr.dev);
    let one = crate::to_vec(ocr.det.forward(t()));
    let mut r = ocr.det.begin(t());
    let staged = loop {
        match ocr.det.step(r) {
            Ok(o) => break crate::to_vec(o),
            Err(s) => r = s,
        }
    };
    assert_eq!(one, staged);
}

#[test]
fn rejects_bad_inputs() {
    let dict = String::from_utf8(asset("en_dict.txt")).unwrap();
    assert_eq!(crate::Ocr::new(b"nope", b"nope", &dict).err(), Some(crate::Error::BadWeights));
    assert_eq!(crate::Ocr::new(b"", b"", "a\nb\n").err(), Some(crate::Error::UnsupportedDict));
    // Recognizer weights for the wrong architecture.
    let ar = String::from_utf8(asset("ar_dict.txt")).unwrap();
    assert_eq!(crate::Ocr::from_vecs(asset("en_det.bpk"), asset("en_rec.bpk"), &ar).err(), Some(crate::Error::BadWeights));
    // Detector weights where the recognizer's should be.
    assert_eq!(crate::Ocr::from_vecs(asset("en_rec.bpk"), asset("en_rec.bpk"), &dict).err(), Some(crate::Error::BadWeights));
}

/// Per-stage timings (host). `cargo test --lib stage_timings -- --ignored --nocapture`
#[test]
#[ignore]
fn stage_timings() {
    use burn::tensor::{Tensor, TensorData};
    use std::time::Instant;
    let ocr = crate::Ocr::from_vecs(asset("en_det.bpk"), asset("en_rec.bpk"), &String::from_utf8(asset("en_dict.txt")).unwrap()).unwrap();
    for (h, w) in [(960usize, 736usize), (480, 960), (256, 960)] {
        let x: Vec<f32> = (0..3 * h * w).map(|i| ((i * 13 % 97) as f32 / 48.0) - 1.0).collect();
        let mut r = ocr.det.begin(Tensor::<4>::from_data(TensorData::new(x, [1, 3, h, w]), &ocr.dev));
        let mut ts = Vec::new();
        loop {
            let t = Instant::now();
            let o = ocr.det.step(r);
            ts.push(t.elapsed());
            match o { Ok(_) => break, Err(s) => r = s }
        }
        std::eprintln!("det {w}x{h}: {ts:?}");
    }
    for w in [160usize, 320, 480, 640] {
        let x: Vec<f32> = (0..3 * 48 * w).map(|i| ((i * 13 % 97) as f32 / 48.0) - 1.0).collect();
        let mut best = Vec::new();
        for _ in 0..3 {
            let mut r = ocr.rec.begin(Tensor::<4>::from_data(TensorData::new(x.clone(), [1, 3, 48, w]), &ocr.dev));
            let mut ts = Vec::new();
            loop {
                let t = Instant::now();
                let o = ocr.rec.step(r);
                ts.push(t.elapsed());
                match o { Ok(_) => break, Err(s) => r = s }
            }
            best = ts;
        }
        std::eprintln!("rec 48x{w}: {best:?} total {:?}", best.iter().sum::<std::time::Duration>());
    }
}
