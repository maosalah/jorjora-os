//! Pure geometry + pixel helpers for the screen-capture UI (`capture.rs`):
//! the area selection's handles (hit-testing, resizing, moving, clamping),
//! the toast thumbnail size, the screenshot file name, and alpha extraction
//! for window captures. No crate dependencies — the host tests compile this
//! file verbatim (`tests/gui-host/tests/capture_geom.rs`).

#![allow(dead_code)]

/// A rectangle in screen pixels (`w`, `h` ≥ 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl SRect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> SRect {
        SRect { x, y, w, h }
    }
    /// The rectangle spanned by two corner points (any order).
    pub fn from_points(a: (i32, i32), b: (i32, i32)) -> SRect {
        let (x0, x1) = if a.0 <= b.0 { (a.0, b.0) } else { (b.0, a.0) };
        let (y0, y1) = if a.1 <= b.1 { (a.1, b.1) } else { (b.1, a.1) };
        SRect::new(x0, y0, x1 - x0, y1 - y0)
    }
    pub fn x1(&self) -> i32 {
        self.x + self.w
    }
    pub fn y1(&self) -> i32 {
        self.y + self.h
    }
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x1() && py >= self.y && py < self.y1()
    }
    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }
    /// The part inside `b` (empty → w/h 0).
    pub fn intersect(&self, b: SRect) -> SRect {
        let x0 = self.x.max(b.x);
        let y0 = self.y.max(b.y);
        let x1 = self.x1().min(b.x1());
        let y1 = self.y1().min(b.y1());
        SRect::new(x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
    }
}

/// What a press on the area selection grabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handle {
    N,
    S,
    E,
    W,
    NE,
    NW,
    SE,
    SW,
    /// Inside the selection: move it.
    Move,
}

impl Handle {
    /// (left, top, right, bottom) edges this handle moves.
    fn edges(self) -> (bool, bool, bool, bool) {
        match self {
            Handle::N => (false, true, false, false),
            Handle::S => (false, false, false, true),
            Handle::E => (false, false, true, false),
            Handle::W => (true, false, false, false),
            Handle::NE => (false, true, true, false),
            Handle::NW => (true, true, false, false),
            Handle::SE => (false, false, true, true),
            Handle::SW => (true, false, false, true),
            Handle::Move => (true, true, true, true),
        }
    }
}

/// The eight handle centres of `r`: NW, N, NE, E, SE, S, SW, W.
pub fn handle_points(r: SRect) -> [(Handle, i32, i32); 8] {
    let (cx, cy) = (r.x + r.w / 2, r.y + r.h / 2);
    [
        (Handle::NW, r.x, r.y),
        (Handle::N, cx, r.y),
        (Handle::NE, r.x1(), r.y),
        (Handle::E, r.x1(), cy),
        (Handle::SE, r.x1(), r.y1()),
        (Handle::S, cx, r.y1()),
        (Handle::SW, r.x, r.y1()),
        (Handle::W, r.x, cy),
    ]
}

/// The handle under `(px, py)`: a handle square of half-size `tol` first
/// (corners win over edge midpoints), then the edges themselves (within
/// `tol`), then the interior (`Move`).
pub fn handle_at(r: SRect, px: i32, py: i32, tol: i32) -> Option<Handle> {
    if r.is_empty() {
        return None;
    }
    let pts = handle_points(r);
    for &(h, hx, hy) in pts.iter().filter(|p| matches!(p.0, Handle::NW | Handle::NE | Handle::SE | Handle::SW)) {
        if (px - hx).abs() <= tol && (py - hy).abs() <= tol {
            return Some(h);
        }
    }
    for &(h, hx, hy) in pts.iter() {
        if (px - hx).abs() <= tol && (py - hy).abs() <= tol {
            return Some(h);
        }
    }
    let in_x = px >= r.x - tol && px <= r.x1() + tol;
    let in_y = py >= r.y - tol && py <= r.y1() + tol;
    if in_y && (px - r.x).abs() <= tol {
        return Some(Handle::W);
    }
    if in_y && (px - r.x1()).abs() <= tol {
        return Some(Handle::E);
    }
    if in_x && (py - r.y).abs() <= tol {
        return Some(Handle::N);
    }
    if in_x && (py - r.y1()).abs() <= tol {
        return Some(Handle::S);
    }
    if r.contains(px, py) {
        return Some(Handle::Move);
    }
    None
}

