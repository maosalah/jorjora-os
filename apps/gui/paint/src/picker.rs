//! The colour picker popup: a saturation/value square, a hue strip, an
//! opacity strip, a hex field and an old/new preview. Edits apply live to the
//! colour being picked; Esc restores the original, Enter / a click outside
//! keeps the new one. Gradients are rendered once into small device-pixel
//! caches (the square only when the hue changes). The card's parts are
//! mirrored for right-to-left locales; the gradients themselves are colour
//! spaces, not text, and keep their orientation.

use alloc::vec::Vec;

use crate::color::{format_hex, hsv_to_rgb, parse_hex, rgb_to_hsv, HUE_MAX};
use crate::raster::IRect;
use crate::ui::{self, Pen};
use mikro_gui::i18n::is_rtl;
use mikro_gui::widget::LineEdit;

const CARD_W: i32 = 232;
const CARD_H: i32 = 270;
const SQ: i32 = 180;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Sv,
    Hue,
    Alpha,
    Hex,
}

pub struct Picker {
    pub primary: bool,
    pub h: u32,
    pub s: u32,
    pub v: u32,
    pub a: u32,
    pub orig: u32,
    /// The hex field's editor (always left-to-right).
    pub hex: LineEdit,
    pub hex_focus: bool,
    pub card: IRect,
    sv_cache: Vec<u32>,
    sv_key: (u32, i32),
    hue_cache: Vec<u32>,
    hue_key: i32,
}

impl Picker {
    pub fn new(primary: bool, color: u32, ww: i32, wh: i32) -> Picker {
        let (h, s, v) = rgb_to_hsv(color);
        let card = IRect::new(ui::mx(10, CARD_W, ww), (wh - ui::BOTTOM_H - CARD_H - 6).max(ui::TOP_H), CARD_W, CARD_H);
        Picker {
            primary,
            h,
            s,
            v,
            a: color >> 24,
            orig: color,
            hex: hex_field(&format_hex(color)),
            hex_focus: false,
            card,
            sv_cache: Vec::new(),
            sv_key: (u32::MAX, 0),
            hue_cache: Vec::new(),
            hue_key: 0,
        }
    }

    pub fn color(&self) -> u32 {
        (self.a.min(255) << 24) | hsv_to_rgb(self.h, self.s, self.v)
    }

    /// Re-anchor after a window resize.
    pub fn relayout(&mut self, ww: i32, wh: i32) {
        self.card = IRect::new(ui::mx(10, CARD_W, ww), (wh - ui::BOTTOM_H - CARD_H - 6).max(ui::TOP_H), CARD_W, CARD_H);
    }

    /// A part's rect (LTR layout inside the card, mirrored for RTL).
    fn part(&self, x: i32, y: i32, w: i32, h: i32) -> IRect {
        let c = self.card;
        let xx = if is_rtl() { c.x + c.w - x - w } else { c.x + x };
        IRect::new(xx, c.y + y, w, h)
    }
    pub fn sv_rect(&self) -> IRect {
        self.part(12, 12, SQ, SQ)
    }
    pub fn hue_rect(&self) -> IRect {
        self.part(12 + SQ + 10, 12, 18, SQ)
    }
    pub fn alpha_rect(&self) -> IRect {
        self.part(12, 12 + SQ + 12, CARD_W - 24, 14)
    }
    pub fn hex_rect(&self) -> IRect {
        self.part(12, 12 + SQ + 38, 110, 28)
    }
    pub fn preview_rect(&self) -> IRect {
        self.part(130, 12 + SQ + 38, CARD_W - 142, 28)
    }

    pub fn part_at(&self, x: i32, y: i32) -> Option<Part> {
        if self.sv_rect().inflate(4).contains(x, y) {
            Some(Part::Sv)
        } else if self.hue_rect().inflate(4).contains(x, y) {
            Some(Part::Hue)
        } else if self.alpha_rect().inflate(4).contains(x, y) {
            Some(Part::Alpha)
        } else if self.hex_rect().contains(x, y) {
            Some(Part::Hex)
        } else {
            None
        }
    }

