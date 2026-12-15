//! Window-management features added in wave 3 (a further `impl WindowManager`
//! block):
//!
//! * **Session end** — Log Out / Restart / Shut Down first send CLOSEREQ to
//!   every client window and wait for the apps to exit (they may show their
//!   own "save changes?" prompt). After a few seconds a card offers
//!   "N apps still running — Force / Cancel".
//! * **Placement** — new windows open centred in the work area (cascading
//!   when others are open), transients centred on their parent, and an app's
//!   last geometry (`DesktopConfig::geometry`) is restored.
//! * **Tooltips** — a small delayed label over dock tiles, tray icons and
//!   title-bar controls (a plain renderer; the toolkit owns `widget::Tooltip`).
//! * **Display changes** — re-layout after a mode switch (`on_display_changed`)
//!   and the integer shell UI scale (`refresh_ui_scale`).
//! * **Client plumbing** — hover MOVE forwarding (rate-limited), client
//!   cursor shapes, and the RECONNECT broadcast a restarted compositor uses
//!   to re-adopt surviving clients.

use alloc::string::String;
use alloc::vec::Vec;

use crate::canvas::Canvas;
use crate::desktop_config::DesktopConfig;
use crate::widget::{CursorKind, Rect};

use super::render::text_px_at;
use super::shell_ext::now_ms;
use super::*;

/// Map a wire cursor shape (`wsproto::CURSOR_*`) to the compositor's sprite.
pub(super) fn cursor_from_wire(c: u8) -> CursorKind {
    match c {
        wsproto::CURSOR_TEXT => CursorKind::Text,
        wsproto::CURSOR_POINTER => CursorKind::Pointer,
        wsproto::CURSOR_RESIZE_EW => CursorKind::ResizeEW,
        wsproto::CURSOR_RESIZE_NS => CursorKind::ResizeNS,
        wsproto::CURSOR_RESIZE_NWSE => CursorKind::ResizeNWSE,
        wsproto::CURSOR_RESIZE_NESW => CursorKind::ResizeNESW,
        wsproto::CURSOR_CROSSHAIR => CursorKind::Crosshair,
        _ => CursorKind::Default,
    }
}

// ── Tooltips ─────────────────────────────────────────────────────────────────

/// What a tooltip is attached to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TipKey {
    Dock(usize),    // shelf slot (0 = launcher, 1 = system menu, 2.. = app groups)
    Desk(u8),       // desktop-switcher mini screen
    Tray(u8),       // tray icon (TrayPanel discriminant)
    Ctrl(u32, i32), // (window id, control index)
    DeskIcon(usize), // desktop icon whose label is cut short (full name)
}

pub(super) struct Tooltip {
    key: TipKey,
    text: String,
    anchor: Rect, // PHYSICAL rect of the thing described
    above: bool,  // place above the anchor (shelf) or below it (title bar)
    since: i64,   // hover start (ms)
    shown: bool,
    suppressed: bool, // clicked while hovering: stay hidden until the pointer leaves
}

/// Hover time before a tooltip appears.
const TIP_DELAY_MS: i64 = 550;

// ── Session end ──────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EndAction {
    LogOut,
    Restart,
    ShutDown,
}

pub(super) struct SessionEnd {
    action: EndAction,
    started: i64,
    prompt: bool, // the "N apps still running — Force" card is up
}

/// How long apps get to close before the Force prompt appears.
const SESSION_WAIT_MS: i64 = 4000;
const PROMPT_W: i32 = 420;
const PROMPT_H: i32 = 132;

impl SessionEnd {
    /// (card, force button, cancel button) in LOGICAL shell coordinates.
    /// The buttons sit at the card's trailing corner (mirrored in RTL).
    fn rects(sw: u32) -> (Rect, Rect, Rect) {
        let card = Rect::new((sw as i32 - PROMPT_W) / 2, 40, PROMPT_W as u32, PROMPT_H as u32);
        let bw = 150;
        let by = card.y + PROMPT_H - 20 - 34;
        let force = Rect::new(card.x + PROMPT_W - 20 - bw, by, bw as u32, 34);
        let cancel = Rect::new(force.x - 10 - bw, by, bw as u32, 34);
        (card, mirror_rect(force, card), mirror_rect(cancel, card))
    }

