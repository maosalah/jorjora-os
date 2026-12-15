//! Form input controls: TextInput, Checkbox, RadioGroup, Switch, Slider.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::design;

use super::*;

/// A single-line text field: the toolkit chrome (frosted well, focus ring,
/// placeholder, password masking) around the shared [`LineEdit`] editor, so it
/// gets the full editing model — caret movement (arrows, Home/End, Ctrl/Alt
/// word jumps), selection (Shift+keys, mouse drag, double-click word,
/// triple-click all, Ctrl+A), insert/delete at the caret, the clipboard,
/// undo/redo, horizontal scrolling and bidi/RTL carets.
pub struct TextInput {
    pub bounds: Rect,
    /// The editor (text, caret, selection, scroll). Hosts may drive it
    /// directly (e.g. feed a `KeyEvent` via [`TextInput::key_event`]).
    pub ed: LineEdit,
    placeholder: String,
    focused: bool,
    /// When set, the value is rendered masked (password field) and never
    /// copied to the clipboard.
    pub mask: bool,
}

impl TextInput {
    pub fn new(placeholder: &str) -> Box<TextInput> {
        Box::new(TextInput { bounds: Rect::new(0, 0, 0, 0), ed: LineEdit::new(), placeholder: String::from(placeholder), focused: false, mask: false })
    }
    pub fn value(&self) -> &str {
        &self.ed.text
    }
    /// Replace the value (e.g. prefilling a form field): caret to the end,
    /// selection and undo history cleared.
    pub fn set_text(&mut self, s: &str) {
        self.ed.set_text(s);
    }
    /// Programmatically focus/unfocus (the greeter drives focus without a
    /// click): the caret goes to the end, any selection is dropped.
    pub fn set_focus(&mut self, f: bool) {
        self.focused = f;
        self.ed.reset_input();
        let n = self.ed.char_count();
        self.ed.set_caret(n, false);
    }
    /// Clear the field (e.g. after a failed login).
    pub fn clear(&mut self) {
        self.ed.clear();
    }
    /// Set the placeholder shown while the field is empty and unfocused.
    pub fn set_placeholder(&mut self, p: &str) {
        self.placeholder = String::from(p);
    }
    /// The selection as an ordered char range, if any.
    pub fn selection(&self) -> Option<(usize, usize)> {
        self.ed.selection()
    }
    /// Caret position (char index).
    pub fn caret(&self) -> usize {
        self.ed.caret
    }
    /// Select the whole value.
    pub fn select_all(&mut self) {
        self.ed.select_all();
    }
    /// A key event (keycode + modifiers + char — the KEYEV path). Returns what
    /// the editor did; ignored while unfocused.
    pub fn key_event(&mut self, ev: &crate::sys::KeyEvent) -> EditResult {
        if !self.focused {
            return EditResult::Ignored;
        }
        self.ed.mask = self.mask;
        self.ed.key_event(ev)
    }
    /// Pointer press with an explicit Shift state (hosts that know the
    /// modifiers). Focuses the field when inside; returns whether it was.
    pub fn press_at(&mut self, x: i32, y: i32, shift: bool) -> bool {
        self.focused = self.bounds.contains(x, y);
        if self.focused {
            let now = crate::sys::vdso_uptime_ms();
            if now >= 0 {
                self.ed.press(x, y, shift, now);
            } else {
                self.ed.press_n(x, y, shift, 1);
            }
        } else {
            self.ed.reset_input();
            self.ed.anchor = None;
        }
        self.focused
    }
    /// A mouse drag-selection is in progress.
    pub fn is_dragging(&self) -> bool {
        self.ed.is_dragging()
    }
    /// The editor's text rect inside the field box.
    fn text_rect(&self) -> Rect {
        let b = self.bounds;
        Rect::new(b.x + 8, b.y, b.w.saturating_sub(16), b.h)
    }
}

