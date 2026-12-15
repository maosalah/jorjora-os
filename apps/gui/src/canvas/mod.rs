//! `Canvas` — a heap RGBA backbuffer the GUI draws into, then presents to the
//! framebuffer in one `sys::fb_present` syscall (double buffering → no flicker,
//! and the cursor + windows composite cleanly because everything is painted into
//! one buffer before it reaches the screen).
//!
//! Pixel format matches the framebuffer: `0x00RRGGBB`. Alpha-capable sources
//! (images, the cursor) are `0xAARRGGBB` and blended via [`blend`].
//!
//! IMPORTANT: a `Canvas` (and any decoded image) is allocated ONCE and reused
//! for the whole process lifetime — never per frame. The heap does free (a
//! coalescing free-list), but multi-MB per-frame alloc/free churn is still the
//! main source of fragmentation and wasted time.

#![allow(dead_code)]

use alloc::vec;
use alloc::vec::Vec;

use crate::font;
use crate::sys;

mod blit;
mod color;
mod present;
mod shapes;
mod text;
mod cursor;
mod shadow;

// Re-export the pure color API (other GUI modules use `canvas::blend`, etc.) and
// the shadow texture type; pull the internal helpers used by `Canvas` into scope.
pub use color::*;
pub use shadow::ShadowTex;

use cursor::{arrow_sprite, CURSOR_H, CURSOR_MAX, CURSOR_W};
use shadow::{bake_round_alpha, circle_cov, round_inset};

/// Pre-reserved capacity (pixels) for partial presents. Sized for a typical
/// window damage region; bigger regions fall back to a full present so the
/// scratch buffer never has to grow (avoids reallocation churn per present).
const SCRATCH_CAP: usize = 560 * 400;
// Window area (logical px) at/under which `render_window` supersamples at 2× — so
// dialog + utility windows (calculator 129k, settings 132k, terminal 286k,
// taskmanager 350k) get crisp, anti-aliased rounded corners + glyphs. Capped BELOW
// the large content apps (notepad 589k, paint 634k, filemanager 666k, preview 680k):
// those stay 1× so the reused 2× device scratch (`ss_win`) stays bounded at ~5.8 MB
// (the unbounded ~5 MB+ gallery scratch was the OOM that originally forced this to 0)
// and so the big, frequently-repainting apps keep their fast 1× redraw.
const WIN_SS_MAX_PX: u32 = 360_000;

/// Allocate a `n`-element u32 buffer, committing its pages in ONE syscall instead
/// of paying a page-fault trap per page on first write. The GUI heap is
/// demand-zero (BSS), so `vec![0u32; n]` for a multi-MB backbuffer takes hundreds
/// of fault traps — slow on spawn. `mem_commit` maps+zeros the whole range up
/// front; the kernel zeroes each committed frame, so the buffer is zero-filled.
fn alloc_committed(n: usize) -> Vec<u32> {
    let mut v: Vec<u32> = Vec::with_capacity(n);
    crate::sys::mem_commit(v.as_ptr() as *const u8, n * core::mem::size_of::<u32>());
    // SAFETY: the pages backing [0, n) are now mapped (zeroed by the kernel for
    // demand-zero pages; any already-present page holds a valid u32 bit pattern),
    // so all n elements are initialized. u32 has no invalid values.
    unsafe { v.set_len(n); }
    v
}

