//! Pure pixel routines for the Screenshot editor: anti-aliased strokes,
//! triangles and discs, coverage-mask blending (text), pixelation, the
//! area-averaging downscale that feeds the view, and small overlay helpers.
//!
//! Everything draws into a [`Target`] — a pixel buffer plus the absolute
//! coordinates of its first pixel and a clip — so the same code renders the
//! full-resolution composite (image pixels) and a damaged rect of the view
//! (device pixels). Shape coordinates are Q4 (1/16 px). `alloc` only.

#![allow(dead_code)]

use alloc::vec::Vec;

use crate::geom::{isqrt, Rect};

/// A drawable buffer: `px` holds `w`×`h` pixels (row stride `w`) whose top-
/// left is at absolute `(ox, oy)`; drawing is confined to `clip` (absolute).
pub struct Target<'a> {
    pub px: &'a mut [u32],
    pub w: i32,
    pub h: i32,
    pub ox: i32,
    pub oy: i32,
    pub clip: Rect,
}

impl<'a> Target<'a> {
    pub fn new(px: &'a mut [u32], w: i32, h: i32, ox: i32, oy: i32, clip: Rect) -> Target<'a> {
        let clip = clip.intersect(Rect::new(ox, oy, w, h));
        Target { px, w, h, ox, oy, clip }
    }
    #[inline]
    fn idx(&self, x: i32, y: i32) -> usize {
        ((y - self.oy) * self.w + (x - self.ox)) as usize
    }
    #[inline]
    pub fn get(&self, x: i32, y: i32) -> u32 {
        self.px[self.idx(x, y)]
    }
    #[inline]
    pub fn set(&mut self, x: i32, y: i32, v: u32) {
        let i = self.idx(x, y);
        self.px[i] = v;
    }
}

/// How a coverage mask is applied.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Paint the colour at `alpha` (0..255) × coverage.
    Over(u32),
    /// Highlighter: mix towards dst × colour at `strength` × coverage.
    Multiply(u32),
}

