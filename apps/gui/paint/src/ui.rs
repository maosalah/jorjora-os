//! The editor chrome: theme colours, layout, and the painters for the menu
//! bar + tool options bar (top), the tool rail, the colour bar and the status
//! bar. Each section is painted on its own (so a status update repaints just
//! the status bar) and records the hit rects of its controls while painting,
//! so drawing and hit-testing can never disagree — including when the
//! layout is mirrored for right-to-left locales.

use alloc::string::String;
use alloc::vec::Vec;

use crate::app::App;
use crate::menu::{self, MENUS};
use crate::raster::IRect;
use crate::tools::{self, OptItem, Sg, Sl, Tg, Tool, TOOLS};
use mikro_gui::apptheme::pick;
use mikro_gui::canvas::Canvas;
use mikro_gui::i18n::{self, is_rtl, tr, trf};
use mikro_gui::widget::tpx;

// ── Theme ────────────────────────────────────────────────────────────────────
#[allow(non_snake_case)]
pub fn CHROME_BG() -> u32 { pick(0xF5F6FA, 0x1B1E28) }
#[allow(non_snake_case)]
pub fn RAIL_BG() -> u32 { pick(0xECEEF3, 0x14161E) }
#[allow(non_snake_case)]
pub fn FG() -> u32 { pick(0x1B2230, 0xE8E9F0) }
#[allow(non_snake_case)]
pub fn MUTED() -> u32 { pick(0x6A7286, 0x9498A8) }
#[allow(non_snake_case)]
pub fn FAINT() -> u32 { pick(0xA0A6B4, 0x5E6274) }
#[allow(non_snake_case)]
pub fn ACCENT() -> u32 { mikro_gui::design::color::accent() }
#[allow(non_snake_case)]
pub fn BTN_BG() -> u32 { pick(0xE6E8EF, 0x262A36) }
#[allow(non_snake_case)]
pub fn BTN_HOVER() -> u32 { pick(0xDADDE6, 0x323748) }
#[allow(non_snake_case)]
pub fn DIVIDER() -> u32 { pick(0xDDE0E8, 0x2A2E3A) }
#[allow(non_snake_case)]
pub fn TIP_BG() -> u32 { pick(0x2B2D3A, 0x2B2D3A) }
#[allow(non_snake_case)]
pub fn POPUP_BG() -> u32 { pick(0xFFFFFF, 0x232633) }
#[allow(non_snake_case)]
pub fn FIELD_BG() -> u32 { pick(0xFFFFFF, 0x14161E) }
/// Background around the image in the viewport.
pub fn view_bg() -> u32 { pick(0xD5D8E0, 0x0F1117) }

// ── Layout (logical px) ──────────────────────────────────────────────────────
pub const MENU_H: i32 = 30;
pub const OPT_H: i32 = 40;
pub const TOP_H: i32 = MENU_H + OPT_H;
pub const RAIL_W: i32 = 80;
pub const PAL_H: i32 = 40;
pub const STATUS_H: i32 = 26;
pub const BOTTOM_H: i32 = PAL_H + STATUS_H;
const BTN: i32 = 34;

pub const PALETTE: [u32; 24] = [
    0x000000, 0x404040, 0x808080, 0xC0C0C0, 0xFFFFFF, 0x7F1D1D,
    0xE03131, 0xE8590C, 0xF59F00, 0xFAB005, 0x82C91E, 0x2F9E44,
    0x12B886, 0x1098AD, 0x1C7ED6, 0x4263EB, 0x7048E8, 0xAE3EC9,
    0xD6336C, 0xF783AC, 0x9C6644, 0xFFD8A8, 0xA5D8FF, 0xB2F2BB,
];
pub const RECENT_MAX: usize = 8;

