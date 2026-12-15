//! `Surface` — a per-window offscreen buffer.
//!
//! Each window owns a Surface: an `0xAARRGGBB` pixel buffer holding its fully
//! rendered chrome + content, plus a `dirty` flag. The compositor re-renders a
//! surface only when its window changes (typing, streaming output, focus, hover,
//! geometry) and otherwise just alpha-blits the cached pixels — so an idle or
//! merely-moving window costs a blit, not a full chrome+content re-render.
//!
//! This is the foundation a real compositor needs: independent per-window redraw
//! today, and per-surface opacity / scale / translate (animations) next.
//!
//! The buffer grows to fit the window and is reused for the window's lifetime.
//! The GUI heap is now a freeing allocator, so a resize-grow's old buffer and a
//! closed window's buffer are reclaimed (via `Vec`'s drop) rather than leaked.

#![allow(dead_code)]

use alloc::vec;
use alloc::vec::Vec;

pub struct Surface {
    pub w: u32,
    pub h: u32,
    /// `0xAARRGGBB`: alpha is the window silhouette coverage (0 outside the
    /// rounded card, 255 inside, anti-aliased on the corners) so the compositor
    /// can blend the card over the desktop + drop shadow.
    pub px: Vec<u32>,
    /// Set when the window's appearance changed and the surface must be
    /// re-rendered before the next composite.
    pub dirty: bool,
}

impl Surface {
    pub fn new() -> Self {
        Surface { w: 0, h: 0, px: Vec::new(), dirty: true }
    }

    /// Ensure the buffer matches `(w, h)`. Returns true if the size changed (the
    /// caller should treat the surface as dirty). Growing reallocates; shrinking
    /// reuses the existing capacity.
    pub fn ensure(&mut self, w: u32, h: u32) -> bool {
        // Fast path only when the buffer is EXACTLY w*h — `!is_empty()` would let a
        // short-but-nonzero buffer satisfy a matching (w,h) and leave px.len() <
        // w*h, which a later unguarded surface write (bake_round_alpha) could
        // overrun. Tie the invariant to the real length.
        if self.w == w && self.h == h && self.px.len() == (w as usize) * (h as usize) {
            return false;
        }
        let need = (w as usize) * (h as usize);
        if need > self.px.capacity() {
            // Grow: a fresh allocation (the old buffer is freed when replaced).
            self.px = vec![0u32; need];
        } else {
            self.px.clear();
            self.px.resize(need, 0);
        }
        self.w = w;
        self.h = h;
        self.dirty = true;
        true
    }
}
