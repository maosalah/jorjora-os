//! Host tests for the Paint image editor's pure algorithms (compositing,
//! brush kernels, shapes, flood fill, filters, resampling, undo patches,
//! colour conversion). The modules are compiled verbatim from
//! `apps/gui/paint/src` — they depend on nothing but `alloc`.

extern crate alloc;

#[path = "../../../apps/gui/paint/src/raster.rs"]
mod raster;
#[path = "../../../apps/gui/paint/src/filters.rs"]
mod filters;
#[path = "../../../apps/gui/paint/src/history.rs"]
mod history;
#[path = "../../../apps/gui/paint/src/color.rs"]
mod color;

use history::{History, Patch};
use raster::*;

const W: u32 = 0xFFFF_FFFF;
const K: u32 = 0xFF00_0000;
const RED: u32 = 0xFFFF_0000;

fn img(w: i32, h: i32, v: u32) -> Vec<u32> {
    vec![v; (w * h) as usize]
}

// ── Rects / compositing ──────────────────────────────────────────────────────

#[test]
fn rect_math() {
    let a = IRect::from_corners((5, 7), (2, 3));
    assert_eq!(a, IRect::new(2, 3, 4, 5));
    assert_eq!(a.intersect(IRect::new(4, 4, 10, 10)), IRect::new(4, 4, 2, 4));
    assert!(a.intersect(IRect::new(100, 100, 1, 1)).is_empty());
    assert_eq!(IRect::EMPTY.union(a), a);
    assert_eq!(a.union(IRect::new(0, 0, 1, 1)), IRect::new(0, 0, 6, 8));
    assert_eq!(isqrt(0), 0);
    assert_eq!(isqrt(15), 3);
    assert_eq!(isqrt(16), 4);
    assert_eq!(isqrt(1 << 40), 1 << 20);
}

#[test]
fn over_and_erase() {
    assert_eq!(over(W, RED, 255), RED);
    assert_eq!(over(W, RED, 0), W);
    // Half red over white → pink, opaque.
    let p = over(W, RED, 128);
    assert_eq!(p >> 24, 255);
    assert!(((p >> 8) & 0xFF) > 120 && ((p >> 8) & 0xFF) < 135);
    // Over transparent: keeps the source colour at partial alpha.
    let q = over(0, RED, 128);
    assert_eq!(q & 0xFFFFFF, 0xFF0000);
    assert!((q >> 24) > 120 && (q >> 24) < 136);
    assert_eq!(erase(RED, 255) >> 24, 0);
    assert_eq!(erase(RED, 0), RED);
    assert_eq!(flatten_px(0, 0xFFFFFF), W);
}

// ── Brush ────────────────────────────────────────────────────────────────────

#[test]
fn kernel_shapes() {
    let k = make_kernel(1, 100);
    assert_eq!(k.cov, vec![255]);
    let k = make_kernel(2, 100);
    assert!(k.cov.iter().all(|&c| c == 255), "small hard brushes stay solid");
    let k = make_kernel(21, 100);
    assert_eq!(k.cov[10 * 21 + 10], 255);
    assert_eq!(k.cov[0], 0, "corners are outside the disc");
    let soft = make_kernel(21, 0);
    assert!(soft.cov[10 * 21 + 10] > 200);
    assert!(soft.cov[10 * 21 + 2] < k.cov[10 * 21 + 2], "soft brushes fade toward the rim");
}

#[test]
fn stroke_does_not_build_up_opacity() {
    let (w, h) = (40, 10);
    let snap = img(w, h, W);
    let mut px = snap.clone();
    let mut mask = vec![0u8; (w * h) as usize];
    let k = make_kernel(5, 100);
    let clip = IRect::new(0, 0, w, h);
    // A back-and-forth stroke over the same pixels at 50 % opacity.
    let mut dirty = stamp(&mut mask, w, clip, &k, 5, 5);
    dirty = dirty.union(stamp_line(&mut mask, w, clip, &k, (5, 5), (30, 5), 1));
    dirty = dirty.union(stamp_line(&mut mask, w, clip, &k, (30, 5), (5, 5), 1));
    composite_paint(&mut px, &snap, &mask, w, dirty, K, 128);
    let c = px[(5 * w + 15) as usize];
    let g = (c >> 8) & 0xFF;
    assert!(g > 120 && g < 135, "50% black over white stays ~mid grey, got {g}");
    // Clipping: nothing outside the clip rect changes.
    let mut mask2 = vec![0u8; (w * h) as usize];
    let r = stamp(&mut mask2, w, IRect::new(0, 0, 4, 10), &k, 5, 5);
    assert!(r.x1() <= 4);
}

