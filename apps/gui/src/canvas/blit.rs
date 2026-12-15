//! `Canvas` blitting: image/RGB blits, downsample capture, wallpaper.

use alloc::vec::Vec;

use super::*;

impl Canvas {

    /// Blit an `0xAARRGGBB` image buffer at (x, y), alpha-blended and clipped.
    pub fn blit_image(&mut self, x: i32, y: i32, iw: u32, ih: u32, px: &[u32]) {
        self.blit_image_scaled(x, y, iw, ih, px, 1);
    }

    /// Blit a `draw_w`×`draw_h` window from a `stride`-wide source buffer as
    /// OPAQUE RGB (the source alpha byte is forced to 0xFF). Used to composite a
    /// client's shared-memory surface, whose pixels are written by a `Canvas`
    /// (which stores colors with a zero alpha byte). Respects origin + clip.
    pub fn blit_rgb(&mut self, x: i32, y: i32, draw_w: u32, draw_h: u32, stride: u32, px: &[u32]) {
        if stride == 0 || draw_w == 0 {
            return;
        }
        // Fast path (scale 1): an opaque blit is a per-row `copy_from_slice` — clip
        // the span ONCE per row, then memcpy the run instead of paying a per-pixel
        // clip + Option + alpha-blend (this is the hottest path: a window's whole
        // shared-memory content). Source pixels are Canvas-written (alpha byte 0)
        // and the backbuffer never reads its own alpha, so the copy is exact.
        if self.scale == 1 {
            let (ox, oy) = self.origin;
            let (cx0, cy0, cx1, cy1) = self.clip;
            let (w, h) = (self.w as i32, self.h as i32);
            let buf_len = self.buf.len();
            for j in 0..draw_h as i32 {
                let ya = y + j;
                if ya < cy0 || ya >= cy1 {
                    continue;
                }
                let ly = ya - oy;
                if ly < 0 || ly >= h {
                    continue;
                }
                // Absolute x span clipped to the clip-rect AND the local buffer width.
                let xa0 = x.max(cx0).max(ox);
                let xa1 = (x + draw_w as i32).min(cx1).min(ox + w);
                if xa0 >= xa1 {
                    continue;
                }
                let mut len = (xa1 - xa0) as usize;
                let si0 = (j as u32 * stride) as usize + (xa0 - x) as usize;
                if si0 >= px.len() {
                    continue;
                }
                len = len.min(px.len() - si0);
                let di0 = (ly as u32 * self.w) as usize + (xa0 - ox) as usize;
                if di0 >= buf_len {
                    continue;
                }
                len = len.min(buf_len - di0);
                if len > 0 {
                    self.buf[di0..di0 + len].copy_from_slice(&px[si0..si0 + len]);
                }
            }
            return;
        }
        // Supersample fallback (scale > 1): per-pixel.
        for j in 0..draw_h as i32 {
            let row = (j as u32 * stride) as usize;
            for i in 0..draw_w as i32 {
                let idx = row + i as usize;
                if idx >= px.len() {
                    return;
                }
                self.blend_px(x + i, y + j, px[idx] | 0xFF00_0000);
            }
        }
    }

    /// Like [`blit_rgb`] but composites each pixel at a global `alpha` (0..255)
    /// over the existing backdrop — a glassy/translucent window whose content lets
    /// the wallpaper show through.
    pub fn blit_rgb_glass(&mut self, x: i32, y: i32, draw_w: u32, draw_h: u32, stride: u32, px: &[u32], alpha: u32) {
        if stride == 0 || draw_w == 0 {
            return;
        }
        let a = (alpha & 0xff) << 24;
        // Fast path (scale 1): clip the span once per row (same shape as
        // `blit_rgb`), then blend the run directly — no per-pixel clip + Option.
        // This is a glassy window's whole content, run per streamed frame.
        if self.scale == 1 {
            let (ox, oy) = self.origin;
            let (cx0, cy0, cx1, cy1) = self.clip;
            let (w, h) = (self.w as i32, self.h as i32);
            let buf_len = self.buf.len();
            for j in 0..draw_h as i32 {
                let ya = y + j;
                if ya < cy0 || ya >= cy1 {
                    continue;
                }
                let ly = ya - oy;
                if ly < 0 || ly >= h {
                    continue;
                }
                let xa0 = x.max(cx0).max(ox);
                let xa1 = (x + draw_w as i32).min(cx1).min(ox + w);
                if xa0 >= xa1 {
                    continue;
                }
                let mut len = (xa1 - xa0) as usize;
                let si0 = (j as u32 * stride) as usize + (xa0 - x) as usize;
                if si0 >= px.len() {
                    continue;
                }
                len = len.min(px.len() - si0);
                let di0 = (ly as u32 * self.w) as usize + (xa0 - ox) as usize;
                if di0 >= buf_len {
                    continue;
                }
                len = len.min(buf_len - di0);
                for k in 0..len {
                    self.buf[di0 + k] = blend(self.buf[di0 + k], a | (px[si0 + k] & 0x00ff_ffff));
                }
            }
            return;
        }
        // Supersample fallback (scale > 1): per-pixel.
        for j in 0..draw_h as i32 {
            let row = (j as u32 * stride) as usize;
            for i in 0..draw_w as i32 {
                let idx = row + i as usize;
                if idx >= px.len() {
                    return;
                }
                self.blend_px(x + i, y + j, a | (px[idx] & 0x00ff_ffff));
            }
        }
    }

