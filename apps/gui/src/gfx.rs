//! Minimal GUI toolkit: drawing primitives over the framebuffer syscalls.
//!
//! Everything composes from `fb_fill` (and later `fb_blit` for text/icons), so
//! no large client-side back-buffer is needed. This is the shared rendering
//! layer the compositor and (eventually) the toolkit widgets build on.

#![allow(dead_code)]

use crate::font;
use crate::sys;

#[inline]
pub fn rgb(r: u8, g: u8, b: u8) -> u32 {
    ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

#[inline]
pub fn fill(x: u32, y: u32, w: u32, h: u32, color: u32) {
    sys::fb_fill(x, y, w, h, color);
}

/// 1px rectangle outline.
pub fn stroke_rect(x: u32, y: u32, w: u32, h: u32, color: u32) {
    fill(x, y, w, 1, color);
    fill(x, y + h.saturating_sub(1), w, 1, color);
    fill(x, y, 1, h, color);
    fill(x + w.saturating_sub(1), y, 1, h, color);
}

/// Vertical gradient fill (cheap: one fb_fill per scanline).
pub fn gradient_v(w: u32, h: u32, top: (u8, u8, u8), bottom: (u8, u8, u8)) {
    let hh = h.max(1);
    for y in 0..h {
        let t = y * 255 / hh;
        let lerp = |a: u8, b: u8| -> u8 {
            ((a as u32) + (((b as i32 - a as i32) * t as i32) / 255) as i32 as u32 % 256) as u8
        };
        let c = rgb(lerp(top.0, bottom.0), lerp(top.1, bottom.1), lerp(top.2, bottom.2));
        fill(0, y, w, 1, c);
    }
}

/// Width in pixels of `text` at the given integer `scale`.
pub fn text_width(text: &str, scale: u32) -> u32 {
    text.len() as u32 * 8 * scale
}

/// Draw `text` at (x, y) with foreground `fg` over background `bg`, scaled by an
/// integer factor. Each glyph is rendered into a small pixel buffer and blitted
/// in one syscall. Background pixels are painted too (no alpha), so callers pass
/// the color of the surface the text sits on.
pub fn draw_text(x: u32, y: u32, text: &str, fg: u32, bg: u32, scale: u32) {
    let s = scale.max(1);
    let gw = 8 * s;
    let gh = 8 * s;
    let mut buf = [0u32; (8 * 4) * (8 * 4)]; // supports scale up to 4
    let cap = (gw * gh) as usize;
    let mut cx = x;
    for &ch in text.as_bytes() {
        let g = font::glyph(ch);
        for row in 0..8u32 {
            let bits = g[row as usize];
            for col in 0..8u32 {
                let on = (bits >> (7 - col)) & 1 == 1;
                let color = if on { fg } else { bg };
                // Expand the source pixel by `s` in both axes.
                for sy in 0..s {
                    for sx in 0..s {
                        let bx = col * s + sx;
                        let by = row * s + sy;
                        let idx = (by * gw + bx) as usize;
                        if idx < cap {
                            buf[idx] = color;
                        }
                    }
                }
            }
        }
        sys::fb_blit(&buf[..cap], cx, y, gw, gh);
        cx += gw;
    }
    let _ = (gh,);
}

/// Draw a decorated window: drop shadow, body, accent title bar, border,
/// traffic-light controls, and a content panel.
pub fn window(x: u32, y: u32, w: u32, h: u32, accent: u32) {
    fill(x + 6, y + 6, w, h, rgb(0, 0, 0)); // shadow
    fill(x, y, w, h, rgb(236, 236, 240)); // body
    fill(x, y, w, 26, accent); // title bar
    stroke_rect(x, y, w, h, rgb(20, 20, 30));
    fill(x + 10, y + 9, 9, 9, rgb(230, 90, 80));
    fill(x + 26, y + 9, 9, 9, rgb(235, 190, 70));
    fill(x + 42, y + 9, 9, 9, rgb(110, 200, 110));
    fill(x + 8, y + 34, w - 16, h - 42, rgb(255, 255, 255)); // content
}
