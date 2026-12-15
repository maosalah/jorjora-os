//! `Canvas` shape drawing: rects, rounded rects, circles, lines, gradients.

use super::*;

impl Canvas {

    pub fn clear(&mut self, color: u32) {
        let c = color & 0x00ff_ffff;
        for p in self.buf.iter_mut() {
            *p = c;
        }
    }

    /// Filled rectangle (i32 coords, clipped to the canvas). Scales logical→device.
    pub fn fill_rect(&mut self, x: i32, y: i32, w: u32, h: u32, color: u32) {
        let s = self.scale;
        self.fill_rect_dev(x * s, y * s, w * s as u32, h * s as u32, color);
    }

    /// Device-space filled rectangle (no scaling).
    pub(super) fn fill_rect_dev(&mut self, x: i32, y: i32, w: u32, h: u32, color: u32) {
        let c = color & 0x00ff_ffff;
        let (ox, oy) = self.origin;
        let x0 = x.max(self.clip.0);
        let y0 = y.max(self.clip.1);
        let x1 = (x + w as i32).min(self.clip.2);
        let y1 = (y + h as i32).min(self.clip.3);
        let buf_len = self.buf.len();
        let mut yy = y0;
        while yy < y1 {
            let row = (yy - oy) as u32 * self.w;
            let mut xx = x0;
            while xx < x1 {
                let i = (row + (xx - ox) as u32) as usize;
                // Never write OOB even if w/origin/clip disagree with the real
                // buffer (corruption / mid-swap supersample state) — see `idx`.
                if i < buf_len {
                    self.buf[i] = c;
                }
                xx += 1;
            }
            yy += 1;
        }
    }

    /// Darken a rectangle: every pixel's RGB × `keep`/256 (e.g. 128 = half
    /// brightness). A cheap integer scrim (two multiplies per pixel) for
    /// full-screen dimming, much faster than a per-pixel alpha blend.
    pub fn darken_rect(&mut self, x: i32, y: i32, w: u32, h: u32, keep: u32) {
        let s = self.scale;
        let (x, y, w, h) = (x * s, y * s, w as i32 * s, h as i32 * s);
        let f = keep.min(256);
        let (ox, oy) = self.origin;
        let x0 = x.max(self.clip.0);
        let y0 = y.max(self.clip.1);
        let x1 = (x + w).min(self.clip.2);
        let y1 = (y + h).min(self.clip.3);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let buf_len = self.buf.len();
        for yy in y0..y1 {
            let row = (yy - oy) as usize * self.w as usize;
            let a = row + (x0 - ox) as usize;
            let b = (row + (x1 - ox) as usize).min(buf_len);
            if a >= b {
                continue;
            }
            for p in self.buf[a..b].iter_mut() {
                let v = *p;
                let rb = ((v & 0x00FF_00FF) * f >> 8) & 0x00FF_00FF;
                let g = ((v & 0x0000_FF00) * f >> 8) & 0x0000_FF00;
                *p = (v & 0xFF00_0000) | rb | g;
            }
        }
    }

    /// Alpha-filled rectangle.
    pub fn fill_rect_alpha(&mut self, x: i32, y: i32, w: u32, h: u32, argb: u32) {
        for j in 0..h as i32 {
            for i in 0..w as i32 {
                self.blend_px(x + i, y + j, argb);
            }
        }
    }

    pub fn stroke_rect(&mut self, x: i32, y: i32, w: u32, h: u32, color: u32) {
        self.fill_rect(x, y, w, 1, color);
        self.fill_rect(x, y + h as i32 - 1, w, 1, color);
        self.fill_rect(x, y, 1, h, color);
        self.fill_rect(x + w as i32 - 1, y, 1, h, color);
    }

    pub fn hline(&mut self, x: i32, y: i32, w: u32, color: u32) {
        self.fill_rect(x, y, w, 1, color);
    }
    pub fn vline(&mut self, x: i32, y: i32, h: u32, color: u32) {
        self.fill_rect(x, y, 1, h, color);
    }

