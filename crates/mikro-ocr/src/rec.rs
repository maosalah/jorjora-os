//! Text recognition pre/post-processing (PaddleOCR SVTR + CTC).
//!
//! Pre: warp the line quad to a `height`-pixel strip (rotating very tall
//! crops 90°), BGR, `(v/255 - 0.5) / 0.5`; strips wider than `chunk_width`
//! are split into overlapping chunks that are recognized separately.
//! Post: greedy CTC decode per chunk (keeping each symbol's timestep span),
//! stitch chunks at the middle of their overlap, estimate per-character x
//! extents, re-insert word spaces the model dropped, and for right-to-left
//! models restore logical order (PaddleOCR's `pred_reverse`).

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use mikro_image::Image;

use crate::det::on_white;
use crate::geom::Quad;
use crate::{CharBox, Config, TextLine};

/// A line warped to the recognizer's height: CHW (3 channels), `w` columns.
pub(crate) struct Strip {
    pub w: usize,
    pub h: usize,
    pub data: Vec<f32>,
    /// The quad in reading orientation (rotated if the crop was rotated).
    pub quad: Quad,
    /// Background estimate (normalized B, G, R): median of the top and
    /// bottom rows by luminance.
    pub bg: [f32; 3],
}

pub(crate) fn crop(img: &Image, quad: &Quad, height: usize, max_width: usize) -> Option<Strip> {
    let mut q = *quad;
    let (mut qw, mut qh) = (q.width(), q.height());
    if qw < 1.0 || qh < 1.0 || img.w == 0 || img.h == 0 {
        return None;
    }
    if qh / qw >= 1.5 {
        q = q.rotated();
        core::mem::swap(&mut qw, &mut qh);
    }
    let h = height;
    let w = (libm::ceilf(h as f32 * qw / qh) as usize).clamp(8, max_width.max(8));
    // Supersample when shrinking so thin strokes are not skipped.
    let k = (libm::ceilf(qh / h as f32) as usize).clamp(1, 4);
    let inv = 1.0 / (k * k) as f32;
    let n = w * h;
    let mut data = vec![0f32; 3 * n];
    let (iw, ih) = (img.w as i32, img.h as i32);
    let px = |x: i32, y: i32| -> (f32, f32, f32) {
        let x = x.clamp(0, iw - 1);
        let y = y.clamp(0, ih - 1);
        on_white(img.px[(y * iw + x) as usize])
    };
    for y in 0..h {
        for x in 0..w {
            let (mut r, mut g, mut b) = (0f32, 0f32, 0f32);
            for sy in 0..k {
                for sx in 0..k {
                    let u = (x as f32 + (sx as f32 + 0.5) / k as f32) / w as f32;
                    let v = (y as f32 + (sy as f32 + 0.5) / k as f32) / h as f32;
                    let p = q.map(u, v);
                    // Bilinear sample at pixel centres.
                    let (fx, fy) = (p.x - 0.5, p.y - 0.5);
                    let (x0, y0) = (libm::floorf(fx), libm::floorf(fy));
                    let (ax, ay) = (fx - x0, fy - y0);
                    let (x0, y0) = (x0 as i32, y0 as i32);
                    let c00 = px(x0, y0);
                    let c10 = px(x0 + 1, y0);
                    let c01 = px(x0, y0 + 1);
                    let c11 = px(x0 + 1, y0 + 1);
                    let bl = |a: f32, b: f32, c: f32, d: f32| (a * (1.0 - ax) + b * ax) * (1.0 - ay) + (c * (1.0 - ax) + d * ax) * ay;
                    r += bl(c00.0, c10.0, c01.0, c11.0);
                    g += bl(c00.1, c10.1, c01.1, c11.1);
                    b += bl(c00.2, c10.2, c01.2, c11.2);
                }
            }
            let i = y * w + x;
            data[i] = (b * inv / 255.0 - 0.5) / 0.5;
            data[n + i] = (g * inv / 255.0 - 0.5) / 0.5;
            data[2 * n + i] = (r * inv / 255.0 - 0.5) / 0.5;
        }
    }
    let mut border: Vec<(f32, usize)> = Vec::with_capacity(2 * w);
    for &y in &[0, h - 1] {
        for x in 0..w {
            let i = y * w + x;
            border.push((data[i] + data[n + i] + data[2 * n + i], i));
        }
    }
    border.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(core::cmp::Ordering::Equal));
    let bi = border[border.len() / 2].1;
    let bg = [data[bi], data[n + bi], data[2 * n + bi]];
    Some(Strip { w, h, data, quad: q, bg })
}

