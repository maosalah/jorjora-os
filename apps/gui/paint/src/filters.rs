//! Pure image operations for the editor's Image / Adjust menus: colour
//! adjustments, blur / sharpen, flips, rotations, crop, resample and canvas
//! resize. Integer math over `0xAARRGGBB` (straight alpha) slices, one or two
//! passes each, so they stay usable on a 1024×768 image under CPU emulation.
//! Pure (`alloc` only) — also compiled by the host test crate.
//!
//! In-place adjustments take the image width and a rect (the selection, or
//! the whole image) that must lie inside the image.

#![allow(dead_code)]

use super::raster::IRect;
use alloc::vec::Vec;

/// Apply `f` to every pixel of `r`.
fn map_rect(px: &mut [u32], w: i32, r: IRect, mut f: impl FnMut(u32) -> u32) {
    for y in r.y..r.y1() {
        let o = (y * w + r.x) as usize;
        for p in &mut px[o..o + r.w as usize] {
            *p = f(*p);
        }
    }
}

/// Map the RGB channels through a 256-entry table (alpha untouched).
fn map_lut(px: &mut [u32], w: i32, r: IRect, lut: &[u8; 256]) {
    map_rect(px, w, r, |p| {
        (p & 0xFF00_0000)
            | ((lut[((p >> 16) & 0xFF) as usize] as u32) << 16)
            | ((lut[((p >> 8) & 0xFF) as usize] as u32) << 8)
            | lut[(p & 0xFF) as usize] as u32
    });
}

pub fn invert(px: &mut [u32], w: i32, r: IRect) {
    map_rect(px, w, r, |p| p ^ 0x00FF_FFFF);
}

/// Luma (BT.601 weights, 8-bit fixed point).
#[inline]
pub fn luma(p: u32) -> u32 {
    (((p >> 16) & 0xFF) * 77 + ((p >> 8) & 0xFF) * 150 + (p & 0xFF) * 29) >> 8
}

pub fn grayscale(px: &mut [u32], w: i32, r: IRect) {
    map_rect(px, w, r, |p| {
        let y = luma(p);
        (p & 0xFF00_0000) | (y << 16) | (y << 8) | y
    });
}

pub fn sepia(px: &mut [u32], w: i32, r: IRect) {
    map_rect(px, w, r, |p| {
        let (rr, g, b) = ((p >> 16) & 0xFF, (p >> 8) & 0xFF, p & 0xFF);
        let nr = ((rr * 393 + g * 769 + b * 189) / 1000).min(255);
        let ng = ((rr * 349 + g * 686 + b * 168) / 1000).min(255);
        let nb = ((rr * 272 + g * 534 + b * 131) / 1000).min(255);
        (p & 0xFF00_0000) | (nr << 16) | (ng << 8) | nb
    });
}

/// The lookup table for brightness / contrast, each −100..=100.
pub fn bc_lut(brightness: i32, contrast: i32) -> [u8; 256] {
    let b = brightness.clamp(-100, 100) * 255 / 100;
    let c = contrast.clamp(-100, 100) * 255 / 100; // −255..255
    // Standard contrast factor f = 259(c+255) / (255(259−c)), in Q16.
    let f = (259i64 * (c as i64 + 255) * 65536) / (255 * (259 - c as i64));
    let mut lut = [0u8; 256];
    for (v, o) in lut.iter_mut().enumerate() {
        let x = ((v as i64 - 128) * f) / 65536 + 128 + b as i64;
        *o = x.clamp(0, 255) as u8;
    }
    lut
}

pub fn brightness_contrast(px: &mut [u32], w: i32, r: IRect, brightness: i32, contrast: i32) {
    let lut = bc_lut(brightness, contrast);
    map_lut(px, w, r, &lut);
}

