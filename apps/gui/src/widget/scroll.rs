//! `Scrollbar` — a vertical scrollbar with a frosted track and a draggable thumb.
//! The toolkit had no scrollbar (apps scrolled by raw offset); this gives a real,
//! reusable control matching the glass language: a recessed translucent track and a
//! lighter frosted thumb that brightens to the accent on hover/drag.

use alloc::boxed::Box;

use crate::design;

use super::*;

pub struct Scrollbar {
    pub bounds: Rect,
    /// Scroll position, 0..=100 (0 = top, 100 = bottom).
    pub value: i32,
    /// Visible fraction of the content, 1..=100 — sets the thumb's length.
    pub view_frac: u32,
    hover: bool,
    dragging: bool,
    drag_dy: i32, // pointer offset within the thumb at drag start
}

impl Scrollbar {
    pub fn new(value: i32, view_frac: u32) -> Box<Scrollbar> {
        Box::new(Scrollbar {
            bounds: Rect::new(0, 0, 0, 0),
            value: value.clamp(0, 100),
            view_frac: view_frac.clamp(8, 100),
            hover: false,
            dragging: false,
            drag_dy: 0,
        })
    }

    /// Thumb rectangle in absolute coords (length from `view_frac`, position from
    /// `value`), within the track.
    fn thumb(&self) -> Rect {
        let b = self.bounds;
        let min_h = (b.w as i32 * 2).max(24);
        let th = ((b.h as i32 * self.view_frac as i32 / 100).max(min_h)).min(b.h as i32);
        let travel = (b.h as i32 - th).max(0);
        let ty = b.y + travel * self.value / 100;
        Rect::new(b.x, ty, b.w, th as u32)
    }
}

impl Widget for Scrollbar {
    fn bounds(&self) -> Rect {
        self.bounds
    }
    fn set_bounds(&mut self, r: Rect) {
        self.bounds = r;
    }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let b = self.bounds;
        let r = (b.w / 2).max(2);
        // Recessed frosted track.
        ctx.canvas
            .fill_round_rect_blend(b.x, b.y, b.w, b.h, r, glass(TRACK_OFF, GLASS_A));
        // Thumb — lighter frosted by default, accent while hovered or dragging.
        let t = self.thumb();
        let thumb_col = if self.hover || self.dragging {
            glass(ctx.theme.accent, GLASS_ACCENT_A)
        } else {
            glass(0x8A93AD, GLASS_ACCENT_A)
        };
        let _ = design::radius::SM;
        ctx.canvas
            .fill_round_rect_blend(t.x, t.y, t.w, t.h, r, thumb_col);
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        let t = self.thumb();
        self.hover = self.bounds.contains(ev.mx, ev.my);
        if ev.pressed && self.bounds.contains(ev.mx, ev.my) {
            if t.contains(ev.mx, ev.my) {
                self.dragging = true;
                self.drag_dy = ev.my - t.y;
            } else {
                // Page to the click position (center the thumb on it).
                self.set_from(ev.my - t.h as i32 / 2);
                return WidgetEvent::Changed;
            }
        }
        if self.dragging && ev.left_down {
            self.set_from(ev.my - self.drag_dy);
            return WidgetEvent::Changed;
        }
        if ev.released {
            self.dragging = false;
        }
        WidgetEvent::None
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if self.bounds.contains(mx, my) {
            CursorKind::Pointer
        } else {
            CursorKind::Default
        }
    }
}

impl Scrollbar {
    fn set_from(&mut self, thumb_top: i32) {
        let b = self.bounds;
        let t = self.thumb();
        let travel = (b.h as i32 - t.h as i32).max(1);
        self.value = ((thumb_top - b.y) * 100 / travel).clamp(0, 100);
    }
}
