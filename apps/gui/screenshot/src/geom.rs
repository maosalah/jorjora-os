//! Pure geometry for the Screenshot editor: integer rects, distances, the
//! arrow shape, ellipse outlines and the image ↔ view mapping.
//!
//! Depends on nothing but `alloc` (host-tested in
//! `tests/gui-host/tests/screenshot_model.rs`). The target has no hardware
//! floating point, so everything is integer / fixed point: sub-pixel
//! coordinates are "Q4" (1/16 px), so pixel `x` has its centre at
//! `x * 16 + 8`.

#![allow(dead_code)]

use alloc::vec::Vec;

/// An integer rectangle (`w`/`h` ≤ 0 = empty).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const EMPTY: Rect = Rect { x: 0, y: 0, w: 0, h: 0 };

    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }
    /// The rect spanning two corner points (in any order); the far edge is
    /// exclusive, so equal corners give an empty rect.
    pub fn from_corners(a: (i32, i32), b: (i32, i32)) -> Rect {
        let (x0, x1) = (a.0.min(b.0), a.0.max(b.0));
        let (y0, y1) = (a.1.min(b.1), a.1.max(b.1));
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }
    pub fn from_edges(x0: i32, y0: i32, x1: i32, y1: i32) -> Rect {
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }
    #[inline]
    pub fn x1(&self) -> i32 {
        self.x + self.w
    }
    #[inline]
    pub fn y1(&self) -> i32 {
        self.y + self.h
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }
    #[inline]
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x1() && y < self.y1()
    }
    /// `o` lies completely inside this rect.
    pub fn contains_rect(&self, o: Rect) -> bool {
        o.is_empty() || (o.x >= self.x && o.y >= self.y && o.x1() <= self.x1() && o.y1() <= self.y1())
    }
    pub fn intersect(&self, o: Rect) -> Rect {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = self.x1().min(o.x1());
        let y1 = self.y1().min(o.y1());
        if x1 <= x0 || y1 <= y0 {
            Rect::EMPTY
        } else {
            Rect::from_edges(x0, y0, x1, y1)
        }
    }
    pub fn intersects(&self, o: Rect) -> bool {
        !self.intersect(o).is_empty()
    }
    /// Bounding union (an empty side is ignored).
    pub fn union(&self, o: Rect) -> Rect {
        if self.is_empty() {
            return o;
        }
        if o.is_empty() {
            return *self;
        }
        Rect::from_edges(self.x.min(o.x), self.y.min(o.y), self.x1().max(o.x1()), self.y1().max(o.y1()))
    }
    pub fn inflate(&self, d: i32) -> Rect {
        if self.is_empty() {
            return *self;
        }
        Rect::new(self.x - d, self.y - d, self.w + 2 * d, self.h + 2 * d)
    }
    pub fn offset(&self, dx: i32, dy: i32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }
    pub fn area(&self) -> i64 {
        if self.is_empty() { 0 } else { self.w as i64 * self.h as i64 }
    }
}

