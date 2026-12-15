//! Tools and their options: the tool list (rail order, names, shortcuts) and
//! the per-tool settings the options bar edits (sliders, toggles, segments).

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tool {
    Select,
    Hand,
    Brush,
    Pencil,
    Eraser,
    Fill,
    Picker,
    Text,
    Line,
    Rect,
    Ellipse,
    RoundRect,
    Zoom,
}

/// Rail order: (tool, name key, shortcut letter).
pub const TOOLS: [(Tool, &str, char); 13] = [
    (Tool::Select, "paint2.tool_select", 'M'),
    (Tool::Hand, "paint2.tool_hand", 'H'),
    (Tool::Brush, "paint2.tool_brush", 'B'),
    (Tool::Pencil, "paint.tool_pencil", 'P'),
    (Tool::Eraser, "paint.tool_eraser", 'E'),
    (Tool::Fill, "paint.tool_fill", 'G'),
    (Tool::Picker, "paint2.tool_picker", 'I'),
    (Tool::Text, "paint2.tool_text", 'T'),
    (Tool::Line, "paint.tool_line", 'L'),
    (Tool::Rect, "paint.tool_rect", 'R'),
    (Tool::Ellipse, "paint.tool_ellipse", 'O'),
    (Tool::RoundRect, "paint2.tool_rrect", 'U'),
    (Tool::Zoom, "paint2.tool_zoom", 'Z'),
];

pub fn tool_index(t: Tool) -> usize {
    TOOLS.iter().position(|e| e.0 == t).unwrap_or(0)
}

pub fn tool_for_key(c: char) -> Option<Tool> {
    let c = c.to_ascii_uppercase();
    TOOLS.iter().find(|e| e.2 == c).map(|e| e.0)
}


/// Option sliders (which value they edit depends on the current tool).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sl {
    Size,
    Hardness,
    Opacity,
    Width,
    Radius,
    Tolerance,
    TextSize,
}

/// Option toggles.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tg {
    EraserBg,
    Contiguous,
    Bold,
    Italic,
}

/// Option segment groups.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sg {
    /// 0 outline, 1 fill, 2 outline + fill.
    ShapeStyle,
    /// 0 sans, 1 mono.
    Font,
}

pub struct Opts {
    pub brush_size: i32,
    pub brush_hard: i32,
    pub brush_opacity: i32,
    pub eraser_size: i32,
    pub eraser_hard: i32,
    pub eraser_opacity: i32,
    pub eraser_bg: bool,
    pub line_width: i32,
    pub shape_style: u8,
    pub shape_width: i32,
    pub shape_radius: i32,
    pub fill_tol: i32,
    pub fill_contig: bool,
    pub text_size: i32,
    pub text_bold: bool,
    pub text_italic: bool,
    pub text_mono: bool,
}

impl Opts {
    pub fn new() -> Opts {
        Opts {
            brush_size: 12,
            brush_hard: 80,
            brush_opacity: 100,
            eraser_size: 20,
            eraser_hard: 100,
            eraser_opacity: 100,
            eraser_bg: false,
            line_width: 3,
            shape_style: 0,
            shape_width: 3,
            shape_radius: 16,
            fill_tol: 12,
            fill_contig: true,
            text_size: 32,
            text_bold: false,
            text_italic: false,
            text_mono: false,
        }
    }

    /// The value a slider edits for `tool`, with its range and unit suffix
    /// (`true` = percent, `false` = px). None if `tool` has no such slider.
    pub fn slider(&mut self, tool: Tool, s: Sl) -> Option<(&mut i32, i32, i32, bool)> {
        Some(match (tool, s) {
            (Tool::Brush, Sl::Size) => (&mut self.brush_size, 1, 200, false),
            (Tool::Brush, Sl::Hardness) => (&mut self.brush_hard, 0, 100, true),
            (Tool::Brush, Sl::Opacity) => (&mut self.brush_opacity, 1, 100, true),
            (Tool::Eraser, Sl::Size) => (&mut self.eraser_size, 1, 200, false),
            (Tool::Eraser, Sl::Hardness) => (&mut self.eraser_hard, 0, 100, true),
            (Tool::Eraser, Sl::Opacity) => (&mut self.eraser_opacity, 1, 100, true),
            (Tool::Line, Sl::Width) => (&mut self.line_width, 1, 100, false),
            (Tool::Rect | Tool::Ellipse | Tool::RoundRect, Sl::Width) => (&mut self.shape_width, 1, 100, false),
            (Tool::RoundRect, Sl::Radius) => (&mut self.shape_radius, 0, 200, false),
            (Tool::Fill, Sl::Tolerance) => (&mut self.fill_tol, 0, 100, true),
            (Tool::Text, Sl::TextSize) => (&mut self.text_size, 6, 300, false),
            _ => return None,
        })
    }

