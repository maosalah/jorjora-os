//! Grouping containers: Group (titled box) and Form (labelled field stack).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::design;

use super::*;

pub struct Group {
    pub bounds: Rect,
    title: String,
    child: Box<dyn Widget>,
}

impl Group {
    pub fn new(title: &str, child: Box<dyn Widget>) -> Box<Group> {
        Box::new(Group { bounds: Rect::new(0, 0, 0, 0), title: String::from(title), child })
    }
}

impl Widget for Group {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) {
        self.bounds = r;
        // content area inside the border + below the title.
        let inner = Rect::new(r.x + 12, r.y + 30, r.w.saturating_sub(24), r.h.saturating_sub(40));
        self.child.set_bounds(inner);
    }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let b = self.bounds;
        // Light inset group panel: soft hairline border + a faintly-tinted fill on
        // the card, with the title in the brand accent.
        ctx.canvas.fill_round_rect_aa(b.x, b.y, b.w, b.h, design::radius::MD, FIELD_BORDER);
        ctx.canvas.fill_round_rect_aa(b.x + 1, b.y + 1, b.w - 2, b.h - 2, design::radius::MD, 0xF3F5FA);
        let px = ctx.theme.px(16);
        let tw = ctx.canvas.measure_text_px(&self.title, px);
        let tx = crate::i18n::align_start(b.x, b.w as i32, tw, 14);
        ctx.canvas.draw_text_px(tx, b.y + 8, &self.title, ctx.theme.accent, px);
        self.child.draw(ctx);
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent { self.child.on_event(ev) }
    fn on_key(&mut self, b: u8) -> bool { self.child.on_key(b) }
    fn tick(&mut self) -> bool { self.child.tick() }
    fn has_focus(&self) -> bool { self.child.has_focus() }
    fn overlay_active(&self) -> bool { self.child.overlay_active() }
    fn draw_overlay(&mut self, ctx: &mut DrawCtx) { self.child.draw_overlay(ctx) }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind { self.child.cursor_hint(mx, my) }
}

// ── Form (vertical fields + submit) ──────────────────────────────────────────
pub struct Form {
    pub bounds: Rect,
    rows: Vec<Box<dyn Widget>>,
    submit: Box<Button>,
    gap: i32,
    row_h: i32,
}

impl Form {
    pub fn new(submit_label: &str) -> Box<Form> {
        Box::new(Form {
            bounds: Rect::new(0, 0, 0, 0),
            rows: Vec::new(),
            submit: { let b = Button::new(submit_label); b.primary() },
            gap: 12,
            row_h: 30,
        })
    }
    pub fn field(mut self: Box<Self>, w: Box<dyn Widget>) -> Box<Self> {
        self.rows.push(w);
        self
    }
}

impl Widget for Form {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) {
        self.bounds = r;
        let mut y = r.y;
        for w in self.rows.iter_mut() {
            let h = w.bounds().h.max(self.row_h as u32);
            w.set_bounds(Rect::new(r.x, y, r.w, h));
            y += h as i32 + self.gap;
        }
        self.submit.set_bounds(crate::i18n::mirror_rect(Rect::new(r.x, y + 4, 140, 34), r));
    }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        // Follow a live locale switch (the submit button sits on the leading side).
        let want = crate::i18n::mirror_rect(Rect::new(self.bounds.x, self.submit.bounds().y, 140, 34), self.bounds);
        if self.submit.bounds() != want {
            self.submit.set_bounds(want);
        }
        for w in self.rows.iter_mut() {
            w.draw(ctx);
        }
        self.submit.draw(ctx);
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if let Some(oi) = self.rows.iter().position(|c| c.overlay_active()) {
            return self.rows[oi].on_event(ev);
        }
        if self.submit.on_event(ev) == WidgetEvent::Clicked {
            return WidgetEvent::Submitted;
        }
        let mut result = WidgetEvent::None;
        for w in self.rows.iter_mut().rev() {
            let e = w.on_event(ev);
            if result == WidgetEvent::None && e != WidgetEvent::None {
                result = e;
            }
        }
        result
    }
    fn on_key(&mut self, b: u8) -> bool {
        for w in self.rows.iter_mut() {
            if w.has_focus() && w.on_key(b) {
                return true;
            }
        }
        false
    }
    fn has_focus(&self) -> bool { self.rows.iter().any(|c| c.has_focus()) }
    fn overlay_active(&self) -> bool { self.rows.iter().any(|c| c.overlay_active()) }
    fn draw_overlay(&mut self, ctx: &mut DrawCtx) {
        for w in self.rows.iter_mut() {
            if w.overlay_active() {
                w.draw_overlay(ctx);
            }
        }
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if self.submit.bounds().contains(mx, my) {
            return CursorKind::Pointer;
        }
        for w in self.rows.iter().rev() {
            if w.bounds().contains(mx, my) {
                let k = w.cursor_hint(mx, my);
                if k != CursorKind::Default {
                    return k;
                }
            }
        }
        CursorKind::Default
    }
}

