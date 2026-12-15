//! The OS Settings window: a sidebar of REAL, working categories — every
//! control here reads and writes the actual system state (the AC97 volume
//! register, the eth0 link, PS/2 mouse/keyboard drivers, `/etc/terminal.conf`,
//! `/etc/system/desktop.conf`) instead of being decorative.
//!
//! A custom `Widget` (like `terminal_view::Terminal`) rather than a `Panel`
//! composed from generic controls: composing this from `Panel` would still
//! need something to translate each child's `WidgetEvent` into the right
//! syscall/file write, and `Panel` doesn't expose which child fired — so the
//! glue has to live somewhere either way. Owning named widget fields directly
//! keeps that glue simple and lets the hand-drawn pages (network readout,
//! theme swatches, storage cards, About) live without an awkward container.
//! The category sidebar itself is the toolkit's `TabView` in header-only mode
//! (it draws the sidebar, handles clicks, wheel scroll, RTL mirroring and
//! Ctrl+PageUp/PageDown); this widget draws each page into its
//! `content_rect()`.
//!
//! Categories and their real backing:
//!   Appearance    — terminal theme/font/size/cursor/blink (`settings::TermConfig`,
//!                   `/etc/terminal.conf`) — the same file the terminal's own
//!                   gear-triggered settings window edits
//!   Theme         — the OS-wide accent color (`design::color::set_accent`,
//!                   `DesktopConfig::accent_idx`, or any hue via `accent_rgb`)
//!                   and Light/Dark/Automatic mode (`dark_mode`, `theme_auto`)
//!   Wallpaper     — pick an image from /etc/system/assets(/pictures) or
//!                   ~/Pictures, or anywhere with Browse… (the shared
//!                   `FileDialog`, hosted as a modal); persisted as
//!                   `DesktopConfig::wallpaper`, previewed as a thumbnail
//!   Display       — display mode picker (`sys::display_modes` /
//!                   `sys::set_display_mode`, persisted as `display_w/h`), UI
//!                   scale (`ui_scale`: 200 % doubles the shell chrome), the
//!                   automatic idle lock (`idle_lock_min`) and Lock now
//!   Mouse         — cursor speed, button swap, Ctrl+Click-as-right-click,
//!                   double-click threshold, scroll speed/direction
//!   Keyboard      — auto-repeat rate/delay (`sys::kbd_set_typematic`) and the
//!                   layout (`sys::kbd_set_layout`, `DesktopConfig::kbd_layout`)
//!   Sound         — AC97 PCM volume (`sys::set_volume`, `DesktopConfig`)
//!   Network       — eth0 link (`sys::net_ifctl`/`net_ifaces`), DHCP / static
//!   Notifications — notify sound, Do Not Disturb, per-app allow/block
//!   Date & Time   — live clock, 12/24-hour, UTC offset, setting the RTC
//!                   (`SYS_SET_TIME`, root only) and SNTP sync (`sys::ntp_sync`)
//!   Language      — UI locale (`DesktopConfig::locale`, `i18n::set_locale_id`)
//!   Storage       — the MikroFS system disk (`statfs`, syscall 248) and every
//!                   block device / partition (`blk_list`, syscall 250)
//!   Users         — accounts (`sys::user_accounts`) with avatars and roles;
//!                   admins add (`sys::user_create`) and delete
//!                   (`sys::user_delete`) them; pictures via `sys::user_set_avatar`
//!   Accessibility — reduce motion, system-wide text size (`text_scale`,
//!                   `widget::set_text_scale_pct`) and a Settings-only bump
//!                   (`larger_text`)
//!   About         — resolution, memory, uptime, battery in a `ScrollView`
//!   Power         — Sleep / Restart / Shut Down (confirm `Dialog`) and the
//!                   automatic sleep timeout (`idle_sleep_min`)
//!
//! Integration with the window manager (which owns the sleep overlay, the
//! lock screen and the idle timers): Sleep sets [`SLEEP_REQUEST`], Lock now
//! [`LOCK_REQUEST`]; the WM calls [`shell_tick`] about once a second, which
//! also applies `idle_sleep_min` and the automatic theme.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::AtomicBool;

use crate::canvas::Canvas;
use crate::desktop_config::DesktopConfig;
use crate::desktop_config::{fmt_ipv4, parse_ipv4, ACCENT_CUSTOM};
use crate::design::color::ACCENT_PRESETS;
use crate::filedialog::{FileDialog, Outcome};
use crate::i18n::{is_rtl, mirror_rect, tr, trf};
use crate::settings::{TermConfig, CURSOR_BAR, CURSOR_BLOCK, CURSOR_UNDERLINE};
use crate::sys;
use crate::widget::{
    fit_px, wrap_text_px, Checkbox, CursorKind, Dialog, DrawCtx, EventCtx, Layout, ListView, Panel, ProgressBar,
    Rect, ScrollView, Slider, Switch, TabView, TextInput, Widget, WidgetEvent,
};

use super::accent;
use super::palette::*;

/// Set when the user clicks Settings → Power → Sleep. The window manager
/// owns the sleep overlay, so it should poll this once per frame with
/// `SLEEP_REQUEST.swap(false, Ordering::Relaxed)` and put the screen to sleep
/// (`asleep = true`) when it returns true.
pub static SLEEP_REQUEST: AtomicBool = AtomicBool::new(false);
/// Set by Settings → Display → Lock now; the window manager swaps it like
/// [`SLEEP_REQUEST`] and puts the lock screen up.
pub static LOCK_REQUEST: AtomicBool = AtomicBool::new(false);

/// What the shell should do this second on Settings' behalf (see [`shell_tick`]).
#[derive(Clone, Copy, Default)]
pub struct ShellRequests {
    /// Blank the screen (Power → Sleep, or the automatic sleep timeout).
    pub sleep: bool,
    /// Put the lock screen up (Display → Lock now).
    pub lock: bool,
}

/// The shell half of Settings, for the window manager to call about once a
/// second with the user's idle time (0 when no one is signed in): takes the
/// Sleep / Lock-now requests, applies `idle_sleep_min`, and keeps the
/// automatic light/dark theme in step with the clock (saving the config,
/// which the shell's `poll_config` then applies).
pub fn shell_tick(utc_secs: i64, idle_secs: i64) -> ShellRequests {
    use core::sync::atomic::Ordering::Relaxed;
    let mut cfg = DesktopConfig::load();
    let idle_sleep = cfg.idle_sleep_min > 0 && idle_secs >= cfg.idle_sleep_min as i64 * 60;
    if cfg.sync_auto_theme(utc_secs) {
        cfg.save();
    }
    ShellRequests { sleep: SLEEP_REQUEST.swap(false, Relaxed) || idle_sleep, lock: LOCK_REQUEST.swap(false, Relaxed) }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Appearance,
    Theme,
    Mouse,
    Keyboard,
    Sound,
    Network,
    Notifications,
    Accessibility,
    About,
    Wallpaper,
    Display,
    DateTime,
    Language,
    Storage,
    Users,
    Power,
}
const N_TABS: usize = 16;
/// Sidebar order. `Tab::index` (the `show_page` index) is the position here,
/// so new categories are appended at the END to keep existing indices valid.
const TABS: [(Tab, &str); N_TABS] = [
    (Tab::Appearance, "settings.tab.appearance"),
    (Tab::Theme, "settings.tab.theme"),
    (Tab::Wallpaper, "settings.tab.wallpaper"),
    (Tab::Display, "settings.tab.display"),
    (Tab::Mouse, "settings.tab.mouse"),
    (Tab::Keyboard, "settings.tab.keyboard"),
    (Tab::Sound, "settings.tab.sound"),
    (Tab::Network, "settings.tab.network"),
    (Tab::Notifications, "settings.tab.notifications"),
    (Tab::DateTime, "settings.tab.datetime"),
    (Tab::Language, "settings.tab.language"),
    (Tab::Storage, "settings.tab.storage"),
    (Tab::Users, "settings.tab.users"),
    (Tab::Accessibility, "settings.tab.accessibility"),
    (Tab::About, "settings.tab.about"),
    (Tab::Power, "settings.tab.power"),
];
/// Sidebar row height (16 categories nearly fit the 560px window; the list
/// also scrolls with the wheel if the window is shorter).
const SIDE_ROW_H: i32 = 30;

const SIDEBAR_W: i32 = 180;
/// Label column shared by the Mouse tab's sliders, so their tracks line up and
/// the longest label ("Double-click speed") never runs under a track.
const SLIDER_LABEL_W: i32 = 176;
const PAD: i32 = 20;
const CTRL_H: i32 = 30; // one stacked control's row height (Mouse/Keyboard/Accessibility)
const CTRL_GAP: i32 = 14;
/// Pill-button (Appearance / Keyboard choices) height and spacing.
const PILL_H: u32 = 32;
const PILL_GAP: i32 = 8;
/// Heading row above each group of pills.
const HEAD_H: i32 = 30;
/// Date & Time "set" steppers: label column, one field group's width/gap.
const DT_LABEL_W: i32 = 64;
const DT_GROUP_W: i32 = 116;
const DT_GROUP_GAP: i32 = 10;

/// Pill width for `label` at text scale 2 (layout runs without a canvas, so
/// this estimates the proportional width generously; `draw_pill` centres the
/// real measured text inside it).
fn pill_w(label: &str) -> u32 {
    (label.chars().count() as i32 * 9 + 32).max(52) as u32
}

/// Lay `labels` out as pills starting at (x0, y), wrapping at `max_x`.
/// Returns the rects and the y just below the last row.
fn flow_pills<S: AsRef<str>>(x0: i32, y: i32, max_x: i32, labels: &[S], min_w: u32) -> (Vec<Rect>, i32) {
    let mut out = Vec::with_capacity(labels.len());
    let (mut x, mut y) = (x0, y);
    for l in labels {
        let w = pill_w(l.as_ref()).max(min_w);
        if x > x0 && x + w as i32 > max_x {
            x = x0;
            y += PILL_H as i32 + PILL_GAP;
        }
        out.push(Rect::new(x, y, w, PILL_H));
        x += w as i32 + PILL_GAP;
    }
    // RTL: the same flow, mirrored (first pill at the right edge).
    let span = Rect::new(x0, 0, (max_x - x0).max(0) as u32, 0);
    for r in out.iter_mut() {
        *r = mirror_rect(*r, span);
    }
    let bottom = if labels.is_empty() { y } else { y + PILL_H as i32 };
    (out, bottom)
}

/// One selectable pill: accent fill when selected, label centred both ways.
fn draw_pill(ctx: &mut DrawCtx, r: Rect, label: &str, selected: bool, scale: u32) {
    let bg = if selected { ctx.theme.accent } else { ctx.theme.button };
    ctx.canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, (r.h / 2).min(12), bg);
    let tcol = if selected { 0xFFFFFF } else { ctx.theme.fg };
    let label = ctx.canvas.fit_text(label, scale, r.w as i32 - 12);
    let tw = ctx.canvas.measure_text(&label, scale);
    let ty = r.y + (r.h as i32 - 8 * scale as i32) / 2;
    ctx.canvas.draw_text(r.x + (r.w as i32 - tw) / 2, ty, &label, tcol, None, scale);
}

/// A hand-drawn pill button for a group of mutually-exclusive options — used
/// by the Appearance tab (theme/font/size/cursor).
#[derive(Clone, Copy)]
struct PillBtn {
    rect: Rect,
    group: u8,
    value: u8,
    label: &'static str,
}

// Terminal look choices (i18n keys).
/// Terminal themes; the first, "Auto", follows the system (THEME_AUTO).
const THEMES: [&str; 6] = ["settings.term_auto", "settings.mode_dark", "settings.mode_light", "settings.term_solar", "settings.term_matrix", "settings.term_nord"];
/// Config value of terminal-theme button `i`.
fn theme_value(i: usize) -> u8 {
    if i == 0 { crate::settings::THEME_AUTO } else { (i - 1) as u8 }
}
/// Terminal fonts, indexed like the terminal's FONT_PATHS (0/1 JetBrains Mono).
const FONTS: [&str; 4] = ["settings.font_mono", "settings.font_mono_bold", "settings.font_sans", "settings.font_cond"];
const SIZES: [&str; 4] = ["settings.size_s", "settings.size_m", "settings.size_l", "settings.size_xl"];
const CURSORS: [&str; 3] = ["settings.cursor_block", "settings.cursor_underline", "settings.cursor_bar"];

fn group_label(gid: u8) -> &'static str {
    match gid {
        0 => tr("settings.tab.theme"),
        1 => tr("settings.font"),
        2 => tr("settings.text_size"),
        _ => tr("settings.cursor"),
    }
}
fn current_value(cfg: &TermConfig, gid: u8) -> u8 {
    match gid {
        0 => cfg.theme,
        1 => cfg.font,
        2 => cfg.size,
        _ => cfg.cursor,
    }
}
fn apply_value(cfg: &mut TermConfig, gid: u8, value: u8) {
    match gid {
        0 => cfg.theme = value,
        1 => cfg.font = value,
        2 => cfg.size = value,
        _ => cfg.cursor = match value {
            1 => CURSOR_UNDERLINE,
            2 => CURSOR_BAR,
            _ => CURSOR_BLOCK,
        },
    }
}

// Keyboard repeat presets: (label key, raw value). Rate 0=fastest(~30Hz) ..
// 31=slowest(~2Hz); delay uses all 4 hardware steps directly (250/500/750/1000ms).
const RATE_PRESETS: [(&str, u8); 4] =
    [("settings.speed_fastest", 0), ("settings.speed_fast", 8), ("settings.speed_medium", 16), ("settings.speed_slow", 24)];
const DELAY_PRESETS: [(&str, u8); 4] =
    [("settings.delay_short", 0), ("settings.delay_medium", 1), ("settings.delay_long", 2), ("settings.delay_longest", 3)];
/// Keyboard layouts, indexed by `mikro_abi::KBD_LAYOUT_*` id.
const KBD_LAYOUTS: [&str; mikro_abi::KBD_LAYOUT_COUNT as usize] = [
    "settings.layout_us",
    "settings.layout_uk",
    "settings.layout_fr",
    "settings.layout_de",
    "settings.layout_ar",
    "settings.layout_dvorak",
    "settings.layout_colemak",
];

/// Map a 0..100 slider position to a real value range.
fn pct_to_range(pct: i32, lo: i32, hi: i32) -> i32 {
    lo + (hi - lo) * pct / 100
}
/// Inverse of `pct_to_range`, for seeding a slider from a persisted value.
fn range_to_pct(v: i32, lo: i32, hi: i32) -> i32 {
    if hi <= lo {
        0
    } else {
        ((v - lo) * 100 / (hi - lo)).clamp(0, 100)
    }
}

pub struct SettingsPanel {
    bounds: Rect,
    tab: Tab,
    /// The category sidebar (header-only tabs; pages are drawn here).
    tabs: Box<TabView>,
    /// Settings-app-only text bump (Accessibility → Larger text in Settings).
    larger_text: bool,
    /// Locale id the widget labels were built for (see `sync_locale`).
    laid_locale: u8,

    // Sound
    vol_slider: Box<Slider>,
    mute_switch: Box<Switch>,
    alert_switch: Box<Switch>, // notification chime (mirrors the Notifications tab)
    click_switch: Box<Switch>,

    // Network
    ifaces: Vec<mikro_abi::NetIface>,
    net_cfg: Option<mikro_abi::NetConfig>,
    net_sel: usize,
    net_editing: bool,
    net_dhcp: bool, // edit-form mode: Automatic (DHCP) vs Manual
    net_inputs: [Box<TextInput>; 4], // IP, mask, gateway, DNS
    net_msg: &'static str,
    net_msg_err: bool,

    // Appearance (terminal look — distinct from the OS-wide Theme tab)
    term_cfg: TermConfig,
    appearance_btns: Vec<PillBtn>,
    blink_switch: Box<Switch>,

    // Notifications
    notif_switch: Box<Switch>,
    dnd_switch: Box<Switch>,
    /// Senders seen so far and whether each is allowed (not muted).
    notif_apps: Vec<(String, bool)>,
    notif_app_rects: Vec<Rect>,

    // Theme: light / dark / automatic mode pills
    dark_mode: bool,
    theme_auto: bool,
    mode_btns: [Rect; 3],

    // Display: automatic (idle) lock + Lock now
    idle_lock_min: u16,
    lock_btns: Vec<Rect>,
    lock_now_btn: Rect,

    // Theme: the presets, then the custom swatch (index `N_PRESETS`)
    accent_idx: u8,
    accent_rgb: u32,
    accent_swatches: [Rect; N_PRESETS + 1],
    hue_bar: Rect,
    hue_drag: bool,

    // Mouse
    mouse_speed_slider: Box<Slider>,
    swap_switch: Box<Switch>,
    ctrlclick_switch: Box<Switch>,
    dblclick_slider: Box<Slider>,
    scroll_speed_slider: Box<Slider>,
    scroll_natural_switch: Box<Switch>,

    // Keyboard
    kbd_rate: u8,
    kbd_delay: u8,
    kbd_layout: u8,
    kbd_rate_btns: Vec<Rect>,
    kbd_delay_btns: Vec<Rect>,
    kbd_layout_btns: Vec<Rect>,

    // Accessibility
    reduce_motion_switch: Box<Switch>,
    larger_text_switch: Box<Switch>,
    text_scale: u16,
    text_size_btns: Vec<Rect>,

    // About — the battery config doesn't change at runtime.
    fb_w: u32,
    fb_h: u32,
    fb_bpp: u32,
    battery_present: bool,
    /// About details: label rows in a vertical `Panel` inside a `ScrollView`,
    /// rebuilt with fresh numbers whenever the tab is opened.
    about_view: Box<ScrollView>,

    // Wallpaper
    wp_list: Box<ListView>,
    wp_paths: Vec<String>, // parallel to wp_list rows ("" = built-in default)
    wp_msg: String,
    wp_msg_err: bool,
    wp_browse: Rect,
    /// Preview of the current wallpaper (w, h, opaque ARGB) and its path.
    wp_thumb: Option<(u32, u32, Vec<u32>)>,
    wp_thumb_for: Option<String>,

    // The shared Open dialog, hosted as a window-modal overlay; rendered
    // offscreen (`fd_canvas`) because it draws from (0, 0) — see `draw_file_dialog`.
    fdlg: Option<FileDialog>,
    fdlg_for: FilePick,
    fd_canvas: Option<Canvas>,

    // Display
    ui_scale: u16,
    scale_btns: Vec<Rect>,
    modes: Vec<mikro_abi::DisplayMode>,
    disp_mode_btns: Vec<Rect>,
    /// y of the Scale heading (below the wrapped mode pills).
    disp_scale_y: i32,
    disp_msg: &'static str,

    // Date & Time
    clock_24h: bool,
    tz_offset_min: i32,
    fmt_btns: [Rect; 2],
    tz_minus: Rect,
    tz_plus: Rect,
    last_secs: i64,
    /// Editable local date/time: year, month, day, hour, minute.
    dt_fields: [i64; 5],
    /// (minus, plus) stepper rects per field, in `DT_ORDER` order.
    dt_steps: [(Rect, Rect); 5],
    dt_set_btn: Rect,
    dt_now_btn: Rect,
    dt_sync_btn: Rect,
    dt_msg: String,
    dt_msg_err: bool,
    /// SNTP sync request: 2 = clicked (paint "contacting…" first), 1 = run
    /// on the next tick, 0 = idle.
    ntp_pending: u8,

    // Language & Region
    locale: u8,
    locale_btns: [Rect; 3],
    fallback_loaded: bool,

    // Storage
    statfs: Option<sys::StatFs>,
    /// Model of the system disk (from `blk_list`, "" if not listed).
    root_model: String,
    /// Every other block device / partition.
    vols: Vec<mikro_abi::BlkDevInfo>,
    stor_scroll: i32,
    mem_used: u64,
    disk_bar: Box<ProgressBar>,

    // Users
    accounts: Vec<sys::UserAccount>,
    /// Circle-cropped `AVATAR_SZ`² ARGB avatars by account name.
    avatars: Vec<(String, Vec<u32>)>,
    users_scroll: i32,
    users_msg: String,
    users_msg_err: bool,
    add_user_btn: Rect,
    add_form: Option<Box<AddUserForm>>,
    /// Delete confirmation (the account name is in `del_name`).
    user_dlg: Box<Dialog>,
    del_name: String,

    // Power
    idle_sleep_min: u16,
    sleep_btns: Vec<Rect>,
    pw_sleep: Rect,
    pw_restart: Rect,
    pw_shutdown: Rect,
    /// Restart / Shut Down confirmation (tag = `sys::power` action).
    power_dlg: Box<Dialog>,
    power_msg: &'static str,
}

impl Tab {
    /// Position in `TABS` (the `show_page` index).
    pub fn index(self) -> u8 {
        TABS.iter().position(|(t, _)| *t == self).unwrap_or(0) as u8
    }
}

/// Automatic-lock choices (idle minutes; 0 = never) — Settings → Display.
const LOCK_OPTS: [u16; 5] = [0, 1, 5, 10, 30];
/// Automatic-sleep choices (idle minutes; 0 = never) — Settings → Power.
const SLEEP_OPTS: [u16; 5] = [0, 5, 10, 15, 30];
/// UI scale choices (percent) — Settings → Display.
const SCALES: [u16; 4] = [100, 125, 150, 200];
/// System-wide text size choices (percent) — Settings → Accessibility.
const TEXT_SIZES: [u16; 4] = [100, 115, 130, 150];
/// Locales (pill label, sample date in that region's format) — index = id.
const LOCALES: [(&str, &str); 3] = [
    ("English", "Wednesday, October 14, 2026"),
    ("Français", "mercredi 14 octobre 2026"),
    ("العربية", "الأربعاء، ١٤ أكتوبر ٢٠٢٦"),
];
/// Placeholder examples for the Network edit form (IP, mask, gateway, DNS).
const NET_EXAMPLES: [&str; 4] = ["192.168.1.20", "255.255.255.0", "192.168.1.1", "1.1.1.1"];