#[test]
fn line_constraints() {
    assert_eq!(constrain_45((0, 0), (10, 2)), (10, 0));
    assert_eq!(constrain_45((0, 0), (1, 10)), (0, 10));
    assert_eq!(constrain_45((0, 0), (9, 11)), (10, 10));
    assert_eq!(constrain_square((0, 0), (5, -9)), (9, -9));
}

// ── Shapes ───────────────────────────────────────────────────────────────────

fn shape(kind: ShapeKind, outline: bool, filled: bool, width: i32) -> Vec<u32> {
    let (w, h) = (40, 30);
    let snap = img(w, h, W);
    let mut px = snap.clone();
    let st = ShapeStyle { kind, outline, filled, width, stroke: K, fill: RED };
    let (mut a, mut b) = (Vec::new(), Vec::new());
    draw_shape(&mut px, &snap, w, IRect::new(0, 0, w, h), (5, 5), (34, 24), &st, &mut a, &mut b);
    px
}

#[test]
fn rect_outline_and_fill() {
    let w = 40;
    let px = shape(ShapeKind::Rect, true, true, 2);
    assert_eq!(px[(5 * w + 5) as usize], K, "corner is stroked");
    assert_eq!(px[(6 * w + 20) as usize], K, "2 px stroke");
    assert_eq!(px[(15 * w + 20) as usize], RED, "interior filled");
    assert_eq!(px[(4 * w + 20) as usize], W, "outside untouched");
    assert_eq!(px[(25 * w + 20) as usize], W, "below the box untouched");
}

#[test]
fn ellipse_is_symmetric_and_round() {
    let w = 40;
    let px = shape(ShapeKind::Ellipse, false, true, 1);
    assert_eq!(px[(15 * w + 20) as usize] & 0xFFFFFF, 0xFF0000, "centre filled");
    assert_eq!(px[(5 * w + 5) as usize], W, "bounding-box corner stays empty");
    for y in 5..25 {
        for x in 5..20 {
            let l = px[(y * w + x) as usize];
            let r = px[(y * w + (39 - x)) as usize];
            assert_eq!(l, r, "mirror symmetry at ({x},{y})");
        }
    }
}

#[test]
fn rounded_rect_has_round_corners() {
    let w = 40;
    let px = shape(ShapeKind::Round(8), false, true, 1);
    assert_eq!(px[(5 * w + 5) as usize], W, "rounded corner is cut");
    assert_eq!(px[(5 * w + 20) as usize] & 0xFFFFFF, 0xFF0000, "top edge mid is filled");
    // Top-bottom symmetry.
    for x in 5..35 {
        assert_eq!(px[(6 * w + x) as usize], px[(23 * w + x) as usize]);
    }
}

// ── Flood fill ───────────────────────────────────────────────────────────────

#[test]
fn flood_fill_regions_and_tolerance() {
    let (w, h) = (10, 10);
    let mut px = img(w, h, W);
    // A vertical wall at x = 5.
    for y in 0..h {
        px[(y * w + 5) as usize] = K;
    }
    let mut vis = vec![0u8; (w * h) as usize];
    let all = IRect::new(0, 0, w, h);
    let r = flood_fill(&mut px, w, h, all, 1, 1, RED, 0, true, &mut vis);
    assert_eq!(r, IRect::new(0, 0, 5, 10));
    assert_eq!(px[0], RED);
    assert_eq!(px[9], W, "the other side of the wall is untouched");
    assert!(vis.iter().all(|&v| v == 0), "scratch mask is cleared");
    // Tolerance: a near-white pixel joins the fill.
    let mut px = img(w, h, W);
    px[3] = 0xFFF8F8F8;
    flood_fill(&mut px, w, h, all, 0, 0, RED, 10, true, &mut vis);
    assert_eq!(px[3], RED);
    // Non-contiguous: replaces every match in the clip.
    let mut px = img(w, h, W);
    for y in 0..h {
        px[(y * w + 5) as usize] = K;
    }
    flood_fill(&mut px, w, h, IRect::new(0, 0, w, 5), 0, 0, RED, 0, false, &mut vis);
    assert_eq!(px[9], RED);
    assert_eq!(px[(6 * w) as usize], W, "outside the clip");
    // Filling with the same colour is a no-op that terminates.
    let mut px = img(w, h, W);
    assert!(flood_fill(&mut px, w, h, all, 0, 0, W, 0, true, &mut vis).is_empty());
    // With tolerance and a fill colour inside it: still terminates.
    let r = flood_fill(&mut px, w, h, all, 0, 0, 0xFFFEFEFE, 50, true, &mut vis);
    assert_eq!(r, all);
}