/// Column ranges `(start, width)` covering `0..w` in chunks of at most
/// `chunk` columns overlapping by `overlap` (used for work estimates, and as
/// the fallback when a line has no usable blank columns).
pub(crate) fn plan_chunks(w: usize, chunk: usize, overlap: usize) -> Vec<(usize, usize)> {
    let chunk = chunk.max(16);
    let overlap = overlap.min(chunk / 2);
    if w <= chunk {
        return vec![(0, w)];
    }
    let stride = chunk - overlap;
    let n = (w - overlap + stride - 1) / stride; // chunks needed
    let mut v = Vec::with_capacity(n);
    for i in 0..n {
        let s = (i * stride).min(w - chunk);
        v.push((s, chunk));
        if s + chunk >= w {
            break;
        }
    }
    v
}

/// How a chunk connects to the next one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Join {
    /// The pair is split in the blank column run `a..b` (no glyph is cut);
    /// both chunks extend `context` px past its middle so the recognizer
    /// sees the neighbouring glyphs.
    Gap { a: usize, b: usize },
    /// No blank run found: the next chunk overlaps this one; stitched at
    /// [`cut_point`].
    Overlap,
    /// Last chunk.
    End,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Chunk {
    pub start: usize,
    pub width: usize,
    pub join: Join,
}

/// Columns with no ink: every pixel within `thr` (normalized luminance) of
/// the background.
fn blank_columns(st: &Strip) -> Vec<bool> {
    let (w, h, n) = (st.w, st.h, st.w * st.h);
    let bg = st.bg[0] + st.bg[1] + st.bg[2];
    let thr = 3.0 * 0.3; // ~38/255 per channel
    let mut v = vec![true; w];
    for y in 0..h {
        for (x, b) in v.iter_mut().enumerate() {
            if *b {
                let i = y * w + x;
                let l = st.data[i] + st.data[n + i] + st.data[2 * n + i];
                if (l - bg).abs() > thr {
                    *b = false;
                }
            }
        }
    }
    v
}

/// Split a strip into recognizer chunks of at most `chunk` columns. Each
/// split goes through a blank column run (word gaps preferred, rightmost in
/// the chunk's right half) with `context` px of overlap on either side, so
/// no glyph is ever cut and stitching is exact. Lines without such a run
/// (dense text, busy backgrounds) fall back to `overlap`-px overlapping
/// chunks stitched by [`cut_point`].
pub(crate) fn plan(st: &Strip, chunk: usize, overlap: usize, context: usize) -> Vec<Chunk> {
    let w = st.w;
    let chunk = chunk.max(64);
    if w <= chunk {
        return vec![Chunk { start: 0, width: w, join: Join::End }];
    }
    let overlap = overlap.min(chunk / 2);
    let context = context.min(chunk / 4);
    let blank = blank_columns(st);
    let word_gap = ((st.h as f32 * 0.18) as usize).max(3);
    let mut v = Vec::new();
    let mut s = 0usize;
    while w - s > chunk {
        let (lo, hi) = (s + chunk / 2, s + chunk - context);
        // Blank runs fully inside lo..hi; keep the rightmost of each kind.
        let (mut word, mut any): (Option<(usize, usize)>, Option<(usize, usize)>) = (None, None);
        let mut x = lo;
        while x < hi {
            if !blank[x] {
                x += 1;
                continue;
            }
            let a = x;
            while x < hi && blank[x] {
                x += 1;
            }
            if x - a >= word_gap {
                word = Some((a, x));
            }
            if x - a >= 2 {
                any = Some((a, x));
            }
        }
        if let Some((a, b)) = word.or(any) {
            let c = (a + b) / 2;
            v.push(Chunk { start: s, width: (c + context).min(w) - s, join: Join::Gap { a, b } });
            s = c - context.min(c);
        } else {
            v.push(Chunk { start: s, width: chunk, join: Join::Overlap });
            s += chunk - overlap;
        }
    }
    v.push(Chunk { start: s, width: w - s, join: Join::End });
    v
}