    /// Is (lx, ly) over one of the prompt's buttons?
    pub(super) fn prompt_hit(&self, wm: &WindowManager, lx: i32, ly: i32) -> bool {
        if !self.prompt {
            return false;
        }
        let (_, f, c) = Self::rects(wm.shell_w());
        f.contains(lx, ly) || c.contains(lx, ly)
    }

    /// (warning line, Force button label) for this action.
    fn texts(&self) -> (&'static str, &'static str) {
        match self.action {
            EndAction::LogOut => (tr("shell.end_logout_sub"), tr("shell.force_logout")),
            EndAction::Restart => (tr("shell.end_restart_sub"), tr("shell.force_restart")),
            EndAction::ShutDown => (tr("shell.end_shutdown_sub"), tr("shell.force_shutdown")),
        }
    }
}

impl WindowManager {
    // ── Session end ──────────────────────────────────────────────────────────

    /// Client windows that still have to close before the session can end
    /// (the login/lock overlay doesn't count).
    fn session_blockers(&self) -> usize {
        self.externals
            .iter()
            .filter(|e| self.windows.iter().position(|w| w.id == e.id).map_or(false, |i| !self.is_login_overlay(i)))
            .count()
    }

    /// Log Out / Restart / Shut Down: ask every client window to close
    /// (CLOSEREQ — apps flush, or show their own save prompt) and finish once
    /// they're gone; `session_tick` drives the wait and the Force prompt.
    pub(super) fn begin_session_end(&mut self, action: EndAction) {
        self.start_open = false;
        self.tray_panel = TrayPanel::None;
        self.menu = None;
        self.switcher = None;
        let ids: Vec<(u32, u64)> = self
            .externals
            .iter()
            .filter(|e| self.windows.iter().position(|w| w.id == e.id).map_or(false, |i| !self.is_login_overlay(i)))
            .map(|e| (e.id, e.pid))
            .collect();
        for (wid, pid) in &ids {
            let _ = sys::msgsend(*pid, wsproto::closereq(*wid).as_slice());
        }
        // In-process windows (Settings, About, Clipboard) just animate out.
        for i in 0..self.windows.len() {
            if !self.is_external(self.windows[i].id) && self.windows[i].anim_kind != AnimKind::Close {
                self.windows[i].anim = Anim::start(anim_frames(ANIM_CLOSE), Easing::EaseOutCubic);
                self.windows[i].anim_kind = AnimKind::Close;
            }
        }
        sys::debug(alloc::format!("[compositor] session end requested: CLOSEREQ sent to {} window(s)", ids.len()).as_bytes());
        self.session_end = Some(SessionEnd { action, started: now_ms(), prompt: false });
        self.full_redraw = true;
    }

    /// Drive a pending Log Out / Restart / Shut Down (call once per frame).
    /// Returns true if the screen needs repainting.
    pub fn session_tick(&mut self) -> bool {
        let Some(se) = &self.session_end else { return false };
        let (action, started, prompt) = (se.action, se.started, se.prompt);
        let left = self.session_blockers();
        if left == 0 {
            sys::debug(b"[compositor] all apps closed; ending the session");
            self.finish_session_end(action);
            return true;
        }
        if !prompt && now_ms() - started >= SESSION_WAIT_MS {
            if let Some(se) = &mut self.session_end {
                se.prompt = true;
            }
            sys::debug(alloc::format!("[compositor] session end: {} app(s) still running; offering Force", left).as_bytes());
            self.full_redraw = true;
            return true;
        }
        false
    }

    fn finish_session_end(&mut self, action: EndAction) {
        self.session_end = None;
        self.full_redraw = true;
        match action {
            EndAction::Restart => sys::power(1),
            EndAction::ShutDown => sys::power(0),
            EndAction::LogOut => {
                // The kernel ends the session's processes (their windows are
                // reaped as they die); in-process windows close here.
                let n = sys::logout();
                sys::debug(alloc::format!("[compositor] log out: {} session process(es) ended", n).as_bytes());
                if core::mem::take(&mut self.guest_session) {
                    // The guest's temporary home is wiped at the end of its session.
                    let r = sys::guest_wipe();
                    sys::debug(alloc::format!("[compositor] guest session ended; home wiped (rc={})", r).as_bytes());
                }
                self.windows.retain(|w| self.externals.iter().any(|e| e.id == w.id));
                self.notifications.clear();
                self.toasts.clear();
                self.set_logged_in(false);
                self.logout_pending = true;
                self.show_login_overlay();
            }
        }
    }

