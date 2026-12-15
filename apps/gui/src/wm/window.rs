//! `Window` — one managed window: chrome (shadow/rounded body/title bar with
//! app icon, tabs, and controls), geometry/animation state, and a cached
//! offscreen render of its `Widget` content. The `WindowManager` owns a stack
//! of these; fields it reads are `pub(super)`.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::animation::{Anim, Easing};
use crate::canvas::{Canvas, ShadowTex};
use crate::design::{self};
use crate::icon::{self, Icon};
use crate::surface::Surface;
use crate::widget::{DrawCtx, Rect, Theme, Widget};

use super::pen::Pen;
use super::*;

pub(super) const TITLE_TABS_X: i32 = 134; // tabs begin here, after the app icon + name
pub(super) const TITLE_TAB_GAP: i32 = 6;
/// Narrowest a title-bar tab pill gets (logical px).
const TITLE_TAB_MIN_W: i32 = 30;
/// Whether a tab pill `w` logical px wide shows (and hit-tests) a close ×:
/// every tab once there is room, else only the active one.
pub(super) fn tab_has_close(w: i32, active: bool) -> bool {
    w >= 72 || (active && w >= 44)
}
/// Title-bar tab label size (logical px).
pub(super) const TITLE_TAB_PX: u32 = 13;
pub(super) const TITLE_PLUS_W: i32 = 28;

/// Lay out the title-bar tab pills + the trailing "+" for a window of `ntabs`
/// tabs, leaving room for the app name (left) and `n_ctrls` controls (right).
/// Used by BOTH the painter and the click hit-test so they always agree.
/// `u` is the scale of `rect`'s coordinate space (1 = logical units, as the
/// painter uses; `ui()` = physical, as hit-testing uses).
pub(super) fn title_tab_layout(rect: Rect, ntabs: usize, n_ctrls: i32, u: i32) -> (Vec<Rect>, Rect) {
    let area_x = rect.x + TITLE_TABS_X * u;
    let ctrls_x = rect.x + rect.w as i32 - (CTRL_PAD_R + n_ctrls * CTRL_W) * u;
    let avail = (ctrls_x - area_x - (10 + TITLE_PLUS_W) * u).max(40 * u);
    let n = ntabs.max(1) as i32;
    // Tabs are a comfortable fixed width, shrinking only when many are open — so a
    // single tab is a tidy pill, not a stretched search-box.
    let gap = TITLE_TAB_GAP * u;
    // Many tabs shrink (down to a sliver) rather than spill over the window
    // controls; `tab_has_close` drops the × on pills too narrow for it.
    let pw = ((avail - (n - 1) * gap) / n).min(170 * u).max(TITLE_TAB_MIN_W * u);
    let pill_h = (TITLE_H as i32 - 12) * u;
    let py = rect.y + (TITLE_H as i32 * u - pill_h) / 2;
    // Pills that would still reach the controls (dozens of tabs) collapse to
    // zero width: neither drawn nor clickable (Ctrl+Tab still reaches them).
    let fit = (((avail + gap) / (pw + gap)).max(1) as usize).min(ntabs);
    // Laid out LTR, then mirrored inside the window for RTL: the strip runs
    // from the right (after the app name) towards the controls on the left.
    let mut pills = Vec::with_capacity(ntabs);
    for i in 0..ntabs {
        let x = area_x + i.min(fit) as i32 * (pw + gap);
        let w = if i < fit { pw as u32 } else { 0 };
        pills.push(mirror_rect(Rect::new(x, py, w, pill_h as u32), rect));
    }
    let px = area_x + fit as i32 * (pw + gap);
    let plus = mirror_rect(Rect::new(px, py, (TITLE_PLUS_W * u) as u32, pill_h as u32), rect);
    (pills, plus)
}

/// Is `mx` on the close × of a tab `pill` (in a space of scale `u`)? The ×
/// is at the pill's trailing end: right in LTR, left in RTL.
pub(super) fn tab_close_hit(pill: Rect, mx: i32, u: i32) -> bool {
    if is_rtl() {
        mx < pill.x + 22 * u
    } else {
        mx >= pill.x + pill.w as i32 - 22 * u
    }
}