    /// Downsample the backbuffer by `factor` (box-averaging each block) into
    /// `dst` — a cheap blur source for the launcher's frosted background. Returns
    /// the downsampled `(w, h)`.
    pub fn capture_downsample(&self, dst: &mut Vec<u32>, factor: u32) -> (u32, u32) {
        let f = factor.max(1);
        let (dw, dh) = (self.w / f, self.h / f);
        dst.clear();
        dst.resize((dw * dh) as usize, 0);
        let n = (f * f) as u32;
        for dy in 0..dh {
            for dx in 0..dw {
                let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                for j in 0..f {
                    let row = ((dy * f + j) * self.w) as usize;
                    for i in 0..f {
                        let p = self.buf[row + (dx * f + i) as usize];
                        r += (p >> 16) & 0xff;
                        g += (p >> 8) & 0xff;
                        b += p & 0xff;
                    }
                }
                dst[(dy * dw + dx) as usize] = ((r / n) << 16) | ((g / n) << 8) | (b / n);
            }
        }
        (dw, dh)
    }

    /// Resolve a supersampled render: box-average each `factor`×`factor` block of
    /// this canvas into `dst` (a present surface of `dst_stride` pixels per row,
    /// holding at least `(self.w/factor)`×`(self.h/factor)` pixels). Averaging N²
    /// samples per output pixel is *real* anti-aliasing — every shape, glyph and
    /// image edge is smoothed, not just the curves a coverage rasterizer knows
    /// about. Draw the whole UI at N× into this canvas, then call this to produce
    /// the 1× image. RGB only (opaque); the high byte is left 0.
    pub fn resolve_downsample(&self, factor: u32, dst: &mut [u32], dst_stride: u32) {
        let f = factor.max(1);
        let (dw, dh) = (self.w / f, self.h / f);
        let n = (f * f) as u32;
        // Defense in depth: never read past the backing buffer if w/h disagree
        // with it (a corrupted dimension). The reads span up to w*h.
        if self.buf.len() < (self.w * self.h) as usize {
            return;
        }
        // Fast path: 2× box filter — the only factor used full-screen, run every
        // frame. Averages each 2×2 block with SWAR-within-a-register math (R+B in
        // one lane, G in another), so it replaces 4 channel-extractions + 3 integer
        // divides + per-pixel bounds checks with a handful of adds/shifts. Output is
        // bit-identical to the generic loop (truncating average, n=4 → >>2). After
        // one upfront dst-bounds check the inner reads/writes are provably in range,
        // so they use unchecked indexing.
        if f == 2 {
            let w = self.w as usize;
            let dws = dst_stride as usize;
            let (dwu, dhu) = (dw as usize, dh as usize);
            if dhu > 0 && dst.len() >= (dhu - 1) * dws + dwu {
                let src = self.buf.as_slice();
                for dy in 0..dhu {
                    let r0 = (dy * 2) * w;
                    let r1 = r0 + w;
                    let drow = dy * dws;
                    for dx in 0..dwu {
                        let s = dx * 2;
                        unsafe {
                            let p00 = *src.get_unchecked(r0 + s);
                            let p01 = *src.get_unchecked(r0 + s + 1);
                            let p10 = *src.get_unchecked(r1 + s);
                            let p11 = *src.get_unchecked(r1 + s + 1);
                            let rb = (p00 & 0x00ff_00ff) + (p01 & 0x00ff_00ff)
                                + (p10 & 0x00ff_00ff) + (p11 & 0x00ff_00ff);
                            let g = (p00 & 0x0000_ff00) + (p01 & 0x0000_ff00)
                                + (p10 & 0x0000_ff00) + (p11 & 0x0000_ff00);
                            *dst.get_unchecked_mut(drow + dx) =
                                ((rb >> 2) & 0x00ff_00ff) | ((g >> 2) & 0x0000_ff00);
                        }
                    }
                }
                return;
            }
        }
        for dy in 0..dh {
            let drow = (dy * dst_stride) as usize;
            for dx in 0..dw {
                let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                for j in 0..f {
                    let row = ((dy * f + j) * self.w) as usize;
                    for i in 0..f {
                        let p = self.buf[row + (dx * f + i) as usize];
                        r += (p >> 16) & 0xff;
                        g += (p >> 8) & 0xff;
                        b += p & 0xff;
                    }
                }
                let idx = drow + dx as usize;
                if idx < dst.len() {
                    dst[idx] = ((r / n) << 16) | ((g / n) << 8) | (b / n);
                }
            }
        }
    }

