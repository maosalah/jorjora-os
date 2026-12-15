//! Small 2-D geometry: points, quadrilaterals, convex hull and the
//! minimum-area enclosing rectangle (rotating calipers).

use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub const fn new(x: f32, y: f32) -> Self {
        Point { x, y }
    }
    #[inline]
    pub fn lerp(self, o: Point, t: f32) -> Point {
        Point::new(self.x + (o.x - self.x) * t, self.y + (o.y - self.y) * t)
    }
    #[inline]
    pub fn dist(self, o: Point) -> f32 {
        libm::sqrtf((self.x - o.x) * (self.x - o.x) + (self.y - o.y) * (self.y - o.y))
    }
}

/// A text quadrilateral in image pixels: `pts` = top-left, top-right,
/// bottom-right, bottom-left *in reading orientation* (for an upright line,
/// the visual corners). `score` is the detector's mean probability.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Quad {
    pub pts: [Point; 4],
    pub score: f32,
}

impl Quad {
    /// Axis-aligned rectangle.
    pub fn rect(x: f32, y: f32, w: f32, h: f32) -> Quad {
        Quad {
            pts: [Point::new(x, y), Point::new(x + w, y), Point::new(x + w, y + h), Point::new(x, y + h)],
            score: 1.0,
        }
    }
    /// Axis-aligned bounding box `(x0, y0, x1, y1)`.
    pub fn bbox(&self) -> (f32, f32, f32, f32) {
        let mut b = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in &self.pts {
            b.0 = b.0.min(p.x);
            b.1 = b.1.min(p.y);
            b.2 = b.2.max(p.x);
            b.3 = b.3.max(p.y);
        }
        b
    }
    pub fn center(&self) -> Point {
        let mut c = Point::default();
        for p in &self.pts {
            c.x += p.x * 0.25;
            c.y += p.y * 0.25;
        }
        c
    }
    /// Length along the reading direction (mean of top and bottom edges).
    pub fn width(&self) -> f32 {
        (self.pts[0].dist(self.pts[1]) + self.pts[3].dist(self.pts[2])) * 0.5
    }
    /// Line height (mean of left and right edges).
    pub fn height(&self) -> f32 {
        (self.pts[0].dist(self.pts[3]) + self.pts[1].dist(self.pts[2])) * 0.5
    }
    /// The sub-quad between fractions `f0..f1` (0 = left edge, 1 = right edge)
    /// of the reading direction.
    pub fn span(&self, f0: f32, f1: f32) -> Quad {
        let [tl, tr, br, bl] = self.pts;
        Quad { pts: [tl.lerp(tr, f0), tl.lerp(tr, f1), bl.lerp(br, f1), bl.lerp(br, f0)], score: self.score }
    }
    /// Map normalized line coordinates (u along, v down; both 0..1) to image
    /// pixels (bilinear over the four corners).
    #[inline]
    pub fn map(&self, u: f32, v: f32) -> Point {
        let [tl, tr, br, bl] = self.pts;
        tl.lerp(tr, u).lerp(bl.lerp(br, u), v)
    }
    /// The same quad with the reading direction turned 90° (PaddleOCR rotates
    /// crops that are much taller than wide).
    pub(crate) fn rotated(&self) -> Quad {
        let [tl, tr, br, bl] = self.pts;
        Quad { pts: [tr, br, bl, tl], score: self.score }
    }
}

fn cross(o: Point, a: Point, b: Point) -> f32 {
    (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x)
}

/// Convex hull (Andrew's monotone chain), counter-clockwise, no collinear points.
pub fn convex_hull(pts: &[Point]) -> Vec<Point> {
    let mut p: Vec<Point> = pts.to_vec();
    p.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(core::cmp::Ordering::Equal).then(a.y.partial_cmp(&b.y).unwrap_or(core::cmp::Ordering::Equal)));
    p.dedup();
    if p.len() < 3 {
        return p;
    }
    let mut h: Vec<Point> = Vec::with_capacity(p.len() * 2);
    for &q in &p {
        while h.len() >= 2 && cross(h[h.len() - 2], h[h.len() - 1], q) <= 0.0 {
            h.pop();
        }
        h.push(q);
    }
    let lower = h.len() + 1;
    for &q in p.iter().rev().skip(1) {
        while h.len() >= lower && cross(h[h.len() - 2], h[h.len() - 1], q) <= 0.0 {
            h.pop();
        }
        h.push(q);
    }
    h.pop();
    h
}