    /// Vertical gradient over a rectangle.
    pub fn gradient_v(&mut self, x: i32, y: i32, w: u32, h: u32, top: (u8, u8, u8), bot: (u8, u8, u8)) {
        let hh = h.max(1);
        for j in 0..h {
            let t = (j * 255 / hh) as i32;
            let lerp = |a: u8, b: u8| -> u32 {
                (a as i32 + (b as i32 - a as i32) * t / 255).clamp(0, 255) as u32
            };
            let c = (lerp(top.0, bot.0) << 16) | (lerp(top.1, bot.1) << 8) | lerp(top.2, bot.2);
            self.fill_rect(x, y + j as i32, w, 1, c);
        }
    }

    /// Filled rectangle with rounded corners (opaque).
    pub fn fill_round_rect(&mut self, x: i32, y: i32, w: u32, h: u32, radius: u32, color: u32) {
        let r = (radius.min(w / 2).min(h / 2)) as i32;
        let hh = h as i32;
        for j in 0..hh {
            let ins = round_inset(j, hh, r, true, true);
            self.fill_rect(x + ins, y + j, w.saturating_sub((2 * ins) as u32), 1, color);
        }
    }

    /// Alpha-filled rectangle with rounded corners (for soft drop shadows).
    pub fn fill_round_rect_alpha(&mut self, x: i32, y: i32, w: u32, h: u32, radius: u32, argb: u32) {
        let r = (radius.min(w / 2).min(h / 2)) as i32;
        let hh = h as i32;
        for j in 0..hh {
            let ins = round_inset(j, hh, r, true, true);
            let cnt = w.saturating_sub((2 * ins) as u32);
            for i in 0..cnt as i32 {
                self.blend_px(x + ins + i, y + j, argb);
            }
        }
    }

    /// Vertical gradient with only the *top* two corners rounded (e.g. a title bar
    /// sitting on top of a rounded window body).
    pub fn fill_round_top(&mut self, x: i32, y: i32, w: u32, h: u32, radius: u32, top: (u8, u8, u8), bot: (u8, u8, u8)) {
        let r = (radius.min(w / 2).min(h)) as i32;
        let hh = h as i32;
        for j in 0..hh {
            let ins = round_inset(j, hh, r, true, false);
            let t = (j * 255 / hh.max(1)) as i32;
            let lerp = |a: u8, b: u8| -> u32 {
                (a as i32 + (b as i32 - a as i32) * t / 255).clamp(0, 255) as u32
            };
            let c = (lerp(top.0, bot.0) << 16) | (lerp(top.1, bot.1) << 8) | lerp(top.2, bot.2);
            self.fill_rect(x + ins, y + j, w.saturating_sub((2 * ins) as u32), 1, c);
        }
    }

    /// 1px rounded-rectangle outline.
    pub fn stroke_round_rect(&mut self, x: i32, y: i32, w: u32, h: u32, radius: u32, color: u32) {
        let r = (radius.min(w / 2).min(h / 2)) as i32;
        let (hh, ww) = (h as i32, w as i32);
        for j in 0..hh {
            let ins = round_inset(j, hh, r, true, true);
            self.put(x + ins, y + j, color);
            self.put(x + ww - 1 - ins, y + j, color);
        }
        let span = w.saturating_sub((2 * r) as u32);
        self.fill_rect(x + r, y, span, 1, color);
        self.fill_rect(x + r, y + hh - 1, span, 1, color);
    }