/// Mirror an x span across the window for RTL locales.
pub fn mx(x: i32, w: i32, ww: i32) -> i32 {
    i18n::mirror_x(x, w, 0, ww)
}
/// Scaled text height for base size `px`.
pub fn th(px: i32) -> i32 {
    tpx(px as u32) as i32
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Section {
    Top = 0,
    Rail = 1,
    Palette = 2,
    Status = 3,
}

pub fn section_rect(s: Section, ww: i32, wh: i32) -> IRect {
    match s {
        Section::Top => IRect::new(0, 0, ww, TOP_H),
        Section::Rail => IRect::new(mx(0, RAIL_W, ww), TOP_H, RAIL_W, (wh - TOP_H - BOTTOM_H).max(0)),
        Section::Palette => IRect::new(0, wh - BOTTOM_H, ww, PAL_H),
        Section::Status => IRect::new(0, wh - STATUS_H, ww, STATUS_H),
    }
}

/// The image viewport (logical).
pub fn view_rect(ww: i32, wh: i32) -> IRect {
    IRect::new(if is_rtl() { 0 } else { RAIL_W }, TOP_H, (ww - RAIL_W).max(1), (wh - TOP_H - BOTTOM_H).max(1))
}

/// A clickable / hoverable control.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hit {
    Menu(usize),
    Tool(usize),
    Slider(Sl),
    Toggle(Tg),
    Seg(Sg, u8),
    Btn(menu::Cmd),
    Primary,
    Secondary,
    Swap,
    Reset,
    Swatch(usize),
    Recent(usize),
    ZoomOut,
    ZoomIn,
    ZoomPct,
    ZoomFit,
}

// ── Pen (logical coordinates) ────────────────────────────────────────────────
pub struct Pen<'a> {
    pub c: &'a mut Canvas,
}
impl<'a> Pen<'a> {
    pub fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, col: u32) {
        self.c.fill_rect(x, y, w.max(0) as u32, h.max(0) as u32, col);
    }
    pub fn rrect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, col: u32) {
        self.c.fill_round_rect_aa(x, y, w.max(0) as u32, h.max(0) as u32, r.max(0) as u32, col);
    }
    pub fn measure(&mut self, t: &str, px: i32) -> i32 {
        self.c.measure_text_px(t, tpx(px.max(1) as u32))
    }
    pub fn text(&mut self, x: i32, y: i32, t: &str, col: u32, px: i32) {
        self.c.draw_text_px(x, y, t, col, tpx(px.max(1) as u32));
    }
    pub fn text_c(&mut self, cx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px);
        self.text(cx - w / 2, y, t, col, px);
    }
    /// Text at the reading-side start of box [x, x+w).
    pub fn text_start(&mut self, x: i32, w: i32, y: i32, t: &str, col: u32, px: i32, pad: i32) {
        let tw = self.measure(t, px);
        self.text(i18n::align_start(x, w, tw, pad), y, t, col, px);
    }
    /// A colour chip: checkerboard under translucent colours.
    pub fn chip(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, argb: u32) {
        let a = argb >> 24;
        if a < 255 {
            self.rrect(x, y, w, h, r, 0xFFFFFF);
            let cs = 5;
            let mut yy = 0;
            while yy < h {
                let mut xx = 0;
                while xx < w {
                    if ((xx / cs) + (yy / cs)) & 1 == 1 {
                        self.rect(x + xx, y + yy, cs.min(w - xx), cs.min(h - yy), 0xCCCCCC);
                    }
                    xx += cs;
                }
                yy += cs;
            }
            if a > 0 {
                self.c.fill_round_rect_blend(x, y, w as u32, h as u32, r as u32, argb);
            }
        } else {
            self.rrect(x, y, w, h, r, argb & 0xFFFFFF);
        }
        self.c.stroke_round_rect_aa(x, y, w as u32, h as u32, r as u32, DIVIDER());
    }
}

// ── Sections ─────────────────────────────────────────────────────────────────

/// Paint every section whose rect meets the canvas clip.
pub fn render_chrome(p: &mut Pen, app: &mut App) {
    for s in [Section::Top, Section::Rail, Section::Palette, Section::Status] {
        let r = section_rect(s, app.ww, app.wh);
        if p.c.clip_intersects_logical(r.x, r.y, r.w.max(0) as u32, r.h.max(0) as u32) {
            render_section(p, app, s);
        }
    }
    // Drop target highlight around the viewport.
    if app.dnd_over {
        let v = view_rect(app.ww, app.wh);
        let a = ACCENT();
        p.rect(v.x, v.y, v.w, 3, a);
        p.rect(v.x, v.y1() - 3, v.w, 3, a);
        p.rect(v.x, v.y, 3, v.h, a);
        p.rect(v.x1() - 3, v.y, 3, v.h, a);
    }
}

