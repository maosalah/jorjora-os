//! Desktop-shell configuration persisted to `/etc/system/desktop.conf`.
//!
//! Same tiny `key=value` text format as `settings::TermConfig` (inspectable,
//! forward-compatible: unknown keys ignored, missing keys fall back to
//! defaults). Owned by the compositor: tray volume, the notification-sound
//! toggle, the theme accent, and everything under Settings → Mouse/Keyboard/
//! Accessibility.

use alloc::string::String;

use crate::sys;

pub const CONFIG_PATH: &[u8] = b"/etc/system/desktop.conf\0";

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DesktopConfig {
    pub volume: i32,        // 0..100
    pub muted: bool,        // output muted (volume kept so unmute restores it)
    pub notify_sound: bool, // play notify.wav on a new notification
    pub click_sound: bool,  // play click.wav on control activations

    pub accent_idx: u8, // index into design::color::ACCENT_PRESETS, or ACCENT_CUSTOM
    /// The custom accent (0xRRGGBB) used when `accent_idx == ACCENT_CUSTOM`
    /// (Settings → Theme → Custom hue).
    pub accent_rgb: u32,
    /// Light/dark follows the time of day (dark from 19:00 to 07:00 local):
    /// the shell re-evaluates it once a minute (`sync_auto_theme`) and keeps
    /// `dark_mode` in step, so everything that reads `dark_mode` just works.
    pub theme_auto: bool,

    pub mouse_speed: i32,      // 25..400 (%) — see drivers::mouse::set_speed
    pub swap_buttons: bool,    // left-handed mode: swap primary/secondary click
    pub ctrl_click_right: bool, // Ctrl+Left-click acts as a right-click
    pub double_click_ms: i32,  // max gap between clicks to count as a double-click
    pub scroll_speed: i32,     // 25..400 (%) multiplier on wheel delta
    pub scroll_natural: bool,  // reversed ("natural"/Mac-style) scroll direction

    pub kbd_repeat_rate: u8,  // 0..31, 0=fastest (~30Hz) .. 31=slowest (~2Hz)
    pub kbd_repeat_delay: u8, // 0..3 → 250/500/750/1000ms before repeat starts
    pub kbd_layout: u8,       // mikro_abi::KBD_LAYOUT_* (0 = US) — see sys::kbd_set_layout

    pub reduce_motion: bool, // skip window open/close/minimize animations
    pub larger_text: bool,   // scale up text in the Settings app itself

    /// eth0 configured manually (true) or by DHCP (false). The static values
    /// are re-applied at every boot by `apply_network`.
    pub net_static: bool,
    pub net_ip: [u8; 4],
    pub net_mask: [u8; 4],
    pub net_gw: [u8; 4],
    pub net_dns: [u8; 4],

    /// Desktop wallpaper image path (NUL-padded UTF-8; empty = the built-in
    /// `/etc/system/assets/wallpaper.bmp`). Written by Settings → Wallpaper;
    /// the compositor should read it via [`DesktopConfig::wallpaper_path`].
    pub wallpaper: [u8; 128],
    /// Clock format: 24-hour (true) or 12-hour with AM/PM (false).
    pub clock_24h: bool,
    /// Local time = UTC + this many minutes (-720..=840), Settings → Date & Time.
    pub tz_offset_min: i32,
    /// UI scale in percent (100/125/150/200), Settings → Display. Persisted
    /// only — not yet applied by the compositor.
    pub ui_scale: u16,
    /// UI locale: 0 = English, 1 = Français, 2 = العربية. Persisted only —
    /// there is no string catalog yet.
    pub locale: u8,

    /// Dark shell chrome + Settings (quick settings / Settings → Theme).
    pub dark_mode: bool,
    /// Do Not Disturb: notifications go to the history silently (no toast,
    /// no chime). Toggled from quick settings, the notification center and
    /// Settings → Notifications.
    pub dnd: bool,
    /// Lock the screen after this many idle minutes (0 = never).
    pub idle_lock_min: u16,
    /// System-wide text size in percent (100/115/130/150) — Settings →
    /// Accessibility. Honoured by the widget toolkit (`widget::text_scale_pct`,
    /// `Theme::px`) and by apps' text helpers.
    pub text_scale: u16,
    /// Put the display to sleep after this many idle minutes (0 = never) —
    /// Settings → Power. Read by the shell's idle timer.
    pub idle_sleep_min: u16,
    /// Notification senders seen so far (comma-separated app names) — the
    /// list Settings → Notifications offers per-app muting for.
    pub notif_seen: [u8; 192],
    /// Muted notification senders (comma-separated app names): their
    /// notifications are dropped entirely.
    pub notif_muted: [u8; 192],
    /// Apps pinned to the top of the launcher (comma-separated titles).
    pub pinned: [u8; 160],
    /// Recently launched apps, most recent first (comma-separated titles).
    pub recent: [u8; 160],
    /// Last window geometry per app, comma-separated `Title=x/y/w/h` entries
    /// (outer window rect, physical pixels). Written by the window manager
    /// when a move/resize ends or a window closes; new windows of that app
    /// open there (clamped to the work area). See `geometry_for`.
    pub geometry: [u8; 384],
    /// Display mode chosen in Settings → Display (0×0 = the boot default).
    /// Persisted by the compositor after `sys::set_display_mode` succeeds and
    /// re-applied at its next start.
    pub display_w: u16,
    pub display_h: u16,
}