/// The Wallpaper page's (empty) image list.
fn wallpaper_list() -> Box<ListView> {
    ListView::new(&[]).with_columns(&[(tr("settings.col_image"), 0), (tr("settings.col_folder"), 230)])
}
/// The Users page's Delete confirmation (destructive).
fn delete_dialog() -> Box<Dialog> {
    let mut d = Dialog::new("", "", &[tr("settings.delete"), tr("common.cancel")]);
    d.destructive = true;
    d
}

/// Display order of the date/time steppers: day, month, year | hour, minute
/// (indices into `dt_fields`).
const DT_ORDER: [usize; 5] = [2, 1, 0, 3, 4];

fn minutes_label(v: u16) -> String {
    if v == 0 {
        String::from(tr("settings.never"))
    } else {
        trf("settings.n_min", &crate::i18n::fmt().int(v as i64))
    }
}
fn pct_label(v: u16) -> String {
    crate::i18n::fmt().percent(v as i64)
}

impl SettingsPanel {
    /// Settings opened on `tab` (the Network app and the tray's "Sound
    /// settings" button open it on their page).
    pub fn new_at(tab: Tab) -> Box<Self> {
        let mut p = Self::new();
        p.tab = tab;
        p.tabs.select(tab.index() as usize);
        // Load the page's live data now (Wallpaper list, Notifications
        // senders, Storage…), as a sidebar click would.
        p.on_tab_shown();
        p
    }

    pub fn new() -> Box<Self> {
        let dcfg = DesktopConfig::load();
        let term_cfg = TermConfig::load();
        let fb = sys::fb_info();
        let mut tabs = TabView::sidebar(SIDEBAR_W);
        for (_, key) in TABS.iter() {
            tabs = tabs.header_tr(key);
        }
        tabs.row_h = SIDE_ROW_H;
        tabs.content_pad = PAD;
        tabs.text_bump = dcfg.larger_text as u32;
        let mut power_dlg = Dialog::new("", "", &[tr("common.ok"), tr("common.cancel")]);
        power_dlg.destructive = true;
        Box::new(SettingsPanel {
            bounds: Rect::new(0, 0, 0, 0),
            tab: Tab::Appearance,
            tabs,
            larger_text: dcfg.larger_text,
            laid_locale: crate::i18n::locale().id(),

            vol_slider: Slider::new(tr("settings.volume"), dcfg.volume),
            mute_switch: Switch::new(tr("settings.mute"), dcfg.muted),
            alert_switch: Switch::new(tr("settings.notification_sounds"), dcfg.notify_sound),
            click_switch: Switch::new(tr("settings.click_sounds"), dcfg.click_sound),

            ifaces: Vec::new(),
            net_cfg: None,
            net_sel: 0,
            net_editing: false,
            net_dhcp: true,
            net_inputs: NET_EXAMPLES.map(|ex| TextInput::new(&trf("settings.example", ex))),
            net_msg: "",
            net_msg_err: false,

            term_cfg,
            appearance_btns: Vec::new(),
            blink_switch: Switch::new(tr("settings.blinking_cursor"), term_cfg.blink),

            notif_switch: Switch::new(tr("settings.notify_new_sound"), dcfg.notify_sound),
            dnd_switch: Switch::new(tr("settings.dnd"), dcfg.dnd),
            notif_apps: Vec::new(),
            notif_app_rects: Vec::new(),

            dark_mode: dcfg.dark_mode,
            theme_auto: dcfg.theme_auto,
            mode_btns: [Rect::new(0, 0, 0, 0); 3],

            idle_lock_min: dcfg.idle_lock_min,
            lock_btns: Vec::new(),
            lock_now_btn: Rect::new(0, 0, 0, 0),

            accent_idx: dcfg.accent_idx,
            accent_rgb: dcfg.accent_rgb,
            accent_swatches: [Rect::new(0, 0, 0, 0); N_PRESETS + 1],
            hue_bar: Rect::new(0, 0, 0, 0),
            hue_drag: false,

            mouse_speed_slider: Slider::new(tr("settings.cursor_speed"), range_to_pct(dcfg.mouse_speed, 25, 400))
                .label_width(SLIDER_LABEL_W),
            swap_switch: Switch::new(tr("settings.swap_buttons"), dcfg.swap_buttons),
            ctrlclick_switch: Switch::new(tr("settings.ctrl_click"), dcfg.ctrl_click_right),
            dblclick_slider: Slider::new(tr("settings.double_click_speed"), 100 - range_to_pct(dcfg.double_click_ms, 150, 800))
                .label_width(SLIDER_LABEL_W),
            scroll_speed_slider: Slider::new(tr("settings.scroll_speed"), range_to_pct(dcfg.scroll_speed, 25, 400))
                .label_width(SLIDER_LABEL_W),
            scroll_natural_switch: Switch::new(tr("settings.natural_scrolling"), dcfg.scroll_natural),

            kbd_rate: dcfg.kbd_repeat_rate,
            kbd_delay: dcfg.kbd_repeat_delay,
            kbd_layout: dcfg.kbd_layout,
            kbd_rate_btns: Vec::new(),
            kbd_delay_btns: Vec::new(),
            kbd_layout_btns: Vec::new(),

            reduce_motion_switch: Switch::new(tr("settings.reduce_motion"), dcfg.reduce_motion),
            larger_text_switch: Switch::new(tr("settings.larger_text"), dcfg.larger_text),
            text_scale: dcfg.text_scale,
            text_size_btns: Vec::new(),

            fb_w: fb.as_ref().map_or(0, |i| i.width),
            fb_h: fb.as_ref().map_or(0, |i| i.height),
            fb_bpp: fb.as_ref().map_or(0, |i| i.bpp),
            battery_present: sys::battery_info().present != 0,
            about_view: ScrollView::new(Panel::new(Layout::Vertical), 0),

            wp_list: wallpaper_list(),
            wp_paths: Vec::new(),
            wp_msg: String::new(),
            wp_msg_err: false,
            wp_browse: Rect::new(0, 0, 0, 0),
            wp_thumb: None,
            wp_thumb_for: None,

            fdlg: None,
            fdlg_for: FilePick::Wallpaper,
            fd_canvas: None,

            ui_scale: dcfg.ui_scale,
            scale_btns: Vec::new(),
            modes: Vec::new(),
            disp_mode_btns: Vec::new(),
            disp_scale_y: 0,
            disp_msg: "",

            clock_24h: dcfg.clock_24h,
            tz_offset_min: dcfg.tz_offset_min,
            fmt_btns: [Rect::new(0, 0, 0, 0); 2],
            tz_minus: Rect::new(0, 0, 0, 0),
            tz_plus: Rect::new(0, 0, 0, 0),
            last_secs: 0,
            dt_fields: [1970, 1, 1, 0, 0],
            dt_steps: [(Rect::new(0, 0, 0, 0), Rect::new(0, 0, 0, 0)); 5],
            dt_set_btn: Rect::new(0, 0, 0, 0),
            dt_now_btn: Rect::new(0, 0, 0, 0),
            dt_sync_btn: Rect::new(0, 0, 0, 0),
            dt_msg: String::new(),
            dt_msg_err: false,
            ntp_pending: 0,

            locale: dcfg.locale,
            locale_btns: [Rect::new(0, 0, 0, 0); 3],
            fallback_loaded: false,

            statfs: None,
            root_model: String::new(),
            vols: Vec::new(),
            stor_scroll: 0,
            mem_used: 0,
            disk_bar: ProgressBar::new(Some(0)).with_label(),

            accounts: Vec::new(),
            avatars: Vec::new(),
            users_scroll: 0,
            users_msg: String::new(),
            users_msg_err: false,
            add_user_btn: Rect::new(0, 0, 0, 0),
            add_form: None,
            user_dlg: delete_dialog(),
            del_name: String::new(),

            idle_sleep_min: dcfg.idle_sleep_min,
            sleep_btns: Vec::new(),
            pw_sleep: Rect::new(0, 0, 0, 0),
            pw_restart: Rect::new(0, 0, 0, 0),
            pw_shutdown: Rect::new(0, 0, 0, 0),
            power_dlg,
            power_msg: "",
        })
    }

    /// Follow a UI-locale change (Settings → Language here, or any other
    /// `i18n::set_locale_id`): rebuild the widgets whose labels are baked in
    /// at construction, then re-run every page layout so the geometry is
    /// mirrored (or un-mirrored) for the new direction. Cheap no-op otherwise.
    fn sync_locale(&mut self) {
        let id = crate::i18n::locale().id();
        if id == self.laid_locale {
            return;
        }
        self.laid_locale = id;
        self.relabel();
        let b = self.bounds;
        self.set_bounds(b);
        match self.tab {
            Tab::Wallpaper => self.refresh_wallpapers(),
            Tab::Users => self.refresh_users(),
            Tab::About => self.refresh_about(),
            _ => {}
        }
    }

    /// Re-create the label-carrying widgets in the current locale, keeping
    /// their state. (List rows are reloaded when their page is shown.)
    fn relabel(&mut self) {
        let sw = |key: &'static str, s: &Box<Switch>| Switch::new(tr(key), s.on);
        self.mute_switch = sw("settings.mute", &self.mute_switch);
        self.alert_switch = sw("settings.notification_sounds", &self.alert_switch);
        self.click_switch = sw("settings.click_sounds", &self.click_switch);
        self.blink_switch = sw("settings.blinking_cursor", &self.blink_switch);
        self.notif_switch = sw("settings.notify_new_sound", &self.notif_switch);
        self.dnd_switch = sw("settings.dnd", &self.dnd_switch);
        self.swap_switch = sw("settings.swap_buttons", &self.swap_switch);
        self.ctrlclick_switch = sw("settings.ctrl_click", &self.ctrlclick_switch);
        self.scroll_natural_switch = sw("settings.natural_scrolling", &self.scroll_natural_switch);
        self.reduce_motion_switch = sw("settings.reduce_motion", &self.reduce_motion_switch);
        self.larger_text_switch = sw("settings.larger_text", &self.larger_text_switch);
        self.vol_slider = Slider::new(tr("settings.volume"), self.vol_slider.value);
        let sl = |key: &'static str, s: &Box<Slider>| Slider::new(tr(key), s.value).label_width(SLIDER_LABEL_W);
        self.mouse_speed_slider = sl("settings.cursor_speed", &self.mouse_speed_slider);
        self.dblclick_slider = sl("settings.double_click_speed", &self.dblclick_slider);
        self.scroll_speed_slider = sl("settings.scroll_speed", &self.scroll_speed_slider);
        for (k, ex) in NET_EXAMPLES.iter().enumerate() {
            let mut t = TextInput::new(&trf("settings.example", ex));
            t.set_text(self.net_inputs[k].value());
            self.net_inputs[k] = t;
        }
        self.wp_list = wallpaper_list();
        self.user_dlg = delete_dialog();
        if let Some(f) = self.add_form.as_mut() {
            f.relabel();
        }
        let mut dlg = Dialog::new("", "", &[tr("common.ok"), tr("common.cancel")]);
        dlg.destructive = true;
        self.power_dlg = dlg;
    }

    /// The user picked sidebar entry `i` (click or keyboard).
    fn switch_tab(&mut self, i: usize) {
        let Some(&(tab, _)) = TABS.get(i) else { return };
        self.tab = tab;
        match tab {
            // Pick up changes made elsewhere since this tab was last shown
            // (the tray's volume drag) rather than showing a stale snapshot.
            Tab::Sound => {
                let d = DesktopConfig::load();
                self.vol_slider.value = d.volume;
                self.mute_switch.on = d.muted;
                self.alert_switch.on = d.notify_sound;
                self.click_switch.on = d.click_sound;
            }
            _ => self.on_tab_shown(),
        }
    }

    /// Refresh whatever a tab shows from live system state when it is opened.
    fn on_tab_shown(&mut self) {
        match self.tab {
            Tab::Network => self.refresh_net(),
            Tab::Wallpaper => self.refresh_wallpapers(),
            Tab::Storage => self.refresh_storage(),
            Tab::Users => self.refresh_users(),
            Tab::About => self.refresh_about(),
            Tab::Notifications => self.refresh_notif_apps(),
            Tab::Keyboard => self.kbd_layout = sys::kbd_layout(),
            Tab::DateTime => self.reset_dt_fields(),
            Tab::Theme | Tab::Display => {
                let d = DesktopConfig::load();
                self.dark_mode = d.dark_mode;
                self.theme_auto = d.theme_auto;
                self.accent_idx = d.accent_idx;
                self.accent_rgb = d.accent_rgb;
                self.idle_lock_min = d.idle_lock_min;
                self.ui_scale = d.ui_scale;
                if self.tab == Tab::Display {
                    self.refresh_modes();
                }
            }
            Tab::Accessibility => self.text_scale = DesktopConfig::load().text_scale,
            Tab::Power => {
                self.idle_sleep_min = DesktopConfig::load().idle_sleep_min;
                self.power_msg = "";
            }
            _ => {}
        }
    }

    // ── Notifications ───────────────────────────────────────────────────────
    /// Senders the compositor has seen (DesktopConfig::notif_seen) and their
    /// allow/mute state (notif_muted), plus the live DND/sound switches.
    fn refresh_notif_apps(&mut self) {
        let d = DesktopConfig::load();
        self.dnd_switch.on = d.dnd;
        self.notif_switch.on = d.notify_sound;
        self.notif_apps = crate::desktop_config::csv_items(&d.notif_seen)
            .iter()
            .map(|a| (String::from(*a), !crate::desktop_config::csv_contains(&d.notif_muted, a)))
            .collect();
        self.layout_notif_apps();
    }
    fn layout_notif_apps(&mut self) {
        let c = self.content_rect();
        let top = c.y + 168;
        let rows = ((c.y + c.h as i32 - top) / 44).max(0) as usize;
        self.notif_app_rects = (0..self.notif_apps.len().min(rows))
            .map(|i| Rect::new(c.x, top + i as i32 * 44, c.w, 38))
            .collect();
    }

    // ── Wallpaper ───────────────────────────────────────────────────────────
    fn refresh_wallpapers(&mut self) {
        let mut rows: Vec<Vec<String>> =
            alloc::vec![alloc::vec![String::from(tr("settings.wp_default")), String::from(tr("settings.wp_system"))]];
        let mut paths: Vec<String> = alloc::vec![String::new()];
        let mut dirs: Vec<String> = alloc::vec![
            String::from("/etc/system/assets"),
            String::from("/etc/system/assets/pictures"),
            String::from("/root/Pictures"),
        ];
        let user = session_user();
        if !user.is_empty() && user != "root" {
            dirs.push(alloc::format!("/Users/{}/Pictures", user));
            dirs.push(alloc::format!("/home/{}/Pictures", user));
        }
        for dir in dirs.iter() {
            for name in list_dir(dir) {
                if !is_image(&name) || name == "login.jpg" {
                    continue;
                }
                let full = alloc::format!("{}/{}", dir, name);
                if paths.contains(&full) || full == "/etc/system/assets/wallpaper.bmp" {
                    continue;
                }
                rows.push(alloc::vec![name, dir.clone()]);
                paths.push(full);
            }
        }
        let cur = String::from(DesktopConfig::load().wallpaper_path());
        // A browsed-to image outside these folders is still listed (and selected).
        if !cur.is_empty() && cur != DEFAULT_WALLPAPER && !paths.contains(&cur) {
            let (dir, name) = split_path(&cur);
            rows.push(alloc::vec![String::from(name), String::from(dir)]);
            paths.push(cur.clone());
        }
        // The stock wallpaper file is the "Default" row.
        let sel = if cur.is_empty() || cur == DEFAULT_WALLPAPER { 0 } else { paths.iter().position(|p| *p == cur).unwrap_or(0) };
        self.wp_list.set_rows(rows);
        self.wp_list.select(Some(sel));
        self.wp_paths = paths;
        self.refresh_wp_thumb(&cur, None);
    }

    fn apply_wallpaper(&mut self, i: usize) {
        let Some(path) = self.wp_paths.get(i).cloned() else { return };
        self.set_wallpaper_path(&path, None);
    }

    /// Persist `path` as the wallpaper (the shell reloads it on the config
    /// change) and refresh the preview. `img` is the already-decoded image,
    /// if the caller has it.
    fn set_wallpaper_path(&mut self, path: &str, img: Option<&crate::image::Image>) {
        if path.len() > 127 {
            self.wp_msg = String::from(tr("settings.wp_path_long"));
            self.wp_msg_err = true;
            return;
        }
        Self::update_cfg(|c| c.set_wallpaper(path));
        self.wp_msg_err = false;
        self.wp_msg = if path.is_empty() { String::from(tr("settings.wp_saved_default")) } else { trf("settings.saved_path", path) };
        self.refresh_wp_thumb(path, img);
    }

    /// Decode the wallpaper at `path` ("" = built-in) into the preview
    /// thumbnail (cover-cropped to the screen's aspect), unless it is cached.
    fn refresh_wp_thumb(&mut self, path: &str, img: Option<&crate::image::Image>) {
        if self.wp_thumb_for.as_deref() == Some(path) {
            return;
        }
        let file = if path.is_empty() { DEFAULT_WALLPAPER } else { path };
        let tw = WP_THUMB_W;
        let th = if self.fb_w > 0 && self.fb_h > 0 { (tw * self.fb_h / self.fb_w).clamp(60, 120) } else { 90 };
        let decoded;
        let img = match img {
            Some(i) => Some(i),
            None => {
                // Only a preview: JPEGs decode at a reduced DCT scale that
                // still covers the thumbnail.
                decoded = load_image_thumb(file, tw, th);
                decoded.as_ref()
            }
        };
        self.wp_thumb = img.filter(|i| i.w > 0 && i.h > 0).map(|i| {
            let mut px = cover_sample(i, tw, th);
            for p in px.iter_mut() {
                *p |= 0xFF00_0000;
            }
            (tw, th, px)
        });
        self.wp_thumb_for = Some(String::from(path));
    }

    // ── Storage ─────────────────────────────────────────────────────────────
    fn refresh_storage(&mut self) {
        let mut st = sys::StatFs::zeroed();
        let r = unsafe { sys::syscall3(sys::SYS_STATFS, &mut st as *mut sys::StatFs as u64, 0, 0) };
        self.statfs = if r >= 0 && st.total_bytes > 0 { Some(st) } else { None };
        let pct = self.statfs.map_or(0, |s| (s.used_bytes.saturating_mul(100) / s.total_bytes.max(1)) as u8);
        self.disk_bar.set_value(Some(pct));
        self.mem_used = mem_in_use();

        // Every registered block device (disks, then their partitions).
        const MAX: usize = 32;
        let mut buf = [mikro_abi::BlkDevInfo::zeroed(); MAX];
        let n = unsafe { sys::syscall3(sys::SYS_BLK_LIST, buf.as_mut_ptr() as u64, MAX as u64, 0) };
        let mut vols: Vec<mikro_abi::BlkDevInfo> = if n > 0 { buf[..(n as usize).min(MAX)].to_vec() } else { Vec::new() };
        // `ata0` is the MikroFS system disk that `statfs` reports: fold it
        // into the system-disk card instead of listing it twice.
        self.root_model = vols.iter().find(|v| cstr(&v.name) == ROOT_DISK).map_or(String::new(), |v| String::from(cstr(&v.model)));
        if self.statfs.is_some() {
            vols.retain(|v| cstr(&v.name) != ROOT_DISK);
        }
        self.vols = vols;
        self.stor_scroll = 0;
    }

    /// Total height of the Storage page's scrolling list (system disk card,
    /// volume cards, memory section).
    fn storage_content_h(&self) -> i32 {
        let root = if self.statfs.is_some() { ROOT_CARD_H } else { 56 };
        let vols = if self.vols.is_empty() { 30 } else { self.vols.len() as i32 * (VOL_CARD_H + 10) };
        root + 10 + HEAD_H + vols + 14 + 64
    }
    fn storage_max_scroll(&self) -> i32 {
        let c = self.content_rect();
        (self.storage_content_h() - (c.h as i32 - HEAD_H)).max(0)
    }

