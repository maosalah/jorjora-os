//! `TabView` — a reusable tab container, extracted from the Settings sidebar.
//!
//! Two header styles:
//! * [`TabStyle::Sidebar`] — a vertical list of categories on the leading
//!   edge (right in RTL locales), the active one an accent pill; scrolls with
//!   the wheel when the rows overflow (the Settings look).
//! * [`TabStyle::Top`] — a horizontal strip of tabs with an accent underline
//!   under the active one.
//!
//! Each tab has a label (literal or an i18n key translated at draw time, so a
//! locale switch is live) and an optional page widget. Pages are laid out in
//! [`TabView::content_rect`]; only the active page is drawn and gets input.
//! A tab without a page is a "header-only" tab: the host draws that page
//! itself into `content_rect()` (how Settings keeps its hand-drawn pages).
//!
//! Switching tabs (click, arrow keys while the header has focus, or
//! Ctrl+PageUp/PageDown) returns `WidgetEvent::Selected(i)` from `on_event`
//! and is also reported by [`TabView::take_changed`].

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TabStyle {
    Sidebar,
    Top,
}

enum TabLabel {
    Text(String),
    Key(&'static str),
}

struct TabItem {
    label: TabLabel,
    page: Option<Box<dyn Widget>>,
}

pub struct TabView {
    pub bounds: Rect,
    pub style: TabStyle,
    tabs: Vec<TabItem>,
    selected: usize,
    hover: Option<usize>,
    /// Sidebar scroll offset (px) when the rows overflow.
    scroll: i32,
    /// Sidebar width / top-strip height (logical px).
    pub header_size: i32,
    /// Sidebar row height (grows with the text scale).
    pub row_h: i32,
    /// Base label size in px (scaled by the theme's text size).
    pub text_px: u32,
    /// Extra text scaling just for this view (Settings' "Larger text").
    pub text_bump: u32,
    /// Padding around the page content.
    pub content_pad: i32,
    focused: bool,
    key_click: Option<usize>,
    changed: Option<usize>,
    esc: u8,
    csi_num: u32,
    csi_mod: u32,
}

impl TabView {
    /// A Settings-style sidebar `width` px wide.
    pub fn sidebar(width: i32) -> Box<TabView> {
        Self::make(TabStyle::Sidebar, width)
    }
    /// A horizontal tab strip.
    pub fn top() -> Box<TabView> {
        Self::make(TabStyle::Top, 40)
    }
    fn make(style: TabStyle, header_size: i32) -> Box<TabView> {
        Box::new(TabView {
            bounds: Rect::new(0, 0, 0, 0),
            style,
            tabs: Vec::new(),
            selected: 0,
            hover: None,
            scroll: 0,
            header_size,
            row_h: 32,
            text_px: 16,
            text_bump: 0,
            content_pad: 20,
            focused: false,
            key_click: None,
            changed: None,
            esc: 0,
            csi_num: 0,
            csi_mod: 0,
        })
    }
    /// Add a tab with a literal label and a page.
    pub fn tab(mut self: Box<Self>, label: &str, page: Box<dyn Widget>) -> Box<Self> {
        self.tabs.push(TabItem { label: TabLabel::Text(String::from(label)), page: Some(page) });
        self
    }
    /// Add a tab whose label is the i18n key `key` (translated at draw time).
    pub fn tab_tr(mut self: Box<Self>, key: &'static str, page: Option<Box<dyn Widget>>) -> Box<Self> {
        self.tabs.push(TabItem { label: TabLabel::Key(key), page });
        self
    }
    /// Add a header-only tab (the host draws its content).
    pub fn header(mut self: Box<Self>, label: &str) -> Box<Self> {
        self.tabs.push(TabItem { label: TabLabel::Text(String::from(label)), page: None });
        self
    }
    /// Add a header-only tab labelled by the i18n key `key`.
    pub fn header_tr(self: Box<Self>, key: &'static str) -> Box<Self> {
        self.tab_tr(key, None)
    }

