//! Desktop-shell features layered on the window manager (a further
//! `impl WindowManager` block):
//!
//! * **Notifications** — sender identity (the IPC sender pid resolved to its
//!   process name), per-app mute + "senders seen" list (persisted in
//!   `DesktopConfig`), Do Not Disturb, transient toasts (top-right banners that
//!   slide in and out, ~5 s) and the notification center (history with
//!   per-item dismiss, scroll, Clear all, DND switch).
//! * **Quick settings** — tray panel with Ethernet / DND / dark mode /
//!   screenshot tiles and the volume slider.
//! * **Settings integration** — `poll_config` picks up changes the in-process
//!   Settings window saved (wallpaper, clock format/time zone, dark mode, DND,
//!   idle-lock timeout, pins) via `desktop_config::CONFIG_GEN`.
//! * **Screenshots** — the capture UI and PNG pipeline live in `capture.rs`;
//!   this file keeps the chunked file write (`PendingWrite`) and the saved /
//!   failed notification.
//! * **Idle locking**, the **guest session** flag, and launcher **pins/recents**.


/// Persistent, desktop-service-owned folder used when the user's
/// `~/Pictures` isn't writable by the compositor (created by the kernel at
/// boot; `/tmp` is RAM-only and cleared at boot, so it can't hold these).
pub(super) const SCREENSHOT_FALLBACK_DIR: &str = "/var/desktop/Screenshots";
use alloc::string::String;
use alloc::vec::Vec;

use crate::canvas::Canvas;
use crate::desktop_config::{self as dc, DesktopConfig};
use crate::widget::Rect;

use super::render::text_px_at;
use super::*;

/// How long a toast stays up, and its slide-in / slide-out phases (ms).
const TOAST_MS: i64 = 5000;
const TOAST_IN_MS: i64 = 260;
const TOAST_OUT_MS: i64 = 320;
const TOAST_W: i32 = 340;
const TOAST_H: i32 = 78;
const TOAST_GAP: i32 = 10;
const TOAST_TOP: i32 = 16;
const TOAST_MARGIN: i32 = 16;
const TOAST_MAX: usize = 3;

/// Notification-center list geometry.
const NC_LIST_TOP: i32 = 104;
const NC_ROW_H: i32 = 76;

/// Recently-launched apps remembered for the launcher.
const RECENT_MAX: usize = 5;

/// Uid the kernel gives the temporary guest session (`users::GUEST_UID`).
pub(super) const GUEST_UID: u32 = 65534;

/// A screenshot being written to disk a chunk per frame, so the desktop stays
/// responsive while a multi-megabyte PNG goes through the 64 KiB write path.
pub(super) struct PendingWrite {
    fd: i64,
    data: Vec<u8>,
    off: usize,
    path: String,
    name: String,
}

impl PendingWrite {
    pub(super) fn new(fd: i64, data: Vec<u8>, path: String, name: String) -> PendingWrite {
        PendingWrite { fd, data, off: 0, path, name }
    }
}

/// Bytes written per compositor frame (the kernel's per-call I/O limit).
const WRITE_CHUNK: usize = 64 * 1024;

/// How a posted notification is announced.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NotifyMode {
    /// Banner + sound unless Do Not Disturb.
    Normal,
    /// Banner even under Do Not Disturb (user-initiated feedback).
    Force,
    /// History only (the caller shows its own feedback).
    Silent,
}

/// A transient banner for notification `id`, born at `born_ms`.
pub(super) struct Toast {
    pub(super) id: u64,
    pub(super) born_ms: i64,
}

/// Monotonic milliseconds (vDSO uptime; falls back to the RTC second).
pub(super) fn now_ms() -> i64 {
    let t = sys::vdso_uptime_ms();
    if t >= 0 {
        t
    } else {
        sys::gettime() * 1000
    }
}

/// "123.4 MiB" / "512 KiB".
pub fn fmt_mib(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        alloc::format!("{}.{} GiB", bytes >> 30, ((bytes & ((1 << 30) - 1)) * 10) >> 30)
    } else if bytes >= 1 << 20 {
        alloc::format!("{}.{} MiB", bytes >> 20, ((bytes & 0xFFFFF) * 10) >> 20)
    } else {
        alloc::format!("{} KiB", bytes >> 10)
    }
}

/// An uptime as "3h 05m" / "3 h 05 min" / "٣ س ٠٥ د" (locale digits + units).
pub(super) fn fmt_uptime(secs: u64) -> String {
    let f = crate::i18n::fmt();
    let h = f.digits(&alloc::format!("{}", secs / 3600));
    let m = f.digits(&alloc::format!("{:02}", (secs / 60) % 60));
    alloc::format!("{} {}", trf("clock.dur_h", &h), trf("clock.dur_m", &m))
}

/// The displayed name of a notification sender. Senders are stored by their
/// English identity (per-app mute / "seen" lists key off it); known ones are
/// shown translated.
pub(crate) fn sender_display(app: &str) -> &str {
    match app {
        "System" => tr("shell.sender_system"),
        "Screenshot" => tr("shell.sender_screenshot"),
        "Desktop" => tr("shell.sender_desktop"),
        "Login" => tr("shell.sender_login"),
        _ => display_title(app),
    }
}

/// Ease-out cubic on a 0..=1000 fraction.
fn ease_out(t: i64) -> i64 {
    let u = 1000 - t.clamp(0, 1000);
    1000 - u * u / 1000 * u / 1000
}

/// Shorten `text` with "…" so it fits `maxw` px at `px` size.
pub(super) fn ellipsize_px(canvas: &mut Canvas, text: &str, px: u32, maxw: i32) -> String {
    if canvas.measure_text_px(text, px) <= maxw {
        return String::from(text);
    }
    let mut out = String::new();
    for ch in text.chars() {
        out.push(ch);
        let mut probe = out.clone();
        probe.push('…');
        if canvas.measure_text_px(&probe, px) > maxw {
            out.pop();
            break;
        }
    }
    out.push('…');
    out
}

