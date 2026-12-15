//! `ListView` — a virtualized, selectable list / table.
//!
//! Rows are plain string cells laid out in columns (a single column makes it a
//! list; `with_columns` adds a header row and makes it a table). Only the
//! visible rows are drawn, so large lists stay cheap. Selection: click a row
//! (`WidgetEvent::Selected(i)`), double-click or Enter activates it
//! (`WidgetEvent::Submitted`); while focused, Up/Down/Home/End/PgUp/PgDn move
//! the selection. The mouse wheel scrolls; a slim scrollbar appears when the
//! rows overflow. Styling mirrors the light Settings cards: a soft row hover,
//! an accent-tinted selected row with an accent edge bar.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::design;

use super::*;

const BAR_W: u32 = 8;
const HEADER_H: i32 = 30;
/// Frames (≈ compositor ticks) within which two clicks on the same row count
/// as a double-click. `on_event` runs every frame, so it doubles as a clock.
const DOUBLE_CLICK_FRAMES: u32 = 30;

pub struct Column {
    pub title: String,
    /// Fixed width in px; 0 = take the remaining width.
    pub width: u32,
}

pub struct ListView {
    pub bounds: Rect,
    columns: Vec<Column>,
    rows: Vec<Vec<String>>,
    pub selected: Option<usize>,
    pub row_h: i32,
    scroll: i32, // px
    hover: Option<usize>,
    focused: bool,
    dragging_bar: bool,
    drag_dy: i32,
    frame: u32,
    last_click: (usize, u32),
    /// Pending keyboard-driven event, reported from the next `on_event`.
    pending: WidgetEvent,
    csi: u8,
    csi_num: u32,
    /// Text shown when there are no rows (empty = the localized "No items").
    pub empty_text: String,
}

