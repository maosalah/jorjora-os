//! WindowManager external-window plumbing: the client IPC pump, SHM-backed
//! window painting, fast-present targeting, and dead-client reaping.

use alloc::vec::Vec;

use crate::canvas::Canvas;
use crate::widget::Rect;

use super::pen::Pen;
use super::*;

/// Cap on live windows per client process: every window is composed every frame,
/// so an unbounded count from one client degrades the whole desktop.
const MAX_WINDOWS_PER_CLIENT: usize = 16;

impl WindowManager {

    // ── Window-server (client process windows) ───────────────────────────────

    pub(super) fn external_pid(&self, win_id: u32) -> Option<u64> {
        self.externals.iter().find(|e| e.id == win_id).map(|e| e.pid)
    }

    pub(super) fn is_external(&self, win_id: u32) -> bool {
        self.externals.iter().any(|e| e.id == win_id)
    }

    /// Record the greeter's pid (see `login_pid`).
    pub fn set_login_pid(&mut self, pid: u64) {
        self.login_pid = pid;
    }

    /// True iff `sender` is the client that registered window `win_id`. Every
    /// per-window client message (COMMIT/CLOSE/TABS) must pass this, or any
    /// process could close or retitle another user's windows.
    pub(super) fn sender_owns(&self, win_id: u32, sender: u64) -> bool {
        self.external_pid(win_id) == Some(sender)
    }

    /// Focus-stealing prevention: may a window `sender` is registering become
    /// the focused (topmost) window? Otherwise any background process of the
    /// session could pop up a window — titled "Terminal", say — and receive
    /// the keystrokes the user is typing elsewhere (a password included).
    /// Allowed: nothing is focused; the sender (or its parent, e.g. the
    /// terminal a command was typed into) owns the focused window; or it is
    /// the first window of an app the shell itself (or the desktop agent)
    /// just launched. `focused` is `focused_idx()` before the window is added.
    pub(super) fn may_take_focus(&self, sender: u64, focused: Option<usize>) -> bool {
        let Some(f) = focused else { return true };
        let focused_pid = self.external_pid(self.windows[f].id);
        if focused_pid == Some(sender) {
            return true;
        }
        // Nothing opens over the login / lock screen.
        if self.login_pid != 0 && focused_pid == Some(self.login_pid) {
            return false;
        }
        let ppid = sys::ppid_of(sender);
        if ppid == 0 {
            return false;
        }
        if focused_pid == Some(ppid) {
            return true;
        }
        let first = !self.externals.iter().any(|e| e.pid == sender);
        first && (ppid == sys::display_server_pid() || (self.desk.agent != 0 && ppid == self.desk.agent))
    }

    /// Number of live external (client) windows — lets the compositor notice when
    /// the desktop has been left empty (e.g. the terminal crashed) and self-heal.
    pub fn external_count(&self) -> usize {
        self.externals.len()
    }

    /// Tell an external window's client to re-render at the new content size (after
    /// maximize/resize) and update the local content size so the blit matches.
    /// `r` shrunk (and centred inside it) so window `i`'s content fits what
    /// its client's surface can show. Non-external windows: `r` unchanged.
    pub(super) fn fit_to_surface(&self, i: usize, r: Rect) -> Rect {
        let id = self.windows[i].id;
        let Some(e) = self.externals.iter().find(|e| e.id == id) else { return r };
        let (cw_max, ch_max) = if self.windows[i].borderless {
            (e.max_w, e.max_h)
        } else {
            (e.max_w + 2 * BORDER_W as u32, e.max_h + title_h() + BORDER_W as u32)
        };
        let (w, h) = (r.w.min(cw_max), r.h.min(ch_max));
        Rect::new(r.x + (r.w - w) as i32 / 2, r.y + (r.h - h) as i32 / 2, w, h)
    }

    pub(super) fn resize_external(&mut self, win_id: u32) {
        let pid = match self.external_pid(win_id) {
            Some(p) => p,
            None => return,
        };
        let i = match self.windows.iter().position(|w| w.id == win_id) {
            Some(i) => i,
            None => return,
        };
        // Never larger than the client's surface (no blank band).
        let r = self.fit_to_surface(i, self.windows[i].rect);
        self.windows[i].rect = r;
        // Borderless (fullscreen) content fills the whole rect; decorated
        // windows lose the border + title bar.
        let (cw, ch) = if self.windows[i].borderless {
            (r.w.max(1), r.h.max(1))
        } else {
            ((r.w as i32 - 2 * BORDER_W).max(1) as u32, (r.h as i32 - title_h() as i32 - BORDER_W).max(1) as u32)
        };
        self.windows[i].content.set_content_size(cw, ch);
        let _ = sys::msgsend(pid, wsproto::resize(win_id, cw as u16, ch as u16).as_slice());
    }

