//! Image resampling: area (box) averaging when shrinking an axis, bilinear when
//! enlarging it. Separable, integer-only, and done in premultiplied alpha so
//! transparent pixels don't bleed their (meaningless) colour into the result.

use alloc::vec::Vec;

use super::Image;

/// Per-output-sample taps along one axis: `(first source index, weights)`,
/// weights summing to `total`.
struct Axis {
    taps: Vec<(u32, Vec<u32>)>,
    total: u64,
}

fn axis(src: u32, dst: u32) -> Axis {
    let mut taps = Vec::with_capacity(dst as usize);
    if dst <= src {
        // Box filter: output i covers source [i*src/dst, (i+1)*src/dst). In units
        // of 1/dst source pixels everything is an integer; weights sum to `src`.
        let (s, d) = (src as u64, dst as u64);
        for i in 0..d {
            let (lo, hi) = (i * s, (i + 1) * s);
            let first = lo / d;
            let last = (hi - 1) / d;
            let mut w = Vec::with_capacity((last - first + 1) as usize);
            for j in first..=last {
                let a = lo.max(j * d);
                let b = hi.min((j + 1) * d);
                w.push((b - a) as u32);
            }
            taps.push((first as u32, w));
        }
        Axis { taps, total: s }
    } else {
        // Bilinear with pixel-centre alignment, 16-bit fractions.
        for i in 0..dst as u64 {
            let pos = ((2 * i + 1) * src as u64 * 65536 / (2 * dst as u64)) as i64 - 32768;
            let pos = pos.max(0) as u64;
            let j0 = (pos >> 16).min(src as u64 - 1) as u32;
            let frac = (pos & 0xffff) as u32;
            if j0 + 1 >= src || frac == 0 {
                taps.push((j0, alloc::vec![65536]));
            } else {
                taps.push((j0, alloc::vec![65536 - frac, frac]));
            }
        }
        Axis { taps, total: 65536 }
    }
}

/// Resample `img` to `w`×`h`. Shrinking averages every covered source pixel
/// (no aliasing at any ratio); enlarging interpolates bilinearly.
pub fn scale(img: &Image, w: u32, h: u32) -> Image {
    if w == img.w && h == img.h {
        return img.clone();
    }
    if w == 0 || h == 0 || img.w == 0 || img.h == 0 || img.px.len() < (img.w as usize * img.h as usize) {
        return Image::new(w, h);
    }
    let (sw, sh) = (img.w as usize, img.h as usize);
    let ax = axis(img.w, w);
    let ay = axis(img.h, h);

    // Premultiplied channels: A = a*255, C = c*a (both 0..=65025).
    // Pass 1 (horizontal): sw×sh → w×sh.
    let mut mid: Vec<[u32; 4]> = alloc::vec![[0; 4]; w as usize * sh];
    let half_x = ax.total / 2;
    for y in 0..sh {
        let row = &img.px[y * sw..(y + 1) * sw];
        let out = &mut mid[y * w as usize..(y + 1) * w as usize];
        for (o, (first, ws)) in out.iter_mut().zip(ax.taps.iter()) {
            let mut acc = [0u64; 4];
            for (k, &wt) in ws.iter().enumerate() {
                let p = row[*first as usize + k];
                let a = p >> 24;
                let wt = wt as u64;
                acc[0] += wt * (a * 255) as u64;
                acc[1] += wt * (((p >> 16) & 0xff) * a) as u64;
                acc[2] += wt * (((p >> 8) & 0xff) * a) as u64;
                acc[3] += wt * ((p & 0xff) * a) as u64;
            }
            for c in 0..4 {
                o[c] = ((acc[c] + half_x) / ax.total) as u32;
            }
        }
    }

    // Pass 2 (vertical): w×sh → w×h, then un-premultiply.
    let mut out = Image::new(w, h);
    let half_y = ay.total / 2;
    for (y, (first, ws)) in ay.taps.iter().enumerate() {
        for x in 0..w as usize {
            let mut acc = [0u64; 4];
            for (k, &wt) in ws.iter().enumerate() {
                let m = &mid[(*first as usize + k) * w as usize + x];
                for c in 0..4 {
                    acc[c] += wt as u64 * m[c] as u64;
                }
            }
            let av = (acc[0] + half_y) / ay.total;
            if av == 0 {
                continue;
            }
            let a = ((av + 127) / 255).min(255) as u32;
            let mut px = a << 24;
            for c in 1..4 {
                let v = (acc[c] + half_y) / ay.total;
                let v = ((v * 255 + av / 2) / av).min(255) as u32;
                px |= v << (8 * (3 - c));
            }
            out.px[y * w as usize + x] = px;
        }
    }
    out
}