/// Chunk `ci` as recognizer input, right-padded with background to a
/// multiple of 8 columns (one timestep per 8 px). Returns the data, the
/// padded width and the strip x of input column 0.
pub(crate) fn chunk_input(st: &Strip, chunks: &[Chunk], ci: usize) -> (Vec<f32>, usize, f32) {
    let c = chunks[ci];
    let pw = (c.width + 7) / 8 * 8;
    let (h, n) = (st.h, st.h * st.w);
    let mut out = vec![0f32; 3 * h * pw];
    for ch in 0..3 {
        let plane = &mut out[ch * h * pw..(ch + 1) * h * pw];
        plane.iter_mut().for_each(|v| *v = st.bg[ch]);
        for y in 0..h {
            let src = &st.data[ch * n + y * st.w + c.start..ch * n + y * st.w + c.start + c.width];
            plane[y * pw..y * pw + c.width].copy_from_slice(src);
        }
    }
    (out, pw, c.start as f32)
}

/// One decoded symbol: class index, its x centre in strip pixels, and the
/// probability of its strongest timestep.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Emit {
    pub class: u32,
    pub x: f32,
    pub p: f32,
}

/// Greedy CTC decode of `[t, classes]` probabilities (blank = class 0).
/// `px_per_step` converts timesteps to pixels, `x0` is the chunk's offset.
///
/// Word spaces: the models often let a word gap decode as plain blanks while
/// still giving the space class a small probability there. If a blank run
/// between two symbols peaks above `space_p` on any class in `spaces`, a
/// space is emitted at that peak (class `spaces[0]`).
pub fn ctc_greedy(probs: &[f32], classes: usize, px_per_step: f32, x0: f32, spaces: &[u32], space_p: f32) -> Vec<Emit> {
    let t = if classes == 0 { 0 } else { probs.len() / classes };
    let mut out: Vec<Emit> = Vec::new();
    let mut prev = 0u32;
    let mut run_start = 0usize;
    // Strongest space evidence in the current blank run: (prob, timestep).
    let mut gap: (f32, usize) = (0.0, 0);
    for ti in 0..t {
        let row = &probs[ti * classes..(ti + 1) * classes];
        let (mut bi, mut bv) = (0usize, f32::MIN);
        for (i, &v) in row.iter().enumerate() {
            if v > bv {
                bv = v;
                bi = i;
            }
        }
        let bi = bi as u32;
        if bi == 0 {
            for &s in spaces {
                let p = row.get(s as usize).copied().unwrap_or(0.0);
                if p > gap.0 {
                    gap = (p, ti);
                }
            }
        } else if bi == prev {
            // Repeat of the current symbol: widen its span.
            if let Some(e) = out.last_mut() {
                e.x = x0 + (run_start as f32 + (ti + 1) as f32) * 0.5 * px_per_step;
                e.p = e.p.max(bv);
            }
        } else {
            let is_space = spaces.contains(&bi);
            if !is_space && gap.0 > space_p && !spaces.is_empty() {
                if let Some(l) = out.last() {
                    if !spaces.contains(&l.class) {
                        out.push(Emit { class: spaces[0], x: x0 + (gap.1 as f32 + 0.5) * px_per_step, p: 1.0 - gap.0 });
                    }
                }
            }
            run_start = ti;
            out.push(Emit { class: bi, x: x0 + (ti as f32 + 0.5) * px_per_step, p: bv });
        }
        if bi != 0 {
            gap = (0.0, 0);
        }
        prev = bi;
    }
    out
}

/// Where to cut between chunk `a` (emissions `ea`, columns ending at
/// `a_end`) and the next chunk starting at `b_start`. Glyphs closer than
/// `margin` to a chunk edge may be clipped by it, so the cut is placed in the
/// zone both chunks see fully, at the widest gap between `a`'s symbols there.
pub fn cut_point(ea: &[Emit], b_start: f32, a_end: f32, margin: f32) -> f32 {
    let (mut z0, mut z1) = (b_start + margin, a_end - margin);
    if z0 > z1 {
        let m = (b_start + a_end) * 0.5;
        z0 = m;
        z1 = m;
    }
    // Prefer the widest gap whose middle lies in the zone (the cut is then
    // at least half a gap from both neighbours); else the widest gap that
    // merely reaches into it, clamped.
    let mut best = ((z0 + z1) * 0.5, -1.0f32, false);
    for w in ea.windows(2) {
        let (x0, x1) = (w[0].x, w[1].x);
        if x1 < z0 || x0 > z1 {
            continue;
        }
        let mid = (x0 + x1) * 0.5;
        let inside = mid >= z0 && mid <= z1;
        let gap = x1 - x0;
        if (inside && !best.2) || (inside == best.2 && gap > best.1) {
            best = (mid.clamp(z0, z1), gap, inside);
        }
    }
    best.0
}

