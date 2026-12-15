//! Selection controls: Dropdown, DatePicker, TimePicker (+ civil-date math).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::design;

use super::*;

const DD_ITEM_H: i32 = 28;

pub struct Dropdown {
    pub bounds: Rect,
    options: Vec<String>,
    pub selected: usize,
    open: bool,
    hot: i32,
}

impl Dropdown {
    pub fn new(options: &[&str], selected: usize) -> Box<Dropdown> {
        Box::new(Dropdown {
            bounds: Rect::new(0, 0, 0, 0),
            options: options.iter().map(|s| String::from(*s)).collect(),
            selected,
            open: false,
            hot: -1,
        })
    }
    fn list_rect(&self) -> Rect {
        let b = self.bounds;
        Rect::new(b.x, b.y + b.h as i32 + 2, b.w, (self.options.len() as i32 * DD_ITEM_H).max(1) as u32)
    }
}

impl Widget for Dropdown {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) { self.bounds = r; }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let b = self.bounds;
        // Frosted dropdown: translucent fill, AA accent ring when open (no border line).
        ctx.canvas.fill_round_rect_blend(b.x, b.y, b.w, b.h, design::radius::MD, glass(FIELD_BG, GLASS_A));
        let ring = if self.open { ctx.theme.accent } else { FIELD_BORDER };
        ctx.canvas.stroke_round_rect_aa(b.x, b.y, b.w, b.h, design::radius::MD, ring);
        // Value on the leading side, chevron on the trailing side (mirrored in RTL).
        let px = ctx.theme.px(16);
        if let Some(opt) = self.options.get(self.selected) {
            let t = fit_px(ctx.canvas, opt, px, b.w as i32 - 40);
            let tw = ctx.canvas.measure_text_px(&t, px);
            ctx.canvas.draw_text_px(crate::i18n::align_start(b.x, b.w as i32, tw, 10), b.y + (b.h as i32 - px as i32) / 2, &t, ctx.theme.fg, px);
        }
        let chev = if crate::i18n::is_rtl() { b.x + 16 } else { b.x + b.w as i32 - 16 };
        draw_chevron(ctx.canvas, chev, b.y + b.h as i32 / 2, ctx.theme.muted);
    }
    fn draw_overlay(&mut self, ctx: &mut DrawCtx) {
        if !self.open {
            return;
        }
        let lr = self.list_rect();
        // Light popup: soft shadow + a white card with a hairline; hovered item gets
        // a faint accent wash, selected item is accent-coloured.
        ctx.canvas.soft_shadow_round(lr.x, lr.y, lr.w, lr.h, design::radius::MD, 6, 16, 0x30);
        ctx.canvas.fill_round_rect_aa(lr.x, lr.y, lr.w, lr.h, design::radius::MD, popup_bg(ctx.theme));
        ctx.canvas.stroke_round_rect_aa(lr.x, lr.y, lr.w, lr.h, design::radius::MD, FIELD_BORDER);
        for (i, opt) in self.options.iter().enumerate() {
            let iy = lr.y + i as i32 * DD_ITEM_H;
            if i as i32 == self.hot {
                ctx.canvas.fill_rect(lr.x + 2, iy, lr.w - 4, DD_ITEM_H as u32, design::mix(popup_bg(ctx.theme), ctx.theme.accent, 32));
            }
            let col = if i == self.selected { ctx.theme.accent } else { ctx.theme.fg };
            let px = ctx.theme.px(16);
            let tw = ctx.canvas.measure_text_px(opt, px);
            ctx.canvas.draw_text_px(crate::i18n::align_start(lr.x, lr.w as i32, tw, 10), iy + (DD_ITEM_H - px as i32) / 2, opt, col, px);
        }
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if self.open {
            let lr = self.list_rect();
            self.hot = if lr.contains(ev.mx, ev.my) {
                ((ev.my - lr.y) / DD_ITEM_H).clamp(0, self.options.len() as i32 - 1)
            } else {
                -1
            };
            if ev.pressed {
                if lr.contains(ev.mx, ev.my) {
                    self.selected = self.hot.max(0) as usize;
                    self.open = false;
                    return WidgetEvent::Selected(self.selected);
                }
                self.open = false; // click outside closes
            }
            return WidgetEvent::None;
        }
        if ev.pressed && self.bounds.contains(ev.mx, ev.my) {
            self.open = true;
            self.hot = self.selected as i32;
        }
        WidgetEvent::None
    }
    fn overlay_active(&self) -> bool {
        self.open
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if self.bounds.contains(mx, my) || (self.open && self.list_rect().contains(mx, my)) {
            CursorKind::Pointer
        } else {
            CursorKind::Default
        }
    }
}

