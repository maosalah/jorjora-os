//! Minimal SVG renderer: a tiny XML scanner + shape/path parser + an
//! anti-aliased rasterizer (3× supersample → box downsample). Supports rect,
//! circle, ellipse, line, polyline, polygon, and path (M/L/H/V/C/Q/Z); solid
//! fill + stroke with named / #hex colors; viewBox→viewport scaling.
//! Deferred: gradients, text, transforms beyond viewBox, CSS, clipping, arcs.

use alloc::string::String;
use alloc::vec::Vec;

use super::{Image, ImageError};

const SS: u32 = 3; // supersampling factor for anti-aliasing

// no_std core lacks f32 sqrt/abs/ceil/max/min — small helpers instead.
#[inline]
fn fabs(x: f32) -> f32 { if x < 0.0 { -x } else { x } }
#[inline]
fn fmax(a: f32, b: f32) -> f32 { if a > b { a } else { b } }
#[inline]
fn fmin(a: f32, b: f32) -> f32 { if a < b { a } else { b } }
#[inline]
fn ceil_i(x: f32) -> i32 {
    let t = x as i32;
    if x > t as f32 { t + 1 } else { t }
}

#[derive(Clone, Copy)]
struct Paint {
    fill: Option<u32>,
    stroke: Option<u32>,
    stroke_w: f32,
}

struct Shape {
    subpaths: Vec<Vec<(f32, f32)>>,
    paint: Paint,
    closed: bool,
}

/// Decode at the SVG's intrinsic size (from `width`/`viewBox`).
pub fn decode(b: &[u8]) -> Result<Image, ImageError> {
    decode_opt(b, 0)
}

/// Decode rasterized to a fixed `side`×`side` box (overrides the intrinsic
/// size). Used for icon sheets so a 1024-viewBox glyph doesn't rasterize into a
/// multi-megabyte buffer.
pub fn decode_size(b: &[u8], side: u32) -> Result<Image, ImageError> {
    decode_opt(b, side)
}