/// Integer square root (floor).
pub fn isqrt(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    let mut x = n;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

/// Integer square root of a u128 (floor).
pub fn isqrt128(n: u128) -> u128 {
    if n < 2 {
        return n;
    }
    // Start from a power of two above the root so Newton descends monotonically.
    let bits = 128 - n.leading_zeros();
    let mut x: u128 = 1u128 << ((bits + 1) / 2);
    loop {
        let y = (x + n / x) / 2;
        if y >= x {
            return x;
        }
        x = y;
    }
}

/// Pixel → Q4 (its centre).
#[inline]
pub fn q4(v: i32) -> i64 {
    v as i64 * 16 + 8
}

/// Distance (Q4 units) from point `p` to the segment `a`–`b` (all Q4).
pub fn seg_dist_q4(p: (i64, i64), a: (i64, i64), b: (i64, i64)) -> i64 {
    let (abx, aby) = (b.0 - a.0, b.1 - a.1);
    let ab2 = abx * abx + aby * aby;
    let (cx, cy) = if ab2 == 0 {
        (p.0 - a.0, p.1 - a.1)
    } else {
        let t = ((p.0 - a.0) * abx + (p.1 - a.1) * aby).clamp(0, ab2);
        (p.0 - (a.0 + t * abx / ab2), p.1 - (a.1 + t * aby / ab2))
    };
    isqrt((cx * cx + cy * cy) as u64) as i64
}

/// Distance in whole pixels from pixel `p` to the segment between pixels
/// `a` and `b`.
pub fn seg_dist(p: (i32, i32), a: (i32, i32), b: (i32, i32)) -> i32 {
    (seg_dist_q4((q4(p.0), q4(p.1)), (q4(a.0), q4(a.1)), (q4(b.0), q4(b.1))) / 16) as i32
}

/// Distance in pixels from `p` to the polyline `pts` (a single point is a dot).
pub fn poly_dist(p: (i32, i32), pts: &[(i32, i32)]) -> i32 {
    match pts.len() {
        0 => i32::MAX,
        1 => seg_dist(p, pts[0], pts[0]),
        _ => pts.windows(2).map(|w| seg_dist(p, w[0], w[1])).min().unwrap_or(i32::MAX),
    }
}

/// Distance in pixels from `p` to the outline of rect `r` (0 on the edge,
/// positive inside and outside alike).
pub fn rect_outline_dist(p: (i32, i32), r: Rect) -> i32 {
    let (x0, y0, x1, y1) = (r.x, r.y, r.x1() - 1, r.y1() - 1);
    let c = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)];
    (0..4).map(|i| seg_dist(p, c[i], c[(i + 1) % 4])).min().unwrap_or(i32::MAX)
}

/// Approximate distance in pixels from `p` to the outline of the ellipse
/// inscribed in `r` (first-order: |F| / |∇F|).
pub fn ellipse_outline_dist(p: (i32, i32), r: Rect) -> i32 {
    if r.is_empty() {
        return i32::MAX;
    }
    // Doubled coordinates keep the half-pixel centre exact.
    let rx = (r.w - 1).max(1) as i128;
    let ry = (r.h - 1).max(1) as i128;
    let dx = (2 * p.0 as i128 + 1) - (2 * r.x as i128 + r.w as i128);
    let dy = (2 * p.1 as i128 + 1) - (2 * r.y as i128 + r.h as i128);
    let (rx2, ry2) = (rx * rx, ry * ry);
    let f = dx * dx * ry2 + dy * dy * rx2 - rx2 * ry2;
    let gx = dx * ry2;
    let gy = dy * rx2;
    let g = isqrt128((gx * gx + gy * gy) as u128) as i128;
    if g == 0 {
        // At the centre: as far as the nearer side.
        return (rx.min(ry) / 2) as i32;
    }
    // F / (2 g) in doubled units → ÷ 2 again for pixels.
    (f.abs() / (4 * g)) as i32
}

// ── Fixed-point trig (cos/sin of 2π/n via Taylor series, Q30) ───────────────

const Q30: i64 = 1 << 30;

/// (cos, sin) of `2π / n` in Q30 (n ≥ 8).
fn unit_step(n: i64) -> (i64, i64) {
    // 2π in Q30.
    let t = 6_746_518_852i64 / n;
    let t2 = t * t / Q30;
    let t3 = t2 * t / Q30;
    let t4 = t2 * t2 / Q30;
    let t5 = t4 * t / Q30;
    let t6 = t4 * t2 / Q30;
    let c = Q30 - t2 / 2 + t4 / 24 - t6 / 720;
    let s = t - t3 / 6 + t5 / 120;
    (c, s)
}

/// `n` points (Q4) around the ellipse with centre `(cx, cy)` and radii
/// `(rx, ry)` (all Q4), starting at angle 0 (east) and turning clockwise on
/// screen (y grows downwards).
pub fn ellipse_points(cx: i64, cy: i64, rx: i64, ry: i64, n: usize) -> Vec<(i64, i64)> {
    let n = n.max(8);
    let (c, s) = unit_step(n as i64);
    let (mut x, mut y) = (Q30, 0i64);
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push((cx + rx * x / Q30, cy + ry * y / Q30));
        let nx = (x * c - y * s) / Q30;
        let ny = (x * s + y * c) / Q30;
        x = nx;
        y = ny;
    }
    out
}