    /// Like [`resolve_downsample`], but compares each output pixel with what
    /// `dst` already holds, writes only the differences, and returns the changed
    /// OUTPUT row span `(y0, y1)` (exclusive) — or `None` when the frame is
    /// identical. SHM window clients resolve into their shared surface with
    /// this and COMMIT the returned span as their damage rect, so the
    /// compositor recomposes just the rows that really changed (a caret blink
    /// is a few rows, not the window). Kept separate from `resolve_downsample`
    /// so the compositor's own supersample tiles don't pay the compare.
    pub fn resolve_downsample_diff(&self, factor: u32, dst: &mut [u32], dst_stride: u32) -> Option<(u32, u32)> {
        // Same hardening as resolve_downsample: never read past `buf` if the
        // canvas dimensions disagree with it.
        if self.buf.len() < (self.w as usize) * (self.h as usize) {
            return None;
        }
        let f = factor.max(1);
        let (dw, dh) = (self.w / f, self.h / f);
        let (dwu, dhu) = (dw as usize, dh as usize);
        let dws = dst_stride as usize;
        if dwu == 0 || dhu == 0 || dst.len() < (dhu - 1) * dws + dwu {
            return None;
        }
        let mut first: Option<usize> = None;
        let mut last = 0usize;
        let w = self.w as usize;
        let src = self.buf.as_slice();

        if f == 1 {
            // 1×: a straight copy — row-wise slice compare + memcpy of changed
            // rows (the canvas already stores framebuffer-format 0x00RRGGBB).
            for dy in 0..dhu {
                let srow = &src[dy * w..dy * w + dwu];
                let drow = dy * dws;
                if &dst[drow..drow + dwu] != srow {
                    dst[drow..drow + dwu].copy_from_slice(srow);
                    if first.is_none() {
                        first = Some(dy);
                    }
                    last = dy + 1;
                }
            }
        } else if f == 2 {
            // 2× SWAR box filter (bit-identical math to resolve_downsample's
            // fast path), with a compare-before-write per output pixel.
            for dy in 0..dhu {
                let r0 = (dy * 2) * w;
                let r1 = r0 + w;
                let drow = dy * dws;
                let mut row_changed = false;
                for dx in 0..dwu {
                    let s = dx * 2;
                    unsafe {
                        let p00 = *src.get_unchecked(r0 + s);
                        let p01 = *src.get_unchecked(r0 + s + 1);
                        let p10 = *src.get_unchecked(r1 + s);
                        let p11 = *src.get_unchecked(r1 + s + 1);
                        let rb = (p00 & 0x00ff_00ff) + (p01 & 0x00ff_00ff)
                            + (p10 & 0x00ff_00ff) + (p11 & 0x00ff_00ff);
                        let g = (p00 & 0x0000_ff00) + (p01 & 0x0000_ff00)
                            + (p10 & 0x0000_ff00) + (p11 & 0x0000_ff00);
                        let v = ((rb >> 2) & 0x00ff_00ff) | ((g >> 2) & 0x0000_ff00);
                        let d = dst.get_unchecked_mut(drow + dx);
                        if *d != v {
                            *d = v;
                            row_changed = true;
                        }
                    }
                }
                if row_changed {
                    if first.is_none() {
                        first = Some(dy);
                    }
                    last = dy + 1;
                }
            }
        } else {
            // Generic factor: same truncating box average as resolve_downsample.
            let n = f * f;
            for dy in 0..dhu {
                let drow = dy * dws;
                let mut row_changed = false;
                for dx in 0..dwu {
                    let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                    for j in 0..f as usize {
                        let row = (dy * f as usize + j) * w;
                        for i in 0..f as usize {
                            let p = src[row + dx * f as usize + i];
                            r += (p >> 16) & 0xff;
                            g += (p >> 8) & 0xff;
                            b += p & 0xff;
                        }
                    }
                    let v = ((r / n) << 16) | ((g / n) << 8) | (b / n);
                    if dst[drow + dx] != v {
                        dst[drow + dx] = v;
                        row_changed = true;
                    }
                }
                if row_changed {
                    if first.is_none() {
                        first = Some(dy);
                    }
                    last = dy + 1;
                }
            }
        }
        first.map(|y0| (y0 as u32, last as u32))
    }

