//! `Dialog` — a modal message / confirm / input box.
//!
//! A card (Settings card language: soft border, rounded corners, a soft drop
//! shadow) centred over its host area, which is dimmed while the dialog is
//! open. It has a title, a word-wrapped body, an optional single-line text
//! field, and right-aligned buttons; the first button is the primary
//! (accent) action. While open the dialog is the container's overlay, so it
//! captures all pointer input (window-modal). The card follows the theme:
//! white on a light theme, dark grey on a dark one (`Theme::is_dark`).
//!
//! Usage: keep a `Box<Dialog>` alongside your content, give it the host
//! rect via `set_bounds`, call `open()`, forward `on_event`/`on_key`, paint it
//! with `draw_overlay` AFTER your content (a `Panel` child gets this for free:
//! `Panel::draw` paints overlays last), and read the button index from
//! `WidgetEvent::Selected(i)`. Enter = first button, Esc = last button.
//! `draw` itself paints nothing, so a Panel never paints the dialog twice.
//!
//! External apps that render at 2x supersampling draw it through
//! [`super::with_scale`] and feed it [`EventCtx::from_ws_mouse`] events.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use super::*;

const CARD_W: i32 = 420;
const BTN_H: i32 = 34;
const PAD: i32 = 22;
const FIELD_H: i32 = 34;

pub struct Dialog {
    /// The HOST area (dimmed while open); the card is centred inside it.
    pub bounds: Rect,
    pub title: String,
    pub body: String,
    buttons: Vec<String>,
    open: bool,
    hover: Option<usize>,
    pressed: Option<usize>,
    /// Keyboard choice pending for the next `on_event`.
    pending: Option<usize>,
    /// Body lines wrapped at the last draw (layout needs a canvas to measure).
    lines: Vec<String>,
    /// Line height of the last draw (follows the text scale).
    line_h: i32,
    /// Optional single-line input (an "input dialog": New File name, …).
    input: Option<Box<TextInput>>,
    /// Shift state for the press `press_at` is feeding through `on_event`.
    press_shift: bool,
    /// Button `i` is shown as destructive (red) instead of accent.
    pub destructive: bool,
    /// Caller tag: lets one dialog serve several prompts (`open_tagged`).
    pub tag: u32,
}

impl Dialog {
    /// `buttons[0]` is the primary action (e.g. `&["Delete", "Cancel"]`).
    pub fn new(title: &str, body: &str, buttons: &[&str]) -> Box<Dialog> {
        Box::new(Dialog {
            bounds: Rect::new(0, 0, 0, 0),
            title: String::from(title),
            body: String::from(body),
            buttons: buttons.iter().map(|s| String::from(*s)).collect(),
            open: false,
            hover: None,
            pressed: None,
            pending: None,
            lines: Vec::new(),
            line_h: 22,
            input: None,
            press_shift: false,
            destructive: false,
            tag: 0,
        })
    }
    /// A one-button information box.
    pub fn message(title: &str, body: &str) -> Box<Dialog> {
        Self::new(title, body, &[crate::i18n::tr("common.ok")])
    }
    /// A dialog with a text field (prefilled with `value`, all selected).
    pub fn input(title: &str, body: &str, value: &str, buttons: &[&str]) -> Box<Dialog> {
        let mut d = Self::new(title, body, buttons);
        let mut f = TextInput::new("");
        f.set_text(value);
        d.input = Some(f);
        d
    }
    pub fn open(&mut self) {
        self.open = true;
        self.hover = None;
        self.pressed = None;
        self.pending = None;
        if let Some(f) = self.input.as_mut() {
            f.set_focus_state(true); // focus + select all
        }
    }
    /// Re-open with new text (reuse one dialog for several prompts).
    pub fn open_with(&mut self, title: &str, body: &str) {
        self.title = String::from(title);
        self.body = String::from(body);
        self.lines.clear();
        self.open();
    }
    /// Re-open with new text, buttons and a caller tag.
    pub fn open_tagged(&mut self, tag: u32, title: &str, body: &str, buttons: &[&str]) {
        self.tag = tag;
        self.buttons = buttons.iter().map(|s| String::from(*s)).collect();
        self.open_with(title, body);
    }
    /// Give the dialog a text field (or replace its value) — call before `open`.
    pub fn set_input(&mut self, value: Option<&str>) {
        self.input = value.map(|v| {
            let mut f = TextInput::new("");
            f.set_text(v);
            f
        });
    }
    /// The text field's value ("" when the dialog has no field).
    pub fn input_value(&self) -> &str {
        self.input.as_ref().map_or("", |f| f.value())
    }
    /// The text field, if the dialog has one.
    pub fn input_mut(&mut self) -> Option<&mut TextInput> {
        self.input.as_deref_mut()
    }
    pub fn close(&mut self) {
        self.open = false;
    }
    /// A left-button press at (`x`, `y`) with an explicit Shift state (hosts
    /// that know the modifiers): like feeding `on_event` a press, but a
    /// Shift+click in the text field extends its selection.
    pub fn press_at(&mut self, x: i32, y: i32, shift: bool) -> WidgetEvent {
        self.press_shift = shift;
        let mut ev = EventCtx::at(x, y);
        ev.pressed = true;
        ev.left_down = true;
        let r = self.on_event(&ev);
        self.press_shift = false;
        r
    }
    /// Handle a key event (keycode + modifiers + decoded char). While open
    /// the dialog is modal and consumes every key-down: Enter chooses the
    /// first button and Esc the last (resolve with `take_choice` or the next
    /// `on_event`); every other key goes to the text field's
    /// `TextInput::key_event` (Shift / Ctrl / Alt arrows, word deletes,
    /// clipboard, undo / redo …). Returns whether the key was consumed.
    pub fn key_event(&mut self, ev: &crate::sys::KeyEvent) -> bool {
        use crate::sys::{KEY_ENTER, KEY_ESC};
        if !self.open || !ev.down() {
            return false;
        }
        let cancel = self.buttons.len().saturating_sub(1);
        match ev.code {
            KEY_ENTER => self.pending = Some(0),
            KEY_ESC => self.pending = Some(cancel),
            _ => {
                if let Some(f) = self.input.as_mut() {
                    match f.key_event(ev) {
                        EditResult::Submit => self.pending = Some(0),
                        EditResult::Cancel => self.pending = Some(cancel),
                        _ => {}
                    }
                }
            }
        }
        true
    }
    /// Resolve a keyboard choice (Enter / Esc) right away instead of on the
    /// next `on_event` — for apps that handle keys outside a frame loop.
    /// Closes the dialog and returns the button index.
    pub fn take_choice(&mut self) -> Option<usize> {
        let i = self.pending.take()?;
        self.open = false;
        Some(i)
    }
    pub fn is_open(&self) -> bool {
        self.open
    }