    /// Keyboard on the Force prompt: Esc cancels, Enter forces. Returns true
    /// if the key was the prompt's.
    pub(super) fn session_key(&mut self, code: u8) -> bool {
        let Some(se) = &self.session_end else { return false };
        if !se.prompt {
            if code == mikro_abi::KEY_ESC {
                self.session_end = None;
                self.full_redraw = true;
                return true;
            }
            return false;
        }
        let action = se.action;
        match code {
            mikro_abi::KEY_ESC => {
                self.session_end = None;
                self.full_redraw = true;
                true
            }
            mikro_abi::KEY_ENTER => {
                self.finish_session_end(action);
                true
            }
            _ => false,
        }
    }

    /// A click (logical coords) on the session card. Returns true if handled.
    pub(super) fn session_click(&mut self, lx: i32, ly: i32) -> bool {
        let Some(se) = &self.session_end else { return false };
        let (card, force, cancel) = SessionEnd::rects(self.shell_w());
        let action = se.action;
        if !se.prompt {
            // The slim "Closing apps…" pill has a Cancel too.
            let (pill, pc) = Self::session_pill_rects(self.shell_w());
            if pc.contains(lx, ly) {
                self.session_end = None;
                self.full_redraw = true;
                return true;
            }
            return pill.contains(lx, ly);
        }
        if force.contains(lx, ly) {
            self.play_click();
            self.finish_session_end(action);
            return true;
        }
        if cancel.contains(lx, ly) {
            self.play_click();
            self.session_end = None;
            self.full_redraw = true;
            return true;
        }
        card.contains(lx, ly)
    }

    fn session_pill_rects(sw: u32) -> (Rect, Rect) {
        let pw = 300;
        let pill = Rect::new((sw as i32 - pw) / 2, 40, pw as u32, 44);
        let cancel = mirror_rect(Rect::new(pill.x + pw - 12 - 86, pill.y + 7, 86, 30), pill);
        (pill, cancel)
    }

    /// Draw the session card (logical coords, scaled canvas).
    pub(super) fn draw_session_end(&self, canvas: &mut Canvas) {
        let Some(se) = &self.session_end else { return };
        let left = self.session_blockers();
        if !se.prompt {
            let (pill, cancel) = Self::session_pill_rects(self.shell_w());
            Self::popup_card(canvas, pill);
            let n = crate::i18n::fmt().int(left as i64);
            let msg = trf("shell.closing_apps", &n);
            let msg = super::shell_ext::ellipsize_px(canvas, &msg, 15, 300 - 18 - 12 - 86 - 8);
            text_px_at(canvas, pill, pill.x + 18, pill.y + 13, &msg, SHELF_TEXT(), 15);
            Self::popup_button(canvas, cancel, tr("common.cancel"), false);
            return;
        }
        let (card, force, cancel) = SessionEnd::rects(self.shell_w());
        Self::popup_card(canvas, card);
        let title = if left == 1 {
            String::from(tr("shell.one_app_running"))
        } else {
            trf("shell.n_apps_running", &crate::i18n::fmt().int(left as i64))
        };
        text_px_at(canvas, card, card.x + 20, card.y + 18, &title, SHELF_TEXT(), 17);
        let (sub, force_label) = se.texts();
        let sub = super::shell_ext::ellipsize_px(canvas, sub, 13, PROMPT_W - 40);
        text_px_at(canvas, card, card.x + 20, card.y + 46, &sub, SHELF_DIM(), 13);
        Self::popup_button(canvas, cancel, tr("common.cancel"), false);
        Self::popup_button(canvas, force, force_label, true);
    }

    // ── Placement ────────────────────────────────────────────────────────────