/// Bumped on every successful `save()`, so the compositor can notice a change
/// made by the in-process Settings window (wallpaper, clock format, dark mode,
/// DND, idle lock…) with one atomic load per frame instead of a file poll.
pub static CONFIG_GEN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// The current config generation (see `CONFIG_GEN`).
pub fn config_gen() -> u32 {
    CONFIG_GEN.load(core::sync::atomic::Ordering::Relaxed)
}

/// The last config this process saved. `load()` prefers it over the file, so
/// a change made in Settings takes effect for the whole session even when the
/// file can't be written (the compositor runs as a service uid that may lack
/// write access to `/etc/system`). GUI processes are single-threaded.
struct SessionCache(core::cell::UnsafeCell<Option<DesktopConfig>>);
unsafe impl Sync for SessionCache {}
static SESSION_CACHE: SessionCache = SessionCache(core::cell::UnsafeCell::new(None));
static PERSIST_WARNED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

impl Default for DesktopConfig {
    fn default() -> Self {
        DesktopConfig {
            volume: 78,
            muted: false,
            notify_sound: true,
            click_sound: true,
            accent_idx: 0,
            accent_rgb: 0x6E56E8,
            theme_auto: false,
            mouse_speed: 100,
            swap_buttons: false,
            ctrl_click_right: false,
            double_click_ms: 400,
            scroll_speed: 100,
            scroll_natural: false,
            kbd_repeat_rate: 0,
            kbd_repeat_delay: 1,
            kbd_layout: 0,
            reduce_motion: false,
            larger_text: false,
            net_static: false,
            net_ip: [0; 4],
            net_mask: [255, 255, 255, 0],
            net_gw: [0; 4],
            net_dns: [0; 4],
            wallpaper: [0; 128],
            clock_24h: true,
            tz_offset_min: 0,
            ui_scale: 100,
            locale: 0,
            dark_mode: false,
            dnd: false,
            idle_lock_min: 10,
            text_scale: 100,
            idle_sleep_min: 0,
            notif_seen: [0; 192],
            notif_muted: [0; 192],
            pinned: [0; 160],
            recent: [0; 160],
            geometry: [0; 384],
            display_w: 0,
            display_h: 0,
        }
    }
}

impl DesktopConfig {
    /// Load from `/etc/system/desktop.conf`, falling back to defaults for any
    /// missing/invalid keys (and entirely if the file does not yet exist).
    pub fn load() -> DesktopConfig {
        if let Some(c) = unsafe { *SESSION_CACHE.0.get() } {
            return c;
        }
        Self::load_file()
    }