    /// Like [`resolve_downsample`] but preserves the ALPHA channel — for window
    /// surfaces whose high byte is the rounded-card silhouette coverage. The
    /// source is already premultiplied (`bake_round_alpha` premultiplies), so a
    /// straight box-average of all four channels is the correct downsample (no
    /// dark fringe) and the result stays premultiplied for `blit_surface`.
    pub fn resolve_downsample_argb(&self, factor: u32, dst: &mut [u32], dst_stride: u32) {
        // Match the hardening on `resolve_downsample`: never read past `buf` if the
        // canvas dimensions disagree with it (e.g. a mid-swap supersample state) —
        // an OOB read here would fault or pull garbage into the composited frame.
        if self.buf.len() < (self.w as usize) * (self.h as usize) {
            return;
        }
        let f = factor.max(1);
        let (dw, dh) = (self.w / f, self.h / f);
        let n = (f * f) as u32;
        // Fast 2× path (see resolve_downsample): SWAR 2×2 average of all four
        // channels. R+B summed in one lane; A+G summed in a second lane shifted down
        // 8 (so A lands at bit 16, G at bit 0 — avoids the bit-24 overflow of summing
        // alpha in place), then shifted back. Bit-identical to the generic average.
        if f == 2 {
            let w = self.w as usize;
            let dws = dst_stride as usize;
            let (dwu, dhu) = (dw as usize, dh as usize);
            if dhu > 0 && dst.len() >= (dhu - 1) * dws + dwu {
                let src = self.buf.as_slice();
                for dy in 0..dhu {
                    let r0 = (dy * 2) * w;
                    let r1 = r0 + w;
                    let drow = dy * dws;
                    for dx in 0..dwu {
                        let s = dx * 2;
                        unsafe {
                            let p00 = *src.get_unchecked(r0 + s);
                            let p01 = *src.get_unchecked(r0 + s + 1);
                            let p10 = *src.get_unchecked(r1 + s);
                            let p11 = *src.get_unchecked(r1 + s + 1);
                            let rb = (p00 & 0x00ff_00ff) + (p01 & 0x00ff_00ff)
                                + (p10 & 0x00ff_00ff) + (p11 & 0x00ff_00ff);
                            let ag = ((p00 >> 8) & 0x00ff_00ff) + ((p01 >> 8) & 0x00ff_00ff)
                                + ((p10 >> 8) & 0x00ff_00ff) + ((p11 >> 8) & 0x00ff_00ff);
                            *dst.get_unchecked_mut(drow + dx) =
                                (((ag >> 2) & 0x00ff_00ff) << 8) | ((rb >> 2) & 0x00ff_00ff);
                        }
                    }
                }
                return;
            }
        }
        for dy in 0..dh {
            let drow = (dy * dst_stride) as usize;
            for dx in 0..dw {
                let (mut a, mut r, mut g, mut b) = (0u32, 0u32, 0u32, 0u32);
                for j in 0..f {
                    let row = ((dy * f + j) * self.w) as usize;
                    for i in 0..f {
                        let p = self.buf[row + (dx * f + i) as usize];
                        a += (p >> 24) & 0xff;
                        r += (p >> 16) & 0xff;
                        g += (p >> 8) & 0xff;
                        b += p & 0xff;
                    }
                }
                let idx = drow + dx as usize;
                if idx < dst.len() {
                    dst[idx] = ((a / n) << 24) | ((r / n) << 16) | ((g / n) << 8) | (b / n);
                }
            }
        }
    }