    /// Where a new `w`×`h` (outer size) window titled `title` opens on an
    /// `sw`×`sh` screen: centred on `parent` (transients); else at the app's
    /// remembered geometry; else centred in the work area, cascading from the
    /// centre when other windows are already open there. Always clamped
    /// fully into the work area. The returned size may differ from `w`×`h`
    /// (remembered size / shrunk to fit).
    pub(super) fn place_new(&self, title: &str, w: u32, h: u32, sw: u32, sh: u32, parent: Option<Rect>) -> Rect {
        let (sw, sh) = if sw == 0 || sh == 0 { (self.screen_w.max(640), self.screen_h.max(480)) } else { (sw, sh) };
        let area = Self::work_area(sw, sh);
        let fit = |w: u32, h: u32| (w.min(area.w).max(1), h.min(area.h).max(1));
        let clamp = |x: i32, y: i32, w: u32, h: u32| -> Rect {
            let x = x.clamp(area.x, (area.x + area.w as i32 - w as i32).max(area.x));
            let y = y.clamp(area.y, (area.y + area.h as i32 - h as i32).max(area.y));
            Rect::new(x, y, w, h)
        };
        if let Some(p) = parent {
            let (w, h) = fit(w, h);
            return clamp(p.x + (p.w as i32 - w as i32) / 2, p.y + (p.h as i32 - h as i32) / 2, w, h);
        }
        if let Some((x, y, gw, gh)) = DesktopConfig::load().geometry_for(title) {
            let (w, h) = fit(gw, gh);
            return clamp(x, y, w, h);
        }
        let (w, h) = fit(w, h);
        let cx = area.x + (area.w as i32 - w as i32) / 2;
        let cy = area.y + (area.h as i32 - h as i32) / 2;
        let others = (0..self.windows.len())
            .filter(|&i| self.is_shown(i) && !self.windows[i].borderless && self.windows[i].anim_kind != AnimKind::Close)
            .count() as i32;
        if others == 0 {
            return clamp(cx, cy, w, h);
        }
        // Cascade around the centre; skip slots whose top-left is taken.
        const STEP: i32 = 28;
        let mut k = others % 7;
        for _ in 0..7 {
            let (x, y) = (cx - 3 * STEP + k * STEP, cy - 3 * STEP + k * STEP);
            let r = clamp(x, y, w, h);
            if !self.windows.iter().any(|win| win.rect.x == r.x && win.rect.y == r.y) {
                return r;
            }
            k = (k + 1) % 7;
        }
        clamp(cx, cy, w, h)
    }

    /// Persist window `i`'s geometry as its app's preferred placement (only
    /// for ordinary top-level windows in the Normal state).
    pub(super) fn remember_geometry(&self, i: usize) {
        let win = &self.windows[i];
        if !self.logged_in || win.borderless || win.fullscreen || win.parent != 0 || win.state != WinState::Normal {
            return;
        }
        let mut cfg = DesktopConfig::load();
        let r = win.rect;
        if cfg.geometry_for(&win.title) == Some((r.x, r.y, r.w, r.h)) {
            return;
        }
        cfg.set_geometry(&win.title, r.x, r.y, r.w, r.h);
        cfg.save();
    }

    // ── Tooltips ─────────────────────────────────────────────────────────────

