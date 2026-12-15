//! `Tooltip` — wraps any widget and shows a small hint bubble after the
//! pointer has rested over it for a moment.
//!
//! The delay is counted in `tick()` calls (one per compositor frame) while
//! the pointer stays inside the wrapped widget; moving out or pressing a
//! button hides it. The bubble is a dark rounded pill (readable on the light
//! card) drawn as an overlay below the widget, flipped above it if it would
//! leave the host area, and clamped horizontally.

use alloc::boxed::Box;
use alloc::string::String;

use super::*;

/// Frames of hover before the tip appears (~0.5 s at 60 fps).
pub const TOOLTIP_DELAY_FRAMES: u32 = 30;

pub struct Tooltip {
    child: Box<dyn Widget>,
    pub text: String,
    hovering: bool,
    frames: u32,
    shown: bool,
    mouse: (i32, i32),
    /// Area the bubble must stay inside (defaults to a generous screen).
    pub clamp: Rect,
}

impl Tooltip {
    pub fn new(child: Box<dyn Widget>, text: &str) -> Box<Tooltip> {
        Box::new(Tooltip {
            child,
            text: String::from(text),
            hovering: false,
            frames: 0,
            shown: false,
            mouse: (0, 0),
            clamp: Rect::new(0, 0, 4096, 4096),
        })
    }
    pub fn is_shown(&self) -> bool {
        self.shown
    }
}

impl Widget for Tooltip {
    fn bounds(&self) -> Rect {
        self.child.bounds()
    }
    fn set_bounds(&mut self, r: Rect) {
        self.child.set_bounds(r)
    }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        self.child.draw(ctx);
    }
    fn draw_overlay(&mut self, ctx: &mut DrawCtx) {
        if self.child.overlay_active() {
            self.child.draw_overlay(ctx);
        }
        if !self.shown || self.text.is_empty() {
            return;
        }
        let b = self.child.bounds();
        let tw = ctx.canvas.measure_text_px(&self.text, ctx.theme.px(16));
        let (w, h) = (tw + 20, ctx.theme.px(16) as i32 + 12);
        let c = self.clamp;
        // Centred on the pointer but never starting before the widget's
        // leading edge (its right edge in RTL).
        let mut x = if crate::i18n::is_rtl() {
            (self.mouse.0 + w / 2).min((b.x + b.w as i32).max(self.mouse.0)) - w
        } else {
            (self.mouse.0 - w / 2).max(b.x.min(self.mouse.0))
        };
        x = x.clamp(c.x + 4, (c.x + c.w as i32 - w - 4).max(c.x + 4));
        let mut y = b.y + b.h as i32 + 6;
        if y + h > c.y + c.h as i32 {
            y = b.y - h - 6;
        }
        ctx.canvas.soft_shadow_round(x, y, w as u32, h as u32, 8, 3, 8, 50);
        ctx.canvas.fill_round_rect_aa(x, y, w as u32, h as u32, 8, 0x2B2D3A);
        ctx.canvas.draw_text_px(x + 10, y + (h - ctx.theme.px(16) as i32) / 2, &self.text, 0xFFFFFF, ctx.theme.px(16));
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        let inside = self.child.bounds().contains(ev.mx, ev.my);
        let was = self.shown;
        if !inside || ev.pressed || ev.right_pressed {
            self.shown = false;
            self.frames = 0;
        }
        if inside && (ev.mx, ev.my) != self.mouse && !self.shown {
            // Restart the delay whenever the pointer moves before the tip shows.
            self.frames = 0;
        }
        self.hovering = inside;
        self.mouse = (ev.mx, ev.my);
        let e = self.child.on_event(ev);
        if e == WidgetEvent::None && was != self.shown {
            return WidgetEvent::Changed;
        }
        e
    }
    fn tick(&mut self) -> bool {
        let mut dirty = self.child.tick();
        if self.hovering && !self.shown {
            self.frames += 1;
            if self.frames >= TOOLTIP_DELAY_FRAMES {
                self.shown = true;
                dirty = true;
            }
        }
        dirty
    }
    fn on_key(&mut self, b: u8) -> bool {
        self.shown = false;
        self.child.on_key(b)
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
        self.child.focus_traverse(dir)
    }
    fn overlay_active(&self) -> bool {
        // While the tip is up it is an overlay so containers paint it above
        // siblings. Containers then route the pointer here exclusively; the
        // first move off the widget hides the tip and releases that grab.
        self.shown || self.child.overlay_active()
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        self.child.cursor_hint(mx, my)
    }
}