pub fn render_section(p: &mut Pen, app: &mut App, s: Section) {
    app.hits[s as usize].clear();
    match s {
        Section::Top => render_top(p, app),
        Section::Rail => render_rail(p, app),
        Section::Palette => render_palette(p, app),
        Section::Status => render_status(p, app),
    }
}

fn push(app: &mut App, s: Section, r: IRect, h: Hit) {
    app.hits[s as usize].push((r, h));
}

/// The control under logical (x, y).
pub fn hit_at(app: &App, x: i32, y: i32) -> Option<Hit> {
    for list in app.hits.iter() {
        for (r, h) in list.iter() {
            if r.contains(x, y) {
                return Some(*h);
            }
        }
    }
    None
}

/// The hit rect of control `h` (for slider drags).
pub fn hit_rect(app: &App, h: Hit) -> Option<IRect> {
    app.hits.iter().flat_map(|l| l.iter()).find(|(_, hh)| *hh == h).map(|(r, _)| *r)
}

fn render_top(p: &mut Pen, app: &mut App) {
    let ww = app.ww;
    p.rect(0, 0, ww, TOP_H, CHROME_BG());
    p.rect(0, MENU_H, ww, 1, DIVIDER());
    p.rect(0, TOP_H - 1, ww, 1, DIVIDER());
    // Menu titles.
    let titles = menu::title_rects(p, ww);
    for (i, r) in titles.iter().enumerate() {
        let open = app.menu == Some(i);
        let hov = app.hover == Some(Hit::Menu(i));
        if open || hov {
            p.rrect(r.x, r.y + 2, r.w, r.h - 4, 6, if open { ACCENT() } else { BTN_HOVER() });
        }
        let fg = if open { 0xFFFFFF } else { FG() };
        p.text_c(r.x + r.w / 2, r.y + (r.h - th(13)) / 2, tr(MENUS[i].title), fg, 13);
        push(app, Section::Top, *r, Hit::Menu(i));
    }
    // Document name + size on the trailing side of the menu bar.
    let used = titles.iter().map(|r| if is_rtl() { ww - r.x } else { r.x1() }).max().unwrap_or(0) + 16;
    let mut s = app.shown_name();
    if app.modified {
        s = String::from("● ") + &s;
    }
    let size = alloc::format!("  ·  {} × {}", i18n::fmt().int(app.w as i64), i18n::fmt().int(app.h as i64));
    s.push_str(&size);
    let room = ww - used - 12;
    if room > 40 {
        let tw = p.measure(&s, 12);
        let x = if is_rtl() { 12 } else { ww - 12 - tw.min(room) };
        let clip = p.c.push_clip(if is_rtl() { 12 } else { used }, 0, room as u32, MENU_H as u32);
        p.text(x, (MENU_H - th(12)) / 2, &s, MUTED(), 12);
        p.c.restore_clip(clip);
    }
    render_options(p, app);
}

