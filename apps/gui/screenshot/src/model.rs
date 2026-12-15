//! The Screenshot editor's document model: annotations kept as objects (never
//! burnt into the pixels until export), hit-testing, moving, cropping and the
//! undo / redo history.
//!
//! Pure (`alloc` only, host-tested). Annotation coordinates are pixels of the
//! CURRENT (cropped) image; a crop shifts them so they stay over the same
//! content.

#![allow(dead_code)]

use alloc::string::String;
use alloc::vec::Vec;

use crate::geom::{self, Rect};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tool {
    Select,
    Arrow,
    Pen,
    Highlight,
    Rect,
    Ellipse,
    Line,
    Text,
    Step,
    Blur,
    Crop,
}

/// Toolbar order.
pub const TOOLS: [Tool; 11] = [
    Tool::Select,
    Tool::Arrow,
    Tool::Pen,
    Tool::Highlight,
    Tool::Rect,
    Tool::Ellipse,
    Tool::Line,
    Tool::Text,
    Tool::Step,
    Tool::Blur,
    Tool::Crop,
];

impl Tool {
    /// The keyboard shortcut (lower case).
    pub fn key(self) -> char {
        match self {
            Tool::Select => 'v',
            Tool::Arrow => 'a',
            Tool::Pen => 'p',
            Tool::Highlight => 'h',
            Tool::Rect => 'r',
            Tool::Ellipse => 'o',
            Tool::Line => 'l',
            Tool::Text => 't',
            Tool::Step => 'n',
            Tool::Blur => 'b',
            Tool::Crop => 'c',
        }
    }
    pub fn from_key(c: char) -> Option<Tool> {
        let c = c.to_ascii_lowercase();
        TOOLS.iter().copied().find(|t| t.key() == c)
    }
    /// The i18n key of the tool's name.
    pub fn name_key(self) -> &'static str {
        match self {
            Tool::Select => "shot.tool_select",
            Tool::Arrow => "shot.tool_arrow",
            Tool::Pen => "shot.tool_pen",
            Tool::Highlight => "shot.tool_highlight",
            Tool::Rect => "shot.tool_rect",
            Tool::Ellipse => "shot.tool_ellipse",
            Tool::Line => "shot.tool_line",
            Tool::Text => "shot.tool_text",
            Tool::Step => "shot.tool_step",
            Tool::Blur => "shot.tool_blur",
            Tool::Crop => "shot.tool_crop",
        }
    }
    /// Draws with a press-drag-release gesture on the image.
    pub fn draws(self) -> bool {
        !matches!(self, Tool::Select)
    }
}

/// Stroke widths for S / M / L (image px).
pub const THICK: [i32; 3] = [2, 4, 8];
/// Text sizes for S / M / L (image px).
pub const TEXT_PX: [i32; 3] = [16, 24, 36];
/// Pixelate block size (image px).
pub const BLOCK: i32 = 10;

/// The highlighter's stroke width for thickness `t`.
pub fn highlight_width(t: i32) -> i32 {
    (t * 4).max(12)
}