    pub fn slider_value(&mut self, tool: Tool, s: Sl) -> Option<(i32, i32, i32, bool)> {
        self.slider(tool, s).map(|(v, a, b, p)| (*v, a, b, p))
    }

    /// Set a slider value (clamped). True if it changed.
    pub fn set_slider(&mut self, tool: Tool, s: Sl, v: i32) -> bool {
        match self.slider(tool, s) {
            Some((r, a, b, _)) => {
                let nv = v.clamp(a, b);
                let ch = *r != nv;
                *r = nv;
                ch
            }
            None => false,
        }
    }

    pub fn toggle(&mut self, t: Tg) -> &mut bool {
        match t {
            Tg::EraserBg => &mut self.eraser_bg,
            Tg::Contiguous => &mut self.fill_contig,
            Tg::Bold => &mut self.text_bold,
            Tg::Italic => &mut self.text_italic,
        }
    }

    pub fn seg(&self, s: Sg) -> u8 {
        match s {
            Sg::ShapeStyle => self.shape_style,
            Sg::Font => self.text_mono as u8,
        }
    }

    pub fn set_seg(&mut self, s: Sg, v: u8) {
        match s {
            Sg::ShapeStyle => self.shape_style = v.min(2),
            Sg::Font => self.text_mono = v == 1,
        }
    }
}

/// One element of a tool's options bar, in reading order.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OptItem {
    Slider(Sl, &'static str),
    Toggle(Tg, &'static str),
    Seg(Sg, &'static [&'static str]),
    /// A command button (the selection tool's Crop / Deselect …).
    Button(crate::menu::Cmd, &'static str),
    /// A muted hint.
    Hint(&'static str),
}

/// The options bar layout for `t`.
pub fn options(t: Tool) -> &'static [OptItem] {
    use OptItem::*;
    match t {
        Tool::Brush => &[Slider(Sl::Size, "paint2.opt_size"), Slider(Sl::Hardness, "paint2.opt_hardness"), Slider(Sl::Opacity, "paint2.opt_opacity")],
        Tool::Eraser => &[
            Slider(Sl::Size, "paint2.opt_size"),
            Slider(Sl::Hardness, "paint2.opt_hardness"),
            Slider(Sl::Opacity, "paint2.opt_opacity"),
            Toggle(Tg::EraserBg, "paint2.opt_erase_bg"),
        ],
        Tool::Pencil => &[Hint("paint2.hint_pencil")],
        Tool::Line => &[Slider(Sl::Width, "paint2.opt_width"), Hint("paint2.hint_line")],
        Tool::Rect | Tool::Ellipse => &[
            Seg(Sg::ShapeStyle, &["paint2.style_outline", "paint2.style_fill", "paint2.style_both"]),
            Slider(Sl::Width, "paint2.opt_width"),
            Hint("paint2.hint_shape"),
        ],
        Tool::RoundRect => &[
            Seg(Sg::ShapeStyle, &["paint2.style_outline", "paint2.style_fill", "paint2.style_both"]),
            Slider(Sl::Width, "paint2.opt_width"),
            Slider(Sl::Radius, "paint2.opt_radius"),
        ],
        Tool::Fill => &[Slider(Sl::Tolerance, "paint2.opt_tolerance"), Toggle(Tg::Contiguous, "paint2.opt_contiguous")],
        Tool::Picker => &[Hint("paint2.hint_picker")],
        Tool::Text => &[
            Seg(Sg::Font, &["paint2.font_sans", "paint2.font_mono"]),
            Slider(Sl::TextSize, "paint2.opt_size"),
            Toggle(Tg::Bold, "paint2.opt_bold"),
            Toggle(Tg::Italic, "paint2.opt_italic"),
            Hint("paint2.hint_text"),
        ],
        Tool::Select => &[
            Button(crate::menu::Cmd::SelectAll, "paint2.m_select_all"),
            Button(crate::menu::Cmd::Deselect, "paint2.m_deselect"),
            Button(crate::menu::Cmd::Crop, "paint2.m_crop"),
            Hint("paint2.hint_select"),
        ],
        Tool::Hand => &[Hint("paint2.hint_hand")],
        Tool::Zoom => &[Hint("paint2.hint_zoom")],
    }
}