impl Widget for TextInput {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) { self.bounds = r; }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let b = self.bounds;
        // Frosted-glass field: one translucent fill (surface bleeds through), no hard
        // border line. An edited field shows an AA accent ring as the focus cue.
        ctx.canvas.fill_round_rect_blend(b.x, b.y, b.w, b.h, design::radius::MD, glass(FIELD_BG, GLASS_A));
        let ring = if self.focused { ctx.theme.accent } else { FIELD_BORDER };
        ctx.canvas.stroke_round_rect_aa(b.x, b.y, b.w, b.h, design::radius::MD, ring);
        let px = ctx.theme.px(16);
        self.ed.mask = self.mask;
        // The placeholder shows only while the field is empty and unfocused.
        self.ed.placeholder = if self.focused { String::new() } else { self.placeholder.clone() };
        let colors = EditColors::from_theme(ctx.theme);
        let r = self.text_rect();
        // Only a focused field shows its selection band.
        let anchor = self.ed.anchor;
        if !self.focused {
            self.ed.anchor = None;
        }
        self.ed.draw(ctx.canvas, r, px, &colors, self.focused);
        self.ed.anchor = anchor;
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        // `Changed` = the field needs a repaint (focus, caret or selection
        // moved) — the value itself is read with `value()`.
        let changed = if ev.pressed {
            // Click: place the caret (double-click selects the word, triple
            // the whole value) and arm a selection drag.
            let was = self.focused;
            self.press_at(ev.mx, ev.my, false) || was
        } else if ev.left_down && self.ed.is_dragging() {
            self.ed.drag(ev.mx, ev.my)
        } else if ev.released && self.ed.is_dragging() {
            self.ed.release();
            true
        } else {
            false
        };
        if changed { WidgetEvent::Changed } else { WidgetEvent::None }
    }
    fn on_key(&mut self, b: u8) -> bool {
        if !self.focused {
            return false;
        }
        self.ed.mask = self.mask;
        if b == 0x03 && !self.mask && !self.ed.has_selection() && !self.ed.pending_input() {
            // Ctrl+C with nothing selected copies the whole value.
            if !self.ed.text.is_empty() {
                super::clip_write_text(&self.ed.text);
            }
            return false;
        }
        let r = self.ed.key_byte(b);
        if self.ed.pending_input() {
            // Mid escape sequence / multi-byte char: nothing to show yet.
            return false;
        }
        match r {
            EditResult::Ignored | EditResult::Cancel => false,
            // Enter is consumed (the container's form reports Submit).
            EditResult::Handled | EditResult::Changed | EditResult::Submit => b != 0x03,
        }
    }
    fn has_focus(&self) -> bool {
        self.focused
    }
    fn focusable(&self) -> bool {
        true
    }
    fn set_focus_state(&mut self, f: bool) {
        self.set_focus(f);
        if f {
            self.ed.select_all();
        }
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if self.bounds.contains(mx, my) {
            CursorKind::Text
        } else {
            CursorKind::Default
        }
    }
}

// ── Checkbox ─────────────────────────────────────────────────────────────────
pub struct Checkbox {
    pub bounds: Rect,
    label: String,
    pub checked: bool,
    focused: bool,
    key_toggle: bool,
}

impl Checkbox {
    pub fn new(label: &str, checked: bool) -> Box<Checkbox> {
        Box::new(Checkbox { bounds: Rect::new(0, 0, 0, 0), label: String::from(label), checked, focused: false, key_toggle: false })
    }
}