pub struct Canvas {
    pub w: u32,
    pub h: u32,
    buf: Vec<u32>,
    // Software-cursor save-under: the desktop pixels hidden by the cursor sprite,
    // so a moving cursor can be erased without recompositing the whole desktop.
    cur_backup: Vec<u32>,
    cur_at: Option<(i32, i32, u32, u32)>, // stamped rect (x, y, w, h)
    // Current cursor sprite (0xAARRGGBB) + size + hotspot. Defaults to the
    // built-in arrow; the compositor swaps in SVG cursors via `set_cursor`.
    cursor_px: Vec<u32>,
    cursor_w: u32,
    cursor_h: u32,
    cursor_hx: i32,
    cursor_hy: i32,
    // Scratch buffer for partial (dirty-rect) presents — sized for one cursor.
    scratch: Vec<u32>,
    // Optional loaded high-resolution font; when None, text uses the built-in 8×8.
    font: Option<crate::font::Font>,
    // Optional TrueType vector font; takes precedence over `font` and built-in.
    ttf: Option<crate::ttf::Ttf>,
    // A second face (e.g. the terminal's monospace font) that `swap_alt_ttf`
    // exchanges with `ttf` around the drawing that should use it.
    alt_ttf: Option<crate::ttf::Ttf>,
    // Active clip rectangle (x0, y0, x1, y1), always within the canvas. All
    // drawing is confined to it — set to the damage region during a drag so a
    // frame's work is proportional to what changed, not the whole screen.
    clip: (i32, i32, i32, i32),
    // Drawing origin: subtracted from every (x, y) before indexing `buf`. Zero
    // for normal screen drawing; set to a window's top-left while rendering into
    // that window's offscreen `Surface`, so the existing absolute-coordinate
    // chrome/content code lands in the (window-local) surface buffer unchanged.
    origin: (i32, i32),
    // Supersampling scale (1 = native). When >1, drawing primitives multiply
    // every coordinate / size / text-pixel by `scale` so callers keep drawing in
    // LOGICAL coordinates while the canvas renders into a `scale`×-resolution
    // buffer; the caller then box-downsamples it (`resolve_downsample`) for crisp
    // anti-aliasing. Measurement helpers stay in logical units so layout is
    // unaffected. Default 1 makes every primitive a byte-for-byte no-op.
    scale: i32,
    // The framebuffer mapped directly into our address space: `(base, stride)`
    // where stride is pixels-per-scanline. When set, `present`/`present_rect`
    // copy the backbuffer straight into it (a userspace memcpy) instead of going
    // through the `fb_present` syscall (which allocates + copies kernel-side).
    // This mapping is used for TWO distinct things across the GUI: the
    // compositor's mapping of the REAL screen framebuffer, and every other
    // client's mapping of its OWN private SHM window surface. `screen`
    // distinguishes them — only the former should ever call `sys::fb_flush`
    // (a DISPLAY_SERVER-gated syscall an ordinary client doesn't hold and that,
    // for an SHM surface, wouldn't even be the right target).
    fb: Option<(*mut u32, usize)>,
    screen: bool,
    // Reusable device-resolution scratch buffer for supersampled window surfaces
    // (`render_window` renders the window at 2× here, then box-downsamples it into
    // the 1× surface). Grows to the largest SS'd window and is reused.
    ss_win: Vec<u32>,
}

impl Canvas {
    /// Allocate the backbuffer once (w*h u32s).
    pub fn new(w: u32, h: u32) -> Self {
        Canvas {
            w,
            h,
            buf: alloc_committed((w * h) as usize),
            cur_backup: vec![0u32; (CURSOR_MAX * CURSOR_MAX) as usize],
            cur_at: None,
            cursor_px: arrow_sprite(),
            cursor_w: CURSOR_W,
            cursor_h: CURSOR_H,
            cursor_hx: 0,
            cursor_hy: 0,
            scratch: Vec::with_capacity(SCRATCH_CAP),
            font: None,
            ttf: None,
            alt_ttf: None,
            clip: (0, 0, w as i32, h as i32),
            origin: (0, 0),
            scale: 1,
            fb: None,
            screen: false,
            ss_win: Vec::new(),
        }
    }

    /// Swap the active cursor sprite (0xAARRGGBB, `w`×`h`) with hotspot `(hx, hy)`.
    /// No-op if the sprite is larger than the save-under buffer.
    pub fn set_cursor(&mut self, px: &[u32], w: u32, h: u32, hx: i32, hy: i32) {
        if w == 0 || h == 0 || w > CURSOR_MAX || h > CURSOR_MAX || px.len() < (w * h) as usize {
            return;
        }
        self.cursor_px.clear();
        self.cursor_px.extend_from_slice(&px[..(w * h) as usize]);
        self.cursor_w = w;
        self.cursor_h = h;
        self.cursor_hx = hx;
        self.cursor_hy = hy;
    }

