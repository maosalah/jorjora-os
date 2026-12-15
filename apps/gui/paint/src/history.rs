//! Undo / redo for the image editor, memory-bounded.
//!
//! A step is a [`Patch`]: the pixels of the rectangle an edit touched as they
//! were BEFORE it (a brush stroke stores only its bounding box), or the whole
//! image for edits that change its size (crop, resize, rotate 90°). Applying a
//! patch SWAPS its pixels with the image's, so the same buffer becomes the
//! redo (or undo) step — no second copy. The undo + redo stacks together stay
//! under a byte budget; the oldest steps are dropped first (the newest step is
//! always kept, however big).
//!
//! Pure (`alloc` only) — also compiled by the host test crate.

#![allow(dead_code)]

use super::raster::IRect;
use alloc::vec::Vec;

pub enum Patch {
    /// The pixels of `r` (row-major, `r.w` wide).
    Region { r: IRect, px: Vec<u32> },
    /// A whole image of `w×h`.
    Whole { w: i32, h: i32, px: Vec<u32> },
}

impl Patch {
    /// Capture rect `r` (inside the `w`-wide image `src`).
    pub fn region(src: &[u32], w: i32, r: IRect) -> Patch {
        let mut px = Vec::with_capacity(r.area());
        for y in r.y..r.y1() {
            let o = (y * w + r.x) as usize;
            px.extend_from_slice(&src[o..o + r.w as usize]);
        }
        Patch::Region { r, px }
    }
    pub fn bytes(&self) -> usize {
        match self {
            Patch::Region { px, .. } | Patch::Whole { px, .. } => px.len() * 4 + 32,
        }
    }
    /// Swap this patch with the image (`img` is `w×h`). Returns the image
    /// rect that changed (for a whole-image swap: the new full image).
    pub fn apply(&mut self, img: &mut Vec<u32>, w: &mut i32, h: &mut i32) -> IRect {
        match self {
            Patch::Region { r, px } => {
                let rw = r.w as usize;
                for (j, y) in (r.y..r.y1()).enumerate() {
                    let o = (y * *w + r.x) as usize;
                    img[o..o + rw].swap_with_slice(&mut px[j * rw..j * rw + rw]);
                }
                *r
            }
            Patch::Whole { w: pw, h: ph, px } => {
                core::mem::swap(img, px);
                core::mem::swap(w, pw);
                core::mem::swap(h, ph);
                IRect::new(0, 0, *w, *h)
            }
        }
    }
    pub fn is_whole(&self) -> bool {
        matches!(self, Patch::Whole { .. })
    }
}

pub struct History {
    undo: Vec<Patch>,
    redo: Vec<Patch>,
    bytes: usize,
    pub budget: usize,
}

impl History {
    pub fn new(budget: usize) -> History {
        History { undo: Vec::new(), redo: Vec::new(), bytes: 0, budget }
    }
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn len(&self) -> (usize, usize) {
        (self.undo.len(), self.redo.len())
    }
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.bytes = 0;
    }
    /// Record a new step (clears the redo stack).
    pub fn push(&mut self, p: Patch) {
        for r in self.redo.drain(..) {
            self.bytes -= r.bytes();
        }
        self.bytes += p.bytes();
        self.undo.push(p);
        self.trim();
    }
    fn trim(&mut self) {
        while self.bytes > self.budget && self.undo.len() > 1 {
            let old = self.undo.remove(0);
            self.bytes -= old.bytes();
        }
    }
    /// Undo the last step. Returns (changed rect, whether the image size changed).
    pub fn undo(&mut self, img: &mut Vec<u32>, w: &mut i32, h: &mut i32) -> Option<(IRect, bool)> {
        let mut p = self.undo.pop()?;
        let r = p.apply(img, w, h);
        let whole = p.is_whole();
        self.redo.push(p);
        Some((r, whole))
    }
    /// Redo the last undone step.
    pub fn redo(&mut self, img: &mut Vec<u32>, w: &mut i32, h: &mut i32) -> Option<(IRect, bool)> {
        let mut p = self.redo.pop()?;
        let r = p.apply(img, w, h);
        let whole = p.is_whole();
        self.undo.push(p);
        Some((r, whole))
    }
}
