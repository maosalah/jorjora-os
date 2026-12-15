//! Host tests for the Screenshot editor's pure modules (geometry, the
//! annotation model + undo, and the rasterizer), compiled verbatim from
//! `apps/gui/screenshot/src` — they depend on nothing but `alloc`.

extern crate alloc;

#[path = "../../../apps/gui/screenshot/src/geom.rs"]
mod geom;
#[path = "../../../apps/gui/screenshot/src/model.rs"]
mod model;
#[path = "../../../apps/gui/screenshot/src/raster.rs"]
mod raster;

use geom::{arrow_geom, Map, Rect};
use model::{Annot, Doc, History, Shape, Tool};

const RED: u32 = 0xFF3B30;

fn q(x: i32, y: i32) -> (i64, i64) {
    (geom::q4(x), geom::q4(y))
}

/// Signed distance (Q4²-scaled cross product / len) of `p` from line a→b.
fn side(a: (i64, i64), b: (i64, i64), p: (i64, i64)) -> i64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = geom::isqrt((dx * dx + dy * dy) as u64) as i64;
    ((p.0 - a.0) * dy - (p.1 - a.1) * dx) / len.max(1)
}

// ── Geometry ────────────────────────────────────────────────────────────────

#[test]
fn rect_math() {
    let r = Rect::from_corners((10, 8), (2, 3));
    assert_eq!(r, Rect::new(2, 3, 8, 5));
    assert!(Rect::from_corners((4, 4), (4, 4)).is_empty());
    assert_eq!(r.intersect(Rect::new(5, 0, 100, 4)), Rect::new(5, 3, 5, 1));
    assert!(r.intersect(Rect::new(50, 50, 2, 2)).is_empty());
    assert_eq!(Rect::EMPTY.union(r), r);
    assert_eq!(r.union(Rect::new(0, 0, 1, 1)), Rect::new(0, 0, 10, 8));
    assert_eq!(r.inflate(2), Rect::new(0, 1, 12, 9));
    assert!(r.contains_rect(Rect::new(3, 4, 2, 2)));
    assert!(!r.contains_rect(Rect::new(3, 4, 20, 2)));
    assert_eq!(geom::isqrt(0), 0);
    assert_eq!(geom::isqrt(99), 9);
    assert_eq!(geom::isqrt(1 << 40), 1 << 20);
    assert_eq!(geom::isqrt128(1u128 << 100), 1u128 << 50);
    assert_eq!(geom::isqrt128(80), 8);
}

#[test]
fn segment_distance() {
    assert_eq!(geom::seg_dist((5, 5), (0, 0), (10, 0)), 5);
    assert_eq!(geom::seg_dist((-3, 4), (0, 0), (10, 0)), 5); // past the end: to the endpoint
    assert_eq!(geom::seg_dist((4, 0), (0, 0), (10, 0)), 0);
    assert_eq!(geom::seg_dist((3, 4), (0, 0), (0, 0)), 5); // degenerate segment
    assert_eq!(geom::poly_dist((10, 7), &[(0, 0), (10, 0), (10, 20)]), 0);
    assert_eq!(geom::poly_dist((15, 7), &[(0, 0), (10, 0), (10, 20)]), 5);
}

#[test]
fn arrow_head_is_symmetric_about_the_shaft() {
    for &(a, b) in &[((0, 0), (100, 0)), ((10, 10), (90, 70)), ((50, 80), (5, 3)), ((0, 0), (0, -60))] {
        let (qa, qb) = (q(a.0, a.1), q(b.0, b.1));
        let g = arrow_geom(qa, qb, 4 * 16);
        assert_eq!(g.tip, qb);
        let dl = side(qa, qb, g.left);
        let dr = side(qa, qb, g.right);
        assert!(dl.signum() == -dr.signum() && dl != 0, "head points on opposite sides: {dl} {dr}");
        assert!((dl.abs() - dr.abs()).abs() <= 2, "symmetric: {dl} vs {dr}");
        // The shaft end lies on the shaft, between the start and the tip.
        assert!(side(qa, qb, g.shaft_end).abs() <= 2);
        let along = |p: (i64, i64)| (p.0 - qa.0) * (qb.0 - qa.0) + (p.1 - qa.1) * (qb.1 - qa.1);
        assert!(along(g.shaft_end) > 0 && along(g.shaft_end) < along(qb));
        // The head's base sits behind the shaft end (it hides the round cap).
        let base = ((g.left.0 + g.right.0) / 2, (g.left.1 + g.right.1) / 2);
        assert!(along(base) < along(g.shaft_end));
    }
}