    /// The tooltip target under the pointer: (key, text, physical anchor, above).
    fn tip_target_at(&self, mx: i32, my: i32) -> Option<(TipKey, String, Rect, bool)> {
        if !self.logged_in || self.start_open || self.menu.is_some() || self.switcher.is_some() || self.grab.is_some() || self.tray_panel != TrayPanel::None {
            return None;
        }
        if (0..self.windows.len()).any(|i| self.is_login_overlay(i) && self.is_shown(i)) {
            return None;
        }
        if let Some(i) = self.window_at(mx, my) {
            let win = &self.windows[i];
            if win.borderless {
                return None;
            }
            let n = if win.wants_settings { 4 } else { 3 };
            for k in 0..n {
                if win.ctrl_hit(k, mx, my) {
                    let label = tr(match k {
                        0 => "common.close",
                        1 => if win.state == WinState::Maximized { "menu.restore" } else { "menu.maximize" },
                        2 => "menu.minimize",
                        _ => "app.settings",
                    });
                    return Some((TipKey::Ctrl(win.id, k), String::from(label), win.ctrl_rect(k), false));
                }
            }
            return None;
        }
        if self.focused_idx().map_or(false, |i| self.windows[i].fullscreen) {
            return None;
        }
        if let Some((i, name, r)) = self.desk_tip_at(mx, my) {
            return Some((TipKey::DeskIcon(i), name, r, false));
        }
        let u = ui() as i32;
        let (lx, ly) = (mx / u, my / u);
        let (lw, lh) = (self.shell_w(), self.shell_h());
        let phys = |r: Rect| Rect::new(r.x * u, r.y * u, r.w * u as u32, r.h * u as u32);
        let groups = self.taskbar_groups();
        let slots = 2 + groups.len();
        for k in 0..slots {
            let r = Self::dock_slot_rect(k, slots, lw, lh);
            if !r.contains(lx, ly) {
                continue;
            }
            let text = match k {
                0 => String::from(tr("shell.tip_apps")),
                1 => String::from(tr("shell.tip_system")),
                _ => {
                    let members = &groups[k - 2].2;
                    let title = display_title(&self.windows[members[0]].title);
                    if members.len() > 1 {
                        alloc::format!("{} ({})", title, trf("shell.n_windows", &crate::i18n::fmt().int(members.len() as i64)))
                    } else {
                        String::from(title)
                    }
                }
            };
            return Some((TipKey::Dock(k), text, phys(r), true));
        }
        if let (Some(k), Some(sw)) = (self.desk_switch_at(lx, ly, lw, lh), self.desk_switch_rect(lw, lh)) {
            let text = trf("shell.desktop_n", &crate::i18n::fmt().int(k as i64 + 1));
            return Some((TipKey::Desk(k), text, phys(Self::desk_switch_slot(sw, k)), true));
        }
        for (panel, r) in self.tray_items(lw, lh) {
            if !r.contains(lx, ly) {
                continue;
            }
            let (id, text) = match panel {
                TrayPanel::Notifications => (
                    0u8,
                    if self.dnd {
                        alloc::format!("{} ({})", tr("tray.notifications"), tr("settings.dnd"))
                    } else {
                        String::from(tr("tray.notifications"))
                    },
                ),
                TrayPanel::Quick => (1, String::from(tr("shell.quick_settings"))),
                TrayPanel::Network => (2, String::from(tr("tray.network"))),
                TrayPanel::Volume => (
                    3,
                    trf("shell.tip_sound", &if self.muted { String::from(tr("settings.muted")) } else { crate::i18n::fmt().percent(self.volume as i64) }),
                ),
                TrayPanel::Battery => (4, String::from(tr("tray.battery"))),
                TrayPanel::Calendar => (5, String::from(tr("settings.tab.datetime"))),
                TrayPanel::None => continue,
            };
            return Some((TipKey::Tray(id), text, phys(r), true));
        }
        None
    }

    /// Track the tooltip target (call on every pointer update). A press
    /// hides the tooltip until the pointer leaves that target.
    pub(super) fn update_tooltip(&mut self, mx: i32, my: i32, pressed: bool) {
        let target = self.tip_target_at(mx, my);
        match (&mut self.tooltip, target) {
            (Some(t), Some((key, text, anchor, above))) if t.key == key => {
                if pressed && !t.suppressed {
                    t.suppressed = true;
                    if t.shown {
                        t.shown = false;
                        self.full_redraw = true;
                    }
                }
                // Live text (e.g. the volume level) while it stays up.
                if t.text != text {
                    t.text = text;
                    t.anchor = anchor;
                    t.above = above;
                    if t.shown {
                        self.full_redraw = true;
                    }
                }
            }
            (cur, target) => {
                if cur.as_ref().map_or(false, |t| t.shown) {
                    self.full_redraw = true;
                }
                self.tooltip = target.map(|(key, text, anchor, above)| Tooltip {
                    key,
                    text,
                    anchor,
                    above,
                    since: now_ms(),
                    shown: false,
                    suppressed: pressed,
                });
            }
        }
    }

    /// Show a pending tooltip once its delay has elapsed (call every frame).
    pub(super) fn tick_tooltip(&mut self) {
        if let Some(t) = &mut self.tooltip {
            if !t.shown && !t.suppressed && now_ms() - t.since >= TIP_DELAY_MS {
                t.shown = true;
                self.full_redraw = true;
            }
        }
    }

    /// Whether a tooltip is on screen (the opaque fast-repaint path must not
    /// blit a window over it).
    pub(super) fn tooltip_visible(&self) -> bool {
        self.tooltip.as_ref().map_or(false, |t| t.shown)
    }

