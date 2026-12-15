//! Selectable text overlay: positioned text boxes over a page (a PDF page or
//! an image), with the selection, copy and find machinery Preview runs on
//! top of them.
//!
//! # Overlay API (for PDF text, OCR results, …)
//!
//! A [`TextLayer`] is a list of boxes in **page coordinates** — PDF points
//! for a PDF page (origin top-left, y down, the page's own `/Rotate`
//! applied, Preview's view rotation NOT applied), image pixels for a
//! picture. Build one with:
//!
//! * [`TextLayer::from_words`]`(Vec<(Rect, String)>)` — one entry per word or
//!   line (OCR output): each box is split evenly across its characters so a
//!   selection can start or end mid-word; entries on the same line are joined
//!   with a space, entries on different lines with a newline;
//! * or a [`TextBuilder`] fed glyph by glyph (the PDF extractor does this).
//!
//! Then hand it to Preview with `State::set_text_overlay(page, layer)`
//! (`page` = 0 for an image), which plugs it into the same machinery the
//! PDF text uses: drag-selection with the I-beam pointer, Ctrl+A, Ctrl+C to
//! the text clipboard, and Ctrl+F find with highlighted matches.
//!
//! Everything here is pure (no canvas, no syscalls), so it is unit-testable
//! on the host.

use alloc::string::String;
use alloc::vec::Vec;

/// An axis-aligned rectangle in page coordinates (`x0 <= x1`, `y0 <= y1`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Rect {
    pub fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
        Rect { x0: x0.min(x1), y0: y0.min(y1), x1: x0.max(x1), y1: y0.max(y1) }
    }
    #[allow(dead_code)] // used by the OCR entry point `from_words`
    pub fn w(&self) -> f32 {
        self.x1 - self.x0
    }
    pub fn h(&self) -> f32 {
        self.y1 - self.y0
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
    pub fn union(&self, o: &Rect) -> Rect {
        Rect { x0: self.x0.min(o.x0), y0: self.y0.min(o.y0), x1: self.x1.max(o.x1), y1: self.y1.max(o.y1) }
    }
}

/// What separates a glyph from the one before it when text is extracted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sep {
    None,
    Space,
    Newline,
}

/// One selectable unit (usually a character; a ligature carries several).
#[derive(Clone, Copy, Debug)]
pub struct Glyph {
    pub rect: Rect,
    /// Byte range of this glyph's text in [`TextLayer::chars`].
    start: u32,
    len: u32,
    pub sep: Sep,
}

/// A run of glyphs on one visual line (indices `first..end`).
#[derive(Clone, Copy, Debug)]
pub struct Line {
    pub first: usize,
    pub end: usize,
    pub rect: Rect,
}

/// The text of a page as positioned glyphs, grouped into lines.
#[derive(Clone, Debug, Default)]
pub struct TextLayer {
    pub glyphs: Vec<Glyph>,
    pub lines: Vec<Line>,
    /// Concatenated glyph texts (without separators).
    chars: String,
}

/// Incremental builder: push glyphs in reading (content) order.
pub struct TextBuilder {
    layer: TextLayer,
}

impl TextBuilder {
    pub fn new() -> TextBuilder {
        TextBuilder { layer: TextLayer::default() }
    }

    /// Add a glyph. Whitespace-only glyphs are not stored: they become a
    /// [`Sep::Space`] before the next glyph.
    pub fn push(&mut self, rect: Rect, text: &str) {
        let l = &mut self.layer;
        if text.chars().all(|c| c.is_whitespace()) {
            if let Some(g) = l.glyphs.last_mut() {
                g.len |= SPACE_AFTER;
            }
            return;
        }
        if !(rect.x0.is_finite() && rect.y0.is_finite() && rect.x1.is_finite() && rect.y1.is_finite()) {
            return;
        }
        let start = l.chars.len() as u32;
        l.chars.push_str(text);
        l.glyphs.push(Glyph { rect, start, len: text.len() as u32, sep: Sep::None });
    }

