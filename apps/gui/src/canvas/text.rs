//! `Canvas` text rendering: bitmap + TrueType glyphs, measuring.

use super::*;

impl Canvas {

    /// Render `text` from the active TrueType font at `px` pixels tall, baseline
    /// laid out from `y` (top of the line). Returns false if no TTF is loaded.
    pub(super) fn draw_text_ttf(&mut self, x: i32, y: i32, text: &str, fg: u32, px: u32, tracking: i32) -> bool {
        let mut ttf = match self.ttf.take() {
            Some(t) => t,
            None => return false,
        };
        // Supersample: rasterize glyphs at `px*scale` and place them in device
        // pixels, so the downsample produces crisp anti-aliased text. At scale 1
        // this is byte-identical to the un-scaled path. Layout stays logical
        // (callers measure in logical units); only the drawing is at device scale.
        let s = self.scale;
        let rpx = px * s as u32; // device glyph size
        let track = tracking * s;
        // Line-box contract: `y` is the top of a `px`-tall box and capitals are
        // optically CENTRED in it (Noto cap height ≈ 0.71 em → baseline at
        // 0.84 px puts the cap band at ≈ 0.13..0.84). So the usual
        // `top = rect.y + (rect.h - px) / 2` centres a label in a control.
        // (The old 3/4 baseline sat caps at the top of the box: every
        // "centred" button label rendered ~0.1 px too high.)
        let baseline = (y + px as i32 * 84 / 100) * s;
        let fg = fg & 0x00ff_ffff;
        // Accumulate the pen in sub-pixel precision and snap only each glyph's
        // draw origin. Rounding the *advance* per glyph let the error pile up, so
        // a fractional pen keeps every gap within ½px of true (even spacing).
        let mut pen = (x * s) as f32;
        if crate::text_layout::needs_shaping(text) {
            // Non-ASCII: full shaping (bidi, Arabic joining, GSUB/GPOS, fallback
            // faces). Positions are em-relative; scale to device pixels.
            let shaped = crate::text_layout::shape(&ttf, text);
            let em = rpx as f32;
            // Tracking goes between glyphs, except inside a cursive (Arabic)
            // join, where any gap would break the connection.
            let chars: alloc::vec::Vec<char> = if track != 0 { text.chars().collect() } else { alloc::vec::Vec::new() };
            let mut extra = 0i32;
            let mut prev_join = false;
            for (k, g) in shaped.glyphs.iter().enumerate() {
                if track != 0 {
                    let join = chars.get(g.cluster as usize).map_or(false, |&c| is_joining_script(c));
                    if k > 0 && !(join && prev_join) {
                        extra += track;
                    }
                    prev_join = join;
                }
                let gx0 = pen + g.x * em + extra as f32;
                let gy0 = (g.y * em + 0.5) as i32;
                if let Some(r) = crate::text_layout::raster(&mut ttf, g.face, g.gid, rpx) {
                    let origin = (gx0 + 0.5) as i32;
                    self.blit_coverage(origin + r.left, baseline - gy0 - r.top, r.w, r.h, &r.cov, fg);
                }
            }
            self.ttf = Some(ttf);
            return true;
        }
        for ch in text.chars() {
            if let Some(g) = crate::text_layout::raster_char(&mut ttf, ch as u32, rpx) {
                let origin = (pen + 0.5) as i32; // snap glyph origin to a whole device pixel
                let (gx, gy, gw, gh) = (origin + g.left, baseline - g.top, g.w, g.h);
                self.blit_coverage(gx, gy, gw, gh, &g.cov, fg);
                pen += g.advance_f + track as f32;
            } else {
                pen += (rpx / 2) as f32 + track as f32;
            }
        }
        self.ttf = Some(ttf);
        true
    }

    /// Blend one glyph coverage bitmap at device position (gx, gy).
    ///
    /// Anti-corruption guard: only walk the coverage buffer when the glyph's
    /// dimensions are sane AND match `cov`'s length. If a stray heap write
    /// clobbered a cached glyph (the old `draw_text_px` GPF), the dims/len
    /// disagree — skip it rather than index a corrupted slice and fault.
    fn blit_coverage(&mut self, gx: i32, gy: i32, gw: u32, gh: u32, cov: &[u8], fg: u32) {
        let area = gw as usize * gh as usize;
        if gw > 1024 || gh > 1024 || cov.len() != area {
            return;
        }
        for j in 0..gh as i32 {
            for i in 0..gw as i32 {
                let c = cov[(j as u32 * gw + i as u32) as usize];
                if c > 0 {
                    self.blend_dev(gx + i, gy + j, ((c as u32) << 24) | fg);
                }
            }
        }
    }