    /// Remove an external window (client closed, or we tore it down): detach its
    /// shared surface and drop the wrapping `Window`.
    pub(super) fn remove_external(&mut self, win_id: u32) {
        if let Some(wi) = self.windows.iter().position(|w| w.id == win_id) {
            self.remember_geometry(wi);
        }
        if self.hover_wid == win_id {
            self.hover_wid = 0;
        }
        // Orphaned transients become top-level windows.
        for w in self.windows.iter_mut().filter(|w| w.parent == win_id) {
            w.parent = 0;
            w.modal = false;
        }
        if let Some(ei) = self.externals.iter().position(|e| e.id == win_id) {
            let e = self.externals.remove(ei);
            sys::debug(alloc::format!(
                "[compositor] DETACH window_id={} pid={} shm_id={} (was_focused={})",
                win_id, e.pid, e.shm_id, self.focused_external == win_id
            ).as_bytes());
            let _ = sys::shm_detach(e.shm_id);
            if self.focused_external == win_id {
                self.focused_external = 0;
            }
        }
        if let Some(wi) = self.windows.iter().position(|w| w.id == win_id) {
            self.windows.remove(wi);
        }
    }

    /// Drain client→server window-protocol messages (REGISTER/COMMIT/CLOSE).
    /// Returns `(structural, damage)`: `structural` = a window appeared/closed (the
    /// compositor should fully recompose, e.g. for the taskbar); `damage` = the
    /// union of committed window rects, so frequent frame updates only repaint that
    /// region instead of the whole screen (this is what keeps it fast + real-time).
    pub fn pump_ipc(&mut self, block_ticks: u64) -> (bool, Option<Rect>) {
        let mut structural = false;
        let mut damage: Option<Rect> = None;
        let mut buf = [0u8; 256]; // large enough for a full TABS payload
        let mut first = true;
        loop {
            // Event-driven frame pacing: block (up to `block_ticks`) on the FIRST
            // receive so the compositor sleeps when idle and is woken the instant a
            // client commits — instead of busy-spinning. Drain the rest non-blocking.
            let (n, sender) = if first {
                sys::msgrecv_from_timeout(&mut buf, block_ticks)
            } else {
                sys::msgrecv_from(&mut buf)
            };
            first = false;
            if n == 0 {
                break;
            }
            match wsproto::tag(&buf[..n]) {
                wsproto::REGISTER => {
                    let (w, h, stride, shm_id, title) = wsproto::parse_register(&buf[..n]);
                    let (rflags, prev_wid, parent_wid) = wsproto::parse_register_ext(&buf[..n]);
                    // Transient-for: only one of the sender's own windows can be a parent.
                    let parent_wid = if parent_wid != 0 && self.sender_owns(parent_wid, sender) { parent_wid } else { 0 };
                    let parent_rect = (parent_wid != 0)
                        .then(|| self.windows.iter().find(|w| w.id == parent_wid).map(|w| w.rect))
                        .flatten();
                    // Process encapsulation: the compositor must NEVER trust a
                    // client's geometry. A zero or implausibly large w/h (a buggy
                    // or hostile app) would otherwise make us allocate and loop
                    // over a billion-pixel shadow/surface — freezing the whole GUI.
                    // A real window can't exceed the screen; reject anything bigger.
                    const MAX_WIN_DIM: u16 = 4096;
                    if w == 0 || h == 0 || w > MAX_WIN_DIM || h > MAX_WIN_DIM {
                        sys::debug(b"[wm] rejected window register: bad dimensions");
                        continue;
                    }
                    // A segment backs at most one window: two windows sharing one
                    // mapping would leave the survivor painting from unmapped
                    // memory once the other CLOSEs (detach) — a compositor crash.
                    if self.externals.iter().any(|e| e.shm_id == shm_id) {
                        sys::debug(b"[wm] rejected window register: surface already in use");
                        continue;
                    }
                    if self.externals.iter().filter(|e| e.pid == sender).count() >= MAX_WINDOWS_PER_CLIENT {
                        sys::debug(b"[wm] rejected window register: per-client window limit");
                        continue;
                    }
                    if let Some(m) = sys::shm_attach_for(shm_id, sender) {
                        let title_s = core::str::from_utf8(title).unwrap_or("App");
                        // The login greeter is a full-screen, chromeless overlay: its
                        // content IS the whole screen, so the window rect == content.
                        // Only the greeter we spawned gets it (see `login_pid`).
                        let borderless = title_s == "Login" && self.login_pid != 0 && sender == self.login_pid;
                        let (bw, bh, x, y) = if borderless {
                            (w as u32, h as u32, 0, 0)
                        } else {
                            // Window sized so the full-bleed content area is exactly w×h,
                            // placed by `place_new`: centred on a transient's parent,
                            // else the app's remembered position, else centred /
                            // cascaded in the work area — always fully on-screen.
                            let bw = w as u32 + 2 * BORDER_W as u32;
                            let bh = h as u32 + title_h() + BORDER_W as u32;
                            // `place_new` also shrinks a window larger than the
                            // work area; the client is told its new content size
                            // (RESIZE) right after registration.
                            let r = self.place_new(title_s, bw, bh, self.screen_w, self.screen_h, parent_rect);
                            (r.w, r.h, r.x, r.y)
                        };
                        let cap = (m.size / 4) as usize;
                        // Process encapsulation: never trust the client's `stride`.
                        // `ExternalContent::draw` slices `cap` u32s and blits `h`
                        // rows at `stride`, so the surface must be at least `w`
                        // wide and hold `h` full rows (`stride*h <= cap`). Reject
                        // inconsistent geometry — a buggy/hostile client must not be
                        // able to make us read past the shared mapping.
                        if (stride as usize) < w as usize
                            || (stride as usize)
                                .checked_mul(h as usize)
                                .map_or(true, |need| need > cap)
                        {
                            sys::debug(b"[wm] rejected window register: stride/size inconsistent with surface");
                            let _ = sys::shm_detach(shm_id);
                            continue;
                        }
                        let mut content = ExternalContent::new(m.ptr as usize, w as u32, h as u32, stride as u32, cap);
                        // Glassy windows — their content composites translucently so
                        // the wallpaper shows through. The calculator always is; the
                        // terminal starts opaque and sets its own level from its
                        // Preferences (WINCTL_OPACITY).
                        if title_s == "Calculator" {
                            content = content.with_glass(0xDC);
                        }
                        // Title-bar icon + accent from the app's identity.
                        // (Same icon + accent as the app's dock/launcher entry.)
                        let (wicon, wcol) = match DOCK.iter().find(|a| a.title == title_s) {
                            Some(a) => (a.icon, a.color),
                            None => (Icon::Window, accent()),
                        };
                        let mut win = Window::new(x, y, bw, bh, title_s, wcol, wicon, content).full_bleed();
                        if borderless {
                            win = win.borderless();
                            win.closable = false;
                        }
                        // The terminal gets a title-bar gear that opens its settings.
                        if title_s == "Terminal" {
                            win = win.wants_settings();
                        }
                        // The calculator is a fixed-size, glassy window.
                        if title_s == "Calculator" {
                            win = win.fixed_size();
                            win.glass = true;
                        }
                        win.anim_kind = AnimKind::None; // external windows appear instantly (no surface to animate)
                        if parent_wid != 0 {
                            win.parent = parent_wid;
                            win.modal = rflags & wsproto::REG_MODAL != 0;
                            if let Some(pw) = self.windows.iter().find(|w| w.id == parent_wid) {
                                win.topmost = pw.topmost;
                            }
                        }
                        let want = if rflags & wsproto::REG_RECONNECT != 0 { prev_wid } else { 0 };
                        let focused_before = self.focused_idx();
                        let may_focus = borderless || self.may_take_focus(sender, focused_before);
                        let id = self.add_with_id(win, want);
                        if !may_focus {
                            // Open it just below the focused window instead of on
                            // top; the user brings it forward (taskbar / click).
                            if let (Some(f), Some(w)) = (focused_before, self.windows.pop()) {
                                self.windows.insert(f, w);
                            }
                            sys::debug(alloc::format!(
                                "[compositor] window {} of background client pid={} opened unfocused",
                                id, sender
                            ).as_bytes());
                        }
                        self.externals.push(ExternalWin {
                            id,
                            pid: sender,
                            shm_id,
                            w: w as u32,
                            h: h as u32,
                            key_events: rflags & wsproto::REG_KEY_EVENTS != 0,
                            cursor: 0,
                            // A re-adopted client's surface already holds its frame.
                            committed: rflags & wsproto::REG_RECONNECT != 0,
                            max_w: stride as u32,
                            max_h: (cap / (stride.max(1) as usize)) as u32,
                        });
                        // A remembered size for a resizable top-level app: apply it
                        // and have the client re-render at that size.
                        if !borderless && parent_wid == 0 {
                            if let Some(i) = self.windows.iter().position(|win| win.id == id) {
                                if self.windows[i].resizable {
                                    let r = self.place_new(title_s, bw, bh, self.screen_w, self.screen_h, None);
                                    if (r.w, r.h) != (bw, bh) {
                                        self.windows[i].rect = Rect::new(self.windows[i].rect.x, self.windows[i].rect.y, r.w, r.h);
                                        self.windows[i].restore = self.windows[i].rect;
                                        self.resize_external(id);
                                    } else if self.screen_w >= 1400 {
                                        // Large screen, no remembered size: an app's
                                        // default (sized for 1024×768) would look tiny —
                                        // open it at a comfortable share of the screen.
                                        let area = Self::work_area(self.screen_w, self.screen_h);
                                        let want = Rect::new(0, 0, (area.w * 62 / 100).max(bw), (area.h * 74 / 100).max(bh));
                                        let fit = self.fit_to_surface(i, want);
                                        if fit.w > bw || fit.h > bh {
                                            let x = area.x + (area.w as i32 - fit.w as i32) / 2;
                                            let y = area.y + (area.h as i32 - fit.h as i32) / 2;
                                            self.windows[i].rect = Rect::new(x, y, fit.w, fit.h);
                                            self.windows[i].restore = self.windows[i].rect;
                                            self.resize_external(id);
                                        }
                                    }
                                }
                            }
                        }
                        sys::debug(alloc::format!(
                            "[compositor] REGISTER client pid={} shm_id={} mapped_addr={:#x} {}x{} stride={} cap={} -> window_id={}",
                            sender, shm_id, m.ptr, w, h, stride, cap, id
                        ).as_bytes());
                        let reply = wsproto::registered(id);
                        let _ = sys::msgsend(sender, reply.as_slice());
                        // Shrunk to fit the work area: tell the client its real size.
                        if !borderless && (bw < w as u32 + 2 * BORDER_W as u32 || bh < h as u32 + title_h() + BORDER_W as u32) {
                            self.resize_external(id);
                        }
                        if rflags & wsproto::REG_RECONNECT != 0 {
                            sys::debug(alloc::format!("[compositor] re-adopted client pid={} window \"{}\" (wanted id {}, got {})", sender, title_s, prev_wid, id).as_bytes());
                        }
                        // Keep a new transient above its parent.
                        if parent_wid != 0 && may_focus {
                            if let Some(i) = self.windows.iter().position(|w| w.id == id) {
                                self.raise(i);
                            }
                        }
                        structural = true;
                    }
                }
                wsproto::COMMIT => {
                    let (wid, cx, cy, cw, ch) = wsproto::parse_commit(&buf[..n]);
                    if !self.sender_owns(wid, sender) {
                        continue;
                    }
                    if let Some(ext) = self.externals.iter_mut().find(|e| e.id == wid) {
                        if !ext.committed {
                            ext.committed = true;
                            structural = true; // first frame: the splash/cover goes away
                        }
                    }
                    if let Some(i) = self.windows.iter().position(|w| w.id == wid) {
                        self.windows[i].mark_dirty();
                        let wr = self.windows[i].rect;
                        // The commit rect is CONTENT-LOCAL; map it to screen
                        // coordinates (content origin = inside the border/title
                        // for decorated windows) and clamp it to the window.
                        // A zero-sized or out-of-range rect (old/buggy client)
                        // falls back to the whole window — never trust a client
                        // to shrink damage below what it actually changed.
                        let (ox, oy) = if self.windows[i].borderless {
                            (wr.x, wr.y)
                        } else {
                            (wr.x + BORDER_W, wr.y + title_h() as i32)
                        };
                        let x0 = (ox + cx as i32).max(wr.x);
                        let y0 = (oy + cy as i32).max(wr.y);
                        let x1 = (ox + cx as i32 + cw as i32).min(wr.x + wr.w as i32);
                        let y1 = (oy + cy as i32 + ch as i32).min(wr.y + wr.h as i32);
                        let r = if cw > 0 && ch > 0 && x1 > x0 && y1 > y0 {
                            Rect::new(x0, y0, (x1 - x0) as u32, (y1 - y0) as u32)
                        } else {
                            wr
                        };
                        damage = Some(match damage {
                            Some(d) => d.union(r),
                            None => r,
                        });
                    }
                }
                wsproto::CLOSE => {
                    let wid = wsproto::parse_window_id(&buf[..n]);
                    sys::debug(alloc::format!("[compositor] CLOSE window_id={} (from pid={})", wid, sender).as_bytes());
                    if !self.sender_owns(wid, sender) {
                        sys::debug(b"[wm] rejected CLOSE: sender does not own window");
                        continue;
                    }
                    self.remove_external(wid);
                    structural = true;
                }
                wsproto::TABS => {
                    let (wid, active, items) = wsproto::parse_tabs(&buf[..n]);
                    if !self.sender_owns(wid, sender) {
                        continue;
                    }
                    if let Some(i) = self.windows.iter().position(|w| w.id == wid) {
                        self.windows[i].tabs = items.into_iter().map(|(live, label)| TabInfo { label, live }).collect();
                        self.windows[i].active_tab = active.min(self.windows[i].tabs.len().saturating_sub(1));
                        // The title bar must redraw with the new tabs.
                        let r = self.windows[i].rect;
                        damage = Some(match damage {
                            Some(d) => d.union(r),
                            None => r,
                        });
                    }
                }
                wsproto::CURSOR => {
                    let (wid, shape) = wsproto::parse_cursor(&buf[..n]);
                    if !self.sender_owns(wid, sender) {
                        continue;
                    }
                    if let Some(e) = self.externals.iter_mut().find(|e| e.id == wid) {
                        e.cursor = shape.min(wsproto::CURSOR_RESIZE_NESW);
                    }
                }
                wsproto::DND_START | wsproto::DND_DATA => {
                    self.dnd_ipc(sender, &buf[..n]);
                    structural = true;
                }
                wsproto::WINCTL => {
                    let (wid, op) = wsproto::parse_winctl(&buf[..n]);
                    if !self.sender_owns(wid, sender) {
                        continue;
                    }
                    if let Some(i) = self.windows.iter().position(|w| w.id == wid) {
                        let (sw, sh) = (self.screen_w, self.screen_h);
                        match op {
                            wsproto::WINCTL_FULLSCREEN => self.toggle_fullscreen(i, sw, sh),
                            wsproto::WINCTL_MAXIMIZE => self.toggle_max(i, sw, sh),
                            wsproto::WINCTL_OPACITY => {
                                let a = wsproto::parse_winctl_arg(&buf[..n]) as u32;
                                self.windows[i].content.set_glass(a);
                                self.windows[i].glass = a < 255;
                                self.full_redraw = true;
                            }
                            _ => {}
                        }
                        structural = true;
                    }
                }
                wsproto::DESK_ENTRY | wsproto::DESK_END | wsproto::DESK_CONF | wsproto::DESK_RESULT => {
                    if self.desk_ipc(sender, &buf[..n]) {
                        structural = true;
                    }
                }
                wsproto::SET_WALLPAPER => {
                    // Photos' "Set as Wallpaper": persist through the shell's
                    // own config (apps may not be able to write desktop.conf,
                    // and the shell only reloads on its own saves) and reload.
                    let path = wsproto::parse_set_wallpaper(&buf[..n]);
                    let ok = self.logged_in
                        && path.starts_with('/')
                        && !path.contains('\n')
                        && !path.split('/').any(|seg| seg == "..");
                    if ok {
                        let mut cfg = crate::desktop_config::DesktopConfig::load();
                        cfg.set_wallpaper(&path);
                        cfg.save();
                        self.cfg_gen = crate::desktop_config::config_gen();
                        self.load_wallpaper();
                        self.full_redraw = true;
                    }
                }
                wsproto::NOTIFY => {
                    // Not tied to any window — any process (need not own one)
                    // can push a real tray notification straight to us.
                    let (title, body) = wsproto::parse_notify(&buf[..n]);
                    sys::debug(alloc::format!("[compositor] NOTIFY \"{}\" (from pid={})", title, sender).as_bytes());
                    // The sender's identity comes from the kernel (the IPC
                    // sender pid), not the payload, so an app can't post as
                    // another app — per-app muting keys off it.
                    self.notify_from_pid(sender, title, body);
                    // Not a window-affecting event, but the tray bell/count
                    // needs a full recompose the same way REGISTER/CLOSE do.
                    structural = true;
                }
                _ => {}
            }
        }
        (structural, damage)
    }