/// Straight → premultiplied alpha (packed ARGB, 8 bits per channel).
#[inline]
fn premul(p: u32) -> u32 {
    let a = p >> 24;
    if a == 255 {
        return p;
    }
    if a == 0 {
        return 0;
    }
    let m = |v: u32| (v * a + 127) / 255;
    (a << 24) | (m((p >> 16) & 0xFF) << 16) | (m((p >> 8) & 0xFF) << 8) | m(p & 0xFF)
}
/// Premultiplied → straight alpha.
#[inline]
fn unpremul(p: u32) -> u32 {
    let a = p >> 24;
    if a == 255 || a == 0 {
        return if a == 0 { 0 } else { p };
    }
    let u = |v: u32| ((v * 255 + a / 2) / a).min(255);
    (a << 24) | (u((p >> 16) & 0xFF) << 16) | (u((p >> 8) & 0xFF) << 8) | u(p & 0xFF)
}
#[inline]
fn chans(p: u32) -> [u32; 4] {
    [p >> 24, (p >> 16) & 0xFF, (p >> 8) & 0xFF, p & 0xFF]
}
#[inline]
fn pack(c: [u32; 4]) -> u32 {
    (c[0].min(255) << 24) | (c[1].min(255) << 16) | (c[2].min(255) << 8) | c[3].min(255)
}

/// One box-blur pass along a line of `n` packed premultiplied pixels
/// (`stride` apart, starting at `start`) with radius `rad`, edges clamped.
/// Sliding sum: O(n) whatever the radius.
fn box_line(src: &[u32], dst: &mut [u32], start: usize, stride: usize, n: usize, rad: usize) {
    if n == 0 {
        return;
    }
    let win = (2 * rad + 1) as u32;
    let at = |i: isize| -> usize { start + (i.clamp(0, n as isize - 1) as usize) * stride };
    let mut sum = [0u32; 4];
    for i in -(rad as isize)..=(rad as isize) {
        let p = chans(src[at(i)]);
        for c in 0..4 {
            sum[c] += p[c];
        }
    }
    for i in 0..n {
        let o = start + i * stride;
        dst[o] = pack([(sum[0] + win / 2) / win, (sum[1] + win / 2) / win, (sum[2] + win / 2) / win, (sum[3] + win / 2) / win]);
        let add = chans(src[at(i as isize + rad as isize + 1)]);
        let sub = chans(src[at(i as isize - rad as isize)]);
        for c in 0..4 {
            sum[c] = sum[c] + add[c] - sub[c];
        }
    }
}

/// Blur `r` (≈ Gaussian: three box passes per axis) with `radius` px.
pub fn blur(px: &mut [u32], w: i32, r: IRect, radius: i32) {
    if r.is_empty() || radius <= 0 {
        return;
    }
    let (rw, rh) = (r.w as usize, r.h as usize);
    let mut a: Vec<u32> = Vec::with_capacity(rw * rh);
    for y in r.y..r.y1() {
        let o = (y * w + r.x) as usize;
        a.extend(px[o..o + rw].iter().map(|&p| premul(p)));
    }
    let mut b = alloc::vec![0u32; rw * rh];
    // Three passes of radius ~r/√3 approximate a Gaussian of radius r.
    let pr = ((radius as usize * 577) / 1000).max(1);
    for _ in 0..3 {
        for y in 0..rh {
            box_line(&a, &mut b, y * rw, 1, rw, pr);
        }
        for x in 0..rw {
            box_line(&b, &mut a, x, rw, rh, pr);
        }
    }
    for y in 0..rh {
        let o = ((r.y + y as i32) * w + r.x) as usize;
        for x in 0..rw {
            px[o + x] = unpremul(a[y * rw + x]);
        }
    }
}