    /// Use a directly-mapped buffer (`base`, `stride` in pixels) as the present
    /// target — a client's own SHM window surface (see `sys::shm_attach`).
    /// Subsequent `present`/`present_rect`/`present_diff` calls copy into it in
    /// userspace instead of syscalling, but do NOT flush the display backend —
    /// that only makes sense for the real screen (see `set_mapped_fb_screen`).
    pub fn set_mapped_fb(&mut self, base: *mut u32, stride: usize) {
        self.fb = Some((base, stride));
        self.screen = false;
    }

    /// Like [`set_mapped_fb`], but for the REAL screen framebuffer (see
    /// [`crate::sys::fb_map`]) — used only by the compositor. Subsequent
    /// presents also call `sys::fb_flush` on the changed rect so the virtio-gpu
    /// backend (if active) issues its explicit host-side flush.
    pub fn set_mapped_fb_screen(&mut self, base: *mut u32, stride: usize) {
        self.fb = Some((base, stride));
        self.screen = true;
    }

    /// Resize the logical backbuffer (keeps the font, cursor, and mapped-fb
    /// target). Used by a window client when the compositor asks it to re-render
    /// at a new size; the mapped present target keeps its (larger) stride.
    ///
    /// Reuses the existing allocation whenever it fits: this is called per frame
    /// on the compositor's supersample tiles (`draw_shelf`/`ss_titlebar`), where
    /// a fresh alloc + `mem_commit` syscall + free every call was pure churn.
    /// A same-size resize keeps the old contents — every caller seeds or fully
    /// repaints the buffer before reading it.
    pub fn resize(&mut self, w: u32, h: u32) {
        let need = (w as usize) * (h as usize);
        if self.w == w && self.h == h && self.buf.len() == need {
            self.clip = (0, 0, w as i32, h as i32);
            return;
        }
        if need > self.buf.capacity() {
            self.buf = alloc_committed(need);
        } else {
            self.buf.clear();
            self.buf.resize(need, 0);
        }
        self.w = w;
        self.h = h;
        self.clip = (0, 0, w as i32, h as i32);
    }

    /// Confine all subsequent drawing to (x, y, w, h) — clamped to the canvas.
    pub fn set_clip(&mut self, x: i32, y: i32, w: u32, h: u32) {
        let x0 = x.clamp(0, self.w as i32);
        let y0 = y.clamp(0, self.h as i32);
        let x1 = (x + w as i32).clamp(0, self.w as i32);
        let y1 = (y + h as i32).clamp(0, self.h as i32);
        self.clip = (x0, y0, x1.max(x0), y1.max(y0));
    }

    /// Reset the clip to the whole canvas.
    pub fn clear_clip(&mut self) {
        self.clip = (0, 0, self.w as i32, self.h as i32);
    }

    /// Narrow the clip to the LOGICAL rect (x, y, w, h) — scaled to device
    /// pixels and intersected with the current clip, so nested scroll views /
    /// supersampled window surfaces compose correctly. Returns the previous
    /// clip for [`restore_clip`](Self::restore_clip).
    pub fn push_clip(&mut self, x: i32, y: i32, w: u32, h: u32) -> (i32, i32, i32, i32) {
        let old = self.clip;
        let s = self.scale;
        let x0 = (x * s).max(old.0);
        let y0 = (y * s).max(old.1);
        let x1 = ((x + w as i32) * s).min(old.2);
        let y1 = ((y + h as i32) * s).min(old.3);
        self.clip = (x0, y0, x1.max(x0), y1.max(y0));
        old
    }

    /// Restore a clip saved by [`push_clip`](Self::push_clip).
    pub fn restore_clip(&mut self, c: (i32, i32, i32, i32)) {
        self.clip = c;
    }