    fn draw_storage(&mut self, ctx: &mut DrawCtx) {
        let c = self.content_rect();
        let hs = self.text_scale(2);
        let hint = self.hint_px();
        let span_w = c.w as i32;
        text_at(ctx, c.x, span_w, c.y, tr("settings.disk"), accent(), hs);
        let view_top = c.y + HEAD_H;
        let clip = ctx.canvas.push_clip(c.x - 2, view_top, c.w + 4, (c.h as i32 - HEAD_H).max(0) as u32);
        let mut y = view_top - self.stor_scroll;

        // System disk (MikroFS, mounted at /).
        match self.statfs {
            Some(st) => {
                let r = Rect::new(c.x, y, c.w, ROOT_CARD_H as u32);
                draw_card(ctx, r);
                let inner = c.w as i32 - 32;
                text_px_at(ctx, r.x + 16, inner, r.y + 12, tr("settings.system_disk"), SHELF_TEXT(), 15);
                let cap = fmt_bytes(st.total_bytes);
                let cw = ctx.canvas.measure_text_px(&cap, 15);
                ctx.canvas.draw_text_px(end_x(r.x + 16, inner, cw), r.y + 12, &cap, SHELF_TEXT(), 15);
                let mut sub = String::from(tr("settings.mikrofs_root"));
                if !self.root_model.is_empty() {
                    sub.push_str(" · ");
                    sub.push_str(&self.root_model);
                }
                let sub = fit_px(ctx.canvas, &sub, 13, inner);
                text_px_at(ctx, r.x + 16, inner, r.y + 34, &sub, SHELF_DIM(), 13);
                self.disk_bar.set_bounds(Rect::new(r.x + 16, r.y + 56, (inner).max(0) as u32, 22));
                self.disk_bar.draw(ctx);
                let line = alloc::format!(
                    "{} · {}",
                    trf2("settings.used_of", &fmt_bytes(st.used_bytes), &cap),
                    trf("settings.n_free", &fmt_bytes(st.free_bytes))
                );
                let line = fit_px(ctx.canvas, &line, 14, inner);
                text_px_at(ctx, r.x + 16, inner, r.y + 88, &line, SHELF_TEXT(), 14);
                let detail = alloc::format!(
                    "{}: {} · {}: {} · {}: {}",
                    tr("settings.files_folders"),
                    crate::i18n::fmt().int(st.files as i64),
                    tr("settings.data"),
                    fmt_bytes(st.used_bytes.saturating_sub(st.reserved_bytes)),
                    tr("settings.reserved"),
                    fmt_bytes(st.reserved_bytes)
                );
                let detail = fit_px(ctx.canvas, &detail, 13, inner);
                text_px_at(ctx, r.x + 16, inner, r.y + 110, &detail, SHELF_DIM(), 13);
                y += ROOT_CARD_H;
            }
            None => {
                text_px_at(ctx, c.x, span_w, y + 8, tr("settings.no_disk"), SHELF_DIM(), 15);
                y += 56;
            }
        }
        y += 10;

        // Other drives and partitions.
        text_at(ctx, c.x, span_w, y + 4, tr("settings.volumes"), accent(), hs);
        y += HEAD_H;
        if self.vols.is_empty() {
            text_px_at(ctx, c.x, span_w, y + 4, tr("settings.no_volumes"), SHELF_DIM(), hint);
            y += 30;
        }
        for v in self.vols.iter() {
            let r = Rect::new(c.x, y, c.w, VOL_CARD_H as u32);
            draw_card(ctx, r);
            let inner = c.w as i32 - 32;
            let cap = fmt_bytes(v.sectors.saturating_mul(v.sector_size.max(1) as u64));
            let cw = ctx.canvas.measure_text_px(&cap, 15);
            ctx.canvas.draw_text_px(end_x(r.x + 16, inner, cw), r.y + 10, &cap, SHELF_TEXT(), 15);
            let model = cstr(&v.model);
            let title = if model.is_empty() { String::from(cstr(&v.name)) } else { alloc::format!("{} · {}", cstr(&v.name), model) };
            let title = fit_px(ctx.canvas, &title, 15, inner - cw - 12);
            text_px_at(ctx, r.x + 16, inner, r.y + 10, &title, SHELF_TEXT(), 15);
            let kind = if v.kind == mikro_abi::BLK_KIND_PARTITION {
                trf("settings.partition_of", cstr(&v.parent))
            } else {
                String::from(tr("settings.whole_disk"))
            };
            let mnt = cstr(&v.mounted_on);
            let sub = if mnt.is_empty() {
                alloc::format!("{} · {}", kind, tr("settings.not_mounted"))
            } else {
                alloc::format!("{} · {} · {}", kind, trf("settings.mounted_at", mnt), tr("settings.fat_ro"))
            };
            let sub = fit_px(ctx.canvas, &sub, 13, inner);
            text_px_at(ctx, r.x + 16, inner, r.y + 34, &sub, SHELF_DIM(), 13);
            y += VOL_CARD_H + 10;
        }

        // Memory.
        y += 14;
        text_at(ctx, c.x, span_w, y, tr("settings.memory"), accent(), hs);
        let mem = trf("settings.ram_in_use", &fmt_bytes(self.mem_used));
        text_px_at(ctx, c.x, span_w, y + 30, &mem, SHELF_TEXT(), 15);
        ctx.canvas.restore_clip(clip);
    }

    // ── About ───────────────────────────────────────────────────────────────
    fn refresh_about(&mut self) {
        let mut info = sys::SysInfo::zeroed();
        let ok = sys::sysinfo(&mut info) >= 0;
        let f = crate::i18n::fmt();
        let res = if self.fb_w > 0 {
            alloc::format!("{} ({})", self.res_label(), trf("settings.bit_color", &f.int(self.fb_bpp as i64)))
        } else {
            String::from(tr("common.unavailable"))
        };
        let mut rows: Vec<(&str, String)> = alloc::vec![
            (tr("settings.version"), String::from("MikroOS 0.1 · x86-64")),
            (tr("settings.kernel"), String::from(tr("settings.rust_microkernel"))),
            (tr("settings.display"), res),
        ];
        if ok {
            rows.push((tr("settings.memory_in_use"), fmt_bytes(info.frames_allocated.saturating_mul(4096))));
            rows.push((
                tr("settings.kernel_heap"),
                alloc::format!("{} ({})", fmt_bytes(info.heap_allocated), trf("settings.peak", &fmt_bytes(info.heap_peak))),
            ));
            rows.push((tr("settings.processes"), f.int(info.process_count as i64)));
            let up = info.uptime_ticks / 100;
            let two = |v: u64| f.digits(&alloc::format!("{:02}", v));
            let hms = tr("settings.uptime_hms")
                .replacen("{}", &f.int((up / 3600) as i64), 1)
                .replacen("{}", &two((up / 60) % 60), 1)
                .replacen("{}", &two(up % 60), 1);
            rows.push((tr("settings.uptime"), hms));
        }
        let mut st = sys::StatFs::zeroed();
        if unsafe { sys::syscall3(sys::SYS_STATFS, &mut st as *mut sys::StatFs as u64, 0, 0) } >= 0 && st.total_bytes > 0 {
            rows.push((tr("settings.disk"), alloc::format!("{} ({})", fmt_bytes(st.total_bytes), trf("settings.n_free", &fmt_bytes(st.free_bytes)))));
        }
        rows.push((
            tr("settings.battery"),
            String::from(if self.battery_present { tr("settings.present") } else { tr("settings.none_detected") }),
        ));
        rows.push((tr("settings.audio"), String::from("AC97")));
        let user = session_user();
        if !user.is_empty() {
            rows.push((tr("settings.signed_in_as"), user));
        }
        let n = rows.len() as u32;
        let mut panel = Panel::new(Layout::Vertical);
        panel.pad = 4;
        panel.gap = 12;
        for (k, v) in rows {
            panel = panel.add(Box::new(KvRow { bounds: Rect::new(0, 0, 500, 18), key: String::from(k), val: v }));
        }
        let content_h = 8 + n * (18 + 12);
        self.about_view = ScrollView::new(panel, content_h);
        self.layout_about();
    }
    fn layout_about(&mut self) {
        let c = self.content_rect();
        self.about_view.set_bounds(Rect::new(c.x, c.y + 64, c.w, c.h.saturating_sub(64)));
    }

    // ── Display ─────────────────────────────────────────────────────────────
    fn refresh_modes(&mut self) {
        self.modes = sys::display_modes();
        if let Some(m) = self.modes.iter().find(|m| m.is_current()) {
            self.fb_w = m.width;
            self.fb_h = m.height;
        }
        self.layout_display();
    }
    fn mode_label(m: &mikro_abi::DisplayMode) -> String {
        res_text(m.width, m.height)
    }
    /// The current resolution, e.g. "1024 x 768".
    fn res_label(&self) -> String {
        res_text(self.fb_w, self.fb_h)
    }
    fn layout_display(&mut self) {
        let c = self.content_rect();
        let max_x = c.x + c.w as i32;
        let labels: Vec<String> = self.modes.iter().map(Self::mode_label).collect();
        let (rects, bottom) = flow_pills(c.x, c.y + 104, max_x, &labels, 0);
        self.disp_mode_btns = rects;
        self.disp_scale_y = if self.modes.is_empty() { c.y + 104 } else { bottom + 14 };
        let y = self.disp_scale_y;
        let labels: Vec<String> = SCALES.iter().map(|v| pct_label(*v)).collect();
        self.scale_btns = flow_pills(c.x, y + 30, max_x, &labels, 0).0;
        let labels: Vec<String> = LOCK_OPTS.iter().map(|v| minutes_label(*v)).collect();
        self.lock_btns = flow_pills(c.x, y + 138, max_x, &labels, 0).0;
        // "Lock now" at the trailing end of the Automatic-lock heading row.
        let lw = pill_w(tr("settings.lock_now")).max(110);
        self.lock_now_btn = mirror_rect(Rect::new(max_x - lw as i32, y + 100, lw, 32), c);
    }
    fn apply_mode(&mut self, i: usize) {
        let Some(m) = self.modes.get(i).copied() else { return };
        if m.is_current() {
            return;
        }
        if sys::set_display_mode(m.width, m.height) {
            self.disp_msg = "";
            let (w, h) = (m.width.min(8192) as u16, m.height.min(8192) as u16);
            Self::update_cfg(|c| {
                c.display_w = w;
                c.display_h = h;
            });
            self.refresh_modes();
            self.fb_w = m.width;
            self.fb_h = m.height;
        } else {
            self.disp_msg = tr("settings.mode_failed");
        }
    }

    fn draw_display(&mut self, ctx: &mut DrawCtx) {
        let c = self.content_rect();
        let hs = self.text_scale(2);
        let hint = self.hint_px();
        let w = c.w as i32;
        text_at(ctx, c.x, w, c.y, tr("settings.resolution"), accent(), hs);
        draw_card(ctx, Rect::new(c.x, c.y + 28, c.w, 64));
        let res = if self.fb_w > 0 { self.res_label() } else { String::from(tr("common.unavailable")) };
        text_px_at(ctx, c.x + 16, w - 32, c.y + 36, &res, SHELF_TEXT(), 20);
        let bits = trf("settings.bit_color", &crate::i18n::fmt().int(self.fb_bpp as i64));
        let (detail, col) = if !self.disp_msg.is_empty() {
            (String::from(self.disp_msg), 0xD64545)
        } else if self.modes.is_empty() {
            (alloc::format!("{} · {}", bits, tr("settings.mode_at_boot")), SHELF_DIM())
        } else {
            (alloc::format!("{} · {}", bits, tr("settings.mode_pick_hint")), SHELF_DIM())
        };
        let detail = fit_px(ctx.canvas, &detail, hint, c.w as i32 - 32);
        text_px_at(ctx, c.x + 16, w - 32, c.y + 66, &detail, col, hint);
        for (i, r) in self.disp_mode_btns.iter().enumerate() {
            let Some(m) = self.modes.get(i) else { continue };
            draw_pill(ctx, *r, &Self::mode_label(m), m.is_current(), 2);
        }
        let y = self.disp_scale_y;
        text_at(ctx, c.x, w, y, tr("settings.scale"), accent(), hs);
        for (i, r) in self.scale_btns.iter().enumerate() {
            let v = SCALES[i];
            draw_pill(ctx, *r, &pct_label(v), self.ui_scale == v, 2);
        }
        draw_hint(ctx, c.x, y + 74, c.w as i32, tr("settings.scale_hint"), hint);
        text_at(ctx, c.x, w, y + 108, tr("settings.auto_lock"), accent(), hs);
        draw_button(ctx, self.lock_now_btn, tr("settings.lock_now"), false);
        for (i, r) in self.lock_btns.iter().enumerate() {
            let v = LOCK_OPTS[i];
            draw_pill(ctx, *r, &minutes_label(v), self.idle_lock_min == v, 2);
        }
        draw_hint(ctx, c.x, y + 182, c.w as i32, tr("settings.auto_lock_hint"), hint);
    }

    // ── Date & Time ─────────────────────────────────────────────────────────
    /// Seed the editable date/time fields from the current local time.
    fn reset_dt_fields(&mut self) {
        let now = sys::gettime().max(0) + self.tz_offset_min as i64 * 60;
        let d = crate::i18n::DateTime::from_unix(now);
        self.dt_fields = [d.year, d.month as i64, d.day as i64, d.hour as i64, d.minute as i64];
    }
    /// Step field `f` (index into `dt_fields`) by `delta`, wrapping.
    fn step_dt(&mut self, f: usize, delta: i64) {
        let wrap = |v: i64, lo: i64, hi: i64| lo + (v - lo).rem_euclid(hi - lo + 1);
        let v = self.dt_fields[f] + delta;
        self.dt_fields[f] = match f {
            0 => v.clamp(1970, 2099),
            1 => wrap(v, 1, 12),
            2 => wrap(v, 1, days_in_month(self.dt_fields[0], self.dt_fields[1] as u32) as i64),
            3 => wrap(v, 0, 23),
            _ => wrap(v, 0, 59),
        };
        // Keep the day valid after a month/year change (31 Jan → Feb).
        let dim = days_in_month(self.dt_fields[0], self.dt_fields[1] as u32) as i64;
        self.dt_fields[2] = self.dt_fields[2].min(dim);
    }
    /// Set the system clock (UTC) from the edited local date/time.
    fn apply_set_time(&mut self) {
        let [y, mo, d, h, mi] = self.dt_fields;
        let local = days_from_civil(y, mo as u32, d as u32) * 86400 + h * 3600 + mi * 60;
        let utc = local - self.tz_offset_min as i64 * 60;
        self.dt_msg_err = true;
        if utc < 0 {
            self.dt_msg = String::from(tr("settings.invalid_time"));
            return;
        }
        if !session_is_admin() {
            self.dt_msg = String::from(tr("settings.requires_admin"));
            return;
        }
        let r = unsafe { sys::syscall3(sys::SYS_SET_TIME, utc as u64, 0, 0) };
        if r >= 0 {
            self.dt_msg = String::from(tr("settings.clock_set"));
            self.dt_msg_err = false;
        } else if r == -1 || r == -13 {
            self.dt_msg = String::from(tr("settings.requires_admin"));
        } else {
            self.dt_msg = trf("settings.set_time_failed", &alloc::format!("{}", r));
        }
    }
    /// SNTP against pool.ntp.org (blocking, ≤ ~5 s). Admins set the clock;
    /// everyone else just sees the server's time.
    fn run_ntp(&mut self) {
        let admin = session_is_admin();
        let r = sys::ntp_sync(None, admin);
        if r >= 0 {
            let d = crate::i18n::DateTime::from_unix(r + self.tz_offset_min as i64 * 60);
            let f = crate::i18n::fmt();
            let when = alloc::format!("{} {}", f.date_medium(&d), f.time_secs(d.hour, d.minute, d.second, self.clock_24h));
            self.dt_msg = if admin { trf("settings.ntp_synced", &when) } else { trf("settings.ntp_query_only", &when) };
            self.dt_msg_err = false;
            self.reset_dt_fields();
        } else {
            self.dt_msg = match r {
                -1 | -13 => String::from(tr("settings.requires_admin")),
                -2 => String::from(tr("settings.ntp_unresolvable")),
                -110 => String::from(tr("settings.ntp_timeout")),
                -101 => String::from(tr("settings.ntp_unreachable")),
                _ => trf("settings.ntp_failed", &alloc::format!("{}", r)),
            };
            self.dt_msg_err = true;
        }
    }
    fn layout_datetime(&mut self) {
        let c = self.content_rect();
        let row = c.y + 122;
        let mut x = c.x;
        for (i, key) in ["settings.h24", "settings.h12"].iter().enumerate() {
            let w = pill_w(tr(key));
            self.fmt_btns[i] = mirror_rect(Rect::new(x, row, w, PILL_H), c);
            x += w as i32 + PILL_GAP;
        }
        // Laid out left-to-right, then mirrored as a whole for RTL (so "-"
        // sits on the leading side and the day/month/year order reads from
        // the right).
        let tzx = (x + 22).max(c.x + 230);
        self.tz_minus = mirror_rect(Rect::new(tzx, row, 40, PILL_H), c);
        self.tz_plus = mirror_rect(Rect::new(tzx + 150, row, 40, PILL_H), c);
        for (k, &f) in DT_ORDER.iter().enumerate() {
            let (col, y) = if k < 3 { (k as i32, c.y + 200) } else { (k as i32 - 3, c.y + 240) };
            let gx = c.x + DT_LABEL_W + col * (DT_GROUP_W + DT_GROUP_GAP);
            self.dt_steps[f] =
                (mirror_rect(Rect::new(gx, y, 30, 32), c), mirror_rect(Rect::new(gx + DT_GROUP_W - 30, y, 30, 32), c));
        }
        let by = c.y + 288;
        self.dt_set_btn = mirror_rect(Rect::new(c.x, by, 120, 34), c);
        self.dt_now_btn = mirror_rect(Rect::new(c.x + 130, by, 150, 34), c);
        self.dt_sync_btn = mirror_rect(Rect::new(c.x + 290, by, 150, 34), c);
    }
    fn draw_datetime(&mut self, ctx: &mut DrawCtx) {
        let c = self.content_rect();
        let hs = self.text_scale(2);
        let hint = self.hint_px();
        let f = crate::i18n::fmt();
        let now = sys::gettime().max(0) + self.tz_offset_min as i64 * 60;
        let d = crate::i18n::DateTime::from_unix(now);
        let w = c.w as i32;
        draw_card(ctx, Rect::new(c.x, c.y, c.w, 84));
        let time = f.time_secs(d.hour, d.minute, d.second, self.clock_24h);
        text_px_at(ctx, c.x + 18, w - 36, c.y + 10, &time, SHELF_TEXT(), 32);
        text_px_at(ctx, c.x + 18, w - 36, c.y + 54, &f.date_long(&d), SHELF_DIM(), 15);

        text_at(ctx, c.x, w, c.y + 96, tr("settings.time_format"), accent(), hs);
        draw_pill(ctx, self.fmt_btns[0], tr("settings.h24"), self.clock_24h, 2);
        draw_pill(ctx, self.fmt_btns[1], tr("settings.h12"), !self.clock_24h, 2);
        // The time-zone stepper group (its two buttons swap sides in RTL).
        let (tz_lo, tz_hi) = ordered(self.tz_minus, self.tz_plus);
        let tz_span = tz_hi.x + tz_hi.w as i32 - tz_lo.x;
        text_at(ctx, tz_lo.x, tz_span, c.y + 96, tr("settings.time_zone"), accent(), hs);
        draw_button(ctx, self.tz_minus, "-", false);
        draw_button(ctx, self.tz_plus, "+", false);
        let tz = fmt_utc_offset(self.tz_offset_min);
        let tw = ctx.canvas.measure_text(&tz, 2);
        let mid = (tz_lo.x + tz_lo.w as i32 + tz_hi.x) / 2;
        ctx.canvas.draw_text(mid - tw / 2, self.tz_minus.y + 8, &tz, SHELF_TEXT(), None, 2);

        // Set the clock.
        text_at(ctx, c.x, w, c.y + 168, tr("settings.set_datetime"), accent(), hs);
        for (row, key) in [(c.y + 200, "settings.date"), (c.y + 240, "settings.time")] {
            let lbl = fit_px(ctx.canvas, tr(key), 14, DT_LABEL_W - 6);
            let span = mirror_rect(Rect::new(c.x, row, (DT_LABEL_W - 6) as u32, 0), c);
            text_px_at(ctx, span.x, span.w as i32, row + 8, &lbl, SHELF_DIM(), 14);
        }
        for f_idx in 0..5 {
            let (minus, plus) = self.dt_steps[f_idx];
            let (lo, hi) = ordered(minus, plus);
            draw_button(ctx, minus, "-", false);
            draw_button(ctx, plus, "+", false);
            let v = self.dt_fields[f_idx];
            let s = match f_idx {
                0 => f.int(v),
                1 => String::from(f.month_short(v as u8)),
                _ => f.digits(&alloc::format!("{:02}", v)),
            };
            let x0 = lo.x + lo.w as i32;
            let span = hi.x - x0;
            let s = fit_px(ctx.canvas, &s, 15, span - 4);
            let sw = ctx.canvas.measure_text_px(&s, 15);
            ctx.canvas.draw_text_px(x0 + (span - sw) / 2, minus.y + 8, &s, SHELF_TEXT(), 15);
        }
        draw_button(ctx, self.dt_set_btn, tr("settings.set_clock"), true);
        draw_button(ctx, self.dt_now_btn, tr("settings.reset_fields"), false);
        draw_button(ctx, self.dt_sync_btn, tr("settings.sync_now"), false);
        let (msg, col) = if self.ntp_pending != 0 {
            (String::from(tr("settings.ntp_contacting")), SHELF_DIM())
        } else {
            (self.dt_msg.clone(), if self.dt_msg_err { 0xD64545 } else { 0x2E9E62 })
        };
        if !msg.is_empty() {
            let msg = fit_px(ctx.canvas, &msg, 14, w);
            text_px_at(ctx, c.x, w, c.y + 332, &msg, col, 14);
        }
        draw_hint(ctx, c.x, c.y + 360, c.w as i32, tr("settings.rtc_hint"), hint);
    }