/// Sharpen `r` with the 3×3 kernel [0 −1 0; −1 5 −1; 0 −1 0] (edges clamped
/// to the rect). Alpha is kept.
pub fn sharpen(px: &mut [u32], w: i32, r: IRect) {
    if r.is_empty() {
        return;
    }
    let (rw, rh) = (r.w as usize, r.h as usize);
    let mut src: Vec<u32> = Vec::with_capacity(rw * rh);
    for y in r.y..r.y1() {
        let o = (y * w + r.x) as usize;
        src.extend_from_slice(&px[o..o + rw]);
    }
    let get = |x: isize, y: isize| src[(y.clamp(0, rh as isize - 1) as usize) * rw + x.clamp(0, rw as isize - 1) as usize];
    for y in 0..rh as isize {
        let o = ((r.y + y as i32) * w + r.x) as usize;
        for x in 0..rw as isize {
            let c = get(x, y);
            let n = [get(x - 1, y), get(x + 1, y), get(x, y - 1), get(x, y + 1)];
            let ch = |s: u32| {
                let v = 5 * ((c >> s) & 0xFF) as i32 - n.iter().map(|p| ((p >> s) & 0xFF) as i32).sum::<i32>();
                v.clamp(0, 255) as u32
            };
            px[o + x as usize] = (c & 0xFF00_0000) | (ch(16) << 16) | (ch(8) << 8) | ch(0);
        }
    }
}

pub fn flip_h(px: &mut [u32], w: i32, r: IRect) {
    for y in r.y..r.y1() {
        let o = (y * w + r.x) as usize;
        px[o..o + r.w as usize].reverse();
    }
}

pub fn flip_v(px: &mut [u32], w: i32, r: IRect) {
    let (mut a, mut b) = (r.y, r.y1() - 1);
    let rw = r.w as usize;
    while a < b {
        let oa = (a * w + r.x) as usize;
        let ob = (b * w + r.x) as usize;
        let (lo, hi) = px.split_at_mut(ob);
        lo[oa..oa + rw].swap_with_slice(&mut hi[..rw]);
        a += 1;
        b -= 1;
    }
}

pub fn rotate180(px: &mut [u32], w: i32, r: IRect) {
    flip_h(px, w, r);
    flip_v(px, w, r);
}

/// Rotate a whole `w×h` image 90° clockwise → an `h×w` image.
pub fn rotate90_cw(src: &[u32], w: i32, h: i32) -> Vec<u32> {
    let (w, h) = (w as usize, h as usize);
    let mut out = alloc::vec![0u32; w * h];
    // Output is h wide: out(x', y') with x' = h−1−y, y' = x.
    for y in 0..h {
        let row = &src[y * w..y * w + w];
        let ox = h - 1 - y;
        for (x, &p) in row.iter().enumerate() {
            out[x * h + ox] = p;
        }
    }
    out
}

/// Rotate a whole `w×h` image 90° counter-clockwise → an `h×w` image.
pub fn rotate90_ccw(src: &[u32], w: i32, h: i32) -> Vec<u32> {
    let (w, h) = (w as usize, h as usize);
    let mut out = alloc::vec![0u32; w * h];
    // out(x', y') with x' = y, y' = w−1−x.
    for y in 0..h {
        let row = &src[y * w..y * w + w];
        for (x, &p) in row.iter().enumerate() {
            out[(w - 1 - x) * h + y] = p;
        }
    }
    out
}

/// Copy rect `r` (inside the `w`-wide image) out as its own buffer.
pub fn crop(src: &[u32], w: i32, r: IRect) -> Vec<u32> {
    let mut out = Vec::with_capacity(r.area());
    for y in r.y..r.y1() {
        let o = (y * w + r.x) as usize;
        out.extend_from_slice(&src[o..o + r.w as usize]);
    }
    out
}

/// A new `nw×nh` canvas filled with `fill`, the old image placed at (ox, oy)
/// (may be negative: the image is cropped).
pub fn canvas_resize(src: &[u32], w: i32, h: i32, nw: i32, nh: i32, ox: i32, oy: i32, fill: u32) -> Vec<u32> {
    let mut out = alloc::vec![fill; (nw * nh) as usize];
    let dst = IRect::new(ox, oy, w, h).intersect(IRect::new(0, 0, nw, nh));
    for y in dst.y..dst.y1() {
        let so = ((y - oy) * w + (dst.x - ox)) as usize;
        let d = (y * nw + dst.x) as usize;
        out[d..d + dst.w as usize].copy_from_slice(&src[so..so + dst.w as usize]);
    }
    out
}