/// The per-tool options bar, laid out left to right then mirrored per element.
fn render_options(p: &mut Pen, app: &mut App) {
    let ww = app.ww;
    let y0 = MENU_H;
    let cy = y0 + OPT_H / 2;
    let mut x = 12;
    // Tool name first.
    let name = tr(TOOLS[tools::tool_index(app.tool)].1);
    let nw = p.measure(name, 13);
    p.text(mx(x, nw, ww), cy - th(13) / 2, name, FG(), 13);
    x += nw + 16;
    p.rect(mx(x - 8, 1, ww), y0 + 10, 1, OPT_H - 20, DIVIDER());
    let tool = app.tool;
    for item in tools::options(tool) {
        if x > ww - 40 {
            break;
        }
        match *item {
            OptItem::Slider(sl, key) => {
                let Some((v, lo, hi, pct)) = app.o.slider_value(tool, sl) else { continue };
                let label = tr(key);
                let lw = p.measure(label, 12);
                p.text(mx(x, lw, ww), cy - th(12) / 2, label, MUTED(), 12);
                x += lw + 8;
                let tw = 96;
                let tr_ = IRect::new(mx(x, tw, ww), y0 + 8, tw, OPT_H - 16);
                draw_slider(p, tr_, v, lo, hi, app.hover == Some(Hit::Slider(sl)) || app.slider_drag == Some(sl));
                push(app, Section::Top, tr_, Hit::Slider(sl));
                x += tw + 8;
                let vs = if pct { alloc::format!("{}%", i18n::fmt().int(v as i64)) } else { trf("paint2.px", &i18n::fmt().int(v as i64)) };
                let vw = p.measure(&vs, 12).max(36);
                p.text(mx(x, vw, ww), cy - th(12) / 2, &vs, FG(), 12);
                x += vw + 16;
            }
            OptItem::Toggle(tg, key) => {
                let on = *app.o.toggle(tg);
                let label = tr(key);
                let w = p.measure(label, 12) + 20;
                let r = IRect::new(mx(x, w, ww), cy - 13, w, 26);
                let hov = app.hover == Some(Hit::Toggle(tg));
                p.rrect(r.x, r.y, r.w, r.h, 8, if on { ACCENT() } else if hov { BTN_HOVER() } else { BTN_BG() });
                p.text_c(r.x + r.w / 2, r.y + (r.h - th(12)) / 2, label, if on { 0xFFFFFF } else { FG() }, 12);
                push(app, Section::Top, r, Hit::Toggle(tg));
                x += w + 10;
            }
            OptItem::Seg(sg, keys) => {
                let cur = app.o.seg(sg);
                let ws: Vec<i32> = keys.iter().map(|k| p.measure(tr(k), 12) + 20).collect();
                let total: i32 = ws.iter().sum::<i32>() + 4;
                let g = IRect::new(mx(x, total, ww), cy - 15, total, 30);
                p.rrect(g.x, g.y, g.w, g.h, 9, BTN_BG());
                let mut sx = x + 2;
                for (i, k) in keys.iter().enumerate() {
                    let r = IRect::new(mx(sx, ws[i], ww), cy - 13, ws[i], 26);
                    let on = cur == i as u8;
                    let hov = app.hover == Some(Hit::Seg(sg, i as u8));
                    if on {
                        p.rrect(r.x, r.y, r.w, r.h, 7, ACCENT());
                    } else if hov {
                        p.rrect(r.x, r.y, r.w, r.h, 7, BTN_HOVER());
                    }
                    p.text_c(r.x + r.w / 2, r.y + (r.h - th(12)) / 2, tr(k), if on { 0xFFFFFF } else { FG() }, 12);
                    push(app, Section::Top, r, Hit::Seg(sg, i as u8));
                    sx += ws[i];
                }
                x += total + 14;
            }
            OptItem::Button(cmd, key) => {
                let label = tr(key);
                let w = p.measure(label, 12) + 22;
                let r = IRect::new(mx(x, w, ww), cy - 13, w, 26);
                let en = app.cmd_enabled(cmd);
                let hov = app.hover == Some(Hit::Btn(cmd)) && en;
                p.rrect(r.x, r.y, r.w, r.h, 8, if hov { BTN_HOVER() } else { BTN_BG() });
                p.text_c(r.x + r.w / 2, r.y + (r.h - th(12)) / 2, label, if en { FG() } else { FAINT() }, 12);
                push(app, Section::Top, r, Hit::Btn(cmd));
                x += w + 8;
            }
            OptItem::Hint(key) => {
                let t = tr(key);
                let room = ww - 12 - x;
                if room > 30 {
                    let x0 = mx(x, room, ww);
                    let clip = p.c.push_clip(x0, y0, room as u32, OPT_H as u32);
                    p.text_start(x0, room, cy - th(12) / 2, t, FAINT(), 12, 0);
                    p.c.restore_clip(clip);
                }
                x += room;
            }
        }
    }
}