fn decode_opt(b: &[u8], force: u32) -> Result<Image, ImageError> {
    let text = core::str::from_utf8(b).map_err(|_| ImageError::Corrupt)?;
    let mut vb = (0f32, 0f32, 0f32, 0f32);
    let mut out_w = 0f32;
    let mut out_h = 0f32;
    let mut shapes: Vec<Shape> = Vec::new();

    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let start = i + 1;
        let mut j = start;
        while j < bytes.len() && bytes[j] != b'>' {
            j += 1;
        }
        let tag = &text[start..j.min(bytes.len())];
        i = j + 1;
        if tag.starts_with('/') || tag.starts_with('!') || tag.starts_with('?') {
            continue;
        }
        let name = tag.split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or("");
        let attrs = parse_attrs(tag);

        match name {
            "svg" => {
                if let Some(v) = attrs_get(&attrs, "viewBox") {
                    let nums = parse_nums(v);
                    if nums.len() == 4 {
                        vb = (nums[0], nums[1], nums[2], nums[3]);
                    }
                }
                if let Some(v) = attrs_get(&attrs, "width") {
                    out_w = parse_len(v);
                }
                if let Some(v) = attrs_get(&attrs, "height") {
                    out_h = parse_len(v);
                }
            }
            "rect" => {
                let x = num_attr(&attrs, "x");
                let y = num_attr(&attrs, "y");
                let w = num_attr(&attrs, "width");
                let h = num_attr(&attrs, "height");
                let pts = alloc::vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h)];
                shapes.push(Shape { subpaths: alloc::vec![pts], paint: parse_paint(&attrs), closed: true });
            }
            "circle" => {
                let cx = num_attr(&attrs, "cx");
                let cy = num_attr(&attrs, "cy");
                let r = num_attr(&attrs, "r");
                shapes.push(Shape { subpaths: alloc::vec![ellipse_pts(cx, cy, r, r)], paint: parse_paint(&attrs), closed: true });
            }
            "ellipse" => {
                let cx = num_attr(&attrs, "cx");
                let cy = num_attr(&attrs, "cy");
                let rx = num_attr(&attrs, "rx");
                let ry = num_attr(&attrs, "ry");
                shapes.push(Shape { subpaths: alloc::vec![ellipse_pts(cx, cy, rx, ry)], paint: parse_paint(&attrs), closed: true });
            }
            "line" => {
                let p = alloc::vec![
                    (num_attr(&attrs, "x1"), num_attr(&attrs, "y1")),
                    (num_attr(&attrs, "x2"), num_attr(&attrs, "y2")),
                ];
                shapes.push(Shape { subpaths: alloc::vec![p], paint: parse_paint(&attrs), closed: false });
            }
            "polyline" | "polygon" => {
                if let Some(v) = attrs_get(&attrs, "points") {
                    let nums = parse_nums(v);
                    let mut pts = Vec::new();
                    let mut k = 0;
                    while k + 1 < nums.len() {
                        pts.push((nums[k], nums[k + 1]));
                        k += 2;
                    }
                    shapes.push(Shape { subpaths: alloc::vec![pts], paint: parse_paint(&attrs), closed: name == "polygon" });
                }
            }
            "path" => {
                if let Some(d) = attrs_get(&attrs, "d") {
                    let (subs, closed) = parse_path(d);
                    if !subs.is_empty() {
                        shapes.push(Shape { subpaths: subs, paint: parse_paint(&attrs), closed });
                    }
                }
            }
            _ => {}
        }
    }

    if force > 0 {
        out_w = force as f32;
        out_h = force as f32;
    }
    if out_w <= 0.0 {
        out_w = if vb.2 > 0.0 { vb.2 } else { 64.0 };
    }
    if out_h <= 0.0 {
        out_h = if vb.3 > 0.0 { vb.3 } else { 64.0 };
    }
    let ow = (out_w as u32).clamp(1, 1024);
    let oh = (out_h as u32).clamp(1, 1024);

    let (sx, sy, tx, ty) = if vb.2 > 0.0 && vb.3 > 0.0 {
        (out_w / vb.2, out_h / vb.3, -vb.0, -vb.1)
    } else {
        (1.0, 1.0, 0.0, 0.0)
    };
    let ssf = SS as f32;
    let bw = ow * SS;
    let bh = oh * SS;
    let mut acc: Vec<u32> = alloc::vec![0u32; (bw * bh) as usize];

    let to_dev = |p: (f32, f32)| -> (f32, f32) {
        (((p.0 + tx) * sx) * ssf, ((p.1 + ty) * sy) * ssf)
    };

    for sh in &shapes {
        let dev: Vec<Vec<(f32, f32)>> =
            sh.subpaths.iter().map(|sp| sp.iter().map(|&p| to_dev(p)).collect()).collect();
        if let Some(fill) = sh.paint.fill {
            fill_polys(&mut acc, bw, bh, &dev, fill);
        }
        if let Some(stroke) = sh.paint.stroke {
            let hw = fmax(sh.paint.stroke_w, 0.5) * sx * ssf * 0.5;
            for sp in &dev {
                stroke_path(&mut acc, bw, bh, sp, sh.closed, stroke, fmax(hw, 0.5));
            }
        }
    }

    // Downsample SS×SS → coverage-alpha output.
    let mut img = Image::new(ow, oh);
    let n = (SS * SS) as u32;
    for y in 0..oh {
        for x in 0..ow {
            let (mut sa, mut sr, mut sg, mut sb) = (0u32, 0u32, 0u32, 0u32);
            for dy in 0..SS {
                for dx in 0..SS {
                    let p = acc[((y * SS + dy) * bw + (x * SS + dx)) as usize];
                    let a = (p >> 24) & 0xff;
                    if a != 0 {
                        sa += a;
                        sr += ((p >> 16) & 0xff) * a;
                        sg += ((p >> 8) & 0xff) * a;
                        sb += (p & 0xff) * a;
                    }
                }
            }
            let argb = if sa == 0 {
                0
            } else {
                ((sa / n) << 24) | ((sr / sa) << 16) | ((sg / sa) << 8) | (sb / sa)
            };
            img.px[(y * ow + x) as usize] = argb;
        }
    }
    Ok(img)
}