/// Hard-truncate `label` to fit `room` pixels at the title-bar text scale.
pub(super) fn clip_label(pen: &mut Pen, label: &str, room: i32) -> String {
    if room <= 0 {
        return String::new();
    }
    if pen.measure_px(label, TITLE_TAB_PX) <= room {
        return String::from(label);
    }
    let mut s = String::new();
    for ch in label.chars() {
        let mut t = s.clone();
        t.push(ch);
        if pen.measure_px(&t, TITLE_TAB_PX) > room {
            break;
        }
        s = t;
    }
    s
}

// Title-bar tab colours (light frosted bar).
pub(super) const TITLE_TAB_DOT: u32 = 0x36C26E; // green live dot

pub struct Window {
    pub rect: Rect,
    pub id: u32, // stable creation order, for a stable taskbar
    pub title: String, // stored upper-cased for the chrome font
    pub accent: u32,
    pub icon: Icon,
    pub content: Box<dyn Widget>,
    pub closable: bool,
    pub state: WinState,
    pub restore: Rect, // geometry to return to from Maximized
    pub(super) hot: i32,          // hovered control (0/1/2, 3=gear) or -1
    pub(super) full_bleed: bool,  // content fills the card below the title (e.g. terminal)
    pub(super) resizable: bool,   // false → fixed size: no resize edges, no maximize (calculator)
    pub(super) glass: bool,       // translucent content (the wallpaper shows through) — must
                       // recompose the wallpaper under it, so it skips the opaque
                       // fast-repaint path
    pub(super) borderless: bool,  // no chrome at all — content fills the whole rect (the
                       // full-screen login greeter); not draggable/resizable
    pub(super) wants_settings: bool, // show a title-bar gear (control 3) — set for the terminal
    pub(super) tabs: Vec<TabInfo>, // client-published tabs drawn in the title bar (terminal)
    pub(super) active_tab: usize,  // selected tab index
    pub(super) surface: Surface,  // cached offscreen render (re-done only when dirty)
    pub(super) last_focused: bool, // focus state the surface was last rendered for
    pub(super) shadow: ShadowTex, // cached drop-shadow texture (rebaked only on size/focus change)
    pub(super) anim: Anim,        // current transition progress
    pub(super) anim_kind: AnimKind,
    pub(super) topmost: bool,     // always-on-top: composited (and hit-tested) above normal windows
    pub(super) workspace: u8,     // virtual desktop this window lives on (0..N_WORKSPACES)
    pub(super) fullscreen: bool,  // F11: chromeless, whole screen, shelf hidden
    pub(super) fs_restore: (Rect, WinState), // geometry + state to return to when leaving fullscreen
    pub(super) parent: u32,       // transient-for parent window id (0 = top-level)
    pub(super) modal: bool,       // with `parent`: the parent takes no input while this is shown
}

/// Which resize bands the pointer is over (see `Window::resize_edges`).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Edges {
    pub(super) l: bool,
    pub(super) r: bool,
    pub(super) t: bool,
    pub(super) b: bool,
}
impl Edges {
    pub(super) fn any(&self) -> bool {
        self.l || self.r || self.t || self.b
    }
}

impl Window {
    pub fn new(x: i32, y: i32, w: u32, h: u32, title: &str, accent: u32, icon: Icon, content: Box<dyn Widget>) -> Window {
        let rect = Rect::new(x, y, w, h);
        Window {
            rect,
            id: 0, // assigned by the WindowManager when added
            title: String::from(title),
            accent,
            icon,
            content,
            closable: true,
            state: WinState::Normal,
            restore: rect,
            hot: -1,
            full_bleed: false,
            resizable: true,
            glass: false,
            borderless: false,
            wants_settings: false,
            tabs: Vec::new(),
            active_tab: 0,
            surface: Surface::new(),
            last_focused: false,
            shadow: ShadowTex::new(),
            // New windows fade + scale in.
            anim: Anim::start(super::anim_frames(ANIM_OPEN), Easing::EaseOutCubic),
            anim_kind: AnimKind::Open,
            topmost: false,
            workspace: 0,
            fullscreen: false,
            fs_restore: (rect, WinState::Normal),
            parent: 0,
            modal: false,
        }
    }