/// A horizontal slider (RTL: minimum on the right).
fn draw_slider(p: &mut Pen, r: IRect, v: i32, lo: i32, hi: i32, active: bool) {
    let cy = r.y + r.h / 2;
    let x0 = r.x + 7;
    let tw = r.w - 14;
    p.rrect(x0, cy - 2, tw, 4, 2, BTN_HOVER());
    let f = ((v - lo) as i64 * tw as i64 / (hi - lo).max(1) as i64) as i32;
    let kx = if is_rtl() { x0 + tw - f } else { x0 + f };
    if is_rtl() {
        p.rrect(kx, cy - 2, x0 + tw - kx, 4, 2, ACCENT());
    } else {
        p.rrect(x0, cy - 2, f, 4, 2, ACCENT());
    }
    p.c.fill_circle_aa(kx, cy, if active { 8 } else { 7 }, ACCENT());
    p.c.fill_circle_aa(kx, cy, if active { 4 } else { 3 }, 0xFFFFFF);
}

/// Slider value for pointer x inside its hit rect `r`.
pub fn slider_value_at(r: IRect, x: i32, lo: i32, hi: i32) -> i32 {
    let x0 = r.x + 7;
    let tw = (r.w - 14).max(1);
    let mut f = (x - x0).clamp(0, tw);
    if is_rtl() {
        f = tw - f;
    }
    lo + ((f as i64 * (hi - lo) as i64 + tw as i64 / 2) / tw as i64) as i32
}

pub fn rail_btn(i: usize, ww: i32) -> IRect {
    let (c, r) = ((i % 2) as i32, (i / 2) as i32);
    let x = 4 + c * (BTN + 4);
    IRect::new(mx(x, BTN, ww), TOP_H + 8 + r * (BTN + 4), BTN, BTN)
}

fn render_rail(p: &mut Pen, app: &mut App) {
    let s = section_rect(Section::Rail, app.ww, app.wh);
    p.rect(s.x, s.y, s.w, s.h, RAIL_BG());
    p.rect(mx(RAIL_W - 1, 1, app.ww), s.y, 1, s.h, DIVIDER());
    for (i, (t, _, _)) in TOOLS.iter().enumerate() {
        let r = rail_btn(i, app.ww);
        if r.y1() > s.y1() {
            break;
        }
        let on = app.tool == *t;
        let hov = app.hover == Some(Hit::Tool(i));
        let bg = if on { ACCENT() } else if hov { BTN_HOVER() } else { RAIL_BG() };
        p.rrect(r.x, r.y, r.w, r.h, 8, bg);
        draw_tool_icon(p, *t, r.x + r.w / 2, r.y + r.h / 2, if on { 0xFFFFFF } else { FG() }, bg);
        push(app, Section::Rail, r, Hit::Tool(i));
    }
}