/// A rotated rectangle: centre, unit axis `u` (the more horizontal one,
/// pointing right), `v` ⟂ `u` pointing down, and half-extents.
#[derive(Clone, Copy, Debug)]
pub struct RotRect {
    pub c: Point,
    pub u: Point,
    pub half_u: f32,
    pub half_v: f32,
}

impl RotRect {
    pub fn short_side(&self) -> f32 {
        2.0 * self.half_u.min(self.half_v)
    }
    pub fn grow(&self, d: f32) -> RotRect {
        RotRect { half_u: self.half_u + d, half_v: self.half_v + d, ..*self }
    }
    pub fn to_quad(&self) -> Quad {
        let v = Point::new(-self.u.y, self.u.x);
        let (c, u, a, b) = (self.c, self.u, self.half_u, self.half_v);
        let at = |su: f32, sv: f32| Point::new(c.x + su * a * u.x + sv * b * v.x, c.y + su * a * u.y + sv * b * v.y);
        Quad { pts: [at(-1.0, -1.0), at(1.0, -1.0), at(1.0, 1.0), at(-1.0, 1.0)], score: 0.0 }
    }
}

/// Minimum-area rectangle enclosing `pts` (rotating calipers over the hull).
pub fn min_area_rect(pts: &[Point]) -> Option<RotRect> {
    let h = convex_hull(pts);
    if h.len() < 3 {
        return None;
    }
    let mut best: Option<(f32, RotRect)> = None;
    for i in 0..h.len() {
        let (a, b) = (h[i], h[(i + 1) % h.len()]);
        let len = a.dist(b);
        if len < 1e-6 {
            continue;
        }
        let u = Point::new((b.x - a.x) / len, (b.y - a.y) / len);
        let v = Point::new(-u.y, u.x);
        let (mut u0, mut u1, mut v0, mut v1) = (f32::MAX, f32::MIN, f32::MAX, f32::MIN);
        for p in &h {
            let pu = p.x * u.x + p.y * u.y;
            let pv = p.x * v.x + p.y * v.y;
            u0 = u0.min(pu);
            u1 = u1.max(pu);
            v0 = v0.min(pv);
            v1 = v1.max(pv);
        }
        let area = (u1 - u0) * (v1 - v0);
        if best.as_ref().map_or(true, |(ba, _)| area < *ba - 1e-3) {
            let (cu, cv) = ((u0 + u1) * 0.5, (v0 + v1) * 0.5);
            let c = Point::new(cu * u.x + cv * v.x, cu * u.y + cv * v.y);
            best = Some((area, canonical(c, u, (u1 - u0) * 0.5, (v1 - v0) * 0.5)));
        }
    }
    best.map(|(_, r)| r)
}

/// Pick the axis closest to horizontal as `u`, pointing right (so `v`,
/// its clockwise perpendicular in y-down coordinates, points down).
fn canonical(c: Point, u: Point, hu: f32, hv: f32) -> RotRect {
    let v = Point::new(-u.y, u.x);
    let (mut u, mut hu, mut hv) = if u.x.abs() >= u.y.abs() { (u, hu, hv) } else { (v, hv, hu) };
    if u.x < 0.0 || (u.x == 0.0 && u.y < 0.0) {
        u = Point::new(-u.x, -u.y);
    }
    // Snap near-axis-aligned rectangles exactly (avoids 0.0001° skews).
    if u.y.abs() < 1e-4 {
        u = Point::new(1.0, 0.0);
    }
    if hu < 0.0 {
        hu = -hu;
    }
    if hv < 0.0 {
        hv = -hv;
    }
    RotRect { c, u, half_u: hu, half_v: hv }
}
