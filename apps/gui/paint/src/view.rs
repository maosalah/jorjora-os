//! The image viewport: zoom / pan math and the renderer that composes the
//! visible part of the image (checkerboard under transparency, pixel grid at
//! high zoom, selection ants, brush ring, text caret) in DEVICE pixels.
//!
//! The renderer works on an arbitrary device rect, so a brush dab repaints
//! only the few hundred pixels it touched: each row is composed into a small
//! scratch line, copied into the window canvas (kept complete for later full
//! frames) and — on the fast path — straight into the shared surface.
//!
//! Coordinates: `ox, oy` = device position of image pixel (0,0); `zoom` =
//! logical px per image px in Q16; device px per image px = `zoom × ui scale`.
//! The image itself is never mirrored in right-to-left locales.

use crate::app::App;
use crate::raster::{isqrt, IRect};
use mikro_gui::canvas::Canvas;

/// Zoom steps (num, den) for zoom in / out.
pub const STEPS: [(u32, u32); 23] = [
    (1, 16), (1, 12), (1, 8), (1, 6), (1, 4), (1, 3), (1, 2), (2, 3), (1, 1), (3, 2), (2, 1), (3, 1),
    (4, 1), (5, 1), (6, 1), (8, 1), (10, 1), (12, 1), (16, 1), (20, 1), (24, 1), (32, 1), (48, 1),
];
pub const Q: u32 = 65536;

pub struct View {
    /// Logical px per image px, Q16.
    pub zoom: u32,
    pub ox: i32,
    pub oy: i32,
    pub grid: bool,
    /// Device px per logical px (UI scale).
    pub u: i32,
    /// Viewport in device px.
    pub vr: IRect,
}

#[inline]
fn floor_div(a: i64, b: i64) -> i64 {
    a.div_euclid(b)
}