    // ── Power ───────────────────────────────────────────────────────────────
    fn layout_power(&mut self) {
        let c = self.content_rect();
        let y = c.y + 56;
        self.pw_sleep = mirror_rect(Rect::new(c.x, y, 140, 40), c);
        self.pw_restart = mirror_rect(Rect::new(c.x + 152, y, 140, 40), c);
        self.pw_shutdown = mirror_rect(Rect::new(c.x + 304, y, 140, 40), c);
        let labels: Vec<String> = SLEEP_OPTS.iter().map(|v| minutes_label(*v)).collect();
        self.sleep_btns = flow_pills(c.x, c.y + 176, c.x + c.w as i32, &labels, 0).0;
    }
    fn draw_power(&mut self, ctx: &mut DrawCtx) {
        let c = self.content_rect();
        let hs = self.text_scale(2);
        let hint = self.hint_px();
        let w = c.w as i32;
        text_at(ctx, c.x, w, c.y, tr("power.title"), accent(), hs);
        draw_hint(ctx, c.x, c.y + 24, c.w as i32, tr("settings.power_hint"), hint);
        draw_button(ctx, self.pw_sleep, tr("power.sleep"), false);
        draw_button(ctx, self.pw_restart, tr("power.restart"), false);
        draw_button(ctx, self.pw_shutdown, tr("power.shutdown"), true);
        if !self.power_msg.is_empty() {
            text_px_at(ctx, c.x, w, c.y + 108, self.power_msg, 0xD64545, 14);
        }
        text_at(ctx, c.x, w, c.y + 146, tr("settings.auto_sleep"), accent(), hs);
        for (i, r) in self.sleep_btns.iter().enumerate() {
            let v = SLEEP_OPTS[i];
            draw_pill(ctx, *r, &minutes_label(v), self.idle_sleep_min == v, 2);
        }
        draw_hint(ctx, c.x, c.y + 220, c.w as i32, tr("settings.auto_sleep_hint"), hint);
    }
    /// Run a confirmed power action (`sys::power`: 0 = shut down, 1 = restart).
    /// Only returns if the kernel refused.
    fn do_power(&mut self, action: u32) {
        sys::power(action);
        self.power_msg = tr("settings.power_failed");
    }
    fn power_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if !ev.pressed {
            return WidgetEvent::None;
        }
        if self.pw_sleep.contains(ev.mx, ev.my) {
            SLEEP_REQUEST.store(true, core::sync::atomic::Ordering::Relaxed);
            return WidgetEvent::Changed;
        }
        for (r, action, title_key) in [
            (self.pw_restart, 1u32, "settings.confirm_restart"),
            (self.pw_shutdown, 0u32, "settings.confirm_shutdown"),
        ] {
            if r.contains(ev.mx, ev.my) {
                let primary = if action == 1 { tr("power.restart") } else { tr("power.shutdown") };
                self.power_dlg.set_bounds(self.bounds);
                self.power_dlg.open_tagged(action, tr(title_key), tr("settings.confirm_power_body"), &[primary, tr("common.cancel")]);
                return WidgetEvent::Changed;
            }
        }
        if let Some(i) = self.sleep_btns.iter().position(|r| r.contains(ev.mx, ev.my)) {
            let v = SLEEP_OPTS[i];
            self.idle_sleep_min = v;
            Self::update_cfg(|c| c.idle_sleep_min = v);
            return WidgetEvent::Changed;
        }
        WidgetEvent::None
    }

    // ── Language layout ─────────────────────────────────────────────────────
    fn layout_misc(&mut self) {
        let c = self.content_rect();
        let mut x = c.x;
        for (i, (label, _)) in LOCALES.iter().enumerate() {
            let w = pill_w(label).max(96);
            self.locale_btns[i] = mirror_rect(Rect::new(x, c.y + 30, w, PILL_H), c);
            x += w as i32 + PILL_GAP;
        }
    }

    fn refresh_net(&mut self) {
        let mut buf = [mikro_abi::NetIface::zeroed(); 8];
        let n = sys::net_ifaces(&mut buf);
        self.ifaces = if n > 0 { buf[..n as usize].to_vec() } else { Vec::new() };
        // eth0 first, then the rest in kernel order.
        self.ifaces.sort_by_key(|i| if iface_name(i) == "eth0" { 0 } else { 1 });
        self.net_sel = self.net_sel.min(self.ifaces.len().saturating_sub(1));
        self.net_cfg = sys::net_config();
    }

    /// Geometry of the Network page, shared by draw and hit-testing.
    fn net_layout(&self) -> NetLayout {
        let c = self.content_rect();
        let mut y = c.y + 30;
        let mut rows = Vec::new();
        for _ in 0..self.ifaces.len() + 1 {
            rows.push(Rect::new(c.x, y, c.w, 52));
            y += 58;
        }
        let details_y = y + 6;
        let body = details_y + 30;
        let kv_end = body + 8 * 24;
        // Everything below is laid out left-to-right and mirrored for RTL.
        let m = |r: Rect| mirror_rect(r, c);
        let btn = |x: i32, y: i32, w: u32| m(Rect::new(x, y, w, 34));
        let renew = btn(c.x, kv_end + 8, 150);
        let edit = btn(c.x + 160, kv_end + 8, 160);
        let pill_dhcp = m(Rect::new(c.x, body, 172, 32));
        let pill_manual = m(Rect::new(c.x + 180, body, 100, 32));
        let mut inputs = [Rect::new(0, 0, 0, 0); 4];
        for (k, r) in inputs.iter_mut().enumerate() {
            *r = m(Rect::new(c.x + 150, body + 44 + k as i32 * 40, 220, 32));
        }
        let form_end = if self.net_dhcp { body + 44 } else { body + 44 + 4 * 40 };
        let apply = btn(c.x, form_end + 6, 120);
        let cancel = btn(c.x + 130, form_end + 6, 110);
        NetLayout { rows, details_y, body, renew, edit, pill_dhcp, pill_manual, inputs, apply, cancel }
    }

    fn eth0_selected(&self) -> bool {
        self.ifaces.get(self.net_sel).map_or(false, |i| iface_name(i) == "eth0")
    }

    fn start_net_edit(&mut self) {
        let cfg = self.net_cfg.unwrap_or_default();
        self.net_dhcp = cfg.dhcp == 1;
        for (k, v) in [cfg.ip, cfg.netmask, cfg.gateway, cfg.dns].into_iter().enumerate() {
            self.net_inputs[k].set_text(&fmt_ipv4(v));
            self.net_inputs[k].set_focus(false);
        }
        self.net_editing = true;
        self.net_msg = "";
    }

    /// Apply the edit form: DHCP → renew a lease; Manual → validate locally,
    /// then let the kernel validate the combination, and persist on success.
    fn apply_net_edit(&mut self) {
        if self.net_dhcp {
            let ok = sys::net_ifctl(2) > 0;
            Self::update_cfg(|c| c.net_static = false);
            self.net_msg = if ok { tr("settings.lease_renewed") } else { tr("settings.no_dhcp_reply") };
            self.net_msg_err = !ok;
        } else {
            let vals: Vec<Option<[u8; 4]>> = self.net_inputs.iter().map(|t| parse_ipv4(t.value())).collect();
            let [Some(ip), Some(mask), Some(gw), Some(dns)] = [vals[0], vals[1], vals[2], vals[3]] else {
                self.net_msg = tr("settings.invalid_address");
                self.net_msg_err = true;
                return;
            };
            let cfg = mikro_abi::NetConfig { ip, netmask: mask, gateway: gw, dns, dhcp: 0 };
            if !sys::net_set_static(&cfg) {
                self.net_msg = tr("settings.check_mask_gateway");
                self.net_msg_err = true;
                return;
            }
            Self::update_cfg(|c| {
                c.net_static = true;
                c.net_ip = ip;
                c.net_mask = mask;
                c.net_gw = gw;
                c.net_dns = dns;
            });
            self.net_msg = tr("settings.applied");
            self.net_msg_err = false;
        }
        self.net_editing = false;
        self.refresh_net();
    }

    fn draw_network(&mut self, ctx: &mut DrawCtx) {
        let c = self.content_rect();
        let l = self.net_layout();
        let hs = self.text_scale(2);
        let w = c.w as i32;
        let rtl = is_rtl();
        text_at(ctx, c.x, w, c.y, tr("settings.connections"), accent(), hs);
        for (k, r) in l.rows.iter().enumerate() {
            let wifi_row = k == self.ifaces.len();
            let selected = !wifi_row && k == self.net_sel;
            let bg = if selected { crate::design::mix(0xFFFFFF, accent(), 12) } else { CARD_BG() };
            ctx.canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, 12, if selected { accent() } else { CARD_BORDER() });
            ctx.canvas.fill_round_rect_aa(r.x + 1, r.y + 1, r.w - 2, r.h - 2, 11, bg);
            let cy = r.y + r.h as i32 / 2;
            let (icon, title, sub, up): (u8, String, String, bool) = if wifi_row {
                (2, String::from("Wi-Fi"), String::from(tr("settings.no_wireless")), false)
            } else {
                let i = &self.ifaces[k];
                let name = iface_name(i);
                let up = i.state == 1;
                let kind = if name == "lo" { tr("settings.loopback") } else { tr("settings.ethernet") };
                let sub = if up { trf("settings.connected_ip", &fmt_ipv4(i.ip)) } else { String::from(tr("settings.disconnected")) };
                (if name == "lo" { 1 } else { 0 }, alloc::format!("{} ({})", kind, name), sub, up)
            };
            // Badge on the leading side, the link switch on the trailing one.
            let bcol = if wifi_row { 0xB4B7C6 } else if up { accent() } else { SHELF_DIM() };
            let disc = crate::design::mix(0xFFFFFF, bcol, 22);
            let bx = if rtl { r.x + r.w as i32 - 30 } else { r.x + 30 };
            ctx.canvas.fill_circle_aa(bx, cy, 17, disc);
            draw_net_icon(ctx, icon, bx, cy, bcol, disc);
            let tcol = if wifi_row { SHELF_DIM() } else { SHELF_TEXT() };
            let tw = r.w as i32 - 116;
            let title = fit_px(ctx.canvas, &title, 15, tw);
            let sub = fit_px(ctx.canvas, &sub, 13, tw);
            text_px_at(ctx, r.x + 58, tw, cy - 19, &title, tcol, 15);
            text_px_at(ctx, r.x + 58, tw, cy + 2, &sub, SHELF_DIM(), 13);
            if !wifi_row && iface_name(&self.ifaces[k]) == "eth0" {
                draw_toggle(ctx, link_switch_rect(*r), up);
            }
        }

        let Some(sel) = self.ifaces.get(self.net_sel).copied() else {
            text_px_at(ctx, c.x, w, l.details_y, tr("settings.no_interfaces"), SHELF_DIM(), 14);
            return;
        };
        let name = iface_name(&sel);
        text_at(ctx, c.x, w, l.details_y, &trf("settings.details_of", name), accent(), hs);
        // Key column (144 px) at the leading edge; values start 150 px in.
        let key_span = |y: i32| mirror_rect(Rect::new(c.x, y, 144, 0), c);

        if self.net_editing && name == "eth0" {
            draw_pill(ctx, l.pill_dhcp, tr("settings.automatic_dhcp"), self.net_dhcp, 2);
            draw_pill(ctx, l.pill_manual, tr("settings.manual"), !self.net_dhcp, 2);
            if !self.net_dhcp {
                let labels = ["settings.ip_address", "settings.subnet_mask", "settings.gateway", "settings.dns_server"];
                for (k, key) in labels.iter().enumerate() {
                    let r = l.inputs[k];
                    let label = fit_px(ctx.canvas, tr(key), 14, 144);
                    let ks = key_span(r.y);
                    text_px_at(ctx, ks.x, ks.w as i32, r.y + (r.h as i32 - 14) / 2, &label, SHELF_DIM(), 14);
                    self.net_inputs[k].set_bounds(r);
                    self.net_inputs[k].draw(ctx);
                }
            }
            draw_button(ctx, l.apply, tr("common.apply"), true);
            draw_button(ctx, l.cancel, tr("common.cancel"), false);
        } else {
            let cfg = self.net_cfg.filter(|_| name == "eth0");
            let method = match cfg {
                Some(c) if c.dhcp == 1 => tr("settings.automatic_dhcp"),
                Some(_) => tr("settings.manual"),
                None => tr("settings.builtin"),
            };
            let traffic = trf2("settings.traffic_rx_tx", &fmt_bytes(sel.rx_bytes), &fmt_bytes(sel.tx_bytes));
            let mac = alloc::format!(
                "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                sel.mac[0], sel.mac[1], sel.mac[2], sel.mac[3], sel.mac[4], sel.mac[5]
            );
            let dns = cfg.map_or(String::from("—"), |c| fmt_ipv4(c.dns));
            let rows: [(&str, String); 8] = [
                (tr("settings.status"), String::from(if sel.state == 1 { tr("settings.connected") } else { tr("settings.disconnected") })),
                (tr("settings.configuration"), String::from(method)),
                (tr("settings.ipv4_address"), fmt_ipv4(sel.ip)),
                (tr("settings.subnet_mask"), fmt_ipv4(sel.netmask)),
                (tr("settings.default_gateway"), fmt_ipv4(sel.gateway)),
                (tr("settings.dns_server"), dns),
                (tr("settings.mac_address"), mac),
                (tr("settings.traffic"), traffic),
            ];
            for (k, (key, val)) in rows.iter().enumerate() {
                let y = l.body + k as i32 * 24;
                let key = fit_px(ctx.canvas, key, 14, 144);
                let ks = key_span(y);
                text_px_at(ctx, ks.x, ks.w as i32, y, &key, SHELF_DIM(), 14);
                let val = fit_px(ctx.canvas, val, 14, w - 150);
                text_px_at(ctx, c.x + 150, w - 150, y, &val, SHELF_TEXT(), 14);
            }
            if name == "eth0" {
                draw_button(ctx, l.renew, tr("settings.renew_lease"), false);
                draw_button(ctx, l.edit, tr("settings.edit_ip"), true);
            }
        }
        if !self.net_msg.is_empty() {
            // Beside the action buttons (the page has no room below them),
            // ellipsized to the remaining width.
            let anchor = if self.net_editing { l.cancel } else { l.edit };
            let (x, max_w) = if rtl {
                (c.x, anchor.x - 14 - c.x)
            } else {
                let x = anchor.x + anchor.w as i32 + 14;
                (x, c.x + w - x)
            };
            let col = if self.net_msg_err { 0xD64545 } else { 0x2E9E62 };
            let msg = ctx.canvas.fit_text(self.net_msg, 2, max_w);
            text_at(ctx, x, max_w, anchor.y + (anchor.h as i32 - 16) / 2, &msg, col, 2);
        }
    }

    fn net_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        let l = self.net_layout();
        if self.net_editing && !self.net_dhcp && self.eth0_selected() {
            let mut any = false;
            for (k, inp) in self.net_inputs.iter_mut().enumerate() {
                inp.set_bounds(l.inputs[k]);
                if inp.on_event(ev) != WidgetEvent::None {
                    any = true;
                }
            }
            if ev.pressed && l.inputs.iter().any(|r| r.contains(ev.mx, ev.my)) {
                return WidgetEvent::Changed;
            }
            if any {
                return WidgetEvent::Changed;
            }
        }
        if !ev.pressed {
            return if ev.left_down || ev.released { WidgetEvent::Changed } else { WidgetEvent::None };
        }
        for (k, r) in l.rows.iter().enumerate() {
            if k >= self.ifaces.len() || !r.contains(ev.mx, ev.my) {
                continue;
            }
            if iface_name(&self.ifaces[k]) == "eth0" && link_switch_rect(*r).contains(ev.mx, ev.my) {
                let up = self.ifaces[k].state == 1;
                let _ = sys::net_ifctl(if up { 0 } else { 1 });
            } else if k != self.net_sel {
                self.net_sel = k;
                self.net_editing = false;
                self.net_msg = "";
            }
            self.refresh_net();
            return WidgetEvent::Changed;
        }
        if !self.eth0_selected() {
            return WidgetEvent::None;
        }
        if self.net_editing {
            if l.pill_dhcp.contains(ev.mx, ev.my) {
                self.net_dhcp = true;
            } else if l.pill_manual.contains(ev.mx, ev.my) {
                self.net_dhcp = false;
            } else if l.apply.contains(ev.mx, ev.my) {
                self.apply_net_edit();
            } else if l.cancel.contains(ev.mx, ev.my) {
                self.net_editing = false;
                self.net_msg = "";
            } else {
                return WidgetEvent::None;
            }
            return WidgetEvent::Changed;
        }
        if l.renew.contains(ev.mx, ev.my) {
            let ok = sys::net_ifctl(2) > 0;
            Self::update_cfg(|c| c.net_static = false);
            self.net_msg = if ok { tr("settings.lease_renewed") } else { tr("settings.no_dhcp_reply") };
            self.net_msg_err = !ok;
            self.refresh_net();
            return WidgetEvent::Changed;
        }
        if l.edit.contains(ev.mx, ev.my) {
            self.start_net_edit();
            return WidgetEvent::Changed;
        }
        WidgetEvent::None
    }

    fn layout_sound(&mut self) {
        let c = self.content_rect();
        self.vol_slider.set_bounds(mirror_rect(Rect::new(c.x, c.y + 82, c.w.saturating_sub(60), 30), c));
        self.mute_switch.set_bounds(Rect::new(c.x, c.y + 124, c.w, 30));
        self.alert_switch.set_bounds(Rect::new(c.x, c.y + 212, c.w, 30));
        self.click_switch.set_bounds(Rect::new(c.x, c.y + 256, c.w, 30));
    }

    fn sound_test_rect(&self) -> Rect {
        let c = self.content_rect();
        mirror_rect(Rect::new(c.x, c.y + 312, 180, 34), c)
    }

    fn draw_sound(&mut self, ctx: &mut DrawCtx) {
        let c = self.content_rect();
        let hs = self.text_scale(2);
        let w = c.w as i32;
        text_at(ctx, c.x, w, c.y, tr("settings.output"), accent(), hs);
        text_px_at(ctx, c.x, w, c.y + 30, tr("settings.builtin_audio"), SHELF_TEXT(), 15);
        text_px_at(ctx, c.x, w, c.y + 50, tr("settings.audio_format"), SHELF_DIM(), 13);
        self.vol_slider.draw(ctx);
        let vb = self.vol_slider.bounds;
        let pct = if self.mute_switch.on { String::from(tr("settings.muted")) } else { pct_label(self.vol_slider.value.max(0) as u16) };
        let hint = self.hint_px();
        let pw = ctx.canvas.measure_text_px(&pct, hint);
        ctx.canvas.draw_text_px(trailing_x(vb, pw), vb.y + (vb.h as i32 - 13) / 2, &pct, SHELF_DIM(), hint);
        self.mute_switch.draw(ctx);
        text_at(ctx, c.x, w, c.y + 182, tr("settings.alerts"), accent(), hs);
        self.alert_switch.draw(ctx);
        self.click_switch.draw(ctx);
        draw_button(ctx, self.sound_test_rect(), tr("settings.play_test_sound"), false);
    }

    fn sound_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if self.vol_slider.on_event(ev) == WidgetEvent::Changed {
            let v = self.vol_slider.value;
            self.mute_switch.on = false; // moving the level unmutes
            Self::update_cfg(|c| {
                c.volume = v;
                c.muted = false;
            });
            return WidgetEvent::Changed;
        }
        if let WidgetEvent::Toggled(on) = self.mute_switch.on_event(ev) {
            Self::update_cfg(|c| c.muted = on);
            return WidgetEvent::Changed;
        }
        if let WidgetEvent::Toggled(on) = self.alert_switch.on_event(ev) {
            self.notif_switch.on = on;
            Self::update_cfg(|c| c.notify_sound = on);
            return WidgetEvent::Changed;
        }
        if let WidgetEvent::Toggled(on) = self.click_switch.on_event(ev) {
            Self::update_cfg(|c| c.click_sound = on);
            return WidgetEvent::Changed;
        }
        if ev.pressed && self.sound_test_rect().contains(ev.mx, ev.my) {
            if !self.mute_switch.on {
                sys::play_sound_asset("notify.wav");
            }
            return WidgetEvent::Changed;
        }
        WidgetEvent::None
    }

    /// Read-modify-write `DesktopConfig`, then push everything hardware-backed
    /// out to the real driver state. Settings interactions are human-paced
    /// (never per-frame), so the extra disk read/write and a few redundant
    /// syscalls here are free — and keeping "which syscall backs which field"
    /// in one place (`DesktopConfig::apply_to_hardware`) beats duplicating it
    /// per control.
    fn update_cfg(f: impl FnOnce(&mut DesktopConfig)) {
        let mut cfg = DesktopConfig::load();
        f(&mut cfg);
        cfg.save();
        cfg.apply_to_hardware();
    }

    fn text_scale(&self, base: u32) -> u32 {
        base + self.larger_text as u32
    }

    /// Pixel height for secondary text (hints, numeric readouts): legible at
    /// the default size, and bumped with "Larger text in Settings".
    fn hint_px(&self) -> u32 {
        if self.larger_text { 16 } else { 13 }
    }

    fn content_rect(&self) -> Rect {
        self.tabs.content_rect()
    }

    /// (Re)build the Appearance tab's pill-button layout for the current
    /// content width. Cheap and small; called once per `set_bounds`.
    fn layout_appearance(&mut self) {
        let c = self.content_rect();
        let mut v = Vec::new();
        let mut y = c.y;
        let groups: [(u8, &[&'static str]); 4] = [(0, &THEMES), (1, &FONTS), (2, &SIZES), (3, &CURSORS)];
        for (gid, labels) in groups {
            y += HEAD_H; // section heading row
            let mut x = c.x;
            for (i, &key) in labels.iter().enumerate() {
                let lab = tr(key);
                let bw = pill_w(lab);
                if x > c.x && x + bw as i32 > c.x + c.w as i32 {
                    x = c.x;
                    y += PILL_H as i32 + PILL_GAP;
                }
                let value = if gid == 0 { theme_value(i) } else { i as u8 };
                v.push(PillBtn { rect: mirror_rect(Rect::new(x, y, bw, PILL_H), c), group: gid, value, label: lab });
                x += bw as i32 + PILL_GAP;
            }
            y += PILL_H as i32 + 14;
        }
        self.appearance_btns = v;
    }

    fn layout_theme(&mut self) {
        let c = self.content_rect();
        for (i, r) in self.accent_swatches.iter_mut().enumerate() {
            *r = mirror_rect(Rect::new(c.x + 4 + i as i32 * 52, c.y + 60, 36, 36), c);
        }
        let bw = (c.w as i32 - HUE_LABEL_W - 12).clamp(100, 300);
        self.hue_bar = mirror_rect(Rect::new(c.x + HUE_LABEL_W, c.y + 112, bw as u32, 14), c);
        let mut x = c.x;
        for (i, key) in MODE_KEYS.iter().enumerate() {
            let w = pill_w(tr(key)).max(88);
            self.mode_btns[i] = mirror_rect(Rect::new(x, c.y + THEME_MODE_Y + 60, w, PILL_H), c);
            x += w as i32 + PILL_GAP;
        }
    }

    fn layout_mouse(&mut self) {
        let c = self.content_rect();
        let base = c.y + 26; // room for the "Cursor & clicking" header
        let row = |n: i32| base + n * (CTRL_H + CTRL_GAP);
        // Sliders leave 60px on the trailing side for a numeric readout (see `draw`).
        let sw = c.w.saturating_sub(60);
        self.mouse_speed_slider.set_bounds(mirror_rect(Rect::new(c.x, row(0), sw, CTRL_H as u32), c));
        self.swap_switch.set_bounds(Rect::new(c.x, row(1), c.w, CTRL_H as u32));
        self.ctrlclick_switch.set_bounds(Rect::new(c.x, row(2), c.w, CTRL_H as u32));
        self.dblclick_slider.set_bounds(mirror_rect(Rect::new(c.x, row(3), sw, CTRL_H as u32), c));
        self.scroll_speed_slider.set_bounds(mirror_rect(Rect::new(c.x, row(4), sw, CTRL_H as u32), c));
        self.scroll_natural_switch.set_bounds(Rect::new(c.x, row(5), c.w, CTRL_H as u32));
    }

    fn layout_keyboard(&mut self) {
        let c = self.content_rect();
        let max_x = c.x + c.w as i32;
        let y = c.y + HEAD_H;
        let labels: Vec<&str> = RATE_PRESETS.iter().map(|(k, _)| tr(k)).collect();
        let (rects, bottom) = flow_pills(c.x, y, max_x, &labels, 0);
        self.kbd_rate_btns = rects;
        let labels: Vec<&str> = DELAY_PRESETS.iter().map(|(k, _)| tr(k)).collect();
        let (rects, bottom) = flow_pills(c.x, bottom + 14 + HEAD_H, max_x, &labels, 0);
        self.kbd_delay_btns = rects;
        let labels: Vec<&str> = KBD_LAYOUTS.iter().map(|k| tr(k)).collect();
        self.kbd_layout_btns = flow_pills(c.x, bottom + 14 + HEAD_H, max_x, &labels, 0).0;
    }

    fn draw_keyboard(&mut self, ctx: &mut DrawCtx) {
        let c = self.content_rect();
        let hs = self.text_scale(2);
        let w = c.w as i32;
        text_at(ctx, c.x, w, c.y, tr("settings.repeat_rate"), accent(), hs);
        for (i, r) in self.kbd_rate_btns.iter().enumerate() {
            let (key, val) = RATE_PRESETS[i];
            draw_pill(ctx, *r, tr(key), self.kbd_rate == val, 2);
        }
        if let Some(first) = self.kbd_delay_btns.first() {
            text_at(ctx, c.x, w, first.y - HEAD_H + 4, tr("settings.repeat_delay"), accent(), hs);
        }
        for (i, r) in self.kbd_delay_btns.iter().enumerate() {
            let (key, val) = DELAY_PRESETS[i];
            draw_pill(ctx, *r, tr(key), self.kbd_delay == val, 2);
        }
        if let Some(first) = self.kbd_layout_btns.first() {
            text_at(ctx, c.x, w, first.y - HEAD_H + 4, tr("settings.kbd_layout"), accent(), hs);
        }
        for (i, r) in self.kbd_layout_btns.iter().enumerate() {
            draw_pill(ctx, *r, tr(KBD_LAYOUTS[i]), self.kbd_layout as usize == i, 2);
        }
        if let Some(last) = self.kbd_layout_btns.last() {
            draw_hint(ctx, c.x, last.y + last.h as i32 + 12, c.w as i32, tr("settings.kbd_layout_hint"), self.hint_px());
        }
    }

    fn layout_accessibility(&mut self) {
        let c = self.content_rect();
        self.reduce_motion_switch.set_bounds(Rect::new(c.x, c.y, c.w, CTRL_H as u32));
        let labels: Vec<String> = TEXT_SIZES.iter().map(|v| pct_label(*v)).collect();
        self.text_size_btns = flow_pills(c.x, c.y + 104, c.x + c.w as i32, &labels, 72).0;
        self.larger_text_switch.set_bounds(Rect::new(c.x, c.y + 196, c.w, CTRL_H as u32));
    }

    fn draw_accessibility(&mut self, ctx: &mut DrawCtx) {
        let c = self.content_rect();
        let hs = self.text_scale(2);
        let hint = self.hint_px();
        self.reduce_motion_switch.draw(ctx);
        draw_hint(ctx, c.x, self.reduce_motion_switch.bounds.y + CTRL_H, c.w as i32, tr("settings.reduce_motion_hint"), hint);
        text_at(ctx, c.x, c.w as i32, c.y + 74, tr("settings.text_size"), accent(), hs);
        for (i, r) in self.text_size_btns.iter().enumerate() {
            let v = TEXT_SIZES[i];
            draw_pill(ctx, *r, &pct_label(v), self.text_scale == v, 2);
        }
        draw_hint(ctx, c.x, c.y + 146, c.w as i32, tr("settings.text_size_hint"), hint);
        self.larger_text_switch.draw(ctx);
        draw_hint(ctx, c.x, self.larger_text_switch.bounds.y + CTRL_H, c.w as i32, tr("settings.larger_text_hint"), hint);
    }

    /// Input for the current page (the sidebar has already had its turn).
    fn page_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        match self.tab {
            Tab::Sound => return self.sound_event(ev),
            Tab::Network => return self.net_event(ev),
            Tab::Power => return self.power_event(ev),
            Tab::Appearance => {
                if ev.pressed {
                    for btn in &self.appearance_btns {
                        if btn.rect.contains(ev.mx, ev.my) {
                            apply_value(&mut self.term_cfg, btn.group, btn.value);
                            self.term_cfg.save();
                            return WidgetEvent::Changed;
                        }
                    }
                }
                if let WidgetEvent::Toggled(on) = self.blink_switch.on_event(ev) {
                    self.term_cfg.blink = on;
                    self.term_cfg.save();
                    return WidgetEvent::Changed;
                }
            }
            Tab::Notifications => {
                if let WidgetEvent::Toggled(on) = self.notif_switch.on_event(ev) {
                    self.alert_switch.on = on;
                    Self::update_cfg(|c| c.notify_sound = on);
                    return WidgetEvent::Changed;
                }
                if let WidgetEvent::Toggled(on) = self.dnd_switch.on_event(ev) {
                    Self::update_cfg(|c| c.dnd = on);
                    return WidgetEvent::Changed;
                }
                if ev.pressed {
                    if let Some(i) = self.notif_app_rects.iter().position(|r| link_switch_rect(*r).expand(6).contains(ev.mx, ev.my)) {
                        let allow = !self.notif_apps[i].1;
                        self.notif_apps[i].1 = allow;
                        let name = self.notif_apps[i].0.clone();
                        Self::update_cfg(|c| {
                            if allow {
                                crate::desktop_config::csv_remove(&mut c.notif_muted, &name);
                            } else {
                                crate::desktop_config::csv_add(&mut c.notif_muted, &name);
                            }
                        });
                        return WidgetEvent::Changed;
                    }
                }
            }
            Tab::Theme => return self.theme_event(ev),
            Tab::Mouse => {
                if self.mouse_speed_slider.on_event(ev) == WidgetEvent::Changed {
                    let v = pct_to_range(self.mouse_speed_slider.value, 25, 400);
                    Self::update_cfg(|c| c.mouse_speed = v);
                    return WidgetEvent::Changed;
                }
                if let WidgetEvent::Toggled(on) = self.swap_switch.on_event(ev) {
                    Self::update_cfg(|c| c.swap_buttons = on);
                    return WidgetEvent::Changed;
                }
                if let WidgetEvent::Toggled(on) = self.ctrlclick_switch.on_event(ev) {
                    Self::update_cfg(|c| c.ctrl_click_right = on);
                    return WidgetEvent::Changed;
                }
                if self.dblclick_slider.on_event(ev) == WidgetEvent::Changed {
                    // Slider reads as "speed" (higher = snappier), so invert
                    // before mapping to the millisecond threshold.
                    let v = pct_to_range(100 - self.dblclick_slider.value, 150, 800);
                    Self::update_cfg(|c| c.double_click_ms = v);
                    return WidgetEvent::Changed;
                }
                if self.scroll_speed_slider.on_event(ev) == WidgetEvent::Changed {
                    let v = pct_to_range(self.scroll_speed_slider.value, 25, 400);
                    Self::update_cfg(|c| c.scroll_speed = v);
                    return WidgetEvent::Changed;
                }
                if let WidgetEvent::Toggled(on) = self.scroll_natural_switch.on_event(ev) {
                    Self::update_cfg(|c| c.scroll_natural = on);
                    return WidgetEvent::Changed;
                }
            }
            Tab::Keyboard => {
                if ev.pressed {
                    if let Some(i) = self.kbd_rate_btns.iter().position(|r| r.contains(ev.mx, ev.my)) {
                        let val = RATE_PRESETS[i].1;
                        self.kbd_rate = val;
                        Self::update_cfg(|c| c.kbd_repeat_rate = val);
                        return WidgetEvent::Changed;
                    }
                    if let Some(i) = self.kbd_delay_btns.iter().position(|r| r.contains(ev.mx, ev.my)) {
                        let val = DELAY_PRESETS[i].1;
                        self.kbd_delay = val;
                        Self::update_cfg(|c| c.kbd_repeat_delay = val);
                        return WidgetEvent::Changed;
                    }
                    if let Some(i) = self.kbd_layout_btns.iter().position(|r| r.contains(ev.mx, ev.my)) {
                        let id = i as u8;
                        // Live first, then persist (update_cfg re-applies it
                        // through `apply_to_hardware`).
                        sys::kbd_set_layout(id);
                        Self::update_cfg(|c| c.kbd_layout = id);
                        self.kbd_layout = sys::kbd_layout();
                        return WidgetEvent::Changed;
                    }
                }
            }
            Tab::Accessibility => {
                if let WidgetEvent::Toggled(on) = self.reduce_motion_switch.on_event(ev) {
                    Self::update_cfg(|c| c.reduce_motion = on);
                    return WidgetEvent::Changed;
                }
                if let WidgetEvent::Toggled(on) = self.larger_text_switch.on_event(ev) {
                    self.larger_text = on;
                    self.tabs.text_bump = on as u32;
                    Self::update_cfg(|c| c.larger_text = on);
                    return WidgetEvent::Changed;
                }
                if ev.pressed {
                    if let Some(i) = self.text_size_btns.iter().position(|r| r.contains(ev.mx, ev.my)) {
                        let v = TEXT_SIZES[i];
                        self.text_scale = v;
                        crate::widget::set_text_scale_pct(v as u32);
                        Self::update_cfg(|c| c.text_scale = v);
                        return WidgetEvent::Changed;
                    }
                }
            }
            Tab::About => return self.about_view.on_event(ev),
            Tab::Wallpaper => return self.wallpaper_event(ev),
            Tab::Users => return self.users_event(ev),
            Tab::Display => {
                if ev.pressed {
                    if let Some(i) = self.disp_mode_btns.iter().position(|r| r.contains(ev.mx, ev.my)) {
                        self.apply_mode(i);
                        return WidgetEvent::Changed;
                    }
                    if let Some(i) = self.scale_btns.iter().position(|r| r.contains(ev.mx, ev.my)) {
                        let v = SCALES[i];
                        self.ui_scale = v;
                        Self::update_cfg(|c| c.ui_scale = v);
                        return WidgetEvent::Changed;
                    }
                    if self.lock_now_btn.contains(ev.mx, ev.my) {
                        LOCK_REQUEST.store(true, core::sync::atomic::Ordering::Relaxed);
                        return WidgetEvent::Changed;
                    }
                    if let Some(i) = self.lock_btns.iter().position(|r| r.contains(ev.mx, ev.my)) {
                        let v = LOCK_OPTS[i];
                        self.idle_lock_min = v;
                        Self::update_cfg(|c| c.idle_lock_min = v);
                        return WidgetEvent::Changed;
                    }
                }
            }
            Tab::DateTime => {
                if ev.pressed {
                    if let Some(i) = self.fmt_btns.iter().position(|r| r.contains(ev.mx, ev.my)) {
                        let h24 = i == 0;
                        self.clock_24h = h24;
                        Self::update_cfg(|c| c.clock_24h = h24);
                        return WidgetEvent::Changed;
                    }
                    let step = if self.tz_minus.contains(ev.mx, ev.my) {
                        -30
                    } else if self.tz_plus.contains(ev.mx, ev.my) {
                        30
                    } else {
                        0
                    };
                    if step != 0 {
                        let v = (self.tz_offset_min + step).clamp(-720, 840);
                        self.tz_offset_min = v;
                        Self::update_cfg(|c| c.tz_offset_min = v);
                        return WidgetEvent::Changed;
                    }
                    for f in 0..5 {
                        let (minus, plus) = self.dt_steps[f];
                        if minus.contains(ev.mx, ev.my) || plus.contains(ev.mx, ev.my) {
                            self.step_dt(f, if plus.contains(ev.mx, ev.my) { 1 } else { -1 });
                            return WidgetEvent::Changed;
                        }
                    }
                    if self.ntp_pending == 0 {
                        if self.dt_set_btn.contains(ev.mx, ev.my) {
                            self.apply_set_time();
                            return WidgetEvent::Changed;
                        }
                        if self.dt_now_btn.contains(ev.mx, ev.my) {
                            self.reset_dt_fields();
                            self.dt_msg.clear();
                            return WidgetEvent::Changed;
                        }
                        if self.dt_sync_btn.contains(ev.mx, ev.my) {
                            self.ntp_pending = 2;
                            return WidgetEvent::Changed;
                        }
                    }
                }
            }
            Tab::Language => {
                if ev.pressed {
                    if let Some(i) = self.locale_btns.iter().position(|r| r.contains(ev.mx, ev.my)) {
                        self.locale = i as u8;
                        Self::update_cfg(|c| c.locale = i as u8);
                        crate::i18n::set_locale_id(i as u8);
                        self.sync_locale(); // relabel + re-layout (mirrored for RTL)
                        return WidgetEvent::Changed;
                    }
                }
            }
            Tab::Storage => {
                let c = self.content_rect();
                if ev.wheel != 0 && c.contains(ev.mx, ev.my) {
                    let max = self.storage_max_scroll();
                    if max > 0 {
                        self.stor_scroll = (self.stor_scroll - ev.wheel * 40).clamp(0, max);
                        return WidgetEvent::Changed;
                    }
                }
            }
        }
        WidgetEvent::None
    }

    fn dt_hits(&self, mx: i32, my: i32) -> bool {
        self.fmt_btns.iter().any(|r| r.contains(mx, my))
            || self.tz_minus.contains(mx, my)
            || self.tz_plus.contains(mx, my)
            || self.dt_steps.iter().any(|(a, b)| a.contains(mx, my) || b.contains(mx, my))
            || [self.dt_set_btn, self.dt_now_btn, self.dt_sync_btn].iter().any(|r| r.contains(mx, my))
    }
}

// ── Theme: custom accent + automatic mode ───────────────────────────────────
impl SettingsPanel {
    fn draw_theme(&mut self, ctx: &mut DrawCtx) {
        let c = self.content_rect();
        let w = c.w as i32;
        let hs = self.text_scale(2);
        let hint = self.hint_px();
        text_at(ctx, c.x, w, c.y, tr("settings.accent_color"), accent(), hs);
        draw_hint(ctx, c.x, c.y + 22, w, tr("settings.accent_hint"), hint);
        for (i, r) in self.accent_swatches.iter().enumerate() {
            let col = if i < N_PRESETS { ACCENT_PRESETS[i].0 } else { self.accent_rgb };
            let selected = if i < N_PRESETS { self.accent_idx as usize == i } else { self.accent_idx == ACCENT_CUSTOM };
            let (cx, cy) = (r.x + r.w as i32 / 2, r.y + r.h as i32 / 2);
            if selected {
                ctx.canvas.fill_circle_aa(cx, cy, r.w / 2 + 5, ctx.theme.fg);
                ctx.canvas.fill_circle_aa(cx, cy, r.w / 2 + 3, CARD_BG());
            }
            ctx.canvas.fill_circle_aa(cx, cy, r.w / 2, col);
            if i == N_PRESETS {
                // The custom swatch carries a small "+" (pick any hue below).
                ctx.canvas.fill_rect(cx - 5, cy - 1, 10, 2, 0xFFFFFF);
                ctx.canvas.fill_rect(cx - 1, cy - 5, 2, 10, 0xFFFFFF);
            }
        }
        // Custom hue: label on the leading side, the rainbow bar after it.
        let hb = self.hue_bar;
        let ls = mirror_rect(Rect::new(c.x, hb.y, HUE_LABEL_W as u32, hb.h), c);
        let label = fit_px(ctx.canvas, tr("settings.custom_color"), 14, HUE_LABEL_W - 8);
        text_px_at(ctx, ls.x, ls.w as i32, hb.y + (hb.h as i32 - 14) / 2, &label, SHELF_DIM(), 14);
        let rtl = is_rtl();
        let bw = hb.w.max(1) as i32;
        for i in 0..bw {
            let k = if rtl { bw - 1 - i } else { i };
            ctx.canvas.fill_rect(hb.x + i, hb.y, 1, hb.h, hue_rgb((k * 360 / bw) as u32));
        }
        let hue = rgb_hue(self.accent_rgb) as i32;
        let k = hue * (bw - 1) / 359;
        let kx = hb.x + if rtl { bw - 1 - k } else { k };
        let ky = hb.y + hb.h as i32 / 2;
        ctx.canvas.fill_circle_aa(kx, ky, 10, 0xFFFFFF);
        ctx.canvas.fill_circle_aa(kx, ky, 7, self.accent_rgb);

        let my = c.y + THEME_MODE_Y;
        text_at(ctx, c.x, w, my, tr("settings.mode"), accent(), hs);
        draw_hint(ctx, c.x, my + 22, w, tr("settings.mode_hint"), hint);
        let sel = if self.theme_auto { 2 } else { self.dark_mode as usize };
        for (i, key) in MODE_KEYS.iter().enumerate() {
            draw_pill(ctx, self.mode_btns[i], tr(key), sel == i, 2);
        }
        let ah = trf2(
            "settings.mode_auto_hint",
            &crate::i18n::fmt().time(crate::desktop_config::AUTO_DARK_FROM as u8, 0, self.clock_24h),
            &crate::i18n::fmt().time(crate::desktop_config::AUTO_LIGHT_FROM as u8, 0, self.clock_24h),
        );
        let pb = self.mode_btns[0];
        draw_hint(ctx, c.x, pb.y + pb.h as i32 + 10, w, &ah, hint);
    }

    /// Pick the hue under `mx` on the custom-colour bar (live; persisted on
    /// release by the caller).
    fn hue_at(&mut self, mx: i32) {
        let hb = self.hue_bar;
        let bw = hb.w.max(2) as i32;
        let mut k = (mx - hb.x).clamp(0, bw - 1);
        if is_rtl() {
            k = bw - 1 - k;
        }
        self.accent_rgb = hue_rgb((k * 359 / (bw - 1)) as u32);
        self.accent_idx = ACCENT_CUSTOM;
        crate::design::color::set_accent(self.accent_rgb);
    }

    fn theme_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if self.hue_drag {
            if ev.left_down || ev.pressed {
                self.hue_at(ev.mx);
                return WidgetEvent::Changed;
            }
            // Released: persist once (not per drag frame).
            self.hue_drag = false;
            let rgb = self.accent_rgb;
            Self::update_cfg(|c| {
                c.accent_idx = ACCENT_CUSTOM;
                c.accent_rgb = rgb;
            });
            return WidgetEvent::Changed;
        }
        if !ev.pressed {
            return WidgetEvent::None;
        }
        if self.hue_bar.expand(8).contains(ev.mx, ev.my) {
            self.hue_drag = true;
            self.hue_at(ev.mx);
            return WidgetEvent::Changed;
        }
        if let Some(i) = self.accent_swatches.iter().position(|r| r.expand(6).contains(ev.mx, ev.my)) {
            let idx = if i < N_PRESETS { i as u8 } else { ACCENT_CUSTOM };
            self.accent_idx = idx;
            Self::update_cfg(|c| c.accent_idx = idx);
            return WidgetEvent::Changed;
        }
        if let Some(i) = self.mode_btns.iter().position(|r| r.contains(ev.mx, ev.my)) {
            let now = sys::gettime();
            Self::update_cfg(|c| {
                c.theme_auto = i == 2;
                if i == 2 {
                    c.sync_auto_theme(now);
                } else {
                    c.dark_mode = i == 1;
                }
            });
            let d = DesktopConfig::load();
            self.theme_auto = d.theme_auto;
            self.dark_mode = d.dark_mode;
            return WidgetEvent::Changed;
        }
        WidgetEvent::None
    }
}

