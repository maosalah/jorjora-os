//! Pure raster algorithms for the image editor: rect math, straight-alpha
//! compositing, brush kernels + stroke masks, anti-aliased shape coverage
//! (rectangle / ellipse / rounded rectangle, outline and fill) and flood fill.
//!
//! Everything here is integer math over `0xAARRGGBB` (straight alpha) pixel
//! slices — no syscalls, no floats, only `alloc` — so the module also compiles
//! into the host test crate (`tests/gui-host/tests/paint_algos.rs`).
//!
//! The editor never rasterizes "on top of" the live image during a gesture:
//! it keeps a snapshot of the image from when the gesture started and
//! recomposites `snapshot + coverage × colour` over the damaged rectangle. That
//! keeps opacity from building up inside one stroke and makes shape previews
//! exact (the preview IS the final rasterization).

#![allow(dead_code)]

use alloc::vec::Vec;

// ── Rectangles ───────────────────────────────────────────────────────────────

/// An integer rectangle `[x, x+w) × [y, y+h)` (image or device pixels).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct IRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl IRect {
    pub const EMPTY: IRect = IRect { x: 0, y: 0, w: 0, h: 0 };
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> IRect {
        IRect { x, y, w, h }
    }
    /// The rect spanning two corner PIXELS (inclusive, any order).
    pub fn from_corners(a: (i32, i32), b: (i32, i32)) -> IRect {
        let (x0, x1) = (a.0.min(b.0), a.0.max(b.0));
        let (y0, y1) = (a.1.min(b.1), a.1.max(b.1));
        IRect::new(x0, y0, x1 - x0 + 1, y1 - y0 + 1)
    }
    /// From exclusive edges.
    pub fn from_edges(x0: i32, y0: i32, x1: i32, y1: i32) -> IRect {
        IRect::new(x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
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
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.x1() && py < self.y1()
    }
    pub fn intersect(&self, o: IRect) -> IRect {
        IRect::from_edges(self.x.max(o.x), self.y.max(o.y), self.x1().min(o.x1()), self.y1().min(o.y1()))
    }
    /// Smallest rect covering both (an empty side is ignored).
    pub fn union(&self, o: IRect) -> IRect {
        if self.is_empty() {
            return o;
        }
        if o.is_empty() {
            return *self;
        }
        IRect::from_edges(self.x.min(o.x), self.y.min(o.y), self.x1().max(o.x1()), self.y1().max(o.y1()))
    }
    pub fn inflate(&self, d: i32) -> IRect {
        IRect::new(self.x - d, self.y - d, self.w + 2 * d, self.h + 2 * d)
    }
    pub fn area(&self) -> usize {
        if self.is_empty() { 0 } else { self.w as usize * self.h as usize }
    }
}

/// Integer square root (floor).
pub fn isqrt(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    // Newton from a power-of-two upper bound: converges in a handful of steps.
    let mut x = 1u64 << ((64 - n.leading_zeros() + 1) / 2);
    loop {
        let y = (x + n / x) / 2;
        if y >= x {
            return x;
        }
        x = y;
    }
}

// ── Compositing (straight alpha) ─────────────────────────────────────────────

#[inline]
fn div255(v: u32) -> u32 {
    (v + 128 + ((v + 128) >> 8)) >> 8
}

/// `src` (straight-alpha ARGB) composited OVER `dst` with extra coverage
/// `cov` (0..255) — Porter-Duff source-over.
#[inline]
pub fn over(dst: u32, src: u32, cov: u32) -> u32 {
    let sa = div255((src >> 24) * cov);
    if sa == 0 {
        return dst;
    }
    if sa >= 255 {
        return src | 0xFF00_0000;
    }
    let da = dst >> 24;
    let inv = 255 - sa;
    if da == 255 {
        let mix = |s: u32, d: u32| div255(s * sa + d * inv);
        let r = mix((src >> 16) & 0xFF, (dst >> 16) & 0xFF);
        let g = mix((src >> 8) & 0xFF, (dst >> 8) & 0xFF);
        let b = mix(src & 0xFF, dst & 0xFF);
        return 0xFF00_0000 | (r << 16) | (g << 8) | b;
    }
    // General case: out_a = sa + da(1-sa); c = (sc·sa + dc·da(1-sa)) / out_a.
    let dw = div255(da * inv); // destination weight
    let oa = sa + dw;
    if oa == 0 {
        return 0;
    }
    let mix = |s: u32, d: u32| ((s * sa + d * dw + oa / 2) / oa).min(255);
    let r = mix((src >> 16) & 0xFF, (dst >> 16) & 0xFF);
    let g = mix((src >> 8) & 0xFF, (dst >> 8) & 0xFF);
    let b = mix(src & 0xFF, dst & 0xFF);
    (oa.min(255) << 24) | (r << 16) | (g << 8) | b
}