impl View {
    pub fn new() -> View {
        View { zoom: Q, ox: 0, oy: 0, grid: true, u: 1, vr: IRect::EMPTY }
    }
    /// Device px per image px (Q16).
    #[inline]
    pub fn zd(&self) -> i64 {
        self.zoom as i64 * self.u as i64
    }
    /// Device point → image pixel (floor; may be outside the image).
    pub fn to_image(&self, dx: i32, dy: i32) -> (i32, i32) {
        let zd = self.zd();
        (floor_div((dx - self.ox) as i64 * Q as i64, zd) as i32, floor_div((dy - self.oy) as i64 * Q as i64, zd) as i32)
    }
    /// Device x of image column `ix`'s left edge.
    #[inline]
    pub fn dev_x(&self, ix: i32) -> i32 {
        self.ox + floor_div(ix as i64 * self.zd(), Q as i64) as i32
    }
    #[inline]
    pub fn dev_y(&self, iy: i32) -> i32 {
        self.oy + floor_div(iy as i64 * self.zd(), Q as i64) as i32
    }
    /// Device rect covering image rect `r` (clipped to the viewport).
    pub fn dev_rect(&self, r: IRect) -> IRect {
        if r.is_empty() {
            return IRect::EMPTY;
        }
        IRect::from_edges(self.dev_x(r.x), self.dev_y(r.y), self.dev_x(r.x1()) + 1, self.dev_y(r.y1()) + 1).intersect(self.vr)
    }
    /// Device size of a `w×h` image.
    pub fn dev_size(&self, w: i32, h: i32) -> (i32, i32) {
        ((w as i64 * self.zd() / Q as i64) as i32, (h as i64 * self.zd() / Q as i64) as i32)
    }
    /// Zoom that fits a `w×h` image in the viewport (with a margin).
    pub fn fit_zoom(&self, w: i32, h: i32) -> u32 {
        let m = 16 * self.u;
        let (vw, vh) = ((self.vr.w - 2 * m).max(16) as i64, (self.vr.h - 2 * m).max(16) as i64);
        let z = (vw * Q as i64 / w.max(1) as i64).min(vh * Q as i64 / h.max(1) as i64) / self.u as i64;
        z.clamp(Q as i64 / 16, 48 * Q as i64) as u32
    }
    /// Keep the image reachable: centred on an axis it fits, else no more than
    /// a margin of background showing past either edge.
    pub fn clamp_pan(&mut self, w: i32, h: i32) {
        let (iw, ih) = self.dev_size(w, h);
        let m = 48 * self.u;
        if iw <= self.vr.w {
            self.ox = self.vr.x + (self.vr.w - iw) / 2;
        } else {
            self.ox = self.ox.clamp(self.vr.x1() - iw - m, self.vr.x + m);
        }
        if ih <= self.vr.h {
            self.oy = self.vr.y + (self.vr.h - ih) / 2;
        } else {
            self.oy = self.oy.clamp(self.vr.y1() - ih - m, self.vr.y + m);
        }
    }
    /// Set the zoom keeping the image point under device (ax, ay) fixed.
    pub fn zoom_at(&mut self, z: u32, ax: i32, ay: i32, w: i32, h: i32) {
        let z = z.clamp(Q / 16, 48 * Q);
        let zd_old = self.zd();
        // Image point under the anchor, in Q16 image px.
        let ix = (ax - self.ox) as i64 * Q as i64 * Q as i64 / zd_old;
        let iy = (ay - self.oy) as i64 * Q as i64 * Q as i64 / zd_old;
        self.zoom = z;
        let zd = self.zd();
        self.ox = ax - (ix * zd / (Q as i64 * Q as i64)) as i32;
        self.oy = ay - (iy * zd / (Q as i64 * Q as i64)) as i32;
        self.clamp_pan(w, h);
    }
    /// The next zoom step above (`dir` > 0) or below the current zoom.
    pub fn step(&self, dir: i32) -> u32 {
        let cur = self.zoom as u64;
        if dir > 0 {
            for (n, d) in STEPS {
                let z = n as u64 * Q as u64 / d as u64;
                if z > cur + 1 {
                    return z as u32;
                }
            }
            48 * Q
        } else {
            for (n, d) in STEPS.iter().rev() {
                let z = *n as u64 * Q as u64 / *d as u64;
                if z + 1 < cur {
                    return z as u32;
                }
            }
            Q / 16
        }
    }
    /// Zoom as a whole percentage.
    pub fn percent(&self) -> u32 {
        ((self.zoom as u64 * 100 + Q as u64 / 2) / Q as u64) as u32
    }
    /// Is the pixel grid showing (on, and pixels ≥ 8 device px)?
    pub fn grid_visible(&self) -> bool {
        self.grid && self.zd() >= 8 * Q as i64
    }
}

/// Checkerboard colours under transparency.
const CHECK_A: u32 = 0xFFFFFF;
const CHECK_B: u32 = 0xD6D6D6;

#[inline]
fn mix(a: u32, b: u32, t: u32) -> u32 {
    // b over a with weight t/255.
    let it = 255 - t;
    let r = (((a >> 16) & 0xFF) * it + ((b >> 16) & 0xFF) * t) / 255;
    let g = (((a >> 8) & 0xFF) * it + ((b >> 8) & 0xFF) * t) / 255;
    let bl = ((a & 0xFF) * it + (b & 0xFF) * t) / 255;
    (r << 16) | (g << 8) | bl
}

/// A dashed rectangle outline (image rect `r`) — the selection "ants".
struct Ants {
    x0: i32,
    y0: i32,
    x1: i32, // inclusive device edges
    y1: i32,
}