    /// Width in pixels of `text` at the given integer scale.
    pub fn text_width(text: &str, scale: u32) -> u32 {
        // text.len() as u32 * 8 * scale.max(1)
        text.chars().count() as u32 * 8 * scale.max(1)

    }

    /// Draw `text` directly into the backbuffer (no per-glyph syscall),
    /// anti-aliased. When `bg` is `Some`, the glyph cell is painted opaque first;
    /// when `None`, glyphs are blended over whatever is already there (for text
    /// over images). `scale` keeps the legacy metric: each cell is `8*scale` px.
    pub fn draw_text(&mut self, x: i32, y: i32, text: &str, fg: u32, bg: Option<u32>, scale: u32) {
        let s = scale.max(1);
        let cell = 8 * s;
        if self.ttf.is_some() {
            if let Some(b) = bg {
                // Background must match the PROPORTIONAL text width (sum of real
                // advances), not the fixed `text_width` estimate, or it under/over-
                // fills behind TTF text (inputs, selections, chips).
                let w = self.measure_text(text, s).max(0) as u32;
                self.fill_rect(x, y, w, cell, b);
            }
            self.draw_text_ttf(x, y, text, fg, cell, 0);
            return;
        }
        let mut cx = x;
        for &ch in text.as_bytes() {
            if let Some(b) = bg {
                self.fill_rect(cx, y, cell, cell, b);
            }
            self.draw_glyph_cell(cx, y, cell, cell, ch, fg);
            cx += cell as i32;
        }
    }

    /// Draw text monospaced in fixed `cw`×`ch` cells — one char per cell, each
    /// glyph centered in its cell. Uses the loaded TTF (crisp vector glyphs) when
    /// available, else the built-in bitmap. For terminal/grid alignment.
    ///
    /// Runs of a joining script (Arabic: letters plus the spaces between words,
    /// see [`joining_runs`]) are shaped instead — contextual forms, ligatures,
    /// right-to-left order — and laid out proportionally, centered in the cells
    /// the run occupies (shrunk to fit if wider), so the letters stay connected.
    pub fn draw_text_mono(&mut self, x: i32, y: i32, text: &str, fg: u32, cw: u32, ch: u32) {
        if let Some(mut ttf) = self.ttf.take() {
            // Supersample: rasterize at px*scale and lay out in device pixels (the
            // logical cell metrics are scaled). Identical at scale 1.
            let s = self.scale;
            let px = (ch.saturating_sub(3)).max(8) * s as u32; // device glyph height
            let baseline = (y + ch as i32 * 3 / 4) * s;
            let cwd = cw as i32 * s; // device cell width
            let fgc = fg & 0x00ff_ffff;
            let chars: alloc::vec::Vec<char> = text.chars().collect();
            let runs = if text.is_ascii() { alloc::vec::Vec::new() } else { joining_runs(&chars) };
            let mut next_run = runs.iter().peekable();
            let mut col = 0usize;
            while col < chars.len() {
                if let Some(&&(a, b)) = next_run.peek() {
                    if a == col {
                        next_run.next();
                        let seg: alloc::string::String = chars[a..b].iter().collect();
                        let x0 = x * s + a as i32 * cwd;
                        self.draw_mono_shaped(&mut ttf, x0, (b - a) as i32 * cwd, baseline, &seg, px, fgc);
                        col = b;
                        continue;
                    }
                }
                let c = chars[col];
                if c != ' ' {
                    if let Some(g) = crate::text_layout::raster_char(&mut ttf, c as u32, px) {
                        // Center the glyph's natural ADVANCE box in the cell and apply
                        // its left side bearing — proportional fonts then sit with even
                        // rhythm instead of each glyph floating centered by ink width.
                        let adv = g.advance_f as i32;
                        let gx = x * s + col as i32 * cwd + (cwd - adv) / 2 + g.left;
                        let gy = baseline - g.top;
                        self.blit_coverage(gx, gy, g.w, g.h, &g.cov, fgc);
                    }
                }
                col += 1;
            }
            self.ttf = Some(ttf);
        } else {
            let mut cx = x;
            for c in text.chars() {
                let b = if (c as u32) < 128 { c as u8 } else { b'?' };
                self.draw_glyph_cell(cx, y, cw, ch, b, fg);
                cx += cw as i32;
            }
        }
    }

