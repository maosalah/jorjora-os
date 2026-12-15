//! Basic controls: Label, Button, ImageView, and the Panel container.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::design;

use super::*;

pub struct Label {
    pub bounds: Rect,
    pub text: String,
    pub color: u32,
    pub scale: u32,
}

impl Label {
    pub fn new(text: &str) -> Box<Label> {
        Box::new(Label { bounds: Rect::new(0, 0, 0, 0), text: String::from(text), color: 0x28283C, scale: 2 })
    }
    pub fn colored(text: &str, color: u32, scale: u32) -> Box<Label> {
        Box::new(Label { bounds: Rect::new(0, 0, 0, 0), text: String::from(text), color, scale })
    }
    pub fn set_text(&mut self, t: &str) {
        self.text.clear();
        self.text.push_str(t);
    }
}

impl Widget for Label {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) { self.bounds = r; }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let px = ctx.theme.px(8 * self.scale.max(1));
        let b = self.bounds;
        // RTL: right-aligned within the bounds (when the label has a width).
        let x = if crate::i18n::is_rtl() && b.w > 0 {
            b.x + b.w as i32 - ctx.canvas.measure_text_px(&self.text, px)
        } else {
            b.x
        };
        ctx.canvas.draw_text_px(x, b.y, &self.text, self.color, px);
    }
}

// ── Button ─────────────────────────────────────────────────────────────────
pub struct Button {
    pub bounds: Rect,
    pub text: String,
    icon: Option<crate::icon::Icon>,
    pub primary: bool, // accent-filled call-to-action
    hover: bool,
    pressed: bool,
    /// Keyboard focus (Tab traversal); Enter/Space activates.
    focused: bool,
    /// Enter/Space pressed while focused: reported as `Clicked` on the next
    /// `on_event` (keys can't return a `WidgetEvent` directly).
    key_click: bool,
}

impl Button {
    pub fn new(text: &str) -> Box<Button> {
        Box::new(Button { bounds: Rect::new(0, 0, 0, 0), text: String::from(text), icon: None, primary: false, hover: false, pressed: false, focused: false, key_click: false })
    }
    /// A button with a leading vector icon.
    pub fn with_icon(text: &str, icon: crate::icon::Icon) -> Box<Button> {
        Box::new(Button { bounds: Rect::new(0, 0, 0, 0), text: String::from(text), icon: Some(icon), primary: false, hover: false, pressed: false, focused: false, key_click: false })
    }
    /// Mark as the primary (accent-filled) action.
    pub fn primary(mut self: Box<Self>) -> Box<Self> {
        self.primary = true;
        self
    }
}

impl Widget for Button {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) { self.bounds = r; }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let b = self.bounds;
        let t = ctx.theme;
        let base = if self.primary { t.accent } else { t.button };
        let bg = if self.pressed {
            design::mix(base, 0x000000, 40)
        } else if self.hover {
            design::mix(base, 0xFFFFFF, 30)
        } else {
            base
        };
        let r = design::radius::MD;
        // Frosted-glass fill: translucent so the surface behind shows through (no 1px
        // white top-highlight sheen). Primary stays vivid; corners smooth via 2× SS.
        let a = if self.primary { super::GLASS_ACCENT_A } else { super::GLASS_A };
        ctx.canvas.fill_round_rect_blend(b.x, b.y, b.w, b.h, r, super::glass(bg, a));
        if self.focused {
            super::draw_focus_ring(ctx.canvas, b, r, t.accent);
        }

        let px = t.px(8 * t.text_scale.max(1));
        let fg = if self.primary { 0xFFFFFF } else { t.fg };
        // Center the icon+label group with the TTF-accurate width (text_width was
        // a monospace estimate, which left labels visibly off-center).
        let tw = ctx.canvas.measure_text_px(&self.text, px);
        let icon_s = if self.icon.is_some() { (b.h as i32 - 14).clamp(12, 22) } else { 0 };
        let gap = if self.icon.is_some() && !self.text.is_empty() { 8 } else { 0 };
        let total = icon_s + gap + tw;
        let sx = b.x + (b.w as i32 - total) / 2;
        let cy = b.y + b.h as i32 / 2;
        // The icon leads the label: on its left in LTR, on its right in RTL.
        let rtl = crate::i18n::is_rtl();
        let (ix, tx) = if rtl { (sx + tw + gap, sx) } else { (sx, sx + icon_s + gap) };
        if let Some(ic) = self.icon {
            crate::icon::draw(ic, ctx.canvas, ix, cy - icon_s / 2, icon_s, fg);
        }
        let ty = b.y + (b.h as i32 - px as i32) / 2;
        ctx.canvas.draw_text_px(tx, ty, &self.text, fg, px);
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if self.key_click {
            self.key_click = false;
            return WidgetEvent::Clicked;
        }
        let inside = self.bounds.contains(ev.mx, ev.my);
        self.hover = inside;
        if ev.pressed {
            // Pointer interaction anywhere ends keyboard focus.
            self.focused = false;
        }
        if ev.pressed && inside {
            self.pressed = true;
        }
        if ev.released {
            let was = self.pressed;
            self.pressed = false;
            if was && inside {
                return WidgetEvent::Clicked;
            }
        }
        WidgetEvent::None
    }
    fn on_key(&mut self, b: u8) -> bool {
        if self.focused && (b == b'\n' || b == b'\r' || b == b' ') {
            self.key_click = true;
            return true;
        }
        false
    }
    fn has_focus(&self) -> bool { self.focused }
    fn focusable(&self) -> bool { true }
    fn set_focus_state(&mut self, f: bool) { self.focused = f; }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if self.bounds.contains(mx, my) {
            CursorKind::Pointer
        } else {
            CursorKind::Default
        }
    }
}

