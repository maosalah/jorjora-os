//! Small modal forms: New image, Resize image, Canvas size, Brightness /
//! Contrast, Blur and JPEG quality. A form is a titled card of labelled rows
//! (number fields, sliders, check boxes, segmented choices, a 3×3 anchor
//! grid) with OK / Cancel. Rows lay out label-then-control in reading order
//! (mirrored for right-to-left locales); hit rects are recorded while
//! painting so the two always agree.
//!
//! Keys: the focused number is a full line editor (caret, selection, word
//! keys, clipboard; digits only), Tab moves between numbers, Enter = OK,
//! Esc = Cancel.

use alloc::vec::Vec;

use crate::raster::IRect;
use crate::ui::{self, Pen};
use mikro_gui::widget::tpx;
use mikro_gui::i18n::{self, is_rtl, tr};
use mikro_gui::sys::KeyEvent;
use mikro_gui::widget::{EditColors, LineEdit, Rect};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FormKind {
    New,
    Resize,
    CanvasSize,
    BrightCon,
    Blur,
    JpegQuality,
}

pub enum FieldKind {
    Num { ed: LineEdit, min: i32, max: i32, suffix: &'static str },
    Check(bool),
    Slider { val: i32, min: i32, max: i32 },
    Choice { opts: &'static [&'static str], sel: u8 },
    Anchor(u8),
}

pub struct Field {
    pub label: &'static str,
    pub kind: FieldKind,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FHit {
    Field(usize),
    Choice(usize, u8),
    Anchor(usize, u8),
    Ok,
    Cancel,
}

/// What an input did to the form.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FormEv {
    None,
    Redraw,
    /// Field `i` changed (number typed, choice, check box, slider dragging).
    Changed(usize),
    /// A slider was released (the moment to run an expensive preview).
    Settled(usize),
    Ok,
    Cancel,
}

pub struct Form {
    pub kind: FormKind,
    pub title: &'static str,
    pub fields: Vec<Field>,
    pub focus: Option<usize>,
    pub hover: Option<FHit>,
    pub drag: Option<usize>,
    hits: Vec<(IRect, FHit)>,
    card: IRect,
}

const CARD_W: i32 = 400;
const ROW_H: i32 = 42;
const TITLE_H: i32 = 48;
const BTN_ROW: i32 = 58;
const CTRL_W: i32 = 200;

impl Form {
    pub fn new(kind: FormKind, title: &'static str, fields: Vec<Field>) -> Form {
        let mut fields = fields;
        let focus = fields.iter().position(|f| matches!(f.kind, FieldKind::Num { .. }));
        // The first number starts selected: typing replaces it.
        if let Some(FieldKind::Num { ed, .. }) = focus.map(|i| &mut fields[i].kind) {
            ed.select_all();
        }
        Form { kind, title, fields, focus, hover: None, drag: None, hits: Vec::new(), card: IRect::EMPTY }
    }