// ── DatePicker ───────────────────────────────────────────────────────────────
pub struct DatePicker {
    pub bounds: Rect,
    pub year: i64,
    pub month: u32,
    pub day: u32,
    open: bool,
    view_y: i64,
    view_m: u32,
}

impl DatePicker {
    pub fn new(year: i64, month: u32, day: u32) -> Box<DatePicker> {
        Box::new(DatePicker { bounds: Rect::new(0, 0, 0, 0), year, month, day, open: false, view_y: year, view_m: month })
    }
    /// The calendar card, aligned to the field's leading edge.
    fn popup(&self) -> Rect {
        let b = self.bounds;
        let w = 230;
        let x = if crate::i18n::is_rtl() { b.x + b.w as i32 - w } else { b.x };
        Rect::new(x, b.y + b.h as i32 + 2, w as u32, (CAL_GRID_Y + 6 * CAL_ROW_H + 8) as u32)
    }
    fn cell_w(&self) -> i32 {
        (self.popup().w as i32 - 16) / 7
    }
    /// Grid column (0 = leading) of `wd` (0 = Sunday) for the locale's first
    /// weekday.
    fn col_of(wd: u32) -> i32 {
        let first = crate::i18n::fmt().first_weekday() as u32;
        ((wd + 7 - first) % 7) as i32
    }
    /// Screen rect of grid cell (`col`, `row`) — columns run right-to-left in RTL.
    fn cell(&self, col: i32, row: i32) -> Rect {
        let p = self.popup();
        let cw = self.cell_w();
        let inner = Rect::new(p.x + 8, p.y, (cw * 7) as u32, p.h);
        let r = Rect::new(inner.x + col * cw, p.y + CAL_GRID_Y + row * CAL_ROW_H, cw as u32, CAL_ROW_H as u32);
        crate::i18n::mirror_rect(r, inner)
    }
    /// Cell of day `d` in the viewed month.
    fn day_cell(&self, d: i32) -> Rect {
        let slot = Self::col_of(weekday(self.view_y, self.view_m, 1)) + d - 1;
        self.cell(slot % 7, slot / 7)
    }
    /// (previous-month, next-month) arrow hit rects. The previous month sits
    /// on the leading side: left in LTR, right in RTL.
    fn nav_rects(&self) -> (Rect, Rect) {
        let p = self.popup();
        let l = Rect::new(p.x, p.y, 30, 30);
        let r = Rect::new(p.x + p.w as i32 - 30, p.y, 30, 30);
        if crate::i18n::is_rtl() { (r, l) } else { (l, r) }
    }
    fn shift_month(&mut self, d: i32) {
        let m0 = self.view_y * 12 + self.view_m as i64 - 1 + d as i64;
        self.view_y = m0.div_euclid(12);
        self.view_m = (m0.rem_euclid(12) + 1) as u32;
    }
}

/// Calendar popup metrics: weekday header row and day grid offsets.
const CAL_HEAD_Y: i32 = 36;
const CAL_GRID_Y: i32 = 58;
const CAL_ROW_H: i32 = 26;