// ── Image ──────────────────────────────────────────────────────────────────
pub struct ImageView {
    pub bounds: Rect,
    pub img_w: u32,
    pub img_h: u32,
    pub scale: u32,
    pub px: Vec<u32>, // 0xAARRGGBB
}

impl ImageView {
    pub fn new(img: crate::image::Image) -> Box<ImageView> {
        Self::scaled(img, 1)
    }
    pub fn scaled(img: crate::image::Image, scale: u32) -> Box<ImageView> {
        let s = scale.max(1);
        Box::new(ImageView {
            bounds: Rect::new(0, 0, img.w * s, img.h * s),
            img_w: img.w,
            img_h: img.h,
            scale: s,
            px: img.px,
        })
    }
}

impl Widget for ImageView {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) {
        // keep our intrinsic (scaled) size; only adopt the offered origin
        self.bounds = Rect::new(r.x, r.y, self.img_w * self.scale, self.img_h * self.scale);
    }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        ctx.canvas.blit_image_scaled(self.bounds.x, self.bounds.y, self.img_w, self.img_h, &self.px, self.scale);
    }
}

// ── Panel (container) ────────────────────────────────────────────────────────
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Vertical,
    Horizontal,
    Absolute,
}

pub struct Panel {
    pub bounds: Rect,
    pub bg: Option<u32>,
    pub layout: Layout,
    pub pad: i32,
    pub gap: i32,
    pub children: Vec<Box<dyn Widget>>,
    /// `Layout::Absolute`: each child's ORIGINAL bounds, relative to the panel's
    /// padded origin, captured the first time the child is laid out. Layout
    /// always offsets from these — never from the child's current (already
    /// offset) bounds, which made children drift further on every
    /// `set_bounds` (the window re-renders call it each frame).
    rel: Vec<Rect>,
    /// Flex weight per child (0 = fixed: laid out at its preferred size).
    /// Children with a weight share the space left over along the main axis
    /// in proportion to it, never shrinking below their `min_size`.
    weights: Vec<u16>,
    /// `Layout::Horizontal` / `Absolute`: lay children out mirrored
    /// (right-to-left) in RTL locales. On by default; `.ltr()` opts out for
    /// content whose order is not a reading order (media controls, swatches).
    pub mirror_rtl: bool,
    /// The direction the children were last laid out for (re-laid out at
    /// draw time after a live locale switch).
    laid_rtl: bool,
    /// Tab-traversal parser state: 0 ground, 1 saw ESC, 2 saw `ESC [`.
    key_esc: u8,
}

/// An invisible flexible gap: `panel.add_flex(Spacer::new(), 1)` pushes the
/// following children to the far end of a row/column.
pub struct Spacer {
    pub bounds: Rect,
}
impl Spacer {
    pub fn new() -> Box<Spacer> {
        Box::new(Spacer { bounds: Rect::new(0, 0, 0, 0) })
    }
    /// A fixed-size gap.
    pub fn fixed(w: u32, h: u32) -> Box<Spacer> {
        Box::new(Spacer { bounds: Rect::new(0, 0, w, h) })
    }
}
impl Widget for Spacer {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) { self.bounds = r; }
    fn draw(&mut self, _ctx: &mut DrawCtx) {}
}

