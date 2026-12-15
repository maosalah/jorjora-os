//! WindowManager input handling: the mouse-event dispatcher (`on_mouse`) and
//! the keyboard/launcher/window-manipulation helpers it drives. A second
//! `impl WindowManager` block; helpers also called from wm/mod.rs are pub(super).

use crate::widget::{EventCtx, Rect, WidgetEvent};

use super::*;

impl WindowManager {
    pub(super) fn launcher_key(&mut self, b: u8) -> bool {
        match b {
            0x1b => {
                // Escape: close.
                self.start_open = false;
                self.launcher_clear();
            }
            b'\n' | b'\r' => {
                // Enter: launch the first app match, else open the first
                // matching Settings page.
                if let Some(&ai) = self.launcher_apps().first() {
                    self.start_open = false;
                    self.launcher_clear();
                    self.spawn_window_for(ai, self.screen_w, self.screen_h);
                } else if let Some(&k) = self.launcher_settings().first() {
                    self.open_setting_result(k);
                }
            }
            8 | 127 => {
                self.launcher_edit.borrow_mut().backspace(false);
                self.launcher_query = self.launcher_edit.borrow().text.clone();
            }
            0x20..=0x7e => self.launcher_char(b as char),
            _ => {}
        }
        self.launcher_hover = None;
        self.launcher_setting_hover = None;
        true
    }

    /// Empty the launcher search (field + filter).
    pub(super) fn launcher_clear(&mut self) {
        self.launcher_query.clear();
        self.launcher_edit.borrow_mut().clear();
    }

    /// A key while the launcher is open: edits the search field (caret,
    /// selection, clipboard, undo); Enter launches, Esc closes.
    pub(super) fn launcher_key_event(&mut self, ev: &crate::sys::KeyEvent) -> bool {
        use crate::widget::line_edit::EditResult;
        let r = self.launcher_edit.borrow_mut().key_event(ev);
        match r {
            EditResult::Submit => return self.launcher_key(b'\n'),
            EditResult::Cancel => return self.launcher_key(0x1b),
            EditResult::Ignored => return false,
            _ => {}
        }
        let text = self.launcher_edit.borrow().text.clone();
        if text != self.launcher_query {
            self.launcher_query = text;
            self.launcher_hover = None;
            self.launcher_setting_hover = None;
            self.launcher_scroll = 0;
        }
        true
    }

    /// Where the search text sits inside the launcher search box.
    pub(super) fn launcher_text_rect(w: u32) -> Rect {
        let s = Self::search_box_rect(w);
        mirror_rect(Rect::new(s.x + 46, s.y + 6, (s.w as i32 - 66).max(10) as u32, s.h - 12), s)
    }

    /// Type one (Unicode) character into the launcher search box.
    pub(super) fn launcher_char(&mut self, c: char) {
        if c.is_control() || self.launcher_query.chars().count() >= 40 {
            return;
        }
        self.launcher_edit.borrow_mut().insert_char(c);
        self.launcher_query = self.launcher_edit.borrow().text.clone();
        self.launcher_hover = None;
        self.launcher_setting_hover = None;
    }

    /// Open the Settings page behind launcher result `k` (index into
    /// `SETTINGS_PAGES`), closing the launcher.
    pub(super) fn open_setting_result(&mut self, k: usize) {
        let Some(&(_, _, tab)) = layout::SETTINGS_PAGES.get(k) else { return };
        self.start_open = false;
        self.launcher_clear();
        self.launcher_setting_hover = None;
        let (w, h) = (self.screen_w, self.screen_h);
        self.open_settings_at(tab, w, h);
        self.full_redraw = true;
    }

    pub(super) fn toggle_max(&mut self, i: usize, w: u32, h: u32) {
        if !self.windows[i].resizable {
            return; // fixed-size windows can't be maximized / fullscreen
        }
        if self.windows[i].fullscreen {
            self.toggle_fullscreen(i, w, h);
            return;
        }
        let area = self.fit_to_surface(i, Self::work_area(w, h));
        let win = &mut self.windows[i];
        if win.state == WinState::Maximized && win.rect == area {
            win.rect = win.restore;
            win.state = WinState::Normal;
        } else {
            // Normal → maximize; a half-snapped window (also Maximized, but not
            // the whole work area) grows to the full area keeping its restore.
            if win.state == WinState::Normal {
                win.restore = win.rect;
            }
            win.rect = area;
            win.state = WinState::Maximized;
        }
        // External windows must re-render their shared surface at the new size.
        let id = self.windows[i].id;
        if self.is_external(id) {
            self.resize_external(id);
        }
    }

    pub(super) fn raise(&mut self, i: usize) -> usize {
        let win = self.windows.remove(i);
        let id = win.id;
        self.windows.push(win);
        // A window's MODAL transients stay above it (in their own order), so
        // raising the parent leaves its dialog on top — and focused.
        let kids: Vec<usize> = (0..self.windows.len() - 1).filter(|&k| self.windows[k].modal && self.windows[k].parent == id).collect();
        for (n, k) in kids.iter().enumerate() {
            let w = self.windows.remove(*k - n);
            self.windows.push(w);
        }
        self.windows.len() - 1 - kids.len()
    }

