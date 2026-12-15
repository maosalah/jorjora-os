//! `Canvas` compositing: window/surface blits, present, cursor stamping.

use alloc::vec::Vec;

use crate::surface::Surface;

use super::*;

impl Canvas {

    /// Draw the arrow mouse cursor with its tip at (mx, my). Composited last.
    pub fn draw_cursor(&mut self, mx: i32, my: i32) {
        let (ox, oy) = (mx - self.cursor_hx, my - self.cursor_hy);
        let (cw, ch) = (self.cursor_w, self.cursor_h);
        for j in 0..ch as i32 {
            for i in 0..cw as i32 {
                let p = self.cursor_px[(j as u32 * cw + i as u32) as usize];
                if (p >> 24) & 0xff != 0 {
                    self.blend_px(ox + i, oy + j, p);
                }
            }
        }
    }

    /// Push the whole backbuffer to the real framebuffer in one copy.
    pub fn present(&self) {
        if let Some((base, stride)) = self.fb {
            // Direct userspace copy into the mapped framebuffer — no syscall.
            let w = self.w as usize;
            let h = self.h as usize;
            if stride == w {
                unsafe { core::ptr::copy_nonoverlapping(self.buf.as_ptr(), base, w * h); }
            } else {
                for row in 0..h {
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            self.buf.as_ptr().add(row * w),
                            base.add(row * stride),
                            w,
                        );
                    }
                }
            }
            // Screen-mapped only: tell the display backend the whole screen
            // changed (the virtio-gpu backend issues its explicit host flush;
            // a no-op under BGA). An SHM client's own surface (`screen == false`)
            // has nothing to flush — the compositor reads it via COMMIT instead.
            if self.screen {
                sys::fb_flush(0, 0, self.w, self.h);
            }
        } else {
            sys::fb_present(&self.buf, 0, 0, self.w, self.h);
        }
    }

    /// Like [`present`], but for a mapped target: compare each backbuffer row
    /// against what the target already holds, copy ONLY the rows that differ,
    /// and return the changed row span `(y0, y1)` (exclusive), or `None` when
    /// nothing changed. An SHM window client uses this to commit just the rows
    /// that really changed — the compositor then recomposes and presents that
    /// sub-region instead of the whole window. The compare pass is one linear
    /// read of both buffers; the savings (skipped copies, and a far smaller
    /// compositor blend + present) dwarf it whenever a frame is mostly static.
    /// Falls back to a full present (returning the full span) with no mapping.
    pub fn present_diff(&self) -> Option<(u32, u32)> {
        let (base, stride) = match self.fb {
            Some(m) => m,
            None => {
                sys::fb_present(&self.buf, 0, 0, self.w, self.h);
                return Some((0, self.h));
            }
        };
        let w = self.w as usize;
        let h = self.h as usize;
        if self.buf.len() < w * h {
            return None; // corrupted dims — same guard as the other raw paths
        }
        let mut first: Option<usize> = None;
        let mut last = 0usize;
        for row in 0..h {
            let src = &self.buf[row * w..row * w + w];
            // SAFETY: the mapped target is at least `stride`-wide per row for
            // `h` rows (set_mapped_fb contract, same as `present`).
            let dst = unsafe { core::slice::from_raw_parts(base.add(row * stride), w) };
            if src != dst {
                if first.is_none() {
                    first = Some(row);
                }
                last = row + 1;
            }
        }
        let y0 = first?;
        for row in y0..last {
            unsafe {
                core::ptr::copy_nonoverlapping(self.buf.as_ptr().add(row * w), base.add(row * stride), w);
            }
        }
        if self.screen {
            sys::fb_flush(0, y0 as u32, self.w, (last - y0) as u32);
        }
        Some((y0 as u32, last as u32))
    }

    /// Copy a w×h region of the backbuffer into `dst` (cleared first; off-screen
    /// pixels read as 0). Ignores the clip — reads raw pixels. Used to cache a
    /// rendered window so dragging can re-blit it instead of re-rendering.
    pub fn read_region(&self, x: i32, y: i32, w: u32, h: u32, dst: &mut Vec<u32>) {
        dst.clear();
        let wu = w as usize;
        dst.reserve(wu * h as usize);
        // Clip the x span once; each row is then one `extend_from_slice` (plus
        // zero-fill for any off-screen head/tail) instead of a per-pixel loop.
        let x0 = x.clamp(0, self.w as i32);
        let x1 = (x + w as i32).clamp(0, self.w as i32);
        let head = (x0 - x).max(0) as usize; // dst pixels left of the screen
        let span = (x1 - x0).max(0) as usize;
        let tail = wu - head - span;
        // Same anti-corruption guard as the other raw-buffer paths: if w/h
        // disagree with the backing buffer, read as all-zero rather than panic.
        if self.buf.len() < (self.w as usize) * (self.h as usize) {
            dst.resize(wu * h as usize, 0);
            return;
        }
        for j in 0..h as i32 {
            let py = y + j;
            if py < 0 || py >= self.h as i32 || span == 0 {
                dst.resize(dst.len() + wu, 0);
                continue;
            }
            let row = py as usize * self.w as usize + x0 as usize;
            dst.resize(dst.len() + head, 0);
            dst.extend_from_slice(&self.buf[row..row + span]);
            dst.resize(dst.len() + tail, 0);
        }
    }

    /// Seed this (device-resolution) canvas by `factor`× nearest-upscaling a
    /// region of `src` (a `stride`-wide source buffer) starting at `(sx, sy)`.
    /// Used to fill a supersample tile with the real backdrop so translucent UI
    /// drawn on top blends correctly; the matching downsample restores it exactly.
    pub fn fill_upscaled(&mut self, src: &[u32], stride: u32, sx: i32, sy: i32, factor: u32) {
        if stride == 0 {
            return;
        }
        let f = factor.max(1) as i32;
        let sh = (src.len() as u32 / stride) as i32;
        if sh <= 0 {
            return;
        }
        // usize math (no u32 overflow) + an up-front bounds guard: a corrupted
        // `stride`/`w`/`h` (heap corruption has been observed writing a stray value
        // into a window's geometry) must bail out, never index out of bounds and
        // panic the compositor to death. Same hardening as Canvas::idx. The clamps
        // below then keep every source index within `src` by construction.
        let buf_len = self.buf.len();
        if buf_len < (self.w as usize).saturating_mul(self.h as usize) {
            return;
        }
        let (w, h, stride_us) = (self.w as usize, self.h as usize, stride as usize);
        let mut prev_syy = usize::MAX;
        for dy in 0..h {
            let syy = (sy + dy as i32 / f).clamp(0, sh - 1) as usize;
            let drow = dy * w;
            // A block of `factor` output rows shares one source row: build the
            // first with per-pixel runs, then memmove-duplicate it for the rest.
            if syy == prev_syy && dy > 0 {
                self.buf.copy_within(drow - w..drow, drow);
                continue;
            }
            prev_syy = syy;
            let srow = syy * stride_us;
            let mut dx = 0usize;
            while dx < w {
                let sxx = (sx + dx as i32 / f).clamp(0, stride as i32 - 1) as usize;
                let v = src[srow + sxx];
                // This source pixel covers the rest of its `factor`-wide block.
                let run = ((f as usize) - dx % (f as usize)).min(w - dx);
                self.buf[drow + dx..drow + dx + run].fill(v);
                dx += run;
            }
        }
    }

    /// Snapshot the entire backbuffer into `dst` — used to cache a static
    /// background (e.g. an upscaled wallpaper) so animation frames can restore it
    /// with `restore_buf` instead of re-rendering it.
    pub fn capture_buf(&self, dst: &mut Vec<u32>) {
        dst.clear();
        dst.extend_from_slice(&self.buf);
    }

    /// Overwrite the entire backbuffer from a same-sized cached snapshot.
    pub fn restore_buf(&mut self, src: &[u32]) {
        if src.len() == self.buf.len() {
            self.buf.copy_from_slice(src);
        }
    }

    /// Blit a tightly-packed opaque `src` (w×h) to (x, y), respecting the clip.
    /// Hardened: the effective height is derived from `src`'s real length, so a
    /// corrupted/mismatched `(w, h)` can never index past the buffer (which was
    /// crashing the compositor at this exact line). `put` already clips writes.
    pub fn blit_opaque(&mut self, x: i32, y: i32, w: u32, h: u32, src: &[u32]) {
        // A tightly-packed (stride == w) opaque blit is exactly an opaque RGB blit;
        // reuse its per-row copy_from_slice fast path instead of a per-pixel loop.
        self.blit_rgb(x, y, w, h, w, src);
    }

    /// Render a window into its own `Surface` by redirecting all drawing into the
    /// surface's (window-local) buffer: the closure draws with the same absolute
    /// coordinates it always has, but `(ox, oy)` (the window's top-left) is
    /// subtracted so it lands in the surface. Afterwards the rounded-card
    /// silhouette is baked into the surface's alpha channel so it composites over
    /// the desktop + drop shadow. `radius` is the window corner radius.
    pub fn render_window<F: FnOnce(&mut Canvas)>(&mut self, surf: &mut Surface, ox: i32, oy: i32, radius: u32, f: F) {
        // Supersample small/medium windows at 2× (shapes, icons + corners smooth);
        // large ones render 1× so a 4×-pixel device buffer can't blow the heap.
        let s: i32 = if surf.w * surf.h <= WIN_SS_MAX_PX { 2 } else { 1 };
        if s == 1 {
            core::mem::swap(&mut self.buf, &mut surf.px);
            let saved = (self.w, self.h, self.clip, self.origin);
            self.w = surf.w;
            self.h = surf.h;
            self.origin = (ox, oy);
            self.clip = (ox, oy, ox + surf.w as i32, oy + surf.h as i32);
            for p in self.buf.iter_mut() {
                *p = 0; // fully transparent
            }
            f(self);
            bake_round_alpha(&mut self.buf, surf.w, surf.h, radius as i32);
            core::mem::swap(&mut self.buf, &mut surf.px);
            self.w = saved.0;
            self.h = saved.1;
            self.clip = saved.2;
            self.origin = saved.3;
            return;
        }

        // 2× supersampled path: render into a device-resolution scratch buffer at
        // `scale = s` (the closure keeps drawing in LOGICAL/absolute coords), bake
        // the rounded silhouette at device radius, then box-downsample (alpha-
        // aware) into the 1× surface.
        let (dw, dh) = (surf.w * s as u32, surf.h * s as u32);
        let mut dev = core::mem::take(&mut self.ss_win);
        dev.clear();
        dev.resize((dw * dh) as usize, 0);
        core::mem::swap(&mut self.buf, &mut dev); // self.buf = device scratch
        let saved = (self.w, self.h, self.clip, self.origin, self.scale);
        self.w = dw;
        self.h = dh;
        self.scale = s;
        self.origin = (ox * s, oy * s);
        self.clip = (ox * s, oy * s, (ox + surf.w as i32) * s, (oy + surf.h as i32) * s);
        f(self);
        bake_round_alpha(&mut self.buf, dw, dh, radius as i32 * s);
        // Downsample the device scratch (self.buf) into the 1× surface.
        self.scale = 1; // resolve_downsample_argb is device-space
        self.resolve_downsample_argb(s as u32, &mut surf.px, surf.w);
        // Restore + stash the scratch for reuse.
        core::mem::swap(&mut self.buf, &mut dev);
        self.ss_win = dev;
        self.w = saved.0;
        self.h = saved.1;
        self.clip = saved.2;
        self.origin = saved.3;
        self.scale = saved.4;
    }

    /// Alpha-blend a cached drop-shadow texture onto the backbuffer for a window
    /// at (x, y). The shadow is black; only its per-pixel alpha varies. Clipped to
    /// the active damage region.
    pub fn blit_shadow(&mut self, x: i32, y: i32, sh: &ShadowTex) {
        // Guard: only sample `alpha` when it is actually sized for tw×th. A
        // valid-but-unsized texture (e.g. a degenerate/zero dimension that left
        // the buffer empty) must not be indexed, or the blit reads out of bounds.
        if !sh.valid || sh.tw == 0 || sh.th == 0 || sh.alpha.len() < (sh.tw as usize) * (sh.th as usize) {
            return;
        }
        let ox = x + sh.off_x;
        let oy = y + sh.off_y;
        let (cx0, cy0, cx1, cy1) = self.clip;
        let x0 = ox.max(cx0);
        let y0 = oy.max(cy0);
        let x1 = (ox + sh.tw as i32).min(cx1);
        let y1 = (oy + sh.th as i32).min(cy1);
        let mut py = y0;
        while py < y1 {
            let row = ((py - oy) as u32 * sh.tw) as usize;
            let mut px = x0;
            while px < x1 {
                let a = sh.alpha[row + (px - ox) as usize] as u32;
                if a != 0 {
                    if let Some(k) = self.idx(px, py) {
                        // Premultiplied black (rgb already 0); over_premul reduces
                        // to dst·(255−a)/255, the same darkening as before.
                        self.buf[k] = over_premul(self.buf[k], a << 24) & 0x00ff_ffff;
                    }
                }
                px += 1;
            }
            py += 1;
        }
    }

    /// Composite a window's PREMULTIPLIED surface onto the backbuffer at (x, y)
    /// (clipped). Only the intersection of the surface rect and the active clip is
    /// touched, so a window outside the current damage region costs nothing. The
    /// backbuffer is opaque, so the premultiplied `over` result is masked back to
    /// `0x00RRGGBB` to keep the framebuffer convention.
    pub fn blit_surface(&mut self, x: i32, y: i32, surf: &Surface) {
        // origin is 0 during compositing, so screen coords map to the buffer 1:1;
        // clip the span once per row instead of paying idx()'s clip + bounds
        // Option per pixel (this runs over every visible window each compose).
        let (cx0, cy0, cx1, cy1) = self.clip;
        let x0 = x.max(cx0).max(0);
        let y0 = y.max(cy0).max(0);
        let x1 = (x + surf.w as i32).min(cx1).min(self.w as i32);
        let y1 = (y + surf.h as i32).min(cy1).min(self.h as i32);
        if x0 >= x1 {
            return;
        }
        let buf_len = self.buf.len();
        let mut py = y0;
        while py < y1 {
            let srow = ((py - y) as u32 * surf.w) as usize + (x0 - x) as usize;
            let drow = (py as u32 * self.w) as usize + x0 as usize;
            let mut len = (x1 - x0) as usize;
            // Bounds-checked spans: corrupted surf/canvas dims must shorten the
            // run (skipping pixels), never index past either buffer and panic.
            if srow >= surf.px.len() || drow >= buf_len {
                py += 1;
                continue;
            }
            len = len.min(surf.px.len() - srow).min(buf_len - drow);
            for k in 0..len {
                let s = surf.px[srow + k];
                let a = s >> 24;
                if a == 255 {
                    // Opaque interior (the whole card off the corner arcs).
                    self.buf[drow + k] = s & 0x00ff_ffff;
                } else if a != 0 {
                    self.buf[drow + k] = over_premul(self.buf[drow + k], s) & 0x00ff_ffff;
                }
            }
            py += 1;
        }
    }

    /// Composite a PREMULTIPLIED window surface with an animation transform:
    /// `scale_q8` (256 = 1.0, scaled about the window's center via nearest
    /// sampling) and `opacity` (0..255, faded via [`scale_premul`] so all four
    /// premultiplied channels stay consistent). Used for window open / close /
    /// minimize effects. Clip-intersected like `blit_surface`.
    pub fn blit_surface_anim(&mut self, x: i32, y: i32, surf: &Surface, scale_q8: u32, opacity: u8) {
        let scale = scale_q8.max(1) as i32;
        let sw = surf.w as i32;
        let sh = surf.h as i32;
        // Scaled on-screen size, centered on the window's center point.
        let dw = sw * scale / 256;
        let dh = sh * scale / 256;
        let ox = x + (sw - dw) / 2;
        let oy = y + (sh - dh) / 2;

        let (cx0, cy0, cx1, cy1) = self.clip;
        let x0 = ox.max(cx0);
        let y0 = oy.max(cy0);
        let x1 = (ox + dw).min(cx1);
        let y1 = (oy + dh).min(cy1);
        let opa = opacity as u32;

        let mut py = y0;
        while py < y1 {
            let sj = (((py - oy) * 256) / scale).clamp(0, sh - 1);
            let row = (sj as u32 * surf.w) as usize;
            let mut px = x0;
            while px < x1 {
                let si = (((px - ox) * 256) / scale).clamp(0, sw - 1);
                let s = surf.px.get(row + si as usize).copied().unwrap_or(0);
                if (s >> 24) != 0 {
                    let faded = scale_premul(s, opa);
                    if (faded >> 24) != 0 {
                        if let Some(k) = self.idx(px, py) {
                            self.buf[k] = over_premul(self.buf[k], faded) & 0x00ff_ffff;
                        }
                    }
                }
                px += 1;
            }
            py += 1;
        }
    }

    /// Present only a sub-rectangle of the backbuffer (clipped). Used for the
    /// software cursor so idle mouse movement touches a tiny region instead of
    /// pushing the full 3 MB framebuffer every frame.
    pub fn present_rect(&mut self, x: i32, y: i32, w: u32, h: u32) {
        let (cx, cy, cw, ch) = self.clip_rect(x, y, w, h);
        if cw == 0 || ch == 0 {
            return;
        }
        // Mapped framebuffer: copy just the damaged rows straight into it, in
        // userspace — no syscall, no scratch buffer.
        if let Some((base, stride)) = self.fb {
            let src_w = self.w as usize;
            for j in 0..ch as usize {
                let src = ((cy as usize + j) * src_w) + cx as usize;
                let dst = ((cy as usize + j) * stride) + cx as usize;
                unsafe {
                    core::ptr::copy_nonoverlapping(self.buf.as_ptr().add(src), base.add(dst), cw as usize);
                }
            }
            if self.screen {
                sys::fb_flush(cx as u32, cy as u32, cw, ch);
            }
            return;
        }
        // Never grow the scratch buffer (no-free allocator): oversized regions
        // just do a full present instead.
        if (cw as usize) * (ch as usize) > self.scratch.capacity() {
            self.present();
            return;
        }
        self.scratch.clear();
        for j in 0..ch as i32 {
            let row = ((cy + j) as u32 * self.w) as usize;
            for i in 0..cw as i32 {
                self.scratch.push(self.buf[row + (cx + i) as usize]);
            }
        }
        sys::fb_present(&self.scratch, cx as u32, cy as u32, cw, ch);
    }

    /// Clip (x, y, w, h) to the canvas; returns (x, y, w, h) with zero size if
    /// fully off-screen.
    pub(super) fn clip_rect(&self, x: i32, y: i32, w: u32, h: u32) -> (i32, i32, u32, u32) {
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w as i32).min(self.w as i32);
        let y1 = (y + h as i32).min(self.h as i32);
        if x1 <= x0 || y1 <= y0 {
            (x0, y0, 0, 0)
        } else {
            (x0, y0, (x1 - x0) as u32, (y1 - y0) as u32)
        }
    }

    /// Drop the recorded cursor position without restoring (the caller has just
    /// repainted the whole desktop, so the stale save-under is meaningless).
    pub fn invalidate_cursor(&mut self) {
        self.cur_at = None;
    }

    /// Erase the stamped cursor by restoring the saved desktop pixels. Returns the
    /// clipped rect that changed (for a follow-up `present_rect`), if any.
    pub fn unstamp_cursor(&mut self) -> Option<(i32, i32, u32, u32)> {
        let (ox, oy, cw, ch) = self.cur_at.take()?;
        for j in 0..ch as i32 {
            for i in 0..cw as i32 {
                if let Some(k) = self.idx(ox + i, oy + j) {
                    self.buf[k] = self.cur_backup[(j as u32 * cw + i as u32) as usize];
                }
            }
        }
        Some(self.clip_rect(ox, oy, cw, ch))
    }

    /// Save the desktop pixels under the cursor (placed by its hotspot) then stamp
    /// the sprite. Returns the clipped rect that changed.
    pub fn stamp_cursor(&mut self, x: i32, y: i32) -> (i32, i32, u32, u32) {
        let (ox, oy) = (x - self.cursor_hx, y - self.cursor_hy);
        let (cw, ch) = (self.cursor_w, self.cursor_h);
        for j in 0..ch as i32 {
            for i in 0..cw as i32 {
                let v = self.idx(ox + i, oy + j).map(|k| self.buf[k]).unwrap_or(0);
                self.cur_backup[(j as u32 * cw + i as u32) as usize] = v;
            }
        }
        self.draw_cursor(x, y);
        self.cur_at = Some((ox, oy, cw, ch));
        self.clip_rect(ox, oy, cw, ch)
    }
}