impl Panel {
    pub fn new(layout: Layout) -> Box<Panel> {
        Box::new(Panel {
            bounds: Rect::new(0, 0, 0, 0),
            bg: None,
            layout,
            pad: 10,
            gap: 8,
            children: Vec::new(),
            rel: Vec::new(),
            weights: Vec::new(),
            mirror_rtl: true,
            laid_rtl: false,
            key_esc: 0,
        })
    }
    pub fn add(mut self: Box<Self>, child: Box<dyn Widget>) -> Box<Self> {
        self.children.push(child);
        self.weights.push(0);
        self
    }
    /// Add a child that stretches along the main axis (Vertical: height,
    /// Horizontal: width) with flex `weight` (> 0).
    pub fn add_flex(mut self: Box<Self>, child: Box<dyn Widget>, weight: u16) -> Box<Self> {
        self.children.push(child);
        self.weights.push(weight.max(1));
        self
    }
    /// Builder: mirror in RTL locales (the default; kept for explicitness).
    pub fn mirrored(mut self: Box<Self>) -> Box<Self> {
        self.mirror_rtl = true;
        self
    }
    /// Builder: keep the left-to-right child order in RTL locales.
    pub fn ltr(mut self: Box<Self>) -> Box<Self> {
        self.mirror_rtl = false;
        self
    }
    /// Keep `weights` parallel to `children` (callers may push to the public
    /// `children` directly or clear it).
    fn sync_weights(&mut self) {
        self.weights.resize(self.children.len(), 0);
    }
    /// Change child `i`'s flex weight (0 = fixed).
    pub fn set_flex(&mut self, i: usize, weight: u16) {
        self.sync_weights();
        if let Some(w) = self.weights.get_mut(i) {
            *w = weight;
        }
    }
    /// Distribute `avail` px along the main axis: fixed children get their
    /// preferred size (at least `floor`), flex children share the remainder
    /// by weight but never drop below their minimum. Returns one size each.
    fn main_sizes(&self, avail: i32, vertical: bool, floor: u32) -> Vec<u32> {
        let n = self.children.len();
        let gaps = self.gap * (n as i32 - 1).max(0);
        let main = |p: (u32, u32)| if vertical { p.1 } else { p.0 };
        let mut sizes: Vec<u32> = Vec::with_capacity(n);
        let mut fixed = 0i32;
        let mut wsum = 0u32;
        for i in 0..n {
            if self.weights[i] == 0 {
                // Fixed children are never squeezed: they keep their preferred
                // size (so their bounds stay their preference across layouts).
                let s = main(self.children[i].pref_size()).max(main(self.children[i].min_size())).max(floor);
                fixed += s as i32;
                sizes.push(s);
            } else {
                wsum += self.weights[i] as u32;
                sizes.push(0);
            }
        }
        if wsum == 0 {
            return sizes;
        }
        // Flex pass: share what is left; a child whose share is under its
        // minimum is pinned at the minimum and the rest re-shared.
        let mut pinned = alloc::vec![false; n];
        loop {
            let mut left = (avail - gaps - fixed).max(0);
            let mut wleft = 0u32;
            for i in 0..n {
                if self.weights[i] > 0 {
                    if pinned[i] {
                        left -= sizes[i] as i32;
                    } else {
                        wleft += self.weights[i] as u32;
                    }
                }
            }
            if wleft == 0 {
                break;
            }
            let left = left.max(0) as u32;
            let mut repin = false;
            let mut given = 0u32;
            let mut last = None;
            for i in 0..n {
                if self.weights[i] == 0 || pinned[i] {
                    continue;
                }
                let share = left * self.weights[i] as u32 / wleft;
                let min = main(self.children[i].min_size());
                if share < min {
                    sizes[i] = min;
                    pinned[i] = true;
                    repin = true;
                } else {
                    sizes[i] = share;
                    given += share;
                    last = Some(i);
                }
            }
            if !repin {
                // Rounding remainder goes to the last flexible child.
                if let Some(i) = last {
                    sizes[i] += left.saturating_sub(given);
                }
                break;
            }
        }
        sizes
    }

    /// Index of the child currently holding keyboard focus.
    fn focused_child(&self) -> Option<usize> {
        self.children.iter().position(|c| c.has_focus())
    }