    /// Shape `seg` (a joining-script run) right-to-left and draw it centered in
    /// the device span `[x0, x0 + span)`, rasterized smaller when its natural
    /// width would overflow the span (never below 60 % of `px`).
    #[allow(clippy::too_many_arguments)]
    fn draw_mono_shaped(&mut self, ttf: &mut crate::ttf::Ttf, x0: i32, span: i32, baseline: i32, seg: &str, px: u32, fg: u32) {
        let sh = crate::text_layout::shape_dir(ttf, seg, crate::text_layout::BaseDirection::Rtl);
        let rpx = fit_px(sh.width, px, span);
        let em = rpx as f32;
        let start = x0 as f32 + (span as f32 - sh.width * em) / 2.0;
        for g in sh.glyphs.iter() {
            let gx0 = start + g.x * em;
            let gy0 = (g.y * em + 0.5) as i32;
            if let Some(r) = crate::text_layout::raster(ttf, g.face, g.gid, rpx) {
                let origin = (gx0 + 0.5) as i32;
                self.blit_coverage(origin + r.left, baseline - gy0 - r.top, r.w, r.h, &r.cov, fg);
            }
        }
    }

    /// A monospace cell width matching the loaded font at glyph height `px`:
    /// the average advance over a-z/0-9, so `draw_text_mono` cells track the
    /// font's natural density instead of a fixed guess (fixes loose spacing).
    pub fn mono_cell_w(&mut self, px: u32) -> u32 {
        const SAMPLE: &str = "abcdefghijklmnopqrstuvwxyz0123456789";
        if let Some(mut ttf) = self.ttf.take() {
            let mut sum = 0.0f32;
            let mut n = 0u32;
            for c in SAMPLE.chars() {
                sum += ttf.raster(c as u32, px.max(1)).map(|g| g.advance_f).unwrap_or((px / 2) as f32);
                n += 1;
            }
            self.ttf = Some(ttf);
            (((sum / n as f32) + 0.9) as u32).max(4)
        } else {
            (px * 5 / 8).max(4)
        }
    }

    /// Draw a single glyph (anti-aliased, transparent background).
    pub fn draw_glyph(&mut self, x: i32, y: i32, ch: u8, fg: u32, scale: u32) {
        let cell = 8 * scale.max(1);
        self.draw_glyph_cell(x, y, cell, cell, ch, fg);
    }

    /// Draw text with extra `tracking` pixels between glyphs (futuristic letter
    /// spacing). Anti-aliased, transparent background.
    pub fn draw_text_tracked(&mut self, x: i32, y: i32, text: &str, fg: u32, scale: u32, tracking: i32) {
        let s = scale.max(1);
        let cell = 8 * s;
        if self.ttf.is_some() {
            self.draw_text_ttf(x, y, text, fg, cell, tracking);
            return;
        }
        let mut cx = x;
        for &ch in text.as_bytes() {
            self.draw_glyph_cell(cx, y, cell, cell, ch, fg);
            cx += cell as i32 + tracking;
        }
    }

    /// Fetch the source glyph bitmap for `ch` into a flat row buffer, returning
    /// (rows, glyph_width, glyph_height, bytes_per_row). Uses the loaded font if
    /// one is installed and has the glyph; otherwise the built-in 8×8.
    pub(super) fn source_glyph(&self, ch: u8) -> ([u8; 256], u32, u32, u32) {
        let mut rows = [0u8; 256];
        if let Some(f) = &self.font {
            // Bounded so the row buffer (256B) always fits: ≤32 wide, ≤64 tall.
            if f.width <= 32 && f.height <= 64 {
                if let Some(gi) = f.index_of(ch as u32) {
                    let bpr = f.bytes_per_row;
                    for y in 0..f.height {
                        for bx in 0..bpr {
                            let mut byte = 0u8;
                            for bit in 0..8 {
                                if f.bit(gi, bx * 8 + bit, y) {
                                    byte |= 1 << (7 - bit);
                                }
                            }
                            let idx = (y * bpr + bx) as usize;
                            if idx < rows.len() {
                                rows[idx] = byte;
                            }
                        }
                    }
                    return (rows, f.width, f.height, bpr);
                }
            }
        }
        // Built-in font: two EPX passes (8→16→32) give a smoothed 32×32 source
        // that the AA sampler downsamples to UI sizes — much cleaner than a plain
        // scale of the 8×8.
        let g = font::glyph(ch);
        let e32 = font::epx32(&font::epx16(&g));
        rows[..128].copy_from_slice(&e32);
        (rows, 32, 32, 4)
    }