    /// Anti-aliased 1-px rounded-rect outline: crisp straight edges + coverage-
    /// blended corner arcs (a 1-px annulus), so the rounded border doesn't stair-
    /// step like [`stroke_round_rect`].
    pub fn stroke_round_rect_aa(&mut self, x: i32, y: i32, w: u32, h: u32, radius: u32, color: u32) {
        let r = (radius.min(w / 2).min(h / 2)) as i32;
        let (ww, hh) = (w as i32, h as i32);
        let rgb = color & 0x00ff_ffff;
        // Straight edges (crisp 1-px lines between the corner arcs).
        let hspan = w.saturating_sub((2 * r) as u32);
        self.fill_rect(x + r, y, hspan, 1, color);
        self.fill_rect(x + r, y + hh - 1, hspan, 1, color);
        let vspan = h.saturating_sub((2 * r) as u32);
        self.fill_rect(x, y + r, 1, vspan, color);
        self.fill_rect(x + ww - 1, y + r, 1, vspan, color);
        if r <= 0 {
            return;
        }
        // Corner arcs — AA annulus between radius r and r-1, around each corner's
        // arc-center, painted only within that corner's r×r box.
        let arcs = [
            (x + r, y + r, x, y),
            (x + ww - 1 - r, y + r, x + ww - r, y),
            (x + r, y + hh - 1 - r, x, y + hh - r),
            (x + ww - 1 - r, y + hh - 1 - r, x + ww - r, y + hh - r),
        ];
        for &(cx, cy, bx, by) in &arcs {
            for jj in 0..r {
                for ii in 0..r {
                    let (px, py) = (bx + ii, by + jj);
                    let outer = circle_cov(px, py, cx, cy, r) as i32;
                    let inner = circle_cov(px, py, cx, cy, r - 1) as i32;
                    let ring = (outer - inner).clamp(0, 255) as u32;
                    if ring > 0 {
                        self.blend_px(px, py, (ring << 24) | rgb);
                    }
                }
            }
        }
    }

    /// Filled circle centered at (cx, cy).
    pub fn fill_circle(&mut self, cx: i32, cy: i32, radius: u32, color: u32) {
        let r = radius as i32;
        for dy in -r..=r {
            let dx = isqrt((r * r - dy * dy).max(0) as u32) as i32;
            self.fill_rect(cx - dx, cy + dy, (2 * dx + 1) as u32, 1, color);
        }
    }

    // ── Vectorized (anti-aliased) primitives ────────────────────────────────
    // These supersample only the curved corner / edge pixels (interiors are
    // filled fast), so they cost little more than the hard-edged versions while
    // producing smooth, modern shapes.

    /// Anti-aliased filled rounded rectangle. Straight edges are crisp; the four
    /// corner arcs are coverage-blended over the existing background.
    pub fn fill_round_rect_aa(&mut self, x: i32, y: i32, w: u32, h: u32, radius: u32, color: u32) {
        // Scale logical→device so the corner arcs are computed at device
        // resolution (true supersampling at scale>1; identical at scale 1).
        let s = self.scale;
        let (x, y) = (x * s, y * s);
        let (w, h) = (w * s as u32, h * s as u32);
        let radius = radius * s as u32;
        let r = radius.min(w / 2).min(h / 2) as i32;
        if r <= 0 {
            self.fill_rect_dev(x, y, w, h, color);
            return;
        }
        let (wi, hi) = (w as i32, h as i32);
        // Solid interior as a cross, leaving the four r×r corner boxes untouched.
        self.fill_rect_dev(x + r, y, w - 2 * r as u32, h, color);
        self.fill_rect_dev(x, y + r, w, h - 2 * r as u32, color);
        let col = color & 0x00ff_ffff;
        // (corner arc center, corner box origin)
        let corners = [
            (x + r, y + r, x, y),
            (x + wi - r, y + r, x + wi - r, y),
            (x + r, y + hi - r, x, y + hi - r),
            (x + wi - r, y + hi - r, x + wi - r, y + hi - r),
        ];
        for (ccx, ccy, bx, by) in corners {
            for j in 0..r {
                for i in 0..r {
                    let (px, py) = (bx + i, by + j);
                    let cov = circle_cov(px, py, ccx, ccy, r);
                    if cov > 0 {
                        self.blend_dev(px, py, (cov << 24) | col);
                    }
                }
            }
        }
    }