    /// Group into lines and decide the separators.
    pub fn finish(self) -> TextLayer {
        let mut l = self.layer;
        let n = l.glyphs.len();
        let mut line_start = 0usize;
        let mut line_rect = Rect::default();
        for i in 0..n {
            let g = l.glyphs[i];
            let space_flag = i > 0 && l.glyphs[i - 1].len & SPACE_AFTER != 0;
            if i == 0 {
                line_rect = g.rect;
                continue;
            }
            let p = l.glyphs[i - 1].rect;
            let h = p.h().max(g.rect.h()).max(0.01);
            // Same line: the boxes overlap vertically by at least half the
            // smaller height and the glyph doesn't jump far back to the left.
            let overlap = p.y1.min(g.rect.y1) - p.y0.max(g.rect.y0);
            let min_h = p.h().min(g.rect.h()).max(0.01);
            let same_line = overlap >= 0.5 * min_h && g.rect.x0 >= p.x0 - 0.5 * h && g.rect.x0 - p.x1 < 8.0 * h;
            if same_line {
                let gap = g.rect.x0 - p.x1;
                l.glyphs[i].sep = if space_flag || gap > 0.22 * h { Sep::Space } else { Sep::None };
                line_rect = line_rect.union(&g.rect);
            } else {
                l.glyphs[i].sep = Sep::Newline;
                l.lines.push(Line { first: line_start, end: i, rect: line_rect });
                line_start = i;
                line_rect = g.rect;
            }
        }
        if n > 0 {
            l.lines.push(Line { first: line_start, end: n, rect: line_rect });
        }
        for g in l.glyphs.iter_mut() {
            g.len &= !SPACE_AFTER;
        }
        l
    }
}

impl Default for TextBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Flag bit in `Glyph::len` while building: a space followed this glyph.
const SPACE_AFTER: u32 = 1 << 31;

impl TextLayer {
    /// Build a layer from word / line boxes (e.g. OCR output). Each box is
    /// split evenly across its characters; consecutive boxes on the same line
    /// are separated by a space, others by a newline.
    #[allow(dead_code)] // the OCR entry point (no caller in-tree yet)
    pub fn from_words(items: Vec<(Rect, String)>) -> TextLayer {
        let mut b = TextBuilder::new();
        for (r, text) in items.iter() {
            let n = text.chars().filter(|c| !c.is_whitespace()).count().max(1);
            let cw = r.w() / n as f32;
            let mut k = 0usize;
            let mut buf = [0u8; 4];
            for c in text.chars() {
                if c.is_whitespace() {
                    b.push(Rect::default(), " ");
                    continue;
                }
                let x0 = r.x0 + cw * k as f32;
                b.push(Rect::new(x0, r.y0, x0 + cw, r.y1), c.encode_utf8(&mut buf));
                k += 1;
            }
            // Word boundary.
            b.push(Rect::default(), " ");
        }
        b.finish()
    }

    pub fn is_empty(&self) -> bool {
        self.glyphs.is_empty()
    }

    pub fn len(&self) -> usize {
        self.glyphs.len()
    }

    /// The text of glyph `i`.
    pub fn glyph_text(&self, i: usize) -> &str {
        let g = &self.glyphs[i];
        &self.chars[g.start as usize..(g.start + g.len) as usize]
    }

    /// Whether `(x, y)` is over text (a glyph box, slightly padded).
    pub fn over_text(&self, x: f32, y: f32) -> bool {
        self.lines.iter().any(|ln| {
            let pad = ln.rect.h() * 0.15;
            x >= ln.rect.x0 - pad && x < ln.rect.x1 + pad && y >= ln.rect.y0 - pad && y < ln.rect.y1 + pad
        })
    }

    /// Caret position (0..=len) nearest to `(x, y)`: on the closest line, before
    /// the first glyph whose centre is right of `x` (after the last one else).
    pub fn caret_at(&self, x: f32, y: f32) -> usize {
        let Some(li) = self.line_near(x, y) else { return 0 };
        let ln = self.lines[li];
        for i in ln.first..ln.end {
            let r = self.glyphs[i].rect;
            if x < (r.x0 + r.x1) * 0.5 {
                return i;
            }
        }
        ln.end
    }

    /// The glyph under `(x, y)`, if any.
    pub fn glyph_at(&self, x: f32, y: f32) -> Option<usize> {
        self.glyphs.iter().position(|g| g.rect.contains(x, y))
    }

    fn line_near(&self, x: f32, y: f32) -> Option<usize> {
        let mut best = None;
        let mut best_d = f32::MAX;
        for (i, ln) in self.lines.iter().enumerate() {
            let r = ln.rect;
            let dy = if y < r.y0 { r.y0 - y } else if y > r.y1 { y - r.y1 } else { 0.0 };
            let dx = if x < r.x0 { r.x0 - x } else if x > r.x1 { x - r.x1 } else { 0.0 };
            // Vertical distance dominates; horizontal breaks ties between
            // columns sharing a baseline.
            let d = dy * 4.0 + dx;
            if d < best_d {
                best_d = d;
                best = Some(i);
            }
        }
        best
    }