// ── Filters ──────────────────────────────────────────────────────────────────

#[test]
fn colour_filters() {
    let mut px = vec![0xFF102030, 0x80FFFFFF];
    let r = IRect::new(0, 0, 2, 1);
    filters::invert(&mut px, 2, r);
    assert_eq!(px, vec![0xFFEFDFCF, 0x80000000]);
    let mut g = vec![0xFFFF0000];
    filters::grayscale(&mut g, 1, IRect::new(0, 0, 1, 1));
    let v = g[0] & 0xFF;
    assert_eq!((g[0] >> 16) & 0xFF, v);
    assert!(v > 70 && v < 80);
    let lut = filters::bc_lut(0, 0);
    assert!(lut.iter().enumerate().all(|(i, &v)| (v as i32 - i as i32).abs() <= 1), "neutral LUT is identity");
    let lut = filters::bc_lut(100, 0);
    assert_eq!(lut[0], 255);
    let lut = filters::bc_lut(0, 100);
    assert!(lut[100] < 100 && lut[160] > 160, "contrast spreads values");
}

#[test]
fn blur_keeps_flat_areas_and_softens_edges() {
    let (w, h) = (20, 20);
    let mut px = img(w, h, W);
    filters::blur(&mut px, w, IRect::new(0, 0, w, h), 4);
    assert!(px.iter().all(|&p| p == W), "a flat image stays flat");
    let mut px = img(w, h, W);
    for y in 0..h {
        for x in 10..w {
            px[(y * w + x) as usize] = K;
        }
    }
    filters::blur(&mut px, w, IRect::new(0, 0, w, h), 3);
    let mid = px[(10 * w + 9) as usize] & 0xFF;
    assert!(mid > 40 && mid < 220, "edge softened, got {mid}");
    assert_eq!(px[(10 * w) as usize], W, "far from the edge unchanged");
}

#[test]
fn sharpen_flat_is_identity() {
    let (w, h) = (6, 6);
    let mut px = img(w, h, 0xFF808080);
    filters::sharpen(&mut px, w, IRect::new(0, 0, w, h));
    assert!(px.iter().all(|&p| p == 0xFF808080));
}

#[test]
fn flips_and_rotations() {
    // 3×2 image:  1 2 3 / 4 5 6
    let src: Vec<u32> = (1..=6).collect();
    let mut f = src.clone();
    filters::flip_h(&mut f, 3, IRect::new(0, 0, 3, 2));
    assert_eq!(f, vec![3, 2, 1, 6, 5, 4]);
    let mut f = src.clone();
    filters::flip_v(&mut f, 3, IRect::new(0, 0, 3, 2));
    assert_eq!(f, vec![4, 5, 6, 1, 2, 3]);
    let mut f = src.clone();
    filters::rotate180(&mut f, 3, IRect::new(0, 0, 3, 2));
    assert_eq!(f, vec![6, 5, 4, 3, 2, 1]);
    // CW: 2×3 →  4 1 / 5 2 / 6 3
    assert_eq!(filters::rotate90_cw(&src, 3, 2), vec![4, 1, 5, 2, 6, 3]);
    // CCW: 3 6 / 2 5 / 1 4
    assert_eq!(filters::rotate90_ccw(&src, 3, 2), vec![3, 6, 2, 5, 1, 4]);
    let back = filters::rotate90_ccw(&filters::rotate90_cw(&src, 3, 2), 2, 3);
    assert_eq!(back, src);
    // Sub-rect flip leaves the rest alone.
    let mut f = src.clone();
    filters::flip_h(&mut f, 3, IRect::new(0, 0, 2, 1));
    assert_eq!(f, vec![2, 1, 3, 4, 5, 6]);
}

#[test]
fn crop_and_canvas_resize() {
    let src: Vec<u32> = (1..=6).collect();
    assert_eq!(filters::crop(&src, 3, IRect::new(1, 0, 2, 2)), vec![2, 3, 5, 6]);
    let c = filters::canvas_resize(&src, 3, 2, 5, 4, 1, 1, 0);
    assert_eq!(c[6], 1);
    assert_eq!(c[0], 0);
    assert_eq!(c[(2 * 5 + 3) as usize], 6);
    let small = filters::canvas_resize(&src, 3, 2, 2, 1, -1, 0, 0);
    assert_eq!(small, vec![2, 3]);
}