/// Procedural tool icons (~18 px), drawn around (cx, cy).
pub fn draw_tool_icon(p: &mut Pen, t: Tool, cx: i32, cy: i32, col: u32, bg: u32) {
    let c = &mut *p.c;
    match t {
        Tool::Select => {
            for k in 0..4 {
                let o = -8 + k * 5;
                c.fill_rect(cx + o, cy - 8, 3, 2, col);
                c.fill_rect(cx + o, cy + 6, 3, 2, col);
                c.fill_rect(cx - 8, cy + o, 2, 3, col);
                c.fill_rect(cx + 6, cy + o, 2, 3, col);
            }
        }
        Tool::Hand => {
            c.fill_round_rect_aa(cx - 6, cy - 1, 12, 9, 4, col);
            for k in 0..4 {
                let fx = cx - 6 + k * 3;
                let top = if k == 1 || k == 2 { cy - 9 } else { cy - 7 };
                c.fill_round_rect_aa(fx, top, 3, (cy + 1 - top) as u32, 1, col);
            }
            c.fill_round_rect_aa(cx + 5, cy - 3, 3, 7, 1, col);
        }
        Tool::Brush => {
            c.stroke_line_aa(cx + 8, cy - 8, cx - 1, cy + 1, 3, col);
            c.fill_circle_aa(cx - 4, cy + 4, 4, col);
            c.stroke_line_aa(cx - 6, cy + 6, cx - 9, cy + 9, 2, col);
        }
        Tool::Pencil => {
            c.stroke_line_aa(cx - 7, cy + 7, cx + 5, cy - 5, 3, col);
            c.fill_circle_aa(cx + 6, cy - 6, 2, col);
        }
        Tool::Eraser => {
            c.fill_round_rect_aa(cx - 8, cy - 5, 16, 10, 2, col);
            c.fill_round_rect_aa(cx - 8, cy - 5, 7, 10, 2, 0xF06080);
        }
        Tool::Fill => {
            c.stroke_line_aa(cx - 7, cy - 1, cx, cy - 8, 2, col);
            c.stroke_line_aa(cx, cy - 8, cx + 7, cy - 1, 2, col);
            c.stroke_line_aa(cx + 7, cy - 1, cx, cy + 6, 2, col);
            c.stroke_line_aa(cx, cy + 6, cx - 7, cy - 1, 2, col);
            c.fill_circle_aa(cx + 8, cy + 6, 2, col);
        }
        Tool::Picker => {
            c.stroke_line_aa(cx - 7, cy + 7, cx + 3, cy - 3, 3, col);
            c.fill_circle_aa(cx + 5, cy - 5, 4, col);
        }
        Tool::Text => {
            c.fill_rect(cx - 7, cy - 8, 14, 3, col);
            c.fill_rect(cx - 1, cy - 8, 3, 16, col);
        }
        Tool::Line => c.stroke_line_aa(cx - 8, cy + 8, cx + 8, cy - 8, 2, col),
        Tool::Rect => {
            c.stroke_line_aa(cx - 8, cy - 6, cx + 8, cy - 6, 2, col);
            c.stroke_line_aa(cx - 8, cy + 6, cx + 8, cy + 6, 2, col);
            c.stroke_line_aa(cx - 8, cy - 6, cx - 8, cy + 6, 2, col);
            c.stroke_line_aa(cx + 8, cy - 6, cx + 8, cy + 6, 2, col);
        }
        Tool::Ellipse => {
            c.fill_circle_aa(cx, cy, 8, col);
            c.fill_circle_aa(cx, cy, 6, bg);
        }
        Tool::RoundRect => {
            c.fill_round_rect_aa(cx - 9, cy - 7, 18, 14, 5, col);
            c.fill_round_rect_aa(cx - 7, cy - 5, 14, 10, 3, bg);
        }
        Tool::Zoom => {
            c.fill_circle_aa(cx - 2, cy - 2, 6, col);
            c.fill_circle_aa(cx - 2, cy - 2, 4, bg);
            c.stroke_line_aa(cx + 2, cy + 2, cx + 8, cy + 8, 3, col);
        }
    }
}

