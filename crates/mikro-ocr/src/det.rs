//! Text detection pre/post-processing (PaddleOCR "DB" detector).
//!
//! Pre: resize so the longer side is ≤ `max_side` (both sides multiples of
//! 32), composite alpha on white, BGR order, ImageNet mean/std.
//! Post: binarize the probability map, 8-connected components, convex hull,
//! minimum-area rectangle, mean-probability score filter, "unclip" (offset by
//! area·ratio/perimeter), and scale back to source pixels.

use alloc::vec;
use alloc::vec::Vec;
use mikro_image::Image;

use crate::geom::{min_area_rect, Point, Quad};
use crate::Config;

pub(crate) struct DetInput {
    pub w: usize,
    pub h: usize,
    /// CHW, 3 channels.
    pub data: Vec<f32>,
}

/// Detector input size for an image of `w`×`h`.
pub(crate) fn det_size(w: u32, h: u32, max_side: u32) -> (usize, usize) {
    let (w, h) = (w.max(1) as f32, h.max(1) as f32);
    let long = if w > h { w } else { h };
    let ratio = if long > max_side as f32 { max_side as f32 / long } else { 1.0 };
    let r32 = |v: f32| -> usize {
        let n = libm::roundf(v * ratio / 32.0) as usize;
        n.max(1) * 32
    };
    (r32(w), r32(h))
}

#[inline]
pub(crate) fn on_white(p: u32) -> (f32, f32, f32) {
    let a = (p >> 24) as f32 / 255.0;
    let c = |s: u32| ((p >> s) & 0xFF) as f32 * a + 255.0 * (1.0 - a);
    (c(16), c(8), c(0))
}

pub(crate) fn preprocess(img: &Image, max_side: u32) -> DetInput {
    let (w, h) = det_size(img.w, img.h, max_side);
    let scaled;
    let src = if w as u32 == img.w && h as u32 == img.h {
        img
    } else {
        scaled = mikro_image::scale(img, w as u32, h as u32);
        &scaled
    };
    // PaddleOCR feeds OpenCV BGR images; mean/std are applied in that order.
    const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
    const STD: [f32; 3] = [0.229, 0.224, 0.225];
    let n = w * h;
    let mut data = vec![0f32; 3 * n];
    for (i, &p) in src.px.iter().take(n).enumerate() {
        let (r, g, b) = on_white(p);
        data[i] = (b / 255.0 - MEAN[0]) / STD[0];
        data[n + i] = (g / 255.0 - MEAN[1]) / STD[1];
        data[2 * n + i] = (r / 255.0 - MEAN[2]) / STD[2];
    }
    DetInput { w, h, data }
}

/// DB post-processing on a `w`×`h` probability map. Returned quads are in
/// source-image pixels (`src_w`×`src_h`), unordered.
pub(crate) fn boxes_from_prob(
    prob: &[f32],
    w: usize,
    h: usize,
    src_w: u32,
    src_h: u32,
    cfg: &Config,
) -> Vec<Quad> {
    let mut out = Vec::new();
    if prob.len() < w * h || w == 0 || h == 0 {
        return out;
    }
    // 0 = background, 1 = unvisited text pixel, 2 = visited.
    let mut mark: Vec<u8> = prob[..w * h].iter().map(|&p| (p > cfg.det_thresh) as u8).collect();
    let sx = src_w as f32 / w as f32;
    let sy = src_h as f32 / h as f32;
    let mut stack: Vec<u32> = Vec::new();
    let mut pix: Vec<u32> = Vec::new();
    for start in 0..w * h {
        if mark[start] != 1 {
            continue;
        }
        if out.len() >= cfg.max_candidates {
            break;
        }
        // Flood-fill one 8-connected component.
        mark[start] = 2;
        stack.clear();
        pix.clear();
        stack.push(start as u32);
        let mut sum = 0f32;
        while let Some(i) = stack.pop() {
            let i = i as usize;
            pix.push(i as u32);
            sum += prob[i];
            let (x, y) = ((i % w) as isize, (i / w) as isize);
            for dy in -1isize..=1 {
                for dx in -1isize..=1 {
                    let (nx, ny) = (x + dx, y + dy);
                    if nx < 0 || ny < 0 || nx >= w as isize || ny >= h as isize {
                        continue;
                    }
                    let j = ny as usize * w + nx as usize;
                    if mark[j] == 1 {
                        mark[j] = 2;
                        stack.push(j as u32);
                    }
                }
            }
        }
        if pix.len() < 4 {
            continue;
        }
        let score = sum / pix.len() as f32;
        if score < cfg.box_thresh {
            continue;
        }
        // Hull input: per row, the outer corners of the extreme pixels
        // (pixel squares, so 1-px-wide strokes still have area).
        let pts = row_extremes(&pix, w);
        let r = match min_area_rect(&pts) {
            Some(r) => r,
            None => continue,
        };
        if r.short_side() < cfg.min_size {
            continue;
        }
        // Unclip: offset the polygon outward by area·ratio/perimeter. For a
        // rectangle that is "grow every side by d".
        let (a, b) = (r.half_u * 2.0, r.half_v * 2.0);
        let d = a * b * cfg.unclip_ratio / (2.0 * (a + b));
        let r = r.grow(d);
        if r.short_side() < cfg.min_size + 2.0 {
            continue;
        }
        let mut q = r.to_quad();
        for p in q.pts.iter_mut() {
            p.x = (p.x * sx).clamp(0.0, src_w as f32);
            p.y = (p.y * sy).clamp(0.0, src_h as f32);
        }
        q.score = score;
        out.push(q);
    }
    out
}

fn row_extremes(pix: &[u32], w: usize) -> Vec<Point> {
    let (mut y0, mut y1) = (usize::MAX, 0usize);
    for &i in pix {
        let y = i as usize / w;
        y0 = y0.min(y);
        y1 = y1.max(y);
    }
    let rows = y1 - y0 + 1;
    let mut ext = vec![(usize::MAX, 0usize); rows];
    for &i in pix {
        let (x, y) = (i as usize % w, i as usize / w);
        let e = &mut ext[y - y0];
        e.0 = e.0.min(x);
        e.1 = e.1.max(x);
    }
    let mut pts = Vec::with_capacity(rows * 4);
    for (r, &(lo, hi)) in ext.iter().enumerate() {
        if lo == usize::MAX {
            continue;
        }
        let y = (y0 + r) as f32;
        pts.push(Point::new(lo as f32, y));
        pts.push(Point::new(lo as f32, y + 1.0));
        pts.push(Point::new(hi as f32 + 1.0, y));
        pts.push(Point::new(hi as f32 + 1.0, y + 1.0));
    }
    pts
}