#[test]
fn resize_preserves_flat_colour_and_scales() {
    let src = img(16, 8, 0xFF336699);
    for (nw, nh) in [(8, 4), (32, 16), (5, 3), (16, 8)] {
        let out = filters::resize(&src, 16, 8, nw, nh);
        assert_eq!(out.len(), (nw * nh) as usize);
        assert!(out.iter().all(|&p| p == 0xFF336699), "flat colour survives {nw}x{nh}");
    }
    // 2×1 black|white halved → mid grey.
    let out = filters::resize(&[K, W], 2, 1, 1, 1);
    let g = out[0] & 0xFF;
    assert!(g > 120 && g < 135);
    // Transparent pixels do not darken their neighbours (premultiplied).
    let out = filters::resize(&[0, RED], 2, 1, 1, 1);
    assert_eq!(out[0] & 0xFFFFFF, 0xFF0000);
}

// ── Undo patches ─────────────────────────────────────────────────────────────

#[test]
fn history_region_swap_roundtrip() {
    let (mut w, mut h) = (4, 4);
    let mut px = img(w, h, W);
    let mut hist = History::new(1 << 20);
    // Paint a 2×2 block, recording the before-pixels.
    let r = IRect::new(1, 1, 2, 2);
    hist.push(Patch::region(&px, w, r));
    raster::fill_rect(&mut px, w, r, RED);
    let painted = px.clone();
    assert_eq!(hist.undo(&mut px, &mut w, &mut h), Some((r, false)));
    assert!(px.iter().all(|&p| p == W));
    assert_eq!(hist.redo(&mut px, &mut w, &mut h), Some((r, false)));
    assert_eq!(px, painted);
    assert!(hist.redo(&mut px, &mut w, &mut h).is_none());
    // A new edit clears redo.
    hist.undo(&mut px, &mut w, &mut h);
    hist.push(Patch::region(&px, w, IRect::new(0, 0, 1, 1)));
    assert!(!hist.can_redo());
}

#[test]
fn history_whole_image_swap() {
    let (mut w, mut h) = (3, 2);
    let mut px: Vec<u32> = (1..=6).collect();
    let mut hist = History::new(1 << 20);
    let rotated = filters::rotate90_cw(&px, w, h);
    let old = std::mem::replace(&mut px, rotated);
    hist.push(Patch::Whole { w, h, px: old });
    w = 2;
    h = 3;
    let (_, whole) = hist.undo(&mut px, &mut w, &mut h).unwrap();
    assert!(whole);
    assert_eq!((w, h), (3, 2));
    assert_eq!(px, (1..=6).collect::<Vec<u32>>());
    hist.redo(&mut px, &mut w, &mut h);
    assert_eq!((w, h), (2, 3));
}

#[test]
fn history_respects_budget() {
    let (w, _h) = (100, 100);
    let px = img(100, 100, W);
    // Each patch ≈ 40 KB; budget 100 KB keeps two, but never drops the newest.
    let mut hist = History::new(100 * 1024);
    for _ in 0..5 {
        hist.push(Patch::region(&px, w, IRect::new(0, 0, 100, 100)));
    }
    assert!(hist.bytes() <= 100 * 1024);
    assert_eq!(hist.len().0, 2);
    let mut tiny = History::new(10);
    tiny.push(Patch::region(&px, w, IRect::new(0, 0, 100, 100)));
    assert_eq!(tiny.len().0, 1, "the newest step is kept even over budget");
}

// ── Colour ───────────────────────────────────────────────────────────────────

#[test]
fn hsv_roundtrip_and_hex() {
    for &c in &[0xFF0000u32, 0x00FF00, 0x0000FF, 0x123456, 0xFFFFFF, 0x000000, 0x808080, 0xFFD8A8, 0x7048E8] {
        let (h, s, v) = color::rgb_to_hsv(c);
        let back = color::hsv_to_rgb(h, s, v);
        for sh in [0, 8, 16] {
            let d = (((c >> sh) & 0xFF) as i32 - ((back >> sh) & 0xFF) as i32).abs();
            assert!(d <= 3, "{c:06X} → {back:06X}");
        }
    }
    assert_eq!(color::parse_hex("#ff0000"), Some(0xFFFF0000));
    assert_eq!(color::parse_hex("0f0"), Some(0xFF00FF00));
    assert_eq!(color::parse_hex("#11223380"), Some(0x80112233));
    assert_eq!(color::parse_hex("#12"), None);
    assert_eq!(color::parse_hex("#zzzzzz"), None);
    assert_eq!(color::format_hex(0xFF0A0B0C), "#0A0B0C");
    assert_eq!(color::format_hex(0x400A0B0C), "#0A0B0C40");
}
