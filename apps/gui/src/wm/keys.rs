//! Keyboard shortcuts and the window-management verbs they drive.
//!
//! The compositor drains `sys::kbd_events` (key down/up + modifiers + the bytes
//! the key types) and hands each event to `feed_key_event`, which intercepts the
//! global shortcuts BEFORE the bytes reach the focused window:
//!
//! | Shortcut                    | Action                                        |
//! |-----------------------------|-----------------------------------------------|
//! | Alt+Tab / Alt+Shift+Tab     | window switcher (release Alt to pick)         |
//! | Super (tap) / Ctrl+Esc      | toggle the app launcher                       |
//! | Alt+F4                      | close the focused window                      |
//! | Super+Up / Super+Down       | maximize / restore (or minimize)              |
//! | Super+Left / Super+Right    | snap to the left / right half                 |
//! | F11                         | toggle fullscreen                             |
//! | Super+1..4                  | switch virtual desktop                        |
//! | Super+Shift+1..4            | move the focused window to desktop N          |
//! | Ctrl+Alt+Left / Right       | previous / next desktop                       |
//! | Print Screen                | full-screen capture, saved + copied (toast)   |
//! | Shift+Print                 | capture an area (drag a rectangle)            |
//! | Alt+Print                   | capture the focused window                    |
//! | Super+Shift+S               | the capture toolbar (screen / area / window)  |
//! | Ctrl+Alt+Backspace          | restart the display server ("zap"); apps are  |
//! |                             | re-adopted by the new compositor (B-4)        |
//!
//! Also here: stacking order (always-on-top), workspace visibility, window
//! snapping/fullscreen, and the overlays they draw (switcher, snap preview,
//! desktop toast).

use alloc::string::String;
use alloc::vec::Vec;

use mikro_abi::{
    KeyEvent, KEY_0, KEY_ALT, KEY_ALTGR, KEY_BACKSPACE, KEY_CTRL, KEY_DOWN, KEY_ENTER, KEY_ESC, KEY_F11, KEY_F4, KEY_LEFT,
    KEY_PRINT, KEY_RIGHT, KEY_SHIFT, KEY_SUPER, KEY_TAB, KEY_UP, KMOD_ALT, KMOD_CTRL, KMOD_SHIFT, KMOD_SUPER,
};

use crate::canvas::Canvas;
use crate::widget::Rect;

use super::pen::Pen;
use super::render::text_at;
use super::*;

/// Frames the "Desktop N" toast stays up after a workspace switch.
const WS_FLASH_FRAMES: i32 = 70;
const SWITCHER_ROW_H: i32 = 40;
const SWITCHER_W: i32 = 440;

impl WindowManager {
    // ── Visibility / stacking ────────────────────────────────────────────────

    /// The full-screen login greeter (borderless, but not a fullscreened app).
    pub(super) fn is_login_overlay(&self, i: usize) -> bool {
        self.windows[i].borderless && !self.windows[i].fullscreen
    }

    /// Whether window `i` belongs to the desktop being shown (the login overlay
    /// belongs to every desktop).
    pub(super) fn on_current_workspace(&self, i: usize) -> bool {
        self.windows[i].workspace == self.workspace || self.is_login_overlay(i)
    }

    /// Whether window `i` is on screen right now: not minimized and on the
    /// current desktop.
    pub(super) fn is_shown(&self, i: usize) -> bool {
        self.windows[i].state != WinState::Minimized && self.on_current_workspace(i)
    }

    /// Shown windows in compositing order (bottom → top): normal windows, then
    /// always-on-top ones, then a focused fullscreen window, then the login
    /// overlay. Hit-testing walks this in reverse so clicks land on what is
    /// actually drawn on top.
    pub(super) fn paint_order(&self) -> Vec<usize> {
        let focus = self.focused_idx();
        let layer = |i: usize| -> u8 {
            if self.is_login_overlay(i) {
                3
            } else if self.windows[i].fullscreen && Some(i) == focus {
                2
            } else if self.windows[i].topmost {
                1
            } else {
                0
            }
        };
        let mut out = Vec::with_capacity(self.windows.len());
        for l in 0..4u8 {
            for i in 0..self.windows.len() {
                if self.is_shown(i) && layer(i) == l {
                    out.push(i);
                }
            }
        }
        out
    }

