//! Rounded-rectangle coverage (anti-aliased corners) and the cached
//! drop-shadow texture (`ShadowTex`) used when compositing windows.

use alloc::vec::Vec;

use super::color::{isqrt, premul};

/// Coverage (0..255) of pixel (px, py) inside a circle of radius `r` centered at
/// (cx, cy). Signed-distance coverage: the distance from the pixel CENTER to the
/// circle boundary, ramped linearly across one pixel. This yields a full 0..255
/// coverage range (vs. the 17 discrete levels of 4×4 supersampling) at a single
/// `isqrt` per pixel — smoother *and* cheaper than supersampling. Integer-only,
/// in 1/16-px fixed point. This is the basis for every AA corner and circle.
#[inline]
pub(super) fn circle_cov(px: i32, py: i32, cx: i32, cy: i32, r: i32) -> u32 {
    if r <= 0 {
        return 0;
    }
    // Pixel center is (px + 0.5, py + 0.5); ×16 → px*16 + 8. Distances are kept
    // in 1/16-px units so the coverage ramp resolves to sub-pixel precision.
    let dx = (px * 16 + 8) - cx * 16;
    let dy = (py * 16 + 8) - cy * 16;
    let dist = isqrt((dx * dx + dy * dy) as u32) as i32; // 1/16-px units
    let sd = r * 16 - dist; // signed distance to the edge, + inside / − outside
    // 1-px-wide linear ramp centered on the boundary: sd = +8 → fully covered,
    // sd = −8 → fully outside, linear between.
    ((sd + 8) * 255 / 16).clamp(0, 255) as u32
}

/// Silhouette coverage (0..255) of pixel (x, y) within a `w`×`h` rounded rect of
/// corner radius `r`: 255 off the corners, anti-aliased along each corner arc, 0
/// outside it. This becomes a window surface's alpha channel.
#[inline]
fn corner_alpha(x: i32, y: i32, w: i32, h: i32, r: i32) -> u32 {
    let (cx, cy) = if x < r && y < r {
        (r, r)
    } else if x >= w - r && y < r {
        (w - 1 - r, r)
    } else if x < r && y >= h - r {
        (r, h - 1 - r)
    } else if x >= w - r && y >= h - r {
        (w - 1 - r, h - 1 - r)
    } else {
        return 255;
    };
    circle_cov(x, y, cx, cy, r)
}

/// Write the rounded-card silhouette into every pixel and PREMULTIPLY it: the
/// alpha byte becomes the corner coverage and the chrome RGB is scaled by that
/// coverage, so the surface is stored premultiplied (see [`over_premul`]).
/// Interior pixels (coverage 255) are unchanged — `premul(rgb, 255) == rgb` —
/// so this is identical to the old straight-alpha bake everywhere except the
/// corner arcs, where it stores the correct premultiplied edge. Pixels outside
/// the rounded corners become fully transparent (0) so the desktop + shadow
/// show through.
pub(super) fn bake_round_alpha(buf: &mut [u32], w: u32, h: u32, radius: i32) {
    let wi = w as i32;
    let hi = h as i32;
    let r = radius.min(wi / 2).min(hi / 2).max(0);
    if r == 0 {
        for p in buf.iter_mut() {
            *p = 0xff00_0000 | (*p & 0x00ff_ffff);
        }
        return;
    }
    for y in 0..hi {
        for x in 0..wi {
            let a = corner_alpha(x, y, wi, hi, r);
            let i = (y * wi + x) as usize;
            // Hard bound: this is the one surface write that doesn't go through
            // Canvas::idx, so guard against a (w,h) that disagrees with buf.len()
            // — a pixel written past the buffer end silently corrupts the heap.
            if i >= buf.len() {
                return;
            }
            // a == 255 off the corners → premul is a no-op (keeps the fast path);
            // on the arcs it scales RGB by coverage for a correct premult edge.
            buf[i] = premul((a << 24) | (buf[i] & 0x00ff_ffff));
        }
    }
}