    /// Pointer at logical (x, y) while dragging `part`. True if the colour changed.
    pub fn drag_to(&mut self, part: Part, x: i32, y: i32) -> bool {
        let before = (self.h, self.s, self.v, self.a);
        match part {
            Part::Sv => {
                let r = self.sv_rect();
                self.s = (((x - r.x).clamp(0, r.w - 1) * 255) / (r.w - 1)) as u32;
                self.v = 255 - (((y - r.y).clamp(0, r.h - 1) * 255) / (r.h - 1)) as u32;
            }
            Part::Hue => {
                let r = self.hue_rect();
                self.h = (((y - r.y).clamp(0, r.h - 1) as u32) * (HUE_MAX - 1)) / (r.h - 1) as u32;
            }
            Part::Alpha => {
                let r = self.alpha_rect();
                let mut f = (x - r.x).clamp(0, r.w - 1);
                if is_rtl() {
                    f = r.w - 1 - f;
                }
                self.a = ((f * 255) / (r.w - 1)) as u32;
            }
            Part::Hex => {}
        }
        let changed = before != (self.h, self.s, self.v, self.a);
        if changed {
            self.hex.set_text(&format_hex(self.color()));
        }
        changed
    }

    /// Apply the hex field (Enter / focus loss). True if it parsed.
    pub fn apply_hex(&mut self) -> bool {
        match parse_hex(self.hex.value()) {
            Some(c) => {
                let (h, s, v) = rgb_to_hsv(c);
                if s > 0 {
                    self.h = h;
                }
                self.s = s;
                self.v = v;
                self.a = c >> 24;
                self.hex.set_text(&format_hex(c));
                true
            }
            None => {
                self.hex.set_text(&format_hex(self.color()));
                false
            }
        }
    }

    /// A key for the hex field (caret, selection, clipboard…). True if
    /// consumed.
    pub fn hex_key(&mut self, ev: &mikro_gui::sys::KeyEvent) -> bool {
        self.hex_focus && self.hex.key_event(ev).handled()
    }