    /// Upscale a small RGB snapshot to fill the whole canvas with bilinear
    /// smoothing — the frosted-glass backdrop under the launcher. Writes opaque
    /// (the snapshot's alpha byte is 0, so a plain alpha blit would draw nothing).
    /// The box-averaged downsample already blurs; bilinear upscaling then removes
    /// the blockiness, giving a soft frost rather than a pixelated mosaic.
    pub fn blit_blur_fill(&mut self, src: &[u32], sw: u32, sh: u32) {
        if sw == 0 || sh == 0 || src.len() < (sw * sh) as usize {
            return;
        }
        let (dw, dh) = (self.w, self.h);
        // Never write past the backing buffer if w/h disagree with it (corruption).
        if self.buf.len() < (dw * dh) as usize {
            return;
        }
        let lerp = |a: u32, b: u32, f: u32| (a * (256 - f) + b * f) >> 8;
        let blend2 = |c00: u32, c10: u32, c01: u32, c11: u32, fx: u32, fy: u32| -> u32 {
            let mut out = 0u32;
            for s in [0u32, 8, 16] {
                let ch = |p: u32| (p >> s) & 0xff;
                let top = lerp(ch(c00), ch(c10), fx);
                let bot = lerp(ch(c01), ch(c11), fx);
                out |= lerp(top, bot, fy) << s;
            }
            out
        };
        // Honor the clip: a partial recompose (hover, cursor damage) must only
        // touch its damage rect. Writing the whole screen here clobbered every
        // tile/label drawn earlier outside the clip, and later cursor-only
        // presents then leaked that stale backbuffer as a "smeared" trail.
        let (cx0, cy0, cx1, cy1) = self.clip;
        let (x0, x1) = (cx0.max(0) as u32, (cx1.max(0) as u32).min(dw));
        let (y0, y1) = (cy0.max(0) as u32, (cy1.max(0) as u32).min(dh));
        for dy in y0..y1 {
            let syf = ((dy as u64 * 256 + 128) * sh as u64 / dh as u64).saturating_sub(128);
            let sy = (syf >> 8) as u32;
            let fy = (syf & 0xff) as u32;
            let sy1 = (sy + 1).min(sh - 1);
            for dx in x0..x1 {
                let sxf = ((dx as u64 * 256 + 128) * sw as u64 / dw as u64).saturating_sub(128);
                let sx = (sxf >> 8) as u32;
                let fx = (sxf & 0xff) as u32;
                let sx1 = (sx + 1).min(sw - 1);
                let c = blend2(
                    src[(sy * sw + sx) as usize],
                    src[(sy * sw + sx1) as usize],
                    src[(sy1 * sw + sx) as usize],
                    src[(sy1 * sw + sx1) as usize],
                    fx,
                    fy,
                );
                self.buf[(dy * dw + dx) as usize] = c;
            }
        }
    }

    /// Paint a full-screen background image (same dimensions as the canvas) into
    /// the active clip region — a fast per-row memcpy, so a partial recompose only
    /// touches the damaged rows.
    pub fn draw_wallpaper(&mut self, src: &[u32]) {
        let need = (self.w as usize) * (self.h as usize);
        // Guard BOTH buffers against a w/h that disagrees with the backing storage
        // (the corrupted/mid-swap state the other paths defend against), so the
        // row copy can never index past `buf` (or `src`).
        if src.len() < need || self.buf.len() < need {
            return;
        }
        let (cx0, cy0, cx1, cy1) = self.clip;
        let x0 = cx0.max(0) as usize;
        let x1 = cx1.clamp(cx0, self.w as i32) as usize;
        if x1 <= x0 {
            return;
        }
        let stride = self.w as usize;
        let mut y = cy0.max(0);
        let y1 = cy1.min(self.h as i32);
        while y < y1 {
            let base = y as usize * stride;
            self.buf[base + x0..base + x1].copy_from_slice(&src[base + x0..base + x1]);
            y += 1;
        }
    }

    /// Blit with integer nearest-neighbour scaling.
    pub fn blit_image_scaled(&mut self, x: i32, y: i32, iw: u32, ih: u32, px: &[u32], scale: u32) {
        let s = scale.max(1) as i32;
        for j in 0..ih as i32 {
            let row = (j as u32 * iw) as usize;
            for i in 0..iw as i32 {
                let sp = px[row + i as usize];
                for dy in 0..s {
                    for dx in 0..s {
                        self.blend_px(x + i * s + dx, y + j * s + dy, sp);
                    }
                }
            }
        }
    }