/// Even-odd scanline fill of subpaths.
fn fill_polys(acc: &mut [u32], bw: u32, bh: u32, polys: &[Vec<(f32, f32)>], color: u32) {
    let argb = 0xff00_0000 | (color & 0x00ff_ffff);
    for y in 0..bh {
        let yc = y as f32 + 0.5;
        let mut xs: Vec<f32> = Vec::new();
        for poly in polys {
            let n = poly.len();
            if n < 2 {
                continue;
            }
            for k in 0..n {
                let (x0, y0) = poly[k];
                let (x1, y1) = poly[(k + 1) % n];
                if (y0 <= yc && y1 > yc) || (y1 <= yc && y0 > yc) {
                    let t = (yc - y0) / (y1 - y0);
                    xs.push(x0 + t * (x1 - x0));
                }
            }
        }
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(core::cmp::Ordering::Equal));
        let mut k = 0;
        while k + 1 < xs.len() {
            let x0 = fmax(xs[k], 0.0) as i32;
            let x1 = fmin(xs[k + 1], bw as f32) as i32;
            for x in x0..x1 {
                if x >= 0 && (x as u32) < bw {
                    acc[(y * bw + x as u32) as usize] = argb;
                }
            }
            k += 2;
        }
    }
}

/// Stroke a polyline by stamping a disk of half-width `hw` along each segment.
fn stroke_path(acc: &mut [u32], bw: u32, bh: u32, pts: &[(f32, f32)], closed: bool, color: u32, hw: f32) {
    let argb = 0xff00_0000 | (color & 0x00ff_ffff);
    if pts.len() < 2 {
        return;
    }
    let segs = if closed { pts.len() } else { pts.len() - 1 };
    let r = ceil_i(hw);
    for s in 0..segs {
        let (ax, ay) = pts[s];
        let (bx, by) = pts[(s + 1) % pts.len()];
        // Chebyshev step count (no sqrt needed).
        let steps = fmax(fabs(bx - ax), fabs(by - ay)) as i32 + 1;
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let cx = ax + (bx - ax) * t;
            let cy = ay + (by - ay) * t;
            let (px, py) = (cx as i32, cy as i32);
            for dy in -r..=r {
                for dx in -r..=r {
                    let x = px + dx;
                    let y = py + dy;
                    if x >= 0 && y >= 0 && (x as u32) < bw && (y as u32) < bh {
                        let ddx = x as f32 + 0.5 - cx;
                        let ddy = y as f32 + 0.5 - cy;
                        if ddx * ddx + ddy * ddy <= hw * hw {
                            acc[(y as u32 * bw + x as u32) as usize] = argb;
                        }
                    }
                }
            }
        }
    }
}

fn ellipse_pts(cx: f32, cy: f32, rx: f32, ry: f32) -> Vec<(f32, f32)> {
    let mut v = Vec::new();
    let steps = 48;
    for i in 0..steps {
        let a = (i as f32) * 6.2831853 / steps as f32;
        v.push((cx + rx * cos(a), cy + ry * sin(a)));
    }
    v
}