impl Ants {
    fn new(v: &View, r: IRect) -> Option<Ants> {
        if r.is_empty() {
            return None;
        }
        Some(Ants { x0: v.dev_x(r.x), y0: v.dev_y(r.y), x1: v.dev_x(r.x1()) - 1, y1: v.dev_y(r.y1()) - 1 })
    }
    #[inline]
    fn dash(x: i32, y: i32) -> u32 {
        if ((x + y) >> 2) & 1 == 0 { 0x000000 } else { 0xFFFFFF }
    }
    fn row(&self, line: &mut [u32], rx: i32, y: i32) {
        if y < self.y0 || y > self.y1 {
            return;
        }
        let n = line.len() as i32;
        let put = |line: &mut [u32], x: i32| {
            let k = x - rx;
            if k >= 0 && k < n {
                line[k as usize] = Ants::dash(x, y);
            }
        };
        if y == self.y0 || y == self.y1 {
            let a = self.x0.max(rx);
            let b = self.x1.min(rx + n - 1);
            for x in a..=b {
                put(line, x);
            }
        } else {
            put(line, self.x0);
            put(line, self.x1);
        }
    }
}

/// Device rects (thin strips) of the ants around image rect `r` — what to
/// repaint when a selection outline appears, moves or goes away.
pub fn ants_damage(v: &View, r: IRect, out: &mut alloc::vec::Vec<IRect>) {
    if let Some(a) = Ants::new(v, r) {
        let w = a.x1 - a.x0 + 1;
        let h = a.y1 - a.y0 + 1;
        for s in [
            IRect::new(a.x0, a.y0, w, 1),
            IRect::new(a.x0, a.y1, w, 1),
            IRect::new(a.x0, a.y0, 1, h),
            IRect::new(a.x1, a.y0, 1, h),
        ] {
            let s = s.intersect(v.vr);
            if !s.is_empty() {
                out.push(s);
            }
        }
    }
}

/// The brush-size ring around the pointer: centre + radius in device px.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Ring {
    pub cx: i32,
    pub cy: i32,
    pub r: i32,
}

impl Ring {
    pub fn bounds(&self) -> IRect {
        IRect::new(self.cx - self.r - 2, self.cy - self.r - 2, 2 * self.r + 5, 2 * self.r + 5)
    }
    fn row(&self, line: &mut [u32], rx: i32, y: i32) {
        let dy = (y - self.cy) as i64;
        let r = self.r as i64;
        let o2 = (2 * r + 1) * (2 * r + 1) - 4 * dy * dy;
        if o2 < 0 {
            return;
        }
        let ho = (isqrt(o2 as u64) / 2) as i64;
        let i2 = (2 * r - 1) * (2 * r - 1) - 4 * dy * dy;
        let mut hi = if i2 >= 0 && r >= 1 { (isqrt(i2 as u64) / 2) as i64 } else { -1 };
        if hi >= ho {
            hi = ho - 1;
        }
        let n = line.len() as i64;
        let mut paint = |x: i64| {
            let k = x - rx as i64;
            if k >= 0 && k < n {
                let p = line[k as usize];
                let l = crate::filters::luma(p);
                line[k as usize] = if l > 110 { 0x101010 } else { 0xF0F0F0 };
            }
        };
        let cx = self.cx as i64;
        if hi < 0 {
            for x in (cx - ho)..=(cx + ho) {
                paint(x);
            }
        } else {
            for x in (cx - ho)..=(cx - hi - 1) {
                paint(x);
            }
            for x in (cx + hi + 1)..=(cx + ho) {
                paint(x);
            }
        }
    }
}