// ── The hosted file dialog ──────────────────────────────────────────────────
impl SettingsPanel {
    fn open_image_picker(&mut self, purpose: FilePick) {
        let mut dlg = FileDialog::open(&pictures_dir(), &IMAGE_EXTS);
        // Hosted in the compositor: decoding thumbnails here would stall the
        // whole desktop (the page previews the chosen image afterwards).
        dlg.set_image_preview(false);
        self.fdlg = Some(dlg);
        self.fdlg_for = purpose;
    }

    fn close_file_dialog(&mut self) {
        self.fdlg = None;
        self.fd_canvas = None; // free the offscreen buffer
    }

    /// The area the dialog lays itself out in: the panel capped at
    /// `FD_HOST_W`×`FD_HOST_H`, centred (keeps the offscreen buffer small).
    fn fd_host(&self) -> Rect {
        let b = self.bounds;
        let (w, h) = (b.w.min(FD_HOST_W), b.h.min(FD_HOST_H));
        Rect::new(b.x + (b.w - w) as i32 / 2, b.y + (b.h - h) as i32 / 2, w, h)
    }

    /// `FileDialog::render` draws from (0, 0) with its own clip, so it can't
    /// paint straight into this window's surface (which is drawn at screen
    /// coordinates through an origin). It renders into an offscreen canvas
    /// cleared to a key colour instead; the panel is dimmed here, and only
    /// the pixels the card covered (anything but the dimmed key) are copied.
    fn draw_file_dialog(&mut self, ctx: &mut DrawCtx) {
        if self.fdlg.is_none() {
            return;
        }
        let b = self.bounds;
        ctx.canvas.fill_rect_alpha(b.x, b.y, b.w, b.h, FD_DIM);
        let host = self.fd_host();
        let s = ctx.canvas.scale().max(1);
        let (dw, dh) = (host.w * s as u32, host.h * s as u32);
        if dw == 0 || dh == 0 {
            return;
        }
        let mut off = match self.fd_canvas.take() {
            Some(c) if c.w == dw && c.h == dh => c,
            _ => Canvas::new(dw, dh),
        };
        off.clear(FD_KEY);
        if let Some(t) = ctx.canvas.take_ttf() {
            off.set_ttf(t);
        }
        if let Some(fd) = self.fdlg.as_mut() {
            fd.render(&mut off, s, host.w as i32, host.h as i32);
        }
        if let Some(t) = off.take_ttf() {
            ctx.canvas.set_ttf(t);
        }
        // The corner of the host is always outside the card: its colour is
        // the dimmed key.
        let mut row = Vec::new();
        off.read_region(0, 0, 1, 1, &mut row);
        let key = row.first().copied().unwrap_or(FD_KEY) & 0x00FF_FFFF;
        ctx.canvas.set_scale(1);
        let (ox, oy) = (host.x * s, host.y * s);
        for j in 0..dh as i32 {
            off.read_region(0, j, dw, 1, &mut row);
            let mut i = 0;
            while i < row.len() {
                if row[i] & 0x00FF_FFFF == key {
                    i += 1;
                    continue;
                }
                let start = i;
                while i < row.len() && row[i] & 0x00FF_FFFF != key {
                    i += 1;
                }
                let n = (i - start) as u32;
                ctx.canvas.blit_rgb(ox + start as i32, oy + j, n, 1, n, &row[start..i]);
            }
        }
        ctx.canvas.set_scale(s);
        self.fd_canvas = Some(off);
    }