    /// Taskbar app-group click: if the group is a single window, toggle it
    /// (focus / minimize / restore); if it has several, cycle focus through them.
    fn taskbar_group_click(&mut self, members: &[usize]) {
        if members.is_empty() {
            return;
        }
        let focus = self.focused_idx();
        // Single window: classic focus / minimize / restore toggle.
        if members.len() == 1 {
            let wi = members[0];
            if self.windows[wi].state == WinState::Minimized {
                self.restore_window(wi);
            } else if focus == Some(wi) {
                self.windows[wi].anim = Anim::start(anim_frames(ANIM_MIN), Easing::EaseInOutQuad);
                self.windows[wi].anim_kind = AnimKind::Minimize;
            } else {
                self.raise(wi);
            }
            return;
        }
        // Group: if the focused window is in it, cycle to the next member;
        // otherwise bring the first member forward.
        let target = match focus.and_then(|f| members.iter().position(|&m| m == f)) {
            Some(pos) => members[(pos + 1) % members.len()],
            None => members[0],
        };
        if self.windows[target].state == WinState::Minimized {
            self.restore_window(target);
        } else {
            self.raise(target);
        }
    }

    pub(super) fn restore_window(&mut self, wi: usize) {
        self.windows[wi].state = WinState::Normal;
        self.windows[wi].anim = Anim::start(anim_frames(ANIM_MIN), Easing::EaseOutCubic);
        self.windows[wi].anim_kind = AnimKind::Restore;
        self.raise(wi);
    }