    /// Blit an `0xAARRGGBB` image into an arbitrary `dw`×`dh` box at `(x, y)`
    /// with bilinear sampling (smooth up- or down-scaling) and alpha blending.
    /// When `tint` is `Some`, the source RGB is discarded and every pixel is
    /// painted in the tint colour, keeping only the source's alpha coverage —
    /// the "icon font" recolour used to draw monochrome SVG glyphs in a UI tint.
    pub fn blit_image_fit(&mut self, x: i32, y: i32, dw: u32, dh: u32, src: &[u32], sw: u32, sh: u32, tint: Option<u32>) {
        if sw == 0 || sh == 0 || dw == 0 || dh == 0 || src.len() < (sw * sh) as usize {
            return;
        }
        let lerp = |a: u32, b: u32, f: u32| (a * (256 - f) + b * f) >> 8;
        // Premultiply a texel: scale RGB by its own alpha. Interpolating in this
        // space keeps a transparent texel from bleeding its (often black, or
        // garbage) RGB across the alpha edge — that bleed is the classic dark /
        // halo fringe around scaled sprites. We bilerp the premultiplied channels
        // and un-premultiply once at the end to hand `blend_px` straight alpha.
        let pm = |p: u32| -> (u32, u32, u32, u32) {
            let a = (p >> 24) & 0xff;
            (((p >> 16) & 0xff) * a / 255, ((p >> 8) & 0xff) * a / 255, (p & 0xff) * a / 255, a)
        };
        // Source column + weight per destination column, computed once (a
        // 64-bit divide per pixel is expensive under TCG).
        let cols: Vec<(u32, u32, u32)> = (0..dw)
            .map(|i| {
                let sxf = ((i as u64 * 256 + 128) * sw as u64 / dw as u64).saturating_sub(128);
                let sx = (sxf >> 8) as u32;
                (sx, (sx + 1).min(sw - 1), (sxf & 0xff) as u32)
            })
            .collect();
        for j in 0..dh {
            let syf = ((j as u64 * 256 + 128) * sh as u64 / dh as u64).saturating_sub(128);
            let sy = (syf >> 8) as u32;
            let fy = (syf & 0xff) as u32;
            let sy1 = (sy + 1).min(sh - 1);
            for (i, &(sx, sx1, fx)) in cols.iter().enumerate() {
                let (p00, p10) = (src[(sy * sw + sx) as usize], src[(sy * sw + sx1) as usize]);
                let (p01, p11) = (src[(sy1 * sw + sx) as usize], src[(sy1 * sw + sx1) as usize]);
                if tint.is_none() && (p00 & p10 & p01 & p11) >> 24 == 0xff {
                    // Opaque texels (photos): premultiplying is the identity, so
                    // bilerp the channels directly — no per-pixel divides.
                    let ch = |sh: u32| {
                        let c = |p: u32| (p >> sh) & 0xff;
                        lerp(lerp(c(p00), c(p10), fx), lerp(c(p01), c(p11), fx), fy)
                    };
                    self.blend_px(x + i as i32, y + j as i32, 0xff00_0000 | (ch(16) << 16) | (ch(8) << 8) | ch(0));
                    continue;
                }
                let (r00, g00, b00, a00) = pm(p00);
                let (r10, g10, b10, a10) = pm(p10);
                let (r01, g01, b01, a01) = pm(p01);
                let (r11, g11, b11, a11) = pm(p11);
                let bil = |c00: u32, c10: u32, c01: u32, c11: u32| {
                    lerp(lerp(c00, c10, fx), lerp(c01, c11, fx), fy)
                };
                let a = bil(a00, a10, a01, a11);
                if a == 0 {
                    continue;
                }
                let argb = match tint {
                    // Tint keeps only the (alpha) coverage; RGB is discarded.
                    Some(t) => (a << 24) | (t & 0x00ff_ffff),
                    None => {
                        // Un-premultiply the interpolated color back to straight α.
                        let r = (bil(r00, r10, r01, r11) * 255 / a).min(255);
                        let g = (bil(g00, g10, g01, g11) * 255 / a).min(255);
                        let b = (bil(b00, b10, b01, b11) * 255 / a).min(255);
                        (a << 24) | (r << 16) | (g << 8) | b
                    }
                };
                self.blend_px(x + i as i32, y + j as i32, argb);
            }
        }
    }
}