    /// Topmost shown window under the pointer (in paint order).
    pub(super) fn window_at(&self, mx: i32, my: i32) -> Option<usize> {
        self.paint_order().into_iter().rev().find(|&i| self.windows[i].rect.contains(mx, my))
    }

    /// True once after a change that needs a full recompose (a shortcut moved,
    /// hid or restacked windows) — consumed by the compositor loop.
    pub fn take_full_redraw(&mut self) -> bool {
        core::mem::take(&mut self.full_redraw)
    }

    /// Extra damage a drag produced outside the dragged window (the snap
    /// preview appearing/vanishing) — the compositor unions it into the
    /// clipped drag repaint.
    pub fn take_extra_damage(&mut self) -> Option<Rect> {
        self.extra_damage.take()
    }

    pub(super) fn add_extra_damage(&mut self, r: Rect) {
        self.extra_damage = Some(match self.extra_damage {
            Some(d) => d.union(r),
            None => r,
        });
    }

    // ── Snapping / fullscreen ────────────────────────────────────────────────

    /// Left (`right == false`) or right half of the work area.
    pub(super) fn half_rect(w: u32, h: u32, right: bool) -> Rect {
        let a = Self::work_area(w, h);
        let lw = a.w / 2;
        if right {
            Rect::new(a.x + lw as i32, a.y, a.w - lw, a.h)
        } else {
            Rect::new(a.x, a.y, lw, a.h)
        }
    }

    /// The drag-to-edge snap target for a pointer at (mx, my), if any: top edge
    /// → maximize, left/right edge → that half.
    pub(super) fn snap_target(mx: i32, my: i32, w: u32, h: u32) -> Option<Rect> {
        if my <= MENU_H as i32 {
            Some(Self::work_area(w, h))
        } else if mx <= 1 {
            Some(Self::half_rect(w, h, false))
        } else if mx >= w as i32 - 2 {
            Some(Self::half_rect(w, h, true))
        } else {
            None
        }
    }

    /// Snap window `i` to `target` (maximized or a half). The pre-snap geometry
    /// is kept so restore / a title drag returns to it.
    pub(super) fn snap_to(&mut self, i: usize, target: Rect) {
        let target = self.fit_to_surface(i, target);
        let win = &mut self.windows[i];
        if !win.resizable || win.borderless {
            return;
        }
        if win.state == WinState::Normal {
            win.restore = win.rect;
        }
        win.rect = target;
        win.state = WinState::Maximized;
        let id = win.id;
        if self.is_external(id) {
            self.resize_external(id);
        }
        self.windows[i].mark_dirty();
        self.full_redraw = true;
    }

    /// Return a maximized/snapped window to its saved geometry.
    pub(super) fn unsnap(&mut self, i: usize) {
        let win = &mut self.windows[i];
        if win.state != WinState::Maximized {
            return;
        }
        win.rect = win.restore;
        win.state = WinState::Normal;
        let id = win.id;
        if self.is_external(id) {
            self.resize_external(id);
        }
        self.windows[i].mark_dirty();
        self.full_redraw = true;
    }

    /// F11: chromeless, whole-screen, shelf hidden — or back to the saved
    /// geometry. Uses the borderless paint/input path (content = window rect).
    pub(super) fn toggle_fullscreen(&mut self, i: usize, w: u32, h: u32) {
        let win = &mut self.windows[i];
        if win.fullscreen {
            let (r, st) = win.fs_restore;
            win.rect = r;
            win.state = st;
            win.borderless = false;
            win.fullscreen = false;
        } else {
            // Fixed-size windows can't grow, and the login overlay is already
            // full-screen.
            if !win.resizable || win.borderless {
                return;
            }
            win.fs_restore = (win.rect, win.state);
            win.rect = Rect::new(0, 0, w, h);
            win.state = WinState::Maximized;
            win.borderless = true;
            win.fullscreen = true;
        }
        let id = self.windows[i].id;
        if self.is_external(id) {
            self.resize_external(id);
        }
        self.windows[i].mark_dirty();
        self.grab = None;
        self.raise(i);
        self.full_redraw = true;
    }

    // ── Virtual desktops ─────────────────────────────────────────────────────