// ── Path parsing ─────────────────────────────────────────────────────────────
fn parse_path(d: &str) -> (Vec<Vec<(f32, f32)>>, bool) {
    let mut subs: Vec<Vec<(f32, f32)>> = Vec::new();
    let mut cur: Vec<(f32, f32)> = Vec::new();
    let mut closed = false;
    let (mut x, mut y) = (0f32, 0f32);
    let (mut sx, mut sy) = (0f32, 0f32);
    let toks = tokenize_path(d);
    let mut i = 0;
    let mut cmd = b' ';
    while i < toks.len() {
        match toks[i] {
            Tok::Cmd(c) => {
                cmd = c;
                i += 1;
                if c == b'Z' || c == b'z' {
                    closed = true;
                    if !cur.is_empty() {
                        subs.push(core::mem::take(&mut cur));
                    }
                    x = sx;
                    y = sy;
                }
            }
            Tok::Num(_) => {
                let rel = cmd.is_ascii_lowercase();
                match cmd.to_ascii_uppercase() {
                    b'M' => {
                        let nx = take(&toks, &mut i);
                        let ny = take(&toks, &mut i);
                        x = if rel { x + nx } else { nx };
                        y = if rel { y + ny } else { ny };
                        if !cur.is_empty() {
                            subs.push(core::mem::take(&mut cur));
                        }
                        sx = x;
                        sy = y;
                        cur.push((x, y));
                        cmd = if rel { b'l' } else { b'L' };
                    }
                    b'L' => {
                        let nx = take(&toks, &mut i);
                        let ny = take(&toks, &mut i);
                        x = if rel { x + nx } else { nx };
                        y = if rel { y + ny } else { ny };
                        cur.push((x, y));
                    }
                    b'H' => {
                        let nx = take(&toks, &mut i);
                        x = if rel { x + nx } else { nx };
                        cur.push((x, y));
                    }
                    b'V' => {
                        let ny = take(&toks, &mut i);
                        y = if rel { y + ny } else { ny };
                        cur.push((x, y));
                    }
                    b'C' => {
                        let mut c1 = (take(&toks, &mut i), take(&toks, &mut i));
                        let mut c2 = (take(&toks, &mut i), take(&toks, &mut i));
                        let mut e = (take(&toks, &mut i), take(&toks, &mut i));
                        if rel {
                            c1 = (x + c1.0, y + c1.1);
                            c2 = (x + c2.0, y + c2.1);
                            e = (x + e.0, y + e.1);
                        }
                        flatten_cubic((x, y), c1, c2, e, &mut cur);
                        x = e.0;
                        y = e.1;
                    }
                    b'Q' => {
                        let mut c1 = (take(&toks, &mut i), take(&toks, &mut i));
                        let mut e = (take(&toks, &mut i), take(&toks, &mut i));
                        if rel {
                            c1 = (x + c1.0, y + c1.1);
                            e = (x + e.0, y + e.1);
                        }
                        flatten_quad((x, y), c1, e, &mut cur);
                        x = e.0;
                        y = e.1;
                    }
                    b'A' => {
                        // Elliptical arc: rx ry x-rot large-arc sweep x y.
                        let rx = take(&toks, &mut i);
                        let ry = take(&toks, &mut i);
                        let rot = take(&toks, &mut i);
                        let large = take(&toks, &mut i) != 0.0;
                        let sweep = take(&toks, &mut i) != 0.0;
                        let mut e = (take(&toks, &mut i), take(&toks, &mut i));
                        if rel {
                            e = (x + e.0, y + e.1);
                        }
                        flatten_arc((x, y), rx, ry, rot, large, sweep, e, &mut cur);
                        x = e.0;
                        y = e.1;
                    }
                    _ => {
                        i += 1; // skip any other unsupported command arg
                    }
                }
            }
        }
    }
    if !cur.is_empty() {
        subs.push(cur);
    }
    (subs, closed)
}

fn flatten_cubic(p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), p3: (f32, f32), out: &mut Vec<(f32, f32)>) {
    let n = 16;
    for i in 1..=n {
        let t = i as f32 / n as f32;
        let mt = 1.0 - t;
        let a = mt * mt * mt;
        let b = 3.0 * mt * mt * t;
        let c = 3.0 * mt * t * t;
        let dd = t * t * t;
        out.push((a * p0.0 + b * p1.0 + c * p2.0 + dd * p3.0, a * p0.1 + b * p1.1 + c * p2.1 + dd * p3.1));
    }
}

// ── f32 transcendentals (core has none in no_std) ────────────────────────────
const PI: f32 = 3.14159265358979;

fn fsqrt(x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    let mut g = if x > 1.0 { x } else { 1.0 };
    let mut k = 0;
    while k < 24 {
        g = 0.5 * (g + x / g);
        k += 1;
    }
    g
}

fn fsin(mut x: f32) -> f32 {
    while x > PI {
        x -= 2.0 * PI;
    }
    while x < -PI {
        x += 2.0 * PI;
    }
    let x2 = x * x;
    // Factored Taylor through x^9 — accurate over [-PI, PI].
    x * (1.0 - x2 / 6.0 * (1.0 - x2 / 20.0 * (1.0 - x2 / 42.0 * (1.0 - x2 / 72.0))))
}

fn fcos(x: f32) -> f32 {
    fsin(x + PI / 2.0)
}

fn fatan2(y: f32, x: f32) -> f32 {
    if x == 0.0 && y == 0.0 {
        return 0.0;
    }
    let (ax, ay) = (fabs(x), fabs(y));
    let a = fmin(ax, ay) / fmax(ax, ay);
    let s = a * a;
    let mut r = ((-0.046_496_47 * s + 0.159_314_22) * s - 0.327_622_77) * s * a + a;
    if ay > ax {
        r = PI / 2.0 - r;
    }
    if x < 0.0 {
        r = PI - r;
    }
    if y < 0.0 {
        r = -r;
    }
    r
}