    /// The word around glyph `i` as a glyph range `(start, end)`.
    pub fn word_at(&self, i: usize) -> (usize, usize) {
        if i >= self.glyphs.len() {
            return (i, i);
        }
        let word = |j: usize| self.glyph_text(j).chars().any(|c| c.is_alphanumeric());
        if !word(i) {
            return (i, i + 1);
        }
        let mut s = i;
        while s > 0 && self.glyphs[s].sep == Sep::None && word(s - 1) {
            s -= 1;
        }
        let mut e = i + 1;
        while e < self.glyphs.len() && self.glyphs[e].sep == Sep::None && word(e) {
            e += 1;
        }
        (s, e)
    }

    /// Text of glyphs `start..end`, with spaces and newlines restored.
    pub fn text_range(&self, start: usize, end: usize) -> String {
        let end = end.min(self.glyphs.len());
        let mut out = String::new();
        for i in start..end {
            if i > start {
                match self.glyphs[i].sep {
                    Sep::None => {}
                    Sep::Space => out.push(' '),
                    Sep::Newline => out.push('\n'),
                }
            }
            out.push_str(self.glyph_text(i));
        }
        out
    }

    /// Highlight rectangles for glyphs `start..end`: one per line segment.
    pub fn range_rects(&self, start: usize, end: usize) -> Vec<Rect> {
        let mut out = Vec::new();
        for ln in self.lines.iter() {
            let s = start.max(ln.first);
            let e = end.min(ln.end);
            if s >= e {
                continue;
            }
            let mut r = self.glyphs[s].rect;
            for i in s + 1..e {
                r = r.union(&self.glyphs[i].rect);
            }
            // Use the line's vertical extent so the band looks even.
            r.y0 = r.y0.min(ln.rect.y0);
            r.y1 = r.y1.max(ln.rect.y1);
            out.push(r);
        }
        out
    }

    /// Case-insensitive matches of `needle` as glyph ranges, in order.
    /// Separators count as one space / newline (a newline also matches a
    /// space in the needle, so phrases wrapped across lines are found).
    pub fn find(&self, needle: &str) -> Vec<(usize, usize)> {
        let pat: Vec<char> = fold(needle.trim());
        if pat.is_empty() || self.glyphs.is_empty() {
            return Vec::new();
        }
        // Flatten: one entry per char with the glyph it belongs to.
        let mut hay: Vec<(char, usize)> = Vec::with_capacity(self.chars.len() + self.glyphs.len());
        for i in 0..self.glyphs.len() {
            if i > 0 && self.glyphs[i].sep != Sep::None {
                hay.push((' ', i));
            }
            for c in fold(self.glyph_text(i)) {
                hay.push((c, i));
            }
        }
        let mut out = Vec::new();
        let mut k = 0usize;
        while k + pat.len() <= hay.len() {
            if hay[k..k + pat.len()].iter().zip(pat.iter()).all(|(a, b)| a.0 == *b) {
                let first = hay[k].1;
                let last = hay[k + pat.len() - 1].1;
                out.push((first, last + 1));
                k += pat.len();
            } else {
                k += 1;
            }
        }
        out
    }
}

/// Case/space folding for find: lowercase, every whitespace run → one space.
fn fold(s: &str) -> Vec<char> {
    let mut out: Vec<char> = Vec::with_capacity(s.len());
    for c in s.chars() {
        if c.is_whitespace() {
            if out.last() != Some(&' ') {
                out.push(' ');
            }
            continue;
        }
        for l in c.to_lowercase() {
            out.push(l);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer() -> TextLayer {
        TextLayer::from_words(alloc::vec![
            (Rect::new(10.0, 10.0, 60.0, 20.0), String::from("Hello")),
            (Rect::new(66.0, 10.0, 116.0, 20.0), String::from("world")),
            (Rect::new(10.0, 30.0, 40.0, 40.0), String::from("two")),
        ])
    }

    #[test]
    fn extract_and_find() {
        let l = layer();
        assert_eq!(l.lines.len(), 2);
        assert_eq!(l.text_range(0, l.len()), "Hello world\ntwo");
        assert_eq!(l.find("WORLD two"), alloc::vec![(5, 13)]);
        assert_eq!(l.caret_at(0.0, 15.0), 0);
        assert_eq!(l.caret_at(200.0, 15.0), 10);
        assert_eq!(l.word_at(7), (5, 10));
    }
}