    /// Filled rounded rectangle with a diagonal 3-stop gradient (c0 at top-left →
    /// c1 mid → c2 at bottom-right), AA corners. Used for the colored window
    /// border (then a light interior is filled on top, leaving the gradient ring).
    pub fn fill_round_rect_grad(&mut self, x: i32, y: i32, w: u32, h: u32, radius: u32, c0: u32, c1: u32, c2: u32) {
        let r = radius.min(w / 2).min(h / 2) as i32;
        let (wi, hi) = (w as i32, h as i32);
        let denom = (wi + hi).max(1);
        let grad = |px: i32, py: i32| -> u32 {
            let t = (((px - x) + (py - y)) * 255 / denom).clamp(0, 255) as u32;
            if t < 128 {
                lerp_rgb(c0, c1, t * 2)
            } else {
                lerp_rgb(c1, c2, (t - 128) * 2)
            }
        };
        for j in 0..hi {
            let (x0, x1) = if j < r || j >= hi - r { (r, wi - r) } else { (0, wi) };
            for i in x0..x1 {
                self.put(x + i, y + j, grad(x + i, y + j));
            }
        }
        let corners = [
            (x + r, y + r, x, y),
            (x + wi - r, y + r, x + wi - r, y),
            (x + r, y + hi - r, x, y + hi - r),
            (x + wi - r, y + hi - r, x + wi - r, y + hi - r),
        ];
        for (ccx, ccy, bx, by) in corners {
            for j in 0..r {
                for i in 0..r {
                    let cov = circle_cov(bx + i, by + j, ccx, ccy, r);
                    if cov > 0 {
                        let c = grad(bx + i, by + j);
                        self.blend_px(bx + i, by + j, (cov << 24) | c);
                    }
                }
            }
        }
    }

    /// Horizontal-gradient fill (left → right) with only the top two corners
    /// rounded — a subtly tinted title bar resting on a light body.
    pub fn fill_round_top_hgrad(&mut self, x: i32, y: i32, w: u32, h: u32, radius: u32, left: u32, right: u32) {
        let r = radius.min(w / 2).min(h) as i32;
        let (wi, hi) = (w as i32, h as i32);
        for j in 0..hi {
            let ins = round_inset(j, hi, r, true, false);
            for i in ins..(wi - ins) {
                let t = (i * 255 / wi.max(1)).clamp(0, 255) as u32;
                self.put(x + i, y + j, lerp_rgb(left, right, t));
            }
        }
    }

    /// Anti-aliased rounded rectangle blended over the existing pixels at the
    /// alpha encoded in `argb` (0xAARRGGBB) — frosted/glass surfaces. Corner AA
    /// scales the alpha by coverage. Allocation-free; costlier than the opaque
    /// fill (per-pixel blend), so callers use it only when not dragging.
    pub fn fill_round_rect_blend(&mut self, x: i32, y: i32, w: u32, h: u32, radius: u32, argb: u32) {
        let a = (argb >> 24) & 0xff;
        if a == 0 {
            return;
        }
        // Scale to device so the corner arcs blend at device resolution (true SS at
        // scale>1; identical at scale 1).
        let s = self.scale;
        let (x, y) = (x * s, y * s);
        let (w, h) = (w * s as u32, h * s as u32);
        let radius = radius * s as u32;
        let col = argb & 0x00ff_ffff;
        let r = radius.min(w / 2).min(h / 2) as i32;
        let (wi, hi) = (w as i32, h as i32);
        let blend_at = |sf: &mut Self, px: i32, py: i32, alpha: u32| {
            if alpha > 0 {
                sf.blend_dev(px, py, (alpha << 24) | col);
            }
        };
        // Interior cross (full alpha), leaving the four corner boxes for AA.
        for j in r..(hi - r) {
            for i in 0..wi {
                blend_at(self, x + i, y + j, a);
            }
        }
        for j in 0..r {
            for i in r..(wi - r) {
                blend_at(self, x + i, y + j, a);
                blend_at(self, x + i, y + hi - 1 - j, a);
            }
        }
        let corners = [
            (x + r, y + r, x, y),
            (x + wi - r, y + r, x + wi - r, y),
            (x + r, y + hi - r, x, y + hi - r),
            (x + wi - r, y + hi - r, x + wi - r, y + hi - r),
        ];
        for (ccx, ccy, bx, by) in corners {
            for j in 0..r {
                for i in 0..r {
                    let cov = circle_cov(bx + i, by + j, ccx, ccy, r);
                    if cov > 0 {
                        blend_at(self, bx + i, by + j, a * cov / 255);
                    }
                }
            }
        }
    }