    /// Make the content fill the card edge-to-edge below the title (no padding).
    pub fn full_bleed(mut self) -> Window {
        self.full_bleed = true;
        self
    }

    /// Fixed size: no resize edges and no maximize (e.g. the calculator).
    pub fn fixed_size(mut self) -> Window {
        self.resizable = false;
        self
    }

    /// Strip ALL chrome: no border, title bar, controls or shadow, and the content
    /// fills the entire window rect. Used for the full-screen login greeter, which
    /// paints its own background and is neither draggable nor resizable.
    pub fn borderless(mut self) -> Window {
        self.borderless = true;
        self
    }

    /// Show a title-bar gear control (index 3) that asks the client to open its
    /// settings. Set for the terminal window.
    pub fn wants_settings(mut self) -> Window {
        self.wants_settings = true;
        self
    }

    /// Force a surface re-render before the next composite (content/state changed).
    pub fn mark_dirty(&mut self) {
        self.surface.dirty = true;
    }

    pub fn animating(&self) -> bool {
        self.anim_kind != AnimKind::None
    }

    /// The composite transform for the current animation frame: `(opacity 0..255,
    /// scale Q8 where 256 = 1.0)`. Identity when not animating.
    pub(super) fn transform(&self) -> (u8, u32) {
        // `v` rises 0→256 over the animation; `appear` is the eased "presence"
        // (1 = fully open) for the kind, so opacity/scale follow the same curve.
        let v = self.anim.value();
        let appear = match self.anim_kind {
            AnimKind::None => return (255, 256),
            AnimKind::Open | AnimKind::Restore => v,
            AnimKind::Close | AnimKind::Minimize => 256 - v,
        };
        let opacity = (appear.clamp(0, 256) * 255 / 256) as u8;
        // Minimize shrinks further (toward the dock) than open/close.
        let (lo, span) = match self.anim_kind {
            AnimKind::Minimize => (200u32, 56u32), // 0.78 → 1.0
            _ => (236, 20),                        // 0.92 → 1.0
        };
        let scale = lo + (appear.clamp(0, 256) as u32) * span / 256;
        (opacity, scale)
    }

    pub fn title_bar(&self) -> Rect {
        Rect::new(self.rect.x, self.rect.y, self.rect.w, title_h())
    }

    pub fn client(&self) -> Rect {
        Rect::new(
            self.rect.x + 6,
            self.rect.y + title_h() as i32 + 4,
            self.rect.w.saturating_sub(12),
            self.rect.h.saturating_sub(title_h() + 10),
        )
    }

    /// Hit/hover cell of control `idx` (0 = close/rightmost, 1 = maximize,
    /// 2 = minimize): a full-title-height rectangle flush to the right edge,
    /// Windows-style.
    /// Control cell `idx` of a window `rect` in a coordinate space of scale
    /// `u` (1 = logical, as painted; `ui()` = physical, as hit-tested).
    /// Mirrored for RTL: the controls sit at the left edge (close leftmost).
    pub(super) fn ctrl_rect_at(rect: Rect, idx: i32, u: i32) -> Rect {
        let x = rect.x + rect.w as i32 - (CTRL_PAD_R + (idx + 1) * CTRL_W) * u;
        let y = rect.y + BORDER_W;
        mirror_rect(Rect::new(x, y, (CTRL_W * u) as u32, (TITLE_H as i32 * u - BORDER_W) as u32), rect)
    }
    pub(super) fn ctrl_rect(&self, idx: i32) -> Rect {
        Self::ctrl_rect_at(self.rect, idx, ui() as i32)
    }
    pub(super) fn ctrl_hit(&self, idx: i32, mx: i32, my: i32) -> bool {
        self.ctrl_rect(idx).contains(mx, my)
    }