/// Blend `rgb` over `dst` at `a` (0..255); the result is opaque.
#[inline]
pub fn over(dst: u32, rgb: u32, a: u32) -> u32 {
    if a >= 255 {
        return 0xFF00_0000 | (rgb & 0xFF_FFFF);
    }
    if a == 0 {
        return dst | 0xFF00_0000;
    }
    let inv = 255 - a;
    let ch = |s: u32| (((dst >> s) & 0xFF) * inv + ((rgb >> s) & 0xFF) * a + 127) / 255;
    0xFF00_0000 | (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// Multiply blend: `dst × rgb` mixed in at `a`.
#[inline]
pub fn multiply(dst: u32, rgb: u32, a: u32) -> u32 {
    let ch = |s: u32| ((dst >> s) & 0xFF) * ((rgb >> s) & 0xFF) / 255;
    let m = (ch(16) << 16) | (ch(8) << 8) | ch(0);
    over(dst, m, a)
}

#[inline]
fn apply(dst: u32, color: u32, cov: u32, mode: Mode) -> u32 {
    match mode {
        Mode::Over(a) => over(dst, color, cov * a / 255),
        Mode::Multiply(s) => multiply(dst, color, cov * s / 255),
    }
}

/// Pixel rect (absolute) covering Q4 bounds, intersected with the clip.
fn q4_bounds(t: &Target, x0: i64, y0: i64, x1: i64, y1: i64, pad: i64) -> Rect {
    let fx0 = ((x0 - pad).div_euclid(16)) as i32 - 1;
    let fy0 = ((y0 - pad).div_euclid(16)) as i32 - 1;
    let fx1 = ((x1 + pad).div_euclid(16)) as i32 + 2;
    let fy1 = ((y1 + pad).div_euclid(16)) as i32 + 2;
    Rect::from_edges(fx0, fy0, fx1, fy1).intersect(t.clip)
}

/// Coverage (0..255) of a pixel whose centre is `d` (Q4) from a shape edge
/// that sits `half` (Q4) from the centre line — a 1 px ramp.
#[inline]
fn ramp(half: i64, d: i64) -> u32 {
    (((half - d) + 8) * 255 / 16).clamp(0, 255) as u32
}

/// Stroke a polyline (Q4 points; `closed` joins the last point to the first)
/// `width` (Q4) wide with round caps / joins. Overlapping segments never
/// double up (coverage is the max over segments, applied once), so a
/// translucent stroke stays even. `mask` is scratch.
pub fn stroke_poly(t: &mut Target, pts: &[(i64, i64)], closed: bool, width: i64, color: u32, mode: Mode, mask: &mut Vec<u8>) {
    if pts.is_empty() {
        return;
    }
    let half = width.max(16) / 2;
    let (mut x0, mut y0, mut x1, mut y1) = (i64::MAX, i64::MAX, i64::MIN, i64::MIN);
    for &(x, y) in pts {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    let b = q4_bounds(t, x0, y0, x1, y1, half);
    if b.is_empty() {
        return;
    }
    mask.clear();
    mask.resize((b.w * b.h) as usize, 0);
    let n = pts.len();
    let segs = if n == 1 { 1 } else if closed { n } else { n - 1 };
    for i in 0..segs {
        let a = pts[i];
        let c = if n == 1 { pts[0] } else { pts[(i + 1) % n] };
        let sb = q4_bounds(t, a.0.min(c.0), a.1.min(c.1), a.0.max(c.0), a.1.max(c.1), half).intersect(b);
        if sb.is_empty() {
            continue;
        }
        let (abx, aby) = (c.0 - a.0, c.1 - a.1);
        let ab2 = abx * abx + aby * aby;
        for y in sb.y..sb.y1() {
            let py = y as i64 * 16 + 8;
            let row = ((y - b.y) * b.w) as usize;
            for x in sb.x..sb.x1() {
                let px = x as i64 * 16 + 8;
                let (dx, dy) = if ab2 == 0 {
                    (px - a.0, py - a.1)
                } else {
                    let tt = ((px - a.0) * abx + (py - a.1) * aby).clamp(0, ab2);
                    (px - (a.0 + tt * abx / ab2), py - (a.1 + tt * aby / ab2))
                };
                let d2 = dx * dx + dy * dy;
                // Cheap reject outside the stroke + ramp.
                let lim = half + 8;
                if d2 > lim * lim {
                    continue;
                }
                let cov = ramp(half, isqrt(d2 as u64) as i64) as u8;
                let m = &mut mask[row + (x - b.x) as usize];
                if cov > *m {
                    *m = cov;
                }
            }
        }
    }
    blend_mask(t, b.x, b.y, b.w, b.h, mask, color, mode);
}

/// Stroke one segment.
pub fn stroke_seg(t: &mut Target, a: (i64, i64), b: (i64, i64), width: i64, color: u32, mask: &mut Vec<u8>) {
    stroke_poly(t, &[a, b], false, width, color, Mode::Over(255), mask);
}

/// Apply a coverage mask (`w`×`h`, absolute top-left `(x, y)`) in `color`.
pub fn blend_mask(t: &mut Target, x: i32, y: i32, w: i32, h: i32, cov: &[u8], color: u32, mode: Mode) {
    let r = Rect::new(x, y, w, h).intersect(t.clip);
    for yy in r.y..r.y1() {
        let row = ((yy - y) * w) as usize;
        for xx in r.x..r.x1() {
            let c = cov[row + (xx - x) as usize] as u32;
            if c > 0 {
                let i = t.idx(xx, yy);
                t.px[i] = apply(t.px[i], color, c, mode);
            }
        }
    }
}

/// Anti-aliased filled triangle (Q4 vertices, either winding): 4×4 samples
/// per pixel.
pub fn fill_tri(t: &mut Target, a: (i64, i64), b: (i64, i64), c: (i64, i64), color: u32) {
    let x0 = a.0.min(b.0).min(c.0);
    let y0 = a.1.min(b.1).min(c.1);
    let x1 = a.0.max(b.0).max(c.0);
    let y1 = a.1.max(b.1).max(c.1);
    let r = q4_bounds(t, x0, y0, x1, y1, 0);
    let area = (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0);
    if area == 0 {
        return;
    }
    let s = if area > 0 { 1 } else { -1 };
    let edge = |o: (i64, i64), u: (i64, i64), p: (i64, i64)| s * ((u.0 - o.0) * (p.1 - o.1) - (u.1 - o.1) * (p.0 - o.0));
    const OFF: [i64; 4] = [2, 6, 10, 14];
    for y in r.y..r.y1() {
        for x in r.x..r.x1() {
            let mut n = 0u32;
            for &sy in OFF.iter() {
                for &sx in OFF.iter() {
                    let p = (x as i64 * 16 + sx, y as i64 * 16 + sy);
                    if edge(a, b, p) >= 0 && edge(b, c, p) >= 0 && edge(c, a, p) >= 0 {
                        n += 1;
                    }
                }
            }
            if n > 0 {
                let i = t.idx(x, y);
                t.px[i] = over(t.px[i], color, n * 255 / 16);
            }
        }
    }
}

/// Anti-aliased filled disc (Q4 centre and radius).
pub fn fill_disc(t: &mut Target, cx: i64, cy: i64, r: i64, color: u32) {
    let b = q4_bounds(t, cx - r, cy - r, cx + r, cy + r, 0);
    for y in b.y..b.y1() {
        let dy = y as i64 * 16 + 8 - cy;
        for x in b.x..b.x1() {
            let dx = x as i64 * 16 + 8 - cx;
            let d2 = dx * dx + dy * dy;
            let lim = r + 8;
            if d2 > lim * lim {
                continue;
            }
            let cov = ramp(r, isqrt(d2 as u64) as i64);
            if cov > 0 {
                let i = t.idx(x, y);
                t.px[i] = over(t.px[i], color, cov);
            }
        }
    }
}

/// Solid fill of an absolute pixel rect.
pub fn fill_rect(t: &mut Target, r: Rect, color: u32) {
    let r = r.intersect(t.clip);
    for y in r.y..r.y1() {
        let i = t.idx(r.x, y);
        t.px[i..i + r.w as usize].fill(color);
    }
}

/// Blend a colour over an absolute pixel rect.
pub fn blend_rect(t: &mut Target, r: Rect, color: u32, a: u32) {
    let r = r.intersect(t.clip);
    for y in r.y..r.y1() {
        for x in r.x..r.x1() {
            let i = t.idx(x, y);
            t.px[i] = over(t.px[i], color, a);
        }
    }
}

/// Mean colour of the pixels of `r` (absolute, clipped to the target buffer).
fn mean(t: &Target, r: Rect) -> u32 {
    let r = r.intersect(Rect::new(t.ox, t.oy, t.w, t.h));
    if r.is_empty() {
        return 0xFF00_0000;
    }
    let (mut sr, mut sg, mut sb) = (0u64, 0u64, 0u64);
    for y in r.y..r.y1() {
        for x in r.x..r.x1() {
            let p = t.get(x, y);
            sr += ((p >> 16) & 0xFF) as u64;
            sg += ((p >> 8) & 0xFF) as u64;
            sb += (p & 0xFF) as u64;
        }
    }
    let n = r.area() as u64;
    0xFF00_0000 | (((sr / n) as u32) << 16) | (((sg / n) as u32) << 8) | (sb / n) as u32
}

/// Pixelate `r` in place: `block`×`block` cells (aligned to `r`'s corner)
/// each take their mean colour. The clip should contain all of `r`.
pub fn pixelate(t: &mut Target, r: Rect, block: i32) {
    let block = block.max(1);
    let mut y = r.y;
    while y < r.y1() {
        let mut x = r.x;
        let bh = block.min(r.y1() - y);
        while x < r.x1() {
            let cell = Rect::new(x, y, block.min(r.x1() - x), bh);
            if cell.intersects(t.clip) {
                let m = mean(t, cell);
                fill_rect(t, cell, m);
            }
            x += block;
        }
        y += block;
    }
}

/// The mean colour of each `block` cell of `r` (image pixels of `src`,
/// `sw`×`sh`), row-major — `(cols, rows, colours)`.
pub fn mosaic(src: &[u32], sw: i32, sh: i32, r: Rect, block: i32) -> (i32, i32, Vec<u32>) {
    let block = block.max(1);
    let r = r.intersect(Rect::new(0, 0, sw, sh));
    if r.is_empty() {
        return (0, 0, Vec::new());
    }
    let cols = (r.w + block - 1) / block;
    let rows = (r.h + block - 1) / block;
    let mut out = Vec::with_capacity((cols * rows) as usize);
    for j in 0..rows {
        for i in 0..cols {
            let cell = Rect::new(r.x + i * block, r.y + j * block, block, block).intersect(r);
            let (mut sr, mut sg, mut sb) = (0u64, 0u64, 0u64);
            for y in cell.y..cell.y1() {
                for x in cell.x..cell.x1() {
                    let p = src[(y * sw + x) as usize];
                    sr += ((p >> 16) & 0xFF) as u64;
                    sg += ((p >> 8) & 0xFF) as u64;
                    sb += (p & 0xFF) as u64;
                }
            }
            let n = cell.area().max(1) as u64;
            out.push(0xFF00_0000 | (((sr / n) as u32) << 16) | (((sg / n) as u32) << 8) | (sb / n) as u32);
        }
    }
    (cols, rows, out)
}

/// Area-average `src` (`sw`×`sh`) down to `dst` (`dw`×`dh`, dw ≤ sw, dh ≤ sh)
/// for the destination rows/columns in `dr` only. Each destination pixel
/// averages the source box `[x·sw/dw, (x+1)·sw/dw)` (the boxes partition the
/// source). Output is opaque.
pub fn downscale(src: &[u32], sw: i32, sh: i32, dst: &mut [u32], dw: i32, dh: i32, dr: Rect, acc: &mut Vec<u32>) {
    let dr = dr.intersect(Rect::new(0, 0, dw, dh));
    if dr.is_empty() || sw <= 0 || sh <= 0 {
        return;
    }
    let (sw64, sh64, dw64, dh64) = (sw as i64, sh as i64, dw as i64, dh as i64);
    // Source columns whose box lands in [dr.x, dr.x1): floor(sx·dw/sw) ∈ range.
    let sx0 = ((dr.x as i64 * sw64 + dw64 - 1) / dw64) as i32;
    let sx1 = (((dr.x1() as i64 * sw64 + dw64 - 1) / dw64) as i32).min(sw);
    // Destination column of each source column in [sx0, sx1).
    let n = dr.w as usize;
    acc.clear();
    acc.resize(n * 3, 0);
    let mut colmap: Vec<u16> = Vec::with_capacity((sx1 - sx0).max(0) as usize);
    let mut counts: Vec<u32> = alloc::vec![0; n];
    for sx in sx0..sx1 {
        let dx = ((sx as i64 * dw64) / sw64) as i32;
        let k = (dx - dr.x).clamp(0, dr.w - 1);
        colmap.push(k as u16);
        counts[k as usize] += 1;
    }
    for dy in dr.y..dr.y1() {
        let y0 = ((dy as i64 * sh64 + dh64 - 1) / dh64) as i32;
        let y1 = ((((dy + 1) as i64 * sh64 + dh64 - 1) / dh64) as i32).max(y0 + 1).min(sh);
        let y0 = y0.min(sh - 1);
        acc.iter_mut().for_each(|v| *v = 0);
        for sy in y0..y1 {
            let row = &src[(sy * sw + sx0) as usize..(sy * sw + sx1) as usize];
            for (i, &p) in row.iter().enumerate() {
                let k = colmap[i] as usize * 3;
                acc[k] += (p >> 16) & 0xFF;
                acc[k + 1] += (p >> 8) & 0xFF;
                acc[k + 2] += p & 0xFF;
            }
        }
        let rows = (y1 - y0) as u32;
        let drow = (dy * dw) as usize;
        for k in 0..n {
            let c = (counts[k] * rows).max(1);
            let v = ((acc[k * 3] / c) << 16) | ((acc[k * 3 + 1] / c) << 8) | (acc[k * 3 + 2] / c);
            dst[drow + dr.x as usize + k] = 0xFF00_0000 | v;
        }
    }
}

/// A dashed 1-px rect outline (absolute), alternating `a` and `b` every 4 px.
pub fn dashed_rect(t: &mut Target, r: Rect, a: u32, b: u32) {
    if r.is_empty() {
        return;
    }
    let pick = |k: i32| if (k / 4) & 1 == 0 { a } else { b };
    let clip = t.clip;
    for x in r.x..r.x1() {
        for &y in [r.y, r.y1() - 1].iter() {
            if clip.contains(x, y) {
                t.set(x, y, pick(x - r.x));
            }
        }
    }
    for y in r.y..r.y1() {
        for &x in [r.x, r.x1() - 1].iter() {
            if clip.contains(x, y) {
                t.set(x, y, pick(y - r.y));
            }
        }
    }
}

/// A solid 1-px-wide outline, `th` px thick, inside `r`.
pub fn frame(t: &mut Target, r: Rect, th: i32, color: u32) {
    fill_rect(t, Rect::new(r.x, r.y, r.w, th), color);
    fill_rect(t, Rect::new(r.x, r.y1() - th, r.w, th), color);
    fill_rect(t, Rect::new(r.x, r.y, th, r.h), color);
    fill_rect(t, Rect::new(r.x1() - th, r.y, th, r.h), color);
}