    pub(super) fn switch_workspace(&mut self, k: u8) {
        if k >= N_WORKSPACES || k == self.workspace {
            return;
        }
        self.workspace = k;
        self.switcher = None;
        self.snap_preview = None;
        self.grab = None;
        self.menu = None;
        self.tray_panel = TrayPanel::None;
        self.ws_flash = WS_FLASH_FRAMES;
        self.full_redraw = true;
    }

    pub(super) fn move_to_workspace(&mut self, i: usize, k: u8) {
        if k >= N_WORKSPACES || self.is_login_overlay(i) {
            return;
        }
        self.windows[i].workspace = k;
        self.full_redraw = true;
    }

    /// The current virtual desktop (0-based).
    pub fn current_workspace(&self) -> u8 {
        self.workspace
    }

    /// Screen rect of the "Desktop N" toast (centred, above the shelf).
    pub(super) fn ws_toast_rect(w: u32, h: u32) -> Rect {
        let (tw, th) = (220, 64);
        Rect::new((w as i32 - tw) / 2, h as i32 - DOCK_H as i32 - th - 24, tw as u32, th as u32)
    }

    // ── Keyboard ─────────────────────────────────────────────────────────────

    pub(super) fn toggle_launcher(&mut self) {
        self.start_open = !self.start_open;
        self.launcher_clear();
        self.launcher_scroll = 0;
        self.launcher_setting_hover = None;
        self.menu = None;
        self.tray_panel = TrayPanel::None;
        self.switcher = None;
        self.full_redraw = true;
    }

    /// Alt+F4: ask the focused window to close (clients get CLOSEREQ so they
    /// can flush; in-process windows animate out).
    fn close_focused(&mut self) {
        let Some(i) = self.focused_idx() else { return };
        if self.is_login_overlay(i) || !self.windows[i].closable {
            return;
        }
        let wid = self.windows[i].id;
        if let Some(pid) = self.external_pid(wid) {
            let _ = sys::msgsend(pid, wsproto::closereq(wid).as_slice());
            return;
        }
        self.windows[i].anim = Anim::start(anim_frames(ANIM_CLOSE), Easing::EaseOutCubic);
        self.windows[i].anim_kind = AnimKind::Close;
        self.grab = None;
        self.full_redraw = true;
    }

    fn open_switcher(&mut self, back: bool) {
        // Most-recently-used first = top of the stacking order first.
        let ids: Vec<u32> = (0..self.windows.len())
            .rev()
            .filter(|&i| self.on_current_workspace(i) && !self.is_login_overlay(i) && self.windows[i].anim_kind != AnimKind::Close)
            .map(|i| self.windows[i].id)
            .collect();
        if ids.is_empty() {
            return;
        }
        let n = ids.len();
        let sel = if n == 1 { 0 } else if back { n - 1 } else { 1 };
        self.switcher = Some(Switcher { ids, sel });
        self.start_open = false;
        self.menu = None;
        self.tray_panel = TrayPanel::None;
        self.full_redraw = true;
    }

    fn commit_switcher(&mut self) {
        let Some(sw) = self.switcher.take() else { return };
        self.full_redraw = true;
        let Some(&id) = sw.ids.get(sw.sel) else { return };
        if let Some(i) = self.windows.iter().position(|w| w.id == id) {
            if self.windows[i].state == WinState::Minimized {
                self.restore_window(i);
            } else {
                self.raise(i);
            }
        }
    }