    /// Which edges the pointer is over. The top band is a thin strip along the
    /// title bar's upper edge (the rest of the bar still drags), and it skips
    /// the control cells so the traffic lights stay clickable. Disabled while
    /// maximized/snapped, for fixed-size and borderless windows.
    pub(super) fn resize_edges(&self, mx: i32, my: i32) -> Edges {
        if self.state != WinState::Normal || !self.resizable || self.borderless {
            return Edges::default();
        }
        let r = self.rect;
        let in_x = mx >= r.x && mx <= r.x + r.w as i32;
        let in_y = my >= r.y && my <= r.y + r.h as i32;
        let l = in_y && mx >= r.x && mx < r.x + RESIZE_MARGIN;
        let rr = in_y && mx <= r.x + r.w as i32 && mx > r.x + r.w as i32 - RESIZE_MARGIN;
        let b = in_x && my <= r.y + r.h as i32 && my > r.y + r.h as i32 - RESIZE_MARGIN;
        const TOP_BAND: i32 = 4;
        let t = in_x && my >= r.y && my < r.y + TOP_BAND;
        Edges { l, r: rr, t, b }
    }

    /// Draw the soft drop shadow under the window onto the main canvas. The
    /// shadow bleeds outside the window rect onto the desktop, so the compositor
    /// (not the window surface) paints it. The falloff is baked into a cached
    /// texture and rebaked only when the window's size or focus changes, so a
    /// per-frame compose just alpha-blits it. Skipped while dragging for snappiness.
    pub fn draw_shadow(&mut self, canvas: &mut Canvas, focused: bool) {
        let r = self.rect;
        // A soft drop shadow that hugs the window edge (no gap), with `dy` setting
        // the directional strength (how much denser the bottom is vs the top).
        let (dy, spread, alpha) = if focused { (12, 22, 0x40) } else { (7, 14, 0x28) };
        let u = ui();
        self.shadow.ensure(r.w, r.h, WIN_RADIUS * u, dy * u as i32, spread * u as i32, alpha);
        canvas.blit_shadow(r.x, r.y, &self.shadow);
    }

    /// Re-render this window's chrome + content into its surface, but only if the
    /// surface is dirty or the focus state changed. Cheap no-op otherwise — the
    /// compositor then just blits the cached surface.
    pub fn render_surface(&mut self, canvas: &mut Canvas, theme: &Theme, focused: bool) {
        let resized = self.surface.ensure(self.rect.w, self.rect.h);
        if !self.surface.dirty && !resized && self.last_focused == focused {
            return;
        }
        self.last_focused = focused;
        let maximized = self.state == WinState::Maximized;

        // Split borrows so the surface and the content/chrome fields can be held
        // at once: `render_window` owns `&mut surface`, the closure the rest.
        let Window { rect, title, accent, icon, content, hot, full_bleed, borderless, wants_settings, surface, .. } = self;
        let (rect, title, accent, icon, hot, full_bleed, borderless, wants_settings) =
            (*rect, &title[..], *accent, *icon, *hot, *full_bleed, *borderless, *wants_settings);
        // Chrome and widgets are laid out in logical units and drawn through
        // the canvas scale, so in-process windows (Settings, About, …) grow
        // with the UI scale like everything else.
        let u = ui();
        canvas.render_window(surface, rect.x, rect.y, WIN_RADIUS * u, |c| {
            c.set_scale(u as i32);
            Self::paint(c, theme, to_logical(rect), title, accent, icon, hot, full_bleed, borderless, wants_settings, content, focused, maximized);
            c.set_scale(1);
        });
        self.surface.dirty = false;
    }