    /// Read `/etc/system/desktop.conf` itself (ignoring this process's cache).
    pub fn load_file() -> DesktopConfig {
        let mut cfg = DesktopConfig::default();
        let Some(bytes) = sys::read_file(CONFIG_PATH) else {
            return cfg;
        };
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            let (key, val) = (key.trim(), val.trim());
            match key {
                "volume" => cfg.volume = val.parse().unwrap_or(cfg.volume).clamp(0, 100),
                "notify_sound" => cfg.notify_sound = val != "0" && val != "false",
                "muted" => cfg.muted = val != "0" && val != "false",
                "click_sound" => cfg.click_sound = val != "0" && val != "false",
                "net_static" => cfg.net_static = val != "0" && val != "false",
                "net_ip" => cfg.net_ip = parse_ipv4(val).unwrap_or(cfg.net_ip),
                "net_mask" => cfg.net_mask = parse_ipv4(val).unwrap_or(cfg.net_mask),
                "net_gw" => cfg.net_gw = parse_ipv4(val).unwrap_or(cfg.net_gw),
                "net_dns" => cfg.net_dns = parse_ipv4(val).unwrap_or(cfg.net_dns),
                "accent_idx" => {
                    let v: u8 = val.parse().unwrap_or(cfg.accent_idx);
                    let n = crate::design::color::ACCENT_PRESETS.len() as u8;
                    cfg.accent_idx = if v == ACCENT_CUSTOM { v } else { v.min(n - 1) };
                }
                "accent_rgb" => {
                    let v = val.trim_start_matches('#');
                    cfg.accent_rgb = u32::from_str_radix(v, 16).map_or(cfg.accent_rgb, |c| c & 0x00FF_FFFF);
                }
                "theme_auto" => cfg.theme_auto = val != "0" && val != "false",
                "mouse_speed" => cfg.mouse_speed = val.parse().unwrap_or(cfg.mouse_speed).clamp(25, 400),
                "swap_buttons" => cfg.swap_buttons = val != "0" && val != "false",
                "ctrl_click_right" => cfg.ctrl_click_right = val != "0" && val != "false",
                "double_click_ms" => cfg.double_click_ms = val.parse().unwrap_or(cfg.double_click_ms).clamp(150, 800),
                "scroll_speed" => cfg.scroll_speed = val.parse().unwrap_or(cfg.scroll_speed).clamp(25, 400),
                "scroll_natural" => cfg.scroll_natural = val != "0" && val != "false",
                "kbd_repeat_rate" => cfg.kbd_repeat_rate = val.parse().unwrap_or(cfg.kbd_repeat_rate).min(31),
                "kbd_repeat_delay" => cfg.kbd_repeat_delay = val.parse().unwrap_or(cfg.kbd_repeat_delay).min(3),
                "kbd_layout" => {
                    let id: u8 = val.parse().unwrap_or(cfg.kbd_layout);
                    cfg.kbd_layout = if id < mikro_abi::KBD_LAYOUT_COUNT { id } else { 0 };
                }
                "reduce_motion" => cfg.reduce_motion = val != "0" && val != "false",
                "larger_text" => cfg.larger_text = val != "0" && val != "false",
                "wallpaper" => cfg.set_wallpaper(val),
                "clock_24h" => cfg.clock_24h = val != "0" && val != "false",
                "tz_offset_min" => cfg.tz_offset_min = val.parse().unwrap_or(cfg.tz_offset_min).clamp(-720, 840),
                "ui_scale" => {
                    let v: u16 = val.parse().unwrap_or(cfg.ui_scale);
                    cfg.ui_scale = if matches!(v, 100 | 125 | 150 | 200) { v } else { 100 };
                }
                "locale" => cfg.locale = val.parse().unwrap_or(cfg.locale).min(2),
                "dark_mode" => cfg.dark_mode = val != "0" && val != "false",
                "dnd" => cfg.dnd = val != "0" && val != "false",
                "idle_lock_min" => cfg.idle_lock_min = val.parse().unwrap_or(cfg.idle_lock_min).min(240),
                "text_scale" => {
                    let v: u16 = val.parse().unwrap_or(cfg.text_scale);
                    cfg.text_scale = if matches!(v, 100 | 115 | 130 | 150) { v } else { 100 };
                }
                "idle_sleep_min" => cfg.idle_sleep_min = val.parse().unwrap_or(cfg.idle_sleep_min).min(240),
                "notif_seen" => set_csv(&mut cfg.notif_seen, val),
                "notif_muted" => set_csv(&mut cfg.notif_muted, val),
                "pinned" => set_csv(&mut cfg.pinned, val),
                "recent" => set_csv(&mut cfg.recent, val),
                "geometry" => set_csv(&mut cfg.geometry, val),
                "display_w" => cfg.display_w = val.parse().unwrap_or(0).min(8192),
                "display_h" => cfg.display_h = val.parse().unwrap_or(0).min(8192),
                _ => {}
            }
        }
        cfg
    }

    /// Serialize and write the config. Returns success.
    pub fn save(&self) -> bool {
        let mut s = String::new();
        push_i64(&mut s, "volume", self.volume as i64);
        push_i64(&mut s, "notify_sound", self.notify_sound as i64);
        push_i64(&mut s, "muted", self.muted as i64);
        push_i64(&mut s, "click_sound", self.click_sound as i64);
        push_i64(&mut s, "net_static", self.net_static as i64);
        for (k, v) in [("net_ip", self.net_ip), ("net_mask", self.net_mask), ("net_gw", self.net_gw), ("net_dns", self.net_dns)] {
            s.push_str(k);
            s.push('=');
            s.push_str(&fmt_ipv4(v));
            s.push('\n');
        }
        push_i64(&mut s, "accent_idx", self.accent_idx as i64);
        s.push_str(&alloc::format!("accent_rgb={:06X}\n", self.accent_rgb & 0x00FF_FFFF));
        push_i64(&mut s, "theme_auto", self.theme_auto as i64);
        push_i64(&mut s, "mouse_speed", self.mouse_speed as i64);
        push_i64(&mut s, "swap_buttons", self.swap_buttons as i64);
        push_i64(&mut s, "ctrl_click_right", self.ctrl_click_right as i64);
        push_i64(&mut s, "double_click_ms", self.double_click_ms as i64);
        push_i64(&mut s, "scroll_speed", self.scroll_speed as i64);
        push_i64(&mut s, "scroll_natural", self.scroll_natural as i64);
        push_i64(&mut s, "kbd_repeat_rate", self.kbd_repeat_rate as i64);
        push_i64(&mut s, "kbd_repeat_delay", self.kbd_repeat_delay as i64);
        push_i64(&mut s, "kbd_layout", self.kbd_layout as i64);
        push_i64(&mut s, "reduce_motion", self.reduce_motion as i64);
        push_i64(&mut s, "larger_text", self.larger_text as i64);
        s.push_str("wallpaper=");
        s.push_str(self.wallpaper_path());
        s.push('\n');
        push_i64(&mut s, "clock_24h", self.clock_24h as i64);
        push_i64(&mut s, "tz_offset_min", self.tz_offset_min as i64);
        push_i64(&mut s, "ui_scale", self.ui_scale as i64);
        push_i64(&mut s, "locale", self.locale as i64);
        push_i64(&mut s, "dark_mode", self.dark_mode as i64);
        push_i64(&mut s, "dnd", self.dnd as i64);
        push_i64(&mut s, "idle_lock_min", self.idle_lock_min as i64);
        push_i64(&mut s, "text_scale", self.text_scale as i64);
        push_i64(&mut s, "idle_sleep_min", self.idle_sleep_min as i64);
        push_i64(&mut s, "display_w", self.display_w as i64);
        push_i64(&mut s, "display_h", self.display_h as i64);
        for (k, v) in [("notif_seen", &self.notif_seen[..]), ("notif_muted", &self.notif_muted[..]), ("pinned", &self.pinned[..]), ("recent", &self.recent[..]), ("geometry", &self.geometry[..])] {
            s.push_str(k);
            s.push('=');
            s.push_str(csv_str(v));
            s.push('\n');
        }
        let ok = sys::write_file(CONFIG_PATH, s.as_bytes());
        if !ok && !PERSIST_WARNED.swap(true, core::sync::atomic::Ordering::Relaxed) {
            sys::debug(b"[desktop-config] cannot write /etc/system/desktop.conf; settings apply for this session only");
        }
        // Applied either way: the session cache makes the change live in this
        // process (Settings and the shell share the compositor process).
        unsafe {
            *SESSION_CACHE.0.get() = Some(*self);
        }
        CONFIG_GEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        ok
    }

    /// Apply every hardware-backed setting to the live system — called once
    /// at compositor startup (after `load()`) so a fresh boot doesn't sit at
    /// the driver defaults until the user happens to revisit Settings, and
    /// again immediately whenever Settings writes a change. The GUI-only
    /// settings (double_click_ms, reduce_motion, larger_text) don't need an
    /// "apply" step — they're read live from this same struct at the point
    /// they're used (see `WindowManager::on_mouse` / window animation code).
    pub fn apply_to_hardware(&self) {
        sys::set_volume(if self.muted { 0 } else { self.volume as u8 });
        sys::mouse_set_speed(self.mouse_speed);
        sys::mouse_set_buttons(self.swap_buttons, self.ctrl_click_right);
        sys::mouse_set_scroll(self.scroll_speed, self.scroll_natural);
        sys::kbd_set_typematic(self.kbd_repeat_rate, self.kbd_repeat_delay);
        sys::kbd_set_layout(self.kbd_layout);
        crate::design::color::set_accent(self.accent_color());
    }

    /// The effective accent colour: a preset, or the custom one.
    pub fn accent_color(&self) -> u32 {
        if self.accent_idx == ACCENT_CUSTOM {
            self.accent_rgb & 0x00FF_FFFF
        } else {
            crate::design::color::accent_preset(self.accent_idx)
        }
    }

    /// Light/dark for `utc_secs` under "Automatic": dark from 19:00 to 07:00
    /// local time (`tz_offset_min`).
    pub fn auto_dark_at(&self, utc_secs: i64) -> bool {
        let local = utc_secs + self.tz_offset_min as i64 * 60;
        let hour = local.rem_euclid(86400) / 3600;
        !(AUTO_LIGHT_FROM..AUTO_DARK_FROM).contains(&hour)
    }

    /// With "Automatic" on, bring `dark_mode` in line with the time of day.
    /// Returns true if it changed (the caller saves the config).
    pub fn sync_auto_theme(&mut self, utc_secs: i64) -> bool {
        if !self.theme_auto {
            return false;
        }
        let dark = self.auto_dark_at(utc_secs);
        let changed = dark != self.dark_mode;
        self.dark_mode = dark;
        changed
    }
}