/// Compose device rect `rect` (∩ the viewport) and write it into `canvas`
/// (device coordinates) and, when given, into the shared surface `shm`
/// (`stride` px per row). `line` / `cols` are reused scratch.
pub fn render(app: &App, canvas: &mut Canvas, rect: IRect, mut shm: Option<(&mut [u32], u32)>, line: &mut alloc::vec::Vec<u32>, cols: &mut alloc::vec::Vec<i32>) {
    let v = &app.view;
    let rect = rect.intersect(v.vr);
    if rect.is_empty() {
        return;
    }
    let (iw, ih) = (app.w, app.h);
    let zd = v.zd();
    let bg = crate::ui::view_bg();
    let grid = v.grid_visible();
    let cell = 8 * v.u; // checker cell, device px
    line.clear();
    line.resize(rect.w as usize, 0);
    cols.clear();
    // Column → image x (+1 sentinel at the front for grid edges).
    let mut prev_ix = floor_div((rect.x - 1 - v.ox) as i64 * Q as i64, zd) as i32;
    let mut col_edge = alloc::vec::Vec::new();
    for x in rect.x..rect.x1() {
        let ix = floor_div((x - v.ox) as i64 * Q as i64, zd) as i32;
        cols.push(ix);
        col_edge.push(ix != prev_ix);
        prev_ix = ix;
    }
    // Overlays.
    let ants_r = match (&app.float, &app.text) {
        (Some(f), _) => Some(f.r),
        (None, Some(t)) => Some(t.bounds()),
        _ => app.sel,
    };
    let ants = ants_r.and_then(|r| Ants::new(v, r));
    let ring = app.ring;
    let caret = app.text.as_ref().map(|t| v.dev_rect(t.caret_rect())).filter(|r| !r.is_empty()).map(|r| IRect::new(r.x, r.y, v.u.max(1), r.h));
    // Selected text in the text block: an accent tint over it.
    let text_sel: alloc::vec::Vec<IRect> = app.text.as_ref().map(|t| t.selection_rects().into_iter().map(|r| v.dev_rect(r)).collect()).unwrap_or_default();
    let accent = mikro_gui::design::color::accent() & 0xFFFFFF;
    let canvas_scale = canvas.scale();
    canvas.set_scale(1);
    for y in rect.y..rect.y1() {
        let iy = floor_div((y - v.oy) as i64 * Q as i64, zd) as i32;
        let row_edge = grid && iy != floor_div((y - 1 - v.oy) as i64 * Q as i64, zd) as i32;
        let row_in = iy >= 0 && iy < ih;
        let cy = (y - v.oy).div_euclid(cell);
        let base = if row_in { (iy * iw) as usize } else { 0 };
        for (k, &ix) in cols.iter().enumerate() {
            let out = if row_in && ix >= 0 && ix < iw {
                let p = app.px[base + ix as usize];
                let a = p >> 24;
                let c = if a == 255 {
                    p & 0xFFFFFF
                } else {
                    let x = rect.x + k as i32;
                    let ck = if ((x - v.ox).div_euclid(cell) + cy) & 1 == 0 { CHECK_A } else { CHECK_B };
                    if a == 0 { ck } else { mix(ck, p & 0xFFFFFF, a) }
                };
                if grid && (row_edge || col_edge[k]) {
                    mix(c, 0x808080, 70)
                } else {
                    c
                }
            } else {
                bg
            };
            line[k] = out;
        }
        if let Some(a) = &ants {
            a.row(line, rect.x, y);
        }
        for r in &text_sel {
            if y >= r.y && y < r.y1() {
                for x in r.x.max(rect.x)..r.x1().min(rect.x1()) {
                    let k = (x - rect.x) as usize;
                    line[k] = mix(line[k], accent, 96);
                }
            }
        }
        if let Some(c) = caret {
            if y >= c.y && y < c.y1() {
                for x in c.x.max(rect.x)..c.x1().min(rect.x1()) {
                    line[(x - rect.x) as usize] = accent;
                }
            }
        }
        if let Some(r) = &ring {
            r.row(line, rect.x, y);
        }
        canvas.blit_rgb(rect.x, y, rect.w as u32, 1, rect.w as u32, line);
        if let Some((s, stride)) = shm.as_mut() {
            let o = (y as u32 * *stride + rect.x as u32) as usize;
            if o + line.len() <= s.len() {
                s[o..o + line.len()].copy_from_slice(line);
            }
        }
    }
    canvas.set_scale(canvas_scale);
}