/// `orig` dragged by `(dx, dy)` through handle `h`, kept inside `bounds`.
/// Dragging an edge past the opposite one flips the selection (the result is
/// always normalised). `Move` translates without resizing.
pub fn drag_handle(orig: SRect, h: Handle, dx: i32, dy: i32, bounds: SRect) -> SRect {
    if h == Handle::Move {
        let x = (orig.x + dx).clamp(bounds.x, (bounds.x1() - orig.w).max(bounds.x));
        let y = (orig.y + dy).clamp(bounds.y, (bounds.y1() - orig.h).max(bounds.y));
        return SRect::new(x, y, orig.w.min(bounds.w), orig.h.min(bounds.h));
    }
    let (l, t, r, b) = h.edges();
    let mut x0 = orig.x;
    let mut y0 = orig.y;
    let mut x1 = orig.x1();
    let mut y1 = orig.y1();
    if l {
        x0 += dx;
    }
    if r {
        x1 += dx;
    }
    if t {
        y0 += dy;
    }
    if b {
        y1 += dy;
    }
    let cx = |v: i32| v.clamp(bounds.x, bounds.x1());
    let cy = |v: i32| v.clamp(bounds.y, bounds.y1());
    SRect::from_points((cx(x0), cy(y0)), (cx(x1), cy(y1)))
}

/// Thumbnail size for a `w`×`h` capture inside a `max_w`×`max_h` box
/// (aspect kept, never upscaled, at least 1×1).
pub fn thumb_size(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (1, 1);
    }
    let (mw, mh) = (max_w.max(1) as u64, max_h.max(1) as u64);
    let (w64, h64) = (w as u64, h as u64);
    if w64 <= mw && h64 <= mh {
        return (w, h);
    }
    if w64 * mh >= h64 * mw {
        (mw as u32, ((h64 * mw) / w64).max(1) as u32)
    } else {
        (((w64 * mh) / h64).max(1) as u32, mh as u32)
    }
}

/// `Screenshot-YYYY-MM-DD-HHMMSS.png`.
pub fn shot_file_name(y: i64, mo: u32, d: u32, hh: i64, mm: i64, ss: i64) -> alloc::string::String {
    alloc::format!("Screenshot-{:04}-{:02}-{:02}-{:02}{:02}{:02}.png", y, mo, d, hh, mm, ss)
}

/// Recover a translucent layer from two renders of it: once over black, once
/// over white (`0x??RRGGBB` each). Per pixel, alpha = 255 − (white − black)
/// and the colour is the black render un-premultiplied. Fully transparent
/// pixels become 0; fully opaque ones keep their colour with alpha 255.
pub fn alpha_from_black_white(black: &[u32], white: &[u32], out: &mut alloc::vec::Vec<u32>) {
    out.clear();
    out.reserve(black.len());
    for (&b, &w) in black.iter().zip(white.iter()) {
        let ch = |p: u32, s: u32| ((p >> s) & 255) as i32;
        // Coverage from the channel difference (average of the three).
        let d = ((ch(w, 16) - ch(b, 16)) + (ch(w, 8) - ch(b, 8)) + (ch(w, 0) - ch(b, 0))).clamp(0, 765);
        let a = 255 - (d + 1) / 3;
        if a <= 0 {
            out.push(0);
            continue;
        }
        let un = |c: i32| ((c * 255 + a / 2) / a).clamp(0, 255) as u32;
        out.push((a as u32) << 24 | un(ch(b, 16)) << 16 | un(ch(b, 8)) << 8 | un(ch(b, 0)));
    }
}