/// Primary / secondary chips + swap / reset, then swatches and recent colours.
fn render_palette(p: &mut Pen, app: &mut App) {
    let (ww, wh) = (app.ww, app.wh);
    let y0 = wh - BOTTOM_H;
    p.rect(0, y0, ww, PAL_H, CHROME_BG());
    p.rect(0, y0, ww, 1, DIVIDER());
    let cy = y0 + PAL_H / 2;
    // Secondary behind/below primary.
    let x = 12;
    let sec = IRect::new(mx(x + 12, 22, ww), cy - 7, 22, 22);
    let prim = IRect::new(mx(x, 22, ww), cy - 15, 22, 22);
    p.chip(sec.x, sec.y, sec.w, sec.h, 5, app.sec);
    p.chip(prim.x, prim.y, prim.w, prim.h, 5, app.prim);
    if app.hover == Some(Hit::Primary) || app.hover == Some(Hit::Secondary) {
        let r = if app.hover == Some(Hit::Primary) { prim } else { sec };
        p.c.stroke_round_rect_aa(r.x - 1, r.y - 1, (r.w + 2) as u32, (r.h + 2) as u32, 6, ACCENT());
    }
    // Primary wins where they overlap: register it first.
    push(app, Section::Palette, prim, Hit::Primary);
    push(app, Section::Palette, sec, Hit::Secondary);
    // Swap (⇄) and reset (small black/white) buttons.
    let swap = IRect::new(mx(x + 40, 18, ww), cy - 16, 18, 14);
    let reset = IRect::new(mx(x + 40, 18, ww), cy + 2, 18, 14);
    let hs = app.hover == Some(Hit::Swap);
    let sc = if hs { ACCENT() } else { MUTED() };
    p.c.stroke_line_aa(swap.x + 3, swap.y + 4, swap.x + 15, swap.y + 4, 1, sc);
    p.c.stroke_line_aa(swap.x + 12, swap.y + 1, swap.x + 15, swap.y + 4, 1, sc);
    p.c.stroke_line_aa(swap.x + 3, swap.y + 10, swap.x + 15, swap.y + 10, 1, sc);
    p.c.stroke_line_aa(swap.x + 3, swap.y + 10, swap.x + 6, swap.y + 13, 1, sc);
    p.rect(reset.x + 3, reset.y + 2, 8, 8, 0x000000);
    p.rect(reset.x + 8, reset.y + 6, 8, 8, 0xFFFFFF);
    p.c.stroke_rect(reset.x + 8, reset.y + 6, 8, 8, if app.hover == Some(Hit::Reset) { ACCENT() } else { MUTED() });
    push(app, Section::Palette, swap, Hit::Swap);
    push(app, Section::Palette, reset, Hit::Reset);
    // Swatches.
    let (sw, gap) = (20, 4);
    let mut sx = x + 72;
    for (i, c) in PALETTE.iter().enumerate() {
        if sx + sw > ww - 12 {
            break;
        }
        let r = IRect::new(mx(sx, sw, ww), cy - sw / 2, sw, sw);
        if app.hover == Some(Hit::Swatch(i)) {
            p.rrect(r.x - 2, r.y - 2, r.w + 4, r.h + 4, 7, BTN_HOVER());
        }
        p.chip(r.x, r.y, r.w, r.h, 5, 0xFF00_0000 | c);
        push(app, Section::Palette, r, Hit::Swatch(i));
        sx += sw + gap;
    }
    // Recent colours.
    if !app.recent.is_empty() && sx + 80 < ww {
        sx += 10;
        p.rect(mx(sx - 6, 1, ww), cy - 12, 1, 24, DIVIDER());
        for (i, c) in app.recent.clone().iter().enumerate() {
            if sx + sw > ww - 12 {
                break;
            }
            let r = IRect::new(mx(sx, sw, ww), cy - sw / 2, sw, sw);
            if app.hover == Some(Hit::Recent(i)) {
                p.rrect(r.x - 2, r.y - 2, r.w + 4, r.h + 4, 7, BTN_HOVER());
            }
            p.chip(r.x, r.y, r.w, r.h, 10, *c);
            push(app, Section::Palette, r, Hit::Recent(i));
            sx += sw + gap;
        }
    }
}