    /// Move keyboard focus to the next (`dir = 1`) or previous (`dir = -1`)
    /// focusable child, wrapping around. Nested panels are entered: a child
    /// panel first gets a chance to advance focus among its own children.
    /// Returns true if focus moved.
    pub fn focus_step(&mut self, dir: i32) -> bool {
        let n = self.children.len();
        if n == 0 {
            return false;
        }
        let cur = self.focused_child();
        if let Some(i) = cur {
            // Let a focused container cycle within itself first.
            if self.children[i].focus_traverse(dir) {
                return true;
            }
            self.children[i].set_focus_state(false);
        }
        let start = match cur {
            Some(i) => i as i32,
            None => if dir > 0 { -1 } else { n as i32 },
        };
        let mut k = start;
        for _ in 0..n {
            k += dir;
            if k < 0 || k >= n as i32 {
                // Wrapped past an end: stop here so an enclosing container
                // can move on (top level wraps on the next Tab).
                if cur.is_some() {
                    return false;
                }
                k = (k + n as i32) % n as i32;
            }
            let c = &mut self.children[k as usize];
            if c.focusable() {
                c.set_focus_state(true);
                // Containers entered from outside focus their first/last child.
                if !c.has_focus() && !c.focus_traverse(dir) {
                    continue;
                }
                return true;
            }
        }
        false
    }
    /// Position children within the panel bounds per the layout policy.
    fn relayout(&mut self) {
        let inner = self.bounds.inset(self.pad, self.pad);
        self.sync_weights();
        self.laid_rtl = crate::i18n::is_rtl();
        let rtl = self.mirror_rtl && self.laid_rtl;
        match self.layout {
            Layout::Vertical => {
                let sizes = self.main_sizes(inner.h as i32, true, 8 * 2);
                let mut y = inner.y;
                for (c, h) in self.children.iter_mut().zip(sizes) {
                    c.set_bounds(Rect::new(inner.x, y, inner.w, h));
                    y += h as i32 + self.gap;
                }
            }
            Layout::Horizontal => {
                let sizes = self.main_sizes(inner.w as i32, false, 40);
                let mut x = if rtl { inner.x + inner.w as i32 } else { inner.x };
                for (c, w) in self.children.iter_mut().zip(sizes) {
                    if rtl {
                        x -= w as i32;
                        c.set_bounds(Rect::new(x, inner.y, w, inner.h));
                        x -= self.gap;
                    } else {
                        c.set_bounds(Rect::new(x, inner.y, w, inner.h));
                        x += w as i32 + self.gap;
                    }
                }
            }
            Layout::Absolute => {
                // Children keep their own bounds, offset into the panel origin.
                // Offsets come from the captured originals (see `rel`), so
                // repeated layouts are idempotent instead of accumulating.
                while self.rel.len() < self.children.len() {
                    let b = self.children[self.rel.len()].bounds();
                    self.rel.push(b);
                }
                for (c, b) in self.children.iter_mut().zip(self.rel.iter()) {
                    let x = if rtl { inner.x + inner.w as i32 - b.x - b.w as i32 } else { inner.x + b.x };
                    c.set_bounds(Rect::new(x, inner.y + b.y, b.w, b.h));
                }
            }
        }
    }
}