#[test]
fn arrow_head_scales_with_thickness() {
    let (a, b) = (q(0, 0), q(400, 0));
    let len = |t: i64| {
        let g = arrow_geom(a, b, t * 16);
        let base = ((g.left.0 + g.right.0) / 2, (g.left.1 + g.right.1) / 2);
        (g.tip.0 - base.0, (g.left.1 - g.right.1).abs())
    };
    let (l2, w2) = len(2);
    let (l4, w4) = len(4);
    let (l8, w8) = len(8);
    assert!(l2 < l4 && l4 < l8, "head length grows: {l2} {l4} {l8}");
    assert!(w2 < w4 && w4 < w8, "head width grows: {w2} {w4} {w8}");
    // Wider than the shaft.
    assert!(w8 > 8 * 16);
    // A short arrow's head never exceeds the arrow.
    let g = arrow_geom(q(0, 0), q(6, 0), 8 * 16);
    assert!(g.tip.0 - (g.left.0 + g.right.0) / 2 <= 6 * 16);
}

#[test]
fn zero_length_arrow_is_safe() {
    let g = arrow_geom(q(5, 5), q(5, 5), 64);
    assert_eq!(g.tip, q(5, 5));
    assert_eq!(g.left, g.tip);
    assert_eq!(g.right, g.tip);
    let a = Annot::new(Shape::Arrow { a: (5, 5), b: (5, 5) }, RED, 4);
    assert!(a.degenerate());
    assert!(a.hit(5, 5, 2));
    assert!(!a.bbox().is_empty());
}

#[test]
fn ellipse_points_lie_on_the_ellipse() {
    let (cx, cy, rx, ry) = (100 * 16, 50 * 16, 40 * 16, 20 * 16);
    let pts = geom::ellipse_points(cx, cy, rx, ry, 64);
    assert_eq!(pts.len(), 64);
    assert!((pts[0].0 - (cx + rx)).abs() <= 2 && (pts[0].1 - cy).abs() <= 2);
    assert!((pts[16].1 - (cy + ry)).abs() <= 4, "a quarter turn is south (y down)");
    for &(x, y) in &pts {
        // (dx/rx)² + (dy/ry)² ≈ 1 (Q12).
        let v = (x - cx) * (x - cx) * 4096 / (rx * rx) + (y - cy) * (y - cy) * 4096 / (ry * ry);
        assert!((v - 4096).abs() < 60, "{v}");
    }
}

#[test]
fn fit_and_mapping() {
    assert_eq!(geom::fit_size(1920, 1080, 960, 1000), (960, 540));
    assert_eq!(geom::fit_size(1000, 2000, 800, 500), (250, 500));
    assert_eq!(geom::fit_size(100, 50, 800, 600), (100, 50)); // never enlarged
    let v = Rect::new(0, 48, 1000, 600);
    let (m, pan) = geom::place(v, 2000, 1000, false, 0, (0, 0));
    assert_eq!((m.dw, m.dh), (1000, 500));
    assert_eq!((m.ox, m.oy), (0, 48 + 50));
    assert_eq!(pan, (0, 0));
    // Device ↔ image round trip.
    assert_eq!(m.to_image(0, 98), (0, 0));
    assert_eq!(m.to_image(500, 348), (1000, 500));
    assert_eq!(m.dev_rect(Rect::new(0, 0, 2000, 1000)), Rect::new(0, 98, 1000, 500));
    assert_eq!(m.img_len(6), 12);
    // 100 %: pan clamps to the image.
    let (m, pan) = geom::place(v, 2000, 1000, true, 0, (5000, -20));
    assert!(m.is_unit());
    assert_eq!(pan, (1000, 0));
    assert_eq!(m.ox, -1000);
    assert_eq!(m.to_image(0, 48), (1000, 0));
    // Not mirrored: x grows to the right whatever the locale.
    let id = Map::identity(10, 10);
    assert_eq!(id.to_image(3, 4), (3, 4));
}