/// Remove `cov` (0..255) of `dst`'s alpha (the eraser to transparency).
#[inline]
pub fn erase(dst: u32, cov: u32) -> u32 {
    let a = dst >> 24;
    let na = div255(a * (255 - cov.min(255)));
    (dst & 0x00FF_FFFF) | (na << 24)
}

/// `p` flattened onto an opaque `bg` (alpha dropped → `0xFF` RGB).
#[inline]
pub fn flatten_px(p: u32, bg: u32) -> u32 {
    over(bg | 0xFF00_0000, p, 255)
}

/// Copy rect `r` (already inside the image) from `src` into `dst`.
pub fn copy_rect(dst: &mut [u32], src: &[u32], w: i32, r: IRect) {
    if r.is_empty() {
        return;
    }
    for y in r.y..r.y1() {
        let o = (y * w + r.x) as usize;
        dst[o..o + r.w as usize].copy_from_slice(&src[o..o + r.w as usize]);
    }
}

/// Fill rect `r` (already inside the image) with `v`.
pub fn fill_rect(dst: &mut [u32], w: i32, r: IRect, v: u32) {
    if r.is_empty() {
        return;
    }
    for y in r.y..r.y1() {
        let o = (y * w + r.x) as usize;
        dst[o..o + r.w as usize].fill(v);
    }
}

/// Zero a rect of a byte mask.
pub fn clear_mask(mask: &mut [u8], w: i32, r: IRect) {
    if r.is_empty() {
        return;
    }
    for y in r.y..r.y1() {
        let o = (y * w + r.x) as usize;
        mask[o..o + r.w as usize].fill(0);
    }
}

// ── Brush kernels and stroke masks ───────────────────────────────────────────

/// A round brush dab: `size × size` coverage bytes.
#[derive(Clone)]
pub struct Kernel {
    pub size: i32,
    pub hardness: u32,
    pub cov: Vec<u8>,
}

/// Build a round dab of diameter `size` px. `hardness` 100 = a crisp
/// anti-aliased disc; lower values fade from `hardness`% of the radius out to
/// the rim with a smoothstep falloff.
pub fn make_kernel(size: i32, hardness: u32) -> Kernel {
    let size = size.clamp(1, 1000);
    let hardness = hardness.min(100);
    if size == 1 {
        return Kernel { size, hardness, cov: alloc::vec![255] };
    }
    // Distances in 1/16 px. Pixel centres sit at (i + 0.5); the disc centre at size/2.
    let r = size as i64 * 8; // radius
    let ri = r * hardness as i64 / 100; // fully-opaque core radius
    let mut cov = alloc::vec![0u8; (size * size) as usize];
    for j in 0..size {
        let dy = (j as i64 * 16 + 8) - r;
        for i in 0..size {
            let dx = (i as i64 * 16 + 8) - r;
            let d = isqrt((dx * dx + dy * dy) as u64) as i64;
            // Anti-aliased rim (centred a quarter pixel outside the radius so
            // small hard brushes stay solid).
            let edge = ((r + 12 - d) * 255 / 16).clamp(0, 255);
            let v = if hardness >= 100 || d <= ri {
                edge
            } else {
                let span = (r - ri).max(1);
                let t = ((r - d).max(0) * 256 / span).min(256); // 0 at rim → 256 at core
                let s = (t * t * (768 - 2 * t)) >> 16; // smoothstep, 0..256
                s.min(255).min(edge)
            };
            cov[(j * size + i) as usize] = v as u8;
        }
    }
    Kernel { size, hardness, cov }
}

/// Stamp kernel `k` centred on pixel (cx, cy) into `mask` (max-combine), limited
/// to `clip` (which must lie inside the `mw`-wide mask). Returns the touched rect.
pub fn stamp(mask: &mut [u8], mw: i32, clip: IRect, k: &Kernel, cx: i32, cy: i32) -> IRect {
    let x0 = cx - k.size / 2;
    let y0 = cy - k.size / 2;
    let r = IRect::new(x0, y0, k.size, k.size).intersect(clip);
    if r.is_empty() {
        return IRect::EMPTY;
    }
    for y in r.y..r.y1() {
        let krow = ((y - y0) * k.size) as usize;
        let mrow = (y * mw) as usize;
        for x in r.x..r.x1() {
            let c = k.cov[krow + (x - x0) as usize];
            let m = &mut mask[mrow + x as usize];
            if c > *m {
                *m = c;
            }
        }
    }
    r
}