/// Per-pixel coverage (0..255) of a rounded-rect drop shadow at window-local
/// pixel `(px, py)` — identical falloff to [`Canvas::soft_shadow_round`], but
/// returning the alpha instead of blending it, so it can be baked into a
/// [`ShadowTex`] once and reused.
#[inline]
fn shadow_alpha_at(px: i32, py: i32, w: i32, h: i32, r: i32, dy: i32, spread: i32, base_alpha: i32) -> u8 {
    // Penumbra hugs the *window* rounded-rect (no vertical offset in the
    // geometry), so the shadow starts right at the window edge with no gap. The
    // drop direction comes purely from a vertical alpha ramp (`dy` = strength):
    // fainter above the window, stronger below, which reads as a cast shadow
    // without detaching the soft edge from the window.
    let inner_l = r;
    let inner_r = w - r;
    let inner_t = r;
    let inner_b = h - r;
    let ddx = (inner_l - px).max(px - inner_r).max(0);
    let ddy = (inner_t - py).max(py - inner_b).max(0);
    if ddx == 0 && ddy == 0 {
        return 0; // deep interior — the window body covers it
    }
    let dist = if ddx == 0 {
        ddy
    } else if ddy == 0 {
        ddx
    } else {
        isqrt((ddx * ddx + ddy * ddy) as u32) as i32
    };
    let d = dist - r;
    if d <= 0 || d >= spread {
        return 0;
    }
    let f = (spread - d) * (spread - d) / spread;
    // Directional weight in percent: top edge ~ (100-dy*2)%, bottom ~ (100+dy*2)%.
    let total = (h + 2 * spread).max(1);
    let pos = (py + spread).clamp(0, total); // 0 at the top of the halo … total at the bottom
    let wt = (100 - 2 * dy) + pos * (4 * dy) / total;
    (base_alpha * f / spread * wt / 100).clamp(0, 255) as u8
}

/// A cached drop-shadow texture: the per-pixel shadow alpha for a window of a
/// given size + elevation, baked once and re-blitted each frame instead of
/// recomputing the (per-pixel, sqrt-on-the-corners) falloff every compose.
pub struct ShadowTex {
    // `pub(super)` so `Canvas::blit_shadow` (in the parent `canvas` module) can
    // read the baked texture directly.
    pub(super) tw: u32,
    pub(super) th: u32,
    pub(super) off_x: i32, // offset from the window origin to the texture's top-left
    pub(super) off_y: i32,
    pub(super) alpha: Vec<u8>,
    // Key the bake was generated for (regenerate when any of these change).
    key: (u32, u32, i32, i32, u32),
    pub(super) valid: bool,
}

impl ShadowTex {
    pub fn new() -> Self {
        ShadowTex { tw: 0, th: 0, off_x: 0, off_y: 0, alpha: Vec::new(), key: (0, 0, 0, 0, 0), valid: false }
    }

    /// Ensure the texture matches `(w, h, radius)` + elevation `(dy, spread,
    /// base_alpha)`; rebakes only when those change. Cheap no-op otherwise.
    pub fn ensure(&mut self, w: u32, h: u32, radius: u32, dy: i32, spread: i32, base_alpha: u32) {
        // Defensive bound: a shadow texture is (w+2·spread)·(h+2·spread) pixels —
        // if a bad/overflowed dimension reached here it would allocate gigabytes
        // and loop billions of times, silently freezing the compositor. No real
        // window exceeds the screen, so clamp hard. (The window-register path also
        // rejects oversized geometry; this is the last line of defense.)
        let w = w.min(8192);
        let h = h.min(8192);
        let spread = spread.clamp(0, 256);
        let key = (w, h, dy, spread, base_alpha);
        if self.valid && self.key == key {
            return;
        }
        let r = radius.min(w / 2).min(h / 2) as i32;
        let tw = w + 2 * spread as u32;
        let th = h + 2 * spread as u32;
        // Symmetric placement — the penumbra wraps the window with no gap; the
        // "drop" comes from the directional alpha ramp inside `shadow_alpha_at`.
        self.off_x = -spread;
        self.off_y = -spread;

        // Reserve with headroom for the largest elevation at this size, so merely
        // toggling focus (which changes `spread`) never reallocates.
        let reserve = ((w + 80) as usize) * ((h + 80) as usize);
        let need = (tw * th) as usize;
        if self.alpha.capacity() < need.max(reserve) {
            self.alpha = Vec::with_capacity(need.max(reserve));
        }
        self.alpha.clear();
        self.alpha.resize(need, 0);

        for ty in 0..th as i32 {
            let py = ty + self.off_y; // window-local pixel y
            let row = (ty as u32 * tw) as usize;
            for tx in 0..tw as i32 {
                let px = tx + self.off_x;
                self.alpha[row + tx as usize] =
                    shadow_alpha_at(px, py, w as i32, h as i32, r, dy, spread, base_alpha as i32);
            }
        }
        self.tw = tw;
        self.th = th;
        self.key = key;
        self.valid = true;
    }
}

/// Horizontal inset of a rounded-rectangle scanline `j` (0-based, of `hh` rows)
/// for corner radius `r`. `top`/`bottom` select which pair of corners is rounded.
#[inline]
pub(super) fn round_inset(j: i32, hh: i32, r: i32, top: bool, bottom: bool) -> i32 {
    if r <= 0 {
        return 0;
    }
    let dy = if top && j < r {
        r - j
    } else if bottom && j >= hh - r {
        j - (hh - r) + 1
    } else {
        0
    };
    if dy > 0 {
        (r - isqrt((r * r - dy * dy).max(0) as u32) as i32).max(0)
    } else {
        0
    }
}