    /// Pointer input while the dialog is open (it is window-modal).
    fn file_dialog_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        let host = self.fd_host();
        let Some(fd) = self.fdlg.as_mut() else { return WidgetEvent::None };
        let mut repaint = false;
        if ev.wheel != 0 && host.contains(ev.mx, ev.my) {
            repaint |= fd.on_scroll(ev.wheel as i16);
        }
        let kind = if ev.pressed {
            crate::wsproto::MOUSE_PRESS
        } else if ev.released {
            crate::wsproto::MOUSE_RELEASE
        } else {
            crate::wsproto::MOUSE_MOVE
        };
        let out = fd.on_mouse(kind, ev.mx - host.x, ev.my - host.y, host.w as i32, host.h as i32);
        if self.file_dialog_outcome(out) || repaint { WidgetEvent::Changed } else { WidgetEvent::None }
    }

    /// Act on a dialog outcome; true if the panel needs a repaint.
    fn file_dialog_outcome(&mut self, out: Outcome) -> bool {
        match out {
            Outcome::Pending(r) => r,
            Outcome::Cancel => {
                self.close_file_dialog();
                true
            }
            Outcome::Accept(path) => {
                let purpose = core::mem::replace(&mut self.fdlg_for, FilePick::Wallpaper);
                self.close_file_dialog();
                match purpose {
                    FilePick::Wallpaper => self.pick_wallpaper(&path),
                    FilePick::Avatar(name) => self.set_avatar_from(&name, &path),
                }
                true
            }
        }
    }

    /// A wallpaper chosen with Browse…: decode it first (an unreadable file
    /// must not replace a working wallpaper), then apply.
    fn pick_wallpaper(&mut self, path: &str) {
        match load_image(path) {
            Some(img) => {
                self.set_wallpaper_path(path, Some(&img));
                drop(img);
                self.refresh_wallpapers();
            }
            None => {
                self.wp_msg = String::from(tr("settings.img_unreadable"));
                self.wp_msg_err = true;
            }
        }
    }

    fn wallpaper_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        if ev.pressed && self.wp_browse.contains(ev.mx, ev.my) {
            self.open_image_picker(FilePick::Wallpaper);
            return WidgetEvent::Changed;
        }
        match self.wp_list.on_event(ev) {
            WidgetEvent::Selected(i) => {
                self.apply_wallpaper(i);
                WidgetEvent::Changed
            }
            WidgetEvent::None => WidgetEvent::None,
            _ => WidgetEvent::Changed,
        }
    }

    fn layout_wallpaper(&mut self) {
        let c = self.content_rect();
        let card_h = WP_THUMB_W as i32 * 3 / 4 + 24; // fits the tallest thumbnail
        let by = c.y + 50 + card_h - 46;
        let bw = pill_w(tr("settings.browse")).max(120);
        self.wp_browse = mirror_rect(Rect::new(c.x + WP_THUMB_W as i32 + 28, by, bw, 34), c);
        let top = c.y + 50 + card_h + 12;
        self.wp_list.set_bounds(Rect::new(c.x, top, c.w, (c.y + c.h as i32 - top).max(60) as u32));
    }

    fn draw_wallpaper(&mut self, ctx: &mut DrawCtx) {
        let c = self.content_rect();
        let w = c.w as i32;
        let hs = self.text_scale(2);
        let hint = self.hint_px();
        text_at(ctx, c.x, w, c.y, tr("settings.desktop_wallpaper"), accent(), hs);
        let h = fit_px(ctx.canvas, tr("settings.wp_hint"), hint, w);
        text_px_at(ctx, c.x, w, c.y + 24, &h, SHELF_DIM(), hint);

        // Preview card: the thumbnail on the leading side, then the current
        // file, the status line and Browse….
        let card_h = WP_THUMB_W as i32 * 3 / 4 + 24;
        let card = Rect::new(c.x, c.y + 50, c.w, card_h as u32);
        draw_card(ctx, card);
        let th = self.wp_thumb.as_ref().map_or(90, |t| t.1);
        let tr_ = mirror_rect(Rect::new(card.x + 12, card.y + (card_h - th as i32) / 2, WP_THUMB_W, th), card);
        match self.wp_thumb.as_ref() {
            Some((tw, th, px)) => {
                ctx.canvas.fill_rect(tr_.x - 1, tr_.y - 1, tw + 2, th + 2, CARD_BORDER());
                ctx.canvas.blit_image(tr_.x, tr_.y, *tw, *th, px);
            }
            None => {
                ctx.canvas.fill_round_rect_aa(tr_.x, tr_.y, tr_.w, tr_.h, 6, CARD_BORDER());
                let t = fit_px(ctx.canvas, tr("settings.no_preview"), 13, tr_.w as i32 - 8);
                let tw = ctx.canvas.measure_text_px(&t, 13);
                ctx.canvas.draw_text_px(tr_.x + (tr_.w as i32 - tw) / 2, tr_.y + tr_.h as i32 / 2 - 7, &t, SHELF_DIM(), 13);
            }
        }
        let tx = card.x + WP_THUMB_W as i32 + 28;
        let tw = card.x + card.w as i32 - 14 - tx;
        let span = mirror_rect(Rect::new(tx, 0, tw.max(0) as u32, 0), card);
        let cur = self.wp_thumb_for.clone().unwrap_or_default();
        let (name, dir) = if cur.is_empty() {
            (String::from(tr("settings.wp_default")), String::from(tr("settings.wp_system")))
        } else {
            let (d, n) = split_path(&cur);
            (String::from(n), String::from(d))
        };
        text_px_at(ctx, span.x, tw, card.y + 12, tr("settings.current_wallpaper"), SHELF_DIM(), 13);
        let name = fit_px(ctx.canvas, &name, 15, tw);
        text_px_at(ctx, span.x, tw, card.y + 30, &name, SHELF_TEXT(), 15);
        let dir = fit_px(ctx.canvas, &dir, 13, tw);
        text_px_at(ctx, span.x, tw, card.y + 50, &dir, SHELF_DIM(), 13);
        draw_button(ctx, self.wp_browse, tr("settings.browse"), true);

        self.wp_list.draw(ctx);
        let msg = if self.wp_msg.is_empty() { tr("settings.wp_click") } else { self.wp_msg.as_str() };
        let col = if self.wp_msg_err { 0xD64545 } else { SHELF_DIM() };
        // The status line, above Browse….
        let msg = fit_px(ctx.canvas, msg, 13, tw);
        text_px_at(ctx, span.x, tw, card.y + 74, &msg, col, 13);
    }
}

// ── Users ───────────────────────────────────────────────────────────────────
/// One account row's geometry (shared by drawing and hit-testing).
struct UserRow {
    card: Rect,
    /// "Change picture" (yourself, or anyone for an admin).
    pic: Option<Rect>,
    /// "Delete" (admins only); `can_del` is false for root / yourself.
    del: Option<Rect>,
    can_del: bool,
}

impl SettingsPanel {
    fn refresh_users(&mut self) {
        let mut accts = sys::user_accounts();
        if accts.is_empty() {
            // Listing failed: at least show the signed-in account.
            let si = sys::session_info();
            if si.has_session != 0 {
                accts.push(sys::UserAccount {
                    uid: si.uid,
                    gid: si.gid,
                    role: si.privilege.min(3) as u8,
                    name: session_user(),
                    locked: false,
                    has_password: true,
                    has_avatar: true,
                    current: true,
                    system: si.uid == 0,
                });
            }
        }
        // Avatars are re-read each time the page opens (another session or
        // the greeter may have changed them); they're small 128 px PNGs.
        self.avatars.clear();
        for a in accts.iter().filter(|a| a.has_avatar) {
            if let Some(px) = sys::user_avatar(&a.name).and_then(|png| avatar_disc(&png)) {
                self.avatars.push((a.name.clone(), px));
            }
        }
        self.accounts = accts;
        self.users_scroll = self.users_scroll.clamp(0, self.users_max_scroll());
    }

    /// The signed-in user may manage accounts (the kernel enforces it too).
    fn is_admin(&self) -> bool {
        self.accounts.iter().any(|a| a.current && a.is_admin()) || sys::session_info().privilege >= 2
    }

    /// The list viewport: below the heading + status line, above the
    /// password footer.
    fn users_view(&self) -> Rect {
        let c = self.content_rect();
        let top = c.y + USERS_TOP;
        Rect::new(c.x, top, c.w, (c.y + c.h as i32 - USERS_FOOT_H - top).max(USER_ROW_H) as u32)
    }

    fn users_max_scroll(&self) -> i32 {
        let total = self.accounts.len() as i32 * (USER_ROW_H + USER_ROW_GAP);
        (total - self.users_view().h as i32).max(0)
    }

    fn user_rows(&self) -> Vec<UserRow> {
        let v = self.users_view();
        let admin = self.is_admin();
        self.accounts
            .iter()
            .enumerate()
            .map(|(k, a)| {
                let card = Rect::new(v.x, v.y + k as i32 * (USER_ROW_H + USER_ROW_GAP) - self.users_scroll, v.w, USER_ROW_H as u32);
                let by = card.y + (USER_ROW_H - 32) / 2;
                // Buttons from the trailing edge, then mirrored for RTL.
                let mut x = card.x + card.w as i32 - 12;
                let del = admin.then(|| {
                    let w = pill_w(tr("settings.delete")).max(80);
                    x -= w as i32;
                    let r = mirror_rect(Rect::new(x, by, w, 32), card);
                    x -= 8;
                    r
                });
                let pic = (admin || a.current).then(|| {
                    let w = pill_w(tr("settings.change_picture"));
                    x -= w as i32;
                    mirror_rect(Rect::new(x, by, w, 32), card)
                });
                UserRow { card, pic, del, can_del: !a.system && !a.current && a.uid != 0 }
            })
            .collect()
    }

    fn layout_users(&mut self) {
        let c = self.content_rect();
        let w = pill_w(tr("settings.add_user")).max(110);
        self.add_user_btn = mirror_rect(Rect::new(c.x + c.w as i32 - w as i32, c.y - 4, w, 30), c);
        self.users_scroll = self.users_scroll.clamp(0, self.users_max_scroll());
        if let Some(f) = self.add_form.as_mut() {
            f.layout(self.bounds);
        }
    }

    fn draw_users(&mut self, ctx: &mut DrawCtx) {
        let c = self.content_rect();
        let w = c.w as i32;
        let hs = self.text_scale(2);
        let hint = self.hint_px();
        let admin = self.is_admin();
        text_at(ctx, c.x, w, c.y, tr("settings.accounts"), accent(), hs);
        if admin {
            draw_button(ctx, self.add_user_btn, tr("settings.add_user"), true);
        }
        let (msg, col) = if !self.users_msg.is_empty() {
            (self.users_msg.as_str(), if self.users_msg_err { 0xD64545 } else { 0x2E9E62 })
        } else if admin {
            (tr("settings.users_admin_hint"), SHELF_DIM())
        } else {
            (tr("settings.users_std_hint"), SHELF_DIM())
        };
        let msg = fit_px(ctx.canvas, msg, 13, w);
        text_px_at(ctx, c.x, w, c.y + 30, &msg, col, 13);

        let v = self.users_view();
        let clip = ctx.canvas.push_clip(v.x - 2, v.y, v.w + 4, v.h);
        if self.accounts.is_empty() {
            text_px_at(ctx, c.x, w, v.y + 8, tr("settings.no_accounts"), SHELF_DIM(), 15);
        }
        let rtl = is_rtl();
        for (a, row) in self.accounts.iter().zip(self.user_rows()) {
            let r = row.card;
            if r.y + r.h as i32 <= v.y || r.y >= v.y + v.h as i32 {
                continue;
            }
            draw_card(ctx, r);
            // Avatar disc on the leading side.
            let ar = mirror_rect(Rect::new(r.x + 12, r.y + (USER_ROW_H - AVATAR_SZ as i32) / 2, AVATAR_SZ, AVATAR_SZ), r);
            match self.avatars.iter().find(|(n, _)| *n == a.name) {
                Some((_, px)) => ctx.canvas.blit_image(ar.x, ar.y, AVATAR_SZ, AVATAR_SZ, px),
                None => draw_initial(ctx, ar, &a.name),
            }
            // Name + badges, then the details line.
            let tx = r.x + 12 + AVATAR_SZ as i32 + 12;
            let first_btn = row.pic.or(row.del);
            let tend = match first_btn {
                Some(b) if rtl => r.x + r.w as i32 - (b.x - r.x) - b.w as i32,
                Some(b) => b.x,
                None => r.x + r.w as i32 - 12,
            };
            let tw = (tend - 10 - tx).max(20);
            let span = mirror_rect(Rect::new(tx, 0, tw as u32, 0), r);
            let mut badges: Vec<&str> = alloc::vec![role_label(a.role)];
            if a.current {
                badges.push(tr("settings.you"));
            }
            let badge_w: i32 = badges.iter().map(|b| ctx.canvas.measure_text_px(b, 12) + 14 + 6).sum();
            let name = fit_px(ctx.canvas, &a.name, 15, (tw - badge_w).max(30));
            let nw = ctx.canvas.measure_text_px(&name, 15);
            text_px_at(ctx, span.x, tw, r.y + 13, &name, SHELF_TEXT(), 15);
            let mut bx = if rtl { span.x + tw - nw - 8 } else { span.x + nw + 8 };
            for (i, b) in badges.iter().enumerate() {
                let bw = ctx.canvas.measure_text_px(b, 12) + 14;
                let x = if rtl { bx - bw } else { bx };
                let (bg, fg) = if i == 0 && a.role >= 2 {
                    (crate::design::mix(CARD_BG(), accent(), 40), accent())
                } else {
                    (BTN_SECONDARY(), SHELF_DIM())
                };
                ctx.canvas.fill_round_rect_aa(x, r.y + 12, bw as u32, 18, 9, bg);
                ctx.canvas.draw_text_px(x + 7, r.y + 15, b, fg, 12);
                bx = if rtl { x - 6 } else { x + bw + 6 };
            }
            let mut details = alloc::format!("UID {}", crate::i18n::fmt().int(a.uid as i64));
            if a.locked {
                details.push_str(" · ");
                details.push_str(tr("settings.locked"));
            }
            if !a.has_password {
                details.push_str(" · ");
                details.push_str(tr("settings.no_password"));
            }
            let details = fit_px(ctx.canvas, &details, 13, tw);
            text_px_at(ctx, span.x, tw, r.y + 36, &details, SHELF_DIM(), 13);
            if let Some(p) = row.pic {
                draw_button(ctx, p, tr("settings.change_picture"), false);
            }
            if let Some(d) = row.del {
                if row.can_del {
                    draw_button(ctx, d, tr("settings.delete"), false);
                } else {
                    draw_button_disabled(ctx, d, tr("settings.delete"));
                }
            }
        }
        ctx.canvas.restore_clip(clip);

        let y = c.y + c.h as i32 - USERS_FOOT_H + 12;
        text_at(ctx, c.x, w, y, tr("settings.password"), accent(), hs);
        draw_hint(ctx, c.x, y + 28, w, tr("settings.passwd_hint"), hint);
    }

    fn users_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        let v = self.users_view();
        if ev.wheel != 0 && v.contains(ev.mx, ev.my) {
            let max = self.users_max_scroll();
            if max > 0 {
                self.users_scroll = (self.users_scroll - ev.wheel * 40).clamp(0, max);
                return WidgetEvent::Changed;
            }
        }
        if !ev.pressed {
            return WidgetEvent::None;
        }
        if self.is_admin() && self.add_user_btn.contains(ev.mx, ev.my) {
            let mut f = AddUserForm::new();
            f.layout(self.bounds);
            self.add_form = Some(f);
            self.users_msg.clear();
            return WidgetEvent::Changed;
        }
        if !v.contains(ev.mx, ev.my) {
            return WidgetEvent::None;
        }
        for (k, row) in self.user_rows().into_iter().enumerate() {
            let name = self.accounts[k].name.clone();
            if row.pic.map_or(false, |r| r.contains(ev.mx, ev.my)) {
                self.open_image_picker(FilePick::Avatar(name));
                return WidgetEvent::Changed;
            }
            if row.can_del && row.del.map_or(false, |r| r.contains(ev.mx, ev.my)) {
                self.user_dlg.set_bounds(self.bounds);
                let title = trf("settings.delete_title", &name);
                let body = trf("settings.delete_body", &name);
                self.user_dlg.open_tagged(0, &title, &body, &[tr("settings.delete"), tr("common.cancel")]);
                self.del_name = name;
                return WidgetEvent::Changed;
            }
        }
        WidgetEvent::None
    }

    fn delete_user(&mut self) {
        let name = core::mem::take(&mut self.del_name);
        let r = sys::user_delete(&name);
        if r == 0 {
            self.users_msg = trf("settings.user_deleted", &name);
            self.users_msg_err = false;
        } else {
            self.users_msg = account_err(r, false);
            self.users_msg_err = true;
        }
        self.refresh_users();
    }

    /// Change picture: decode → centre-crop square → 128×128 → PNG → kernel.
    fn set_avatar_from(&mut self, name: &str, path: &str) {
        self.users_msg_err = true;
        let Some(img) = load_image(path) else {
            self.users_msg = String::from(tr("settings.img_unreadable"));
            return;
        };
        let png = avatar_png(&img);
        drop(img);
        if png.len() > mikro_abi::USER_AVATAR_MAX {
            self.users_msg = account_err(-7, true);
            return;
        }
        let r = sys::user_set_avatar(name, &png);
        if r == 0 {
            self.users_msg = trf("settings.avatar_set", name);
            self.users_msg_err = false;
        } else {
            self.users_msg = account_err(r, true);
        }
        self.refresh_users();
    }

    /// Create the account described by the open Add-user form.
    fn submit_add_user(&mut self) {
        let Some(f) = self.add_form.as_mut() else { return };
        let (name, pass, confirm) = (String::from(f.name.value().trim()), f.pass.value(), f.confirm.value());
        if let Some(key) = validate_new_user(&name, pass, confirm) {
            f.err = String::from(tr(key));
            return;
        }
        let r = sys::user_create(&name, pass, f.admin.checked);
        if r == 0 {
            self.add_form = None;
            self.users_msg = trf("settings.user_created", &name);
            self.users_msg_err = false;
            self.refresh_users();
        } else {
            f.err = account_err(r, false);
        }
    }

    /// Pointer input while the Add-user form is open (window-modal).
    fn add_form_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        let Some(f) = self.add_form.as_mut() else { return WidgetEvent::None };
        let mut changed = false;
        for inp in [&mut f.name, &mut f.pass, &mut f.confirm] {
            if inp.on_event(ev) != WidgetEvent::None {
                changed = true;
            }
        }
        if f.admin.on_event(ev) != WidgetEvent::None {
            changed = true;
        }
        if ev.pressed {
            if f.create.contains(ev.mx, ev.my) {
                self.submit_add_user();
                return WidgetEvent::Changed;
            }
            if f.cancel.contains(ev.mx, ev.my) {
                self.add_form = None;
                return WidgetEvent::Changed;
            }
            changed = true; // focus moves
        }
        if changed || ev.left_down || ev.released { WidgetEvent::Changed } else { WidgetEvent::None }
    }

    fn add_form_key(&mut self, b: u8) {
        let Some(f) = self.add_form.as_mut() else { return };
        // A lone Esc cancels (resolved in `tick` when nothing follows it);
        // ESC + '[' is an arrow/Home/End sequence for the focused field.
        if f.esc_at != 0 {
            f.esc_at = 0;
            if b != b'[' {
                self.add_form = None;
                return;
            }
            if let Some(inp) = f.focused_input() {
                inp.on_key(0x1b);
                inp.on_key(b'[');
            }
            return;
        }
        match b {
            0x1b => f.esc_at = sys::vdso_uptime_ms().max(1),
            b'\t' => {
                let k = f.focused().map_or(0, |k| (k + 1) % 3);
                for (i, inp) in [&mut f.name, &mut f.pass, &mut f.confirm].into_iter().enumerate() {
                    inp.set_focus(i == k);
                }
            }
            b'\r' | b'\n' => self.submit_add_user(),
            _ => {
                f.err.clear();
                if let Some(inp) = f.focused_input() {
                    inp.on_key(b);
                }
            }
        }
    }
}