/// Per-axis resampling weights: for each output index, (first source index,
/// weights in Q14). Box (area) filter when shrinking, linear when enlarging.
fn axis_weights(src_n: usize, dst_n: usize) -> Vec<(usize, Vec<u32>)> {
    let mut out = Vec::with_capacity(dst_n);
    if dst_n >= src_n {
        // Linear: centre = (i + ½)·s/d − ½, in 1/65536 units.
        for i in 0..dst_n {
            let c = ((2 * i as i64 + 1) * src_n as i64 * 32768) / dst_n as i64 - 32768;
            let c = c.max(0);
            let i0 = (c >> 16) as usize;
            let f = ((c & 0xFFFF) >> 2) as u32; // Q14
            if i0 + 1 < src_n && f > 0 {
                out.push((i0, alloc::vec![16384 - f, f]));
            } else {
                out.push((i0.min(src_n - 1), alloc::vec![16384]));
            }
        }
    } else {
        // Area: output i covers source [i·s/d, (i+1)·s/d), in 1/256 px.
        for i in 0..dst_n {
            let a = (i * src_n * 256) / dst_n;
            let b = ((i + 1) * src_n * 256) / dst_n;
            let (s0, s1) = (a / 256, (b + 255) / 256);
            let total = (b - a).max(1) as u64;
            let mut ws = Vec::with_capacity(s1 - s0);
            let mut acc = 0u32;
            for s in s0..s1.min(src_n) {
                let lo = a.max(s * 256);
                let hi = b.min(s * 256 + 256);
                let wq = ((hi.saturating_sub(lo) as u64 * 16384) / total) as u32;
                ws.push(wq);
                acc += wq;
            }
            // Give the rounding remainder to the largest tap so weights sum to 1.
            if let Some(m) = ws.iter().enumerate().max_by_key(|(_, &v)| v).map(|(i, _)| i) {
                ws[m] += 16384u32.saturating_sub(acc);
            }
            out.push((s0, ws));
        }
    }
    out
}

/// Resample a `w×h` image to `nw×nh` (separable; premultiplied alpha).
pub fn resize(src: &[u32], w: i32, h: i32, nw: i32, nh: i32) -> Vec<u32> {
    let (w, h, nw, nh) = (w as usize, h as usize, nw.max(1) as usize, nh.max(1) as usize);
    let xw = axis_weights(w, nw);
    let yw = axis_weights(h, nh);
    // Horizontal: h rows of nw (premultiplied).
    let mut mid = alloc::vec![0u32; nw * h];
    for y in 0..h {
        let srow = &src[y * w..y * w + w];
        for (x, (s0, ws)) in xw.iter().enumerate() {
            let mut acc = [0u32; 4];
            for (k, &wq) in ws.iter().enumerate() {
                let p = chans(premul(srow[(s0 + k).min(w - 1)]));
                for c in 0..4 {
                    acc[c] += p[c] * wq;
                }
            }
            mid[y * nw + x] = pack([(acc[0] + 8192) >> 14, (acc[1] + 8192) >> 14, (acc[2] + 8192) >> 14, (acc[3] + 8192) >> 14]);
        }
    }
    // Vertical.
    let mut out = alloc::vec![0u32; nw * nh];
    for (y, (s0, ws)) in yw.iter().enumerate() {
        for x in 0..nw {
            let mut acc = [0u32; 4];
            for (k, &wq) in ws.iter().enumerate() {
                let p = chans(mid[(s0 + k).min(h - 1) * nw + x]);
                for c in 0..4 {
                    acc[c] += p[c] * wq;
                }
            }
            out[y * nw + x] = unpremul(pack([(acc[0] + 8192) >> 14, (acc[1] + 8192) >> 14, (acc[2] + 8192) >> 14, (acc[3] + 8192) >> 14]));
        }
    }
    out
}

/// Every pixel flattened onto opaque `bg` (for formats without alpha).
pub fn flatten(src: &[u32], bg: u32) -> Vec<u32> {
    src.iter().map(|&p| super::raster::flatten_px(p, bg)).collect()
}

/// True if any pixel is not fully opaque.
pub fn has_alpha(src: &[u32]) -> bool {
    src.iter().any(|&p| p >> 24 != 255)
}