/// Dab spacing (px) for a kernel of `size`: dense for small/hard brushes so
/// lines stay smooth, sparser for big ones (max-combined dabs never build up).
pub fn spacing_for(size: i32) -> i32 {
    if size <= 8 { 1 } else { (size / 8).max(1) }
}

/// Stamp dabs along the segment a→b (excluding `a`, which the previous call
/// stamped). Returns the touched rect.
pub fn stamp_line(mask: &mut [u8], mw: i32, clip: IRect, k: &Kernel, a: (i32, i32), b: (i32, i32), spacing: i32) -> IRect {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = dx.abs().max(dy.abs());
    if len == 0 {
        return stamp(mask, mw, clip, k, b.0, b.1);
    }
    let n = (len + spacing - 1) / spacing.max(1);
    let mut dirty = IRect::EMPTY;
    for s in 1..=n {
        // Rounded interpolation (integer).
        let x = a.0 + (dx * s * 2 + n * dx.signum()) / (2 * n);
        let y = a.1 + (dy * s * 2 + n * dy.signum()) / (2 * n);
        dirty = dirty.union(stamp(mask, mw, clip, k, x, y));
    }
    dirty
}

/// Recomposite `img = snap OVER (colour × mask × opacity)` over `r`.
pub fn composite_paint(img: &mut [u32], snap: &[u32], mask: &[u8], w: i32, r: IRect, color: u32, opacity: u32) {
    if r.is_empty() {
        return;
    }
    let op = opacity.min(255);
    for y in r.y..r.y1() {
        let row = (y * w) as usize;
        for x in r.x..r.x1() {
            let i = row + x as usize;
            let m = mask[i] as u32;
            img[i] = if m == 0 { snap[i] } else { over(snap[i], color, div255(m * op)) };
        }
    }
}

/// Recomposite `img = snap` with `mask × opacity` of alpha removed over `r`.
pub fn composite_erase(img: &mut [u32], snap: &[u32], mask: &[u8], w: i32, r: IRect, opacity: u32) {
    if r.is_empty() {
        return;
    }
    let op = opacity.min(255);
    for y in r.y..r.y1() {
        let row = (y * w) as usize;
        for x in r.x..r.x1() {
            let i = row + x as usize;
            let m = mask[i] as u32;
            img[i] = if m == 0 { snap[i] } else { erase(snap[i], div255(m * op)) };
        }
    }
}

// ── Shapes ───────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShapeKind {
    Rect,
    Ellipse,
    /// Rounded rectangle with a corner radius in px.
    Round(i32),
}

/// A shape outline in 1/16-px units: the box `[x0, x1) × [y0, y1)` + radius.
#[derive(Clone, Copy, Debug)]
struct Outline16 {
    x0: i64,
    y0: i64,
    x1: i64,
    y1: i64,
    kind: u8, // 0 rect, 1 ellipse, 2 rounded
    r: i64,
}

impl Outline16 {
    fn inset(&self, t: i64) -> Option<Outline16> {
        let o = Outline16 { x0: self.x0 + t, y0: self.y0 + t, x1: self.x1 - t, y1: self.y1 - t, kind: self.kind, r: (self.r - t).max(0) };
        if o.x1 - o.x0 <= 0 || o.y1 - o.y0 <= 0 { None } else { Some(o) }
    }
    /// Horizontal span `[l, r)` covered at sub-row `y` (1/16 px), if any.
    fn span(&self, y: i64) -> Option<(i64, i64)> {
        if y < self.y0 || y >= self.y1 {
            return None;
        }
        match self.kind {
            0 => Some((self.x0, self.x1)),
            1 => {
                let rx = (self.x1 - self.x0) / 2;
                let ry = (self.y1 - self.y0) / 2;
                if rx <= 0 || ry <= 0 {
                    return None;
                }
                let cx = (self.x0 + self.x1) / 2;
                let cy = (self.y0 + self.y1) / 2;
                let dy = y - cy;
                if dy.abs() >= ry {
                    return None;
                }
                // hw = rx·sqrt(1 − dy²/ry²)
                let hw = isqrt(((rx * rx) as u128 * (ry * ry - dy * dy) as u128 / (ry * ry) as u128) as u64) as i64;
                Some((cx - hw, cx + hw))
            }
            _ => {
                let r = self.r.min((self.x1 - self.x0) / 2).min((self.y1 - self.y0) / 2);
                let dy = if y < self.y0 + r {
                    self.y0 + r - y
                } else if y >= self.y1 - r {
                    y - (self.y1 - r)
                } else {
                    0
                };
                let inset = if dy > 0 { r - isqrt(((r * r) - (dy * dy).min(r * r)) as u64) as i64 } else { 0 };
                if self.x0 + inset >= self.x1 - inset {
                    return None;
                }
                Some((self.x0 + inset, self.x1 - inset))
            }
        }
    }
}