    /// If a pure content `damage` can be repainted by re-blitting just ONE window
    /// (the focused/topmost external window, which is opaque and fully covers the
    /// damage), return its id — the compositor then skips the wallpaper + other
    /// windows for that frame. Returns None when occlusion makes that unsafe.
    pub fn commit_fast_target(&self, damage: Rect) -> Option<u32> {
        let i = self.focused_idx()?;
        // An always-on-top window (or a snap preview) can be drawn over the
        // focused one — then re-blitting it alone would paint over that.
        if self.paint_order().last() != Some(&i) || self.snap_preview.is_some() || self.ws_flash > 0 || self.toasts_visible() || self.tooltip_visible() || self.session_end.is_some() || self.capture_overlays_visible() {
            return None;
        }
        let w = &self.windows[i];
        let covers = w.rect.x <= damage.x
            && w.rect.y <= damage.y
            && w.rect.x + w.rect.w as i32 >= damage.x + damage.w as i32
            && w.rect.y + w.rect.h as i32 >= damage.y + damage.h as i32;
        // Glassy windows are translucent — the wallpaper under them must be
        // recomposed, so they can't take the opaque single-window fast path.
        if self.is_external(w.id) && covers && !w.glass {
            Some(w.id)
        } else {
            None
        }
    }

    /// Paint an external (client) window's chrome + shared-memory content straight
    /// onto the canvas at its screen position — no per-window Surface allocation.
    pub(super) fn paint_external(&mut self, canvas: &mut Canvas, i: usize, focused: bool) {
        let theme = self.theme;
        let rect = self.windows[i].rect;
        let borderless = self.windows[i].borderless;
        let rad = (WIN_RADIUS * ui()) as i32;

        // 1. Save the bottom-corner backdrop (rounded shadow + wallpaper) BEFORE the
        //    opaque client blit squares off the rounded body.
        let mut corner_bg = core::mem::take(&mut self.ss_read);
        // Corner carving (backdrop save + per-pixel area-sampled coverage) only
        // pays off when the clip can actually show the bottom corner strip.
        let do_corners = !borderless
            && rad > 0
            && canvas.clip_intersects(rect.x, rect.y + rect.h as i32 - rad, rect.w, rad as u32);
        if do_corners {
            canvas.read_region(rect.x, rect.y + rect.h as i32 - rad, rect.w, rad as u32, &mut corner_bg);
        }

        // 2. Draw chrome + client content at 1× (split-borrow the Window fields).
        {
            let theme = &theme;
            let maximized = self.windows[i].state == WinState::Maximized;
            let Window { title, accent, icon, content, hot, wants_settings, .. } = &mut self.windows[i];
            let (accent, icon, hot, wants_settings) = (*accent, *icon, *hot, *wants_settings);
            Window::paint(canvas, theme, rect, &title[..], accent, icon, hot, true, borderless, wants_settings, content, focused, maximized);
        }
        // Until the client's first COMMIT its surface is still the zero-filled
        // segment: show the window body colour instead of a black slab.
        let wid = self.windows[i].id;
        if !borderless && self.externals.iter().any(|e| e.id == wid && !e.committed) {
            let cy = rect.y + title_h() as i32;
            let ch = rect.h.saturating_sub(title_h() + BORDER_W as u32);
            canvas.fill_rect(rect.x + BORDER_W, cy, rect.w.saturating_sub(2 * BORDER_W as u32), ch, palette::WIN_BODY());
        }
        self.ss_read = corner_bg;
        if borderless {
            return;
        }

        // 3. Round the bottom corners by restoring the saved backdrop in the cut-outs.
        if do_corners {
            self.carve_bottom_corners(canvas, rect, rad);
        }

        // 4. Overdraw the title bar at 2× supersampling (text, icons, controls,
        //    rounded top — crisper than the 1× pass above). Move the title/tabs
        //    out for the duration instead of cloning them: this runs every frame
        //    while a client streams commits, so per-frame String/Vec clones were
        //    pure heap churn. ss_titlebar only touches the ss_* scratch fields,
        //    never `windows`, so the swap is invisible to it.
        let title = core::mem::take(&mut self.windows[i].title);
        let tabs = core::mem::take(&mut self.windows[i].tabs);
        let accent = self.windows[i].accent;
        let icon = self.windows[i].icon;
        let hot = self.windows[i].hot;
        let wants_settings = self.windows[i].wants_settings;
        let maximized = self.windows[i].state == WinState::Maximized;
        let active_tab = self.windows[i].active_tab;
        if self.grab.is_some() {
            // Dragging/resizing → draw the title bar directly at 1× (identity
            // Pen), skipping the per-frame read-back/upscale/downsample of the
            // 2× tile — same snappier-frames trade as the shadow skip above.
            // The crisp 2× bar reappears on the drag-end full recompose.
            let mut pen = Pen { c: canvas, s: ui() as i32, ox: 0, oy: 0 };
            Window::paint_titlebar(&mut pen, to_logical(rect), &title, accent, icon, hot, wants_settings, focused, maximized, &tabs, active_tab);
        } else {
            self.ss_titlebar(canvas, rect, &title, accent, icon, hot, wants_settings, focused, maximized, &tabs, active_tab);
        }
        self.windows[i].title = title;
        self.windows[i].tabs = tabs;

        // No outline ring: it read as a stray light line and its 1px corner arc
        // clashed with the 8×8 carved bottom corners. The 2× title-bar tile (top
        // corners), the area-sampled carve (bottom corners) and the soft drop shadow
        // define the window cleanly with smooth, anti-aliased corners.
        let _ = (WIN_BORDER_FOCUS(), WIN_BORDER_DIM(), focused);
    }