    /// Handle a mouse event; returns true if the desktop needs recomposing.
    pub fn on_mouse(&mut self, ev: &EventCtx, w: u32, h: u32) -> bool {
        // Screen is asleep (Sleep overlay): a click wakes it and is swallowed.
        if self.asleep {
            if ev.pressed {
                self.asleep = false;
                return true;
            }
            return false;
        }
        // Login / lock screen up: it owns ALL pointer input. The shell chrome
        // (dock, launcher, system menu, tray, context menus, toasts) is only
        // hidden, not disabled, so without this a click where the dock would
        // be opened the launcher or Log Out / Shut Down behind the lock.
        if let Some(gi) = (0..self.windows.len()).find(|&i| self.is_login_overlay(i) && self.is_shown(i)) {
            self.start_open = false;
            self.menu = None;
            self.tray_panel = TrayPanel::None;
            let wid = self.windows[gi].id;
            if let Some(pid) = self.external_pid(wid) {
                let r = self.windows[gi].rect;
                let (rx, ry) = ((ev.mx - r.x) as i16, (ev.my - r.y) as i16);
                let buttons = if ev.left_down { wsproto::MOUSE_LEFT } else { 0 };
                let kind = if ev.pressed {
                    wsproto::MOUSE_PRESS
                } else if ev.released {
                    wsproto::MOUSE_RELEASE
                } else {
                    wsproto::MOUSE_MOVE
                };
                let _ = sys::msgsend(pid, wsproto::mouse(kind, wid, rx, ry, buttons).as_slice());
            }
            return false;
        }
        // A drag-and-drop owns the pointer until release.
        if self.drag_drop.is_some() {
            return self.dnd_mouse(ev);
        }
        // The capture toolbar / selection owns the pointer while open; the
        // post-capture thumbnail toast takes clicks on itself.
        if let Some(d) = self.capture_mouse(ev) {
            return d;
        }
        let mut dirty = false;
        // Shell chrome is laid out in LOGICAL coordinates (physical ÷ UI
        // scale); windows stay physical. `lx/ly/lw/lh` are for the former.
        let u = ui() as i32;
        let (lx, ly) = (ev.mx / u, ev.my / u);
        let (lw, lh) = (w / u as u32, h / u as u32);
        if ev.pressed || ev.right_pressed || ev.mx != self.hover_probe.0 || ev.my != self.hover_probe.1 {
            self.hover_probe = (ev.mx, ev.my);
            self.update_tooltip(ev.mx, ev.my, ev.pressed || ev.right_pressed);
        }

        // Log Out / Restart / Shut Down in progress: its card takes clicks.
        if ev.pressed && self.session_end.is_some() && self.session_click(lx, ly) {
            return true;
        }

        // Mouse wheel in the open launcher scrolls its app area.
        if ev.wheel != 0 && self.start_open && self.menu.is_none() {
            return self.launcher_wheel(lw, ev.wheel);
        }
        // Mouse wheel over the notification center scrolls its history.
        if ev.wheel != 0 && self.tray_panel == TrayPanel::Notifications {
            let p = self.tray_popup_rect(TrayPanel::Notifications, lw, lh);
            if p.contains(lx, ly) {
                self.notif_center_scroll(p, ev.wheel);
                return true;
            }
        }

        // Mouse wheel over a desktop widget (no window above it): the Notes
        // widget's list scrolls.
        if ev.wheel != 0 && !self.start_open && self.menu.is_none() && self.tray_panel == TrayPanel::None && self.window_at(ev.mx, ev.my).is_none() && self.widget_wheel(ev.mx, ev.my, ev.wheel) {
            return true;
        }

        // A click on a notification banner (dismiss / open the center).
        if ev.pressed && self.toasts_visible() && self.menu.is_none() && self.toast_click(lx, ly) {
            return true;
        }

        // A click while the Alt+Tab switcher is up dismisses it.
        if self.switcher.is_some() && (ev.pressed || ev.right_pressed) {
            self.switcher = None;
            return true;
        }

        // The fullscreen launcher owns the pointer: track the hovered tile (a
        // change repaints for the highlight) and don't let idle moves reach the
        // windows underneath. Presses fall through to the launcher click below.
        // Right-click on a launcher tile: pin / unpin menu (launcher stays open).
        if self.start_open && ev.right_pressed && self.menu.is_none() {
            if let Some(ai) = self.launcher_tile_at(lx, ly, lw) {
                self.open_launcher_menu(lx, ly, ai);
                return true;
            }
        }
        // Dragging in the launcher search field selects text.
        if self.start_open && self.launcher_edit.borrow().is_dragging() {
            if ev.left_down {
                return self.launcher_edit.borrow_mut().drag(lx, ly);
            }
            self.launcher_edit.borrow_mut().release();
            return true;
        }
        if self.start_open && self.menu.is_none() {
            let (tiles, _) = self.launcher_layout(lw);
            let (band_t, band_b) = Self::launcher_band(lh);
            let in_band = ly >= band_t && ly < band_b;
            let hov = if in_band { tiles.iter().position(|(_, r)| r.contains(lx, ly)) } else { None };
            if hov != self.launcher_hover {
                self.launcher_hover = hov;
                dirty = true;
            }
            let shov = self.launcher_setting_at(lx, ly, lw);
            if shov != self.launcher_setting_hover {
                self.launcher_setting_hover = shov;
                dirty = true;
            }
            if !ev.pressed {
                return dirty;
            }
        }

        // A desktop drag (icons, rubber band, widget) owns the pointer until release.
        if self.desk.drag.is_some() && (ev.left_down || ev.released) {
            return self.desk_drag_event(ev);
        }

        // Continue an in-progress grab while the button is held.
        if ev.left_down {
            if let (Some(grab), Some(i)) = (self.grab, self.focused_idx()) {
                match grab {
                    Grab::Move(dx, dy) => {
                        let win = &mut self.windows[i];
                        let nx = (ev.mx - dx).clamp(-(win.rect.w as i32) + 80, w as i32 - 80);
                        let ny = (ev.my - dy).clamp(MENU_H as i32, h as i32 - dock_band() as i32 - 12);
                        if nx != win.rect.x || ny != win.rect.y {
                            win.rect.x = nx;
                            win.rect.y = ny;
                            dirty = true;
                        }
                        // Drag-to-edge snapping: show where the window will land.
                        let resizable = win.resizable;
                        let snap = if resizable { Self::snap_target(ev.mx, ev.my, w, h) } else { None };
                        if snap != self.snap_preview {
                            if let Some(old) = self.snap_preview {
                                self.add_extra_damage(old);
                            }
                            if let Some(new) = snap {
                                self.add_extra_damage(new);
                            }
                            self.snap_preview = snap;
                            dirty = true;
                        }
                    }
                    Grab::Resize { l, r, t, b, orect, sx, sy } => {
                        let (ddx, ddy) = (ev.mx - sx, ev.my - sy);
                        let mut nr = orect;
                        if r {
                            nr.w = (orect.w as i32 + ddx).clamp(MIN_W as i32, w as i32) as u32;
                        }
                        if b {
                            nr.h = (orect.h as i32 + ddy).clamp(MIN_H as i32, h as i32) as u32;
                        }
                        if l {
                            let new_w = (orect.w as i32 - ddx).max(MIN_W as i32);
                            nr.x = orect.x + (orect.w as i32 - new_w);
                            nr.w = new_w as u32;
                        }
                        if t {
                            // Top edge: the bottom stays put; never above the work
                            // area (the title bar must stay reachable).
                            let bottom = orect.y + orect.h as i32;
                            let ny = (orect.y + ddy).clamp(MENU_H as i32, bottom - MIN_H as i32);
                            nr.y = ny;
                            nr.h = (bottom - ny) as u32;
                        }
                        // Not past what the client's surface can show; the
                        // dragged edge gives way, the opposite edge stays put.
                        let fit = self.fit_to_surface(i, nr);
                        if fit.w < nr.w {
                            if l {
                                nr.x += (nr.w - fit.w) as i32;
                            }
                            nr.w = fit.w;
                        }
                        if fit.h < nr.h {
                            if t {
                                nr.y += (nr.h - fit.h) as i32;
                            }
                            nr.h = fit.h;
                        }
                        let win = &mut self.windows[i];
                        if nr != win.rect {
                            win.rect = nr;
                            dirty = true;
                        }
                    }
                }
            }
        }
        if ev.released {
            // A resize just ended on an external window → have its client re-render
            // at the final size (we don't spam RESIZE during the live drag).
            if matches!(self.grab, Some(Grab::Resize { .. })) {
                if let Some(i) = self.focused_idx() {
                    let id = self.windows[i].id;
                    if self.is_external(id) {
                        self.resize_external(id);
                        dirty = true;
                    }
                }
            }
            // A move/resize ended: remember where this app likes its window
            // (snapping below leaves the window Maximized, which isn't saved).
            if self.grab.is_some() && self.snap_preview.is_none() {
                if let Some(i) = self.focused_idx() {
                    self.remember_geometry(i);
                }
            }
            // A move dropped on a screen edge snaps (half / maximize).
            if matches!(self.grab, Some(Grab::Move(..))) {
                if let Some(target) = self.snap_preview.take() {
                    if let Some(i) = self.focused_idx() {
                        self.snap_to(i, target);
                    }
                    dirty = true;
                }
            }
            self.snap_preview = None;
            self.grab = None;
        }

        // Volume slider drag (volume popup). Persisted only once the drag ends
        // (not per intermediate pixel) — a drag can fire this dozens of times,
        // and the on-disk value only matters once the user settles on one.
        if self.vol_drag {
            if let (true, Some(s)) = (ev.left_down, self.open_volume_slider(lw, lh)) {
                self.set_volume_track(s, lx);
                dirty = true;
            } else {
                self.vol_drag = false;
                self.save_desktop_config();
            }
        }

        // Context menu owns input while open: hover highlights rows, a left click
        // activates the row (or closes on a miss), a right click re-opens elsewhere.
        if self.menu.is_some() {
            let hovered = self.menu.as_ref().and_then(|m| m.item_at(lx, ly));
            if let Some(m) = &mut self.menu {
                let hot = hovered.map_or(-1, |i| i as i32);
                if m.hot != hot {
                    m.hot = hot;
                    dirty = true;
                }
            }
            if ev.pressed {
                let info = self.menu.as_ref().map(|m| (hovered.and_then(|i| m.items[i].action), m.target_win));
                self.menu = None;
                if let Some((Some(action), target)) = info {
                    self.play_click();
                    self.menu_dispatch(action, target, w, h);
                }
                return true;
            }
            if !ev.right_pressed {
                return dirty; // hover/move while the menu stays open
            }
            self.menu = None; // right-press: close, then reopen below at the new spot
        }

        // Right-click → contextual menu: a window menu over a window, else the
        // desktop menu (but not over the shelf).
        if ev.right_pressed {
            self.start_open = false;
            self.tray_panel = TrayPanel::None;
            let mut target = None;
            if let Some(i) = self.window_at(ev.mx, ev.my) {
                let id = self.windows[i].id;
                // A parent blocked by its modal dialog: bring the dialog up instead.
                if self.has_modal_child(id) {
                    self.raise(i);
                    return true;
                }
                let on_title = !self.windows[i].borderless && self.windows[i].title_bar().contains(ev.mx, ev.my);
                let top = self.raise(i);
                // Over a client's CONTENT the right button belongs to the app
                // (its own context menu, a paint stroke…); the WM's window menu
                // is only on the title bar (and on in-process windows).
                if !on_title && self.is_external(id) {
                    self.forward_aux_button(top, ev.mx, ev.my, wsproto::MOUSE_RIGHT, true);
                    return true;
                }
                target = Some(id);
            }
            match target {
                Some(id) => {
                    self.desk_blur();
                    self.open_window_menu(lx, ly, id)
                }
                None if (ev.my as u32) < h.saturating_sub(dock_band()) => self.desk_context_menu(ev.mx, ev.my, lx, ly),
                None => {}
            }
            return true;
        }

        if ev.pressed {
            // 1) Fullscreen launcher: click an app to open it, anywhere else
            // (except the search box) closes it.
            if self.start_open {
                let (tiles, _) = self.launcher_layout(lw);
                let (band_t, band_b) = Self::launcher_band(lh);
                for &(ai, r) in tiles.iter() {
                    if ly >= band_t && ly < band_b && r.contains(lx, ly) {
                        self.start_open = false;
                        self.launcher_clear();
                        self.play_click();
                        self.spawn_window_for(ai, w, h);
                        return true;
                    }
                }
                if let Some(k) = self.launcher_setting_at(lx, ly, lw) {
                    if let Some(&page) = self.launcher_settings().get(k) {
                        self.play_click();
                        self.open_setting_result(page);
                        return true;
                    }
                }
                if !Self::search_box_rect(lw).contains(lx, ly) {
                    self.start_open = false;
                    self.launcher_clear();
                } else {
                    // Click in the search field: place the caret (Shift
                    // extends; double-click selects a word, triple all).
                    let shift = self.kmods & crate::sys::KMOD_SHIFT != 0;
                    self.launcher_edit.borrow_mut().press(lx, ly, shift, sys::vdso_uptime_ms());
                }
                return true;
            }

            // 2) An open tray popup owns clicks within it; a click outside (and not
            // on a tray icon) closes it.
            if self.tray_panel != TrayPanel::None {
                let item = self.tray_panel;
                let p = if item == TrayPanel::Calendar { self.panel_rect(lw, lh) } else { self.tray_popup_rect(item, lw, lh) };
                if p.contains(lx, ly) {
                    match item {
                        TrayPanel::Calendar => {
                            if Self::cal_prev_rect(p).contains(lx, ly) {
                                self.cal_offset -= 1;
                            } else if Self::cal_next_rect(p).contains(lx, ly) {
                                self.cal_offset += 1;
                            } else if self.cal_offset != 0 && Self::cal_today_rect(p).contains(lx, ly) {
                                self.cal_offset = 0;
                            }
                        }
                        TrayPanel::Network => {
                            if Self::netpop_toggle(p).contains(lx, ly) {
                                // Actually bring eth0 up/down via the kernel.
                                let on = !self.wifi_on;
                                self.set_wifi(on);
                            } else if Self::netpop_renew(p).contains(lx, ly) {
                                self.renew_dhcp();
                            } else if Self::netpop_settings(p).contains(lx, ly) {
                                self.tray_panel = TrayPanel::None;
                                self.spawn_window_for(Self::app_index(AppKind::Network), w, h);
                            }
                        }
                        TrayPanel::Volume => {
                            let sl = Self::volpop_slider(p);
                            let band = Rect::new(sl.x - 10, sl.y - 16, sl.w + 20, sl.h + 32);
                            if band.contains(lx, ly) {
                                self.vol_drag = true;
                                self.set_volume_track(sl, lx);
                            } else if Self::volpop_mute(p).contains(lx, ly) {
                                self.toggle_mute();
                            } else if Self::volpop_test(p).contains(lx, ly) {
                                if !self.muted {
                                    sys::play_sound_asset("notify.wav");
                                }
                            } else if Self::volpop_settings(p).contains(lx, ly) {
                                self.tray_panel = TrayPanel::None;
                                self.open_settings_at(settings_panel::Tab::Sound, w, h);
                            }
                        }
                        TrayPanel::Notifications => self.notif_center_click(p, lx, ly),
                        TrayPanel::Quick => self.quick_click(p, lx, ly, w, h),
                        _ => {}
                    }
                    return true;
                }
                if !self.tray_rect(lw, lh).contains(lx, ly) {
                    self.tray_panel = TrayPanel::None;
                    return true;
                }
            }

            // 3) Bottom shelf: start button / window tiles / tray icons. A
            // focused fullscreen window hides the shelf, so the band is its.
            let fs_focus = self.focused_idx().map_or(false, |i| self.windows[i].fullscreen);
            if !fs_focus && (ev.my as u32) >= h.saturating_sub(dock_band()) {
                // Each tray icon toggles its OWN popup.
                for (panel, rect) in self.tray_items(lw, lh) {
                    if rect.contains(lx, ly) {
                        self.play_click();
                        self.tray_panel = if self.tray_panel == panel { TrayPanel::None } else { panel };
                        self.start_open = false;
                        if panel == TrayPanel::Calendar {
                            self.cal_offset = 0; // reset the calendar to the current month
                        }
                        if self.tray_panel == TrayPanel::Network || self.tray_panel == TrayPanel::Quick {
                            self.refresh_net(); // show live link state + IP in the popup
                        }
                        if self.tray_panel == TrayPanel::Notifications {
                            self.notif_scroll = 0;
                            self.toasts.clear(); // the center shows them all now
                            self.toast_damage = true;
                        }
                        if self.tray_panel == TrayPanel::Volume || self.tray_panel == TrayPanel::Quick {
                            // Pick up a level changed from the Settings app's
                            // Sound tab since this popup was last opened.
                            self.volume = crate::desktop_config::DesktopConfig::load().volume;
                        }
                        return true;
                    }
                }
                let groups = self.taskbar_groups();
                let slots = 2 + groups.len();
                if Self::dock_slot_rect(0, slots, lw, lh).contains(lx, ly) {
                    self.play_click();
                    self.start_open = !self.start_open; // launcher (app grid)
                    self.launcher_scroll = 0;
                    self.menu = None;
                    self.tray_panel = TrayPanel::None;
                    return true;
                }
                // Slot 1: system ("home") menu — toggle the power/session menu.
                if Self::dock_slot_rect(1, slots, lw, lh).contains(lx, ly) {
                    self.play_click();
                    if self.menu.is_some() {
                        self.menu = None;
                    } else {
                        self.open_system_menu(w, h);
                    }
                    self.start_open = false;
                    self.tray_panel = TrayPanel::None;
                    return true;
                }
                for (k, (_, _, members)) in groups.iter().enumerate() {
                    if Self::dock_slot_rect(k + 2, slots, lw, lh).contains(lx, ly) {
                        self.play_click();
                        let members = members.clone();
                        self.taskbar_group_click(&members);
                        return true;
                    }
                }
                // The desktop switcher in the middle of the shelf.
                if let Some(k) = self.desk_switch_at(lx, ly, lw, lh) {
                    self.play_click();
                    self.switch_workspace(k);
                    self.full_redraw = true;
                    return true;
                }
                return false;
            }

            // 3) Window hit-test, top-down (visible windows only).
            let hit = self.window_at(ev.mx, ev.my);
            if hit.is_none() {
                // The desktop itself: icons, widgets, rubber band.
                if self.desk_press(ev) {
                    return true;
                }
            } else {
                self.desk_blur();
            }
            if let Some(i) = hit {
              if self.has_modal_child(self.windows[i].id) {
                // Modal dialog open: the parent takes no input — the click just
                // brings the dialog (and the parent under it) forward.
                self.raise(i);
                self.play_click();
                return true;
              } else if self.windows[i].borderless {
                // Full-screen login overlay: no chrome, no drag/resize — keep it
                // focused; the press is forwarded to the client just below.
                self.raise(i);
                dirty = true;
              } else {
                // Title-bar controls take priority. Close / minimize play an
                // animation first; the window is actually removed / minimized when
                // it finishes (see `animate`).
                // Settings gear (terminal only): ask the client to open settings.
                if self.windows[i].wants_settings && self.windows[i].ctrl_hit(3, ev.mx, ev.my) {
                    let wid = self.windows[i].id;
                    if let Some(pid) = self.external_pid(wid) {
                        let _ = sys::msgsend(pid, wsproto::settings(wid).as_slice());
                    }
                    return true;
                }
                if self.windows[i].closable && self.windows[i].ctrl_hit(0, ev.mx, ev.my) {
                    self.play_click();
                    let wid = self.windows[i].id;
                    // External window: ask the client to close (it flushes/exits
                    // and sends CLOSE); don't tear it down locally.
                    if let Some(pid) = self.external_pid(wid) {
                        let _ = sys::msgsend(pid, wsproto::closereq(wid).as_slice());
                        return true;
                    }
                    self.windows[i].anim = Anim::start(anim_frames(ANIM_CLOSE), Easing::EaseOutCubic);
                    self.windows[i].anim_kind = AnimKind::Close;
                    self.grab = None;
                    return true;
                }
                if self.windows[i].ctrl_hit(1, ev.mx, ev.my) {
                    self.play_click();
                    self.toggle_max(i, w, h);
                    self.raise(i);
                    return true;
                }
                if self.windows[i].ctrl_hit(2, ev.mx, ev.my) {
                    self.play_click();
                    self.windows[i].anim = Anim::start(anim_frames(ANIM_MIN), Easing::EaseInOutQuad);
                    self.windows[i].anim_kind = AnimKind::Minimize;
                    self.grab = None;
                    return true;
                }
                // Title-bar tabs (terminal): select / close a tab, or open a new one.
                // The action is forwarded to the client, which owns the sessions.
                if !self.windows[i].tabs.is_empty() && self.windows[i].title_bar().contains(ev.mx, ev.my) {
                    let ntabs = self.windows[i].tabs.len();
                    let active = self.windows[i].active_tab;
                    let n_ctrls = if self.windows[i].wants_settings { 4 } else { 3 };
                    let (pills, plus) = title_tab_layout(self.windows[i].rect, ntabs, n_ctrls, ui() as i32);
                    let wid = self.windows[i].id;
                    let pid = self.external_pid(wid);
                    if plus.contains(ev.mx, ev.my) {
                        if let Some(pid) = pid {
                            let _ = sys::msgsend(pid, wsproto::tabaction(wid, wsproto::TAB_NEW, 0).as_slice());
                        }
                        self.raise(i);
                        return true;
                    }
                    for (idx, pill) in pills.iter().enumerate() {
                        if pill.contains(ev.mx, ev.my) {
                            // A close × at the trailing end (see `tab_has_close`).
                            let u = ui() as i32;
                            let on_close = ntabs > 1
                                && super::window::tab_has_close(pill.w as i32 / u, idx == active)
                                && super::window::tab_close_hit(*pill, ev.mx, u);
                            let (action, index) = if on_close {
                                (wsproto::TAB_CLOSE, idx as u8)
                            } else {
                                (wsproto::TAB_SELECT, idx as u8)
                            };
                            if let Some(pid) = pid {
                                let _ = sys::msgsend(pid, wsproto::tabaction(wid, action, index).as_slice());
                            }
                            self.raise(i);
                            return true;
                        }
                    }
                }

                // Resize edges, else title-bar drag.
                let e = self.windows[i].resize_edges(ev.mx, ev.my);
                let top = self.raise(i);
                if e.any() {
                    let orect = self.windows[top].rect;
                    self.grab = Some(Grab::Resize { l: e.l, r: e.r, t: e.t, b: e.b, orect, sx: ev.mx, sy: ev.my });
                } else if self.windows[top].title_bar().contains(ev.mx, ev.my) {
                    // Double-click the title bar (two presses on the same window
                    // within the configured threshold) toggles maximize instead
                    // of starting a drag — vDSO gives ms-precision timestamps
                    // with no syscall; -1 (vDSO unavailable) just disables this.
                    let now_ms = sys::vdso_uptime_ms();
                    let wid = self.windows[top].id;
                    let dbl_ms = crate::desktop_config::DesktopConfig::load().double_click_ms as i64;
                    let is_double = now_ms >= 0
                        && self.last_titlebar_click_ms >= 0
                        && wid == self.last_titlebar_click_wid
                        && now_ms - self.last_titlebar_click_ms <= dbl_ms;
                    self.last_titlebar_click_ms = now_ms;
                    self.last_titlebar_click_wid = wid;
                    if is_double {
                        self.toggle_max(top, w, h);
                        self.last_titlebar_click_ms = -1; // consumed — a 3rd click starts a fresh pair
                    } else {
                        if self.windows[top].state == WinState::Maximized {
                            // Dragging a maximized/snapped window restores it,
                            // re-anchored so the pointer keeps the same relative
                            // spot on the (narrower) title bar.
                            let mr = self.windows[top].rect;
                            let rel = ((ev.mx - mr.x) as i64 * 1024 / (mr.w.max(1) as i64)) as i32;
                            self.unsnap(top);
                            let nr = &mut self.windows[top].rect;
                            nr.x = ev.mx - (rel as i64 * nr.w as i64 / 1024) as i32;
                            nr.y = ev.my - (ev.my - mr.y).min(title_h() as i32 - 4);
                            let id = self.windows[top].id;
                            if self.is_external(id) {
                                self.resize_external(id);
                            }
                        }
                        let r = self.windows[top].rect;
                        self.grab = Some(Grab::Move(ev.mx - r.x, ev.my - r.y));
                    }
                }
                dirty = true;
              }
            }
        }

        // Update control-hover state + route input to the focused window's content.
        if let Some(i) = self.focused_idx() {
            let mut hot = -1;
            let n_ctrls = if self.windows[i].borderless { 0 } else if self.windows[i].wants_settings { 4 } else { 3 };
            for k in 0..n_ctrls {
                if self.windows[i].ctrl_hit(k, ev.mx, ev.my) {
                    hot = k;
                    break;
                }
            }
            if self.windows[i].hot != hot {
                self.windows[i].hot = hot;
                self.windows[i].mark_dirty(); // control hover changed → repaint
                dirty = true;
            }
            let wid = self.windows[i].id;
            if !ev.left_down && !ev.pressed && !ev.released {
                self.forward_hover(ev.mx, ev.my);
            }
            if let Some(pid) = self.external_pid(wid).filter(|_| !self.has_modal_child(wid)) {
                let borderless = self.windows[i].borderless;
                let r = self.windows[i].rect;
                // Borderless (login) content fills the whole rect; decorated
                // windows inset by the border + title bar.
                let (ix, iy) = if borderless { (r.x, r.y) } else { (r.x + BORDER_W, r.y + title_h() as i32) };
                let rx = (ev.mx - ix) as i16;
                let ry = (ev.my - iy) as i16;
                let buttons = if ev.left_down { wsproto::MOUSE_LEFT } else { 0 };
                // Forward button edges always. Forward MOVES to a borderless
                // full-screen client (the greeter, which needs hover) AND, for any
                // window, while a button is held — a drag is an active gesture
                // (paint stroke, slider) the client must track. Idle hover-moves to
                // decorated windows are still dropped so their mailbox isn't flooded.
                if ev.pressed || ev.released {
                    let kind = if ev.pressed { wsproto::MOUSE_PRESS } else { wsproto::MOUSE_RELEASE };
                    let _ = sys::msgsend(pid, wsproto::mouse(kind, wid, rx, ry, buttons).as_slice());
                } else if borderless || ev.left_down {
                    // Idle hover over decorated windows goes through
                    // `forward_hover` (rate-limited, to the window under the
                    // pointer); here only the greeter's hover and active drags.
                    if ev.left_down || (borderless && (ev.mx, ev.my) != self.last_ptr) {
                        let _ = sys::msgsend(pid, wsproto::mouse(wsproto::MOUSE_MOVE, wid, rx, ry, buttons).as_slice());
                    }
                }
                self.last_ptr = (ev.mx, ev.my);
                // Scroll wheel → SCROLL message when the pointer is over the window.
                if ev.wheel != 0 && r.contains(ev.mx, ev.my) {
                    let _ = sys::msgsend(pid, wsproto::scroll(wid, rx, ry, ev.wheel as i16).as_slice());
                }
            } else {
                // Any non-None event means the widget tree's own state changed
                // (a switch flipped, a slider dragged, a tab selected, …) and
                // the window's cached surface must be re-rendered — mirrors
                // `feed_key`'s `mark_dirty()` on a consumed keystroke. Without
                // this, the widget's internal state updates correctly but the
                // compositor keeps blitting the stale cached bitmap: a full
                // recompose gets triggered (by the press-edge hit-test above)
                // but `render_surface` no-ops because nothing told this
                // window's `surface.dirty` to become true again after its
                // first paint. Checked every frame (not just `ev.pressed`) so
                // a multi-frame drag (e.g. a slider) keeps redrawing while held.
                // In-process windows lay their widgets out in logical units
                // (÷ UI scale) — see `Window::render_surface`.
                let u = ui() as i32;
                let lev = EventCtx { mx: ev.mx / u, my: ev.my / u, left_down: ev.left_down, pressed: ev.pressed, released: ev.released, right_pressed: ev.right_pressed, wheel: ev.wheel };
                if self.windows[i].content.on_event(&lev) != WidgetEvent::None {
                    self.windows[i].mark_dirty();
                    dirty = true;
                }
                // The widget tree saw ev.wheel via on_event; repaint if it scrolled.
                if ev.wheel != 0 && self.windows[i].rect.contains(ev.mx, ev.my) {
                    self.windows[i].mark_dirty();
                    dirty = true;
                }
            }
        }
        dirty
    }