/// Add (or subtract) the per-pixel horizontal coverage of span `[l, r)`
/// (1/16 px) into `acc`, whose element 0 is pixel `base`.
fn add_span(acc: &mut [i32], base: i32, l: i64, r: i64, sign: i32) {
    let n = acc.len() as i64;
    let b16 = base as i64 * 16;
    let l = (l - b16).max(0);
    let r = (r - b16).min(n * 16);
    if l >= r {
        return;
    }
    let p0 = l / 16;
    let p1 = (r - 1) / 16;
    for p in p0..=p1 {
        let a = l.max(p * 16);
        let b = r.min(p * 16 + 16);
        acc[p as usize] += sign * (b - a) as i32;
    }
}

/// Parameters for [`draw_shape`].
#[derive(Clone, Copy, Debug)]
pub struct ShapeStyle {
    pub kind: ShapeKind,
    /// Draw the outline (width `width`) in `stroke`.
    pub outline: bool,
    /// Fill the interior with `fill`.
    pub filled: bool,
    pub width: i32,
    pub stroke: u32,
    pub fill: u32,
}

/// The rect a shape spanning corner pixels `a`, `b` will touch.
pub fn shape_bounds(a: (i32, i32), b: (i32, i32)) -> IRect {
    IRect::from_corners(a, b)
}

/// Rasterize a shape spanning corner pixels `a`..`b` (inclusive) over `snap`
/// into `img` (4 sub-rows per pixel, exact horizontal coverage), limited to
/// `clip`. `row` is scratch. Returns the touched rect (inside `clip`).
pub fn draw_shape(img: &mut [u32], snap: &[u32], w: i32, clip: IRect, a: (i32, i32), b: (i32, i32), st: &ShapeStyle, row_fill: &mut Vec<i32>, row_line: &mut Vec<i32>) -> IRect {
    let bb = shape_bounds(a, b);
    let r = bb.intersect(clip);
    if r.is_empty() {
        return IRect::EMPTY;
    }
    let (kind, rad) = match st.kind {
        ShapeKind::Rect => (0u8, 0),
        ShapeKind::Ellipse => (1u8, 0),
        ShapeKind::Round(rr) => (2u8, rr.max(0) as i64 * 16),
    };
    let outer = Outline16 { x0: bb.x as i64 * 16, y0: bb.y as i64 * 16, x1: bb.x1() as i64 * 16, y1: bb.y1() as i64 * 16, kind, r: rad };
    let t = st.width.max(1) as i64 * 16;
    let inner = if st.outline { outer.inset(t) } else { Some(outer) };
    row_fill.clear();
    row_fill.resize(r.w as usize, 0);
    row_line.clear();
    row_line.resize(r.w as usize, 0);
    for y in r.y..r.y1() {
        row_fill.iter_mut().for_each(|v| *v = 0);
        row_line.iter_mut().for_each(|v| *v = 0);
        for k in 0..4 {
            let sy = y as i64 * 16 + 2 + k * 4;
            let o = outer.span(sy);
            let i = inner.and_then(|i| i.span(sy));
            if st.outline {
                if let Some((l, rr)) = o {
                    add_span(row_line, r.x, l, rr, 1);
                }
                if let Some((l, rr)) = i {
                    add_span(row_line, r.x, l, rr, -1);
                }
            }
            if st.filled {
                if let Some((l, rr)) = i {
                    add_span(row_fill, r.x, l, rr, 1);
                }
            }
        }
        let base = (y * w) as usize;
        for xi in 0..r.w as usize {
            let idx = base + (r.x as usize + xi);
            let mut p = snap[idx];
            let fc = row_fill[xi];
            if fc > 0 {
                p = over(p, st.fill, ((fc.min(64) * 255) / 64) as u32);
            }
            let lc = row_line[xi];
            if lc > 0 {
                p = over(p, st.stroke, ((lc.min(64) * 255) / 64) as u32);
            }
            img[idx] = p;
        }
    }
    r
}