fn facos(x: f32) -> f32 {
    let x = fmax(-1.0, fmin(1.0, x));
    fatan2(fsqrt(1.0 - x * x), x)
}

/// Flatten an SVG elliptical arc (endpoint parametrization) into line segments,
/// per the SVG spec's endpoint-to-center conversion.
fn flatten_arc(
    p0: (f32, f32),
    mut rx: f32,
    mut ry: f32,
    phi_deg: f32,
    large: bool,
    sweep: bool,
    p1: (f32, f32),
    out: &mut Vec<(f32, f32)>,
) {
    rx = fabs(rx);
    ry = fabs(ry);
    if rx < 1e-3 || ry < 1e-3 || (p0.0 == p1.0 && p0.1 == p1.1) {
        out.push(p1);
        return;
    }
    let phi = phi_deg * PI / 180.0;
    let (cp, sp) = (fcos(phi), fsin(phi));
    let dx = (p0.0 - p1.0) / 2.0;
    let dy = (p0.1 - p1.1) / 2.0;
    let x1p = cp * dx + sp * dy;
    let y1p = -sp * dx + cp * dy;
    // Scale radii up if they're too small to span the endpoints.
    let lam = x1p * x1p / (rx * rx) + y1p * y1p / (ry * ry);
    if lam > 1.0 {
        let s = fsqrt(lam);
        rx *= s;
        ry *= s;
    }
    let num = rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p;
    let den = rx * rx * y1p * y1p + ry * ry * x1p * x1p;
    let mut co = fsqrt(fmax(0.0, num / den));
    if large == sweep {
        co = -co;
    }
    let cxp = co * rx * y1p / ry;
    let cyp = -co * ry * x1p / rx;
    let cx = cp * cxp - sp * cyp + (p0.0 + p1.0) / 2.0;
    let cy = sp * cxp + cp * cyp + (p0.1 + p1.1) / 2.0;
    let ang = |ux: f32, uy: f32, vx: f32, vy: f32| -> f32 {
        let dot = ux * vx + uy * vy;
        let len = fsqrt((ux * ux + uy * uy) * (vx * vx + vy * vy));
        let mut a = facos(if len == 0.0 { 1.0 } else { dot / len });
        if ux * vy - uy * vx < 0.0 {
            a = -a;
        }
        a
    };
    let ux = (x1p - cxp) / rx;
    let uy = (y1p - cyp) / ry;
    let theta1 = ang(1.0, 0.0, ux, uy);
    let mut dtheta = ang(ux, uy, (-x1p - cxp) / rx, (-y1p - cyp) / ry);
    if !sweep && dtheta > 0.0 {
        dtheta -= 2.0 * PI;
    }
    if sweep && dtheta < 0.0 {
        dtheta += 2.0 * PI;
    }
    let n = 24;
    for i in 1..=n {
        let t = theta1 + dtheta * (i as f32 / n as f32);
        let (ct, st) = (fcos(t), fsin(t));
        out.push((cp * rx * ct - sp * ry * st + cx, sp * rx * ct + cp * ry * st + cy));
    }
}

fn flatten_quad(p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), out: &mut Vec<(f32, f32)>) {
    let n = 12;
    for i in 1..=n {
        let t = i as f32 / n as f32;
        let mt = 1.0 - t;
        let a = mt * mt;
        let b = 2.0 * mt * t;
        let c = t * t;
        out.push((a * p0.0 + b * p1.0 + c * p2.0, a * p0.1 + b * p1.1 + c * p2.1));
    }
}

#[derive(Clone, Copy)]
enum Tok {
    Cmd(u8),
    Num(f32),
}

fn take(toks: &[Tok], i: &mut usize) -> f32 {
    while *i < toks.len() {
        if let Tok::Num(n) = toks[*i] {
            *i += 1;
            return n;
        }
        *i += 1;
    }
    0.0
}