    /// Route one keyboard event: global shortcuts first, then the typed bytes
    /// to the focused window / launcher (via `feed_key`). Returns true if the
    /// screen needs repainting.
    pub fn feed_key_event(&mut self, ev: &KeyEvent) -> bool {
        let prev = self.kmods;
        self.kmods = ev.mods;
        let down = ev.down();
        let code = ev.code;
        let alt = ev.mods & KMOD_ALT != 0;
        let ctrl = ev.mods & KMOD_CTRL != 0;
        let shift = ev.mods & KMOD_SHIFT != 0;
        let sup = ev.mods & KMOD_SUPER != 0;
        let is_modifier = matches!(code, KEY_SHIFT | KEY_CTRL | KEY_ALT | KEY_ALTGR | KEY_SUPER);

        // Sleep (screen off): any key press wakes the screen and is swallowed.
        if self.asleep {
            if down {
                self.asleep = false;
                self.full_redraw = true;
                return true;
            }
            return false;
        }

        // Login / lock screen up: it gets every key verbatim — no shell
        // shortcuts (Super launcher, Alt+Tab, Alt+F4, desktops) behind the lock.
        if !self.logged_in || self.windows.iter().enumerate().any(|(i, _)| self.is_login_overlay(i) && self.is_shown(i)) {
            self.switcher = None;
            self.super_alone = false;
            return if down { self.feed_bytes(ev) } else { self.feed_key_up(ev) };
        }

        // Log Out / Restart / Shut Down pending: Esc cancels, Enter forces.
        if down && self.session_end.is_some() && self.session_key(code) {
            return true;
        }

        // Esc cancels a timed capture.
        if down && code == KEY_ESC && self.cancel_countdown() {
            return true;
        }
        // The capture toolbar / selection owns the keyboard while open.
        if self.capture_open() && !is_modifier {
            return self.capture_key(ev) || down;
        }

        // Releasing Alt picks the highlighted window.
        if self.switcher.is_some() && !alt {
            self.commit_switcher();
            return true;
        }

        // A lone Super tap (no other key while it was held) opens the launcher.
        if code == KEY_SUPER {
            if down {
                if prev & KMOD_SUPER == 0 {
                    self.super_alone = true;
                }
            } else if core::mem::take(&mut self.super_alone) && self.logged_in && !self.capture_open() {
                self.toggle_launcher();
                return true;
            }
            return false;
        }
        if down && !is_modifier {
            self.super_alone = false;
        }
        if !down {
            // Key-ups carry no text; only KEYEV clients (REG_KEY_EVENTS) see them.
            return self.feed_key_up(ev);
        }
        // Before login, the greeter gets every key verbatim (no shell shortcuts).
        if !self.logged_in || self.windows.iter().enumerate().any(|(i, _)| self.is_login_overlay(i) && self.is_shown(i)) {
            return self.feed_bytes(ev);
        }
        let (w, h) = (self.screen_w, self.screen_h);

        if self.drag_drop.is_some() {
            if code == KEY_ESC {
                self.dnd_cancel();
            }
            return true;
        }

        // The desktop has focus (icons selected / renaming / editing the note)
        // — unless the launcher is open: it overlays the desktop and owns
        // the keyboard (typing searches, Esc closes it).
        if self.desk.focus && !self.start_open && self.switcher.is_none() && self.desk_key(ev) {
            return true;
        }

        // Switcher open: Tab / arrows move, Enter picks, Esc cancels.
        if let Some(sw) = &mut self.switcher {
            let n = sw.ids.len().max(1);
            // The reading direction's "forward" arrow (← in RTL) goes to the next.
            let (fwd, back) = if is_rtl() { (KEY_LEFT, KEY_RIGHT) } else { (KEY_RIGHT, KEY_LEFT) };
            match code {
                KEY_TAB if shift => sw.sel = (sw.sel + n - 1) % n,
                KEY_TAB | KEY_DOWN => sw.sel = (sw.sel + 1) % n,
                c if c == fwd => sw.sel = (sw.sel + 1) % n,
                KEY_UP => sw.sel = (sw.sel + n - 1) % n,
                c if c == back => sw.sel = (sw.sel + n - 1) % n,
                KEY_ENTER => self.commit_switcher(),
                KEY_ESC => self.switcher = None,
                _ => {}
            }
            self.full_redraw = true;
            return true;
        }

        // Print Screen: the whole screen (saved + copied); Shift: an area;
        // Alt: the focused window. Super+Shift+S: the capture toolbar.
        if code == KEY_PRINT {
            if shift {
                self.open_capture(super::capture::CapMode::Area);
            } else if alt {
                self.capture_focused_window();
            } else {
                self.request_screenshot();
            }
            return true;
        }
        if sup && shift && !ctrl && !alt && code == b'S' {
            self.open_capture(super::capture::CapMode::Area);
            return true;
        }
        if alt && !ctrl && code == KEY_TAB {
            self.open_switcher(shift);
            return true;
        }
        if alt && !ctrl && code == KEY_F4 {
            self.close_focused();
            return true;
        }
        if ctrl && alt && code == KEY_BACKSPACE {
            // X11-style "zap": restart the compositor. serviced restarts it
            // (OnFailure) and the client library re-registers every surviving
            // app window with the new instance.
            sys::debug(b"[compositor] Ctrl+Alt+Backspace: restarting the display server");
            self.restart_requested = true;
            return true;
        }
        if ctrl && !alt && code == KEY_ESC {
            self.toggle_launcher();
            return true;
        }
        if code == KEY_F11 && !alt && !ctrl && !sup {
            if let Some(i) = self.focused_idx() {
                self.toggle_fullscreen(i, w, h);
            }
            return true;
        }
        if ctrl && alt && (code == KEY_LEFT || code == KEY_RIGHT) {
            // Desktops are laid out right-to-left in RTL (see the dock dots).
            let k = if (code == KEY_LEFT) != is_rtl() {
                (self.workspace + N_WORKSPACES - 1) % N_WORKSPACES
            } else {
                (self.workspace + 1) % N_WORKSPACES
            };
            self.switch_workspace(k);
            return true;
        }
        if sup {
            let focus = self.focused_idx().filter(|&i| !self.windows[i].fullscreen);
            match code {
                KEY_UP => {
                    if let Some(i) = focus {
                        self.snap_to(i, Self::work_area(w, h));
                    }
                }
                KEY_DOWN => {
                    if let Some(i) = focus {
                        if self.windows[i].state == WinState::Maximized {
                            self.unsnap(i);
                        } else {
                            self.windows[i].anim = Anim::start(anim_frames(ANIM_MIN), Easing::EaseInOutQuad);
                            self.windows[i].anim_kind = AnimKind::Minimize;
                            self.full_redraw = true;
                        }
                    }
                }
                KEY_LEFT | KEY_RIGHT => {
                    if let Some(i) = focus {
                        let target = Self::half_rect(w, h, code == KEY_RIGHT);
                        if self.windows[i].rect == target {
                            self.unsnap(i);
                        } else {
                            self.snap_to(i, target);
                        }
                    }
                }
                c if c > KEY_0 && c <= KEY_0 + N_WORKSPACES => {
                    let k = c - KEY_0 - 1;
                    if shift {
                        if let Some(i) = self.focused_idx() {
                            self.move_to_workspace(i, k);
                        }
                    } else {
                        self.switch_workspace(k);
                    }
                }
                _ => {}
            }
            // Every Super chord is the shell's; none leak to the app.
            return true;
        }
        self.feed_bytes(ev)
    }