/// `accent_idx` value selecting the custom `accent_rgb`.
pub const ACCENT_CUSTOM: u8 = 255;
/// Automatic theme: light from this local hour…
pub const AUTO_LIGHT_FROM: i64 = 7;
/// …until this one (dark otherwise).
pub const AUTO_DARK_FROM: i64 = 19;

impl DesktopConfig {
    /// Remembered outer window rect `(x, y, w, h)` for app `title`, if any.
    pub fn geometry_for(&self, title: &str) -> Option<(i32, i32, u32, u32)> {
        for item in csv_items(&self.geometry) {
            let Some((t, g)) = item.split_once('=') else { continue };
            if t != title {
                continue;
            }
            let mut it = g.split('/');
            let x: i32 = it.next()?.parse().ok()?;
            let y: i32 = it.next()?.parse().ok()?;
            let w: u32 = it.next()?.parse().ok()?;
            let h: u32 = it.next()?.parse().ok()?;
            if w == 0 || h == 0 || w > 8192 || h > 8192 {
                return None;
            }
            return Some((x, y, w, h));
        }
        None
    }

    /// Remember app `title`'s window rect (most recent first; oldest apps
    /// fall off when the buffer is full). '=' / '/' / ',' in titles are
    /// dropped so the list stays parseable.
    pub fn set_geometry(&mut self, title: &str, x: i32, y: i32, w: u32, h: u32) {
        let clean: String = title.chars().filter(|c| !matches!(c, '=' | '/' | ',' | '\n' | '\r')).collect();
        if clean.is_empty() {
            return;
        }
        let entry = alloc::format!("{}={}/{}/{}/{}", clean, x, y, w, h);
        let mut items: alloc::vec::Vec<String> = alloc::vec![entry];
        for it in csv_items(&self.geometry) {
            if it.split_once('=').map_or(true, |(t, _)| t != clean) {
                items.push(String::from(it));
            }
        }
        let refs: alloc::vec::Vec<&str> = items.iter().map(|s| s.as_str()).collect();
        csv_set_items(&mut self.geometry, &refs);
    }