    /// True if the rect (x, y, w, h) intersects the active clip. Drawing outside
    /// the clip is already discarded pixel-by-pixel, but the expensive OFFSCREEN
    /// work feeding it (2× supersample tiles, corner carves, surface renders) is
    /// not — callers use this to skip that work entirely during a partial
    /// recompose that can't show it.
    #[inline]
    pub fn clip_intersects(&self, x: i32, y: i32, w: u32, h: u32) -> bool {
        let (cx0, cy0, cx1, cy1) = self.clip;
        x < cx1 && y < cy1 && x + (w as i32) > cx0 && y + (h as i32) > cy0
    }

    /// `clip_intersects` for a LOGICAL rect (scaled by the current canvas
    /// scale and offset by the drawing origin) — for callers drawing at a
    /// UI scale > 1, whose coordinates are logical while the clip is device.
    #[inline]
    pub fn clip_intersects_logical(&self, x: i32, y: i32, w: u32, h: u32) -> bool {
        let s = self.scale.max(1);
        self.clip_intersects(x * s, y * s, w * s as u32, h * s as u32)
    }

    /// Install a loaded font as the active UI typeface (replaces the built-in
    /// 8×8 for all subsequent text). See [`crate::font::Font::load`].
    pub fn set_font(&mut self, font: crate::font::Font) {
        self.font = Some(font);
    }

    pub fn has_font(&self) -> bool {
        self.font.is_some()
    }

    /// Install a TrueType vector font; all subsequent text renders from its
    /// anti-aliased outlines. See [`crate::ttf::Ttf::load`].
    pub fn set_ttf(&mut self, ttf: crate::ttf::Ttf) {
        self.ttf = Some(ttf);
    }

    /// Install the alternate face (see `swap_alt_ttf`).
    pub fn set_alt_ttf(&mut self, ttf: crate::ttf::Ttf) {
        self.alt_ttf = Some(ttf);
    }

    /// Exchange the primary and alternate faces. Returns false (and changes
    /// nothing) when no alternate face is loaded, so callers can pair
    /// `if c.swap_alt_ttf() { …; c.swap_alt_ttf(); }`.
    pub fn swap_alt_ttf(&mut self) -> bool {
        if self.alt_ttf.is_none() {
            return false;
        }
        core::mem::swap(&mut self.ttf, &mut self.alt_ttf);
        true
    }

    /// Move the loaded TrueType font out of this canvas (to hand it to another
    /// canvas, e.g. a supersample tile, then hand it back with `set_ttf`).
    pub fn take_ttf(&mut self) -> Option<crate::ttf::Ttf> {
        self.ttf.take()
    }

    #[inline]
    pub fn width(&self) -> u32 { self.w }
    #[inline]
    pub fn height(&self) -> u32 { self.h }

    #[inline]
    fn idx(&self, x: i32, y: i32) -> Option<usize> {
        // Clip is in absolute coordinates (it tracks the on-screen damage region
        // / window rect); the buffer is indexed in local coordinates (after
        // subtracting `origin`, which is the surface's top-left while rendering a
        // window, else zero).
        if x < self.clip.0 || y < self.clip.1 || x >= self.clip.2 || y >= self.clip.3 {
            return None;
        }
        let lx = x - self.origin.0;
        let ly = y - self.origin.1;
        if lx < 0 || ly < 0 || lx >= self.w as i32 || ly >= self.h as i32 {
            return None;
        }
        let i = (ly as u32 * self.w + lx as u32) as usize;
        // Final guard against the actual backing buffer: if `self.w`/`self.h` ever
        // disagree with `self.buf.len()` (a corrupted dimension, or a mid-swap
        // supersample state), this stops `put_dev`/`blend_px` from writing OUT OF
        // BOUNDS and silently corrupting the heap — which is what produced the
        // compositor's cascade of crashes (OOB index, OOM, isqrt overflow, hangs).
        // Also reject a null/near-null backing pointer: a Vec header whose data
        // pointer was clobbered to 0 (heap corruption) still reports a valid `len`,
        // so `i < len` passes and `buf[i]` would deref through null+i*4 and fault the
        // whole app. Treat a corrupt buffer as "no pixel" rather than crashing.
        if (self.buf.as_ptr() as usize) < 0x1000 {
            return None;
        }
        if i < self.buf.len() {
            Some(i)
        } else {
            None
        }
    }