/// A sensible outline segment count for an ellipse of radii (Q4).
pub fn ellipse_segments(rx: i64, ry: i64) -> usize {
    let r = (rx.abs().max(ry.abs()) / 16) as usize;
    (r / 2).clamp(24, 160)
}

// ── Arrow ───────────────────────────────────────────────────────────────────

/// The pieces of an arrow (all Q4): the shaft runs `a` → `shaft_end`, the
/// filled head is the triangle `tip`, `left`, `right`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ArrowGeom {
    pub shaft_end: (i64, i64),
    pub tip: (i64, i64),
    pub left: (i64, i64),
    pub right: (i64, i64),
}

/// Arrow-head length (Q4) for a stroke width `t` (Q4), before clamping to
/// the arrow's length.
pub fn head_len(t: i64) -> i64 {
    3 * t.max(16) + 6 * 16
}

/// Half the arrow-head's base width for head length `l` and stroke `t` (Q4).
pub fn head_half_width(l: i64, t: i64) -> i64 {
    l / 2 + t.max(16) / 4
}

/// Arrow from `a` to `b` (Q4) with stroke width `t` (Q4). A zero-length
/// arrow degenerates to a point (no division by zero).
pub fn arrow_geom(a: (i64, i64), b: (i64, i64), t: i64) -> ArrowGeom {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = isqrt((dx * dx + dy * dy) as u64) as i64;
    if len == 0 {
        return ArrowGeom { shaft_end: b, tip: b, left: b, right: b };
    }
    let l = head_len(t).min(len * 2 / 3).max(1);
    let hw = head_half_width(l, t);
    let base = (b.0 - dx * l / len, b.1 - dy * l / len);
    let left = (base.0 + dy * hw / len, base.1 - dx * hw / len);
    let right = (base.0 - dy * hw / len, base.1 + dx * hw / len);
    // The shaft stops inside the head so its round cap never pokes out of the tip.
    let back = l * 3 / 4;
    let shaft_end = (b.0 - dx * back / len, b.1 - dy * back / len);
    ArrowGeom { shaft_end, tip: b, left, right }
}

/// Point-in-triangle (Q4, either winding; edges count as inside).
pub fn in_triangle(p: (i64, i64), a: (i64, i64), b: (i64, i64), c: (i64, i64)) -> bool {
    let cross = |o: (i64, i64), u: (i64, i64), v: (i64, i64)| (u.0 - o.0) * (v.1 - o.1) - (u.1 - o.1) * (v.0 - o.0);
    let d1 = cross(a, b, p);
    let d2 = cross(b, c, p);
    let d3 = cross(c, a, p);
    let neg = d1 < 0 || d2 < 0 || d3 < 0;
    let pos = d1 > 0 || d2 > 0 || d3 > 0;
    !(neg && pos)
}

// ── View mapping ────────────────────────────────────────────────────────────

/// The displayed size of an `iw`×`ih` image fitted into `vw`×`vh` (keeps the
/// aspect ratio, never enlarges, at least 1×1).
pub fn fit_size(iw: i32, ih: i32, vw: i32, vh: i32) -> (i32, i32) {
    let (iw, ih) = (iw.max(1) as i64, ih.max(1) as i64);
    let (vw, vh) = (vw.max(1) as i64, vh.max(1) as i64);
    if iw <= vw && ih <= vh {
        return (iw as i32, ih as i32);
    }
    if iw * vh >= ih * vw {
        (vw as i32, ((ih * vw) / iw).max(1) as i32)
    } else {
        (((iw * vh) / ih).max(1) as i32, vh as i32)
    }
}