// ── Model ───────────────────────────────────────────────────────────────────

#[test]
fn tool_shortcuts_round_trip() {
    for t in model::TOOLS {
        assert_eq!(Tool::from_key(t.key()), Some(t));
        assert_eq!(Tool::from_key(t.key().to_ascii_uppercase()), Some(t));
    }
    assert_eq!(Tool::from_key('z'), None);
}

#[test]
fn line_and_arrow_hit_tolerance() {
    let l = Annot::new(Shape::Line { a: (10, 10), b: (110, 10) }, RED, 4);
    assert!(l.hit(60, 10, 3));
    assert!(l.hit(60, 15, 3)); // half width 2 + tolerance 3
    assert!(!l.hit(60, 16, 3));
    assert!(!l.hit(120, 10, 3));
    let a = Annot::new(Shape::Arrow { a: (10, 50), b: (110, 50) }, RED, 2);
    assert!(a.hit(50, 52, 2));
    assert!(!a.hit(50, 60, 2));
    // The head is wider than the shaft: hit inside it.
    assert!(a.hit(100, 54, 0));
    assert!(!a.hit(100, 57, 0));
}

#[test]
fn rect_outline_vs_interior() {
    let r = Annot::new(Shape::Rect(Rect::new(10, 10, 100, 60)), RED, 4);
    assert!(r.hit(10, 40, 2)); // left edge
    assert!(r.hit(60, 69, 2)); // bottom edge
    assert!(r.hit(60, 6, 3)); // just outside the top
    assert!(!r.hit(60, 40, 3)); // interior is not a hit
    assert!(!r.hit(200, 40, 3));
    // Pixelate regions are hit anywhere inside.
    let b = Annot::new(Shape::Blur(Rect::new(10, 10, 100, 60)), RED, 4);
    assert!(b.hit(60, 40, 0));
    assert!(!b.hit(200, 40, 3));
}

#[test]
fn ellipse_hit() {
    let e = Annot::new(Shape::Ellipse(Rect::new(0, 0, 201, 101)), RED, 2);
    assert!(e.hit(200, 50, 2)); // east
    assert!(e.hit(100, 0, 2)); // north
    assert!(e.hit(0, 50, 2)); // west
    assert!(!e.hit(100, 50, 3)); // centre
    assert!(!e.hit(150, 50, 3)); // inside
    assert!(!e.hit(200, 0, 3)); // the bounding corner is outside the ellipse
    // A point on the curve away from the axes: x = 100 + 100·cos45°, y = 50 + 50·sin45°.
    assert!(e.hit(171, 85, 3));
}

#[test]
fn text_and_step_hit() {
    let t = Annot::new(Shape::Text { x: 20, y: 30, w: 80, h: 24, text: "Hello".into(), px: 18 }, RED, 4);
    assert!(t.hit(25, 35, 0));
    assert!(t.hit(99, 53, 0));
    assert!(!t.hit(101, 35, 0));
    assert!(t.hit(101, 35, 2));
    assert_eq!(t.bbox(), Rect::new(20, 30, 80, 24));
    let s = Annot::new(Shape::Step { x: 50, y: 50, n: 1 }, RED, 4);
    let r = model::step_radius(4);
    assert!(s.hit(50 + r, 50, 0));
    assert!(!s.hit(50 + r + 3, 50, 1));
}