fn tokenize_path(d: &str) -> Vec<Tok> {
    let mut toks = Vec::new();
    let b = d.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_alphabetic() {
            toks.push(Tok::Cmd(c));
            i += 1;
        } else if c == b'-' || c == b'+' || c == b'.' || c.is_ascii_digit() {
            let s = i;
            i += 1;
            while i < b.len()
                && (b[i].is_ascii_digit()
                    || b[i] == b'.'
                    || b[i] == b'e'
                    || b[i] == b'E'
                    || ((b[i] == b'-' || b[i] == b'+') && (b[i - 1] == b'e' || b[i - 1] == b'E')))
            {
                i += 1;
            }
            if let Ok(v) = d[s..i].parse::<f32>() {
                toks.push(Tok::Num(v));
            }
        } else {
            i += 1;
        }
    }
    toks
}

// ── Attributes / colors ──────────────────────────────────────────────────────
fn parse_attrs(tag: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let b = tag.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        let ns = i;
        while i < b.len() && b[i] != b'=' && !b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() || b[i] != b'=' {
            while i < b.len() && !b[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        let name = &tag[ns..i];
        i += 1;
        if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
            let q = b[i];
            i += 1;
            let vs = i;
            while i < b.len() && b[i] != q {
                i += 1;
            }
            let val = &tag[vs..i.min(b.len())];
            i += 1;
            out.push((String::from(name), String::from(val)));
        }
    }
    out
}

fn attrs_get<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn num_attr(attrs: &[(String, String)], key: &str) -> f32 {
    attrs_get(attrs, key).map(parse_len).unwrap_or(0.0)
}

fn parse_len(s: &str) -> f32 {
    s.trim().trim_end_matches("px").parse::<f32>().unwrap_or(0.0)
}

fn parse_nums(s: &str) -> Vec<f32> {
    let mut out = Vec::new();
    for part in s.split(|c: char| c == ',' || c.is_whitespace()) {
        if !part.is_empty() {
            if let Ok(v) = part.parse::<f32>() {
                out.push(v);
            }
        }
    }
    out
}

fn parse_paint(attrs: &[(String, String)]) -> Paint {
    let fill = attrs_get(attrs, "fill").map(parse_color).unwrap_or(Some(0x000000));
    let stroke = attrs_get(attrs, "stroke").and_then(parse_color);
    let stroke_w = attrs_get(attrs, "stroke-width").map(parse_len).unwrap_or(1.0);
    Paint { fill, stroke, stroke_w }
}

fn parse_color(s: &str) -> Option<u32> {
    let s = s.trim();
    if s == "none" || s.is_empty() {
        return None;
    }
    if let Some(hex) = s.strip_prefix('#') {
        let h = hex.as_bytes();
        if hex.len() == 3 {
            return Some(((hexv(h[0]) * 17) << 16) | ((hexv(h[1]) * 17) << 8) | (hexv(h[2]) * 17));
        } else if hex.len() == 6 {
            let mut v = 0u32;
            for &c in h {
                v = (v << 4) | hexv(c);
            }
            return Some(v & 0xffffff);
        }
        return None;
    }
    Some(match s {
        "black" => 0x000000,
        "white" => 0xffffff,
        "red" => 0xff0000,
        "green" => 0x008000,
        "lime" => 0x00ff00,
        "blue" => 0x0000ff,
        "yellow" => 0xffff00,
        "cyan" | "aqua" => 0x00ffff,
        "magenta" | "fuchsia" => 0xff00ff,
        "gray" | "grey" => 0x808080,
        "orange" => 0xffa500,
        "purple" => 0x800080,
        "teal" => 0x008080,
        "navy" => 0x000080,
        "silver" => 0xc0c0c0,
        _ => return None,
    })
}

fn hexv(c: u8) -> u32 {
    match c {
        b'0'..=b'9' => (c - b'0') as u32,
        b'a'..=b'f' => (c - b'a' + 10) as u32,
        b'A'..=b'F' => (c - b'A' + 10) as u32,
        _ => 0,
    }
}

// Tiny range-reduced trig (core has no f32::sin/cos in no_std).
fn sin(mut x: f32) -> f32 {
    const PI: f32 = 3.14159265;
    const TAU: f32 = 6.2831853;
    while x > PI {
        x -= TAU;
    }
    while x < -PI {
        x += TAU;
    }
    let x2 = x * x;
    x * (1.0 - x2 / 6.0 + x2 * x2 / 120.0 - x2 * x2 * x2 / 5040.0)
}
fn cos(x: f32) -> f32 {
    sin(x + 1.5707963)
}
