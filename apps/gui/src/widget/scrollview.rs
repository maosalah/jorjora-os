//! `ScrollView` — a clipping, vertically-scrolling container around one child.
//!
//! The child is laid out at its full content height, shifted up by the scroll
//! offset, and drawn through a clip rect so nothing spills outside the view. A
//! slim overlay scrollbar (the toolkit `Scrollbar` look: frosted track, accent
//! thumb on hover/drag) appears only when the content overflows. The mouse
//! wheel scrolls while the pointer is over the view; dragging the thumb or
//! clicking the track pages.

use alloc::boxed::Box;

use super::*;

/// Width of the scrollbar gutter (px).
const BAR_W: u32 = 8;
/// Pixels scrolled per wheel notch.
const WHEEL_STEP: i32 = 40;

pub struct ScrollView {
    pub bounds: Rect,
    child: Box<dyn Widget>,
    /// Logical height of the child's content (px). The child is laid out at
    /// this height; anything taller than the view scrolls.
    content_h: u32,
    /// Current scroll offset (px from the top), 0..=max_offset().
    offset: i32,
    hover_bar: bool,
    dragging: bool,
    drag_dy: i32,
    /// Direction the child was last laid out for (scrollbar side).
    laid_rtl: bool,
}

impl ScrollView {
    pub fn new(child: Box<dyn Widget>, content_h: u32) -> Box<ScrollView> {
        Box::new(ScrollView {
            bounds: Rect::new(0, 0, 0, 0),
            child,
            content_h,
            offset: 0,
            hover_bar: false,
            dragging: false,
            drag_dy: 0,
            laid_rtl: false,
        })
    }
    /// Update the content height (e.g. after the child gained rows).
    pub fn set_content_height(&mut self, h: u32) {
        self.content_h = h;
        self.offset = self.offset.clamp(0, self.max_offset());
        self.layout_child();
    }
    pub fn offset(&self) -> i32 {
        self.offset
    }
    pub fn set_offset(&mut self, off: i32) {
        self.offset = off.clamp(0, self.max_offset());
        self.layout_child();
    }
    /// Scroll the minimum amount so content rows `[y, y+h)` are visible.
    pub fn scroll_into_view(&mut self, y: i32, h: i32) {
        let vh = self.bounds.h as i32;
        if y < self.offset {
            self.set_offset(y);
        } else if y + h > self.offset + vh {
            self.set_offset(y + h - vh);
        }
    }
    pub fn child(&self) -> &dyn Widget {
        &*self.child
    }
    pub fn child_mut(&mut self) -> &mut dyn Widget {
        &mut *self.child
    }

    fn overflow(&self) -> bool {
        self.content_h > self.bounds.h
    }
    fn max_offset(&self) -> i32 {
        (self.content_h as i32 - self.bounds.h as i32).max(0)
    }
    /// Scrollbar track on the trailing edge (left in RTL).
    fn track(&self) -> Rect {
        let b = self.bounds;
        crate::i18n::mirror_rect(Rect::new(b.x + b.w as i32 - BAR_W as i32 - 2, b.y + 2, BAR_W, b.h.saturating_sub(4)), b)
    }
    fn thumb(&self) -> Rect {
        let t = self.track();
        let ch = self.content_h.max(1) as i32;
        let th = (t.h as i32 * self.bounds.h as i32 / ch).clamp(24.min(t.h as i32), t.h as i32);
        let travel = (t.h as i32 - th).max(0);
        let max = self.max_offset().max(1);
        Rect::new(t.x, t.y + travel * self.offset / max, t.w, th as u32)
    }
    fn layout_child(&mut self) {
        let b = self.bounds;
        let w = if self.overflow() { b.w.saturating_sub(BAR_W + 6) } else { b.w };
        self.laid_rtl = crate::i18n::is_rtl();
        let x = if self.laid_rtl { b.x + (b.w - w) as i32 } else { b.x };
        self.child.set_bounds(Rect::new(x, b.y - self.offset, w, self.content_h.max(b.h)));
    }
    fn set_from_thumb(&mut self, thumb_top: i32) {
        let t = self.track();
        let th = self.thumb().h as i32;
        let travel = (t.h as i32 - th).max(1);
        self.offset = ((thumb_top - t.y) * self.max_offset() / travel).clamp(0, self.max_offset());
        self.layout_child();
    }
}