    /// Rasterize one glyph into a `dst_w`×`dst_h` cell with bilinear-coverage
    /// anti-aliasing: each destination pixel samples the 1-bit source glyph at a
    /// continuous position and blends `fg` by the resulting coverage. A contrast
    /// stretch keeps edges tight (smooth, not blurry). Crisp 1:1 when the cell
    /// matches the glyph size; smoothed when up/down-scaled.
    pub(super) fn draw_glyph_cell(&mut self, x: i32, y: i32, dst_w: u32, dst_h: u32, ch: u8, fg: u32) {
        const LO: i32 = 72; // coverage contrast band (out of 255)
        const HI: i32 = 184;
        let (rows, gw, gh, bpr) = self.source_glyph(ch);
        let fg = fg & 0x00ff_ffff;
        let bit = |gx: i32, gy: i32| -> i32 {
            if gx < 0 || gy < 0 || gx >= gw as i32 || gy >= gh as i32 {
                return 0;
            }
            let off = (gy as u32 * bpr + gx as u32 / 8) as usize;
            if (rows[off] >> (7 - (gx as u32 % 8))) & 1 == 1 { 255 } else { 0 }
        };
        let (dw, dh) = (dst_w as i32, dst_h as i32);
        for dy in 0..dh {
            // Source sample position in 24.8 fixed point, texel-center aligned.
            let sy = (((2 * dy + 1) * gh as i32 * 128) / dh - 128).max(0);
            let (iy, fy) = (sy >> 8, sy & 255);
            for dx in 0..dw {
                let sx = (((2 * dx + 1) * gw as i32 * 128) / dw - 128).max(0);
                let (ix, fx) = (sx >> 8, sx & 255);
                // Bilinear over the 4 surrounding texels (each 0 or 255).
                let top = bit(ix, iy) * (256 - fx) + bit(ix + 1, iy) * fx;
                let bot = bit(ix, iy + 1) * (256 - fx) + bit(ix + 1, iy + 1) * fx;
                let cov = (top * (256 - fy) + bot * fy) >> 16; // 0..255
                let cov = ((cov - LO) * 255 / (HI - LO)).clamp(0, 255);
                if cov > 0 {
                    self.blend_px(x + dx, y + dy, ((cov as u32) << 24) | fg);
                }
            }
        }
    }

    /// Actual rendered width of `text` at `scale` — sums the proportional TTF
    /// advances when a TrueType font is loaded, else the monospace estimate.
    pub fn measure_text(&mut self, text: &str, scale: u32) -> i32 {
        let px = 8 * scale.max(1);
        if let Some(mut ttf) = self.ttf.take() {
            let w = Self::advance_sum(&mut ttf, text, px);
            self.ttf = Some(ttf);
            (w + 0.5) as i32
        } else {
            Self::text_width(text, scale) as i32
        }
    }

    /// Total advance of `text` at glyph height `px` (device or logical — the
    /// caller picks) — shaped for non-ASCII text, per-char sum for ASCII.
    fn advance_sum(ttf: &mut crate::ttf::Ttf, text: &str, px: u32) -> f32 {
        if crate::text_layout::needs_shaping(text) {
            return crate::text_layout::shape(ttf, text).width * px as f32;
        }
        let mut w = 0.0f32;
        for ch in text.chars() {
            w += match crate::text_layout::raster_char(ttf, ch as u32, px) {
                Some(g) => g.advance_f,
                None => (px / 2) as f32,
            };
        }
        w
    }