impl Widget for Checkbox {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) { self.bounds = r; }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let b = self.bounds;
        let s = 20;
        let by = b.y + (b.h as i32 - s) / 2;
        // The box leads the label: left in LTR, right in RTL.
        let bx = crate::i18n::mirror_x(b.x, s, b.x, b.w as i32);
        if self.checked {
            ctx.canvas.fill_round_rect_blend(bx, by, s as u32, s as u32, design::radius::SM, glass(ctx.theme.accent, GLASS_ACCENT_A));
            draw_check(ctx.canvas, bx, by, s, 0xFFFFFF);
        } else {
            // Frosted box with a soft edge ring so it reads clearly as a checkbox
            // (subtle, not the old harsh white line).
            ctx.canvas.fill_round_rect_blend(bx, by, s as u32, s as u32, design::radius::SM, glass(FIELD_BG, GLASS_A));
            ctx.canvas.stroke_round_rect_aa(bx, by, s as u32, s as u32, design::radius::SM, ctx.theme.border);
        }
        let px = ctx.theme.px(16);
        let tw = ctx.canvas.measure_text_px(&self.label, px);
        let tx = crate::i18n::align_start(b.x, b.w as i32, tw, s + 10);
        ctx.canvas.draw_text_px(tx, b.y + (b.h as i32 - px as i32) / 2, &self.label, ctx.theme.fg, px);
        if self.focused {
            draw_focus_ring(ctx.canvas, Rect::new(bx, by, s as u32, s as u32), design::radius::SM, ctx.theme.accent);
        }
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if self.key_toggle {
            self.key_toggle = false;
            return WidgetEvent::Toggled(self.checked);
        }
        if ev.pressed {
            self.focused = false;
        }
        if ev.pressed && self.bounds.contains(ev.mx, ev.my) {
            self.checked = !self.checked;
            return WidgetEvent::Toggled(self.checked);
        }
        WidgetEvent::None
    }
    fn on_key(&mut self, b: u8) -> bool {
        if self.focused && (b == b' ' || b == b'\n' || b == b'\r') {
            self.checked = !self.checked;
            self.key_toggle = true;
            return true;
        }
        false
    }
    fn has_focus(&self) -> bool { self.focused }
    fn focusable(&self) -> bool { true }
    fn set_focus_state(&mut self, f: bool) { self.focused = f; }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if self.bounds.contains(mx, my) { CursorKind::Pointer } else { CursorKind::Default }
    }
}

// ── RadioGroup ───────────────────────────────────────────────────────────────
pub struct RadioGroup {
    pub bounds: Rect,
    options: Vec<String>,
    pub selected: usize,
    row_h: i32,
}

impl RadioGroup {
    pub fn new(options: &[&str], selected: usize) -> Box<RadioGroup> {
        Box::new(RadioGroup {
            bounds: Rect::new(0, 0, 0, 0),
            options: options.iter().map(|s| String::from(*s)).collect(),
            selected,
            row_h: 28,
        })
    }
}

impl Widget for RadioGroup {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) {
        self.bounds = Rect::new(r.x, r.y, r.w, (self.options.len() as i32 * self.row_h).max(1) as u32);
    }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        for (i, opt) in self.options.iter().enumerate() {
            let cy = self.bounds.y + i as i32 * self.row_h + self.row_h / 2;
            // The dot leads its label: left in LTR, right in RTL.
            let rtl = crate::i18n::is_rtl();
            let cx = if rtl { self.bounds.x + self.bounds.w as i32 - 10 } else { self.bounds.x + 10 };
            // Softer ring (no harsh white outline); accent when selected.
            let col = if i == self.selected { ctx.theme.accent } else { TRACK_OFF };
            ctx.canvas.fill_circle_aa(cx, cy, 9, col);
            ctx.canvas.fill_circle_aa(cx, cy, 7, FIELD_BG);
            if i == self.selected {
                ctx.canvas.fill_circle_aa(cx, cy, 4, ctx.theme.accent);
            }
            let px = ctx.theme.px(16);
            let tx = if rtl { cx - 18 - ctx.canvas.measure_text_px(opt, px) } else { cx + 18 };
            ctx.canvas.draw_text_px(tx, cy - px as i32 / 2, opt, ctx.theme.fg, px);
        }
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if ev.pressed && self.bounds.contains(ev.mx, ev.my) {
            let i = ((ev.my - self.bounds.y) / self.row_h).clamp(0, self.options.len() as i32 - 1) as usize;
            self.selected = i;
            return WidgetEvent::Selected(i);
        }
        WidgetEvent::None
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if self.bounds.contains(mx, my) { CursorKind::Pointer } else { CursorKind::Default }
    }
}

