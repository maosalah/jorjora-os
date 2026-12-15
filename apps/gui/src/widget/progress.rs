//! `ProgressBar` — determinate (0..=100 %) or indeterminate (sliding segment)
//! progress, in the toolkit's frosted-track / accent-fill style.

use alloc::boxed::Box;

use super::*;

pub struct ProgressBar {
    pub bounds: Rect,
    /// `Some(0..=100)` = determinate; `None` = indeterminate (animated).
    pub value: Option<u8>,
    /// Animation phase for the indeterminate segment, advanced by `tick()`.
    phase: u32,
    /// Show the percentage text to the right of the track.
    pub show_label: bool,
}

impl ProgressBar {
    pub fn new(value: Option<u8>) -> Box<ProgressBar> {
        Box::new(ProgressBar { bounds: Rect::new(0, 0, 0, 0), value: value.map(|v| v.min(100)), phase: 0, show_label: false })
    }
    pub fn indeterminate() -> Box<ProgressBar> {
        Self::new(None)
    }
    pub fn set_value(&mut self, v: Option<u8>) {
        self.value = v.map(|v| v.min(100));
    }
    pub fn with_label(mut self: Box<Self>) -> Box<Self> {
        self.show_label = true;
        self
    }
    /// The track; the percentage label sits after it (to its left in RTL).
    fn track(&self) -> Rect {
        let b = self.bounds;
        let label_w = if self.show_label && self.value.is_some() { 52 } else { 0 };
        crate::i18n::mirror_rect(Rect::new(b.x, b.y + (b.h as i32 - 8) / 2, b.w.saturating_sub(label_w), 8), b)
    }
}

impl Widget for ProgressBar {
    fn bounds(&self) -> Rect {
        self.bounds
    }
    fn set_bounds(&mut self, r: Rect) {
        self.bounds = r;
    }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let t = self.track();
        let rtl = crate::i18n::is_rtl();
        let accent = glass(ctx.theme.accent, GLASS_ACCENT_A);
        ctx.canvas.fill_round_rect_blend(t.x, t.y, t.w, t.h, 4, glass(TRACK_OFF, GLASS_A));
        match self.value {
            Some(v) => {
                let fw = (t.w as i32 * v as i32 / 100).max(if v > 0 { 8 } else { 0 });
                if fw > 0 {
                    // Fills from the leading end (the right in RTL).
                    let fx = if rtl { t.x + t.w as i32 - fw } else { t.x };
                    ctx.canvas.fill_round_rect_blend(fx, t.y, fw as u32, t.h, 4, accent);
                }
                if self.show_label {
                    let label = crate::i18n::fmt().percent(v as i64);
                    let b = self.bounds;
                    let px = ctx.theme.px(16);
                    let tw = ctx.canvas.measure_text_px(&label, px);
                    let lx = if rtl { b.x } else { b.x + b.w as i32 - tw };
                    ctx.canvas.draw_text_px(lx, b.y + (b.h as i32 - px as i32) / 2, &label, ctx.theme.muted, px);
                }
            }
            None => {
                // A segment 30% of the track sliding left→right and wrapping.
                let seg = (t.w as i32 * 3 / 10).max(16);
                let span = t.w as i32 + seg;
                let pos = (self.phase as i32 * 6) % span.max(1) - seg;
                let x0 = pos.max(0);
                let x1 = (pos + seg).min(t.w as i32);
                if x1 > x0 {
                    // Slides in the reading direction (right→left in RTL).
                    let sx = if rtl { t.x + t.w as i32 - x1 } else { t.x + x0 };
                    ctx.canvas.fill_round_rect_blend(sx, t.y, (x1 - x0) as u32, t.h, 4, accent);
                }
            }
        }
    }
    fn tick(&mut self) -> bool {
        if self.value.is_none() {
            self.phase = self.phase.wrapping_add(1);
            return true;
        }
        false
    }
}