    /// Anti-aliased vertical-gradient fill with only the top two corners rounded
    /// (a title bar resting on a rounded body).
    pub fn fill_round_top_aa(&mut self, x: i32, y: i32, w: u32, h: u32, radius: u32, top: (u8, u8, u8), bot: (u8, u8, u8)) {
        // Scale to device so the rounded top corners supersample (identical at s=1).
        let s = self.scale;
        let (x, y) = (x * s, y * s);
        let (w, h) = (w * s as u32, h * s as u32);
        let radius = radius * s as u32;
        let r = radius.min(w / 2).min(h) as i32;
        let hh = h as i32;
        let wi = w as i32;
        for j in 0..hh {
            let t = (j * 255 / hh.max(1)) as i32;
            let lerp = |a: u8, b: u8| -> u32 { (a as i32 + (b as i32 - a as i32) * t / 255).clamp(0, 255) as u32 };
            let c = (lerp(top.0, bot.0) << 16) | (lerp(top.1, bot.1) << 8) | lerp(top.2, bot.2);
            if j >= r {
                self.fill_rect_dev(x, y + j, w, 1, c);
            } else {
                self.fill_rect_dev(x + r, y + j, w - 2 * r as u32, 1, c);
                for i in 0..r {
                    let lp = x + i;
                    let cl = circle_cov(lp, y + j, x + r, y + r, r);
                    if cl > 0 {
                        self.blend_dev(lp, y + j, (cl << 24) | c);
                    }
                    let rp = x + wi - r + i;
                    let cr = circle_cov(rp, y + j, x + wi - r, y + r, r);
                    if cr > 0 {
                        self.blend_dev(rp, y + j, (cr << 24) | c);
                    }
                }
            }
        }
    }

    /// Anti-aliased rounded rectangle filled with a vertical gradient from
    /// `top` to `bot` (`0xRRGGBB`) — app icon tiles and other glossy surfaces.
    pub fn fill_round_rect_vgrad_aa(&mut self, x: i32, y: i32, w: u32, h: u32, radius: u32, top: u32, bot: u32) {
        let s = self.scale;
        let (x, y) = (x * s, y * s);
        let (w, h) = (w * s as u32, h * s as u32);
        let r = (radius * s as u32).min(w / 2).min(h / 2) as i32;
        let (wi, hh) = (w as i32, h as i32);
        for j in 0..hh {
            let c = crate::design::mix(top, bot, (j * 255 / (hh - 1).max(1)) as u32);
            let py = y + j;
            // Corner centre row for this scanline (top or bottom arcs), if any.
            let cy = if j < r { Some(y + r) } else if j >= hh - r { Some(y + hh - r) } else { None };
            match cy {
                None => self.fill_rect_dev(x, py, w, 1, c),
                Some(ccy) => {
                    self.fill_rect_dev(x + r, py, (wi - 2 * r).max(0) as u32, 1, c);
                    for i in 0..r {
                        let lp = x + i;
                        let cl = circle_cov(lp, py, x + r, ccy, r);
                        if cl > 0 {
                            self.blend_dev(lp, py, (cl << 24) | c);
                        }
                        let rp = x + wi - r + i;
                        let cr = circle_cov(rp, py, x + wi - r, ccy, r);
                        if cr > 0 {
                            self.blend_dev(rp, py, (cr << 24) | c);
                        }
                    }
                }
            }
        }
    }