    /// Paint the window card + chrome + content at absolute coordinates (the
    /// canvas is already redirected into the window's surface, so this lands in
    /// the surface buffer). The drop shadow is intentionally NOT drawn here.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint(
        canvas: &mut Canvas,
        theme: &Theme,
        rect: Rect,
        title: &str,
        accent: u32,
        icon: Icon,
        hot: i32,
        full_bleed: bool,
        borderless: bool,
        wants_settings: bool,
        content: &mut Box<dyn Widget>,
        focused: bool,
        maximized: bool,
    ) {
        let r = rect;
        let b = BORDER_W;

        // Borderless (the full-screen login greeter): no chrome at all — the
        // client surface already contains the whole screen (wallpaper + UI).
        if borderless {
            content.set_bounds(r);
            let mut ctx = DrawCtx { canvas, theme };
            content.draw(&mut ctx);
            return;
        }

        // Full-bleed (external client) windows are GLASSY: the title-bar region is
        // left as the wallpaper so the supersample pass (`ss_titlebar`) can frost a
        // translucent bar over it. Here we just blit the opaque client content
        // below the title and stroke a thin border ring — no opaque body.
        if full_bleed {
            // External content is laid out in physical pixels (canvas scale
            // 1); in-process content in logical units (canvas scaled by `ui()`).
            let th = title_h() / canvas.scale().max(1) as u32;
            let cb = Rect::new(
                r.x + b,
                r.y + th as i32,
                (r.w as i32 - 2 * b).max(0) as u32,
                (r.h as i32 - th as i32 - b).max(0) as u32,
            );
            content.set_bounds(cb);
            {
                let mut ctx = DrawCtx { canvas, theme };
                content.draw(&mut ctx);
            }
            // The rounded AA border is stroked later in `paint_external` (after the
            // bottom corners are carved + the title bar is composited), so it stays
            // crisp and complete all the way around.
            return;
        }

        // Rounded card: a thin border ring, a light body inset inside it, then a
        // near-white title bar with rounded top corners and a hairline beneath.
        let border = if focused { WIN_BORDER_FOCUS() } else { WIN_BORDER_DIM() };
        canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, WIN_RADIUS, border);
        let iw = r.w.saturating_sub(2 * b as u32);
        let ih = r.h.saturating_sub(2 * b as u32);
        let ir = WIN_RADIUS.saturating_sub(b as u32);
        canvas.fill_round_rect_aa(r.x + b, r.y + b, iw, ih, ir, WIN_BODY());

        let tb = ((WIN_TITLEBAR() >> 16) as u8, (WIN_TITLEBAR() >> 8) as u8, WIN_TITLEBAR() as u8);
        canvas.fill_round_top_aa(r.x + b, r.y + b, iw, TITLE_H - b as u32, ir, tb, tb);
        canvas.fill_rect(r.x + b, r.y + TITLE_H as i32, iw, 1, WIN_HAIRLINE());

        // App icon (in the window's accent) + the translated title, on the
        // leading side (the right in RTL).
        let icy = r.y + TITLE_H as i32 / 2 - 8;
        let icol = if focused { accent } else { design::mix(accent, 0x6A6A78, 150) };
        icon::draw(icon, canvas, mirror_x(r.x + 12, 16, r.x, r.w as i32), icy, 16, icol);
        let title = display_title(title);
        let ty = r.y + (TITLE_H as i32 - 16) / 2;
        let tcol = if focused { WIN_TITLE_TEXT() } else { WIN_TITLE_DIM() };
        let tw = if is_rtl() { canvas.measure_text_tracked(title, 2, 1) } else { 0 };
        canvas.draw_text_tracked(mirror_x(r.x + 12 + 16 + 9, tw, r.x, r.w as i32), ty, title, tcol, 2, 1);

        // Content below the title. Full-bleed windows (the terminal) fill to just
        // inside the border with no padding.
        let cb = if full_bleed {
            Rect::new(r.x + b, r.y + TITLE_H as i32, (r.w as i32 - 2 * b).max(0) as u32, (r.h as i32 - TITLE_H as i32 - b).max(0) as u32)
        } else {
            // Uniform breathing room on all four sides of the content.
            Rect::new(
                r.x + WIN_PAD,
                r.y + TITLE_H as i32 + WIN_PAD,
                (r.w as i32 - 2 * WIN_PAD).max(0) as u32,
                (r.h as i32 - TITLE_H as i32 - 2 * WIN_PAD).max(0) as u32,
            )
        };
        content.set_bounds(cb);
        {
            let mut ctx = DrawCtx { canvas, theme };
            content.draw(&mut ctx);
        }

        // Window controls (close / maximize / minimize, + the terminal's
        // settings): the shared control capsule.
        let mut pen = Pen { c: canvas, s: 1, ox: 0, oy: 0 };
        Self::paint_controls(&mut pen, rect, if wants_settings { 4 } else { 3 }, hot, focused, maximized);
    }

    pub(super) fn paint_titlebar(pen: &mut Pen, r: Rect, title: &str, accent: u32, icon: Icon, hot: i32, wants_settings: bool, focused: bool, maximized: bool, tabs: &[TabInfo], active_tab: usize) {
        let b = BORDER_W;
        let iw = r.w.saturating_sub(2 * b as u32);
        let ir = WIN_RADIUS.saturating_sub(b as u32);
        // Frosted-glass title bar (translucent over the wallpaper) — no sheen line.
        pen.rtop_blend(r.x + b, r.y + b, iw, TITLE_H - b as u32, ir, WIN_TITLEBAR());
        pen.rect(r.x + b, r.y + TITLE_H as i32, iw, 1, WIN_HAIRLINE());

        let icy = r.y + TITLE_H as i32 / 2 - 8;
        let icol = if focused { accent } else { design::mix(accent, 0x6A6A78, 150) };
        let rtl = is_rtl();
        pen.vicon(icon, mirror_x(r.x + 12, 16, r.x, r.w as i32), icy, 16, icol);
        let title = display_title(title);
        let ty = r.y + (TITLE_H as i32 - 16) / 2;
        let tcol = if focused { WIN_TITLE_TEXT() } else { WIN_TITLE_DIM() };
        let tw = if rtl { pen.measure_tracked(title, 2, 1) } else { 0 };
        pen.text_tracked(mirror_x(r.x + 12 + 16 + 9, tw, r.x, r.w as i32), ty, title, tcol, 2, 1);

        let n_ctrls = if wants_settings { 4 } else { 3 };
        // Title-bar tab strip: pill per tab (active = white pill + green dot) + "+".
        if !tabs.is_empty() {
            let (pills, plus) = title_tab_layout(r, tabs.len(), n_ctrls, 1);
            for (i, pill) in pills.iter().enumerate() {
                if pill.w == 0 {
                    continue;
                }
                let act = i == active_tab;
                let bg = if act { TITLE_TAB_ACTIVE() } else { TITLE_TAB_INACTIVE() };
                pen.rrect_blend(pill.x, pill.y, pill.w, pill.h, 8, bg);
                let cy = pill.y + pill.h as i32 / 2;
                // Dot + label from the pill's leading edge, × at its trailing
                // edge (all mirrored inside the pill for RTL).
                let pm = |x: i32, w: i32| mirror_x(x, w, pill.x, pill.w as i32);
                let mut lx = pill.x + 11;
                if tabs[i].live && act {
                    pen.disc(pm(pill.x + 9, 6) + 3, cy, 3, TITLE_TAB_DOT);
                    lx = pill.x + 22;
                }
                let fg = if act { TITLE_TAB_FG() } else { TITLE_TAB_DIM() };
                let close = tabs.len() > 1 && tab_has_close(pill.w as i32, act);
                // Clip the label to the pill (leave room for the close ×).
                let room = pill.w as i32 - (lx - pill.x) - if close { 24 } else { 8 };
                let label = clip_label(pen, &tabs[i].label, room);
                let lw = if rtl { pen.measure_px(&label, TITLE_TAB_PX) } else { 0 };
                pen.text_px(pm(lx, lw), cy - TITLE_TAB_PX as i32 * 5 / 8, &label, fg, TITLE_TAB_PX);
                if close {
                    // A close × on every tab (dimmer on inactive ones).
                    let xx = pm(pill.x + pill.w as i32 - 16, 6) + 3;
                    let col = if act { TITLE_TAB_FG() } else { TITLE_TAB_DIM() };
                    pen.line(xx - 3, cy - 3, xx + 3, cy + 3, 1, col);
                    pen.line(xx - 3, cy + 3, xx + 3, cy - 3, 1, col);
                }
            }
            // Trailing "+" pill.
            pen.rrect_blend(plus.x, plus.y, plus.w, plus.h, 8, TITLE_TAB_INACTIVE());
            let pcx = plus.x + plus.w as i32 / 2;
            let pcy = plus.y + plus.h as i32 / 2;
            pen.rect(pcx - 5, pcy, 11, 2, accent);
            pen.rect(pcx, pcy - 5, 2, 11, accent);
        }

        Self::paint_controls(pen, r, n_ctrls, hot, focused, maximized);
    }

    /// The window controls: one soft capsule holding round slots — from the
    /// outer edge: close ×, maximize (corner brackets that point outwards,
    /// inwards once maximized), minimize (a bar settling to the bottom), and
    /// for the terminal a "tune" settings glyph behind a hairline divider.
    /// Hovering a slot blooms it — rose for close, the accent for the rest —
    /// with the glyph turning white. Painter for both window kinds (a 1×
    /// `Pen` for in-process windows, the 2× supersample `Pen` for external
    /// ones) and laid out by `ctrl_rect_at`, so it matches hit-testing.
    pub(super) fn paint_controls(pen: &mut Pen, win_rect: Rect, n: i32, win_hot: i32, focused: bool, maximized: bool) {
        if n <= 0 {
            return;
        }
        let cells: Vec<Rect> = (0..n).map(|i| Self::ctrl_rect_at(win_rect, i, 1)).collect();
        let x0 = cells.iter().map(|c| c.x).min().unwrap_or(0);
        let x1 = cells.iter().map(|c| c.x + c.w as i32).max().unwrap_or(0);
        let cy = cells[0].y + cells[0].h as i32 / 2;
        let (cap_h, inset) = (24i32, 4i32);
        let cap = Rect::new(x0 + inset, cy - cap_h / 2, (x1 - x0 - 2 * inset).max(0) as u32, cap_h as u32);
        pen.rrect_blend(cap.x, cap.y, cap.w, cap.h, (cap_h / 2) as u32, if focused { WIN_CTRL_CAPSULE() } else { WIN_CTRL_CAPSULE_DIM() });
        // Hairline between the settings slot and the window controls.
        if n > 3 {
            let (a, b) = (cells[2], cells[3]);
            let dx = (a.x.min(b.x) + a.x.max(b.x) + a.w as i32) / 2;
            pen.rect(dx, cy - 6, 1, 12, WIN_CTRL_DIM());
        }
        for (idx, c) in cells.iter().enumerate() {
            let idx = idx as i32;
            let hot = win_hot == idx;
            let x = c.x + c.w as i32 / 2;
            let g = if hot {
                pen.disc(x, cy, 10, if idx == 0 { design::color::CLOSE } else { design::color::accent() });
                0xFFFFFF
            } else if focused {
                WIN_CTRL_GLYPH()
            } else {
                WIN_CTRL_DIM()
            };
            match idx {
                0 => {
                    pen.line(x - 4, cy - 4, x + 4, cy + 4, 1, g);
                    pen.line(x - 4, cy + 4, x + 4, cy - 4, 1, g);
                }
                1 => {
                    // Corner brackets: outward = maximize, inward = restore.
                    let (o, i) = (5, 1);
                    if maximized {
                        pen.line(x + i, cy - o, x + i, cy - i, 1, g);
                        pen.line(x + i, cy - i, x + o, cy - i, 1, g);
                        pen.line(x - i, cy + o, x - i, cy + i, 1, g);
                        pen.line(x - i, cy + i, x - o, cy + i, 1, g);
                    } else {
                        pen.line(x + 1, cy - o, x + o, cy - o, 1, g);
                        pen.line(x + o, cy - o, x + o, cy - 1, 1, g);
                        pen.line(x - 1, cy + o, x - o, cy + o, 1, g);
                        pen.line(x - o, cy + o, x - o, cy + 1, 1, g);
                    }
                }
                2 => pen.rrect_aa(x - 5, cy + 2, 10, 2, 1, g),
                _ => {
                    // "Tune": two slider rails with offset knobs.
                    pen.rect(x - 6, cy - 3, 12, 1, g);
                    pen.rect(x - 6, cy + 3, 12, 1, g);
                    let knob_bg = if hot { design::color::accent() } else { WIN_TITLEBAR() & 0xFF_FFFF };
                    for (kx, ky) in [(x - 2, cy - 3), (x + 3, cy + 3)] {
                        pen.disc(kx, ky, 3, g);
                        pen.disc(kx, ky, 1, knob_bg);
                    }
                }
            }
        }
    }
}