/// Greedy word wrap into at most two lines (the second ellipsized).
fn wrap2(canvas: &mut Canvas, text: &str, px: u32, maxw: i32) -> (String, String) {
    let mut first = String::new();
    let mut rest = text;
    for (i, _) in text.char_indices().chain(core::iter::once((text.len(), ' '))) {
        let cand = &text[..i];
        if canvas.measure_text_px(cand.trim_end(), px) > maxw {
            break;
        }
        if i == text.len() || text[i..].starts_with(' ') {
            first = String::from(cand.trim_end());
            rest = text[i..].trim_start();
        }
    }
    if first.is_empty() {
        // One unbreakable word wider than the line.
        return (ellipsize_px(canvas, text, px, maxw), String::new());
    }
    (first, ellipsize_px(canvas, rest, px, maxw))
}

/// Friendly app name for a process path ("/Applications/filemanager" → "Files").
fn app_name_for(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    let known = match base {
        "filemanager" => "Files",
        "taskmanager" => "System Monitor",
        "compositor" => "System",
        "greeter" => "Login",
        _ => "",
    };
    if !known.is_empty() {
        return String::from(known);
    }
    let mut out = String::new();
    for (i, ch) in base.chars().enumerate() {
        if i == 0 {
            out.extend(ch.to_uppercase());
        } else {
            out.push(ch);
        }
    }
    if out.is_empty() {
        String::from("App")
    } else {
        out
    }
}

/// The sending process's display name (`procinfo` scan by pid).
fn sender_name(pid: u64) -> String {
    let mut info = sys::ProcInfo::zeroed();
    let mut i = 0u64;
    while i < 1024 && sys::procinfo(i, &mut info) == 1 {
        if info.pid == pid {
            let end = info.name.iter().position(|&c| c == 0).unwrap_or(info.name.len());
            return app_name_for(core::str::from_utf8(&info.name[..end]).unwrap_or("App"));
        }
        i += 1;
    }
    alloc::format!("Process {}", pid)
}

/// Home directory of the logged-in user (screenshots go to `<home>/Pictures`).
pub(super) fn session_home() -> String {
    let si = sys::session_info();
    let end = si.username.iter().position(|&b| b == 0).unwrap_or(si.username.len());
    let name = core::str::from_utf8(&si.username[..end]).unwrap_or("");
    if si.has_session == 0 || si.uid == 0 || name.is_empty() {
        String::from("/root")
    } else if si.uid == GUEST_UID {
        String::from("/tmp/guest")
    } else {
        alloc::format!("/Users/{}", name)
    }
}