    /// The focused external window, if it asked for KEYEV (REG_KEY_EVENTS)
    /// and isn't blocked by a modal dialog: (window id, client pid).
    fn keyev_target(&self) -> Option<(u32, u64)> {
        let i = self.focused_idx()?;
        let wid = self.windows[i].id;
        let e = self.externals.iter().find(|e| e.id == wid && e.key_events)?;
        if self.has_modal_child(wid) {
            return None;
        }
        Some((wid, e.pid))
    }

    /// A key-up: forwarded only to KEYEV clients (the legacy byte stream has
    /// no key-ups).
    fn feed_key_up(&mut self, ev: &KeyEvent) -> bool {
        if self.start_open {
            return false;
        }
        if let Some((wid, pid)) = self.keyev_target() {
            let _ = sys::msgsend(pid, wsproto::keyev(wid, ev).as_slice());
        }
        false
    }

    /// The legacy byte path: what the key types goes to the focused window.
    /// KEYEV clients get the whole event instead (code, key-down, mods, char).
    /// The launcher takes the decoded character, so any UTF-8 text (é, ß, ع…)
    /// can be searched, not just ASCII.
    fn feed_bytes(&mut self, ev: &KeyEvent) -> bool {
        if self.start_open {
            if self.launcher_key_event(ev) {
                return true;
            }
        } else if let Some((wid, pid)) = self.keyev_target() {
            let _ = sys::msgsend(pid, wsproto::keyev(wid, ev).as_slice());
            return false; // the client repaints by COMMITting its surface
        }
        let mut dirty = false;
        for &b in ev.text() {
            if self.feed_key(b) {
                dirty = true;
            }
        }
        dirty
    }

    // ── Overlays ─────────────────────────────────────────────────────────────