    /// Coverage (0..255) of pixel (px, py) inside a disc of radius `r` centered
    /// at (cx, cy) — anti-aliased edge ramp. Exposed so callers (e.g. the
    /// compositor's rounded-corner carve) can blend smooth arcs.
    /// Coverage (0..255) of pixel (px,py) by the disc centred at (cx,cy) radius r —
    /// the fraction of the pixel's AREA inside the circle, via an 8×8 sub-pixel grid.
    /// True area sampling (65 levels) gives a smooth corner edge matching the 2×
    /// supersampled title bar, fixing the coarser 1px-ramp look on carved bottom
    /// window corners.
    pub fn disc_coverage(&self, px: i32, py: i32, cx: i32, cy: i32, r: i32) -> u32 {
        if r <= 0 {
            return 0;
        }
        let r16 = r * 16;
        let r2 = r16 * r16; // 1/16-px units, squared
        let cx16 = cx * 16;
        let cy16 = cy * 16;
        let mut inside = 0i32;
        // Sub-pixel sample centres at the odd 1/16 offsets 1,3,…,15 → an 8×8 grid.
        let mut sj = 1;
        while sj <= 15 {
            let dy = (py * 16 + sj) - cy16;
            let dy2 = dy * dy;
            let mut si = 1;
            while si <= 15 {
                let dx = (px * 16 + si) - cx16;
                if dx * dx + dy2 <= r2 {
                    inside += 1;
                }
                si += 2;
            }
            sj += 2;
        }
        (inside * 255 / 64) as u32
    }

    /// Set the supersampling scale (see the `scale` field). 1 = native.
    pub fn set_scale(&mut self, s: i32) {
        self.scale = s.max(1);
    }

    /// Begin drawing a screen `region` into THIS (already `region.w*scale ×
    /// region.h*scale`-sized) canvas as a supersample tile: callers keep using
    /// absolute screen coordinates and the canvas maps them into the scaled tile.
    /// Pair with [`end_overlay`]. (The tile must be pre-seeded with the backdrop.)
    pub fn begin_overlay(&mut self, rx: i32, ry: i32, scale: i32) {
        self.scale = scale;
        self.origin = (rx * scale, ry * scale);
        self.clip = (self.origin.0, self.origin.1, self.origin.0 + self.w as i32, self.origin.1 + self.h as i32);
    }
    /// Reset scale/origin/clip after [`begin_overlay`] so the canvas is reusable.
    pub fn end_overlay(&mut self) {
        self.scale = 1;
        self.origin = (0, 0);
        self.clip = (0, 0, self.w as i32, self.h as i32);
    }
    #[inline]
    pub fn scale(&self) -> i32 {
        self.scale
    }

    // ── device-space leaves (no scaling — coordinates are already in device
    //    pixels). The public primitives below scale logical→device and delegate. ──
    #[inline]
    fn put_dev(&mut self, x: i32, y: i32, color: u32) {
        if let Some(i) = self.idx(x, y) {
            self.buf[i] = color & 0x00ff_ffff;
        }
    }
    #[inline]
    fn blend_dev(&mut self, x: i32, y: i32, argb: u32) {
        if let Some(i) = self.idx(x, y) {
            self.buf[i] = blend(self.buf[i], argb);
        }
    }

    /// Opaque pixel set (clipped). At scale>1 fills the logical pixel's device block.
    #[inline]
    pub fn put(&mut self, x: i32, y: i32, color: u32) {
        let s = self.scale;
        if s == 1 {
            self.put_dev(x, y, color);
        } else {
            self.fill_rect_dev(x * s, y * s, s as u32, s as u32, color & 0x00ff_ffff);
        }
    }

    /// Alpha-blend a single `0xAARRGGBB` pixel (clipped).
    #[inline]
    pub fn blend_px(&mut self, x: i32, y: i32, argb: u32) {
        let s = self.scale;
        if s == 1 {
            self.blend_dev(x, y, argb);
        } else {
            for j in 0..s {
                for i in 0..s {
                    self.blend_dev(x * s + i, y * s + j, argb);
                }
            }
        }
    }
}