    /// Caret / hit-test geometry of `text` at glyph height `px`: the caret x
    /// (logical px from the text origin) before each char index `0..=n`, the
    /// per-char (left, right) extents, and whether the paragraph is RTL.
    /// Bidi-aware: in RTL runs the caret for index 0 sits at the right.
    pub fn text_carets(&mut self, text: &str, px: u32) -> crate::text_layout::TextCarets {
        let px = px.max(1);
        let n = text.chars().count();
        let mut out = crate::text_layout::TextCarets { x: alloc::vec::Vec::with_capacity(n + 1), boxes: alloc::vec::Vec::with_capacity(n), rtl: false, width: 0 };
        if let Some(mut ttf) = self.ttf.take() {
            if crate::text_layout::needs_shaping(text) {
                let sh = crate::text_layout::shape(&ttf, text);
                let f = px as f32;
                for i in 0..=n {
                    out.x.push((sh.caret_x(i) * f + 0.5) as i32);
                }
                for &(l, r) in &sh.boxes {
                    out.boxes.push(((l * f + 0.5) as i32, (r * f + 0.5) as i32));
                }
                out.rtl = sh.rtl;
                out.width = (sh.width * f + 0.5) as i32;
            } else {
                let mut w = 0.0f32;
                out.x.push(0);
                for ch in text.chars() {
                    let l = w;
                    w += match crate::text_layout::raster_char(&mut ttf, ch as u32, px) {
                        Some(g) => g.advance_f,
                        None => (px / 2) as f32,
                    };
                    out.x.push((w + 0.5) as i32);
                    out.boxes.push(((l + 0.5) as i32, (w + 0.5) as i32));
                }
                out.width = (w + 0.5) as i32;
            }
            self.ttf = Some(ttf);
        } else {
            let cw = (px * 5 / 8).max(4) as i32;
            for i in 0..=n {
                out.x.push(i as i32 * cw);
            }
            for i in 0..n {
                out.boxes.push((i as i32 * cw, (i as i32 + 1) * cw));
            }
            out.width = n as i32 * cw;
        }
        out
    }

    /// `text` as drawn at `scale`, shortened with a trailing ellipsis if needed
    /// so it measures at most `max_w` px (for labels in fixed-width cells).
    pub fn fit_text(&mut self, text: &str, scale: u32, max_w: i32) -> alloc::string::String {
        if self.measure_text(text, scale) <= max_w {
            return alloc::string::String::from(text);
        }
        let mut base: alloc::string::String = text.into();
        while !base.is_empty() {
            base.pop();
            let cand = alloc::format!("{}…", base.trim_end());
            if self.measure_text(&cand, scale) <= max_w {
                return cand;
            }
        }
        alloc::string::String::from("…")
    }

    /// Proportional rendered width of `text` at glyph height `px` — sums each
    /// glyph's real `advance_f` from the font metrics (the correct way to measure
    /// TTF text; never `len * fixed`). Matches [`Canvas::draw_text_px`] exactly so
    /// backgrounds, carets, centering and truncation line up with the drawn text.
    pub fn measure_text_px(&mut self, text: &str, px: u32) -> i32 {
        let px = px.max(1);
        if let Some(mut ttf) = self.ttf.take() {
            let w = Self::advance_sum(&mut ttf, text, px);
            self.ttf = Some(ttf);
            (w + 0.5) as i32
        } else {
            // Bitmap fallback is genuinely fixed-width; count CHARS, not bytes.
            (text.chars().count() as u32 * (px * 5 / 8).max(4)) as i32
        }
    }

    /// Draw `text` proportionally at glyph height `px` (real per-glyph advances).
    /// Returns the advance width so callers can chain colored runs on one line.
    pub fn draw_text_px(&mut self, x: i32, y: i32, text: &str, fg: u32, px: u32) -> i32 {
        let px = px.max(1);
        if self.ttf.is_some() {
            self.draw_text_ttf(x, y, text, fg, px, 0);
            return self.measure_text_px(text, px);
        }
        // Bitmap fallback: fixed cells (count chars, not bytes).
        let cw = (px * 5 / 8).max(4);
        let mut cx = x;
        for ch in text.chars() {
            let b = if (ch as u32) < 128 { ch as u8 } else { b'?' };
            self.draw_glyph_cell(cx, y, cw, px, b, fg);
            cx += cw as i32;
        }
        cx - x
    }