    fn card(&self) -> Rect {
        let b = self.bounds;
        let w = CARD_W.min(b.w as i32 - 32).max(200);
        let nlines = self.lines.len().max(1) as i32;
        let field = if self.input.is_some() { FIELD_H + 14 } else { 0 };
        let h = PAD + self.line_h + 14 + nlines * self.line_h + field + 24 + BTN_H + PAD;
        Rect::new(b.x + (b.w as i32 - w) / 2, b.y + (b.h as i32 - h) / 2, w as u32, h as u32)
    }
    fn field_rect(&self) -> Rect {
        let c = self.card();
        let y = c.y + PAD + self.line_h + 14 + self.lines.len().max(1) as i32 * self.line_h + 6;
        Rect::new(c.x + PAD, y, (c.w as i32 - 2 * PAD).max(40) as u32, FIELD_H as u32)
    }
    fn button_rects(&self) -> Vec<Rect> {
        let c = self.card();
        let rtl = crate::i18n::is_rtl();
        let mut x = if rtl { c.x + PAD } else { c.x + c.w as i32 - PAD };
        let y = c.y + c.h as i32 - PAD - BTN_H;
        let mut out = Vec::new();
        // Primary button sits at the trailing edge (right, or left in RTL).
        for label in self.buttons.iter() {
            let w = (label.chars().count() as i32 * 9 + 36).max(84);
            if rtl {
                out.push(Rect::new(x, y, w as u32, BTN_H as u32));
                x += w + 10;
            } else {
                x -= w;
                out.push(Rect::new(x, y, w as u32, BTN_H as u32));
                x -= 10;
            }
        }
        out
    }
    fn choose(&mut self, i: usize) -> WidgetEvent {
        self.open = false;
        WidgetEvent::Selected(i)
    }
}