    /// Restore the saved backdrop in the two bottom corner cut-outs of `r` (outside
    /// the `radius` arc), so an opaque client window gets rounded bottom corners
    /// (with the drop shadow preserved, since the saved strip includes it).
    pub(super) fn carve_bottom_corners(&self, canvas: &mut Canvas, r: Rect, radius: i32) {
        let stripw = r.w as i32;
        if radius <= 0 || self.ss_read.len() < (stripw * radius) as usize {
            return;
        }
        let cy = r.y + r.h as i32 - radius; // strip top (row 0 of the saved backdrop)
        // Arc center matches `stroke_round_rect_aa`'s (centered on the LAST pixel
        // row, not one past it) so the carved content edge and the drawn border
        // trace the exact same arc — no 1px double-edge / flattened radius.
        let cc_y = cy - 1;
        for &(ccx, bx) in &[(r.x + radius, r.x), (r.x + r.w as i32 - radius, r.x + r.w as i32 - radius)] {
            for j in 0..radius {
                for i in 0..radius {
                    let (px, py) = (bx + i, cy + j);
                    let sx = px - r.x;
                    if sx < 0 || sx >= stripw {
                        continue;
                    }
                    // Coverage INSIDE the rounded corner; blend the saved backdrop
                    // (wallpaper) over the squared-off content by the COMPLEMENT, so
                    // the corner is anti-aliased instead of a hard stair-step.
                    let cov = canvas.disc_coverage(px, py, ccx, cc_y, radius);
                    if cov < 255 {
                        let wp = self.ss_read[(j * stripw + sx) as usize] & 0x00ff_ffff;
                        canvas.blend_px(px, py, ((255 - cov) << 24) | wp);
                    }
                }
            }
        }
    }