impl ListView {
    /// A single-column list.
    pub fn new(items: &[&str]) -> Box<ListView> {
        let rows = items.iter().map(|s| alloc::vec![String::from(*s)]).collect();
        Box::new(ListView {
            bounds: Rect::new(0, 0, 0, 0),
            columns: Vec::new(),
            rows,
            selected: None,
            row_h: 34,
            scroll: 0,
            hover: None,
            focused: false,
            dragging_bar: false,
            drag_dy: 0,
            frame: 0,
            last_click: (usize::MAX, 0),
            pending: WidgetEvent::None,
            csi: 0,
            csi_num: 0,
            empty_text: String::new(),
        })
    }
    /// Turn the list into a table with a header row: `(title, width)` per
    /// column (width 0 = flexible).
    pub fn with_columns(mut self: Box<Self>, cols: &[(&str, u32)]) -> Box<Self> {
        self.columns = cols.iter().map(|(t, w)| Column { title: String::from(*t), width: *w }).collect();
        self
    }
    /// Replace all rows (each row = one string per column). Keeps the
    /// selection if still in range.
    pub fn set_rows(&mut self, rows: Vec<Vec<String>>) {
        self.rows = rows;
        if let Some(s) = self.selected {
            if s >= self.rows.len() {
                self.selected = None;
            }
        }
        self.hover = None;
        self.scroll = self.scroll.clamp(0, self.max_scroll());
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn row(&self, i: usize) -> Option<&[String]> {
        self.rows.get(i).map(|r| r.as_slice())
    }
    pub fn select(&mut self, i: Option<usize>) {
        self.selected = i.filter(|&i| i < self.rows.len());
        if let Some(i) = self.selected {
            self.ensure_visible(i);
        }
    }

    fn header_h(&self) -> i32 {
        if self.columns.is_empty() { 0 } else { HEADER_H }
    }
    fn body(&self) -> Rect {
        let b = self.bounds;
        let hh = self.header_h();
        Rect::new(b.x, b.y + hh, b.w, (b.h as i32 - hh).max(0) as u32)
    }
    fn content_h(&self) -> i32 {
        self.rows.len() as i32 * self.row_h
    }
    fn max_scroll(&self) -> i32 {
        (self.content_h() - self.body().h as i32).max(0)
    }
    fn overflow(&self) -> bool {
        self.max_scroll() > 0
    }
    /// Scrollbar track: on the trailing edge (left in RTL).
    fn track(&self) -> Rect {
        let body = self.body();
        crate::i18n::mirror_rect(Rect::new(body.x + body.w as i32 - BAR_W as i32 - 2, body.y + 2, BAR_W, body.h.saturating_sub(4)), body)
    }
    fn thumb(&self) -> Rect {
        let t = self.track();
        let ch = self.content_h().max(1);
        let th = (t.h as i32 * self.body().h as i32 / ch).clamp(24.min(t.h as i32), t.h as i32);
        let travel = (t.h as i32 - th).max(0);
        Rect::new(t.x, t.y + travel * self.scroll / self.max_scroll().max(1), t.w, th as u32)
    }
    fn row_at(&self, mx: i32, my: i32) -> Option<usize> {
        let body = self.body();
        if !body.contains(mx, my) {
            return None;
        }
        let i = ((my - body.y + self.scroll) / self.row_h) as usize;
        if i < self.rows.len() { Some(i) } else { None }
    }
    fn ensure_visible(&mut self, i: usize) {
        let y = i as i32 * self.row_h;
        let vh = self.body().h as i32;
        if y < self.scroll {
            self.scroll = y;
        } else if y + self.row_h > self.scroll + vh {
            self.scroll = y + self.row_h - vh;
        }
        self.scroll = self.scroll.clamp(0, self.max_scroll());
    }
    fn page_rows(&self) -> i32 {
        (self.body().h as i32 / self.row_h).max(1)
    }
    fn move_sel(&mut self, d: i32) {
        let n = self.rows.len() as i32;
        if n == 0 {
            return;
        }
        let cur = self.selected.map(|i| i as i32).unwrap_or(if d > 0 { -1 } else { n });
        let next = (cur + d).clamp(0, n - 1) as usize;
        self.selected = Some(next);
        self.ensure_visible(next);
        self.pending = WidgetEvent::Selected(next);
    }
    /// Column x-offsets and widths for the content width `w`, in reading
    /// order from the leading edge (callers mirror with [`Self::col_x`]).
    fn col_layout(&self, w: i32) -> Vec<(i32, i32)> {
        if self.columns.is_empty() {
            return alloc::vec![(0, w)];
        }
        let fixed: i32 = self.columns.iter().map(|c| c.width as i32).sum();
        let flex = self.columns.iter().filter(|c| c.width == 0).count().max(1) as i32;
        let rest = ((w - fixed) / flex).max(40);
        let mut x = 0;
        self.columns
            .iter()
            .map(|c| {
                let cw = if c.width == 0 { rest } else { c.width as i32 };
                let r = (x, cw);
                x += cw;
                r
            })
            .collect()
    }
}

impl ListView {
    /// Screen x of a column span `(cx, cw)` from `col_layout` inside the
    /// content area starting at `x0` of width `w` (mirrored in RTL).
    fn col_x(x0: i32, w: i32, cx: i32, cw: i32) -> i32 {
        crate::i18n::mirror_x(x0 + cx, cw, x0, w)
    }
    /// Text x inside column `[x, x+cw)`: leading-aligned with an 8 px gutter
    /// on the trailing side.
    fn cell_text_x(x: i32, cw: i32, tw: i32) -> i32 {
        if crate::i18n::is_rtl() { x + cw - tw } else { x }
    }
}

impl Widget for ListView {
    fn bounds(&self) -> Rect {
        self.bounds
    }
    fn set_bounds(&mut self, r: Rect) {
        self.bounds = r;
        self.scroll = self.scroll.clamp(0, self.max_scroll());
    }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let b = self.bounds;
        let accent = ctx.theme.accent;
        // A dark theme (the compositor's dark mode) gets a dark well; the
        // light theme keeps the white card exactly as before.
        let dark = (ctx.theme.panel & 0xFF) < 0x80;
        let (edge, well, hover_bg, sel_mix) = if dark { (ctx.theme.border, 0x262A34, 0x30343F, 0x262A34) } else { (0xE3E5EC, 0xFFFFFF, 0xF2F4F8, 0xFFFFFF) };
        // Card: soft border + white fill (Settings card language).
        ctx.canvas.fill_round_rect_aa(b.x, b.y, b.w, b.h, design::radius::MD, edge);
        ctx.canvas.fill_round_rect_aa(b.x + 1, b.y + 1, b.w.saturating_sub(2), b.h.saturating_sub(2), design::radius::MD, well);
        if self.focused {
            draw_focus_ring(ctx.canvas, b, design::radius::MD, accent);
        }
        let rtl = crate::i18n::is_rtl();
        let bar = if self.overflow() { BAR_W as i32 + 6 } else { 0 };
        let content_w = b.w as i32 - bar;
        // The text area: 12 px in from the leading edge, scrollbar on the trailing side.
        let (tx0, tw0) = (if rtl { b.x + bar + 12 } else { b.x + 12 }, content_w - 24);
        let cols = self.col_layout(tw0);
        let px = ctx.theme.px(16);
        let ty_off = (self.row_h - px as i32) / 2;