    /// The chosen wallpaper path, or "" for the built-in default.
    pub fn wallpaper_path(&self) -> &str {
        let end = self.wallpaper.iter().position(|&b| b == 0).unwrap_or(self.wallpaper.len());
        core::str::from_utf8(&self.wallpaper[..end]).unwrap_or("")
    }
    /// Set the wallpaper path (truncated at a char boundary to 127 bytes;
    /// newlines rejected so the key=value file stays well-formed).
    pub fn set_wallpaper(&mut self, path: &str) {
        self.wallpaper = [0; 128];
        if path.contains('\n') || path.contains('\r') {
            return;
        }
        let mut end = path.len().min(127);
        while !path.is_char_boundary(end) {
            end -= 1;
        }
        self.wallpaper[..end].copy_from_slice(&path.as_bytes()[..end]);
    }

    /// Apply the persisted network mode once (boot, or after the user changes
    /// it): a manual config is pushed to the kernel; DHCP mode leaves the
    /// boot-time lease alone. Returns false if the kernel rejected the config.
    pub fn apply_network(&self) -> bool {
        if !self.net_static {
            return true;
        }
        let cfg = mikro_abi::NetConfig { ip: self.net_ip, netmask: self.net_mask, gateway: self.net_gw, dns: self.net_dns, dhcp: 0 };
        sys::net_set_static(&cfg)
    }
}