/// Stitch per-chunk emissions. At a gap join both chunks are cut at the
/// middle of the blank run `a..b`; a space either chunk decoded inside the
/// run (± `slack`) becomes exactly one space at the cut. At an overlap join
/// the cut is [`cut_point`] (`margin` = unreliable edge width), and a symbol
/// right after it that duplicates the last kept one (same class within
/// `dup_dist`) is dropped.
pub fn merge_chunks(chunks: &[Chunk], emits: &[Vec<Emit>], margin: f32, dup_dist: f32, slack: f32, spaces: &[u32]) -> Vec<Emit> {
    let is_sp = |e: &Emit| spaces.contains(&e.class);
    let gap_of = |j: Join| match j {
        Join::Gap { a, b } => Some((a as f32, b as f32)),
        _ => None,
    };
    // Cut position after each chunk.
    let cuts: Vec<f32> = (0..chunks.len())
        .map(|i| match chunks[i].join {
            Join::Gap { a, b } => (a + b) as f32 * 0.5,
            Join::Overlap if i + 1 < chunks.len() => {
                cut_point(&emits[i], chunks[i + 1].start as f32, (chunks[i].start + chunks[i].width) as f32, margin)
            }
            _ => f32::MAX,
        })
        .collect();
    let mut out: Vec<Emit> = Vec::new();
    let mut pending_space = false;
    for (i, e) in emits.iter().enumerate().take(chunks.len()) {
        let lo = if i == 0 { f32::MIN } else { cuts[i - 1] };
        let hi = cuts[i];
        let prev_gap = if i == 0 { None } else { gap_of(chunks[i - 1].join) };
        let this_gap = gap_of(chunks[i].join);
        if let Some((a, b)) = prev_gap {
            let sp = pending_space || e.iter().any(|m| is_sp(m) && m.x >= a - slack && m.x <= b + slack);
            if sp && !spaces.is_empty() && out.last().map_or(false, |l| !is_sp(l)) {
                out.push(Emit { class: spaces[0], x: lo, p: 1.0 });
            }
        }
        let after_overlap = i > 0 && chunks[i - 1].join == Join::Overlap;
        let mut leading = after_overlap;
        for &m in e.iter().filter(|m| m.x >= lo && m.x < hi) {
            if is_sp(&m) {
                if prev_gap.map_or(false, |(_, b)| m.x <= b + slack) || this_gap.map_or(false, |(a, _)| m.x >= a - slack) {
                    continue;
                }
            }
            if leading {
                if let Some(last) = out.last() {
                    if last.class == m.class && m.x - last.x < dup_dist {
                        continue;
                    }
                }
            }
            leading = false;
            out.push(m);
        }
        pending_space = this_gap.map_or(false, |(a, b)| e.iter().any(|m| is_sp(m) && m.x >= a - slack && m.x <= b + slack));
    }
    out
}

/// Character table: index 0 = CTC blank, then the dictionary lines, then a
/// trailing space (PaddleOCR `use_space_char`).
pub(crate) fn class_str(table: &[String], class: u32) -> &str {
    table.get(class as usize).map(|s| s.as_str()).unwrap_or("")
}

fn is_sentence_punct(s: &str) -> bool {
    matches!(s, "." | "," | ";" | ":" | "!" | "?" | ")" | "]" | "}" | "\"" | "'" | "»" | "،" | "؛" | "؟")
}

fn is_digit(s: &str) -> bool {
    s.chars().next().map_or(false, |c| c.is_ascii_digit())
}

fn is_word_char(s: &str) -> bool {
    s.chars().next().map_or(false, |c| c.is_alphanumeric() || matches!(c, '(' | '"' | '\'' | '«' | '['))
}

/// Pieces in visual (left-to-right) order: text + x extent in strip pixels.
pub(crate) struct Piece {
    pub s: String,
    pub x0: f32,
    pub x1: f32,
    pub p: f32,
}