impl Widget for ScrollView {
    fn bounds(&self) -> Rect {
        self.bounds
    }
    fn set_bounds(&mut self, r: Rect) {
        self.bounds = r;
        self.offset = self.offset.clamp(0, self.max_offset());
        self.layout_child();
    }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        if self.laid_rtl != crate::i18n::is_rtl() {
            self.layout_child();
        }
        let b = self.bounds;
        let saved = ctx.canvas.push_clip(b.x, b.y, b.w, b.h);
        self.child.draw(ctx);
        ctx.canvas.restore_clip(saved);
        if self.overflow() {
            let t = self.track();
            let r = BAR_W / 2;
            ctx.canvas.fill_round_rect_blend(t.x, t.y, t.w, t.h, r, glass(TRACK_OFF, GLASS_A));
            let th = self.thumb();
            let col = if self.hover_bar || self.dragging {
                glass(ctx.theme.accent, GLASS_ACCENT_A)
            } else {
                glass(0x8A93AD, GLASS_ACCENT_A)
            };
            ctx.canvas.fill_round_rect_blend(th.x, th.y, th.w, th.h, r, col);
        }
    }
    fn draw_overlay(&mut self, ctx: &mut DrawCtx) {
        self.child.draw_overlay(ctx);
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        let inside = self.bounds.contains(ev.mx, ev.my);
        // Popups inside the child own the pointer.
        if self.child.overlay_active() {
            return self.child.on_event(ev);
        }
        if self.overflow() {
            let track = self.track().expand(3);
            self.hover_bar = track.contains(ev.mx, ev.my);
            if ev.pressed && self.hover_bar {
                let th = self.thumb();
                if th.contains(ev.mx, ev.my) {
                    self.dragging = true;
                    self.drag_dy = ev.my - th.y;
                } else {
                    self.set_from_thumb(ev.my - th.h as i32 / 2);
                }
                return WidgetEvent::Changed;
            }
            if self.dragging {
                if ev.left_down {
                    self.set_from_thumb(ev.my - self.drag_dy);
                    return WidgetEvent::Changed;
                }
                self.dragging = false;
                return WidgetEvent::Changed;
            }
            if ev.wheel != 0 && inside {
                let before = self.offset;
                self.set_offset(self.offset - ev.wheel * WHEEL_STEP);
                if self.offset != before {
                    return WidgetEvent::Changed;
                }
            }
        }
        // Pointer presses outside the viewport must not hit content that is
        // scrolled out of view (it is laid out there, just clipped).
        if ev.pressed && !inside {
            let mut outside = *ev;
            outside.mx = i32::MIN / 2;
            outside.my = i32::MIN / 2;
            return self.child.on_event(&outside);
        }
        self.child.on_event(ev)
    }
    fn on_key(&mut self, b: u8) -> bool {
        self.child.on_key(b)
    }
    fn tick(&mut self) -> bool {
        self.child.tick()
    }
    fn has_focus(&self) -> bool {
        self.child.has_focus()
    }
    fn focusable(&self) -> bool {
        self.child.focusable()
    }
    fn set_focus_state(&mut self, f: bool) {
        self.child.set_focus_state(f)
    }
    fn focus_traverse(&mut self, dir: i32) -> bool {
        let moved = self.child.focus_traverse(dir);
        moved
    }
    fn overlay_active(&self) -> bool {
        self.child.overlay_active()
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if !self.bounds.contains(mx, my) {
            return CursorKind::Default;
        }
        if self.overflow() && self.track().expand(3).contains(mx, my) {
            return CursorKind::Pointer;
        }
        self.child.cursor_hint(mx, my)
    }
}