#[test]
fn topmost_annotation_wins() {
    let mut d = Doc::new(200, 200);
    d.annots.push(Annot::new(Shape::Blur(Rect::new(0, 0, 100, 100)), RED, 2));
    d.annots.push(Annot::new(Shape::Line { a: (0, 50), b: (100, 50) }, RED, 2));
    d.annots.push(Annot::new(Shape::Step { x: 150, y: 150, n: 1 }, RED, 2));
    assert_eq!(d.hit_top(50, 50, 2, None), Some(1));
    assert_eq!(d.hit_top(50, 20, 2, None), Some(0));
    assert_eq!(d.hit_top(50, 50, 2, Some(1)), Some(0));
    assert_eq!(d.hit_top(150, 150, 2, None), Some(2));
    assert_eq!(d.hit_top(180, 20, 2, None), None);
}

#[test]
fn move_offsets_every_shape() {
    let shapes = vec![
        Shape::Arrow { a: (1, 2), b: (3, 4) },
        Shape::Line { a: (1, 2), b: (3, 4) },
        Shape::Rect(Rect::new(1, 2, 3, 4)),
        Shape::Ellipse(Rect::new(1, 2, 3, 4)),
        Shape::Pen(vec![(1, 2), (3, 4)]),
        Shape::Highlight(vec![(1, 2), (3, 4)]),
        Shape::Text { x: 1, y: 2, w: 3, h: 4, text: "t".into(), px: 16 },
        Shape::Step { x: 1, y: 2, n: 3 },
        Shape::Blur(Rect::new(1, 2, 3, 4)),
    ];
    for s in shapes {
        let mut a = Annot::new(s, RED, 4);
        let bb = a.bbox();
        a.offset(10, -5);
        assert_eq!(a.bbox(), bb.offset(10, -5), "{:?}", a.shape);
        a.offset(-10, 5);
        assert_eq!(a.bbox(), bb);
    }
}

#[test]
fn step_numbers_increment() {
    let mut d = Doc::new(100, 100);
    assert_eq!(d.next_step(), 1);
    d.annots.push(Annot::new(Shape::Step { x: 1, y: 1, n: 1 }, RED, 2));
    d.annots.push(Annot::new(Shape::Step { x: 5, y: 1, n: 2 }, RED, 2));
    assert_eq!(d.next_step(), 3);
    d.annots.remove(0);
    assert_eq!(d.next_step(), 3);
}

#[test]
fn crop_offsets_annotations() {
    let mut d = Doc::new(400, 300);
    d.annots.push(Annot::new(Shape::Line { a: (100, 100), b: (200, 150) }, RED, 2));
    assert!(d.apply_crop(Rect::new(50, 40, 200, 150)));
    assert_eq!(d.crop, Rect::new(50, 40, 200, 150));
    assert_eq!(d.size(), (200, 150));
    assert_eq!(d.annots[0].shape, Shape::Line { a: (50, 60), b: (150, 110) });
    // A second crop composes with the first (base coordinates add up).
    assert!(d.apply_crop(Rect::new(10, 10, 100, 100)));
    assert_eq!(d.crop, Rect::new(60, 50, 100, 100));
    assert_eq!(d.annots[0].shape, Shape::Line { a: (40, 50), b: (140, 100) });
    // Clamped to the image; empty / whole-image crops change nothing.
    assert!(d.apply_crop(Rect::new(50, 50, 500, 500)));
    assert_eq!(d.size(), (50, 50));
    assert!(!d.apply_crop(Rect::new(0, 0, 0, 10)));
    assert!(!d.apply_crop(Rect::new(0, 0, 50, 50)));
}