    /// Width in pixels of `text` drawn with [`draw_text_tracked`].
    pub fn text_width_tracked(text: &str, scale: u32, tracking: i32) -> i32 {
        let n = text.len() as i32;
        if n == 0 { return 0; }
        n * 8 * scale.max(1) as i32 + (n - 1) * tracking
    }

    /// Rendered width of `text` drawn with [`draw_text_tracked`] (TTF metrics;
    /// matches the drawing exactly, including the untracked cursive joins).
    pub fn measure_text_tracked(&mut self, text: &str, scale: u32, tracking: i32) -> i32 {
        let base = self.measure_text(text, scale);
        if tracking == 0 || text.is_empty() {
            return base;
        }
        let gaps = match self.ttf.as_ref() {
            Some(ttf) if crate::text_layout::needs_shaping(text) => {
                let sh = crate::text_layout::shape(ttf, text);
                let chars: alloc::vec::Vec<char> = text.chars().collect();
                let mut gaps = 0i32;
                let mut prev_join = false;
                for (k, g) in sh.glyphs.iter().enumerate() {
                    let join = chars.get(g.cluster as usize).map_or(false, |&c| is_joining_script(c));
                    if k > 0 && !(join && prev_join) {
                        gaps += 1;
                    }
                    prev_join = join;
                }
                gaps
            }
            _ => text.chars().count() as i32 - 1,
        };
        base + gaps * tracking
    }
}

/// Is `c` in a cursive (joining) script — Arabic or Syriac — whose letters
/// connect, so they must be shaped together and never spaced apart?
pub fn is_joining_script(c: char) -> bool {
    matches!(c as u32, 0x0600..=0x06FF | 0x0700..=0x074F | 0x0750..=0x077F | 0x0870..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF)
}

/// Cell ranges `[start, end)` of `chars` (one char per grid cell) that must be
/// shaped as a unit: maximal runs of joining-script chars, including the
/// spaces between words of the run (so a phrase keeps its right-to-left word
/// order) but not leading/trailing spaces.
pub fn joining_runs(chars: &[char]) -> alloc::vec::Vec<(usize, usize)> {
    let mut out = alloc::vec::Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !is_joining_script(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        let mut end = i + 1;
        let mut j = i + 1;
        while j < chars.len() {
            if is_joining_script(chars[j]) {
                end = j + 1;
            } else if chars[j] != ' ' {
                break;
            }
            j += 1;
        }
        out.push((start, end));
        i = end;
    }
    out
}

/// Glyph size for a shaped run `width_em` wide to fit `span` device pixels:
/// `px` when it fits, else scaled down (to at most 60 % of `px`).
fn fit_px(width_em: f32, px: u32, span: i32) -> u32 {
    let natural = width_em * px as f32;
    if natural <= span as f32 || natural <= 0.0 {
        return px;
    }
    let scaled = (px as f32 * span as f32 / natural) as u32;
    scaled.max(px * 3 / 5).max(1)
}

// ── Fallback fonts (process-wide; see `crate::text_layout`) ──────────────────

/// Load every known fallback font into the process-wide fallback chain.
/// Idempotent; tolerates absent files. Returns the number of fallback faces.
pub fn load_fallback_fonts(_canvas: &mut Canvas) -> usize {
    crate::text_layout::load_fallback_fonts()
}

impl Canvas {
    /// Append a fallback TrueType face to the (process-wide) fallback chain:
    /// glyphs missing from the primary TTF are looked up here, in order.
    pub fn add_fallback_ttf(&mut self, ttf: crate::ttf::Ttf) {
        crate::text_layout::add_fallback(ttf);
    }

    /// Load the standard fallback fonts (Arabic, …). They also load lazily the
    /// first time text needs a glyph the primary face lacks.
    pub fn load_fallback_fonts(&mut self) -> usize {
        crate::text_layout::load_fallback_fonts()
    }

    /// Number of fallback faces installed.
    pub fn fallback_count(&self) -> usize {
        crate::text_layout::fallbacks().len()
    }
}