/// Cursor position · image size · selection size · message, and the zoom
/// controls on the trailing side.
fn render_status(p: &mut Pen, app: &mut App) {
    let (ww, wh) = (app.ww, app.wh);
    let y0 = wh - STATUS_H;
    p.rect(0, y0, ww, STATUS_H, RAIL_BG());
    p.rect(0, y0, ww, 1, DIVIDER());
    let ty = y0 + (STATUS_H - th(12)) / 2;
    let f = i18n::fmt();
    // Zoom controls (trailing side, laid out from the right in LTR).
    let mut x = ww - 8;
    let mut place = |w: i32| -> IRect {
        x -= w;
        let r = IRect::new(mx(x, w, ww), y0 + 3, w, STATUS_H - 6);
        x -= 4;
        r
    };
    let fit = place(p.measure(tr("paint2.fit"), 12) + 16);
    let zin = place(22);
    let pct_s = alloc::format!("{}%", f.int(app.view.percent() as i64));
    let pct = place(p.measure(&pct_s, 12).max(36) + 12);
    let zout = place(22);
    for (r, h) in [(zout, Hit::ZoomOut), (pct, Hit::ZoomPct), (zin, Hit::ZoomIn), (fit, Hit::ZoomFit)] {
        if app.hover == Some(h) {
            p.rrect(r.x, r.y, r.w, r.h, 6, BTN_HOVER());
        }
        push(app, Section::Status, r, h);
    }
    let mc = MUTED();
    p.rect(zout.x + 6, zout.y + zout.h / 2, 10, 2, mc);
    p.rect(zin.x + 6, zin.y + zin.h / 2, 10, 2, mc);
    p.rect(zin.x + 10, zin.y + zin.h / 2 - 4, 2, 10, mc);
    p.text_c(pct.x + pct.w / 2, ty, &pct_s, FG(), 12);
    p.text_c(fit.x + fit.w / 2, ty, tr("paint2.fit"), FG(), 12);
    let room = (x - 8).max(0);
    // Leading-side fields.
    let mut parts: Vec<String> = Vec::new();
    if let Some((cx, cy)) = app.cursor_img {
        parts.push(alloc::format!("{}, {}", f.int(cx as i64), f.int(cy as i64)));
    }
    let sel = app.float.as_ref().map(|fl| fl.r).or(app.sel);
    if let Some(s) = sel {
        parts.push(trf("paint2.sel_size", &alloc::format!("{} × {}", f.int(s.w as i64), f.int(s.h as i64))));
    }
    parts.push(app.status_text());
    let s = parts.join("   ·   ");
    let x0 = mx(10, room - 10, ww);
    let clip = p.c.push_clip(x0, y0, (room - 10).max(0) as u32, STATUS_H as u32);
    p.text_start(x0, room - 10, ty, &s, mc, 12, 0);
    p.c.restore_clip(clip);
}

// ── Tooltips ─────────────────────────────────────────────────────────────────

pub fn tip_text(app: &App, h: Hit) -> Option<String> {
    let with_sc = |name: &str, sc: &str| -> String {
        if sc.is_empty() { String::from(name) } else { alloc::format!("{} ({})", name, sc) }
    };
    Some(match h {
        Hit::Tool(i) => {
            let (_, k, c) = TOOLS[i];
            let mut b = [0u8; 4];
            with_sc(tr(k), c.encode_utf8(&mut b))
        }
        Hit::Swatch(i) => crate::color::format_hex(0xFF00_0000 | PALETTE[i]),
        Hit::Recent(i) => crate::color::format_hex(*app.recent.get(i)?),
        Hit::Primary => alloc::format!("{} — {}", tr("paint2.primary"), crate::color::format_hex(app.prim)),
        Hit::Secondary => alloc::format!("{} — {}", tr("paint2.secondary"), crate::color::format_hex(app.sec)),
        Hit::Swap => with_sc(tr("paint2.swap_colors"), "X"),
        Hit::Reset => with_sc(tr("paint2.reset_colors"), "D"),
        Hit::ZoomIn => with_sc(tr("paint2.m_zoom_in"), "Ctrl++"),
        Hit::ZoomOut => with_sc(tr("paint2.m_zoom_out"), "Ctrl+-"),
        Hit::ZoomPct => with_sc(tr("paint2.m_zoom_100"), "Ctrl+1"),
        Hit::ZoomFit => with_sc(tr("paint2.m_zoom_fit"), "Ctrl+0"),
        Hit::Slider(Sl::Size) => with_sc(tr("paint2.opt_size"), "[ ]"),
        _ => return None,
    })
}

/// The tooltip pill's rect for `text` at the pointer (kept inside the window).
pub fn tip_rect(p: &mut Pen, app: &App, text: &str) -> IRect {
    let w = p.measure(text, 13) + 20;
    let h = th(13) + 14;
    let (mx_, my) = app.mouse;
    let x = if is_rtl() { mx_ - 12 - w } else { mx_ + 12 };
    let x = x.min(app.ww - w - 4).max(4);
    let mut y = my + 22;
    if y + h > app.wh - 4 {
        y = my - h - 10;
    }
    IRect::new(x, y, w, h)
}

pub fn render_tip(p: &mut Pen, app: &App, text: &str) {
    let r = tip_rect(p, app, text);
    p.rrect(r.x, r.y, r.w, r.h, 8, TIP_BG());
    p.text(r.x + 10, r.y + (r.h - th(13)) / 2, text, 0xFFFFFF, 13);
}