impl Widget for Dialog {
    fn bounds(&self) -> Rect {
        self.bounds
    }
    fn set_bounds(&mut self, r: Rect) {
        self.bounds = r;
    }
    fn draw(&mut self, _ctx: &mut DrawCtx) {}
    fn draw_overlay(&mut self, ctx: &mut DrawCtx) {
        if !self.open {
            return;
        }
        let b = self.bounds;
        let px = ctx.theme.px(16);
        self.line_h = px as i32 + 6;
        let dark = ctx.theme.is_dark();
        // Dim the host so the dialog reads as modal.
        ctx.canvas.fill_rect_alpha(b.x, b.y, b.w, b.h, 0x5A_10_14_22);
        // Wrap the body at the card's text width (needs the canvas to measure).
        let text_w = CARD_W.min(b.w as i32 - 32).max(200) - 2 * PAD;
        self.lines = if self.body.is_empty() { Vec::new() } else { wrap_text_px(ctx.canvas, &self.body, px, text_w) };
        let c = self.card();
        let (edge, card) = if dark { (0x3A3E4B, 0x262932) } else { (0xE3E5EC, 0xFFFFFF) };
        ctx.canvas.soft_shadow_round(c.x, c.y, c.w, c.h, 14, 6, 14, 60);
        ctx.canvas.fill_round_rect_aa(c.x, c.y, c.w, c.h, 14, edge);
        ctx.canvas.fill_round_rect_aa(c.x + 1, c.y + 1, c.w - 2, c.h - 2, 13, card);
        let title = fit_px(ctx.canvas, &self.title, ctx.theme.px(17), c.w as i32 - 2 * PAD);
        let tx = |canvas: &mut Canvas, t: &str, px: u32| -> i32 {
            let w = canvas.measure_text_px(t, px);
            crate::i18n::align_start(c.x, c.w as i32, w, PAD)
        };
        let ttx = tx(ctx.canvas, &title, ctx.theme.px(17));
        ctx.canvas.draw_text_px(ttx, c.y + PAD, &title, ctx.theme.fg, ctx.theme.px(17));
        let mut y = c.y + PAD + self.line_h + 14;
        for l in self.lines.iter() {
            let lx = tx(ctx.canvas, l, px);
            ctx.canvas.draw_text_px(lx, y, l, ctx.theme.muted, px);
            y += self.line_h;
        }
        if self.input.is_some() {
            let fr = self.field_rect();
            if let Some(f) = self.input.as_mut() {
                f.set_bounds(fr);
                f.draw(ctx);
            }
        }
        let accent = if self.destructive { 0xD64545 } else { ctx.theme.accent };
        let rects = self.button_rects();
        for (i, (r, label)) in rects.into_iter().zip(self.buttons.iter()).enumerate() {
            let primary = i == 0;
            let base = if primary { accent } else if dark { 0x353945 } else { 0xEEF0F5 };
            let bg = if self.pressed == Some(i) {
                crate::design::mix(base, 0x000000, 40)
            } else if self.hover == Some(i) {
                crate::design::mix(base, if primary || dark { 0xFFFFFF } else { 0x000000 }, 20)
            } else {
                base
            };
            ctx.canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, 10, bg);
            let fg = if primary { 0xFFFFFF } else { ctx.theme.fg };
            let label = fit_px(ctx.canvas, label, px, r.w as i32 - 12);
            let tw = ctx.canvas.measure_text_px(&label, px);
            ctx.canvas.draw_text_px(r.x + (r.w as i32 - tw) / 2, r.y + (r.h as i32 - px as i32) / 2, &label, fg, px);
        }
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if !self.open {
            return WidgetEvent::None;
        }
        if let Some(i) = self.pending.take() {
            return self.choose(i);
        }
        let mut changed = false;
        if let Some(f) = self.input.as_mut() {
            let was = f.has_focus();
            if ev.pressed {
                f.press_at(ev.mx, ev.my, self.press_shift);
            } else {
                f.on_event(ev);
            }
            if ev.pressed || ev.left_down || was != f.has_focus() {
                changed = true;
            }
        }
        let rects = self.button_rects();
        let h = rects.iter().position(|r| r.contains(ev.mx, ev.my));
        changed |= h != self.hover;
        self.hover = h;
        if ev.pressed {
            self.pressed = h;
            changed = true;
        }
        if ev.released {
            let p = self.pressed.take();
            if p.is_some() && p == h {
                return self.choose(p.unwrap_or(0));
            }
            changed = true;
        }
        if changed { WidgetEvent::Changed } else { WidgetEvent::None }
    }
    fn on_key(&mut self, b: u8) -> bool {
        if !self.open {
            return false;
        }
        match b {
            b'\n' | b'\r' => {
                self.pending = Some(0);
                true
            }
            0x1b => {
                // A lone ESC cancels; an escape *sequence* (arrow keys) goes
                // to the text field. Without a field, ESC cancels right away.
                if let Some(f) = self.input.as_mut() {
                    f.on_key(b);
                    self.pending = Some(self.buttons.len().saturating_sub(1));
                } else {
                    self.pending = Some(self.buttons.len().saturating_sub(1));
                }
                true
            }
            _ => {
                if let Some(f) = self.input.as_mut() {
                    // `ESC [` continues a sequence: not a cancel after all.
                    if b == b'[' && self.pending.is_some() {
                        self.pending = None;
                    }
                    f.on_key(b);
                }
                true // modal: swallow every other key
            }
        }
    }
    fn has_focus(&self) -> bool {
        self.open
    }
    fn overlay_active(&self) -> bool {
        self.open
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if !self.open {
            return CursorKind::Default;
        }
        if self.input.is_some() && self.field_rect().contains(mx, my) {
            return CursorKind::Text;
        }
        if self.button_rects().iter().any(|r| r.contains(mx, my)) {
            CursorKind::Pointer
        } else {
            CursorKind::Default
        }
    }
}