    /// The translucent drag-to-edge snap target.
    pub(super) fn draw_snap_preview(&self, canvas: &mut Canvas) {
        if let Some(r) = self.snap_preview {
            let r = Rect::new(r.x + 6, r.y + 6, r.w.saturating_sub(12), r.h.saturating_sub(12));
            canvas.fill_round_rect_blend(r.x, r.y, r.w, r.h, WIN_RADIUS, 0x38000000 | (accent() & 0xFFFFFF));
            canvas.stroke_round_rect_aa(r.x, r.y, r.w, r.h, WIN_RADIUS, accent());
        }
    }

    /// Alt+Tab card: one row per window (icon + title), the pick highlighted.
    pub(super) fn draw_switcher(&self, canvas: &mut Canvas, w: u32, h: u32) {
        let Some(sw) = &self.switcher else { return };
        let n = sw.ids.len() as i32;
        let cw = SWITCHER_W.min(w as i32 - 40);
        let ch = 52 + n * SWITCHER_ROW_H + 12;
        let x = (w as i32 - cw) / 2;
        let y = ((h as i32 - ch) / 2).max(12);
        canvas.soft_shadow_round(x, y, cw as u32, ch as u32, 14, 6, 24, 0x30);
        canvas.fill_round_rect_blend(x, y, cw as u32, ch as u32, 14, PANEL_GLASS());
        let card = Rect::new(x, y, cw as u32, ch as u32);
        text_at(canvas, card, x + 20, y + 16, tr("shell.switch_windows"), SHELF_DIM(), 2);
        for (k, id) in sw.ids.iter().enumerate() {
            let Some(win) = self.windows.iter().find(|w| w.id == *id) else { continue };
            let ry = y + 48 + k as i32 * SWITCHER_ROW_H;
            let sel = k == sw.sel;
            if sel {
                canvas.fill_round_rect_blend(x + 8, ry, (cw - 16) as u32, (SWITCHER_ROW_H - 4) as u32, 9, 0xD0000000 | (accent() & 0xFFFFFF));
            }
            let fg = if sel { 0xFFFFFF } else { SHELF_TEXT() };
            {
                let glyph = self.icons.as_ref().and_then(|set| set.app(win.icon));
                let mut pen = Pen { c: &mut *canvas, s: 1, ox: 0, oy: 0 };
                let ty = ry + (SWITCHER_ROW_H - 4 - 28) / 2;
                // Icon on the leading side (the right in RTL).
                let tx = mirror_x(x + 17, 28, x, cw);
                pen.app_tile(tx, ty, 28, win.accent);
                pen.app_glyph(glyph, tx + 5, ty + 5, 18, 0xFFFFFF, win.icon);
            }
            let mut label = String::from(display_title(&win.title));
            if win.state == WinState::Minimized {
                label.push_str("  ");
                label.push_str(tr("shell.minimized_suffix"));
            }
            let label = canvas.fit_text(&label, 2, cw - 54 - 16);
            text_at(canvas, card, x + 54, ry + (SWITCHER_ROW_H - 4 - 16) / 2, &label, fg, 2);
        }
    }

    /// "Desktop N" toast after a workspace switch, with one dot per desktop.
    pub(super) fn draw_ws_toast(&self, canvas: &mut Canvas, w: u32, h: u32) {
        if self.ws_flash <= 0 {
            return;
        }
        let r = Self::ws_toast_rect(w, h);
        canvas.soft_shadow_round(r.x, r.y, r.w, r.h, 14, 4, 18, 0x28);
        canvas.fill_round_rect_blend(r.x, r.y, r.w, r.h, 14, PANEL_GLASS());
        let ws = self.workspace.min(N_WORKSPACES - 1);
        let label = trf("shell.desktop_n", &super::render::num(ws as i64 + 1));
        let tw = canvas.measure_text(&label, 2);
        canvas.draw_text(r.x + (r.w as i32 - tw) / 2, r.y + 12, &label, SHELF_TEXT(), None, 2);
        let dots_w = N_WORKSPACES as i32 * 14;
        let dx = r.x + (r.w as i32 - dots_w) / 2 + 7;
        for k in 0..N_WORKSPACES {
            let col = if k == self.workspace { accent() } else { SHELF_DIM() };
            // Desktop 1 is the leading dot (rightmost in RTL), as in the dock.
            let pos = if is_rtl() { N_WORKSPACES - 1 - k } else { k };
            canvas.fill_round_rect_aa(dx + pos as i32 * 14 - 4, r.y + 44, 8, 8, 4, col);
        }
    }
}