fn cpath(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

/// Scale `img` to cover `w`×`h` (centre crop to the screen's aspect, then a
/// bilinear resample) — the wallpaper must be exactly screen-sized.
fn cover_scale(img: &crate::image::Image, w: u32, h: u32) -> Vec<u32> {
    if img.w == w && img.h == h {
        return img.px.clone();
    }
    // Crop the source to the target aspect ratio.
    let (sw, sh) = (img.w as u64, img.h as u64);
    let (cw, ch) = if sw * h as u64 > sh * w as u64 {
        ((sh * w as u64 / h as u64).max(1), sh)
    } else {
        (sw, (sw * h as u64 / w as u64).max(1))
    };
    let (ox, oy) = ((sw - cw) / 2, (sh - ch) / 2);
    let mut crop = Vec::with_capacity((cw * ch) as usize);
    for y in 0..ch {
        let s = ((oy + y) * sw + ox) as usize;
        crop.extend_from_slice(&img.px[s..s + cw as usize]);
    }
    let mut c = Canvas::new(w, h);
    c.blit_image_fit(0, 0, w, h, &crop, cw as u32, ch as u32, None);
    let mut out = Vec::new();
    c.capture_buf(&mut out);
    for p in out.iter_mut() {
        *p |= 0xFF00_0000;
    }
    out
}

impl WindowManager {
    // ── Notifications ────────────────────────────────────────────────────────

    /// NOTIFY from client process `pid`: resolve its identity, then post.
    pub(super) fn notify_from_pid(&mut self, pid: u64, title: String, body: String) {
        let app = sender_name(pid);
        self.post_notification(app, title, body);
    }

    /// Record + show a notification from `app`. A muted sender's notifications
    /// are dropped; with Do Not Disturb on they go to the history silently.
    pub fn post_notification(&mut self, app: String, title: String, body: String) {
        self.post_notification_ex(app, title, body, false);
    }

    /// `force_toast`: user-initiated feedback (a screenshot was saved) shows
    /// its banner even under Do Not Disturb.
    pub(super) fn post_notification_ex(&mut self, app: String, title: String, body: String, force_toast: bool) {
        self.post_notification_mode(app, title, body, if force_toast { NotifyMode::Force } else { NotifyMode::Normal });
    }

    fn post_notification_mode(&mut self, app: String, title: String, body: String, mode: NotifyMode) {
        let force_toast = mode == NotifyMode::Force;
        let mut cfg = DesktopConfig::load();
        // Remember every sender so Settings → Notifications can list it.
        if dc::csv_add(&mut cfg.notif_seen, &app) {
            cfg.save();
            self.cfg_gen = dc::config_gen(); // our own write: nothing to re-apply
        }
        if dc::csv_contains(&cfg.notif_muted, &app) {
            sys::debug(alloc::format!("[compositor] notification from muted app {:?} dropped", app).as_bytes());
            return;
        }
        let id = self.notif_seq;
        self.notif_seq += 1;
        self.notifications.push(Notification { id, app, title, body, at_secs: self.now_secs });
        if self.notifications.len() > MAX_NOTIFICATIONS {
            let excess = self.notifications.len() - MAX_NOTIFICATIONS;
            self.notifications.drain(0..excess);
        }
        let quiet = (self.dnd && !force_toast) || mode == NotifyMode::Silent;
        if !quiet {
            self.toasts.push(Toast { id, born_ms: now_ms() });
            if self.toasts.len() > TOAST_MAX {
                self.toasts.remove(0);
            }
            if cfg.notify_sound && !cfg.muted {
                sys::play_sound_asset("notify.wav");
            }
        }
        self.full_redraw = true;
    }

    /// Remove one notification from the history (and its toast).
    pub(super) fn dismiss_notification(&mut self, id: u64) {
        self.notifications.retain(|n| n.id != id);
        self.toasts.retain(|t| t.id != id);
        let max = self.notifications.len().saturating_sub(1);
        self.notif_scroll = self.notif_scroll.min(max);
        self.toast_damage = true;
    }

    pub(super) fn clear_notifications(&mut self) {
        self.notifications.clear();
        self.toasts.clear();
        self.notif_scroll = 0;
        self.toast_damage = true;
    }

    /// Turn Do Not Disturb on/off (persisted).
    pub(super) fn set_dnd(&mut self, on: bool) {
        self.dnd = on;
        if on {
            self.toasts.clear();
            self.toast_damage = true;
        }
        let mut cfg = DesktopConfig::load();
        cfg.dnd = on;
        cfg.save();
        self.cfg_gen = dc::config_gen();
        self.full_redraw = true;
    }

    /// Flip the light/dark shell theme (persisted).
    pub(super) fn toggle_dark(&mut self) {
        let on = !palette::is_dark();
        self.apply_dark(on);
        let mut cfg = DesktopConfig::load();
        cfg.dark_mode = on;
        cfg.theme_auto = false; // a manual choice ends "Automatic"
        cfg.save();
        self.cfg_gen = dc::config_gen();
    }

    fn apply_dark(&mut self, on: bool) {
        palette::set_dark(on);
        self.theme = palette::theme();
        // Every cached in-process surface was rendered with the old palette.
        for w in self.windows.iter_mut() {
            w.mark_dirty();
        }
        self.full_redraw = true;
    }

    /// Screen rect of toast slot `k` (0 = top) with its slide offset applied.
    fn toast_rect(&self, k: usize, t: &Toast, now: i64) -> Rect {
        let age = now - t.born_ms;
        let slide = if age < TOAST_IN_MS {
            // Slide in from beyond the right edge.
            (1000 - ease_out(age * 1000 / TOAST_IN_MS)) * (TOAST_W + TOAST_MARGIN + 24) as i64 / 1000
        } else if age > TOAST_MS - TOAST_OUT_MS {
            let f = (age - (TOAST_MS - TOAST_OUT_MS)) * 1000 / TOAST_OUT_MS;
            (1000 - ease_out(1000 - f)) * (TOAST_W + TOAST_MARGIN + 24) as i64 / 1000
        } else {
            0
        };
        // Top-right, sliding in from the right edge (top-left / left edge in RTL).
        let w = self.shell_w() as i32;
        let x = mirror_x(w - TOAST_MARGIN - TOAST_W + slide as i32, TOAST_W, 0, w);
        let y = TOAST_TOP + k as i32 * (TOAST_H + TOAST_GAP);
        Rect::new(x, y, TOAST_W as u32, TOAST_H as u32)
    }

    /// Everything a toast can paint (cards + shadows), for damage.
    pub(super) fn toast_area(&self) -> Rect {
        let w = self.shell_w() as i32;
        let x = (w - TOAST_MARGIN - TOAST_W - 24).max(0);
        let r = Rect::new(x, 0, (w - x).max(0) as u32, (TOAST_TOP + TOAST_MAX as i32 * (TOAST_H + TOAST_GAP) + 24) as u32);
        mirror_rect(r, Rect::new(0, 0, w.max(0) as u32, r.h))
    }

    /// Toasts in display order (newest on top) with their rects.
    fn toast_slots(&self) -> Vec<(u64, Rect)> {
        let now = now_ms();
        self.toasts.iter().rev().enumerate().map(|(k, t)| (t.id, self.toast_rect(k, t, now))).collect()
    }

    fn toast_close_rect(r: Rect) -> Rect {
        mirror_rect(Rect::new(r.x + r.w as i32 - 30, r.y + 8, 22, 22), r)
    }

    /// Advance toast animations / expiry. Returns their damage while anything
    /// moves (or just vanished), None when they're all settled.
    pub(super) fn animate_toasts(&mut self) -> Option<Rect> {
        if self.screen_w == 0 {
            return None;
        }
        let now = now_ms();
        let before = self.toasts.len();
        self.toasts.retain(|t| now - t.born_ms < TOAST_MS);
        let moving = self.toasts.iter().any(|t| {
            let age = now - t.born_ms;
            age < TOAST_IN_MS || age > TOAST_MS - TOAST_OUT_MS
        });
        let vanished = self.toasts.len() != before || core::mem::take(&mut self.toast_damage);
        if moving || vanished {
            Some(self.toast_area())
        } else {
            None
        }
    }

    pub(super) fn toasts_visible(&self) -> bool {
        !self.toasts.is_empty()
    }

    /// A click on a toast: × dismisses it; the body opens the notification
    /// center. Returns true if the click was a toast's.
    pub(super) fn toast_click(&mut self, mx: i32, my: i32) -> bool {
        for (id, r) in self.toast_slots() {
            if !r.contains(mx, my) {
                continue;
            }
            if Self::toast_close_rect(r).expand(4).contains(mx, my) {
                self.toasts.retain(|t| t.id != id);
            } else {
                self.toasts.clear();
                self.notif_scroll = 0;
                self.tray_panel = TrayPanel::Notifications;
                self.start_open = false;
                self.menu = None;
            }
            self.toast_damage = true;
            self.full_redraw = true;
            return true;
        }
        false
    }

    /// Draw the live toasts (top-right banners).
    pub(super) fn draw_toasts(&self, canvas: &mut Canvas) {
        for (id, r) in self.toast_slots() {
            let Some(n) = self.notifications.iter().find(|n| n.id == id) else { continue };
            if !canvas.clip_intersects_logical(r.x - 24, r.y - 24, r.w + 48, r.h + 48) {
                continue;
            }
            Self::popup_card(canvas, r);
            // App badge: an accent disc with the sender's initial (leading side).
            let app_name = sender_display(&n.app);
            let (bx, by) = (mirror_x(r.x + 13, 34, r.x, r.w as i32) + 17, r.y + r.h as i32 / 2);
            canvas.fill_circle_aa(bx, by, 17, design::mix(POP_BG(), accent(), 60));
            let init: String = app_name.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_default();
            let iw = canvas.measure_text_px(&init, 16);
            canvas.draw_text_px(bx - iw / 2, by - 9, &init, accent(), 16);
            let tx = r.x + 58;
            let maxw = r.w as i32 - 58 - 36;
            let app = ellipsize_px(canvas, app_name, 12, maxw);
            text_px_at(canvas, r, tx, r.y + 10, &app, accent(), 12);
            let title = ellipsize_px(canvas, &n.title, 15, maxw);
            text_px_at(canvas, r, tx, r.y + 28, &title, SHELF_TEXT(), 15);
            let body = ellipsize_px(canvas, &n.body, 13, maxw + 24);
            text_px_at(canvas, r, tx, r.y + 50, &body, SHELF_DIM(), 13);
            let c = Self::toast_close_rect(r);
            let (cx, cy) = (c.x + c.w as i32 / 2, c.y + c.h as i32 / 2);
            canvas.fill_circle_aa(cx, cy, 10, BTN_SECONDARY());
            canvas.line_aa(cx - 3, cy - 3, cx + 3, cy + 3, SHELF_DIM());
            canvas.line_aa(cx - 3, cy + 3, cx + 3, cy - 3, SHELF_DIM());
        }
    }

    // ── Notification center (bell popup) ─────────────────────────────────────

    pub(super) fn nc_dnd_switch(p: Rect) -> Rect {
        mirror_rect(Rect::new(p.x + p.w as i32 - 20 - 46, p.y + 58, 46, 26), p)
    }
    fn nc_rows(p: Rect) -> usize {
        ((p.h as i32 - NC_LIST_TOP - 12) / NC_ROW_H).max(1) as usize
    }
    fn nc_row_rect(p: Rect, k: usize) -> Rect {
        Rect::new(p.x + 12, p.y + NC_LIST_TOP + k as i32 * NC_ROW_H, p.w - 24, NC_ROW_H as u32)
    }
    fn nc_dismiss_rect(row: Rect) -> Rect {
        mirror_rect(Rect::new(row.x + row.w as i32 - 26, row.y + 2, 22, 22), row)
    }

    /// Notifications in display order (newest first) with their history index.
    fn nc_visible(&self, p: Rect) -> Vec<(usize, Rect)> {
        let n = self.notifications.len();
        (0..Self::nc_rows(p))
            .filter_map(|k| {
                let pos = self.notif_scroll + k; // 0 = newest
                if pos >= n {
                    return None;
                }
                Some((n - 1 - pos, Self::nc_row_rect(p, k)))
            })
            .collect()
    }

    pub(super) fn draw_notif_center(&self, canvas: &mut Canvas, p: Rect) {
        let pad = 20;
        text_px_at(canvas, p, p.x + pad, p.y + 22, tr("tray.notifications"), SHELF_TEXT(), 17);
        if !self.notifications.is_empty() {
            let clr = Self::notifpop_clear(p);
            canvas.fill_round_rect_aa(clr.x, clr.y, clr.w, clr.h, 13, BTN_SECONDARY());
            let label = ellipsize_px(canvas, tr("tray.clear_all"), 13, clr.w as i32 - 10);
            let cw = canvas.measure_text_px(&label, 13);
            canvas.draw_text_px(clr.x + (clr.w as i32 - cw) / 2, clr.y + 6, &label, SHELF_TEXT(), 13);
        }
        // Do Not Disturb row.
        text_px_at(canvas, p, p.x + pad, p.y + 61, tr("settings.dnd"), SHELF_TEXT(), 15);
        let sub = tr(if self.dnd { "shell.dnd_on_sub" } else { "shell.dnd_off_sub" });
        text_px_at(canvas, p, p.x + pad, p.y + 80, sub, SHELF_DIM(), 12);
        Self::popup_switch(canvas, Self::nc_dnd_switch(p), self.dnd);
        canvas.fill_rect(p.x + pad, p.y + 98, p.w - 2 * pad as u32, 1, POP_DIVIDER());

        if self.notifications.is_empty() {
            let ic_y = p.y + NC_LIST_TOP + (p.h as i32 - NC_LIST_TOP) / 2 - 30;
            canvas.fill_circle_aa(p.x + p.w as i32 / 2, ic_y, 22, BTN_SECONDARY());
            let ic = self.icons.as_ref();
            glyph_or(canvas, ic.map(|s| &s.bell), p.x + p.w as i32 / 2 - 11, ic_y - 11, 22, SHELF_DIM(), |_| {});
            let msg = tr("shell.all_caught_up");
            let mw = canvas.measure_text_px(msg, 15);
            canvas.draw_text_px(p.x + (p.w as i32 - mw) / 2, ic_y + 34, msg, SHELF_DIM(), 15);
            return;
        }
        let rows = self.nc_visible(p);
        for (i, row) in rows.iter() {
            let note = &self.notifications[*i];
            let row = *row;
            let (x, y) = (row.x + 8, row.y);
            let textw = row.w as i32 - 16 - 30;
            canvas.fill_circle_aa(mirror_x(x, 8, row.x, row.w as i32) + 4, y + 9, 4, accent());
            let ago = relative_time(self.now_secs, note.at_secs);
            let head = alloc::format!("{} · {}", sender_display(&note.app), ago);
            let head = ellipsize_px(canvas, &head, 12, textw);
            text_px_at(canvas, row, x + 14, y + 2, &head, accent(), 12);
            let title = ellipsize_px(canvas, &note.title, 15, textw);
            text_px_at(canvas, row, x + 14, y + 19, &title, SHELF_TEXT(), 15);
            let (l1, l2) = wrap2(canvas, &note.body, 13, textw + 18);
            text_px_at(canvas, row, x + 14, y + 40, &l1, SHELF_DIM(), 13);
            if !l2.is_empty() {
                text_px_at(canvas, row, x + 14, y + 56, &l2, SHELF_DIM(), 13);
            }
            let d = Self::nc_dismiss_rect(row);
            let (cx, cy) = (d.x + d.w as i32 / 2, d.y + d.h as i32 / 2);
            canvas.fill_circle_aa(cx, cy, 10, BTN_SECONDARY());
            canvas.line_aa(cx - 3, cy - 3, cx + 3, cy + 3, SHELF_DIM());
            canvas.line_aa(cx - 3, cy + 3, cx + 3, cy - 3, SHELF_DIM());
            canvas.fill_rect(row.x + 8, row.y + NC_ROW_H - 2, row.w - 16, 1, POP_DIVIDER());
        }
        let below = self.notifications.len().saturating_sub(self.notif_scroll + rows.len());
        if below > 0 || self.notif_scroll > 0 {
            let hint = if below > 0 {
                trf("shell.n_more_scroll", &crate::i18n::fmt().int(below as i64))
            } else {
                String::from(tr("shell.scroll_newer"))
            };
            let hw = canvas.measure_text_px(&hint, 12);
            canvas.draw_text_px(mirror_x(p.x + p.w as i32 - pad - hw, hw, p.x, p.w as i32), p.y + p.h as i32 - 18, &hint, SHELF_DIM(), 12);
        }
    }

    /// A click inside the notification center.
    pub(super) fn notif_center_click(&mut self, p: Rect, mx: i32, my: i32) {
        if !self.notifications.is_empty() && Self::notifpop_clear(p).contains(mx, my) {
            self.clear_notifications();
            return;
        }
        if Self::nc_dnd_switch(p).expand(6).contains(mx, my) {
            let on = !self.dnd;
            self.set_dnd(on);
            return;
        }
        for (i, row) in self.nc_visible(p) {
            if Self::nc_dismiss_rect(row).expand(4).contains(mx, my) {
                let id = self.notifications[i].id;
                self.dismiss_notification(id);
                return;
            }
        }
    }

    /// Mouse wheel over the notification center scrolls the history.
    pub(super) fn notif_center_scroll(&mut self, p: Rect, wheel: i32) {
        let max = self.notifications.len().saturating_sub(Self::nc_rows(p));
        let cur = self.notif_scroll as i32 - wheel;
        self.notif_scroll = cur.clamp(0, max as i32) as usize;
    }

    // ── Quick settings ───────────────────────────────────────────────────────

    /// Tile `i` (0 Ethernet, 1 DND, 2 dark mode, 3 screenshot) in the panel.
    // (Mirrored inside the panel for RTL — shared by painter and clicks.)
    pub(super) fn qs_tile(p: Rect, i: usize) -> Rect {
        let tw = (p.w as i32 - 40 - 10) / 2;
        let (col, row) = ((i % 2) as i32, (i / 2) as i32);
        mirror_rect(Rect::new(p.x + 20 + col * (tw + 10), p.y + 56 + row * 68, tw as u32, 58), p)
    }
    pub(super) fn qs_mute(p: Rect) -> Rect {
        mirror_rect(Rect::new(p.x + 20, p.y + 202, 32, 32), p)
    }
    pub(super) fn qs_slider(p: Rect) -> Rect {
        mirror_rect(Rect::new(p.x + 66, p.y + 215, (p.w as i32 - 66 - 26).max(0) as u32, 6), p)
    }
    pub(super) fn qs_settings(p: Rect) -> Rect {
        mirror_rect(Rect::new(p.x + p.w as i32 - 20 - 96, p.y + 16, 96, 26), p)
    }

    pub(super) fn draw_quick(&self, canvas: &mut Canvas, p: Rect) {
        text_px_at(canvas, p, p.x + 20, p.y + 22, tr("shell.quick_settings"), SHELF_TEXT(), 17);
        let s = Self::qs_settings(p);
        canvas.fill_round_rect_aa(s.x, s.y, s.w, s.h, 13, BTN_SECONDARY());
        let label = ellipsize_px(canvas, tr("app.settings"), 13, s.w as i32 - 10);
        let sw = canvas.measure_text_px(&label, 13);
        canvas.draw_text_px(s.x + (s.w as i32 - sw) / 2, s.y + 6, &label, SHELF_TEXT(), 13);

        let dark = palette::is_dark();
        let onoff = |on: bool| tr(if on { "common.on" } else { "common.off" });
        let tiles: [(&str, &str, bool); 4] = [
            (tr("settings.ethernet"), if !self.net_synced { "…" } else if self.wifi_on { tr("tray.connected") } else { tr("common.off") }, self.wifi_on),
            (tr("settings.dnd"), onoff(self.dnd), self.dnd),
            (tr("shell.dark_mode"), onoff(dark), dark),
            (tr("shell.screenshot"), tr("shell.capture_screen"), false),
        ];
        let ic = self.icons.as_ref();
        for (i, (label, sub, on)) in tiles.iter().enumerate() {
            let r = Self::qs_tile(p, i);
            let bg = if *on { accent() } else { BTN_SECONDARY() };
            canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, 14, bg);
            let fg = if *on { 0xFFFFFF } else { SHELF_TEXT() };
            let dim = if *on { design::mix(accent(), 0xFFFFFF, 200) } else { SHELF_DIM() };
            let (gx, gy) = (mirror_x(r.x + 12, 18, r.x, r.w as i32) + 9, r.y + r.h as i32 / 2);
            match i {
                0 => glyph_or(canvas, ic.map(|s| &s.wifi), gx - 9, gy - 9, 18, fg, |c| draw_wifi(c, gx - 9, gy, fg)),
                1 => {
                    // Crescent moon.
                    canvas.fill_circle_aa(gx, gy, 8, fg);
                    canvas.fill_circle_aa(gx + 4, gy - 3, 7, bg);
                }
                2 => {
                    // Half-filled circle (contrast glyph).
                    canvas.fill_circle_aa(gx, gy, 8, fg);
                    canvas.fill_circle_aa(gx, gy, 6, bg);
                    canvas.fill_rect(gx - 6, gy - 6, 6, 13, fg);
                }
                _ => {
                    // Camera.
                    canvas.fill_round_rect_aa((gx - 9) as i32, gy - 6, 18, 13, 3, fg);
                    canvas.fill_rect(gx - 3, gy - 8, 6, 3, fg);
                    canvas.fill_circle_aa(gx, gy, 4, bg);
                    canvas.fill_circle_aa(gx, gy, 2, fg);
                }
            }
            let maxw = r.w as i32 - 46;
            let l = ellipsize_px(canvas, label, 13, maxw);
            text_px_at(canvas, r, r.x + 40, r.y + 12, &l, fg, 13);
            let su = ellipsize_px(canvas, sub, 12, maxw);
            text_px_at(canvas, r, r.x + 40, r.y + 32, &su, dim, 12);
        }

        // Volume row: mute button + slider (same behaviour as the Sound popup).
        let mb = Self::qs_mute(p);
        let (mcx, mcy) = (mb.x + mb.w as i32 / 2, mb.y + mb.h as i32 / 2);
        let mbg = if self.muted { design::mix(POP_BG(), accent(), 40) } else { BTN_SECONDARY() };
        canvas.fill_circle_aa(mcx, mcy, mb.w / 2, mbg);
        let mcol = if self.muted { accent() } else { SHELF_TEXT() };
        glyph_or(canvas, ic.map(|set| &set.volume), mcx - 9, mcy - 9, 18, mcol, |_| {});
        if self.muted {
            canvas.line_aa(mcx - 9, mcy - 9, mcx + 9, mcy + 9, mcol);
        }
        let fcol = if self.muted { SHELF_DIM() } else { accent() };
        Self::draw_slider(canvas, Self::qs_slider(p), self.volume, fcol);
    }

    /// A press inside the quick-settings panel.
    pub(super) fn quick_click(&mut self, p: Rect, mx: i32, my: i32, w: u32, h: u32) {
        let sl = Self::qs_slider(p);
        let band = Rect::new(sl.x - 10, sl.y - 16, sl.w + 20, sl.h + 32);
        if band.contains(mx, my) {
            self.vol_drag = true;
            self.set_volume_track(sl, mx);
            return;
        }
        if Self::qs_mute(p).contains(mx, my) {
            self.toggle_mute();
            return;
        }
        if Self::qs_settings(p).contains(mx, my) {
            self.tray_panel = TrayPanel::None;
            self.open_settings_at(settings_panel::Tab::Theme, w, h);
            return;
        }
        for i in 0..4 {
            if !Self::qs_tile(p, i).contains(mx, my) {
                continue;
            }
            self.play_click();
            match i {
                0 => {
                    let on = !self.wifi_on;
                    self.set_wifi(on);
                }
                1 => {
                    let on = !self.dnd;
                    self.set_dnd(on);
                }
                2 => self.toggle_dark(),
                _ => self.request_screenshot(),
            }
            return;
        }
    }

    /// The volume slider of whichever popup is open (Sound or quick settings).
    pub(super) fn open_volume_slider(&self, w: u32, h: u32) -> Option<Rect> {
        match self.tray_panel {
            TrayPanel::Volume => Some(Self::volpop_slider(self.tray_popup_rect(TrayPanel::Volume, w, h))),
            TrayPanel::Quick => Some(Self::qs_slider(self.tray_popup_rect(TrayPanel::Quick, w, h))),
            _ => None,
        }
    }

    // ── Settings integration ─────────────────────────────────────────────────

    /// Pick up changes saved by the Settings window (one atomic load per
    /// frame; the file is only re-read when the generation moved). Returns
    /// true if anything visible changed (a full recompose is queued too).
    pub fn poll_config(&mut self) -> bool {
        self.poll_file_locale();
        let relocalized = self.check_locale();
        let g = dc::config_gen();
        if g == self.cfg_gen {
            return relocalized;
        }
        self.cfg_gen = g;
        let c = DesktopConfig::load();
        let mut changed = false;
        if c.clock_24h != self.clock_24h || c.tz_offset_min != self.tz_offset_min {
            self.clock_24h = c.clock_24h;
            self.tz_offset_min = c.tz_offset_min;
            self.set_time(sys::gettime());
            changed = true;
        }
        if c.dark_mode != palette::is_dark() {
            self.apply_dark(c.dark_mode);
            changed = true;
        }
        if c.dnd != self.dnd {
            self.dnd = c.dnd;
            if c.dnd {
                self.toasts.clear();
                self.toast_damage = true;
            }
            changed = true;
        }
        self.idle_lock_min = c.idle_lock_min;
        if self.screen_w > 0 && self.refresh_ui_scale(self.screen_w, self.screen_h) {
            changed = true;
        }
        self.pinned = dc::csv_items(&c.pinned).iter().map(|s| String::from(*s)).collect();
        self.recent = dc::csv_items(&c.recent).iter().map(|s| String::from(*s)).collect();
        if self.logged_in && c.wallpaper_path() != self.wallpaper_path {
            self.load_wallpaper();
            changed = true;
        }
        if changed {
            self.full_redraw = true;
        }
        changed || relocalized
    }

    /// The UI locale changed (Settings → Language sets it live in this
    /// process): rebuild every cached string / geometry and redraw everything.
    /// Called each frame from `poll_config` (one atomic load when unchanged).
    /// Every ~2 s, adopt a UI language written to desktop.conf by ANOTHER
    /// process (CLI, an app). Only a change of the file's own value counts, so
    /// a choice this process made but could not persist is never reverted.
    fn poll_file_locale(&mut self) {
        use core::sync::atomic::{AtomicI64, AtomicU8, Ordering};
        static LAST_MS: AtomicI64 = AtomicI64::new(0);
        static FILE_LOCALE: AtomicU8 = AtomicU8::new(0xFF);
        let now = sys::vdso_uptime_ms();
        if now - LAST_MS.load(Ordering::Relaxed) < 2000 {
            return;
        }
        LAST_MS.store(now, Ordering::Relaxed);
        let loc = DesktopConfig::load_file().locale;
        let prev = FILE_LOCALE.swap(loc, Ordering::Relaxed);
        if prev != 0xFF && prev != loc {
            crate::i18n::set_locale_id(loc);
        }
    }

    fn check_locale(&mut self) -> bool {
        let loc = crate::i18n::locale();
        if loc == self.locale_seen {
            return false;
        }
        let flipped = loc.is_rtl() != self.locale_seen.is_rtl();
        self.locale_seen = loc;
        // The tray clock string (and so the tray width) and the launcher's
        // blurred snapshot of the old layout.
        self.clock = fmt_clock(self.now_secs, self.clock_24h);
        self.launcher_blur = Vec::new();
        // Open menus / tooltips hold text (and geometry) in the old language.
        self.menu = None;
        self.tooltip = None;
        // In-process windows cache their rendered title bar + content.
        for w in self.windows.iter_mut() {
            w.mark_dirty();
        }
        if flipped {
            self.on_direction_changed();
        }
        self.full_redraw = true;
        true
    }

    /// (Re)load the desktop wallpaper from `DesktopConfig::wallpaper_path()`
    /// (any format the image decoders handle, scaled to cover the screen),
    /// falling back to the built-in wallpaper, then to the gradient.
    pub fn load_wallpaper(&mut self) {
        const DEFAULT: &str = "/etc/system/assets/wallpaper.bmp";
        let cfg = DesktopConfig::load();
        let want = String::from(cfg.wallpaper_path());
        let (sw, sh) = match sys::fb_info() {
            Some(i) => (i.width, i.height),
            None => (self.screen_w, self.screen_h),
        };
        if sw == 0 || sh == 0 {
            return;
        }
        let mut tried: Vec<&str> = Vec::new();
        if !want.is_empty() {
            tried.push(want.as_str());
        }
        tried.push(DEFAULT);
        for path in tried {
            let Some(bytes) = sys::read_file_all(&cpath(path)) else {
                sys::debug(alloc::format!("[compositor] wallpaper {:?} unreadable", path).as_bytes());
                continue;
            };
            match crate::image::decode(&bytes) {
                Ok(img) => {
                    drop(bytes);
                    let px = cover_scale(&img, sw, sh);
                    self.set_wallpaper(sw, sh, px);
                    sys::debug(alloc::format!("[compositor] wallpaper loaded from {} ({}x{})", path, img.w, img.h).as_bytes());
                    self.wallpaper_path = want;
                    self.launcher_blur = Vec::new();
                    self.full_redraw = true;
                    return;
                }
                Err(_) => sys::debug(alloc::format!("[compositor] wallpaper {:?} failed to decode", path).as_bytes()),
            }
        }
        // Nothing decodable: the compose path draws the gradient.
        self.wallpaper = Vec::new();
        self.wallpaper_path = want;
        self.full_redraw = true;
    }

    // ── Screenshots (file side; the capture UI is in capture.rs) ────────────

    /// Per-frame background work: the screenshot pipeline (PNG encoding,
    /// clipboard, timer, toast expiry) and the next chunk of a pending file
    /// write. Returns true when the screen needs repainting.
    pub fn pump_background_io(&mut self) -> bool {
        let cap = self.pump_capture();
        cap | self.pump_write()
    }

    /// Write the next chunk of a pending screenshot (call once per frame).
    /// Returns true when it just finished (its toast needs a repaint).
    fn pump_write(&mut self) -> bool {
        let Some(mut p) = self.shot_write.take() else { return false };
        let end = (p.off + WRITE_CHUNK).min(p.data.len());
        let n = sys::write(p.fd, &p.data[p.off..end]);
        if n > 0 {
            p.off += n as usize;
        }
        if n <= 0 || p.off >= p.data.len() {
            self.finish_write(p, false);
            return true;
        }
        self.shot_write = Some(p);
        false
    }

    pub(super) fn finish_write(&mut self, mut p: PendingWrite, drain: bool) {
        while drain && p.off < p.data.len() {
            let end = (p.off + WRITE_CHUNK).min(p.data.len());
            let n = sys::write(p.fd, &p.data[p.off..end]);
            if n <= 0 {
                break;
            }
            p.off += n as usize;
        }
        sys::close(p.fd);
        let ok = p.off >= p.data.len();
        self.screenshot_done(ok, &p.path, &p.name, p.data.len());
    }

    pub(super) fn screenshot_done(&mut self, ok: bool, path: &str, name: &str, bytes: usize) {
        sys::debug(alloc::format!("[compositor] screenshot {} -> {} ({} bytes)", if ok { "saved" } else { "FAILED" }, path, bytes).as_bytes());
        let (title, body) = if ok {
            let shown = if path.contains("/Pictures/") { alloc::format!("Pictures/{}", name) } else { String::from(path) };
            (String::from(tr("shell.screenshot_saved")), shown)
        } else {
            (String::from(tr("shell.screenshot_failed")), trf("shell.couldnt_write", path))
        };
        // Success: the thumbnail toast already shows it — record it in the
        // notification center without a banner. Failure: a banner.
        self.post_notification_mode(String::from("Screenshot"), title, body, if ok { NotifyMode::Silent } else { NotifyMode::Force });
        self.shot_saved(ok, path);
    }

    // ── Idle locking / session ───────────────────────────────────────────────

    /// Any keyboard/mouse activity (resets the idle-lock timer).
    pub fn note_input(&mut self, secs: i64) {
        self.last_input_secs = secs;
    }

    /// The lock screen (a greeter we spawned) is up or starting.
    pub fn lock_active(&self) -> bool {
        self.login_pid != 0 && sys::process_alive(self.login_pid)
    }

    /// Call about once a second: locks the session after the configured idle
    /// time (Settings → Display → Automatic lock). Returns true if it locked.
    pub fn idle_tick(&mut self, secs: i64) -> bool {
        if !self.logged_in || self.idle_lock_min == 0 {
            return false;
        }
        if secs - self.last_input_secs < self.idle_lock_min as i64 * 60 {
            return false;
        }
        if self.lock_active() {
            self.last_input_secs = secs;
            return false;
        }
        sys::debug(alloc::format!("[compositor] idle for {} min: locking the session", self.idle_lock_min).as_bytes());
        self.last_input_secs = secs;
        self.show_login_overlay();
        self.full_redraw = true;
        true
    }

    /// Whether the active session is the temporary guest session (its home is
    /// wiped when it ends). Read from the kernel's session at login.
    pub fn refresh_session_kind(&mut self) {
        let si = sys::session_info();
        self.guest_session = si.has_session == 1 && si.uid == GUEST_UID;
        self.last_input_secs = sys::gettime();
    }

    // ── Launcher pins / recents ──────────────────────────────────────────────

    /// Record a launch for the launcher's "Recent" row (persisted).
    pub(super) fn note_launch(&mut self, app_idx: usize) {
        let title = DOCK[app_idx].title;
        if self.recent.first().map(|s| s.as_str()) == Some(title) {
            return;
        }
        let mut cfg = DesktopConfig::load();
        dc::csv_push_front(&mut cfg.recent, title, RECENT_MAX);
        cfg.save();
        self.cfg_gen = dc::config_gen();
        self.recent = dc::csv_items(&cfg.recent).iter().map(|s| String::from(*s)).collect();
    }

    pub(super) fn is_pinned(&self, app_idx: usize) -> bool {
        self.pinned.iter().any(|p| p == DOCK[app_idx].title)
    }

    /// Pin / unpin an app on the launcher (persisted).
    pub(super) fn toggle_pin(&mut self, app_idx: usize) {
        let title = DOCK[app_idx].title;
        let mut cfg = DesktopConfig::load();
        if !dc::csv_remove(&mut cfg.pinned, title) {
            dc::csv_add(&mut cfg.pinned, title);
        }
        cfg.save();
        self.cfg_gen = dc::config_gen();
        self.pinned = dc::csv_items(&cfg.pinned).iter().map(|s| String::from(*s)).collect();
        self.launcher_hover = None;
        self.full_redraw = true;
    }

    fn dock_index_of(title: &str) -> Option<usize> {
        DOCK.iter().position(|a| a.title == title)
    }

    /// The launcher's tiles (DOCK index + rect) and section headings. While
    /// searching it is the plain filtered grid; otherwise Pinned and Recent
    /// rows (when non-empty) sit above "All apps".
    pub(super) fn launcher_layout(&self, w: u32) -> (Vec<(usize, Rect)>, Vec<(&'static str, i32)>) {
        self.launcher_layout_at(w, self.launcher_scroll_eff(w))
    }

    /// `launcher_scroll`, clamped to what the current content can scroll.
    pub(super) fn launcher_scroll_eff(&self, w: u32) -> i32 {
        self.launcher_scroll.clamp(0, self.launcher_max_scroll(w))
    }

    /// How far the launcher's app area can scroll (0 when everything fits).
    pub(super) fn launcher_max_scroll(&self, w: u32) -> i32 {
        let (tiles, _) = self.launcher_layout_at(w, 0);
        let mut bottom = tiles.iter().map(|(_, r)| r.y + r.h as i32).max().unwrap_or(LAUNCHER_TOP);
        let n_set = self.launcher_settings().len();
        if n_set > 0 {
            bottom += 34 + n_set as i32 * super::layout::SETTINGS_ROW_H;
        }
        let (_, band_bottom) = Self::launcher_band(self.shell_h());
        (bottom + 12 - band_bottom).max(0)
    }

    /// Wheel over the launcher: scroll its app area.
    pub(super) fn launcher_wheel(&mut self, w: u32, delta: i32) -> bool {
        let max = self.launcher_max_scroll(w);
        let old = self.launcher_scroll.clamp(0, max);
        self.launcher_scroll = (old - delta * 48).clamp(0, max);
        self.launcher_scroll != old
    }

    fn launcher_layout_at(&self, w: u32, scroll: i32) -> (Vec<(usize, Rect)>, Vec<(&'static str, i32)>) {
        let cols = Self::launcher_cols(w);
        let mut tiles = Vec::new();
        let mut heads = Vec::new();
        let pinned: Vec<usize> = self.pinned.iter().filter_map(|t| Self::dock_index_of(t)).take(cols).collect();
        let recent: Vec<usize> = self
            .recent
            .iter()
            .filter_map(|t| Self::dock_index_of(t))
            .filter(|i| !pinned.contains(i))
            .take(cols)
            .collect();
        if !self.launcher_query.is_empty() || (pinned.is_empty() && recent.is_empty()) {
            let apps = self.launcher_apps();
            for (k, &ai) in apps.iter().enumerate() {
                tiles.push((ai, Self::launcher_cell(k, apps.len(), w, scroll)));
            }
            return (tiles, heads);
        }
        const CW: i32 = LAUNCHER_CELL_W;
        const CH: i32 = 108; // compact cells for the sectioned view
        const HEAD: i32 = 26;
        let gw = cols as i32 * CW;
        let gx = (w as i32 - gw) / 2;
        let mut y = LAUNCHER_TOP + 2 - scroll;
        let section = |title: &'static str, apps: &[usize], y: &mut i32, tiles: &mut Vec<(usize, Rect)>, heads: &mut Vec<(&'static str, i32)>| {
            if apps.is_empty() {
                return;
            }
            heads.push((title, *y));
            *y += HEAD;
            for (k, &ai) in apps.iter().enumerate() {
                let (col, row) = ((k % cols) as i32, (k / cols) as i32);
                // Rows run right-to-left in RTL.
                tiles.push((ai, Rect::new(mirror_x(gx + col * CW, CW, gx, gw), *y + row * CH, CW as u32, CH as u32)));
            }
            *y += ((apps.len() + cols - 1) / cols) as i32 * CH + 6;
        };
        // Headings are i18n keys (translated when drawn).
        section("launcher.pinned", &pinned, &mut y, &mut tiles, &mut heads);
        section("launcher.recent", &recent, &mut y, &mut tiles, &mut heads);
        let all: Vec<usize> = (0..DOCK.len()).collect();
        section("launcher.all_apps", &all, &mut y, &mut tiles, &mut heads);
        (tiles, heads)
    }

    /// DOCK index of the launcher tile under the pointer (only inside the
    /// visible app area).
    pub(super) fn launcher_tile_at(&self, mx: i32, my: i32, w: u32) -> Option<usize> {
        let (t, b) = Self::launcher_band(self.shell_h());
        if my < t || my >= b {
            return None;
        }
        self.launcher_layout(w).0.iter().find(|(_, r)| r.contains(mx, my)).map(|(ai, _)| *ai)
    }

    /// Right-click on a launcher tile: pin/unpin menu.
    pub(super) fn open_launcher_menu(&mut self, mx: i32, my: i32, app_idx: usize) {
        self.launcher_menu_app = Some(app_idx);
        let label = tr(if self.is_pinned(app_idx) { "menu.unpin_launcher" } else { "menu.pin_launcher" });
        self.open_menu(mx, my, alloc::vec![MenuItem::new(label, MenuAction::LauncherPin)], None);
    }
}