/// The Add-user sheet: name, password + confirmation, an Administrator
/// checkbox, an inline error line and Create / Cancel.
struct AddUserForm {
    card: Rect,
    name: Box<TextInput>,
    pass: Box<TextInput>,
    confirm: Box<TextInput>,
    admin: Box<Checkbox>,
    create: Rect,
    cancel: Rect,
    err: String,
    /// When a lone Esc arrived (0 = none) — see `add_form_key`.
    esc_at: i64,
}

const FORM_W: i32 = 440;
const FORM_H: i32 = 340;
const FORM_LABEL_W: i32 = 150;

impl AddUserForm {
    fn new() -> Box<AddUserForm> {
        let mut pass = TextInput::new("");
        pass.mask = true;
        let mut confirm = TextInput::new("");
        confirm.mask = true;
        let mut name = TextInput::new(tr("settings.username_example"));
        name.set_focus(true);
        Box::new(AddUserForm {
            card: Rect::new(0, 0, 0, 0),
            name,
            pass,
            confirm,
            admin: Checkbox::new(tr("settings.make_admin"), false),
            create: Rect::new(0, 0, 0, 0),
            cancel: Rect::new(0, 0, 0, 0),
            err: String::new(),
            esc_at: 0,
        })
    }

    /// Rebuild the label-carrying widgets after a locale change.
    fn relabel(&mut self) {
        self.admin = Checkbox::new(tr("settings.make_admin"), self.admin.checked);
        let mut name = TextInput::new(tr("settings.username_example"));
        name.set_text(self.name.value());
        name.set_focus(self.name.has_focus());
        self.name = name;
    }

    fn focused(&self) -> Option<usize> {
        [&self.name, &self.pass, &self.confirm].iter().position(|t| t.has_focus())
    }

    fn focused_input(&mut self) -> Option<&mut Box<TextInput>> {
        match self.focused()? {
            0 => Some(&mut self.name),
            1 => Some(&mut self.pass),
            _ => Some(&mut self.confirm),
        }
    }

    /// Centre the card in the panel; rows are laid out LTR and mirrored.
    fn layout(&mut self, b: Rect) {
        let w = FORM_W.min(b.w as i32 - 24).max(260);
        let h = FORM_H.min(b.h as i32 - 24).max(260);
        let card = Rect::new(b.x + (b.w as i32 - w) / 2, b.y + (b.h as i32 - h) / 2, w as u32, h as u32);
        self.card = card;
        let m = |r: Rect| mirror_rect(r, card);
        let fx = card.x + 20 + FORM_LABEL_W;
        let fw = (card.x + w - 20 - fx).max(80) as u32;
        for (k, inp) in [&mut self.name, &mut self.pass, &mut self.confirm].into_iter().enumerate() {
            inp.set_bounds(m(Rect::new(fx, card.y + 60 + k as i32 * 44, fw, 32)));
        }
        self.admin.set_bounds(Rect::new(card.x + 20, card.y + 196, (w - 40) as u32, 28));
        let by = card.y + h - 54;
        self.create = m(Rect::new(card.x + w - 20 - 130, by, 130, 34));
        self.cancel = m(Rect::new(card.x + w - 20 - 130 - 10 - 120, by, 120, 34));
    }

    fn draw(&mut self, ctx: &mut DrawCtx, host: Rect) {
        ctx.canvas.fill_rect_alpha(host.x, host.y, host.w, host.h, 0x66000000);
        let c = self.card;
        let w = c.w as i32;
        ctx.canvas.fill_round_rect_aa(c.x - 1, c.y - 1, c.w + 2, c.h + 2, 15, CARD_BORDER());
        ctx.canvas.fill_round_rect_aa(c.x, c.y, c.w, c.h, 14, CARD_BG());
        text_at(ctx, c.x + 20, w - 40, c.y + 20, tr("settings.add_user_title"), SHELF_TEXT(), 2);
        let labels = ["settings.username", "settings.password", "settings.confirm_password"];
        for (k, key) in labels.iter().enumerate() {
            let y = c.y + 60 + k as i32 * 44;
            let ls = mirror_rect(Rect::new(c.x + 20, y, (FORM_LABEL_W - 10) as u32, 32), c);
            let l = fit_px(ctx.canvas, tr(key), 14, FORM_LABEL_W - 10);
            text_px_at(ctx, ls.x, ls.w as i32, y + 9, &l, SHELF_DIM(), 14);
        }
        self.name.draw(ctx);
        self.pass.draw(ctx);
        self.confirm.draw(ctx);
        self.admin.draw(ctx);
        let (msg, col) = if self.err.is_empty() { (tr("settings.add_user_hint"), SHELF_DIM()) } else { (self.err.as_str(), 0xD64545) };
        draw_hint_col(ctx, c.x + 20, c.y + 234, w - 40, msg, 13, col);
        draw_button(ctx, self.create, tr("settings.create"), true);
        draw_button(ctx, self.cancel, tr("common.cancel"), false);
    }
}

/// Inline checks before asking the kernel (it validates again): the i18n
/// key of the first problem, or None.
fn validate_new_user(name: &str, pass: &str, confirm: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("settings.err_name_empty");
    }
    let ok_chars = name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if name.len() > 31 || !ok_chars || !name.as_bytes()[0].is_ascii_lowercase() {
        return Some("settings.err_name_chars");
    }
    if pass.chars().count() < 6 {
        return Some("settings.err_pass_short");
    }
    if pass.len() > 128 || pass.chars().any(|c| c.is_control()) {
        return Some("settings.err_pass_long");
    }
    if pass != confirm {
        return Some("settings.err_pass_mismatch");
    }
    None
}

/// A friendly, translated message for an accounts-syscall errno.
fn account_err(r: i64, set_avatar: bool) -> String {
    String::from(tr(sys::user_error_key(r, set_avatar)))
}

fn role_label(role: u8) -> &'static str {
    tr(match role {
        0 => "settings.role_guest",
        1 => "settings.role_standard",
        2 => "settings.role_admin",
        _ => "settings.role_root",
    })
}

/// No picture: the name's first letter on a colour derived from the name.
fn draw_initial(ctx: &mut DrawCtx, r: Rect, name: &str) {
    let h = name.bytes().fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    let (cx, cy) = (r.x + r.w as i32 / 2, r.y + r.h as i32 / 2);
    ctx.canvas.fill_circle_aa(cx, cy, r.w / 2, hue_rgb(h % 360));
    let ch: String = name.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_default();
    let tw = ctx.canvas.measure_text_px(&ch, 18);
    ctx.canvas.draw_text_px(cx - tw / 2, cy - 10, &ch, 0xFFFFFF, 18);
}

/// Decode an avatar PNG into an `AVATAR_SZ`² disc (anti-aliased edge).
fn avatar_disc(png: &[u8]) -> Option<Vec<u32>> {
    let img = crate::image::decode(png).ok().filter(|i| i.w > 0 && i.h > 0)?;
    let n = AVATAR_SZ;
    let mut px = cover_sample(&img, n, n);
    // 4×4 supersampled disc coverage, in 1/8-pixel units (centre = radius = 4n).
    let c = (n * 4) as i32;
    let r2 = c * c;
    for y in 0..n as i32 {
        for x in 0..n as i32 {
            let mut inside = 0;
            for sy in 0..4 {
                for sx in 0..4 {
                    let dx = (x * 8 + sx * 2 + 1) - c;
                    let dy = (y * 8 + sy * 2 + 1) - c;
                    if dx * dx + dy * dy <= r2 {
                        inside += 1;
                    }
                }
            }
            let p = &mut px[(y as u32 * n + x as u32) as usize];
            let a = (*p >> 24) * inside / 16;
            *p = (a << 24) | (*p & 0x00FF_FFFF);
        }
    }
    Some(px)
}

/// The avatar upload: centre-cropped square, `AVATAR_UPLOAD`² PNG.
fn avatar_png(img: &crate::image::Image) -> Vec<u8> {
    let side = img.w.min(img.h);
    // Crop exactly when it is cheap; pre-reduce huge photos while cropping.
    let sq = if side <= 1024 {
        let (x0, y0) = ((img.w - side) / 2, (img.h - side) / 2);
        let mut sq = crate::image::Image::new(side, side);
        for y in 0..side {
            let src = ((y0 + y) * img.w + x0) as usize;
            let dst = (y * side) as usize;
            sq.px[dst..dst + side as usize].copy_from_slice(&img.px[src..src + side as usize]);
        }
        sq
    } else {
        crate::image::Image { w: 512, h: 512, px: cover_sample(img, 512, 512) }
    };
    let small = crate::image::scale(&sq, AVATAR_UPLOAD, AVATAR_UPLOAD);
    crate::image::png::encode(&small)
}

impl Widget for SettingsPanel {
    fn bounds(&self) -> Rect {
        self.bounds
    }

    fn set_bounds(&mut self, r: Rect) {
        self.bounds = r;
        self.tabs.set_bounds(r);
        self.power_dlg.set_bounds(r);
        let c = self.content_rect();
        self.layout_sound();
        self.notif_switch.set_bounds(Rect::new(c.x, c.y, c.w, 28));
        self.dnd_switch.set_bounds(Rect::new(c.x, c.y + 40, c.w, 28));
        self.layout_notif_apps();
        // Built first so the blink switch can be placed just below the last
        // pill-button row, whatever its actual wrapped height turns out to be.
        self.layout_appearance();
        let below_btns = self.appearance_btns.last().map_or(c.y, |b| b.rect.y + b.rect.h as i32);
        self.blink_switch.set_bounds(Rect::new(c.x, below_btns + 16, c.w, 26));

        self.layout_theme();
        self.layout_mouse();
        self.layout_keyboard();
        self.layout_accessibility();
        self.layout_display();
        self.layout_datetime();
        self.layout_power();
        self.layout_misc();
        self.layout_wallpaper();
        self.layout_users();
        self.user_dlg.set_bounds(r);
        self.layout_about();
        self.stor_scroll = self.stor_scroll.clamp(0, self.storage_max_scroll());
    }

    fn tick(&mut self) -> bool {
        // A lone Esc in the file dialog / Add-user form cancels once no
        // escape sequence followed it.
        if let Some(fd) = self.fdlg.as_mut() {
            let out = fd.tick();
            if self.file_dialog_outcome(out) {
                return true;
            }
        }
        if let Some(f) = self.add_form.as_ref() {
            if f.esc_at != 0 && sys::vdso_uptime_ms() - f.esc_at >= 40 {
                self.add_form = None;
                return true;
            }
        }
        // A requested SNTP sync runs here, after "contacting…" was painted.
        if self.ntp_pending == 1 {
            self.ntp_pending = 0;
            self.run_ntp();
            return true;
        }
        // The Date & Time page shows a live clock: repaint once per second.
        if self.tab == Tab::DateTime {
            let now = sys::gettime();
            if now != self.last_secs {
                self.last_secs = now;
                return true;
            }
        }
        self.disk_bar.tick()
    }

    fn draw(&mut self, ctx: &mut DrawCtx) {
        self.sync_locale();
        if !self.fallback_loaded && (self.tab == Tab::Language || crate::i18n::is_rtl()) {
            // Arabic glyphs live in the fallback font (process-wide).
            ctx.canvas.load_fallback_fonts();
            self.fallback_loaded = true;
        }
        // Window background + the category sidebar.
        self.tabs.draw(ctx);

        let c = self.content_rect();
        let w = c.w as i32;
        let hs = self.text_scale(2);
        let hint = self.hint_px();
        match self.tab {
            Tab::Sound => self.draw_sound(ctx),
            Tab::Network => self.draw_network(ctx),
            Tab::Storage => self.draw_storage(ctx),
            Tab::Display => self.draw_display(ctx),
            Tab::DateTime => self.draw_datetime(ctx),
            Tab::Power => self.draw_power(ctx),
            Tab::Keyboard => self.draw_keyboard(ctx),
            Tab::Accessibility => self.draw_accessibility(ctx),
            Tab::Appearance => {
                let mut drawn = [false; 4];
                for btn in &self.appearance_btns {
                    if !drawn[btn.group as usize] {
                        drawn[btn.group as usize] = true;
                        text_at(ctx, c.x, w, btn.rect.y - HEAD_H + 4, group_label(btn.group), accent(), hs);
                    }
                    let selected = current_value(&self.term_cfg, btn.group) == btn.value;
                    draw_pill(ctx, btn.rect, btn.label, selected, 2);
                }
                self.blink_switch.draw(ctx);
            }
            Tab::Notifications => {
                self.notif_switch.draw(ctx);
                self.dnd_switch.draw(ctx);
                draw_hint(ctx, c.x, c.y + 76, c.w as i32, tr("settings.dnd_hint"), hint);
                text_at(ctx, c.x, w, c.y + 110, tr("settings.apps"), accent(), hs);
                draw_hint(ctx, c.x, c.y + 136, w, tr("settings.apps_hint"), hint);
                if self.notif_apps.is_empty() {
                    text_px_at(ctx, c.x, w, c.y + 172, tr("settings.no_notif_apps"), SHELF_DIM(), 15);
                }
                for (i, r) in self.notif_app_rects.iter().enumerate() {
                    let Some((name, allowed)) = self.notif_apps.get(i) else { continue };
                    draw_card(ctx, *r);
                    // Name on the leading side; "Allowed" + switch on the trailing one.
                    let state = if *allowed { tr("settings.allowed") } else { tr("settings.blocked") };
                    let t = link_switch_rect(*r);
                    let sw = ctx.canvas.measure_text_px(state, 13);
                    let shown = crate::wm::shell_ext::sender_display(name);
                    let name = fit_px(ctx.canvas, shown, 15, r.w as i32 - 32 - t.w as i32 - 24 - sw);
                    text_px_at(ctx, r.x + 16, r.w as i32 - 32, r.y + (r.h as i32 - 15) / 2 - 1, &name, SHELF_TEXT(), 15);
                    let sx = if is_rtl() { t.x + t.w as i32 + 12 } else { t.x - 12 - sw };
                    ctx.canvas.draw_text_px(sx, r.y + (r.h as i32 - 13) / 2, state, SHELF_DIM(), 13);
                    draw_toggle(ctx, t, *allowed);
                }
            }
            Tab::Theme => self.draw_theme(ctx),
            Tab::Mouse => {
                text_at(ctx, c.x, w, c.y, tr("settings.cursor_clicking"), accent(), hs);
                let speed_pct = pct_label(pct_to_range(self.mouse_speed_slider.value, 25, 400) as u16);
                let dbl_ms = trf("settings.n_ms", &crate::i18n::fmt().int(pct_to_range(100 - self.dblclick_slider.value, 150, 800) as i64));
                let scroll_pct = pct_label(pct_to_range(self.scroll_speed_slider.value, 25, 400) as u16);
                for (slider, readout) in [
                    (&mut self.mouse_speed_slider, speed_pct),
                    (&mut self.dblclick_slider, dbl_ms),
                    (&mut self.scroll_speed_slider, scroll_pct),
                ] {
                    slider.draw(ctx);
                    let b = slider.bounds;
                    let tw = ctx.canvas.measure_text_px(&readout, hint);
                    ctx.canvas.draw_text_px(trailing_x(b, tw), b.y + (b.h as i32 - 16) / 2, &readout, SHELF_DIM(), hint);
                }
                self.swap_switch.draw(ctx);
                self.ctrlclick_switch.draw(ctx);

                self.scroll_natural_switch.draw(ctx);
            }
            Tab::About => {
                // "MikroOS" is the product name: not translated.
                let fg = ctx.theme.fg;
                text_at(ctx, c.x, w, c.y, "MikroOS", fg, self.text_scale(3));
                let line = alloc::format!("{} 0.1 · {} · x86-64", tr("settings.version"), tr("settings.rust_microkernel"));
                text_at(ctx, c.x, w, c.y + 32, &line, SHELF_DIM(), hs);
                self.about_view.draw(ctx);
            }
            Tab::Wallpaper => self.draw_wallpaper(ctx),
            Tab::Language => {
                text_at(ctx, c.x, w, c.y, tr("settings.language"), accent(), hs);
                for (i, r) in self.locale_btns.iter().enumerate() {
                    draw_pill(ctx, *r, LOCALES[i].0, self.locale == i as u8, 2);
                }
                text_at(ctx, c.x, w, c.y + 90, tr("settings.region_format"), accent(), hs);
                draw_card(ctx, Rect::new(c.x, c.y + 118, c.w, 64));
                text_px_at(ctx, c.x + 16, w - 32, c.y + 128, LOCALES[self.locale.min(2) as usize].1, SHELF_TEXT(), 16);
                text_px_at(ctx, c.x + 16, w - 32, c.y + 154, tr("settings.region_example"), SHELF_DIM(), hint);
                draw_hint(ctx, c.x, c.y + 200, c.w as i32, tr("settings.language_hint"), hint);
            }
            Tab::Users => self.draw_users(ctx),
        }
        // The window manager only calls `draw`, so modal overlays go last here.
        self.power_dlg.draw_overlay(ctx);
        self.user_dlg.draw_overlay(ctx);
        if let Some(f) = self.add_form.as_mut() {
            f.draw(ctx, self.bounds);
        }
        self.draw_file_dialog(ctx);
        if self.ntp_pending == 2 {
            // "Contacting…" has been painted; the (blocking) sync runs on the
            // next tick.
            self.ntp_pending = 1;
        }
    }

    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        self.sync_locale();
        // Window-modal overlays, topmost first.
        if self.fdlg.is_some() {
            return self.file_dialog_event(ev);
        }
        if self.add_form.is_some() {
            return self.add_form_event(ev);
        }
        if self.user_dlg.is_open() {
            if let WidgetEvent::Selected(i) = self.user_dlg.on_event(ev) {
                if i == 0 {
                    self.delete_user();
                }
            }
            return WidgetEvent::Changed;
        }
        if self.power_dlg.is_open() {
            if let WidgetEvent::Selected(i) = self.power_dlg.on_event(ev) {
                if i == 0 {
                    let action = self.power_dlg.tag;
                    self.do_power(action);
                }
            }
            return WidgetEvent::Changed;
        }
        let te = self.tabs.on_event(ev);
        if let Some(i) = self.tabs.take_changed() {
            self.switch_tab(i);
            return WidgetEvent::Changed;
        }
        if self.tabs.header_rect().contains(ev.mx, ev.my) {
            return if te == WidgetEvent::None { WidgetEvent::None } else { WidgetEvent::Changed };
        }
        let e = self.page_event(ev);
        if e == WidgetEvent::None && te != WidgetEvent::None {
            return WidgetEvent::Changed;
        }
        e
    }

    fn on_key(&mut self, b: u8) -> bool {
        if let Some(fd) = self.fdlg.as_mut() {
            let out = fd.on_key(b);
            self.file_dialog_outcome(out);
            return true;
        }
        if self.add_form.is_some() {
            self.add_form_key(b);
            return true;
        }
        if self.user_dlg.is_open() {
            self.user_dlg.on_key(b);
            if self.user_dlg.take_choice() == Some(0) {
                self.delete_user();
            }
            return true;
        }
        if self.power_dlg.is_open() {
            self.power_dlg.on_key(b);
            // Enter / Esc resolve right away (no pointer event may follow).
            if let Some(i) = self.power_dlg.take_choice() {
                if i == 0 {
                    let action = self.power_dlg.tag;
                    self.do_power(action);
                }
            }
            return true;
        }
        // Ctrl+PageUp / Ctrl+PageDown (and arrows while the sidebar has focus).
        if self.tabs.on_key(b) {
            // TabView applies keyboard switches on its next event; flush it now.
            let _ = self.tabs.on_event(&EventCtx::at(i32::MIN / 2, i32::MIN / 2));
            if let Some(i) = self.tabs.take_changed() {
                self.switch_tab(i);
            }
            return true;
        }
        match self.tab {
            Tab::Wallpaper => return self.wp_list.on_key(b),
            _ => {}
        }
        if self.tab != Tab::Network || !self.net_editing || self.net_dhcp {
            return false;
        }
        let Some(f) = self.net_inputs.iter().position(|t| t.has_focus()) else {
            return false;
        };
        match b {
            b'\t' => {
                self.net_inputs[f].set_focus(false);
                self.net_inputs[(f + 1) % 4].set_focus(true);
                true
            }
            b'\r' | b'\n' => {
                self.apply_net_edit();
                true
            }
            _ => self.net_inputs[f].on_key(b),
        }
    }

    fn has_focus(&self) -> bool {
        self.fdlg.is_some()
            || self.add_form.is_some()
            || self.user_dlg.is_open()
            || self.power_dlg.is_open()
            || self.tabs.has_focus()
            || (self.tab == Tab::Network && self.net_editing && !self.net_dhcp && self.net_inputs.iter().any(|t| t.has_focus()))
    }

    fn show_page(&mut self, page: u8) -> bool {
        let Some(&(tab, _)) = TABS.get(page as usize) else {
            return false;
        };
        self.tabs.select(page as usize);
        self.tab = tab;
        self.on_tab_shown();
        true
    }

    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if let Some(fd) = self.fdlg.as_ref() {
            let host = self.fd_host();
            let text = fd.is_text_at(mx - host.x, my - host.y, host.w as i32, host.h as i32);
            return if text { CursorKind::Text } else { CursorKind::Default };
        }
        if let Some(f) = self.add_form.as_ref() {
            if [&f.name, &f.pass, &f.confirm].iter().any(|t| t.bounds.contains(mx, my)) {
                return CursorKind::Text;
            }
            return pointer_if([f.create, f.cancel, f.admin.bounds].iter().any(|r| r.contains(mx, my)));
        }
        if self.user_dlg.is_open() {
            return self.user_dlg.cursor_hint(mx, my);
        }
        if self.power_dlg.is_open() {
            return self.power_dlg.cursor_hint(mx, my);
        }
        if self.tabs.header_rect().contains(mx, my) {
            return self.tabs.cursor_hint(mx, my);
        }
        match self.tab {
            Tab::Sound => {
                let hits = [self.mute_switch.bounds, self.alert_switch.bounds, self.click_switch.bounds, self.sound_test_rect()];
                if hits.iter().any(|r| r.contains(mx, my)) { CursorKind::Pointer } else { self.vol_slider.cursor_hint(mx, my) }
            }
            Tab::Network => {
                let l = self.net_layout();
                if self.net_editing && !self.net_dhcp && l.inputs.iter().any(|r| r.contains(mx, my)) {
                    return CursorKind::Text;
                }
                let mut hits: Vec<Rect> = l.rows.iter().take(self.ifaces.len()).copied().collect();
                if self.eth0_selected() {
                    if self.net_editing {
                        hits.extend([l.pill_dhcp, l.pill_manual, l.apply, l.cancel]);
                    } else {
                        hits.extend([l.renew, l.edit]);
                    }
                }
                pointer_if(hits.iter().any(|r| r.contains(mx, my)))
            }
            Tab::Appearance => pointer_if(self.appearance_btns.iter().any(|b| b.rect.contains(mx, my))),
            Tab::Notifications => pointer_if(
                self.notif_switch.bounds.contains(mx, my)
                    || self.dnd_switch.bounds.contains(mx, my)
                    || self.notif_app_rects.iter().any(|r| link_switch_rect(*r).expand(6).contains(mx, my)),
            ),
            Tab::Theme => pointer_if(
                self.accent_swatches.iter().any(|r| r.expand(6).contains(mx, my))
                    || self.mode_btns.iter().any(|r| r.contains(mx, my))
                    || self.hue_bar.expand(8).contains(mx, my),
            ),
            Tab::Mouse => CursorKind::Default,
            Tab::Keyboard => pointer_if(
                self.kbd_rate_btns.iter().chain(self.kbd_delay_btns.iter()).chain(self.kbd_layout_btns.iter()).any(|r| r.contains(mx, my)),
            ),
            Tab::Accessibility => pointer_if(self.text_size_btns.iter().any(|r| r.contains(mx, my))),
            Tab::About => self.about_view.cursor_hint(mx, my),
            Tab::Wallpaper => {
                if self.wp_browse.contains(mx, my) { CursorKind::Pointer } else { self.wp_list.cursor_hint(mx, my) }
            }
            Tab::Users => {
                let rows = self.user_rows();
                let hit = (self.is_admin() && self.add_user_btn.contains(mx, my))
                    || (self.users_view().contains(mx, my)
                        && rows.iter().any(|r| r.pic.map_or(false, |p| p.contains(mx, my)) || (r.can_del && r.del.map_or(false, |d| d.contains(mx, my)))));
                pointer_if(hit)
            }
            Tab::Display => pointer_if(
                self.disp_mode_btns.iter().chain(self.scale_btns.iter()).chain(self.lock_btns.iter()).any(|r| r.contains(mx, my))
                    || self.lock_now_btn.contains(mx, my),
            ),
            Tab::DateTime => pointer_if(self.dt_hits(mx, my)),
            Tab::Language => pointer_if(self.locale_btns.iter().any(|r| r.contains(mx, my))),
            Tab::Storage => CursorKind::Default,
            Tab::Power => pointer_if(
                [self.pw_sleep, self.pw_restart, self.pw_shutdown].iter().chain(self.sleep_btns.iter()).any(|r| r.contains(mx, my)),
            ),
        }
    }
}