    pub fn len(&self) -> usize {
        self.tabs.len()
    }
    pub fn selected(&self) -> usize {
        self.selected
    }
    /// Switch to tab `i` (no event is reported). Returns true if it changed.
    pub fn select(&mut self, i: usize) -> bool {
        if i >= self.tabs.len() || i == self.selected {
            return false;
        }
        self.selected = i;
        self.ensure_visible();
        self.layout_page();
        true
    }
    /// The tab the user switched to since the last call, if any.
    pub fn take_changed(&mut self) -> Option<usize> {
        self.changed.take()
    }
    /// The active page widget (None for a header-only tab).
    pub fn page_mut(&mut self, i: usize) -> Option<&mut Box<dyn Widget>> {
        self.tabs.get_mut(i).and_then(|t| t.page.as_mut())
    }
    pub fn label(&self, i: usize) -> &str {
        match self.tabs.get(i).map(|t| &t.label) {
            Some(TabLabel::Text(s)) => s.as_str(),
            Some(TabLabel::Key(k)) => crate::i18n::tr(k),
            None => "",
        }
    }

    fn eff_row_h(&self) -> i32 {
        self.row_h.max(self.text_px as i32 * (100 + 30 * self.text_bump as i32) / 100 + 14)
    }
    /// The header strip (sidebar column or top bar).
    pub fn header_rect(&self) -> Rect {
        let b = self.bounds;
        match self.style {
            TabStyle::Sidebar => {
                let x = if crate::i18n::is_rtl() { b.x + b.w as i32 - self.header_size } else { b.x };
                Rect::new(x, b.y, self.header_size.max(0) as u32, b.h)
            }
            TabStyle::Top => Rect::new(b.x, b.y, b.w, self.header_size.max(0) as u32),
        }
    }
    /// Where page content goes (inside the padding).
    pub fn content_rect(&self) -> Rect {
        let b = self.bounds;
        let p = self.content_pad;
        match self.style {
            TabStyle::Sidebar => {
                let x = if crate::i18n::is_rtl() { b.x + p } else { b.x + self.header_size + p };
                Rect::new(x, b.y + p, b.w.saturating_sub((self.header_size + 2 * p).max(0) as u32), b.h.saturating_sub((2 * p).max(0) as u32))
            }
            TabStyle::Top => Rect::new(
                b.x + p,
                b.y + self.header_size + p,
                b.w.saturating_sub((2 * p).max(0) as u32),
                b.h.saturating_sub((self.header_size + 2 * p).max(0) as u32),
            ),
        }
    }
    fn max_scroll(&self) -> i32 {
        match self.style {
            TabStyle::Sidebar => (self.tabs.len() as i32 * self.eff_row_h() - self.bounds.h as i32).max(0),
            TabStyle::Top => 0,
        }
    }
    /// Geometry of tab `i`'s header cell. Top tabs need a canvas to measure,
    /// so they use an estimate (the drawn label is centred inside).
    pub fn tab_rect(&self, i: usize) -> Rect {
        let h = self.header_rect();
        match self.style {
            TabStyle::Sidebar => {
                let rh = self.eff_row_h();
                Rect::new(h.x, h.y + i as i32 * rh - self.scroll, h.w, rh as u32)
            }
            TabStyle::Top => {
                let mut x = 0;
                let mut out = Rect::new(0, 0, 0, 0);
                for k in 0..=i.min(self.tabs.len().saturating_sub(1)) {
                    let w = self.top_w(k);
                    if k == i {
                        out = Rect::new(x, h.y, w as u32, h.h);
                    }
                    x += w;
                }
                // Mirror for RTL.
                let lx = if crate::i18n::is_rtl() { h.x + h.w as i32 - out.x - out.w as i32 } else { h.x + out.x };
                Rect::new(lx, out.y, out.w, out.h)
            }
        }
    }
    fn top_w(&self, i: usize) -> i32 {
        let n = self.label(i).chars().count() as i32;
        (n * (self.text_px as i32 * 9 / 16) + 32).max(64)
    }
    fn tab_at(&self, mx: i32, my: i32) -> Option<usize> {
        if !self.header_rect().contains(mx, my) {
            return None;
        }
        (0..self.tabs.len()).find(|&i| self.tab_rect(i).contains(mx, my))
    }
    fn ensure_visible(&mut self) {
        if self.style != TabStyle::Sidebar {
            return;
        }
        let rh = self.eff_row_h();
        let top = self.selected as i32 * rh;
        if top < self.scroll {
            self.scroll = top;
        } else if top + rh > self.scroll + self.bounds.h as i32 {
            self.scroll = top + rh - self.bounds.h as i32;
        }
        self.scroll = self.scroll.clamp(0, self.max_scroll());
    }
    fn layout_page(&mut self) {
        let c = self.content_rect();
        let sel = self.selected;
        if let Some(p) = self.tabs.get_mut(sel).and_then(|t| t.page.as_mut()) {
            p.set_bounds(c);
        }
    }
    fn switch_to(&mut self, i: usize) -> WidgetEvent {
        if i < self.tabs.len() && i != self.selected {
            self.selected = i;
            self.ensure_visible();
            self.layout_page();
            self.changed = Some(i);
            return WidgetEvent::Selected(i);
        }
        WidgetEvent::None
    }
    fn page_has_focus(&self) -> bool {
        self.tabs.get(self.selected).and_then(|t| t.page.as_ref()).map_or(false, |p| p.has_focus())
    }
}

impl Widget for TabView {
    fn bounds(&self) -> Rect {
        self.bounds
    }
    fn set_bounds(&mut self, r: Rect) {
        self.bounds = r;
        self.scroll = self.scroll.clamp(0, self.max_scroll());
        self.layout_page();
    }
    fn min_size(&self) -> (u32, u32) {
        match self.style {
            TabStyle::Sidebar => ((self.header_size + 120).max(0) as u32, (self.eff_row_h() * 3) as u32),
            TabStyle::Top => (160, (self.header_size + 60).max(0) as u32),
        }
    }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let b = self.bounds;
        let t = *ctx.theme;
        ctx.canvas.fill_rect(b.x, b.y, b.w, b.h, t.panel);
        let h = self.header_rect();
        let px = t.px(self.text_px) * (100 + 30 * self.text_bump) / 100;
        let rtl = crate::i18n::is_rtl();
        match self.style {
            TabStyle::Sidebar => {
                ctx.canvas.fill_rect(h.x, h.y, h.w, h.h, t.button);
                let clip = ctx.canvas.push_clip(h.x, h.y, h.w, h.h);
                for i in 0..self.tabs.len() {
                    let r = self.tab_rect(i);
                    if r.y + r.h as i32 <= h.y || r.y >= h.y + h.h as i32 {
                        continue;
                    }
                    let active = i == self.selected;
                    if active {
                        ctx.canvas.fill_round_rect_aa(r.x + 8, r.y + 2, r.w.saturating_sub(16), r.h.saturating_sub(4), 10, t.accent);
                    } else if self.hover == Some(i) {
                        ctx.canvas.fill_round_rect_aa(r.x + 8, r.y + 2, r.w.saturating_sub(16), r.h.saturating_sub(4), 10, t.button_hover);
                    }
                    if active && self.focused {
                        draw_focus_ring(ctx.canvas, Rect::new(r.x + 8, r.y + 2, r.w.saturating_sub(16), r.h.saturating_sub(4)), 10, t.accent);
                    }
                    let col = if active { 0xFFFFFF } else { t.fg };
                    let label = String::from(self.label(i));
                    let text = fit_px(ctx.canvas, &label, px, r.w as i32 - 40);
                    let ty = r.y + (r.h as i32 - px as i32) / 2;
                    let tw = ctx.canvas.measure_text_px(&text, px);
                    let tx = if rtl { r.x + r.w as i32 - 20 - tw } else { r.x + 20 };
                    ctx.canvas.draw_text_px(tx, ty, &text, col, px);
                }
                ctx.canvas.restore_clip(clip);
                let edge = if rtl { h.x - 1 } else { h.x + h.w as i32 };
                ctx.canvas.fill_rect(edge, b.y, 1, b.h, t.border);
            }
            TabStyle::Top => {
                ctx.canvas.fill_rect(h.x, h.y + h.h as i32 - 1, h.w, 1, t.border);
                for i in 0..self.tabs.len() {
                    let r = self.tab_rect(i);
                    let active = i == self.selected;
                    if self.hover == Some(i) && !active {
                        ctx.canvas.fill_round_rect_aa(r.x + 4, r.y + 4, r.w.saturating_sub(8), r.h.saturating_sub(8), 8, t.button_hover);
                    }
                    let label = String::from(self.label(i));
                    let text = fit_px(ctx.canvas, &label, px, r.w as i32 - 12);
                    let tw = ctx.canvas.measure_text_px(&text, px);
                    let col = if active { t.accent } else { t.fg };
                    ctx.canvas.draw_text_px(r.x + (r.w as i32 - tw) / 2, r.y + (r.h as i32 - px as i32) / 2, &text, col, px);
                    if active {
                        ctx.canvas.fill_round_rect_aa(r.x + 10, r.y + r.h as i32 - 3, r.w.saturating_sub(20), 3, 1, t.accent);
                        if self.focused {
                            draw_focus_ring(ctx.canvas, r.inset(4, 4), 8, t.accent);
                        }
                    }
                }
            }
        }
        let sel = self.selected;
        if let Some(p) = self.tabs.get_mut(sel).and_then(|t| t.page.as_mut()) {
            p.draw(ctx);
        }
    }
    fn draw_overlay(&mut self, ctx: &mut DrawCtx) {
        let sel = self.selected;
        if let Some(p) = self.tabs.get_mut(sel).and_then(|t| t.page.as_mut()) {
            if p.overlay_active() {
                p.draw_overlay(ctx);
            }
        }
    }
    fn overlay_active(&self) -> bool {
        self.tabs.get(self.selected).and_then(|t| t.page.as_ref()).map_or(false, |p| p.overlay_active())
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if let Some(i) = self.key_click.take() {
            return self.switch_to(i);
        }
        let sel = self.selected;
        // An open popup on the page captures the pointer.
        if self.overlay_active() {
            return self.tabs[sel].page.as_mut().map_or(WidgetEvent::None, |p| p.on_event(ev));
        }
        let hr = self.header_rect();
        let in_header = hr.contains(ev.mx, ev.my);
        let hov = self.tab_at(ev.mx, ev.my);
        let mut changed = hov != self.hover;
        self.hover = hov;
        if ev.wheel != 0 && in_header && self.max_scroll() > 0 {
            self.scroll = (self.scroll - ev.wheel * self.eff_row_h()).clamp(0, self.max_scroll());
            return WidgetEvent::Changed;
        }
        if ev.pressed {
            if in_header {
                self.focused = false;
                if let Some(i) = hov {
                    let e = self.switch_to(i);
                    return if e == WidgetEvent::None { WidgetEvent::Changed } else { e };
                }
                return WidgetEvent::Changed;
            }
            if self.focused {
                self.focused = false;
                changed = true;
            }
        }
        let e = self.tabs.get_mut(sel).and_then(|t| t.page.as_mut()).map_or(WidgetEvent::None, |p| p.on_event(ev));
        if e == WidgetEvent::None && changed {
            return WidgetEvent::Changed;
        }
        e
    }
    fn on_key(&mut self, b: u8) -> bool {
        // Ctrl+PageUp / Ctrl+PageDown (`ESC[5;5~` / `ESC[6;5~`) switch tabs from
        // anywhere; arrows switch while the header itself has focus.
        let mut seq: Option<(u8, u32, u32)> = None;
        match (self.esc, b) {
            (_, 0x1b) => {
                self.esc = 1;
            }
            (1, b'[') => {
                self.esc = 2;
                self.csi_num = 0;
                self.csi_mod = 0;
            }
            (2, b'0'..=b'9') => self.csi_num = self.csi_num * 10 + (b - b'0') as u32,
            (2, b';') => {
                self.csi_mod = self.csi_num;
                self.csi_num = 0;
            }
            (2, _) => {
                // (final, first param, modifier)
                let (first, modp) = if self.csi_mod != 0 { (self.csi_mod, self.csi_num) } else { (self.csi_num, 0) };
                seq = Some((b, first, modp));
                self.esc = 0;
            }
            _ => self.esc = 0,
        }
        if let Some((fin, first, modp)) = seq {
            let ctrl = modp >= 5 && (modp - 1) & 4 != 0;
            let n = self.tabs.len();
            if fin == b'~' && ctrl && (first == 5 || first == 6) && n > 0 {
                let i = if first == 5 { (self.selected + n - 1) % n } else { (self.selected + 1) % n };
                self.key_click = Some(i);
                return true;
            }
            if self.focused && n > 0 {
                let rtl = crate::i18n::is_rtl();
                let (prev, next) = match self.style {
                    TabStyle::Sidebar => (b'A', b'B'),
                    TabStyle::Top => if rtl { (b'C', b'D') } else { (b'D', b'C') },
                };
                if fin == prev && self.selected > 0 {
                    self.key_click = Some(self.selected - 1);
                    return true;
                }
                if fin == next && self.selected + 1 < n {
                    self.key_click = Some(self.selected + 1);
                    return true;
                }
                if fin == b'H' {
                    self.key_click = Some(0);
                    return true;
                }
                if fin == b'F' {
                    self.key_click = Some(n - 1);
                    return true;
                }
            }
        }
        if self.focused {
            return seq.is_some() || self.esc != 0;
        }
        // Forward to the active page. A page mid-sequence still needs the
        // ESC/`[` bytes we already looked at, so forward every byte.
        let sel = self.selected;
        match self.tabs.get_mut(sel).and_then(|t| t.page.as_mut()) {
            Some(p) => p.on_key(b),
            None => false,
        }
    }
    fn tick(&mut self) -> bool {
        let sel = self.selected;
        self.tabs.get_mut(sel).and_then(|t| t.page.as_mut()).map_or(false, |p| p.tick())
    }
    fn has_focus(&self) -> bool {
        self.focused || self.page_has_focus()
    }
    fn focusable(&self) -> bool {
        !self.tabs.is_empty()
    }
    fn set_focus_state(&mut self, f: bool) {
        if f {
            self.focused = true;
        } else {
            self.focused = false;
            let sel = self.selected;
            if let Some(p) = self.tabs.get_mut(sel).and_then(|t| t.page.as_mut()) {
                if p.has_focus() {
                    p.set_focus_state(false);
                }
            }
        }
    }
    fn focus_traverse(&mut self, dir: i32) -> bool {
        let sel = self.selected;
        let page_focusable = self.tabs.get(sel).and_then(|t| t.page.as_ref()).map_or(false, |p| p.focusable());
        if self.focused {
            // Header → into the page (forward), or off the start (backward).
            if dir > 0 && page_focusable {
                self.focused = false;
                if let Some(p) = self.tabs[sel].page.as_mut() {
                    if p.focus_traverse(dir) {
                        return true;
                    }
                    p.set_focus_state(true);
                    return true;
                }
            }
            self.focused = false;
            return false;
        }
        if self.page_has_focus() {
            if let Some(p) = self.tabs[sel].page.as_mut() {
                if p.focus_traverse(dir) {
                    return true;
                }
                p.set_focus_state(false);
            }
            if dir < 0 {
                self.focused = true;
                return true;
            }
            return false;
        }
        // Entering from outside.
        if dir > 0 {
            self.focused = true;
            true
        } else if page_focusable {
            let p = self.tabs[sel].page.as_mut().unwrap();
            p.focus_traverse(dir) || {
                p.set_focus_state(true);
                true
            }
        } else {
            self.focused = true;
            true
        }
    }
    fn show_page(&mut self, page: u8) -> bool {
        self.select(page as usize)
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if self.tab_at(mx, my).is_some() {
            return CursorKind::Pointer;
        }
        self.tabs.get(self.selected).and_then(|t| t.page.as_ref()).map_or(CursorKind::Default, |p| p.cursor_hint(mx, my))
    }
}