/// Constrain the drag `a`→`b` to a square box (Shift with rect/ellipse).
pub fn constrain_square(a: (i32, i32), b: (i32, i32)) -> (i32, i32) {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let m = dx.abs().max(dy.abs());
    (a.0 + m * if dx < 0 { -1 } else { 1 }, a.1 + m * if dy < 0 { -1 } else { 1 })
}

/// Constrain a line `a`→`b` to the nearest multiple of 45° (Shift with line).
pub fn constrain_45(a: (i32, i32), b: (i32, i32)) -> (i32, i32) {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let (ax, ay) = (dx.abs(), dy.abs());
    // tan(22.5°) ≈ 0.4142 → compare 1000·minor against 414·major.
    if ay * 1000 <= ax * 414 {
        (b.0, a.1)
    } else if ax * 1000 <= ay * 414 {
        (a.0, b.1)
    } else {
        let m = (ax + ay) / 2;
        (a.0 + m * dx.signum(), a.1 + m * dy.signum())
    }
}

// ── Flood fill ───────────────────────────────────────────────────────────────

/// Do two pixels match within `tol` (0..255, max channel difference incl.
/// alpha)? Fully transparent pixels all match each other.
#[inline]
pub fn color_match(a: u32, b: u32, tol: u32) -> bool {
    if a == b {
        return true;
    }
    let (aa, ba) = (a >> 24, b >> 24);
    if aa == 0 && ba == 0 {
        return true;
    }
    let d = |s: u32| (((a >> s) & 0xFF) as i32 - ((b >> s) & 0xFF) as i32).unsigned_abs();
    d(24) <= tol && d(16) <= tol && d(8) <= tol && d(0) <= tol
}

/// Fill the region around (sx, sy) whose pixels match the seed within `tol`
/// with `color` (replacing them), limited to `clip`. `contiguous` = false
/// replaces every matching pixel in `clip`. `visited` is an image-sized
/// scratch mask (left zeroed again on return). Returns the touched rect.
pub fn flood_fill(px: &mut [u32], w: i32, h: i32, clip: IRect, sx: i32, sy: i32, color: u32, tol: u32, contiguous: bool, visited: &mut [u8]) -> IRect {
    let clip = clip.intersect(IRect::new(0, 0, w, h));
    if !clip.contains(sx, sy) {
        return IRect::EMPTY;
    }
    let seed = px[(sy * w + sx) as usize];
    if !contiguous {
        let mut dirty = IRect::EMPTY;
        for y in clip.y..clip.y1() {
            let row = (y * w) as usize;
            let (mut lo, mut hi) = (i32::MAX, i32::MIN);
            for x in clip.x..clip.x1() {
                let i = row + x as usize;
                if color_match(px[i], seed, tol) {
                    px[i] = color;
                    lo = lo.min(x);
                    hi = hi.max(x);
                }
            }
            if lo <= hi {
                dirty = dirty.union(IRect::new(lo, y, hi - lo + 1, 1));
            }
        }
        return dirty;
    }
    if tol == 0 && seed == color {
        return IRect::EMPTY;
    }
    // Scanline fill: pop a seed, extend it left/right across matching unvisited
    // pixels, fill the run, push seeds for the runs above and below.
    let mut dirty = IRect::EMPTY;
    let mut stack: Vec<(i32, i32)> = Vec::new();
    stack.push((sx, sy));
    let ok = |px: &[u32], visited: &[u8], x: i32, y: i32| {
        let i = (y * w + x) as usize;
        visited[i] == 0 && color_match(px[i], seed, tol)
    };
    while let Some((x, y)) = stack.pop() {
        if !ok(px, visited, x, y) {
            continue;
        }
        let mut l = x;
        while l > clip.x && ok(px, visited, l - 1, y) {
            l -= 1;
        }
        let mut r = x;
        while r + 1 < clip.x1() && ok(px, visited, r + 1, y) {
            r += 1;
        }
        let row = (y * w) as usize;
        for xx in l..=r {
            px[row + xx as usize] = color;
            visited[row + xx as usize] = 1;
        }
        dirty = dirty.union(IRect::new(l, y, r - l + 1, 1));
        for ny in [y - 1, y + 1] {
            if ny < clip.y || ny >= clip.y1() {
                continue;
            }
            let mut xx = l;
            while xx <= r {
                if ok(px, visited, xx, ny) {
                    stack.push((xx, ny));
                    // Skip the rest of this matching run (one seed per run).
                    while xx <= r && ok(px, visited, xx, ny) {
                        xx += 1;
                    }
                } else {
                    xx += 1;
                }
            }
        }
    }
    clear_mask(visited, w, dirty);
    dirty
}