impl Widget for DatePicker {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) { self.bounds = r; }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let b = self.bounds;
        // Frosted date field: translucent fill, AA accent ring when open.
        ctx.canvas.fill_round_rect_blend(b.x, b.y, b.w, b.h, design::radius::MD, glass(FIELD_BG, GLASS_A));
        let ring = if self.open { ctx.theme.accent } else { FIELD_BORDER };
        ctx.canvas.stroke_round_rect_aa(b.x, b.y, b.w, b.h, design::radius::MD, ring);
        let d = crate::i18n::DateTime {
            year: self.year,
            month: self.month.clamp(1, 12) as u8,
            day: self.day.clamp(1, 31) as u8,
            weekday: weekday(self.year, self.month, self.day) as u8,
            hour: 0,
            minute: 0,
            second: 0,
        };
        let s = crate::i18n::fmt().date_medium(&d);
        let px = ctx.theme.px(16);
        let tw = ctx.canvas.measure_text_px(&s, px);
        ctx.canvas.draw_text_px(crate::i18n::align_start(b.x, b.w as i32, tw, 10), b.y + (b.h as i32 - px as i32) / 2, &s, ctx.theme.fg, px);
    }
    fn draw_overlay(&mut self, ctx: &mut DrawCtx) {
        if !self.open {
            return;
        }
        let p = self.popup();
        // Light calendar popup with a soft shadow + hairline (matches the dropdown).
        ctx.canvas.soft_shadow_round(p.x, p.y, p.w, p.h, design::radius::MD, 6, 16, 0x30);
        ctx.canvas.fill_round_rect_aa(p.x, p.y, p.w, p.h, design::radius::MD, popup_bg(ctx.theme));
        ctx.canvas.stroke_round_rect_aa(p.x, p.y, p.w, p.h, design::radius::MD, FIELD_BORDER);
        let f = crate::i18n::fmt();
        let px = ctx.theme.px(16);
        let hdr = alloc::format!("{} {}", f.month_name(self.view_m as u8), f.digits(&alloc::format!("{}", self.view_y)));
        let hw = ctx.canvas.measure_text_px(&hdr, px);
        ctx.canvas.draw_text_px(p.x + (p.w as i32 - hw) / 2, p.y + 10, &hdr, ctx.theme.fg, px);
        // Month arrows: "<" on the left, ">" on the right in both directions —
        // in RTL the left one goes forward in time (see `nav_rects`).
        let (prev, next) = self.nav_rects();
        let (lr, rr) = if crate::i18n::is_rtl() { (next, prev) } else { (prev, next) };
        for (r, g) in [(lr, "<"), (rr, ">")] {
            let gw = ctx.canvas.measure_text_px(g, px);
            ctx.canvas.draw_text_px(r.x + (r.w as i32 - gw) / 2, p.y + 10, g, ctx.theme.fg, px);
        }
        // Weekday initials, starting from the locale's first weekday.
        let spx = ctx.theme.px(12);
        let cw = self.cell(0, 0).w as i32;
        let narrow = (0..7u8).any(|wd| ctx.canvas.measure_text_px(f.weekday_short(wd), spx) > cw - 4);
        for col in 0..7 {
            let wd = (f.first_weekday() as i32 + col) % 7;
            let r = self.cell(col, 0);
            let name = if narrow { f.weekday_narrow(wd as u8) } else { f.weekday_short(wd as u8) };
            let nw = ctx.canvas.measure_text_px(name, spx);
            ctx.canvas.draw_text_px(r.x + (r.w as i32 - nw) / 2, p.y + CAL_HEAD_Y, name, ctx.theme.muted, spx);
        }
        let dim = days_in_month(self.view_y, self.view_m) as i32;
        let dpx = ctx.theme.px(13);
        for d in 1..=dim {
            let r = self.day_cell(d);
            let (cx, cy) = (r.x + r.w as i32 / 2, r.y + r.h as i32 / 2);
            let today = self.view_y == self.year && self.view_m == self.month && d == self.day as i32;
            if today {
                ctx.canvas.fill_circle_aa(cx, cy, 11, ctx.theme.accent);
            }
            let ds = f.digits(&alloc::format!("{}", d));
            let dw = ctx.canvas.measure_text_px(&ds, dpx);
            ctx.canvas.draw_text_px(cx - dw / 2, cy - dpx as i32 / 2, &ds, if today { 0xFFFFFF } else { ctx.theme.fg }, dpx);
        }
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if self.open {
            if ev.pressed {
                let p = self.popup();
                if !p.contains(ev.mx, ev.my) && !self.bounds.contains(ev.mx, ev.my) {
                    self.open = false;
                    return WidgetEvent::None;
                }
                // nav arrows (header row)
                let (prev, next) = self.nav_rects();
                if prev.contains(ev.mx, ev.my) {
                    self.shift_month(-1);
                    return WidgetEvent::None;
                }
                if next.contains(ev.mx, ev.my) {
                    self.shift_month(1);
                    return WidgetEvent::None;
                }
                // day grid
                let dim = days_in_month(self.view_y, self.view_m) as i32;
                for d in 1..=dim {
                    if self.day_cell(d).contains(ev.mx, ev.my) {
                        self.year = self.view_y;
                        self.month = self.view_m;
                        self.day = d as u32;
                        self.open = false;
                        return WidgetEvent::Changed;
                    }
                }
            }
            return WidgetEvent::None;
        }
        if ev.pressed && self.bounds.contains(ev.mx, ev.my) {
            self.open = true;
            self.view_y = self.year;
            self.view_m = self.month;
        }
        WidgetEvent::None
    }
    fn overlay_active(&self) -> bool {
        self.open
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if self.bounds.contains(mx, my) { CursorKind::Pointer } else { CursorKind::Default }
    }
}