// Host-only (tests/gui-host compiles this file with `cfg(test)`).
#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn font(name: &str) -> crate::ttf::Ttf {
        let p = crate::repo_root().join("apps/gui/assets/fonts").join(name);
        crate::ttf::Ttf::load_owned(std::fs::read(p).unwrap()).unwrap()
    }

    fn ink(c: &Canvas) -> Vec<u32> {
        crate::pixels(c)
    }

    #[test]
    fn joining_runs_cover_arabic_words_and_inner_spaces() {
        let v: Vec<char> = "ls سلام عليكم x".chars().collect();
        assert_eq!(joining_runs(&v), [(3, 13)]);
        let v: Vec<char> = "ab مرحبا  ".chars().collect();
        assert_eq!(joining_runs(&v), [(3, 8)]);
        let v: Vec<char> = "a ب c د".chars().collect();
        assert_eq!(joining_runs(&v), [(2, 3), (6, 7)]);
        assert!(joining_runs(&"plain ascii".chars().collect::<Vec<_>>()).is_empty());
    }

    #[test]
    fn fit_px_shrinks_only_when_needed() {
        assert_eq!(fit_px(2.0, 10, 40), 10);
        assert_eq!(fit_px(4.0, 10, 30), 7);
        assert_eq!(fit_px(40.0, 10, 30), 6); // floor: 60 %
    }

    #[test]
    fn tracking_keeps_arabic_joined() {
        let _g = crate::serial();
        let draw = |text: &str, tracking: i32| {
            let mut c = Canvas::new(200, 40);
            c.clear(0xFFFFFF);
            c.set_ttf(font("NotoSans-Regular.ttf"));
            c.draw_text_tracked(4, 8, text, 0, 2, tracking);
            let w = c.measure_text_tracked(text, 2, tracking);
            (ink(&c), w)
        };
        let ar = "مرحبا";
        let (a0, w0) = draw(ar, 0);
        let (a3, w3) = draw(ar, 3);
        assert!(a0 == a3, "tracking must not split a cursive word");
        assert_eq!(w0, w3);
        let (l0, lw0) = draw("abc", 0);
        let (l3, lw3) = draw("abc", 3);
        assert!(l0 != l3);
        assert_eq!(lw3, lw0 + 6);
    }

    #[test]
    fn mono_grid_shapes_arabic_runs() {
        let _g = crate::serial();
        let word = "سلام";
        let (cw, ch) = (10u32, 20u32);
        let mut joined = Canvas::new(120, 30);
        joined.clear(0xFFFFFF);
        joined.set_ttf(font("JetBrainsMono-Regular.ttf"));
        joined.draw_text_mono(10, 4, word, 0, cw, ch);
        let mut isolated = Canvas::new(120, 30);
        isolated.clear(0xFFFFFF);
        isolated.set_ttf(font("JetBrainsMono-Regular.ttf"));
        for (i, c) in word.chars().enumerate() {
            let mut b = [0u8; 4];
            isolated.draw_text_mono(10 + i as i32 * cw as i32, 4, c.encode_utf8(&mut b), 0, cw, ch);
        }
        let (j, s) = (ink(&joined), ink(&isolated));
        assert!(j.iter().any(|&p| p != 0xFFFFFF), "Arabic drew nothing (fallback face missing?)");
        assert!(j != s, "a run must use joined forms, not per-cell isolated letters");
        // Ink stays inside the run's cells (plus a little bleed).
        for y in 0..30u32 {
            for x in 0..120u32 {
                if j[(y * 120 + x) as usize] != 0xFFFFFF {
                    assert!((6..=54).contains(&x), "ink outside the run at x={x}");
                }
            }
        }
    }

    #[test]
    fn mono_primary_falls_back_for_arabic() {
        let _g = crate::serial();
        let jb = font("JetBrainsMono-Regular.ttf");
        let sh = crate::text_layout::shape(&jb, "ls سلام");
        let ar: Vec<_> = sh.glyphs.iter().filter(|g| g.cluster >= 3).collect();
        assert_eq!(ar.len(), 3, "س + lam-alef ligature + م");
        assert!(ar.iter().all(|g| g.face > 0), "Arabic must come from a fallback face");
        // Contextual forms: the joined glyphs differ from the isolated ones.
        let iso: Vec<u32> = "سلام".chars().map(|c| {
            let mut b = [0u8; 4];
            crate::text_layout::shape(&jb, c.encode_utf8(&mut b)).glyphs[0].gid
        }).collect();
        // Initial seen and the lam-alef ligature are not the isolated glyphs.
        for g in ar.iter().filter(|g| g.cluster <= 4) {
            assert_ne!(g.gid, iso[g.cluster as usize - 3], "{:?}", g);
        }
    }
}