// ── Comma-separated name lists in fixed buffers ─────────────────────────────
// (fixed arrays keep `DesktopConfig` `Copy`; entries are short app names)

/// The NUL-terminated contents of a list buffer.
pub fn csv_str(buf: &[u8]) -> &str {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    core::str::from_utf8(&buf[..end]).unwrap_or("")
}

/// The list's entries, in order.
pub fn csv_items(buf: &[u8]) -> alloc::vec::Vec<&str> {
    csv_str(buf).split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).collect()
}

pub fn csv_contains(buf: &[u8], name: &str) -> bool {
    csv_items(buf).iter().any(|s| *s == name)
}

/// Replace the list with `items` (newlines/commas inside a name are dropped;
/// entries that no longer fit are left out rather than cut mid-name).
pub fn csv_set_items(buf: &mut [u8], items: &[&str]) {
    let mut out = String::new();
    for it in items {
        let clean: String = it.chars().filter(|c| *c != ',' && *c != '\n' && *c != '\r').collect();
        if clean.is_empty() {
            continue;
        }
        let extra = clean.len() + if out.is_empty() { 0 } else { 1 };
        if out.len() + extra > buf.len() - 1 {
            break;
        }
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(&clean);
    }
    buf.fill(0);
    buf[..out.len()].copy_from_slice(out.as_bytes());
}

fn set_csv(buf: &mut [u8], val: &str) {
    let items: alloc::vec::Vec<&str> = val.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    csv_set_items(buf, &items);
}

/// Add `name` if missing (returns true if the list changed).
pub fn csv_add(buf: &mut [u8], name: &str) -> bool {
    if csv_contains(buf, name) {
        return false;
    }
    let mut items: alloc::vec::Vec<String> = csv_items(buf).iter().map(|s| String::from(*s)).collect();
    items.push(String::from(name));
    let refs: alloc::vec::Vec<&str> = items.iter().map(|s| s.as_str()).collect();
    csv_set_items(buf, &refs);
    csv_contains(buf, name)
}

/// Remove `name` (returns true if it was present).
pub fn csv_remove(buf: &mut [u8], name: &str) -> bool {
    let items: alloc::vec::Vec<String> = csv_items(buf).iter().map(|s| String::from(*s)).collect();
    if !items.iter().any(|s| s == name) {
        return false;
    }
    let refs: alloc::vec::Vec<&str> = items.iter().map(|s| s.as_str()).filter(|s| *s != name).collect();
    csv_set_items(buf, &refs);
    true
}

/// Move `name` to the front (most-recent-first list capped at `cap` entries).
pub fn csv_push_front(buf: &mut [u8], name: &str, cap: usize) {
    let mut items: alloc::vec::Vec<String> = alloc::vec![String::from(name)];
    for s in csv_items(buf) {
        if s != name && items.len() < cap {
            items.push(String::from(s));
        }
    }
    let refs: alloc::vec::Vec<&str> = items.iter().map(|s| s.as_str()).collect();
    csv_set_items(buf, &refs);
}

/// Parse dotted-quad IPv4 ("10.0.2.15"). Strict: exactly four 0..255 parts.
pub fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut parts = s.trim().split('.');
    for b in out.iter_mut() {
        let p = parts.next()?;
        if p.is_empty() || p.len() > 3 || !p.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        *b = p.parse::<u16>().ok().filter(|v| *v <= 255)? as u8;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(out)
}

/// Format an IPv4 address as dotted-quad.
pub fn fmt_ipv4(a: [u8; 4]) -> String {
    alloc::format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3])
}

fn push_i64(s: &mut String, key: &str, val: i64) {
    s.push_str(key);
    s.push('=');
    if val < 0 {
        s.push('-');
    }
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    let mut v = val.unsigned_abs();
    if v == 0 {
        i -= 1;
        digits[i] = b'0';
    }
    while v > 0 {
        i -= 1;
        digits[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    s.push_str(core::str::from_utf8(&digits[i..]).unwrap_or("0"));
    s.push('\n');
}