/// Turn emissions into visual-order pieces with x extents, inserting the
/// spaces the English model tends to drop after punctuation.
pub(crate) fn assemble(emits: &[Emit], table: &[String], strip_w: f32, strip_h: f32, cfg: &Config) -> Vec<Piece> {
    let n = emits.len();
    let mut out: Vec<Piece> = Vec::with_capacity(n + 4);
    for i in 0..n {
        let x = emits[i].x;
        let left = if i == 0 {
            let half = if n > 1 { (emits[1].x - x) * 0.5 } else { strip_h * 0.3 };
            (x - half.min(strip_h * 0.4)).max(0.0)
        } else {
            (emits[i - 1].x + x) * 0.5
        };
        let right = if i + 1 == n {
            let half = if n > 1 { (x - emits[i - 1].x) * 0.5 } else { strip_h * 0.3 };
            (x + half.min(strip_h * 0.4)).min(strip_w)
        } else {
            (emits[i + 1].x + x) * 0.5
        };
        let s = class_str(table, emits[i].class);
        if cfg.insert_spaces && i > 0 {
            let prev = class_str(table, emits[i - 1].class);
            let gap = x - emits[i - 1].x;
            // Not inside numbers ("1,234.56").
            let before = if i >= 2 { class_str(table, emits[i - 2].class) } else { "" };
            let numeric = is_digit(s) && is_digit(before) && matches!(prev, "." | "," | ":");
            if is_sentence_punct(prev) && is_word_char(s) && !numeric && gap > cfg.space_gap * strip_h {
                // Give the punctuation and the next glyph a nominal half
                // width; the space takes the rest of the gap.
                let half = (gap * 0.5).min(strip_h * 0.2);
                let px = emits[i - 1].x;
                if let Some(l) = out.last_mut() {
                    l.x1 = px + half;
                }
                out.push(Piece { s: String::from(" "), x0: px + half, x1: x - half, p: emits[i].p });
                out.push(Piece { s: String::from(s), x0: x - half, x1: right, p: emits[i].p });
                continue;
            }
        }
        out.push(Piece { s: String::from(s), x0: left, x1: right, p: emits[i].p });
    }
    // Collapse runs of spaces and trim.
    let mut v: Vec<Piece> = Vec::with_capacity(out.len());
    for p in out {
        let sp = p.s == " ";
        if sp && (v.is_empty() || v.last().map_or(false, |l: &Piece| l.s == " ")) {
            continue;
        }
        v.push(p);
    }
    while v.last().map_or(false, |l| l.s == " ") {
        v.pop();
    }
    v
}

/// PaddleOCR `pred_reverse`: the recognizer reads right-to-left scripts in
/// visual order; restore logical order while keeping runs of Latin letters,
/// digits and `[ :*./%+-]` in their visual order.
pub(crate) fn reverse_rtl(pieces: Vec<Piece>) -> Vec<Piece> {
    let latin = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | ':' | '*' | '.' | '/' | '%' | '+' | '-'));
    let mut groups: Vec<Vec<Piece>> = Vec::new();
    let mut cur: Vec<Piece> = Vec::new();
    for p in pieces {
        if latin(&p.s) {
            cur.push(p);
        } else {
            if !cur.is_empty() {
                groups.push(core::mem::take(&mut cur));
            }
            groups.push(vec![p]);
        }
    }
    if !cur.is_empty() {
        groups.push(cur);
    }
    groups.into_iter().rev().flatten().collect()
}

pub(crate) fn is_rtl_char(c: char) -> bool {
    matches!(c as u32, 0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF)
}

/// Build the final line from logical-order pieces.
pub(crate) fn finish_line(pieces: Vec<Piece>, quad: &Quad, strip_w: f32) -> Option<TextLine> {
    if pieces.is_empty() {
        return None;
    }
    let mut text = String::new();
    let mut chars = Vec::new();
    let mut psum = 0f32;
    let mut pn = 0usize;
    let mut rtl_n = 0usize;
    let mut ltr_n = 0usize;
    for p in &pieces {
        if p.s != " " {
            psum += p.p;
            pn += 1;
        }
        let ncs = p.s.chars().count().max(1) as f32;
        for (k, c) in p.s.chars().enumerate() {
            if is_rtl_char(c) {
                rtl_n += 1;
            } else if c.is_alphabetic() {
                ltr_n += 1;
            }
            // Multi-char dictionary entries share their piece's extent.
            let a = p.x0 + (p.x1 - p.x0) * k as f32 / ncs;
            let b = p.x0 + (p.x1 - p.x0) * (k + 1) as f32 / ncs;
            chars.push(CharBox {
                byte: text.len() as u32,
                ch: c,
                quad: quad.span((a / strip_w).clamp(0.0, 1.0), (b / strip_w).clamp(0.0, 1.0)),
            });
            text.push(c);
        }
    }
    if pn == 0 {
        return None;
    }
    Some(TextLine { text, conf: psum / pn as f32, quad: *quad, rtl: rtl_n > ltr_n, chars })
}