    pub fn num(label: &'static str, v: i32, min: i32, max: i32, suffix: &'static str) -> Field {
        let ed = LineEdit::with_text(&alloc::format!("{}", v)).max_bytes(5).filter(digit);
        Field { label, kind: FieldKind::Num { ed, min, max, suffix } }
    }
    pub fn slider(label: &'static str, v: i32, min: i32, max: i32) -> Field {
        Field { label, kind: FieldKind::Slider { val: v, min, max } }
    }
    pub fn check(label: &'static str, on: bool) -> Field {
        Field { label, kind: FieldKind::Check(on) }
    }
    pub fn choice(label: &'static str, opts: &'static [&'static str], sel: u8) -> Field {
        Field { label, kind: FieldKind::Choice { opts, sel } }
    }
    pub fn anchor(label: &'static str, sel: u8) -> Field {
        Field { label, kind: FieldKind::Anchor(sel) }
    }

    /// A number / slider / choice / anchor / check value as i32.
    pub fn value(&self, i: usize) -> i32 {
        match &self.fields[i].kind {
            FieldKind::Num { ed, min, max, .. } => ed.value().parse::<i32>().unwrap_or(*min).clamp(*min, *max),
            FieldKind::Check(b) => *b as i32,
            FieldKind::Slider { val, .. } => *val,
            FieldKind::Choice { sel, .. } => *sel as i32,
            FieldKind::Anchor(a) => *a as i32,
        }
    }
    /// The raw number (unclamped, None while the field is empty / invalid).
    pub fn raw(&self, i: usize) -> Option<i32> {
        match &self.fields[i].kind {
            FieldKind::Num { ed, .. } => ed.value().parse::<i32>().ok(),
            _ => Some(self.value(i)),
        }
    }
    pub fn set_num(&mut self, i: usize, v: i32) {
        if let FieldKind::Num { ed, .. } = &mut self.fields[i].kind {
            ed.set_text(&alloc::format!("{}", v));
        }
    }

    fn card_rect(&self, ww: i32, wh: i32) -> IRect {
        let h = TITLE_H + self.fields.iter().map(|f| row_h(f)).sum::<i32>() + BTN_ROW;
        IRect::new((ww - CARD_W) / 2, ((wh - h) / 2).max(8), CARD_W, h)
    }

    /// Mirror an LTR x span inside the card.
    fn mxc(&self, x: i32, w: i32) -> i32 {
        i18n::mirror_x(x, w, self.card.x, self.card.w)
    }

    pub fn render(&mut self, p: &mut Pen, ww: i32, wh: i32) {
        self.card = self.card_rect(ww, wh);
        self.hits.clear();
        p.c.fill_rect_alpha(0, 0, ww as u32, wh as u32, 0x50000000);
        let c = self.card;
        p.c.soft_shadow_round(c.x, c.y, c.w as u32, c.h as u32, 14, 6, 14, 80);
        p.rrect(c.x, c.y, c.w, c.h, 14, ui::POPUP_BG());
        p.text_start(c.x, c.w, c.y + (TITLE_H - ui::th(15)) / 2 + 2, tr(self.title), ui::FG(), 15, 20);
        let mut y = c.y + TITLE_H;
        let ctrl_x = c.x + c.w - 20 - CTRL_W; // LTR control column
        for i in 0..self.fields.len() {
            let rh = row_h(&self.fields[i]);
            let label = tr(self.fields[i].label);
            let lw = p.measure(label, 13);
            p.text(self.mxc(c.x + 20, lw), y + (rh - ui::th(13)) / 2, label, ui::FG(), 13);
            let focus = self.focus == Some(i);
            let hover = self.hover;
            if matches!(self.fields[i].kind, FieldKind::Num { .. }) {
                let fw = 96;
                let r = IRect::new(self.mxc(ctrl_x, fw), y + (rh - 30) / 2, fw, 30);
                p.rrect(r.x, r.y, r.w, r.h, 7, if focus { ui::ACCENT() } else { ui::DIVIDER() });
                p.rrect(r.x + 1, r.y + 1, r.w - 2, r.h - 2, 6, ui::FIELD_BG());
                let mut suffix = "";
                if let FieldKind::Num { ed, suffix: sf, .. } = &mut self.fields[i].kind {
                    let inner = Rect::new(r.x + 7, r.y + 3, (r.w - 14) as u32, (r.h - 6) as u32);
                    ed.draw(p.c, inner, tpx(13), &EditColors::new(ui::FG(), ui::MUTED(), ui::ACCENT()), focus);
                    suffix = sf;
                }
                if !suffix.is_empty() {
                    let s = tr(suffix);
                    let sw = p.measure(s, 12);
                    p.text(self.mxc(ctrl_x + fw + 8, sw), y + (rh - ui::th(12)) / 2, s, ui::MUTED(), 12);
                }
                self.hits.push((r, FHit::Field(i)));
            }
            match &self.fields[i].kind {
                FieldKind::Num { .. } => {}
                FieldKind::Check(on) => {
                    let r = IRect::new(self.mxc(ctrl_x, 22), y + (rh - 22) / 2, 22, 22);
                    let hov = hover == Some(FHit::Field(i));
                    if *on {
                        p.rrect(r.x, r.y, r.w, r.h, 6, ui::ACCENT());
                        p.c.stroke_line_aa(r.x + 5, r.y + 11, r.x + 9, r.y + 15, 2, 0xFFFFFF);
                        p.c.stroke_line_aa(r.x + 9, r.y + 15, r.x + 17, r.y + 6, 2, 0xFFFFFF);
                    } else {
                        p.rrect(r.x, r.y, r.w, r.h, 6, if hov { ui::ACCENT() } else { ui::MUTED() });
                        p.rrect(r.x + 2, r.y + 2, r.w - 4, r.h - 4, 4, ui::FIELD_BG());
                    }
                    self.hits.push((r, FHit::Field(i)));
                }
                FieldKind::Slider { val, min, max } => {
                    let tw = CTRL_W - 50;
                    let r = IRect::new(self.mxc(ctrl_x, tw), y + 6, tw, rh - 12);
                    let cy = r.y + r.h / 2;
                    let f = ((*val - *min) as i64 * (tw - 14) as i64 / (*max - *min).max(1) as i64) as i32;
                    p.rrect(r.x + 7, cy - 2, tw - 14, 4, 2, ui::BTN_HOVER());
                    let kx = if is_rtl() { r.x + 7 + (tw - 14) - f } else { r.x + 7 + f };
                    let a = if is_rtl() { kx } else { r.x + 7 };
                    let b = if is_rtl() { r.x + tw - 7 } else { kx };
                    p.rrect(a, cy - 2, b - a, 4, 2, ui::ACCENT());
                    p.c.fill_circle_aa(kx, cy, 8, ui::ACCENT());
                    p.c.fill_circle_aa(kx, cy, 4, 0xFFFFFF);
                    let vs = i18n::fmt().int(*val as i64);
                    let vw = p.measure(&vs, 13);
                    p.text(self.mxc(ctrl_x + tw + 8, vw), y + (rh - ui::th(13)) / 2, &vs, ui::FG(), 13);
                    self.hits.push((r, FHit::Field(i)));
                }
                FieldKind::Choice { opts, sel } => {
                    let n = opts.len() as i32;
                    let sw = CTRL_W / n.max(1);
                    let g = IRect::new(self.mxc(ctrl_x, sw * n), y + (rh - 30) / 2, sw * n, 30);
                    p.rrect(g.x, g.y, g.w, g.h, 8, ui::BTN_BG());
                    for k in 0..n {
                        let r = IRect::new(self.mxc(ctrl_x + k * sw, sw), g.y + 2, sw, 26);
                        let on = *sel as i32 == k;
                        if on {
                            p.rrect(r.x + 2, r.y, r.w - 4, r.h, 7, ui::ACCENT());
                        } else if hover == Some(FHit::Choice(i, k as u8)) {
                            p.rrect(r.x + 2, r.y, r.w - 4, r.h, 7, ui::BTN_HOVER());
                        }
                        p.text_c(r.x + r.w / 2, r.y + (r.h - ui::th(12)) / 2, tr(opts[k as usize]), if on { 0xFFFFFF } else { ui::FG() }, 12);
                        self.hits.push((r, FHit::Choice(i, k as u8)));
                    }
                }
                FieldKind::Anchor(a) => {
                    let s = 20;
                    // The grid is a position in the IMAGE: only its placement
                    // mirrors, never the column order.
                    let gx = self.mxc(ctrl_x, 3 * s + 8);
                    let gy = y + (rh - (3 * s + 8)) / 2;
                    for k in 0..9u8 {
                        let (col, row) = ((k % 3) as i32, (k / 3) as i32);
                        let r = IRect::new(gx + col * (s + 4), gy + row * (s + 4), s, s);
                        let on = *a == k;
                        let hov = hover == Some(FHit::Anchor(i, k));
                        p.rrect(r.x, r.y, r.w, r.h, 4, if on { ui::ACCENT() } else if hov { ui::BTN_HOVER() } else { ui::BTN_BG() });
                        self.hits.push((r, FHit::Anchor(i, k)));
                    }
                }
            }
            y += rh;
        }
        // Buttons: OK on the trailing side, Cancel before it.
        let bh = 32;
        let by = c.y1() - BTN_ROW + (BTN_ROW - bh) / 2;
        let ok_l = tr("common.ok");
        let ca_l = tr("common.cancel");
        let okw = (p.measure(ok_l, 13) + 32).max(84);
        let caw = (p.measure(ca_l, 13) + 32).max(84);
        let ok = IRect::new(self.mxc(c.x + c.w - 20 - okw, okw), by, okw, bh);
        let ca = IRect::new(self.mxc(c.x + c.w - 20 - okw - 10 - caw, caw), by, caw, bh);
        let hov_ok = self.hover == Some(FHit::Ok);
        p.rrect(ok.x, ok.y, ok.w, ok.h, 9, ui::ACCENT());
        if hov_ok {
            p.c.fill_round_rect_blend(ok.x, ok.y, ok.w as u32, ok.h as u32, 9, 0x28FFFFFF);
        }
        p.text_c(ok.x + ok.w / 2, ok.y + (bh - ui::th(13)) / 2, ok_l, 0xFFFFFF, 13);
        p.rrect(ca.x, ca.y, ca.w, ca.h, 9, if self.hover == Some(FHit::Cancel) { ui::BTN_HOVER() } else { ui::BTN_BG() });
        p.text_c(ca.x + ca.w / 2, ca.y + (bh - ui::th(13)) / 2, ca_l, ui::FG(), 13);
        self.hits.push((ok, FHit::Ok));
        self.hits.push((ca, FHit::Cancel));
    }

    fn hit(&self, x: i32, y: i32) -> Option<FHit> {
        self.hits.iter().find(|(r, _)| r.contains(x, y)).map(|(_, h)| *h)
    }

    fn slider_set(&mut self, i: usize, x: i32) -> bool {
        let Some(r) = self.hits.iter().find(|(_, h)| *h == FHit::Field(i)).map(|(r, _)| *r) else { return false };
        if let FieldKind::Slider { val, min, max } = &mut self.fields[i].kind {
            let v = ui::slider_value_at(r, x, *min, *max);
            if v != *val {
                *val = v;
                return true;
            }
        }
        false
    }

    /// True over an editable number field (I-beam pointer).
    pub fn is_text_at(&self, x: i32, y: i32) -> bool {
        matches!(self.hit(x, y), Some(FHit::Field(i)) if matches!(self.fields[i].kind, FieldKind::Num { .. }))
    }

    /// Mouse input (logical coordinates); `shift` extends a field selection.
    pub fn on_mouse(&mut self, kind: u8, x: i32, y: i32, shift: bool) -> FormEv {
        use mikro_gui::wsproto as ws;
        // A number field's drag selection.
        if let Some(FieldKind::Num { ed, .. }) = self.focus.map(|f| &mut self.fields[f].kind) {
            if ed.is_dragging() {
                match kind {
                    ws::MOUSE_MOVE => return if ed.drag(x, y) { FormEv::Redraw } else { FormEv::None },
                    ws::MOUSE_RELEASE => {
                        ed.release();
                        return FormEv::Redraw;
                    }
                    _ => {}
                }
            }
        }
        match kind {
            ws::MOUSE_MOVE => {
                if let Some(i) = self.drag {
                    return if self.slider_set(i, x) { FormEv::Changed(i) } else { FormEv::None };
                }
                let h = self.hit(x, y);
                if h != self.hover {
                    self.hover = h;
                    return FormEv::Redraw;
                }
                FormEv::None
            }
            ws::MOUSE_PRESS => match self.hit(x, y) {
                Some(FHit::Ok) => FormEv::Ok,
                Some(FHit::Cancel) => FormEv::Cancel,
                Some(FHit::Field(i)) => match &mut self.fields[i].kind {
                    FieldKind::Num { ed, .. } => {
                        // Caret at the click (double click selects the number).
                        ed.press(x, y, shift && self.focus == Some(i), mikro_gui::sys::vdso_uptime_ms());
                        self.focus = Some(i);
                        FormEv::Redraw
                    }
                    FieldKind::Check(b) => {
                        *b = !*b;
                        FormEv::Changed(i)
                    }
                    FieldKind::Slider { .. } => {
                        self.drag = Some(i);
                        self.slider_set(i, x);
                        FormEv::Changed(i)
                    }
                    _ => FormEv::None,
                },
                Some(FHit::Choice(i, k)) => {
                    if let FieldKind::Choice { sel, .. } = &mut self.fields[i].kind {
                        *sel = k;
                    }
                    FormEv::Changed(i)
                }
                Some(FHit::Anchor(i, k)) => {
                    if let FieldKind::Anchor(a) = &mut self.fields[i].kind {
                        *a = k;
                    }
                    FormEv::Changed(i)
                }
                None => FormEv::None,
            },
            ws::MOUSE_RELEASE => match self.drag.take() {
                Some(i) => FormEv::Settled(i),
                None => FormEv::None,
            },
            _ => FormEv::None,
        }
    }

    /// Wheel over a slider nudges it.
    pub fn on_wheel(&mut self, x: i32, y: i32, delta: i32) -> FormEv {
        if let Some(FHit::Field(i)) = self.hit(x, y) {
            if let FieldKind::Slider { val, min, max } = &mut self.fields[i].kind {
                let nv = (*val + delta.signum()).clamp(*min, *max);
                if nv != *val {
                    *val = nv;
                    return FormEv::Settled(i);
                }
            }
        }
        FormEv::None
    }

    /// A key-down: Esc / Enter / Tab drive the form, the rest edits the
    /// focused number.
    pub fn on_key(&mut self, ev: &KeyEvent) -> FormEv {
        use mikro_gui::sys as k;
        match ev.code {
            k::KEY_ESC => return FormEv::Cancel,
            k::KEY_ENTER => return FormEv::Ok,
            k::KEY_TAB => {
                let nums: Vec<usize> = (0..self.fields.len()).filter(|&i| matches!(self.fields[i].kind, FieldKind::Num { .. })).collect();
                if nums.is_empty() {
                    return FormEv::None;
                }
                let shift = ev.mods & k::KMOD_SHIFT != 0;
                let cur = self.focus.and_then(|f| nums.iter().position(|&n| n == f)).unwrap_or(0);
                let next = if shift { (cur + nums.len() - 1) % nums.len() } else { (cur + 1) % nums.len() };
                self.focus = Some(nums[next]);
                if let FieldKind::Num { ed, .. } = &mut self.fields[nums[next]].kind {
                    ed.select_all();
                }
                return FormEv::Redraw;
            }
            _ => {}
        }
        let Some(i) = self.focus else { return FormEv::None };
        let FieldKind::Num { ed, .. } = &mut self.fields[i].kind else { return FormEv::None };
        let r = ed.key_event(ev);
        if r.changed() {
            FormEv::Changed(i)
        } else if r.handled() {
            FormEv::Redraw
        } else {
            FormEv::None
        }
    }
}

/// Number fields accept ASCII and Arabic-Indic digits (stored as ASCII).
fn digit(c: char) -> Option<char> {
    let d = match c {
        '0'..='9' => c as u32 - '0' as u32,
        '\u{660}'..='\u{669}' => c as u32 - 0x660,
        '\u{6F0}'..='\u{6F9}' => c as u32 - 0x6F0,
        _ => return None,
    };
    char::from_digit(d, 10)
}

fn row_h(f: &Field) -> i32 {
    match f.kind {
        FieldKind::Anchor(_) => 3 * 20 + 8 + 14,
        _ => ROW_H,
    }
}