fn pointer_if(hit: bool) -> CursorKind {
    if hit { CursorKind::Pointer } else { CursorKind::Default }
}

/// Block-device name of the MikroFS system disk (`statfs` reports it).
const ROOT_DISK: &str = "ata0";
/// Storage page card heights.
const ROOT_CARD_H: i32 = 132;
const VOL_CARD_H: i32 = 60;

/// `trf` with two `{}` placeholders, filled in order.
fn trf2(key: &'static str, a: &str, b: &str) -> String {
    tr(key).replacen("{}", a, 1).replacen("{}", b, 1)
}

/// A NUL-padded UTF-8 field as `&str`.
fn cstr(b: &[u8]) -> &str {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    core::str::from_utf8(&b[..end]).unwrap_or("?")
}

/// Secondary text wrapped to `w` (at most two lines), start-aligned.
fn draw_hint(ctx: &mut DrawCtx, x: i32, y: i32, w: i32, text: &str, px: u32) {
    let lines = wrap_text_px(ctx.canvas, text, px, w);
    for (i, l) in lines.iter().take(2).enumerate() {
        text_px_at(ctx, x, w, y + i as i32 * (px as i32 + 4), l, SHELF_DIM(), px);
    }
}

/// Draw `text` (bitmap `scale`) at the leading edge of the span `[x, x+w)`:
/// left-aligned for LTR, right-aligned for RTL.
fn text_at(ctx: &mut DrawCtx, x: i32, w: i32, y: i32, text: &str, col: u32, scale: u32) {
    let tx = if is_rtl() { x + w - ctx.canvas.measure_text(text, scale) } else { x };
    ctx.canvas.draw_text(tx, y, text, col, None, scale);
}

/// [`text_at`] for pixel-sized text.
fn text_px_at(ctx: &mut DrawCtx, x: i32, w: i32, y: i32, text: &str, col: u32, px: u32) {
    let tx = if is_rtl() { x + w - ctx.canvas.measure_text_px(text, px) } else { x };
    ctx.canvas.draw_text_px(tx, y, text, col, px);
}

/// x of `tw`-wide text at the TRAILING edge of the span `[x, x+w)` (a value
/// opposite a start-aligned label).
fn end_x(x: i32, w: i32, tw: i32) -> i32 {
    if is_rtl() { x } else { x + w - tw }
}

/// x of a `tw`-wide readout just past the trailing end of control `b` (a
/// slider's value): right of it for LTR, left of it for RTL.
fn trailing_x(b: Rect, tw: i32) -> i32 {
    if is_rtl() { b.x - 12 - tw } else { b.x + b.w as i32 + 12 }
}

/// One About row: a dim key column and its value (mirrored for RTL).
struct KvRow {
    bounds: Rect,
    key: String,
    val: String,
}
const KV_KEY_W: i32 = 160;
impl Widget for KvRow {
    fn bounds(&self) -> Rect {
        self.bounds
    }
    fn set_bounds(&mut self, r: Rect) {
        self.bounds = r;
    }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        let b = self.bounds;
        let px = ctx.theme.px(16);
        let key = fit_px(ctx.canvas, &self.key, px, KV_KEY_W - 8);
        let val = fit_px(ctx.canvas, &self.val, px, b.w as i32 - KV_KEY_W);
        let kr = mirror_rect(Rect::new(b.x, b.y, KV_KEY_W as u32, b.h), b);
        let vr = mirror_rect(Rect::new(b.x + KV_KEY_W, b.y, b.w.saturating_sub(KV_KEY_W as u32), b.h), b);
        text_px_at(ctx, kr.x, kr.w as i32, b.y, &key, SHELF_DIM(), px);
        text_px_at(ctx, vr.x, vr.w as i32, b.y, &val, SHELF_TEXT(), px);
    }
}

/// A small line icon for a Network connection row, centred on (cx, cy):
/// 0 = Ethernet port, 1 = loopback ring, 2 = Wi-Fi arcs. `bg` is the badge
/// disc colour (used to cut shapes out).
fn draw_net_icon(ctx: &mut DrawCtx, kind: u8, cx: i32, cy: i32, col: u32, bg: u32) {
    let cv = &mut *ctx.canvas;
    match kind {
        0 => {
            // RJ45 socket: a body with a latch tab and three contacts.
            cv.fill_round_rect_aa(cx - 8, cy - 7, 16, 11, 2, col);
            cv.fill_rect(cx - 4, cy + 4, 8, 3, col);
            for k in 0..3 {
                cv.fill_rect(cx - 5 + k * 4, cy - 4, 2, 4, bg);
            }
        }
        1 => {
            // A ring with an arrowhead: traffic that comes straight back.
            cv.fill_circle_aa(cx, cy, 8, col);
            cv.fill_circle_aa(cx, cy, 5, bg);
            cv.fill_rect(cx + 2, cy - 9, 7, 6, bg);
            cv.stroke_line_aa(cx + 1, cy - 9, cx + 5, cy - 6, 2, col);
            cv.stroke_line_aa(cx + 1, cy - 4, cx + 5, cy - 6, 2, col);
        }
        _ => {
            // Concentric arcs (upper halves of rings) over a dot.
            let base = cy + 6;
            let clip = cv.push_clip(cx - 12, cy - 9, 24, 15);
            cv.fill_circle_aa(cx, base, 13, col);
            cv.fill_circle_aa(cx, base, 10, bg);
            cv.fill_circle_aa(cx, base, 8, col);
            cv.fill_circle_aa(cx, base, 5, bg);
            cv.restore_clip(clip);
            cv.fill_circle_aa(cx, base - 1, 2, col);
        }
    }
}

/// May this session move the system clock? The kernel only lets root set it;
/// the compositor itself may run privileged, so Settings applies the same
/// rule to the signed-in user rather than lending its own rights.
fn session_is_admin() -> bool {
    let si = sys::session_info();
    si.has_session == 0 || si.uid == 0
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}
fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if is_leap(y) { 29 } else { 28 },
        _ => 30,
    }
}
/// Days since 1970-01-01 for a civil date (Hinnant's days_from_civil).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = ((m + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// "UTC+05:30" / "UTC-03:00" / "UTC".
fn fmt_utc_offset(min: i32) -> String {
    if min == 0 {
        return String::from("UTC");
    }
    let sign = if min < 0 { '-' } else { '+' };
    let a = min.abs();
    alloc::format!("UTC{}{:02}:{:02}", sign, a / 60, a % 60)
}

/// The logged-in user's name ("" when no session).
fn session_user() -> String {
    let si = sys::session_info();
    if si.has_session == 0 {
        return String::new();
    }
    let end = si.username.iter().position(|&b| b == 0).unwrap_or(si.username.len());
    String::from_utf8_lossy(&si.username[..end]).into_owned()
}

/// Physical RAM currently allocated (frames × 4 KiB), from `sysinfo`.
fn mem_in_use() -> u64 {
    let mut info = sys::SysInfo::zeroed();
    if sys::sysinfo(&mut info) < 0 {
        return 0;
    }
    info.frames_allocated.saturating_mul(4096)
}

/// Regular-file names in `dir` (empty if it doesn't exist).
fn list_dir(dir: &str) -> Vec<String> {
    let mut path = Vec::with_capacity(dir.len() + 1);
    path.extend_from_slice(dir.as_bytes());
    path.push(0);
    let mut out = Vec::new();
    for idx in 0..512u64 {
        let mut de = sys::DirEntry::zeroed();
        if sys::readdir(&path, idx, &mut de) <= 0 {
            break;
        }
        if !de.is_dir() {
            let n = de.name_str();
            if !n.is_empty() {
                out.push(String::from(n));
            }
        }
    }
    out.sort();
    out
}

fn is_image(name: &str) -> bool {
    let lower: String = name.chars().map(|c| c.to_ascii_lowercase()).collect();
    IMAGE_EXTS.iter().any(|e| lower.len() > e.len() && lower.ends_with(e) && lower.as_bytes()[lower.len() - e.len() - 1] == b'.')
}

/// A soft light card (Network rows / Settings card language).
fn draw_card(ctx: &mut DrawCtx, r: Rect) {
    ctx.canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, 12, CARD_BORDER());
    ctx.canvas.fill_round_rect_aa(r.x + 1, r.y + 1, r.w.saturating_sub(2), r.h.saturating_sub(2), 11, CARD_BG());
}

/// Network page geometry (see `SettingsPanel::net_layout`).
struct NetLayout {
    rows: Vec<Rect>, // one per interface, then the Wi-Fi row
    details_y: i32,
    body: i32,
    renew: Rect,
    edit: Rect,
    pill_dhcp: Rect,
    pill_manual: Rect,
    inputs: [Rect; 4],
    apply: Rect,
    cancel: Rect,
}

fn iface_name(i: &mikro_abi::NetIface) -> &str {
    cstr(&i.name)
}

/// The link on/off switch at the trailing end of a connection row (the left
/// end in RTL).
fn link_switch_rect(row: Rect) -> Rect {
    mirror_rect(Rect::new(row.x + row.w as i32 - 16 - 46, row.y + (row.h as i32 - 26) / 2, 46, 26), row)
}

/// A hand-drawn on/off switch; the "on" knob sits on the trailing side
/// (left in RTL).
fn draw_toggle(ctx: &mut DrawCtx, t: Rect, on: bool) {
    let col = if on { accent() } else { TOGGLE_OFF() };
    ctx.canvas.fill_round_rect_aa(t.x, t.y, t.w, t.h, t.h / 2, col);
    let r = t.h as i32 / 2 - 3;
    let right = on != is_rtl();
    let cx = if right { t.x + t.w as i32 - 3 - r } else { t.x + 3 + r };
    ctx.canvas.fill_circle_aa(cx, t.y + t.h as i32 / 2, r as u32, 0xFFFFFF);
}

/// A push button (primary = accent fill), label centred both ways.
fn draw_button(ctx: &mut DrawCtx, r: Rect, label: &str, primary: bool) {
    let (bg, fg) = if primary { (accent(), 0xFFFFFF) } else { (BTN_SECONDARY(), SHELF_TEXT()) };
    ctx.canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, 10, bg);
    let label = ctx.canvas.fit_text(label, 2, r.w as i32 - 16);
    let tw = ctx.canvas.measure_text(&label, 2);
    ctx.canvas.draw_text(r.x + (r.w as i32 - tw) / 2, r.y + (r.h as i32 - 16) / 2, &label, fg, None, 2);
}

/// Two rects in visual left-to-right order.
fn ordered(a: Rect, b: Rect) -> (Rect, Rect) {
    if a.x <= b.x { (a, b) } else { (b, a) }
}

/// "W x H" with locale digits.
fn res_text(w: u32, h: u32) -> String {
    let f = crate::i18n::fmt();
    alloc::format!("{} x {}", f.digits(&alloc::format!("{}", w)), f.digits(&alloc::format!("{}", h)))
}

/// Locale-aware byte size (KB / MB / GB …).
fn fmt_bytes(n: u64) -> String {
    crate::i18n::fmt().bytes(n)
}

// ── Theme / wallpaper / users helpers ───────────────────────────────────────
const N_PRESETS: usize = ACCENT_PRESETS.len();
/// Theme page: label column before the custom-hue bar; y of the Mode section.
const HUE_LABEL_W: i32 = 130;
const THEME_MODE_Y: i32 = 146;
const MODE_KEYS: [&str; 3] = ["settings.mode_light", "settings.mode_dark", "settings.mode_auto"];

/// Image types the decoders handle (the Browse… / Change picture filter).
const IMAGE_EXTS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "bmp"];
const DEFAULT_WALLPAPER: &str = "/etc/system/assets/wallpaper.bmp";
/// Wallpaper preview width (its height follows the screen's aspect).
const WP_THUMB_W: u32 = 160;

/// The hosted file dialog's layout area cap, its backdrop dim and the
/// offscreen key colour (never produced by the dialog's own palette).
const FD_HOST_W: u32 = 640;
const FD_HOST_H: u32 = 520;
const FD_DIM: u32 = 0xAA_05_06_08;
const FD_KEY: u32 = 0xFF00FF;

/// Users page geometry.
const USERS_TOP: i32 = 52;
const USERS_FOOT_H: i32 = 76;
const USER_ROW_H: i32 = 60;
const USER_ROW_GAP: i32 = 8;
const AVATAR_SZ: u32 = 40;
/// Uploaded avatar size (the greeter shows it too).
const AVATAR_UPLOAD: u32 = 128;

/// What the hosted Open dialog is choosing a file for.
#[derive(Clone, PartialEq)]
enum FilePick {
    Wallpaper,
    /// A new picture for this account.
    Avatar(String),
}

/// `hue` (0..360) at the custom-accent saturation/brightness (legible under
/// white text, like the presets).
fn hue_rgb(hue: u32) -> u32 {
    let (v, lo) = (214u32, 72u32);
    let h = hue % 360;
    let f = (h % 60) * 255 / 60;
    let up = lo + (v - lo) * f / 255;
    let down = v - (v - lo) * f / 255;
    let (r, g, b) = match h / 60 {
        0 => (v, up, lo),
        1 => (down, v, lo),
        2 => (lo, v, up),
        3 => (lo, down, v),
        4 => (up, lo, v),
        _ => (v, lo, down),
    };
    (r << 16) | (g << 8) | b
}

/// The hue (0..360) of an RGB colour.
fn rgb_hue(c: u32) -> u32 {
    let (r, g, b) = (((c >> 16) & 0xFF) as i32, ((c >> 8) & 0xFF) as i32, (c & 0xFF) as i32);
    let max = r.max(g).max(b);
    let d = max - r.min(g).min(b);
    if d == 0 {
        return 0;
    }
    let h = if max == r {
        60 * (g - b) / d
    } else if max == g {
        120 + 60 * (b - r) / d
    } else {
        240 + 60 * (r - g) / d
    };
    h.rem_euclid(360) as u32
}

fn cpath(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

/// Read and decode an image file.
fn load_image(path: &str) -> Option<crate::image::Image> {
    let bytes = sys::read_file_all(&cpath(path))?;
    crate::image::decode(&bytes).ok().filter(|i| i.w > 0 && i.h > 0 && i.px.len() >= (i.w * i.h) as usize)
}

/// Read and decode an image file for display at (at least) `w`×`h` — the
/// reduced-scale JPEG decode; other formats decode in full.
fn load_image_thumb(path: &str, w: u32, h: u32) -> Option<crate::image::Image> {
    let bytes = sys::read_file_all(&cpath(path))?;
    crate::image::decode_thumbnail(&bytes, w, h).ok().filter(|i| i.w > 0 && i.h > 0 && i.px.len() >= (i.w * i.h) as usize)
}

/// `img` scaled to cover `tw`×`th` (centre-cropped), box-filtered with a
/// bounded number of samples per output pixel.
fn cover_sample(img: &crate::image::Image, tw: u32, th: u32) -> Vec<u32> {
    let (sw, sh) = (img.w as u64, img.h as u64);
    let (tw64, th64) = (tw.max(1) as u64, th.max(1) as u64);
    let (cw, ch) = if sw * th64 > sh * tw64 { ((sh * tw64 / th64).max(1), sh) } else { (sw, (sw * th64 / tw64).max(1)) };
    let (cx, cy) = ((sw - cw) / 2, (sh - ch) / 2);
    let mut out = Vec::with_capacity((tw * th) as usize);
    for y in 0..th64 {
        let y0 = cy + y * ch / th64;
        let y1 = (cy + (y + 1) * ch / th64).clamp(y0 + 1, sh);
        let sy = ((y1 - y0) / 8).max(1);
        for x in 0..tw64 {
            let x0 = cx + x * cw / tw64;
            let x1 = (cx + (x + 1) * cw / tw64).clamp(x0 + 1, sw);
            let sx = ((x1 - x0) / 8).max(1);
            let (mut a, mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64, 0u64);
            let mut yy = y0;
            while yy < y1 {
                let mut xx = x0;
                while xx < x1 {
                    let p = img.px[(yy * sw + xx) as usize] as u64;
                    a += p >> 24;
                    r += (p >> 16) & 0xFF;
                    g += (p >> 8) & 0xFF;
                    b += p & 0xFF;
                    n += 1;
                    xx += sx;
                }
                yy += sy;
            }
            let n = n.max(1);
            out.push((((a / n) << 24) | ((r / n) << 16) | ((g / n) << 8) | (b / n)) as u32);
        }
    }
    out
}

/// ("/dir", "name") of an absolute path.
fn split_path(p: &str) -> (&str, &str) {
    match p.rfind('/') {
        Some(0) => ("/", &p[1..]),
        Some(i) => (&p[..i], &p[i + 1..]),
        None => ("", p),
    }
}

fn dir_exists(dir: &str) -> bool {
    let mut de = sys::DirEntry::zeroed();
    sys::readdir(&cpath(dir), 0, &mut de) >= 0
}

/// Where Browse… / Change picture start: ~/Pictures, else the stock pictures.
fn pictures_dir() -> String {
    let pics = alloc::format!("{}/Pictures", super::shell_ext::session_home());
    for d in [pics.as_str(), "/etc/system/assets/pictures", "/etc/system/assets"] {
        if dir_exists(d) {
            return String::from(d);
        }
    }
    String::from("/")
}

/// [`draw_hint`] in a given colour.
fn draw_hint_col(ctx: &mut DrawCtx, x: i32, y: i32, w: i32, text: &str, px: u32, col: u32) {
    let lines = wrap_text_px(ctx.canvas, text, px, w);
    for (i, l) in lines.iter().take(2).enumerate() {
        text_px_at(ctx, x, w, y + i as i32 * (px as i32 + 4), l, col, px);
    }
}

/// A greyed-out push button (the action isn't allowed here).
fn draw_button_disabled(ctx: &mut DrawCtx, r: Rect, label: &str) {
    ctx.canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, 10, crate::design::mix(BTN_SECONDARY(), CARD_BG(), 128));
    let label = ctx.canvas.fit_text(label, 2, r.w as i32 - 16);
    let tw = ctx.canvas.measure_text(&label, 2);
    ctx.canvas.draw_text(r.x + (r.w as i32 - tw) / 2, r.y + (r.h as i32 - 16) / 2, &label, crate::design::mix(SHELF_DIM(), CARD_BG(), 110), None, 2);
}