        // Header.
        if !self.columns.is_empty() {
            for (c, &(cx, cw)) in self.columns.iter().zip(cols.iter()) {
                let t = super::fit_px(ctx.canvas, &c.title, px, cw - 8);
                let x = Self::col_x(tx0, tw0, cx, cw - 8);
                let w = ctx.canvas.measure_text_px(&t, px);
                ctx.canvas.draw_text_px(Self::cell_text_x(x, cw - 8, w), b.y + (HEADER_H - px as i32) / 2, &t, ctx.theme.muted, px);
            }
            ctx.canvas.fill_rect(b.x + 8, b.y + HEADER_H - 1, b.w.saturating_sub(16), 1, edge);
        }

        let body = self.body();
        let saved = ctx.canvas.push_clip(body.x + 1, body.y, body.w.saturating_sub(2), body.h.saturating_sub(1));
        if self.rows.is_empty() {
            let empty = if self.empty_text.is_empty() { crate::i18n::tr("list.no_items") } else { self.empty_text.as_str() };
            let tw = ctx.canvas.measure_text_px(empty, px);
            ctx.canvas.draw_text_px(body.x + (body.w as i32 - tw) / 2, body.y + 16, empty, ctx.theme.muted, px);
        }
        let first = (self.scroll / self.row_h).max(0) as usize;
        let vis = (body.h as i32 / self.row_h + 2) as usize;
        for i in first..(first + vis).min(self.rows.len()) {
            let ry = body.y + i as i32 * self.row_h - self.scroll;
            let rx = if rtl { body.x + bar + 4 } else { body.x + 4 };
            let rr = Rect::new(rx, ry + 1, (content_w - 8).max(0) as u32, (self.row_h - 2) as u32);
            if self.selected == Some(i) {
                ctx.canvas.fill_round_rect_aa(rr.x, rr.y, rr.w, rr.h, 8, design::mix(accent, sel_mix, 210));
                // Accent edge bar on the leading side.
                let ex = if rtl { rr.x + rr.w as i32 - 5 } else { rr.x + 2 };
                ctx.canvas.fill_rect(ex, rr.y + 6, 3, (rr.h as i32 - 12).max(2) as u32, accent);
            } else if self.hover == Some(i) {
                ctx.canvas.fill_round_rect_aa(rr.x, rr.y, rr.w, rr.h, 8, hover_bg);
            }
            for (ci, &(cx, cw)) in cols.iter().enumerate() {
                let Some(cell) = self.rows[i].get(ci) else { continue };
                let col = if ci == 0 { ctx.theme.fg } else { ctx.theme.muted };
                let t = super::fit_px(ctx.canvas, cell, px, cw - 8);
                let x = Self::col_x(tx0, tw0, cx, cw - 8);
                let w = ctx.canvas.measure_text_px(&t, px);
                ctx.canvas.draw_text_px(Self::cell_text_x(x, cw - 8, w), ry + ty_off, &t, col, px);
            }
        }
        ctx.canvas.restore_clip(saved);