// ── TimePicker (hour/minute steppers) ────────────────────────────────────────
pub struct TimePicker {
    pub bounds: Rect,
    pub hour: i32,
    pub minute: i32,
}

impl TimePicker {
    pub fn new(hour: i32, minute: i32) -> Box<TimePicker> {
        Box::new(TimePicker { bounds: Rect::new(0, 0, 0, 0), hour: hour.clamp(0, 23), minute: minute.clamp(0, 59) })
    }
    // Stepper hit rects: (hour_up, hour_dn, min_up, min_dn). In RTL the
    // group mirrors to the left of the (right-aligned) time, keeping the hour
    // stepper left of the minute one like the digits it controls.
    fn steppers(&self) -> [Rect; 4] {
        let b = self.bounds;
        let cy = b.y + b.h as i32 / 2;
        let (mut hx, mut mx) = (b.x + 70, b.x + 130);
        if crate::i18n::is_rtl() {
            (hx, mx) = (crate::i18n::mirror_x(mx, 22, b.x, b.w as i32), crate::i18n::mirror_x(hx, 22, b.x, b.w as i32));
        }
        [
            Rect::new(hx, cy - 16, 22, 14),
            Rect::new(hx, cy + 2, 22, 14),
            Rect::new(mx, cy - 16, 22, 14),
            Rect::new(mx, cy + 2, 22, 14),
        ]
    }
}

impl Widget for TimePicker {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) { self.bounds = r; }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let b = self.bounds;
        let s = crate::i18n::fmt().time(self.hour as u8, self.minute as u8, true);
        let px = ctx.theme.px(16);
        let tw = ctx.canvas.measure_text_px(&s, px);
        ctx.canvas.draw_text_px(crate::i18n::align_start(b.x, b.w as i32, tw, 0), b.y + (b.h as i32 - px as i32) / 2, &s, ctx.theme.fg, px);
        for (i, r) in self.steppers().iter().enumerate() {
            ctx.canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, 3, ctx.theme.button);
            let up = i % 2 == 0;
            let cy = r.y + r.h as i32 / 2;
            for k in 0..4 {
                if up {
                    ctx.canvas.fill_rect(r.x + 7 + k, cy + 2 - k, 1, 1, ctx.theme.fg);
                    ctx.canvas.fill_rect(r.x + 14 - k, cy + 2 - k, 1, 1, ctx.theme.fg);
                } else {
                    ctx.canvas.fill_rect(r.x + 7 + k, cy - 2 + k, 1, 1, ctx.theme.fg);
                    ctx.canvas.fill_rect(r.x + 14 - k, cy - 2 + k, 1, 1, ctx.theme.fg);
                }
            }
        }
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if ev.pressed {
            let s = self.steppers();
            if s[0].contains(ev.mx, ev.my) { self.hour = (self.hour + 1) % 24; return WidgetEvent::Changed; }
            if s[1].contains(ev.mx, ev.my) { self.hour = (self.hour + 23) % 24; return WidgetEvent::Changed; }
            if s[2].contains(ev.mx, ev.my) { self.minute = (self.minute + 1) % 60; return WidgetEvent::Changed; }
            if s[3].contains(ev.mx, ev.my) { self.minute = (self.minute + 59) % 60; return WidgetEvent::Changed; }
        }
        WidgetEvent::None
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if self.steppers().iter().any(|r| r.contains(mx, my)) { CursorKind::Pointer } else { CursorKind::Default }
    }
}

// ── Group (titled fieldset) ──────────────────────────────────────────────────

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if is_leap(y) { 29 } else { 28 },
        _ => 30,
    }
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as i64;
    let mp = ((m + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// 0 = Sunday … 6 = Saturday.
fn weekday(y: i64, m: u32, d: u32) -> u32 {
    (days_from_civil(y, m, d) + 4).rem_euclid(7) as u32
}

/// Popup card colour: white on a light theme, raised grey on a dark one.
fn popup_bg(t: &Theme) -> u32 {
    if t.is_dark() { 0x2A2D37 } else { 0xFFFFFF }
}