// ── Switch ───────────────────────────────────────────────────────────────────
pub struct Switch {
    pub bounds: Rect,
    label: String,
    pub on: bool,
    focused: bool,
    key_toggle: bool,
}

impl Switch {
    pub fn new(label: &str, on: bool) -> Box<Switch> {
        Box::new(Switch { bounds: Rect::new(0, 0, 0, 0), label: String::from(label), on, focused: false, key_toggle: false })
    }
}

impl Widget for Switch {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) { self.bounds = r; }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let b = self.bounds;
        // Label on the leading side, track on the trailing side; in RTL the
        // whole control mirrors (the "on" knob sits on the left).
        let rtl = crate::i18n::is_rtl();
        let px = ctx.theme.px(16);
        let lw = ctx.canvas.measure_text_px(&self.label, px);
        ctx.canvas.draw_text_px(crate::i18n::align_start(b.x, b.w as i32, lw, 0), b.y + (b.h as i32 - px as i32) / 2, &self.label, ctx.theme.fg, px);
        let (tw, th) = (46i32, 24i32);
        let tx = crate::i18n::mirror_x(b.x + b.w as i32 - tw, tw, b.x, b.w as i32);
        let ty = b.y + (b.h as i32 - th) / 2;
        // Frosted track (surface bleeds through); accent stays vivid when on.
        let track = if self.on { glass(ctx.theme.accent, GLASS_ACCENT_A) } else { glass(TRACK_OFF, GLASS_A) };
        ctx.canvas.fill_round_rect_blend(tx, ty, tw as u32, th as u32, 12, track);
        let knob = if self.on != rtl { tx + tw - 12 } else { tx + 12 };
        ctx.canvas.fill_circle_aa(knob, ty + th / 2, 9, 0xFFFFFF);
        if self.focused {
            draw_focus_ring(ctx.canvas, Rect::new(tx, ty, tw as u32, th as u32), 12, ctx.theme.accent);
        }
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if self.key_toggle {
            self.key_toggle = false;
            return WidgetEvent::Toggled(self.on);
        }
        if ev.pressed {
            self.focused = false;
        }
        if ev.pressed && self.bounds.contains(ev.mx, ev.my) {
            self.on = !self.on;
            return WidgetEvent::Toggled(self.on);
        }
        WidgetEvent::None
    }
    fn on_key(&mut self, b: u8) -> bool {
        if self.focused && (b == b' ' || b == b'\n' || b == b'\r') {
            self.on = !self.on;
            self.key_toggle = true;
            return true;
        }
        false
    }
    fn has_focus(&self) -> bool { self.focused }
    fn focusable(&self) -> bool { true }
    fn set_focus_state(&mut self, f: bool) { self.focused = f; }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if self.bounds.contains(mx, my) { CursorKind::Pointer } else { CursorKind::Default }
    }
}

// ── Slider ───────────────────────────────────────────────────────────────────
pub struct Slider {
    pub bounds: Rect,
    label: String,
    pub value: i32, // 0..100
    dragging: bool,
    /// Width of the label column before the track (px).
    label_w: i32,
    /// Keyboard focus (Tab traversal): Left/Right step the value (mirrored
    /// in RTL), Home/End jump to the ends.
    focused: bool,
    /// A key changed the value: reported as `Changed` on the next `on_event`.
    key_change: bool,
    csi: u8,
}