#[test]
fn undo_redo_restores_annotations_and_crop() {
    let mut d = Doc::new(400, 300);
    let mut h = History::new(10);
    assert!(!h.can_undo());
    // Add a line.
    h.push(d.snapshot());
    d.annots.push(Annot::new(Shape::Line { a: (0, 0), b: (10, 10) }, RED, 2));
    // Crop.
    h.push(d.snapshot());
    assert!(d.apply_crop(Rect::new(5, 5, 100, 100)));
    let cropped = d.snapshot();
    // Undo the crop.
    let s = h.undo(d.snapshot()).unwrap();
    d.restore(s);
    assert_eq!(d.crop, Rect::new(0, 0, 400, 300));
    assert_eq!(d.annots[0].shape, Shape::Line { a: (0, 0), b: (10, 10) });
    // Undo the line.
    let s = h.undo(d.snapshot()).unwrap();
    d.restore(s);
    assert!(d.annots.is_empty());
    assert!(h.undo(d.snapshot()).is_none());
    // Redo both.
    let s = h.redo(d.snapshot()).unwrap();
    d.restore(s);
    assert_eq!(d.annots.len(), 1);
    let s = h.redo(d.snapshot()).unwrap();
    d.restore(s);
    assert_eq!(d.snapshot(), cropped);
    assert!(!h.can_redo());
    // A new edit drops the redo branch.
    let s = h.undo(d.snapshot()).unwrap();
    d.restore(s);
    assert!(h.can_redo());
    h.push(d.snapshot());
    d.annots.clear();
    assert!(!h.can_redo());
}

#[test]
fn history_is_bounded() {
    let mut h = History::new(3);
    let d = Doc::new(10, 10);
    for _ in 0..10 {
        h.push(d.snapshot());
    }
    let mut n = 0;
    while h.undo(d.snapshot()).is_some() {
        n += 1;
    }
    assert_eq!(n, 3);
}

#[test]
fn degenerate_shapes() {
    assert!(Annot::new(Shape::Rect(Rect::new(5, 5, 1, 30)), RED, 2).degenerate());
    assert!(!Annot::new(Shape::Rect(Rect::new(5, 5, 4, 30)), RED, 2).degenerate());
    assert!(Annot::new(Shape::Line { a: (5, 5), b: (6, 6) }, RED, 2).degenerate());
    assert!(!Annot::new(Shape::Pen(vec![(1, 1)]), RED, 2).degenerate());
    let mut pts = vec![];
    assert!(model::push_point(&mut pts, (1, 1)));
    assert!(!model::push_point(&mut pts, (1, 1)));
    assert!(model::push_point(&mut pts, (2, 1)));
    assert_eq!(model::points_bbox(&pts), Rect::new(1, 1, 2, 1));
}

// ── Raster ──────────────────────────────────────────────────────────────────

const WHITE: u32 = 0xFFFF_FFFF;

#[test]
fn stroke_covers_the_segment_and_respects_the_clip() {
    let (w, h) = (40, 20);
    let mut px = vec![WHITE; (w * h) as usize];
    let mut mask = Vec::new();
    {
        let mut t = raster::Target::new(&mut px, w, h, 0, 0, Rect::new(0, 0, 20, 20));
        raster::stroke_seg(&mut t, q(2, 10), q(37, 10), 4 * 16, 0xFF0000, &mut mask);
    }
    assert_eq!(px[(10 * w + 10) as usize], 0xFFFF_0000);
    assert_eq!(px[(2 * w + 10) as usize], WHITE); // far from the line
    assert_eq!(px[(10 * w + 30) as usize], WHITE); // clipped away
    // Anti-aliased edge: partially covered pixels exist.
    let edge = px[(12 * w + 10) as usize];
    assert!(edge != WHITE && edge != 0xFFFF_0000, "{edge:08x}");
}