        if self.overflow() {
            let t = self.track();
            ctx.canvas.fill_round_rect_blend(t.x, t.y, t.w, t.h, BAR_W / 2, glass(TRACK_OFF, GLASS_A));
            let th = self.thumb();
            let col = if self.dragging_bar { glass(accent, GLASS_ACCENT_A) } else { glass(0x8A93AD, GLASS_ACCENT_A) };
            ctx.canvas.fill_round_rect_blend(th.x, th.y, th.w, th.h, BAR_W / 2, col);
        }
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        self.frame = self.frame.wrapping_add(1);
        let pending = core::mem::replace(&mut self.pending, WidgetEvent::None);
        if pending != WidgetEvent::None {
            return pending;
        }
        let inside = self.bounds.contains(ev.mx, ev.my);
        if ev.pressed {
            self.focused = inside;
        }
        // Scrollbar drag / track paging.
        if self.overflow() {
            if ev.pressed && self.track().expand(3).contains(ev.mx, ev.my) {
                let th = self.thumb();
                if th.contains(ev.mx, ev.my) {
                    self.dragging_bar = true;
                    self.drag_dy = ev.my - th.y;
                } else {
                    let d = if ev.my < th.y { -self.page_rows() } else { self.page_rows() };
                    self.scroll = (self.scroll + d * self.row_h).clamp(0, self.max_scroll());
                }
                return WidgetEvent::Changed;
            }
            if self.dragging_bar {
                if ev.left_down {
                    let t = self.track();
                    let travel = (t.h as i32 - self.thumb().h as i32).max(1);
                    self.scroll = ((ev.my - self.drag_dy - t.y) * self.max_scroll() / travel).clamp(0, self.max_scroll());
                } else {
                    self.dragging_bar = false;
                }
                return WidgetEvent::Changed;
            }
            if ev.wheel != 0 && inside {
                let before = self.scroll;
                self.scroll = (self.scroll - ev.wheel * self.row_h).clamp(0, self.max_scroll());
                if before != self.scroll {
                    return WidgetEvent::Changed;
                }
            }
        }
        let h = self.row_at(ev.mx, ev.my);
        let hover_changed = h != self.hover;
        self.hover = h;
        if ev.pressed {
            if let Some(i) = h {
                let dbl = self.last_click.0 == i && self.frame.wrapping_sub(self.last_click.1) < DOUBLE_CLICK_FRAMES;
                self.last_click = (i, self.frame);
                self.selected = Some(i);
                return if dbl { WidgetEvent::Submitted } else { WidgetEvent::Selected(i) };
            }
        }
        if hover_changed { WidgetEvent::Changed } else { WidgetEvent::None }
    }
    fn on_key(&mut self, b: u8) -> bool {
        if !self.focused {
            return false;
        }
        match self.csi {
            1 => {
                self.csi = if b == b'[' { 2 } else { 0 };
                self.csi_num = 0;
                return false;
            }
            2 => {
                if b.is_ascii_digit() {
                    self.csi_num = self.csi_num * 10 + (b - b'0') as u32;
                    return false;
                }
                if b == b';' {
                    return false;
                }
                self.csi = 0;
                let pg = self.page_rows();
                match b {
                    b'A' => self.move_sel(-1),
                    b'B' => self.move_sel(1),
                    b'H' => self.move_sel(-(self.rows.len() as i32)),
                    b'F' => self.move_sel(self.rows.len() as i32),
                    b'~' => match self.csi_num {
                        5 => self.move_sel(-pg),
                        6 => self.move_sel(pg),
                        1 | 7 => self.move_sel(-(self.rows.len() as i32)),
                        4 | 8 => self.move_sel(self.rows.len() as i32),
                        _ => return false,
                    },
                    _ => return false,
                }
                return true;
            }
            _ => {}
        }
        match b {
            0x1b => {
                self.csi = 1;
                false
            }
            b'\n' | b'\r' if self.selected.is_some() => {
                self.pending = WidgetEvent::Submitted;
                true
            }
            _ => false,
        }
    }
    fn has_focus(&self) -> bool {
        self.focused
    }
    fn focusable(&self) -> bool {
        true
    }
    fn set_focus_state(&mut self, f: bool) {
        self.focused = f;
        self.csi = 0;
        if f && self.selected.is_none() && !self.rows.is_empty() {
            self.selected = Some(0);
        }
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if self.row_at(mx, my).is_some() || (self.overflow() && self.track().expand(3).contains(mx, my)) {
            CursorKind::Pointer
        } else {
            CursorKind::Default
        }
    }
}
