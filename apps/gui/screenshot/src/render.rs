//! Drawing annotations: the same code paints them into the full-resolution
//! composite (identity mapping) and into a damaged rect of the view (the
//! view's [`Map`]). Text and badge digits come from the system TrueType face
//! via [`TextRaster`] (drawn white-on-black into a private canvas and read
//! back as coverage, so shaping, bidi and fallback faces all work).

use alloc::vec::Vec;

use mikro_gui::canvas::Canvas;
use mikro_gui::sys;
use mikro_gui::ttf::Ttf;

use crate::geom::{self, Map, Rect};
use crate::model::{self, Annot, Shape};
use crate::raster::{self, Mode, Target};

/// Highlighter strength (≈ 35 % opacity feel, multiplied).
const HIGHLIGHT_STRENGTH: u32 = 170;

/// A rendered single-line string: `w`×`h` coverage bytes (the glyphs start
/// [`text_pad`] px in from the left edge).
pub struct TextMask {
    pub w: i32,
    pub h: i32,
    pub cov: Vec<u8>,
}

pub struct TextRaster {
    canvas: Option<Canvas>,
    scratch: Vec<u32>,
}

/// Line box height for a `px` font.
pub fn line_h(px: i32) -> i32 {
    (px * 5 + 3) / 4
}

/// Left/right padding of a text box for a `px` font.
pub fn text_pad(px: i32) -> i32 {
    (px / 6).max(2)
}

impl TextRaster {
    pub fn new() -> TextRaster {
        TextRaster { canvas: None, scratch: Vec::new() }
    }