#[test]
fn highlighter_does_not_double_up_where_segments_overlap() {
    let (w, h) = (30, 30);
    let mut px = vec![WHITE; (w * h) as usize];
    let mut mask = Vec::new();
    {
        let mut t = raster::Target::new(&mut px, w, h, 0, 0, Rect::new(0, 0, w, h));
        let pts = [q(5, 15), q(25, 15), q(5, 15)];
        raster::stroke_poly(&mut t, &pts, false, 6 * 16, 0xFFCC00, raster::Mode::Multiply(170), &mut mask);
    }
    let mut px2 = vec![WHITE; (w * h) as usize];
    {
        let mut t = raster::Target::new(&mut px2, w, h, 0, 0, Rect::new(0, 0, w, h));
        raster::stroke_poly(&mut t, &[q(5, 15), q(25, 15)], false, 6 * 16, 0xFFCC00, raster::Mode::Multiply(170), &mut mask);
    }
    assert_eq!(px, px2);
    let c = px[(15 * w + 15) as usize];
    // Yellow-ish, translucent (blue reduced but not gone).
    assert_eq!(c >> 16 & 0xFF, 0xFF);
    assert!((c & 0xFF) > 40 && (c & 0xFF) < 200, "{c:08x}");
}

#[test]
fn triangle_and_disc() {
    let (w, h) = (40, 40);
    let mut px = vec![WHITE; (w * h) as usize];
    {
        let mut t = raster::Target::new(&mut px, w, h, 0, 0, Rect::new(0, 0, w, h));
        let g = arrow_geom(q(2, 20), q(38, 20), 4 * 16);
        raster::fill_tri(&mut t, g.tip, g.left, g.right, 0x0000FF);
        raster::fill_disc(&mut t, 8 * 16, 8 * 16, 5 * 16, 0x00FF00);
    }
    assert_eq!(px[(20 * w + 35) as usize], 0xFF00_00FF); // inside the head
    assert_eq!(px[(8 * w + 8) as usize], 0xFF00_FF00); // disc centre
    assert_eq!(px[(8 * w + 15) as usize], WHITE);
}

#[test]
fn pixelate_averages_blocks() {
    let (w, h) = (20, 10);
    let mut px: Vec<u32> = (0..w * h).map(|i| if (i % w) < 10 { 0xFF00_0000 } else { WHITE }).collect();
    {
        let mut t = raster::Target::new(&mut px, w, h, 0, 0, Rect::new(0, 0, w, h));
        raster::pixelate(&mut t, Rect::new(5, 0, 10, 10), 10);
    }
    // One 10×10 block straddling black / white → mid grey.
    let g = px[(3 * w + 7) as usize];
    assert_eq!(g, px[(9 * w + 14) as usize]);
    assert!(((g >> 8) & 0xFF) > 120 && ((g >> 8) & 0xFF) < 135, "{g:08x}");
    // Outside the region untouched.
    assert_eq!(px[0], 0xFF00_0000);
    assert_eq!(px[(w - 1) as usize], WHITE);
    let (c, r, cells) = raster::mosaic(&px, w, h, Rect::new(0, 0, 20, 10), 10);
    assert_eq!((c, r, cells.len()), (2, 1, 2));
}

#[test]
fn downscale_box_average() {
    // 4×2 image: left half black, right half white → 2×1.
    let src = vec![0xFF00_0000, 0xFF00_0000, WHITE, WHITE, 0xFF00_0000, 0xFF00_0000, WHITE, WHITE];
    let mut dst = vec![0u32; 2];
    let mut acc = Vec::new();
    raster::downscale(&src, 4, 2, &mut dst, 2, 1, Rect::new(0, 0, 2, 1), &mut acc);
    assert_eq!(dst, vec![0xFF00_0000, WHITE]);
    // Partial update only touches the requested columns.
    let mut dst = vec![0x1234u32; 2];
    raster::downscale(&src, 4, 2, &mut dst, 2, 1, Rect::new(1, 0, 1, 1), &mut acc);
    assert_eq!(dst, vec![0x1234, WHITE]);
    // Non-integer ratio: every destination pixel gets a value.
    let src: Vec<u32> = vec![0xFF80_8080; 7 * 5];
    let mut dst = vec![0u32; 3 * 2];
    raster::downscale(&src, 7, 5, &mut dst, 3, 2, Rect::new(0, 0, 3, 2), &mut acc);
    assert!(dst.iter().all(|&p| p == 0xFF80_8080));
}