    /// Draw the tooltip (logical coords, scaled canvas).
    pub(super) fn draw_tooltip(&self, canvas: &mut Canvas) {
        let Some(t) = &self.tooltip else { return };
        if !t.shown {
            return;
        }
        let u = ui() as i32;
        let a = Rect::new(t.anchor.x / u, t.anchor.y / u, t.anchor.w / u as u32, t.anchor.h / u as u32);
        let (sw, sh) = (self.shell_w() as i32, self.shell_h() as i32);
        let tw = canvas.measure_text_px(&t.text, 13).min(sw - 24);
        let (bw, bh) = (tw + 20, 26);
        let x = (a.x + a.w as i32 / 2 - bw / 2).clamp(6, (sw - bw - 6).max(6));
        let y = if t.above { a.y - bh - 8 } else { a.y + a.h as i32 + 6 };
        let y = y.clamp(4, (sh - bh - 4).max(4));
        canvas.soft_shadow_round(x, y, bw as u32, bh as u32, 8, 2, 10, 0x22);
        canvas.fill_round_rect_aa(x, y, bw as u32, bh as u32, 8, if palette::is_dark() { 0x3A3E4B } else { 0x2B2D3A });
        let text = super::shell_ext::ellipsize_px(canvas, &t.text, 13, bw - 20);
        canvas.draw_text_px(x + 10, y + 5, &text, if palette::is_dark() { 0xE8EAF1 } else { 0xFFFFFF }, 13);
    }

    // ── Client input plumbing ────────────────────────────────────────────────

    /// Forward an idle hover MOVE to the decorated client window under the
    /// pointer (≈30 Hz max; the latest position is retried next frame), and a
    /// final out-of-bounds MOVE when the pointer leaves it so the client can
    /// clear its hover state.
    pub(super) fn forward_hover(&mut self, mx: i32, my: i32) {
        const HOVER_MIN_MS: i64 = 33;
        let target = self.window_at(mx, my).and_then(|i| {
            let win = &self.windows[i];
            let in_content = my >= win.rect.y + title_h() as i32;
            if win.borderless || !in_content || !self.is_external(win.id) || self.has_modal_child(win.id) {
                return None;
            }
            Some((win.id, mx - (win.rect.x + BORDER_W), my - (win.rect.y + title_h() as i32)))
        });
        match target {
            Some((wid, x, y)) => {
                if self.hover_wid != 0 && self.hover_wid != wid {
                    self.send_hover_leave();
                }
                if self.hover_wid == wid && self.hover_pos == (x, y) {
                    return;
                }
                let now = now_ms();
                if self.hover_wid == wid && now - self.hover_ms < HOVER_MIN_MS {
                    return; // rate-limited; retried next frame (position differs)
                }
                if let Some(pid) = self.external_pid(wid) {
                    let _ = sys::msgsend(pid, wsproto::mouse(wsproto::MOUSE_MOVE, wid, x as i16, y as i16, 0).as_slice());
                }
                self.hover_wid = wid;
                self.hover_pos = (x, y);
                self.hover_ms = now;
            }
            None => self.send_hover_leave(),
        }
    }

    fn send_hover_leave(&mut self) {
        let wid = core::mem::take(&mut self.hover_wid);
        if wid == 0 {
            return;
        }
        if let Some(pid) = self.external_pid(wid) {
            let _ = sys::msgsend(pid, wsproto::mouse(wsproto::MOUSE_MOVE, wid, -1, -1, 0).as_slice());
        }
    }

    /// Re-adopt clients after a compositor restart: ask every surviving GUI
    /// client (processes under /Applications, the greeter) to re-REGISTER its
    /// windows (`wsproto::RECONNECT`, handled inside the client library).
    /// Returns how many app processes were asked.
    pub fn broadcast_reconnect(&self) -> usize {
        let me = sys::getpid() as u64;
        let mut info = sys::ProcInfo::zeroed();
        let mut asked = 0;
        let mut i = 0u64;
        while i < 1024 && sys::procinfo(i, &mut info) == 1 {
            i += 1;
            if info.pid == me || info.pid == 0 {
                continue;
            }
            let end = info.name.iter().position(|&c| c == 0).unwrap_or(info.name.len());
            let name = &info.name[..end];
            let lower: Vec<u8> = name.iter().map(|c| c.to_ascii_lowercase()).collect();
            let app = lower.windows(14).any(|w| w == b"/applications/");
            let greeter = lower.windows(7).any(|w| w == b"greeter");
            if app || greeter {
                let _ = sys::msgsend(info.pid, wsproto::reconnect().as_slice());
                if app {
                    asked += 1;
                }
            }
        }
        asked
    }