    pub fn render(&mut self, p: &mut Pen) {
        let c = self.card;
        p.c.soft_shadow_round(c.x, c.y, c.w as u32, c.h as u32, 12, 4, 10, 70);
        p.rrect(c.x, c.y, c.w, c.h, 12, ui::POPUP_BG());
        p.c.stroke_round_rect_aa(c.x, c.y, c.w as u32, c.h as u32, 12, ui::DIVIDER());
        let u = p.c.scale();
        // SV square (device-resolution cache).
        let sv = self.sv_rect();
        let side = SQ * u;
        if self.sv_key != (self.h, side) {
            self.sv_cache.clear();
            self.sv_cache.reserve((side * side) as usize);
            for y in 0..side {
                let v = 255 - (y * 255 / (side - 1)) as u32;
                for x in 0..side {
                    let s = (x * 255 / (side - 1)) as u32;
                    self.sv_cache.push(hsv_to_rgb(self.h, s, v));
                }
            }
            self.sv_key = (self.h, side);
        }
        p.c.set_scale(1);
        p.c.blit_rgb(sv.x * u, sv.y * u, side as u32, side as u32, side as u32, &self.sv_cache);
        // Hue strip.
        let hr = self.hue_rect();
        let (hw, hh) = (hr.w * u, hr.h * u);
        if self.hue_key != hh || self.hue_cache.len() != (hw * hh) as usize {
            self.hue_cache.clear();
            for y in 0..hh {
                let col = hsv_to_rgb((y as u32 * (HUE_MAX - 1)) / (hh - 1) as u32, 255, 255);
                for _ in 0..hw {
                    self.hue_cache.push(col);
                }
            }
            self.hue_key = hh;
        }
        p.c.blit_rgb(hr.x * u, hr.y * u, hw as u32, hh as u32, hw as u32, &self.hue_cache);
        p.c.set_scale(u);
        // Alpha strip: checker + ramp of the current colour.
        let ar = self.alpha_rect();
        let rgb = hsv_to_rgb(self.h, self.s, self.v);
        for i in 0..ar.w {
            let f = if is_rtl() { ar.w - 1 - i } else { i };
            let a = (f * 255 / (ar.w - 1).max(1)) as u32;
            for j in 0..2 {
                let ck = if ((i / 7) + j) & 1 == 0 { 0xFFFFFF } else { 0xCCCCCC };
                let it = 255 - a;
                let mixc = |s: u32| ((((ck >> s) & 0xFF) * it + ((rgb >> s) & 0xFF) * a) / 255) << s;
                p.rect(ar.x + i, ar.y + j * 7, 1, 7, mixc(16) | mixc(8) | mixc(0));
            }
        }
        p.c.stroke_rect(ar.x, ar.y, ar.w as u32, ar.h as u32, ui::DIVIDER());
        // Markers.
        let mx_ = sv.x + (self.s as i32 * (sv.w - 1)) / 255;
        let my = sv.y + ((255 - self.v as i32) * (sv.h - 1)) / 255;
        p.c.fill_circle_aa(mx_, my, 6, 0xFFFFFF);
        p.c.fill_circle_aa(mx_, my, 4, rgb);
        let hy = hr.y + (self.h as i32 * (hr.h - 1)) / (HUE_MAX as i32 - 1);
        p.rrect(hr.x - 3, hy - 3, hr.w + 6, 6, 3, 0xFFFFFF);
        p.c.stroke_round_rect_aa(hr.x - 3, hy - 3, (hr.w + 6) as u32, 6, 3, 0x404040);
        let f = (self.a as i32 * (ar.w - 1)) / 255;
        let ax = if is_rtl() { ar.x + ar.w - 1 - f } else { ar.x + f };
        p.rrect(ax - 3, ar.y - 3, 6, ar.h + 6, 3, 0xFFFFFF);
        p.c.stroke_round_rect_aa(ax - 3, ar.y - 3, 6, (ar.h + 6) as u32, 3, 0x404040);
        // Hex field.
        let hx = self.hex_rect();
        p.rrect(hx.x, hx.y, hx.w, hx.h, 7, if self.hex_focus { ui::ACCENT() } else { ui::DIVIDER() });
        p.rrect(hx.x + 1, hx.y + 1, hx.w - 2, hx.h - 2, 6, ui::FIELD_BG());
        // Hex is always left-to-right text.
        let inner = mikro_gui::widget::Rect::new(hx.x + 6, hx.y + 2, (hx.w - 12) as u32, (hx.h - 4) as u32);
        let col = mikro_gui::widget::EditColors::new(ui::FG(), ui::MUTED(), ui::ACCENT());
        self.hex.draw(p.c, inner, mikro_gui::widget::tpx(13), &col, self.hex_focus);
        // Old | new preview (old on the leading side).
        let pr = self.preview_rect();
        let half = pr.w / 2;
        let (old_x, new_x) = if is_rtl() { (pr.x + half, pr.x) } else { (pr.x, pr.x + half) };
        p.chip(old_x, pr.y, half, pr.h, 6, self.orig);
        p.chip(new_x, pr.y, pr.w - half, pr.h, 6, self.color());
    }
}

/// The hex colour field: hex digits and '#', uppercased, left-to-right.
fn hex_field(text: &str) -> LineEdit {
    let mut e = LineEdit::with_text(text).max_bytes(9).filter(|c| if c.is_ascii_hexdigit() || c == '#' { Some(c.to_ascii_uppercase()) } else { None }).placeholder("#");
    e.force_ltr = true;
    e
}