    /// Alpha-blend a solid `0xAARRGGBB` colour with only the TOP corners rounded
    /// — a translucent frosted title bar over the backdrop. Corner coverage scales
    /// the alpha.
    pub fn fill_round_top_blend(&mut self, x: i32, y: i32, w: u32, h: u32, radius: u32, argb: u32) {
        let a = (argb >> 24) & 0xff;
        if a == 0 {
            return;
        }
        let col = argb & 0x00ff_ffff;
        let r = radius.min(w / 2).min(h) as i32;
        let (wi, hh) = (w as i32, h as i32);
        for j in 0..hh {
            if j >= r {
                for i in 0..wi {
                    self.blend_px(x + i, y + j, argb);
                }
            } else {
                for i in r..(wi - r) {
                    self.blend_px(x + i, y + j, argb);
                }
                for i in 0..r {
                    let lp = x + i;
                    let cl = circle_cov(lp, y + j, x + r, y + r, r);
                    if cl > 0 {
                        self.blend_px(lp, y + j, ((a * cl / 255) << 24) | col);
                    }
                    let rp = x + wi - r + i;
                    let cr = circle_cov(rp, y + j, x + wi - r, y + r, r);
                    if cr > 0 {
                        self.blend_px(rp, y + j, ((a * cr / 255) << 24) | col);
                    }
                }
            }
        }
    }

    /// Anti-aliased filled circle (coverage-blended edge).
    pub fn fill_circle_aa(&mut self, cx: i32, cy: i32, radius: u32, color: u32) {
        // Scale to device so the edge coverage is evaluated at device resolution.
        let s = self.scale;
        let (cx, cy) = (cx * s, cy * s);
        let r = radius as i32 * s;
        let col = color & 0x00ff_ffff;
        for dy in -r..=r {
            for dx in -r..=r {
                let cov = circle_cov(cx + dx, cy + dy, cx, cy, r);
                if cov > 0 {
                    self.blend_dev(cx + dx, cy + dy, (cov << 24) | col);
                }
            }
        }
    }

    /// Anti-aliased line of pixel `width` from (x0, y0) to (x1, y1), color-blended
    /// by signed-distance coverage (the same ramp the AA corners use). Unlike the
    /// integer `hline`/`vline`/scanline fills, this draws true smooth diagonals
    /// and arbitrary-angle strokes with round caps. `width` is clamped to ≥1.
    pub fn stroke_line_aa(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, width: u32, color: u32) {
        // Scaled canvas: stroke at device resolution (smooth, not blocky).
        let s = self.scale;
        if s > 1 {
            self.scale = 1;
            self.stroke_line_aa(x0 * s, y0 * s, x1 * s, y1 * s, width * s as u32, color);
            self.scale = s;
            return;
        }
        let col = color & 0x00ff_ffff;
        let hw16 = (width.max(1) * 8) as i64; // half-width in 1/16-px units
        // Endpoints and direction in 1/16-px fixed point.
        let (ax, ay) = ((x0 * 16) as i64, (y0 * 16) as i64);
        let (bx, by) = ((x1 * 16) as i64, (y1 * 16) as i64);
        let (abx, aby) = (bx - ax, by - ay);
        let ab2 = abx * abx + aby * aby;
        // Pixel bounding box, padded by the half-width + 1px AA skirt.
        let pad = (width.max(1) / 2 + 2) as i32;
        let bx0 = x0.min(x1) - pad;
        let by0 = y0.min(y1) - pad;
        let bx1 = x0.max(x1) + pad;
        let by1 = y0.max(y1) + pad;
        for py in by0..=by1 {
            for px in bx0..=bx1 {
                let (pxp, pyp) = ((px * 16 + 8) as i64, (py * 16 + 8) as i64);
                // Closest point on the segment to the pixel center.
                let (cdx, cdy) = if ab2 == 0 {
                    (pxp - ax, pyp - ay) // degenerate: a round dot at the endpoint
                } else {
                    let t = ((pxp - ax) * abx + (pyp - ay) * aby).clamp(0, ab2);
                    (pxp - (ax + t * abx / ab2), pyp - (ay + t * aby / ab2))
                };
                let dist = isqrt((cdx * cdx + cdy * cdy) as u32) as i64; // 1/16 px
                // 1-px ramp centered on the stroke edge (matches `circle_cov`).
                let cov = (((hw16 - dist) + 8) * 255 / 16).clamp(0, 255) as u32;
                if cov > 0 {
                    self.blend_px(px, py, (cov << 24) | col);
                }
            }
        }
    }