/// A step badge's radius for thickness `t`.
pub fn step_radius(t: i32) -> i32 {
    10 + t * 2
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Shape {
    Arrow { a: (i32, i32), b: (i32, i32) },
    Line { a: (i32, i32), b: (i32, i32) },
    Rect(Rect),
    Ellipse(Rect),
    Pen(Vec<(i32, i32)>),
    Highlight(Vec<(i32, i32)>),
    /// Top-left `(x, y)` of the text box and its measured size `w`×`h`.
    Text { x: i32, y: i32, w: i32, h: i32, text: String, px: i32 },
    /// A numbered badge centred on `(x, y)`.
    Step { x: i32, y: i32, n: u32 },
    Blur(Rect),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Annot {
    pub shape: Shape,
    /// 0xRRGGBB.
    pub color: u32,
    /// Stroke thickness (image px).
    pub thick: i32,
}

impl Annot {
    pub fn new(shape: Shape, color: u32, thick: i32) -> Annot {
        Annot { shape, color, thick }
    }

    /// The width of the drawn stroke (image px).
    pub fn stroke_w(&self) -> i32 {
        match self.shape {
            Shape::Highlight(_) => highlight_width(self.thick),
            _ => self.thick.max(1),
        }
    }

    /// Every pixel the annotation may touch (anti-aliasing included).
    pub fn bbox(&self) -> Rect {
        let pad = self.stroke_w() / 2 + 2;
        match &self.shape {
            Shape::Arrow { a, b } => {
                let t = self.stroke_w() as i64 * 16;
                let hw = geom::head_half_width(geom::head_len(t), t) / 16 + 2;
                Rect::from_corners(*a, *b).union(Rect::new(b.0, b.1, 1, 1)).inflate(hw.max(pad as i64) as i32)
            }
            Shape::Line { a, b } => Rect::from_corners(*a, *b).union(Rect::new(b.0, b.1, 1, 1)).inflate(pad),
            Shape::Rect(r) | Shape::Ellipse(r) => r.inflate(pad),
            Shape::Pen(p) | Shape::Highlight(p) => points_bbox(p).inflate(pad),
            Shape::Text { x, y, w, h, .. } => Rect::new(*x, *y, (*w).max(1), (*h).max(1)),
            Shape::Step { x, y, .. } => {
                let r = step_radius(self.thick) + 2;
                Rect::new(x - r, y - r, 2 * r + 1, 2 * r + 1)
            }
            Shape::Blur(r) => *r,
        }
    }

    /// The pointer at image pixel `(x, y)` is on the annotation, within `tol`
    /// pixels of its stroke (outlines are hit on the stroke, not inside).
    pub fn hit(&self, x: i32, y: i32, tol: i32) -> bool {
        let p = (x, y);
        let reach = self.stroke_w() / 2 + tol;
        match &self.shape {
            Shape::Arrow { a, b } => {
                if geom::seg_dist(p, *a, *b) <= reach {
                    return true;
                }
                let g = geom::arrow_geom((geom::q4(a.0), geom::q4(a.1)), (geom::q4(b.0), geom::q4(b.1)), self.stroke_w() as i64 * 16);
                geom::in_triangle((geom::q4(x), geom::q4(y)), g.tip, g.left, g.right)
            }
            Shape::Line { a, b } => geom::seg_dist(p, *a, *b) <= reach,
            Shape::Rect(r) => geom::rect_outline_dist(p, *r) <= reach,
            Shape::Ellipse(r) => geom::ellipse_outline_dist(p, *r) <= reach,
            Shape::Pen(pts) | Shape::Highlight(pts) => geom::poly_dist(p, pts) <= reach,
            Shape::Text { .. } | Shape::Blur(_) => self.bbox().inflate(tol).contains(x, y),
            Shape::Step { x: cx, y: cy, .. } => {
                let r = (step_radius(self.thick) + tol) as i64;
                let (dx, dy) = ((x - cx) as i64, (y - cy) as i64);
                dx * dx + dy * dy <= r * r
            }
        }
    }

    /// Move by `(dx, dy)` image pixels.
    pub fn offset(&mut self, dx: i32, dy: i32) {
        let mv = |p: &mut (i32, i32)| {
            p.0 += dx;
            p.1 += dy;
        };
        match &mut self.shape {
            Shape::Arrow { a, b } | Shape::Line { a, b } => {
                mv(a);
                mv(b);
            }
            Shape::Rect(r) | Shape::Ellipse(r) | Shape::Blur(r) => *r = r.offset(dx, dy),
            Shape::Pen(p) | Shape::Highlight(p) => p.iter_mut().for_each(mv),
            Shape::Text { x, y, .. } | Shape::Step { x, y, .. } => {
                *x += dx;
                *y += dy;
            }
        }
    }

    /// Too small to keep (a click without a drag for a drag-shape).
    pub fn degenerate(&self) -> bool {
        match &self.shape {
            Shape::Arrow { a, b } | Shape::Line { a, b } => (a.0 - b.0).abs() < 2 && (a.1 - b.1).abs() < 2,
            Shape::Rect(r) | Shape::Ellipse(r) | Shape::Blur(r) => r.w < 2 || r.h < 2,
            Shape::Pen(p) | Shape::Highlight(p) => p.is_empty(),
            Shape::Text { text, .. } => text.is_empty(),
            Shape::Step { .. } => false,
        }
    }
}

/// Bounding rect of points (each a 1×1 pixel).
pub fn points_bbox(p: &[(i32, i32)]) -> Rect {
    p.iter().fold(Rect::EMPTY, |acc, &(x, y)| acc.union(Rect::new(x, y, 1, 1)))
}

/// Append a freehand point, skipping repeats.
pub fn push_point(pts: &mut Vec<(i32, i32)>, p: (i32, i32)) -> bool {
    if pts.last() == Some(&p) {
        return false;
    }
    pts.push(p);
    true
}

/// A snapshot of everything undo can restore.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Snap {
    pub annots: Vec<Annot>,
    pub crop: Rect,
}

/// The annotations over the base image, and the crop (in base-image pixels).
pub struct Doc {
    pub annots: Vec<Annot>,
    pub crop: Rect,
    /// Base image size.
    pub bw: i32,
    pub bh: i32,
}

impl Doc {
    pub fn new(bw: i32, bh: i32) -> Doc {
        Doc { annots: Vec::new(), crop: Rect::new(0, 0, bw, bh), bw, bh }
    }
    /// Current (cropped) image size.
    pub fn size(&self) -> (i32, i32) {
        (self.crop.w, self.crop.h)
    }
    pub fn image_rect(&self) -> Rect {
        Rect::new(0, 0, self.crop.w, self.crop.h)
    }
    /// The topmost annotation under `(x, y)` (skipping `skip`).
    pub fn hit_top(&self, x: i32, y: i32, tol: i32, skip: Option<usize>) -> Option<usize> {
        (0..self.annots.len()).rev().find(|&i| Some(i) != skip && self.annots[i].hit(x, y, tol))
    }
    /// The number the next step badge gets.
    pub fn next_step(&self) -> u32 {
        self.annots
            .iter()
            .filter_map(|a| match a.shape {
                Shape::Step { n, .. } => Some(n),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            + 1
    }
    pub fn snapshot(&self) -> Snap {
        Snap { annots: self.annots.clone(), crop: self.crop }
    }
    pub fn restore(&mut self, s: Snap) {
        self.annots = s.annots;
        self.crop = s.crop;
    }
    /// Crop to `r` (current image pixels, clamped to the image). Annotations
    /// shift with the content. False (nothing changes) if `r` is empty.
    pub fn apply_crop(&mut self, r: Rect) -> bool {
        let r = r.intersect(self.image_rect());
        if r.is_empty() || r == self.image_rect() {
            return false;
        }
        self.crop = Rect::new(self.crop.x + r.x, self.crop.y + r.y, r.w, r.h);
        for a in self.annots.iter_mut() {
            a.offset(-r.x, -r.y);
        }
        true
    }
}

/// Undo / redo over [`Snap`]s (annotation lists are small, so whole
/// snapshots are cheap).
pub struct History {
    undo: Vec<Snap>,
    redo: Vec<Snap>,
    limit: usize,
}

impl History {
    pub fn new(limit: usize) -> History {
        History { undo: Vec::new(), redo: Vec::new(), limit: limit.max(1) }
    }
    /// Record the state BEFORE an edit (drops the redo branch).
    pub fn push(&mut self, before: Snap) {
        self.undo.push(before);
        if self.undo.len() > self.limit {
            self.undo.remove(0);
        }
        self.redo.clear();
    }
    /// Step back: returns the state to restore (`cur` goes on the redo stack).
    pub fn undo(&mut self, cur: Snap) -> Option<Snap> {
        let s = self.undo.pop()?;
        self.redo.push(cur);
        Some(s)
    }
    pub fn redo(&mut self, cur: Snap) -> Option<Snap> {
        let s = self.redo.pop()?;
        self.undo.push(cur);
        Some(s)
    }
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }
}