    /// Send a right/middle button edge (`button` = MOUSE_RIGHT / MOUSE_MIDDLE)
    /// to the client owning window `i`, in content coordinates.
    pub(super) fn forward_aux_button(&self, i: usize, mx: i32, my: i32, button: u8, pressed: bool) {
        let wid = self.windows[i].id;
        let Some(pid) = self.external_pid(wid) else { return };
        let r = self.windows[i].rect;
        let (ix, iy) = if self.windows[i].borderless { (r.x, r.y) } else { (r.x + BORDER_W, r.y + title_h() as i32) };
        let kind = if pressed { wsproto::MOUSE_AUX_PRESS } else { wsproto::MOUSE_AUX_RELEASE };
        let _ = sys::msgsend(pid, wsproto::mouse(kind, wid, (mx - ix) as i16, (my - iy) as i16, button).as_slice());
    }

    /// Right-release and middle press/release edges (the left button and the
    /// right PRESS go through `on_mouse`). Middle clicks go to the client under
    /// the pointer's content area; a right release goes to the focused client
    /// (which got the matching press). Returns true if anything needs a redraw.
    pub fn on_aux_button(&mut self, mx: i32, my: i32, button: u8, pressed: bool) -> bool {
        if self.asleep || self.start_open || self.menu.is_some() || self.switcher.is_some() {
            return false;
        }
        // Capture UI open: it owns the pointer (a right-click cancels it —
        // see `capture_mouse`).
        if self.capture_open() {
            return false;
        }
        // The login / lock screen takes no right/middle clicks (no menus behind it).
        if (0..self.windows.len()).any(|i| self.is_login_overlay(i) && self.is_shown(i)) {
            return false;
        }
        if button == wsproto::MOUSE_RIGHT {
            if !pressed {
                if let Some(i) = self.focused_idx() {
                    self.forward_aux_button(i, mx, my, button, false);
                }
            }
            return false;
        }
        let Some(i) = self.window_at(mx, my) else { return false };
        if !self.windows[i].borderless && self.windows[i].title_bar().contains(mx, my) {
            // Middle-click a title-bar tab: close it.
            if pressed && button == wsproto::MOUSE_MIDDLE && self.windows[i].tabs.len() > 1 {
                let n_ctrls = if self.windows[i].wants_settings { 4 } else { 3 };
                let (pills, _) = title_tab_layout(self.windows[i].rect, self.windows[i].tabs.len(), n_ctrls, ui() as i32);
                if let Some(idx) = pills.iter().position(|p| p.contains(mx, my)) {
                    let wid = self.windows[i].id;
                    if let Some(pid) = self.external_pid(wid) {
                        let _ = sys::msgsend(pid, wsproto::tabaction(wid, wsproto::TAB_CLOSE, idx as u8).as_slice());
                    }
                    return true;
                }
            }
            return false;
        }
        if self.has_modal_child(self.windows[i].id) {
            return false;
        }
        let mut dirty = false;
        let i = if pressed && self.focused_idx() != Some(i) {
            dirty = true;
            self.raise(i)
        } else {
            i
        };
        self.forward_aux_button(i, mx, my, button, pressed);
        dirty
    }
}
