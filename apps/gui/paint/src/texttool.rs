//! The Text tool's rasterizer: turns a (multi-line) string into a coverage
//! mask with the system's TrueType faces, reusing the canvas text engine
//! (shaping, bidi and per-glyph fallback faces such as Arabic) by drawing
//! white-on-black into a private off-screen canvas and reading it back.
//!
//! Faces load lazily from `/etc/system/assets/fonts` the first time a style is
//! used; a missing face falls back to Sans Regular.

use alloc::vec::Vec;
use mikro_gui::canvas::Canvas;
use mikro_gui::sys;
use mikro_gui::ttf::Ttf;
use mikro_gui::widget::line_edit::{Align, LineEdit};
use mikro_gui::widget::Rect;

/// (family, bold, italic) → font file. Mono has no italic face.
fn face_file(mono: bool, bold: bool, italic: bool) -> &'static [u8] {
    match (mono, bold, italic) {
        (true, true, _) => b"/etc/system/assets/fonts/JetBrainsMono-Bold.ttf\0",
        (true, false, _) => b"/etc/system/assets/fonts/JetBrainsMono-Regular.ttf\0",
        (false, false, false) => b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0",
        (false, true, false) => b"/etc/system/assets/fonts/NotoSans-Bold.ttf\0",
        (false, false, true) => b"/etc/system/assets/fonts/NotoSans-Italic.ttf\0",
        (false, true, true) => b"/etc/system/assets/fonts/NotoSans-BoldItalic.ttf\0",
    }
}

fn face_index(mono: bool, bold: bool, italic: bool) -> usize {
    (mono as usize) * 4 + (bold as usize) * 2 + (italic && !mono) as usize
}

/// A rendered text block: `w×h` coverage bytes.
pub struct TextMask {
    pub w: i32,
    pub h: i32,
    pub cov: Vec<u8>,
    /// Line height (for the caret).
    pub line_h: i32,
    pub pad: i32,
}

pub struct TextRaster {
    canvas: Option<Canvas>,
    faces: [Option<Ttf>; 8],
    /// Which face slot is installed in `canvas` (it owns that one).
    current: Option<usize>,
    scratch: Vec<u32>,
}

impl TextRaster {
    pub fn new() -> TextRaster {
        TextRaster { canvas: None, faces: Default::default(), current: None, scratch: Vec::new() }
    }

    fn select(&mut self, mono: bool, bold: bool, italic: bool) {
        let want = face_index(mono, bold, italic);
        if self.current == Some(want) {
            return;
        }
        let c = self.canvas.get_or_insert_with(|| {
            let mut c = Canvas::new(16, 16);
            c.load_fallback_fonts();
            c
        });
        // Give the installed face back to its slot.
        if let Some(cur) = self.current.take() {
            self.faces[cur] = c.take_ttf();
        }
        if self.faces[want].is_none() {
            self.faces[want] = sys::read_file_all(face_file(mono, bold, italic)).and_then(Ttf::load_owned);
        }
        let slot = if self.faces[want].is_some() { want } else { 0 };
        if self.faces[slot].is_none() {
            self.faces[0] = sys::read_file_all(face_file(false, false, false)).and_then(Ttf::load_owned);
        }
        if let Some(f) = self.faces[slot].take() {
            c.set_ttf(f);
            self.current = Some(slot);
        }
    }

    /// Rasterize `text` at `px` pixels. Empty lines still take a line.
    pub fn render(&mut self, text: &str, px: i32, mono: bool, bold: bool, italic: bool) -> TextMask {
        self.select(mono, bold, italic);
        let px = px.clamp(4, 400);
        let line_h = (px * 5 + 3) / 4;
        let pad = (px / 4).max(2); // room for italic overhang / descenders
        let lines: Vec<&str> = text.split('\n').collect();
        let c = self.canvas.as_mut().expect("text canvas");
        let mut w = 1;
        for l in lines.iter() {
            let lw = if l.is_empty() { 0 } else { c.measure_text_px(l, px as u32) };
            w = w.max(lw);
        }
        let n = lines.len() as i32;
        let (cw, ch) = ((w + 2 * pad).min(4096), (n * line_h + pad).min(4096));
        if c.w != cw as u32 || c.h != ch as u32 {
            c.resize(cw as u32, ch as u32);
        }
        c.set_scale(1);
        c.clear_clip();
        c.clear(0);
        for (i, l) in lines.iter().enumerate() {
            if !l.is_empty() {
                c.draw_text_px(pad, i as i32 * line_h, l, 0xFFFFFF, px as u32);
            }
        }
        c.read_region(0, 0, cw as u32, ch as u32, &mut self.scratch);
        let cov = self.scratch.iter().map(|&p| ((p >> 8) & 0xFF) as u8).collect();
        TextMask { w: cw, h: ch, cov, line_h, pad }
    }

    /// Lay `ed` out the way [`render`](Self::render) draws its text (lines
    /// left-aligned at image (`x`, `y`), `line_h` apart, unwrapped) so its
    /// caret / selection / hit-testing match the pixels.
    pub fn layout(&mut self, ed: &mut LineEdit, x: i32, y: i32, px: i32, mono: bool, bold: bool, italic: bool) {
        self.select(mono, bold, italic);
        let px = px.clamp(4, 400);
        ed.line_px = (px * 5 + 3) / 4;
        let Some(c) = self.canvas.as_mut() else { return };
        ed.invalidate();
        ed.layout(c, Rect::new(x, y, 1 << 20, 1 << 20), px as u32);
    }
}

/// The editor of a new text block.
pub fn text_editor() -> LineEdit {
    let mut e = LineEdit::multiline("").max_bytes(2000).align(Align::Left);
    e.wrap = false;
    e
}

/// An in-progress text block on the image.
pub struct TextSess {
    /// Top-left image pixel of the block (where the user clicked).
    pub x: i32,
    pub y: i32,
    /// The text being typed (caret, selection, clipboard, undo).
    pub ed: LineEdit,
    /// The last rendered mask (for the caret / bounds).
    pub mask: Option<TextMask>,
    /// Image rect the last render touched.
    pub drawn: crate::raster::IRect,
}

impl TextSess {
    /// The block's outline (shown as ants while editing).
    pub fn bounds(&self) -> crate::raster::IRect {
        match &self.mask {
            Some(m) => crate::raster::IRect::new(self.x - m.pad, self.y, m.w, m.h),
            None => crate::raster::IRect::new(self.x, self.y, 1, 1),
        }
    }
    /// The caret (1 px wide, image coords); empty while text is selected.
    pub fn caret_rect(&self) -> crate::raster::IRect {
        if self.ed.has_selection() {
            return crate::raster::IRect::EMPTY;
        }
        let lh = self.mask.as_ref().map_or(16, |m| m.line_h);
        match self.ed.caret_pos() {
            Some((x, y)) => crate::raster::IRect::new(x, y, 1, lh),
            None => crate::raster::IRect::new(self.x, self.y, 1, lh),
        }
    }
    /// The selected text's rects (image coords).
    pub fn selection_rects(&self) -> Vec<crate::raster::IRect> {
        self.ed.selection_rects().into_iter().map(|(x, y, w, h)| crate::raster::IRect::new(x, y, w, h)).collect()
    }
}
