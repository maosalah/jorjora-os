//! `Pen` — a scaled drawing helper that maps 1x logical coordinates into a
//! supersampled offscreen tile, so the dock/tray render at 2x and downsample.

use crate::canvas::Canvas;
use crate::icon::{self, Icon};
use crate::image::Image;

/// A scaled drawing pen: maps 1× logical (screen) coordinates into a
/// supersampled offscreen tile (`scale`×, with the tile's top-left at `ox,oy`),
/// so the shelf draw code can render at 2× and be box-downsampled — genuine 2×
/// supersampling for the dock + tray without supersampling the whole desktop.
pub(super) struct Pen<'a> {
    pub(super) c: &'a mut Canvas,
    pub(super) s: i32,
    pub(super) ox: i32,
    pub(super) oy: i32,
}
impl<'a> Pen<'a> {
    #[inline]
    pub(super) fn mx(&self, x: i32) -> i32 {
        (x - self.ox) * self.s
    }
    #[inline]
    pub(super) fn my(&self, y: i32) -> i32 {
        (y - self.oy) * self.s
    }
    #[inline]
    pub(super) fn u(&self, v: u32) -> u32 {
        v * self.s as u32
    }
    pub(super) fn rrect_blend(&mut self, x: i32, y: i32, w: u32, h: u32, r: u32, argb: u32) {
        self.c.fill_round_rect_blend(self.mx(x), self.my(y), self.u(w), self.u(h), self.u(r), argb);
    }
    pub(super) fn rrect_aa(&mut self, x: i32, y: i32, w: u32, h: u32, r: u32, col: u32) {
        self.c.fill_round_rect_aa(self.mx(x), self.my(y), self.u(w), self.u(h), self.u(r), col);
    }
    /// A 1-logical-px rounded-rect outline (stroked once per device pixel).
    pub(super) fn ring_rrect(&mut self, x: i32, y: i32, w: u32, h: u32, r: u32, col: u32) {
        let (dx, dy, dw, dh, dr) = (self.mx(x), self.my(y), self.u(w), self.u(h), self.u(r));
        for i in 0..self.s.max(1) {
            let k = i as u32;
            self.c.stroke_round_rect_aa(dx + i, dy + i, dw.saturating_sub(2 * k), dh.saturating_sub(2 * k), dr.saturating_sub(k), col);
        }
    }
    pub(super) fn disc(&mut self, cx: i32, cy: i32, r: u32, col: u32) {
        self.c.fill_circle_aa(self.mx(cx), self.my(cy), self.u(r), col);
    }
    pub(super) fn rect(&mut self, x: i32, y: i32, w: u32, h: u32, col: u32) {
        self.c.fill_rect(self.mx(x), self.my(y), self.u(w), self.u(h), col);
    }
    /// Solid fill with only the top corners rounded (title bar).
    pub(super) fn rtop(&mut self, x: i32, y: i32, w: u32, h: u32, r: u32, col: u32) {
        let t = ((col >> 16) as u8, (col >> 8) as u8, col as u8);
        self.c.fill_round_top_aa(self.mx(x), self.my(y), self.u(w), self.u(h), self.u(r), t, t);
    }
    /// Translucent (frosted) rounded-top fill — the glassy title bar.
    pub(super) fn rtop_blend(&mut self, x: i32, y: i32, w: u32, h: u32, r: u32, argb: u32) {
        self.c.fill_round_top_blend(self.mx(x), self.my(y), self.u(w), self.u(h), self.u(r), argb);
    }
    /// Anti-aliased line (window-control glyphs).
    pub(super) fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, wd: i32, col: u32) {
        self.c.stroke_line_aa(self.mx(x0), self.my(y0), self.mx(x1), self.my(y1), (wd * self.s).max(1) as u32, col);
    }
    /// Built-in vector icon (window app icon), scaled.
    pub(super) fn vicon(&mut self, ic: Icon, x: i32, y: i32, size: i32, col: u32) {
        icon::draw(ic, self.c, self.mx(x), self.my(y), size * self.s, col);
    }
    pub(super) fn soft_shadow(&mut self, x: i32, y: i32, w: u32, h: u32, r: u32, dy: i32, spread: i32, a: u32) {
        self.c.soft_shadow_round(self.mx(x), self.my(y), self.u(w), self.u(h), self.u(r), dy * self.s, spread * self.s, a);
    }
    pub(super) fn text(&mut self, x: i32, y: i32, t: &str, fg: u32, scale: u32) {
        self.c.draw_text(self.mx(x), self.my(y), t, fg, None, scale * self.s as u32);
    }
    pub(super) fn text_tracked(&mut self, x: i32, y: i32, t: &str, fg: u32, scale: u32, tracking: i32) {
        self.c.draw_text_tracked(self.mx(x), self.my(y), t, fg, scale * self.s as u32, tracking * self.s);
    }
    /// Logical width of tracked text (matches `text_tracked`).
    pub(super) fn measure_tracked(&mut self, t: &str, scale: u32, tracking: i32) -> i32 {
        self.c.measure_text_tracked(t, scale * self.s as u32, tracking * self.s) / self.s
    }
    /// Logical text width (device width ÷ scale) so 1×-space centering still works.
    pub(super) fn measure(&mut self, t: &str, scale: u32) -> i32 {
        self.c.measure_text(t, scale * self.s as u32) / self.s
    }
    /// App-icon tile (gradient squircle) behind an app glyph.
    pub(super) fn app_tile(&mut self, x: i32, y: i32, size: u32, col: u32) {
        icon::tile(self.c, self.mx(x), self.my(y), self.u(size) as i32, col);
    }
    /// Text at a pixel size (logical px), and its logical width.
    pub(super) fn text_px(&mut self, x: i32, y: i32, t: &str, fg: u32, px: u32) {
        self.c.draw_text_px(self.mx(x), self.my(y), t, fg, px * self.s as u32);
    }
    pub(super) fn measure_px(&mut self, t: &str, px: u32) -> i32 {
        self.c.measure_text_px(t, px * self.s as u32) / self.s
    }
    /// SVG glyph (scaled blit); falls back to the scaled vector icon when absent.
    pub(super) fn app_glyph(&mut self, img: Option<&Image>, x: i32, y: i32, size: u32, tint: u32, fallback: Icon) {
        match img {
            Some(im) => self.c.blit_image_fit(self.mx(x), self.my(y), self.u(size), self.u(size), &im.px, im.w, im.h, Some(tint)),
            None => icon::draw(fallback, self.c, self.mx(x), self.my(y), size as i32 * self.s, tint),
        }
    }
    /// SVG glyph (scaled blit); nothing when absent (tray icons always have SVGs).
    pub(super) fn glyph(&mut self, img: Option<&Image>, x: i32, y: i32, size: u32, tint: u32) {
        if let Some(im) = img {
            self.c.blit_image_fit(self.mx(x), self.my(y), self.u(size), self.u(size), &im.px, im.w, im.h, Some(tint));
        }
    }
}