    /// Convenience 1-px anti-aliased line.
    pub fn line_aa(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: u32) {
        self.stroke_line_aa(x0, y0, x1, y1, 1, color);
    }

    /// Soft drop shadow for a rounded rectangle: black with a smooth alpha
    /// falloff over `spread` pixels outside the shape (offset down by `dy`).
    /// Interior pixels are skipped (the opaque body will cover them).
    pub fn soft_shadow_round(&mut self, x: i32, y: i32, w: u32, h: u32, radius: u32, dy: i32, spread: i32, alpha: u32) {
        let r = radius.min(w / 2).min(h / 2) as i32;
        let (sx, sy) = (x, y + dy);
        let (wi, hi) = (w as i32, h as i32);
        let y0 = sy - spread;
        let y1 = sy + hi + spread;
        let x0 = sx - spread;
        let x1 = sx + wi + spread;
        let inner_l = sx + r;
        let inner_r = sx + wi - r;
        let inner_t = sy + r;
        let inner_b = sy + hi - r;
        // The (un-offset) BODY silhouette. The shadow is offset down by `dy`, so its
        // halo overlaps the body's top strip — and a TRANSLUCENT body (panels/popups)
        // would let that overlap bleed through as a dark edge band. Skip any pixel
        // inside the real body so the shadow is purely the outside halo.
        let (bl, br, bt, bb) = (x + r, x + wi - r, y + r, y + hi - r);
        for py in y0..y1 {
            for px in x0..x1 {
                let bdx = (bl - px).max(px - br).max(0);
                let bdy = (bt - py).max(py - bb).max(0);
                let in_body = if bdx == 0 || bdy == 0 {
                    bdx.max(bdy) <= r
                } else {
                    isqrt((bdx * bdx + bdy * bdy) as u32) as i32 <= r
                };
                if in_body {
                    continue;
                }
                // Distance from the rounded-rect's inner box, in pixels.
                let ddx = (inner_l - px).max(px - inner_r).max(0);
                let ddy = (inner_t - py).max(py - inner_b).max(0);
                // Straight edges need no sqrt; only the rounded corners do.
                // (Inside the offset silhouette but outside the body — the `dy`
                // strip below the card — is full-strength shadow; skipping it
                // left a see-through band under every card.)
                let dist = if ddx == 0 && ddy == 0 {
                    0
                } else if ddx == 0 {
                    ddy
                } else if ddy == 0 {
                    ddx
                } else {
                    isqrt((ddx * ddx + ddy * ddy) as u32) as i32
                };
                let d = (dist - r).max(0);
                if d >= spread {
                    continue;
                }
                // Quadratic falloff reads softer than linear.
                let f = (spread - d) * (spread - d) / spread;
                let a = (alpha as i32 * f / spread).clamp(0, 255) as u32;
                if a > 0 {
                    self.blend_px(px, py, a << 24);
                }
            }
        }
    }
}