    fn canvas(&mut self) -> &mut Canvas {
        self.canvas.get_or_insert_with(|| {
            let mut c = Canvas::new(16, 16);
            let face = sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Bold.ttf\0")
                .and_then(Ttf::load_owned)
                .or_else(|| sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0").and_then(Ttf::load_owned));
            if let Some(f) = face {
                c.set_ttf(f);
            }
            c.load_fallback_fonts();
            c
        })
    }

    /// Width of `text` at `px`.
    pub fn measure(&mut self, text: &str, px: i32) -> i32 {
        if text.is_empty() {
            return 0;
        }
        self.canvas().measure_text_px(text, px.clamp(4, 400) as u32)
    }

    /// The box a text annotation occupies: (w, h).
    pub fn box_size(&mut self, text: &str, px: i32) -> (i32, i32) {
        let w = self.measure(text, px);
        (w + 2 * text_pad(px), line_h(px) + text_pad(px))
    }

    /// Rasterize `text` at `px`.
    pub fn render(&mut self, text: &str, px: i32) -> TextMask {
        let px = px.clamp(4, 400);
        let pad = text_pad(px);
        let tw = self.measure(text, px);
        let (w, h) = ((tw + 2 * pad).clamp(1, 8192), line_h(px) + pad);
        let mut scratch = core::mem::take(&mut self.scratch);
        let c = self.canvas();
        if c.w != w as u32 || c.h != h as u32 {
            c.resize(w as u32, h as u32);
        }
        c.set_scale(1);
        c.clear_clip();
        c.clear(0);
        if !text.is_empty() {
            c.draw_text_px(pad, 0, text, 0xFFFFFF, px as u32);
        }
        c.read_region(0, 0, w as u32, h as u32, &mut scratch);
        self.scratch = scratch;
        let cov = self.scratch.iter().map(|&p| ((p >> 8) & 0xFF) as u8).collect();
        TextMask { w, h, cov }
    }
}

/// Scratch shared by the drawing routines.
pub struct Scratch {
    pub mask: Vec<u8>,
    pub tr: TextRaster,
}

impl Scratch {
    pub fn new() -> Scratch {
        Scratch { mask: Vec::new(), tr: TextRaster::new() }
    }
}

#[inline]
fn pt(m: &Map, p: (i32, i32)) -> (i64, i64) {
    (m.x_q4(geom::q4(p.0)), m.y_q4(geom::q4(p.1)))
}

/// Device rect of the Q4 rect edges of image rect `r` (outline centre line).
fn rect_q4(m: &Map, r: Rect) -> [(i64, i64); 4] {
    // Stroke centred on the outermost pixel ring.
    let (x0, y0) = (geom::q4(r.x), geom::q4(r.y));
    let (x1, y1) = (geom::q4(r.x1() - 1), geom::q4(r.y1() - 1));
    [(m.x_q4(x0), m.y_q4(y0)), (m.x_q4(x1), m.y_q4(y0)), (m.x_q4(x1), m.y_q4(y1)), (m.x_q4(x0), m.y_q4(y1))]
}

/// Draw annotation `a` into `t` through mapping `m` (identity for the
/// composite). Pixelation reads the target itself, so it is only drawn here
/// at image resolution; the view previews it with [`blur_preview`].
pub fn draw(t: &mut Target, a: &Annot, m: &Map, s: &mut Scratch) {
    let col = a.color & 0xFF_FFFF;
    let w = m.len(a.stroke_w() as i64 * 16).max(16);
    match &a.shape {
        Shape::Line { a: p0, b: p1 } => {
            raster::stroke_seg(t, pt(m, *p0), pt(m, *p1), w, col, &mut s.mask);
        }
        Shape::Arrow { a: p0, b: p1 } => {
            let g = geom::arrow_geom(pt(m, *p0), pt(m, *p1), w);
            if g.shaft_end != g.tip {
                raster::stroke_seg(t, pt(m, *p0), g.shaft_end, w, col, &mut s.mask);
                raster::fill_tri(t, g.tip, g.left, g.right, col);
            } else {
                raster::fill_disc(t, g.tip.0, g.tip.1, w / 2, col);
            }
        }
        Shape::Rect(r) => {
            let c = rect_q4(m, *r);
            raster::stroke_poly(t, &c, true, w, col, Mode::Over(255), &mut s.mask);
        }
        Shape::Ellipse(r) => {
            let cx = m.x_q4(r.x as i64 * 16 + r.w as i64 * 8);
            let cy = m.y_q4(r.y as i64 * 16 + r.h as i64 * 8);
            let rx = m.len((r.w as i64 - 1).max(0) * 8);
            let ry = m.len((r.h as i64 - 1).max(0) * 8);
            let pts = geom::ellipse_points(cx, cy, rx, ry, geom::ellipse_segments(rx, ry));
            raster::stroke_poly(t, &pts, true, w, col, Mode::Over(255), &mut s.mask);
        }
        Shape::Pen(p) => {
            let pts: Vec<(i64, i64)> = p.iter().map(|&q| pt(m, q)).collect();
            raster::stroke_poly(t, &pts, false, w, col, Mode::Over(255), &mut s.mask);
        }
        Shape::Highlight(p) => {
            let pts: Vec<(i64, i64)> = p.iter().map(|&q| pt(m, q)).collect();
            raster::stroke_poly(t, &pts, false, w, col, Mode::Multiply(HIGHLIGHT_STRENGTH), &mut s.mask);
        }
        Shape::Text { x, y, text, px, .. } => {
            draw_text(t, m, *x, *y, text, *px, col, s);
        }
        Shape::Step { x, y, n } => {
            let r = model::step_radius(a.thick) as i64 * 16;
            let (cx, cy) = pt(m, (*x, *y));
            let rr = m.len(r).max(24);
            // A thin white rim keeps the badge readable on any background.
            raster::fill_disc(t, cx, cy, rr + m.len(24).max(8), 0xFFFFFF);
            raster::fill_disc(t, cx, cy, rr, col);
            let digits = alloc::format!("{}", n);
            let dpx = ((rr / 16) as i32 * if digits.len() > 1 { 11 } else { 13 } / 10).max(5);
            let mask = s.tr.render(&digits, dpx);
            // Centre the inked pixels (not the line box) on the badge.
            let (ix0, iy0, ix1, iy1) = ink_bounds(&mask);
            let gx = (cx / 16) as i32 - (ix0 + ix1) / 2;
            let gy = (cy / 16) as i32 - (iy0 + iy1) / 2;
            let fg = if col == 0xFFFFFF || luma(col) > 200 { 0x111111 } else { 0xFFFFFF };
            raster::blend_mask(t, gx, gy, mask.w, mask.h, &mask.cov, fg, Mode::Over(255));
        }
        Shape::Blur(r) => {
            if m.is_unit() && m.ox == 0 && m.oy == 0 {
                raster::pixelate(t, *r, model::BLOCK);
            }
        }
    }
}

/// Draw text with its box's top-left at image `(x, y)`.
pub fn draw_text(t: &mut Target, m: &Map, x: i32, y: i32, text: &str, px: i32, col: u32, s: &mut Scratch) {
    if text.is_empty() {
        return;
    }
    let vpx = (m.len(px as i64 * 16) / 16) as i32;
    if vpx < 3 {
        return;
    }
    let mask = s.tr.render(text, vpx);
    let gx = (m.x_q4(x as i64 * 16) / 16) as i32;
    let gy = (m.y_q4(y as i64 * 16) / 16) as i32;
    raster::blend_mask(t, gx, gy, mask.w, mask.h, &mask.cov, col, Mode::Over(255));
}

/// The inked extent of a mask: (x0, y0, x1, y1), exclusive ends.
fn ink_bounds(m: &TextMask) -> (i32, i32, i32, i32) {
    let (mut x0, mut y0, mut x1, mut y1) = (m.w, m.h, 0, 0);
    for y in 0..m.h {
        for x in 0..m.w {
            if m.cov[(y * m.w + x) as usize] > 40 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x + 1);
                y1 = y1.max(y + 1);
            }
        }
    }
    if x1 <= x0 {
        (0, 0, m.w, m.h)
    } else {
        (x0, y0, x1, y1)
    }
}

fn luma(c: u32) -> u32 {
    (((c >> 16) & 0xFF) * 3 + ((c >> 8) & 0xFF) * 6 + (c & 0xFF)) / 10
}

/// Preview a pixelation of image rect `r` in the view: the mean of each
/// block of `src` (the composite, `sw`×`sh`) filled at its view position.
pub fn blur_preview(t: &mut Target, m: &Map, src: &[u32], sw: i32, sh: i32, r: Rect) {
    let r = r.intersect(Rect::new(0, 0, sw, sh));
    if r.is_empty() {
        return;
    }
    // Only the blocks the target can show.
    let b = model::BLOCK;
    let (cols, rows, cells) = raster::mosaic(src, sw, sh, r, b);
    for j in 0..rows {
        for i in 0..cols {
            let cell = Rect::new(r.x + i * b, r.y + j * b, b, b).intersect(r);
            let d = m.dev_rect(cell);
            if d.intersects(t.clip) {
                raster::fill_rect(t, d, cells[(j * cols + i) as usize]);
            }
        }
    }
}