impl Widget for Panel {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) {
        self.bounds = r;
        self.relayout();
    }
    fn min_size(&self) -> (u32, u32) {
        let n = self.children.len();
        let pad2 = (2 * self.pad).max(0) as u32;
        let gaps = (self.gap * (n as i32 - 1).max(0)).max(0) as u32;
        let pref = |i: usize| self.children[i].pref_size();
        let flex = |i: usize| self.weights.get(i).copied().unwrap_or(0) > 0;
        match self.layout {
            Layout::Vertical => {
                let mut w = 0;
                let mut h = 0;
                for i in 0..n {
                    let m = self.children[i].min_size();
                    w = w.max(m.0);
                    h += if flex(i) { m.1 } else { pref(i).1.max(m.1).max(16) };
                }
                (w + pad2, h + gaps + pad2)
            }
            Layout::Horizontal => {
                let mut w = 0;
                let mut h = 0;
                for i in 0..n {
                    let m = self.children[i].min_size();
                    h = h.max(m.1);
                    w += if flex(i) { m.0 } else { pref(i).0.max(m.0).max(40) };
                }
                (w + gaps + pad2, h + pad2)
            }
            Layout::Absolute => self.pref_size(),
        }
    }
    fn pref_size(&self) -> (u32, u32) {
        let n = self.children.len();
        let pad2 = (2 * self.pad).max(0) as u32;
        let gaps = (self.gap * (n as i32 - 1).max(0)).max(0) as u32;
        let pref = |i: usize| self.children[i].pref_size();
        match self.layout {
            Layout::Vertical => {
                let (mut w, mut h) = (0, 0);
                for i in 0..n {
                    let p = pref(i);
                    w = w.max(p.0);
                    h += p.1.max(16);
                }
                if n == 0 { (self.bounds.w, self.bounds.h) } else { (w + pad2, h + gaps + pad2) }
            }
            Layout::Horizontal => {
                let (mut w, mut h) = (0, 0);
                for i in 0..n {
                    let p = pref(i);
                    h = h.max(p.1);
                    w += p.0.max(40);
                }
                if n == 0 { (self.bounds.w, self.bounds.h) } else { (w + gaps + pad2, h + pad2) }
            }
            Layout::Absolute => {
                let (mut w, mut h) = (0i32, 0i32);
                for (i, c) in self.children.iter().enumerate() {
                    let b = self.rel.get(i).copied().unwrap_or_else(|| c.bounds());
                    w = w.max(b.x + b.w as i32);
                    h = h.max(b.y + b.h as i32);
                }
                ((w.max(0) as u32) + pad2, (h.max(0) as u32) + pad2)
            }
        }
    }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        if self.layout != Layout::Vertical && self.mirror_rtl && self.laid_rtl != crate::i18n::is_rtl() {
            self.relayout();
        }
        if let Some(bg) = self.bg {
            ctx.canvas.fill_rect(self.bounds.x, self.bounds.y, self.bounds.w, self.bounds.h, bg);
        }
        for c in self.children.iter_mut() {
            c.draw(ctx);
        }
        // Popups (open dropdown lists, picker calendars) paint above all siblings.
        for c in self.children.iter_mut() {
            if c.overlay_active() {
                c.draw_overlay(ctx);
            }
        }
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        // An open popup captures all pointer input for the frame.
        if let Some(oi) = self.children.iter().position(|c| c.overlay_active()) {
            return self.children[oi].on_event(ev);
        }
        // Otherwise deliver to every child top-down (so focus/hover update across
        // all of them), keeping the first meaningful event.
        let mut result = WidgetEvent::None;
        for c in self.children.iter_mut().rev() {
            let e = c.on_event(ev);
            if result == WidgetEvent::None && e != WidgetEvent::None {
                result = e;
            }
        }
        result
    }
    fn on_key(&mut self, b: u8) -> bool {
        // Tab / Shift+Tab (`ESC [ Z`) move focus between focusable children.
        // The escape state is tracked here as well as in the focused child,
        // since keys arrive one byte per call.
        let back_tab = self.key_esc == 2 && b == b'Z';
        self.key_esc = match (self.key_esc, b) {
            (_, 0x1b) => 1,
            (1, b'[') => 2,
            (2, b'0'..=b'9') | (2, b';') => 2,
            _ => 0,
        };
        if b == b'\t' || back_tab {
            if self.focus_step(if back_tab { -1 } else { 1 }) {
                return true;
            }
            // Wrapped: restart from the other end (top-level behaviour).
            if let Some(i) = self.focused_child() {
                self.children[i].set_focus_state(false);
            }
            return self.focus_step(if back_tab { -1 } else { 1 }) || back_tab;
        }
        // Route only to the focused child (a text field being edited).
        for c in self.children.iter_mut() {
            if c.has_focus() && c.on_key(b) {
                return true;
            }
        }
        false
    }
    fn tick(&mut self) -> bool {
        let mut dirty = false;
        for c in self.children.iter_mut() {
            if c.tick() {
                dirty = true;
            }
        }
        dirty
    }
    fn has_focus(&self) -> bool {
        self.children.iter().any(|c| c.has_focus())
    }
    fn focusable(&self) -> bool {
        self.children.iter().any(|c| c.focusable())
    }
    fn set_focus_state(&mut self, f: bool) {
        if !f {
            for c in self.children.iter_mut() {
                if c.has_focus() {
                    c.set_focus_state(false);
                }
            }
        }
    }
    fn focus_traverse(&mut self, dir: i32) -> bool {
        self.focus_step(dir)
    }
    fn overlay_active(&self) -> bool {
        self.children.iter().any(|c| c.overlay_active())
    }
    fn draw_overlay(&mut self, ctx: &mut DrawCtx) {
        for c in self.children.iter_mut() {
            if c.overlay_active() {
                c.draw_overlay(ctx);
            }
        }
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        for c in self.children.iter().rev() {
            if c.bounds().contains(mx, my) {
                let k = c.cursor_hint(mx, my);
                if k != CursorKind::Default {
                    return k;
                }
            }
        }
        CursorKind::Default
    }
}

// ── Shared field styling ─────────────────────────────────────────────────────