/// Where the image sits in the view: device `(ox, oy)` of image pixel (0, 0)
/// and the displayed size `dw`×`dh` of the `iw`×`ih` image. One scale
/// (`dw / iw`) serves both axes. The mapping is never mirrored.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Map {
    pub ox: i32,
    pub oy: i32,
    pub dw: i32,
    pub dh: i32,
    pub iw: i32,
    pub ih: i32,
}

impl Map {
    pub fn identity(w: i32, h: i32) -> Map {
        Map { ox: 0, oy: 0, dw: w.max(1), dh: h.max(1), iw: w.max(1), ih: h.max(1) }
    }
    /// 1 image px = 1 device px.
    pub fn is_unit(&self) -> bool {
        self.dw == self.iw && self.dh == self.ih
    }
    /// Device point → image pixel (floor; may lie outside the image).
    pub fn to_image(&self, dx: i32, dy: i32) -> (i32, i32) {
        let x = ((dx - self.ox) as i64 * self.iw as i64).div_euclid(self.dw as i64);
        let y = ((dy - self.oy) as i64 * self.iw as i64).div_euclid(self.dw as i64);
        (x as i32, y as i32)
    }
    /// Image Q4 coordinate → device Q4.
    #[inline]
    pub fn x_q4(&self, v: i64) -> i64 {
        self.ox as i64 * 16 + v * self.dw as i64 / self.iw as i64
    }
    #[inline]
    pub fn y_q4(&self, v: i64) -> i64 {
        self.oy as i64 * 16 + v * self.dw as i64 / self.iw as i64
    }
    /// An image length → device length (same unit, any Q).
    #[inline]
    pub fn len(&self, v: i64) -> i64 {
        v * self.dw as i64 / self.iw as i64
    }
    /// A device length → image length (rounded up, ≥ 1).
    pub fn img_len(&self, v: i32) -> i32 {
        ((v as i64 * self.iw as i64 + self.dw as i64 - 1) / self.dw as i64).max(1) as i32
    }
    /// The display-space (0-based, unclipped) columns/rows covering image rect `r`.
    pub fn disp_rect(&self, r: Rect) -> Rect {
        if r.is_empty() {
            return Rect::EMPTY;
        }
        let (iw, dw) = (self.iw as i64, self.dw as i64);
        let x0 = (r.x as i64 * dw).div_euclid(iw);
        let y0 = (r.y as i64 * dw).div_euclid(iw);
        let x1 = (r.x1() as i64 * dw + iw - 1).div_euclid(iw);
        let y1 = (r.y1() as i64 * dw + iw - 1).div_euclid(iw);
        Rect::from_edges(x0 as i32, y0 as i32, x1 as i32, y1 as i32)
    }
    /// Device rect covering image rect `r`.
    pub fn dev_rect(&self, r: Rect) -> Rect {
        self.disp_rect(r).offset(self.ox, self.oy)
    }
    /// Device rect of the whole image.
    pub fn image_dev(&self) -> Rect {
        Rect::new(self.ox, self.oy, self.dw, self.dh)
    }
}

/// Place an `iw`×`ih` image in the device view `v`: fitted (with `margin`)
/// and centred, or at 100 % (`unit`), centred on an axis it fits and else
/// scrolled by `pan` (clamped; the clamped pan is returned too).
pub fn place(v: Rect, iw: i32, ih: i32, unit: bool, margin: i32, pan: (i32, i32)) -> (Map, (i32, i32)) {
    let (dw, dh) = if unit { (iw.max(1), ih.max(1)) } else { fit_size(iw, ih, v.w - 2 * margin, v.h - 2 * margin) };
    let mut p = pan;
    let ox = if dw <= v.w {
        p.0 = 0;
        v.x + (v.w - dw) / 2
    } else {
        p.0 = p.0.clamp(0, dw - v.w);
        v.x - p.0
    };
    let oy = if dh <= v.h {
        p.1 = 0;
        v.y + (v.h - dh) / 2
    } else {
        p.1 = p.1.clamp(0, dh - v.h);
        v.y - p.1
    };
    (Map { ox, oy, dw, dh, iw: iw.max(1), ih: ih.max(1) }, p)
}