    // ── Display mode / UI scale ──────────────────────────────────────────────

    /// Recompute the effective shell UI scale for a `w`×`h` screen from
    /// `DesktopConfig::ui_scale` (200 % → 2×, only if the logical desktop stays
    /// ≥ 960×540). Returns true if it changed (a full redraw is queued).
    pub(super) fn refresh_ui_scale(&mut self, w: u32, h: u32) -> bool {
        let want = if DesktopConfig::load().ui_scale >= 200 { 2 } else { 1 };
        let eff = if want == 2 && w / 2 >= 960 && h / 2 >= 540 { 2 } else { 1 };
        if eff == ui() {
            return false;
        }
        UI_SCALE.store(eff, core::sync::atomic::Ordering::Relaxed);
        sys::debug(alloc::format!("[compositor] shell UI scale {}x", eff).as_bytes());
        self.launcher_blur = Vec::new();
        self.tooltip = None;
        self.menu = None;
        self.full_redraw = true;
        true
    }

    /// The screen changed to `w`×`h` (display mode switch): reload the
    /// wallpaper at the new size, re-fit maximized/fullscreen/snapped windows,
    /// clamp the rest into the new work area (shrinking them if needed and
    /// telling clients to re-render), and re-lay-out the shelf.
    pub fn on_display_changed(&mut self, w: u32, h: u32) {
        let (ow, oh) = (self.screen_w, self.screen_h);
        self.screen_w = w;
        self.screen_h = h;
        self.refresh_ui_scale(w, h);
        self.on_desktop_resized();
        let old_area = Self::work_area(ow.max(1), oh.max(1));
        let area = Self::work_area(w, h);
        let old_left = Self::half_rect(ow.max(1), oh.max(1), false);
        let old_right = Self::half_rect(ow.max(1), oh.max(1), true);
        for i in 0..self.windows.len() {
            let id = self.windows[i].id;
            let before = self.windows[i].rect;
            {
                let win = &mut self.windows[i];
                if win.fullscreen || (win.borderless && !win.fullscreen) {
                    // Fullscreen apps and the login overlay cover the screen.
                    win.rect = Rect::new(0, 0, w, h);
                } else if win.state == WinState::Maximized {
                    win.rect = if win.rect == old_left {
                        Self::half_rect(w, h, false)
                    } else if win.rect == old_right {
                        Self::half_rect(w, h, true)
                    } else {
                        let _ = old_area;
                        area
                    };
                    let rw = win.restore.w.min(area.w);
                    let rh = win.restore.h.min(area.h);
                    win.restore = Rect::new(
                        win.restore.x.clamp(area.x, (area.x + area.w as i32 - rw as i32).max(area.x)),
                        win.restore.y.clamp(area.y, (area.y + area.h as i32 - rh as i32).max(area.y)),
                        rw,
                        rh,
                    );
                } else {
                    let nw = win.rect.w.min(area.w);
                    let nh = win.rect.h.min(area.h);
                    let x = win.rect.x.clamp(area.x, (area.x + area.w as i32 - nw as i32).max(area.x));
                    let y = win.rect.y.clamp(area.y, (area.y + area.h as i32 - nh as i32).max(area.y));
                    win.rect = Rect::new(x, y, nw, nh);
                }
                win.mark_dirty();
            }
            let after = self.windows[i].rect;
            if (after.w != before.w || after.h != before.h) && self.is_external(id) {
                self.resize_external(id);
            }
        }
        self.launcher_blur = Vec::new();
        self.snap_preview = None;
        self.grab = None;
        self.menu = None;
        self.tooltip = None;
        self.load_wallpaper();
        self.full_redraw = true;
        sys::debug(alloc::format!("[compositor] display changed {}x{} -> {}x{}; desktop re-laid-out", ow, oh, w, h).as_bytes());
    }
}