    /// Render the window's title bar into a 2× offscreen tile (seeded with the
    /// current backbuffer), box-downsample it, and blit it back over the 1× title
    /// bar — genuine 2× supersampling of the title text / icons / controls.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn ss_titlebar(&mut self, canvas: &mut Canvas, rect: Rect, title: &str, accent: u32, icon: Icon, hot: i32, wants_settings: bool, focused: bool, maximized: bool, tabs: &[TabInfo], active_tab: usize) {
        let region = Rect::new(rect.x, rect.y, rect.w, title_h());
        // Skip the whole 2× pass (read-back, upscale, redraw, downsample) when
        // the damage clip can't show the title bar — e.g. a clock-tick recompose
        // clipped to the tray, or content streaming into another window.
        if region.w == 0 || !canvas.clip_intersects(region.x, region.y, region.w, region.h) {
            return;
        }
        let mut off = self.ss_off.take().unwrap_or_else(|| Canvas::new(1, 1));
        let mut tile = core::mem::take(&mut self.ss_tile);
        let mut src = core::mem::take(&mut self.ss_read);
        if let Some(f) = canvas.take_ttf() {
            off.set_ttf(f);
        }
        canvas.read_region(region.x, region.y, region.w, region.h, &mut src);
        off.resize(region.w * 2, region.h * 2);
        off.fill_upscaled(&src, region.w, 0, 0, 2);
        {
            // Chrome is drawn in logical units, scaled by 2 (supersampling) × the
            // UI scale into the physical-size tile.
            let u = ui() as i32;
            let mut pen = Pen { c: &mut off, s: 2 * u, ox: region.x / u, oy: region.y / u };
            Window::paint_titlebar(&mut pen, to_logical(rect), title, accent, icon, hot, wants_settings, focused, maximized, tabs, active_tab);
        }
        tile.clear();
        tile.resize((region.w * region.h) as usize, 0);
        off.resolve_downsample(2, &mut tile, region.w);
        canvas.blit_opaque(region.x, region.y, region.w, region.h, &tile);
        if let Some(f) = off.take_ttf() {
            canvas.set_ttf(f);
        }
        self.ss_off = Some(off);
        self.ss_tile = tile;
        self.ss_read = src;
    }

    /// Fast-path repaint: redraw a single external window (chrome + SHM content)
    /// with no wallpaper / other windows. Caller guarantees it's topmost.
    pub fn blit_window(&mut self, canvas: &mut Canvas, win_id: u32) -> Option<Rect> {
        let i = self.windows.iter().position(|w| w.id == win_id)?;
        if !self.is_shown(i) {
            return None;
        }
        let focused = self.focused_idx() == Some(i);
        self.paint_external(canvas, i, focused);
        Some(self.windows[i].rect)
    }

    /// Remove windows whose owning client process has died (killed/crashed without
    /// sending CLOSE) — otherwise the window lingers as an orphan. Returns true if
    /// any were reaped. Call periodically (cheap: one procinfo scan).
    pub fn reap_dead_externals(&mut self) -> bool {
        if self.externals.is_empty() {
            return false;
        }
        // `procinfo` enumerates by index, one call per entry, so a process
        // exiting mid-scan shifts every later entry down one slot and the scan
        // skips a LIVE pid (this tore down the terminal's window when the
        // greeter exited at login). A window is reaped only if its pid is
        // missing from two consecutive snapshots.
        let first = live_pids();
        let candidates: Vec<u32> = self
            .externals
            .iter()
            .filter(|e| !first.contains(&e.pid))
            .map(|e| e.id)
            .collect();
        if candidates.is_empty() {
            return false;
        }
        let second = live_pids();
        let dead: Vec<u32> = candidates
            .into_iter()
            .filter(|id| self.externals.iter().any(|e| e.id == *id && !second.contains(&e.pid)))
            .collect();
        if dead.is_empty() {
            return false;
        }
        sys::debug(alloc::format!("[compositor] reap_dead_externals: {} dead client window(s) {:?}", dead.len(), &dead).as_bytes());
        for id in dead {
            self.remove_external(id);
        }
        true
    }

    /// Send FOCUS deltas to external windows when the focused window changes.
    /// Call once per frame after input handling.
    pub fn sync_focus(&mut self) {
        let cur = self.focused_idx().map(|i| self.windows[i].id).unwrap_or(0);
        let cur_ext = if self.is_external(cur) { cur } else { 0 };
        if cur_ext == self.focused_external {
            return;
        }
        sys::debug(alloc::format!(
            "[compositor] focus change: external window {} -> {}",
            self.focused_external, cur_ext
        ).as_bytes());
        if self.focused_external != 0 {
            if let Some(pid) = self.external_pid(self.focused_external) {
                let _ = sys::msgsend(pid, wsproto::focus(self.focused_external, false).as_slice());
            }
        }
        if cur_ext != 0 {
            if let Some(pid) = self.external_pid(cur_ext) {
                let _ = sys::msgsend(pid, wsproto::focus(cur_ext, true).as_slice());
            }
        }
        self.focused_external = cur_ext;
    }
}

/// Pids currently visible through `procinfo` (one full enumeration pass).
fn live_pids() -> Vec<u64> {
    let mut out = Vec::new();
    let mut info = sys::ProcInfo::zeroed();
    let mut i = 0u64;
    while i < 1024 && sys::procinfo(i, &mut info) == 1 {
        out.push(info.pid);
        i += 1;
    }
    out
}