impl Slider {
    pub fn new(label: &str, value: i32) -> Box<Slider> {
        Box::new(Slider {
            bounds: Rect::new(0, 0, 0, 0),
            label: String::from(label),
            value: value.clamp(0, 100),
            dragging: false,
            label_w: 110,
            focused: false,
            key_change: false,
            csi: 0,
        })
    }
    /// Widen the label column (default 110px) so a long label never runs under
    /// the track; give sibling sliders the same width so their tracks align.
    pub fn label_width(mut self: Box<Self>, w: i32) -> Box<Self> {
        self.label_w = w.max(0);
        self
    }
    /// The track (after the label column; mirrored in RTL, where the value
    /// grows from the right).
    fn track(&self) -> Rect {
        let b = self.bounds;
        let lw = self.label_w;
        crate::i18n::mirror_rect(Rect::new(b.x + lw, b.y + (b.h as i32 - 8) / 2, b.w.saturating_sub(lw as u32 + 10), 8), b)
    }
    fn set_from(&mut self, mx: i32) {
        let t = self.track();
        let along = if crate::i18n::is_rtl() { t.x + t.w as i32 - mx } else { mx - t.x };
        self.value = (along * 100 / (t.w as i32).max(1)).clamp(0, 100);
    }
    fn step(&mut self, d: i32) {
        let v = (self.value + d).clamp(0, 100);
        if v != self.value {
            self.value = v;
            self.key_change = true;
        }
    }
}

impl Widget for Slider {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) { self.bounds = r; }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let b = self.bounds;
        let px = ctx.theme.px(16);
        let lw = ctx.canvas.measure_text_px(&self.label, px);
        ctx.canvas.draw_text_px(crate::i18n::align_start(b.x, b.w as i32, lw, 0), b.y + (b.h as i32 - px as i32) / 2, &self.label, ctx.theme.fg, px);
        let t = self.track();
        // Frosted track + vivid accent fill from the leading end.
        ctx.canvas.fill_round_rect_blend(t.x, t.y, t.w, t.h, 4, glass(TRACK_OFF, GLASS_A));
        let fw = (self.value * t.w as i32 / 100).clamp(2, t.w as i32);
        let fx = crate::i18n::mirror_x(t.x, fw, t.x, t.w as i32);
        ctx.canvas.fill_round_rect_blend(fx, t.y, fw as u32, t.h, 4, glass(ctx.theme.accent, GLASS_ACCENT_A));
        let kx = if crate::i18n::is_rtl() { fx } else { t.x + fw };
        ctx.canvas.fill_circle_aa(kx, t.y + t.h as i32 / 2, 9, 0xFFFFFF);
        if self.focused {
            draw_focus_ring(ctx.canvas, t, 4, ctx.theme.accent);
        }
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if self.key_change {
            self.key_change = false;
            return WidgetEvent::Changed;
        }
        if ev.pressed {
            self.focused = false;
        }
        let t = self.track();
        let band = Rect::new(t.x - 10, t.y - 12, t.w + 20, t.h + 24);
        if ev.pressed && band.contains(ev.mx, ev.my) {
            self.dragging = true;
            self.set_from(ev.mx);
            return WidgetEvent::Changed;
        }
        if self.dragging && ev.left_down {
            self.set_from(ev.mx);
            return WidgetEvent::Changed;
        }
        if ev.released {
            self.dragging = false;
        }
        WidgetEvent::None
    }
    fn on_key(&mut self, b: u8) -> bool {
        if !self.focused {
            return false;
        }
        match (self.csi, b) {
            (_, 0x1b) => {
                self.csi = 1;
                false
            }
            (1, b'[') => {
                self.csi = 2;
                false
            }
            (2, b'0'..=b'9') | (2, b';') => false,
            (2, k) => {
                self.csi = 0;
                // Right/Up increase in LTR; the arrows follow the visual
                // direction, so Left increases in RTL.
                let fwd = if crate::i18n::is_rtl() { b'D' } else { b'C' };
                match k {
                    b'A' => self.step(5),
                    b'B' => self.step(-5),
                    b'C' | b'D' => self.step(if k == fwd { 5 } else { -5 }),
                    b'H' => self.step(-100),
                    b'F' => self.step(100),
                    _ => return false,
                }
                true
            }
            _ => {
                self.csi = 0;
                false
            }
        }
    }
    fn has_focus(&self) -> bool { self.focused }
    fn focusable(&self) -> bool { true }
    fn set_focus_state(&mut self, f: bool) {
        self.focused = f;
        self.csi = 0;
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if self.track().expand(12).contains(mx, my) { CursorKind::Pointer } else { CursorKind::Default }
    }
}

// ── Dropdown (Select) ────────────────────────────────────────────────────────
