//! Window manager + desktop shell.
//!
//! Z-ordered windows with modern chrome: a soft drop shadow, anti-aliased
//! rounded body, a subtly accent-tinted title bar with a vector app icon and
//! three circular controls (close / maximize / minimize), all driven by the
//! [`crate::design`] tokens. Windows drag by the title bar, resize from their
//! left / right / bottom edges, maximize to the work area, or minimize to pills
//! in the menu bar. The dock launches apps with vector icons. Each window's
//! content is a [`Widget`] tree, re-laid-out on every resize.

#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::animation::{Anim, Easing};
use crate::canvas::Canvas;
use crate::design::{self};
use crate::i18n::{is_rtl, mirror_rect, mirror_x, tr, trf};
use crate::icon::Icon;
use crate::sys;
use crate::widget::{
    ClipboardList, CursorKind, DrawCtx, Label,
    Layout, Panel, Rect, Theme, Widget,
};
use crate::wsproto;


/// Window content backed by a client process's shared-memory surface. Its `draw`
/// just blits the mapped pixel buffer (opaque) into the window's content area, so
/// an external app's window reuses ALL the normal chrome/shadow/drag/taskbar code.
/// Input is not handled here — the `WindowManager` forwards it to the owner over
/// IPC (see `feed_key`/`on_mouse`).
pub struct ExternalContent {
    pub ptr: usize,  // SHM surface base in the compositor's address space
    pub w: u32,      // current logical content width
    pub h: u32,      // current logical content height
    pub stride: u32, // SHM row stride in pixels (screen width — fixed)
    pub cap: usize,  // SHM length in pixels (for a safe slice)
    glass: u32,      // 0 = opaque; else the alpha to composite the content at
                     // (glassy/translucent window — the wallpaper shows through)
    bounds: Rect,
}

impl ExternalContent {
    pub fn new(ptr: usize, w: u32, h: u32, stride: u32, cap: usize) -> Box<ExternalContent> {
        Box::new(ExternalContent { ptr, w, h, stride, cap, glass: 0, bounds: Rect::new(0, 0, w, h) })
    }
    /// Composite this window's content translucently (glassy) at `alpha` instead
    /// of opaque, so the wallpaper shows through.
    pub fn with_glass(mut self: Box<Self>, alpha: u32) -> Box<Self> {
        self.glass = alpha;
        self
    }
}

impl Widget for ExternalContent {
    fn bounds(&self) -> Rect {
        self.bounds
    }
    fn set_bounds(&mut self, r: Rect) {
        self.bounds = r;
    }
    fn set_content_size(&mut self, w: u32, h: u32) {
        // Never show more columns than one SHM row holds: blitting `w > stride`
        // columns at `stride` would read each row's tail out of the NEXT row —
        // the skewed-content bug when a fixed-size client was maximized. A client
        // that wants to fill a wider window registers a wider stride (the whole
        // screen, like the terminal) and re-renders on RESIZE.
        self.w = w.min(self.stride);
        // Never advertise more rows than the SHM surface physically holds: draw()
        // slices `cap` u32s and blits `h` rows at `stride`, so `stride*h` must stay
        // within `cap`. A resize/maximize must not let the logical size outrun the
        // mapping (otherwise the blit would walk past the shared surface).
        let max_h = if self.stride == 0 { 0 } else { (self.cap / self.stride as usize) as u32 };
        self.h = h.min(max_h);
    }
    fn set_glass(&mut self, alpha: u32) {
        self.glass = if alpha >= 255 { 0 } else { alpha.max(0x60) };
    }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        // PLAUSIBILITY / anti-corruption guard. A client's SHM surface is mapped high
        // in the user address space (the SHM window, far above 64 KiB). If `ptr` is
        // 0 OR any implausibly-small value, the ExternalContent struct has been
        // corrupted (a stray heap write / use-after-free), and slicing it would read
        // through a near-null pointer and fault the whole compositor (the
        // `read at 0x18c` crash). Skip this frame instead of dying, and log ONCE so
        // the corruption is visible without spamming. `stride`/`cap` are likewise
        // sanity-checked so a corrupted geometry can't drive an out-of-bounds slice.
        const MIN_SHM_PTR: usize = 0x1_0000; // nothing valid maps below 64 KiB
        if self.stride == 0 {
            return;
        }
        if self.ptr < MIN_SHM_PTR || self.cap == 0 || self.cap > (1usize << 30) {
            use core::sync::atomic::{AtomicBool, Ordering};
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                crate::sys::debug(alloc::format!(
                    "[compositor] WARN: external surface corrupted (ptr={:#x} stride={} cap={}) — frame skipped, window content struct was clobbered",
                    self.ptr, self.stride, self.cap
                ).as_bytes());
            }
            return;
        }
        let px = unsafe { core::slice::from_raw_parts(self.ptr as *const u32, self.cap) };
        let dw = self.bounds.w.min(self.w);
        let dh = self.bounds.h.min(self.h);
        if self.glass > 0 {
            ctx.canvas.blit_rgb_glass(self.bounds.x, self.bounds.y, dw, dh, self.stride, px, self.glass);
        } else {
            ctx.canvas.blit_rgb(self.bounds.x, self.bounds.y, dw, dh, self.stride, px);
            // The window can be larger than what the client's surface covers (a
            // client that can't grow, or one that hasn't re-rendered after a
            // RESIZE yet): fill the uncovered right/bottom bands with the body
            // colour instead of leaving stale backbuffer pixels there.
            let b = self.bounds;
            if b.w > dw {
                ctx.canvas.fill_rect(b.x + dw as i32, b.y, b.w - dw, b.h, WIN_BODY());
            }
            if b.h > dh {
                ctx.canvas.fill_rect(b.x, b.y + dh as i32, dw, b.h - dh, WIN_BODY());
            }
        }
    }
}

// Animation durations, in compositor frames.
const ANIM_OPEN: i32 = 16;
const ANIM_CLOSE: i32 = 12;
const ANIM_MIN: i32 = 14;

/// A transition a window is currently playing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AnimKind {
    None,
    Open,     // fade + scale up (appear)
    Close,    // fade + scale down, then the window is removed
    Minimize, // fade + shrink, then the window becomes Minimized
    Restore,  // fade + scale up from a minimized pill
}

pub const MENU_H: u32 = 0; // no top bar: maximized windows reach the top edge
pub const DOCK_H: u32 = 70; // bottom band reserved for the shelf (PILL_H + 2×SHELF_MB, at 1× UI scale)

/// Effective integer UI scale of the shell chrome (shelf, tray, popups,
/// launcher, menus, toasts, tooltips): 1 or 2. Derived from
/// `DesktopConfig::ui_scale` (200 % → 2×; 125/150 % are not applied) and only
/// honoured when the logical desktop it leaves is still at least 960×540 —
/// see `WindowManager::refresh_ui_scale`. Static so the geometry helpers
/// (`work_area`, shelf band) that have no `self` can read it.
static UI_SCALE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

/// The effective shell UI scale (1 or 2).
pub(super) fn ui() -> u32 {
    UI_SCALE.load(core::sync::atomic::Ordering::Relaxed).max(1)
}

/// The bottom band the shelf reserves, in physical pixels.
pub(super) fn dock_band() -> u32 {
    DOCK_H * ui()
}

// Launcher app grid geometry (see `launcher_cell`).
const LAUNCHER_COLS: usize = 5; // minimum; wide screens get more (`launcher_cols`)
const LAUNCHER_TOP: i32 = 166; // top of the scrollable app area (below the search box)
const LAUNCHER_BOTTOM_PAD: i32 = 44; // keeps the grid clear of the hint line
const LAUNCHER_CELL_W: i32 = 148;
const LAUNCHER_CELL_H: i32 = 136;
pub const TITLE_H: u32 = 34;
/// Title-bar height on screen (physical px): scales with the UI scale.
pub(super) fn title_h() -> u32 {
    TITLE_H * ui()
}
/// A physical rect in the shell's logical units (÷ UI scale) — window chrome
/// is drawn at logical size through a canvas / pen scaled by the UI scale.
pub(super) fn to_logical(r: Rect) -> Rect {
    let u = ui();
    Rect::new(r.x / u as i32, r.y / u as i32, r.w / u, r.h / u)
}

// Bottom floating shelf: a circular search button (left), the app dock (centre)
// and the system tray (right) — flat, square-cornered bars like the windows.
const PILL_H: i32 = 50; // shelf bar height
const SHELF_MB: i32 = 10; // gap from the screen bottom
const SHELF_MS: i32 = 16; // gap from the screen sides
const SEARCH_W: i32 = 50; // the search is a circular button (PILL_H wide)
const DOCK_TILE: i32 = 40; // circular app-icon cell in the dock
const DOCK_GAP: i32 = 14;
const DOCK_PAD: i32 = 12;

// Desktop switcher (centre of the shelf): mini-screen size, gaps, pill.
const DS_SLOT_W: i32 = 24;
const DS_SLOT_H: i32 = 16;
const DS_GAP: i32 = 8;
const DS_PAD: i32 = 12;
const DS_H: i32 = 36;
const DS_MARGIN: i32 = 16; // minimum gap to the dock / tray

const TRAY_PAD: i32 = 14; // tray inner side padding
const TRAY_ICON_GAP: i32 = 9; // gap between status icons
const TRAY_TEXT_GAP: i32 = 12; // gap before the clock text

/// Which system-tray icon's popup is currently open. Each tray icon is an
/// independent button with its own flyout.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TrayPanel {
    None,
    Notifications, // bell
    Network,       // Wi-Fi
    Volume,
    Battery,
    Calendar, // clock
    Quick,    // quick settings (Ethernet / DND / dark mode / screenshot / volume)
}

// Translucent "glass" bars (0xAARRGGBB — alpha lets the wallpaper show through).
// Light frosted theme: near-white translucent pills with dark icons/text.
// Tray flyouts: fully opaque cards (any translucency let dark windows behind
// show through as a grey cast), hairline border, soft neutral shadow.
/// Calendar day-row height, and the time/date/clock header above the month.
const CAL_ROW_H: i32 = 34;
const CAL_HEADER_H: i32 = 112;

/// The current theme accent color (Settings → Theme). A function, not a
/// const, so picking a new preset actually recolors the shell — see
/// `design::color::accent`'s doc comment for why this and the unrelated
/// `design::color::ACCENT` constant are two different things.
pub(super) fn accent() -> u32 {
    design::color::accent()
}

/// Frame count for a chrome animation (open/close/minimize/restore) —
/// collapses to a single, visually-instant frame when Settings →
/// Accessibility → Reduce motion is on. A fresh disk read per call is fine:
/// these fire only at discrete window actions, never per rendered frame.
pub(super) fn anim_frames(n: i32) -> i32 {
    if crate::desktop_config::DesktopConfig::load().reduce_motion {
        1
    } else {
        n
    }
}

const RESIZE_MARGIN: i32 = 6; // grab band along resizable edges
const MIN_W: u32 = 260;
const MIN_H: u32 = 150;
const CTRL_W: i32 = 30; // window-control hit cell width (spans the full title height)
const CTRL_PAD_R: i32 = 10; // gap between the rightmost control and the window edge (clears the rounded corner)
const BORDER_W: i32 = 1; // flat border thickness

// Light, rounded window chrome — a soft shadow, rounded corners, a near-white
// title bar with a hairline, and dark title controls (matches the reference).
const WIN_RADIUS: u32 = 12; // rounded card corners
const WIN_PAD: i32 = 14; // uniform padding between content and the window edges
const WIN_CLOSE_HOVER: u32 = 0xE0506A; // close hover background (red)

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WinState {
    Normal,
    Maximized,
    Minimized,
}

/// Which built-in application a dock entry launches.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AppKind {
    Files,
    Terminal,
    Settings,
    Gallery,
    Calculator,
    Network,
    TaskManager,
    Preview,
    Notepad,
    Paint,
    Camera,
    Notes,
    Calendar,
    Reminders,
    Photos,
    DiskUtility,
    SystemInfo,
    Screenshot,
}

pub struct DockApp {
    pub label: &'static str,
    pub color: u32,
    /// The app's IDENTITY (English): matched against the title a client
    /// registers, window grouping, pins/recents and saved geometry. Never shown
    /// as-is — the UI shows [`DockApp::name`].
    pub title: &'static str,
    pub icon: Icon,
    pub kind: AppKind,
    /// i18n key of the displayed (translated) app name.
    pub name_key: &'static str,
}

impl DockApp {
    /// The app's name in the current locale.
    pub fn name(&self) -> &'static str {
        tr(self.name_key)
    }
}

/// What to show for a window titled `title` (its stored English identity):
/// the translated app name for known apps, else the title unchanged.
pub(super) fn display_title(title: &str) -> &str {
    if let Some(a) = DOCK.iter().find(|a| a.title == title) {
        return a.name();
    }
    match title {
        "About This Device" => tr("about.title"),
        "Clipboard" => tr("shell.clipboard"),
        _ => title,
    }
}

pub const DOCK: [DockApp; 18] = [
    DockApp { label: "Files", color: 0x5B8CFF, title: "Files", icon: Icon::Folder, kind: AppKind::Files, name_key: "app.files" },
    DockApp { label: "Terminal", color: 0x3FCB8E, title: "Terminal", icon: Icon::Terminal, kind: AppKind::Terminal, name_key: "app.terminal" },
    DockApp { label: "Notepad", color: 0x4F8DE0, title: "Notepad", icon: Icon::Document, kind: AppKind::Notepad, name_key: "app.notepad" },
    DockApp { label: "Paint", color: 0xE0584F, title: "Paint", icon: Icon::Paint, kind: AppKind::Paint, name_key: "app.paint" },
    DockApp { label: "Preview", color: 0x3FB7CB, title: "Preview", icon: Icon::Image, kind: AppKind::Preview, name_key: "app.preview" },
    DockApp { label: "Camera", color: 0x47506A, title: "Camera", icon: Icon::Camera, kind: AppKind::Camera, name_key: "app.camera" },
    DockApp { label: "Notes", color: 0xF2B53A, title: "Notes", icon: Icon::Notes, kind: AppKind::Notes, name_key: "app.notes" },
    DockApp { label: "Calendar", color: 0xE5484D, title: "Calendar", icon: Icon::CalendarApp, kind: AppKind::Calendar, name_key: "app.calendar" },
    DockApp { label: "Reminders", color: 0x3B82F6, title: "Reminders", icon: Icon::Reminders, kind: AppKind::Reminders, name_key: "app.reminders" },
    DockApp { label: "Photos", color: 0xF06A9B, title: "Photos", icon: Icon::Photos, kind: AppKind::Photos, name_key: "app.photos" },
    DockApp { label: "Screenshot", color: 0x2F9E8F, title: "Screenshot", icon: Icon::Screenshot, kind: AppKind::Screenshot, name_key: "app.screenshot" },
    DockApp { label: "Disk Utility", color: 0x6B7A90, title: "Disk Utility", icon: Icon::Disk, kind: AppKind::DiskUtility, name_key: "app.diskutil" },
    DockApp { label: "System Information", color: 0x5B6CF0, title: "System Information", icon: Icon::Info, kind: AppKind::SystemInfo, name_key: "app.sysinfo" },
    DockApp { label: "Calculator", color: 0x6E56E8, title: "Calculator", icon: Icon::Calculator, kind: AppKind::Calculator, name_key: "app.calculator" },
    DockApp { label: "Settings", color: 0xE6B43C, title: "Settings", icon: Icon::Settings, kind: AppKind::Settings, name_key: "app.settings" },
    DockApp { label: "Network", color: 0x3FB7CB, title: "Network", icon: Icon::Globe, kind: AppKind::Network, name_key: "app.network" },
    DockApp { label: "Monitor", color: 0xE0584F, title: "System Monitor", icon: Icon::Activity, kind: AppKind::TaskManager, name_key: "app.taskmanager" },
    DockApp { label: "Widgets", color: 0xB070E0, title: "Widgets", icon: Icon::Grid, kind: AppKind::Gallery, name_key: "app.widgets" },
];

/// One client-published tab, drawn as a pill in the title bar.
#[derive(Clone)]
pub struct TabInfo {
    pub label: String,
    pub live: bool, // show the green "running" dot
}

/// A real tray notification, pushed by any process over the window-server
/// protocol (`wsproto::NOTIFY`) — see `WindowManager::push_notification`.
pub struct Notification {
    pub id: u64,      // stable id (per-item dismiss, toast ↔ history link)
    pub app: String,  // sender identity: the sending process's name (resolved
                      // by the compositor from the IPC sender pid — unforgeable)
    pub title: String,
    pub body: String,
    pub at_secs: i64, // wall-clock time it was received (WindowManager::now_secs)
}

/// Oldest notifications are evicted once the list passes this length — a
/// misbehaving/spammy sender can grow the list but never unbounded memory.
const MAX_NOTIFICATIONS: usize = 50;

// Title-bar tab strip geometry (single-row layout: icon + name, tabs, controls).

#[derive(Clone, Copy)]
enum Grab {
    Move(i32, i32), // pointer offset from window origin
    Resize { l: bool, r: bool, t: bool, b: bool, orect: Rect, sx: i32, sy: i32 },
}


pub struct WindowManager {
    pub windows: Vec<Window>,
    theme: Theme,
    grab: Option<Grab>,
    spawn_n: i32,
    /// Pid of the login greeter we spawned (0 = none). Only it may register the
    /// full-screen chromeless "Login" overlay — otherwise any client could put up
    /// a fake lock screen that grabs focus and harvests the password.
    login_pid: u64,
    /// Set by Log Out; the compositor loop takes it to re-arm "start the
    /// desktop on next login".
    logout_pending: bool,
    pub clock: String,
    tray_panel: TrayPanel, // which system-tray icon's popup is open (None = closed)
    notifications: Vec<Notification>, // real pushed notifications (wsproto::NOTIFY), newest last
    start_open: bool, // the fullscreen start launcher (app search)
    asleep: bool,     // screen-off overlay (Sleep): blanked until the next input
    launcher_query: String, // search/filter text in the launcher (mirrors `launcher_edit`)
    /// The launcher search field's editor (caret, selection, clipboard).
    launcher_edit: core::cell::RefCell<crate::widget::LineEdit>,
    launcher_hover: Option<usize>, // tile under the pointer (index into `launcher_layout().0`)
    launcher_scroll: i32,          // app-area scroll offset (logical px; clamped in `launcher_layout`)
    shelf_hot: i32,   // hovered shelf pill: 0 = tray, else -1
    wifi_on: bool,    // Wi-Fi (eth0 link) on/off — mirrors the real interface state
    net_ip: [u8; 4],  // eth0's current IPv4 (cached from net_ifaces for the tray/panel)
    net_gw: [u8; 4],  // eth0's gateway
    net_synced: bool, // whether net state has been read from the kernel at least once
    battery_present: bool, // real ACPI battery detected (see sys::battery_info) — hides
                            // the tray battery icon entirely when false, rather than
                            // showing a fabricated percentage
    volume: i32,      // volume 0..100 (tray slider, visual)
    muted: bool,      // output muted (the level is kept for unmute)
    vol_drag: bool,   // currently dragging the volume slider
    now_secs: i64,    // current wall-clock time (Unix seconds), for the tray popup
    clock_w: i32,     // measured pixel width of the clock string (TTF-accurate)
    screen_w: u32,    // last composed screen width (for key-driven launches)
    screen_h: u32,    // last composed screen height (for menu clamping)
    next_id: u32,     // next window id (stable taskbar order)
    wallpaper: Vec<u32>, // desktop background (screen-sized 0xAARRGGBB), or empty
    wp_w: u32,
    wp_h: u32,
    launcher_blur: Vec<u32>, // downsampled desktop snapshot, blurred under the launcher
    blur_w: u32,
    blur_h: u32,
    icons: Option<IconSet>, // decoded SVG glyphs (None → fall back to vector icons)
    cal_offset: i32,        // tray calendar month offset from the current month
    menu: Option<ContextMenu>, // open system context menu, if any
    externals: Vec<ExternalWin>, // client-process windows (window-server side)
    focused_external: u32,  // window id of the focused external window, or 0
    desk: desktop::Desktop, // desktop icons + widgets (see desktop.rs)
    drag_drop: Option<dnd::Dnd>, // an active drag-and-drop (see dnd.rs)
    splash_t0: i64,         // uptime (ms) the boot splash first showed; 0 = not yet
    splash_last: i64,       // uptime (ms) of the last splash animation frame
    logged_in: bool,        // a user session is active — gates the desktop shell
                            // (dock/tray/launcher). Pre-login only the wallpaper
                            // + the full-screen greeter are composed.
    ss_off: Option<Canvas>, // reusable 2× offscreen tile for supersampling the shelf
    ss_tile: Vec<u32>,      // downsampled 1× tile (scratch for the dock/tray blit)
    last_titlebar_click_ms: i64, // vDSO uptime of the last title-bar press, for double-click detection (-1 = none yet)
    last_titlebar_click_wid: u32, // which window that press landed on
    ss_read: Vec<u32>,      // backbuffer region read back to seed the tile backdrop
    workspace: u8,          // the visible virtual desktop (0..N_WORKSPACES)
    ws_flash: i32,          // frames left to show the workspace-switch toast
    switcher: Option<Switcher>, // Alt+Tab overlay (open while Alt is held)
    kmods: u8,              // last seen keyboard modifier bits (mikro_abi::KMOD_*)
    super_alone: bool,      // Super went down and no other key followed (yet) → launcher on release
    snap_preview: Option<Rect>, // drag-to-edge target shown while moving a window
    full_redraw: bool,      // a shortcut restacked/hid windows → full recompose (take_full_redraw)
    extra_damage: Option<Rect>, // drag damage outside the dragged window (snap preview)

    // ── Notifications (see shell_ext.rs) ──
    toasts: Vec<shell_ext::Toast>, // transient banners (top-right), newest last
    notif_seq: u64,         // next Notification::id
    notif_scroll: usize,    // first visible row in the notification center
    dnd: bool,              // Do Not Disturb (mirrors DesktopConfig::dnd)
    toast_damage: bool,     // a toast just vanished → one more repaint of its area
    // ── Settings mirrored from DesktopConfig (reloaded on CONFIG_GEN change) ──
    cfg_gen: u32,
    clock_24h: bool,
    tz_offset_min: i32,
    wallpaper_path: String, // what the current wallpaper was loaded from ("" = default)
    wallpaper_dirty: bool,  // (re)load the wallpaper at the next compose
    idle_lock_min: u16,
    last_input_secs: i64,   // last keyboard/mouse activity (Unix secs), for idle locking
    // ── Screenshot ──
    shot_write: Option<shell_ext::PendingWrite>, // screenshot still being written to disk
    capture: Option<capture::CaptureUi>, // capture toolbar / selection overlay (see capture.rs)
    cap_req: Option<(capture::Target, capture::CapAfter)>, // capture to take (by the compositor loop)
    cap_countdown: Option<capture::Countdown>, // a timed capture waiting to fire
    cap_timer: u8,          // capture timer: 0 / 3 / 5 s (remembered for the session)
    cap_after: capture::CapAfter, // what the toolbar does after a capture
    shot: Option<capture::Shot>, // last capture: PNG pipeline + thumbnail toast
    capturing: bool,        // composing a frame for capture: hide toasts / capture UI
    // ── Launcher pins / recents ──
    pinned: Vec<String>,    // app titles pinned to the launcher's top row
    recent: Vec<String>,    // recently launched app titles, most recent first
    launcher_menu_app: Option<usize>, // DOCK index the launcher's right-click menu targets
    guest_session: bool,    // the current session is the temporary guest session
    // ── Wave 3 (see session.rs) ──
    launcher_setting_hover: Option<usize>, // hovered Settings-page result row in the launcher
    hover_wid: u32,         // external window last sent a hover MOVE (0 = none)
    hover_ms: i64,          // when that hover MOVE was sent (rate limit)
    hover_pos: (i32, i32),  // content-local position of the last hover MOVE
    hover_probe: (i32, i32), // pointer position the tooltip target was last computed for
    last_ptr: (i32, i32),   // pointer position of the previous on_mouse
    restart_requested: bool, // Ctrl+Alt+Backspace: exit so serviced restarts us
    tooltip: Option<session::Tooltip>, // hovered tooltip target (shown after a delay)
    session_end: Option<session::SessionEnd>, // Log Out / Restart / Shut Down in progress
    locale_seen: crate::i18n::Locale, // locale the shell was last laid out for (see `check_locale`)
}

/// Number of virtual desktops (Super+1..4, Ctrl+Alt+Left/Right).
pub const N_WORKSPACES: u8 = 4;

/// The Alt+Tab window switcher: window ids in most-recently-used order and
/// the highlighted entry.
pub(super) struct Switcher {
    pub(super) ids: Vec<u32>,
    pub(super) sel: usize,
}

/// Bookkeeping for a window owned by another process (its pixels live in a
/// shared-memory segment; input is forwarded to `pid` over IPC).
struct ExternalWin {
    id: u32,      // = the wrapping `Window.id`
    pid: u64,     // owning client process
    shm_id: u64,  // shared-memory segment id (for detach)
    w: u32,
    h: u32,
    key_events: bool, // registered with REG_KEY_EVENTS: send KEYEV, not KEY
    cursor: u8,       // requested pointer shape over the content (wsproto::CURSOR_*)
    /// The client has COMMITted at least one frame (its surface holds real
    /// pixels, not the zero-filled segment — see `splash`).
    committed: bool,
    /// Largest content the client's surface can show (stride × cap/stride):
    /// the window is never made bigger, or the rest would be blank.
    max_w: u32,
    max_h: u32,
}

impl WindowManager {
    pub fn new(theme: Theme) -> Self {
        // Persisted desktop-shell settings (currently just the tray volume
        // level) — falls back to sane defaults if the file doesn't exist yet
        // (first boot) or is unreadable.
        let dcfg = crate::desktop_config::DesktopConfig::load();
        // Push every persisted setting (volume, mouse speed/buttons/scroll,
        // keyboard repeat, theme accent) out to the real driver/atomic state —
        // otherwise each one sits at its hardware-init default (e.g. AC97 at
        // max/unmuted) and the tray/Settings' remembered values are purely
        // cosmetic until the user happens to revisit that control.
        dcfg.apply_to_hardware();
        // A manually configured network (Settings → Network) survives reboot.
        if !dcfg.apply_network() {
            sys::debug(b"[compositor] saved static network config was rejected; staying on DHCP");
        }
        palette::set_dark(dcfg.dark_mode);
        let theme = if dcfg.dark_mode { palette::theme() } else { theme };
        WindowManager {
            windows: Vec::new(),
            theme,
            grab: None,
            spawn_n: 0,
            login_pid: 0,
            desk: desktop::Desktop::default(),
            drag_drop: None,
            splash_t0: 0,
            splash_last: 0,
            logout_pending: false,
            clock: String::from("09:30"),
            tray_panel: TrayPanel::None,
            notifications: Vec::new(),
            start_open: false,
            asleep: false,
            launcher_query: String::new(),
            launcher_edit: core::cell::RefCell::new(crate::widget::LineEdit::new().max_bytes(80)),
            launcher_hover: None,
            launcher_scroll: 0,
            shelf_hot: -1,
            wifi_on: true,
            net_ip: [0; 4],
            net_gw: [0; 4],
            net_synced: false,
            battery_present: sys::battery_info().present != 0,
            volume: dcfg.volume,
            muted: dcfg.muted,
            vol_drag: false,
            now_secs: 0,
            clock_w: 70,
            screen_w: 0,
            screen_h: 0,
            next_id: 1,
            wallpaper: Vec::new(),
            wp_w: 0,
            wp_h: 0,
            launcher_blur: Vec::new(),
            blur_w: 0,
            blur_h: 0,
            icons: None,
            cal_offset: 0,
            menu: None,
            externals: Vec::new(),
            focused_external: 0,
            logged_in: false,
            ss_off: None,
            ss_tile: Vec::new(),
            ss_read: Vec::new(),
            last_titlebar_click_ms: -1,
            last_titlebar_click_wid: 0,
            workspace: 0,
            ws_flash: 0,
            switcher: None,
            kmods: 0,
            super_alone: false,
            snap_preview: None,
            full_redraw: false,
            extra_damage: None,
            toasts: Vec::new(),
            notif_seq: 1,
            notif_scroll: 0,
            dnd: dcfg.dnd,
            toast_damage: false,
            cfg_gen: crate::desktop_config::config_gen(),
            clock_24h: dcfg.clock_24h,
            tz_offset_min: dcfg.tz_offset_min,
            wallpaper_path: String::new(),
            wallpaper_dirty: false,
            idle_lock_min: dcfg.idle_lock_min,
            last_input_secs: sys::gettime(),
            capture: None,
            cap_req: None,
            cap_countdown: None,
            cap_timer: 0,
            cap_after: capture::CapAfter::SaveCopy,
            shot: None,
            capturing: false,
            shot_write: None,
            pinned: crate::desktop_config::csv_items(&dcfg.pinned).iter().map(|s| String::from(*s)).collect(),
            recent: crate::desktop_config::csv_items(&dcfg.recent).iter().map(|s| String::from(*s)).collect(),
            launcher_menu_app: None,
            guest_session: false,
            launcher_setting_hover: None,
            hover_wid: 0,
            hover_ms: 0,
            hover_pos: (0, 0),
            hover_probe: (-1, -1),
            last_ptr: (-1, -1),
            restart_requested: false,
            tooltip: None,
            session_end: None,
            locale_seen: crate::i18n::locale(),
        }
    }

    /// Render the dock + tray with REAL 2× supersampling: each is drawn through a
    /// scaled `Pen` into an offscreen tile twice its size (seeded with the
    /// wallpaper so the frosted glass blends correctly), then box-downsampled and
    /// blitted back opaque. Falls back to a direct 1× draw if there's no wallpaper
    /// to seed the tile.
    /// A maximized / snapped window is showing: the shelf sits on a full-width
    /// bar (taskbar look) instead of floating over a strip of wallpaper.
    fn shelf_docked(&self) -> bool {
        let area = Self::work_area(self.screen_w, self.screen_h);
        let bottom = area.y + area.h as i32;
        (0..self.windows.len()).any(|i| {
            let w = &self.windows[i];
            self.is_shown(i) && !w.borderless && w.state == WinState::Maximized && w.rect.y + w.rect.h as i32 >= bottom - 2
        })
    }

    fn draw_shelf(&mut self, canvas: &mut Canvas, w: u32, h: u32) {
        if self.shelf_docked() {
            let band = dock_band();
            let y = h as i32 - band as i32;
            if canvas.clip_intersects(0, y, w, band) {
                canvas.fill_rect_alpha(0, y, w, band, palette::SHELF_GLASS() & 0x00FF_FFFF | 0xF0 << 24);
                canvas.fill_rect(0, y, w, 1, palette::POP_BORDER());
            }
        }
        let mut off = self.ss_off.take().unwrap_or_else(|| Canvas::new(1, 1));
        let mut tile = core::mem::take(&mut self.ss_tile);
        let mut src = core::mem::take(&mut self.ss_read);
        // Borrow the loaded font for the offscreen tile, hand it back afterwards.
        if let Some(f) = canvas.take_ttf() {
            off.set_ttf(f);
        }

        // The shelf is laid out in LOGICAL coordinates (screen ÷ UI scale `u`)
        // and drawn through a Pen at 2u× into the tile, which is then 2×
        // box-downsampled — i.e. supersampled AND scaled by the UI scale.
        let u = ui();
        let (lw, lh) = (w / u, h / u);
        let slots = self.dock_slots();
        let dock = Self::shelf_region(Self::dock_island(slots, lw, lh), lw, lh);
        let tray = Self::shelf_region(self.tray_rect(lw, lh), lw, lh);
        let desks = self.desk_switch_rect(lw, lh).map_or(Rect::new(0, 0, 0, 0), |r| Self::shelf_region(r, lw, lh));
        for (which, lregion) in [(0u8, dock), (1u8, tray), (2u8, desks)] {
            if lregion.w == 0 || lregion.h == 0 {
                continue;
            }
            let region = Rect::new(lregion.x * u as i32, lregion.y * u as i32, lregion.w * u, lregion.h * u);
            // A clipped recompose that can't touch this island (a drag or a
            // streaming commit elsewhere on screen) skips its whole 2×
            // supersample pass — read-back, upscale, redraw, downsample.
            if !canvas.clip_intersects(region.x, region.y, region.w, region.h) {
                continue;
            }
            // Seed the 2× tile with the composed backbuffer under the shelf (so the
            // frosted glass blends over the real wallpaper AND any window behind
            // it). A 2× nearest upscale + matching 2× box downsample reproduces
            // that backdrop exactly; only the shelf UI drawn on top is supersampled.
            canvas.read_region(region.x, region.y, region.w, region.h, &mut src);
            off.resize(region.w * 2, region.h * 2);
            off.fill_upscaled(&src, region.w, 0, 0, 2);
            {
                let mut pen = Pen { c: &mut off, s: 2 * u as i32, ox: lregion.x, oy: lregion.y };
                match which {
                    0 => self.draw_dock(&mut pen, lw, lh),
                    1 => self.draw_tray(&mut pen, lw, lh),
                    _ => self.draw_desk_switch(&mut pen, lw, lh),
                }
            }
            tile.clear();
            tile.resize((region.w * region.h) as usize, 0);
            off.resolve_downsample(2, &mut tile, region.w);
            canvas.blit_opaque(region.x, region.y, region.w, region.h, &tile);
        }

        if let Some(f) = off.take_ttf() {
            canvas.set_ttf(f);
        }
        self.ss_off = Some(off);
        self.ss_tile = tile;
        self.ss_read = src;
    }

    /// Draw the open tray popup with REAL 2× supersampling: seed a tile with the
    /// composed backdrop under it, render the popup at 2× (text + shapes + corners
    /// supersampled), box-downsample, and blit it back opaque. Mirrors `draw_shelf`.
    fn draw_overlay_ss(&mut self, canvas: &mut Canvas, region: Rect, item: TrayPanel, w: u32, h: u32) {
        if region.w == 0 || region.h == 0 || !canvas.clip_intersects(region.x, region.y, region.w, region.h) {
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
        off.begin_overlay(region.x, region.y, 2);
        if item == TrayPanel::Calendar {
            self.draw_panel(&mut off, w, h);
        } else {
            self.draw_tray_popup(&mut off, w, h);
        }
        off.end_overlay();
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

    /// Mark whether a user session is active. Until set true the compositor draws
    /// only the wallpaper (and the full-screen greeter) — no dock/tray/launcher —
    /// so the boot goes background → login, never a flash of the empty desktop.
    pub fn set_logged_in(&mut self, on: bool) {
        self.logged_in = on;
        if on {
            self.refresh_session_kind();
        }
    }

    /// Install the decoded SVG icon glyphs (call once at startup).
    pub fn set_icons(&mut self, set: IconSet) {
        self.icons = Some(set);
    }

    /// Install a desktop wallpaper (screen-sized `0xAARRGGBB` pixels). Drawn
    /// behind everything in `compose`; falls back to a gradient if unset or if
    /// the size doesn't match the screen.
    pub fn set_wallpaper(&mut self, w: u32, h: u32, px: Vec<u32>) {
        self.wp_w = w;
        self.wp_h = h;
        self.wallpaper = px;
    }

    /// Update the wall clock from Unix `secs`. Returns true if the displayed
    /// "Mon DD  HH:MM" string changed (so the compositor repaints).
    pub fn set_time(&mut self, secs: i64) -> bool {
        // `now_secs` is LOCAL time (UTC + the Settings → Date & Time offset):
        // the tray clock, the calendar and notification ages all read it.
        self.now_secs = secs + self.tz_offset_min as i64 * 60;
        let s = fmt_clock(self.now_secs, self.clock_24h);
        if s != self.clock {
            self.clock = s;
            true
        } else {
            false
        }
    }

    pub fn add(&mut self, win: Window) -> u32 {
        self.add_with_id(win, 0)
    }

    /// `add`, reusing `want` as the window id if it is non-zero and free (a
    /// client re-registering after a compositor restart keeps its id).
    pub(super) fn add_with_id(&mut self, mut win: Window, want: u32) -> u32 {
        let free = |id: u32, ws: &[Window]| id != 0 && !ws.iter().any(|w| w.id == id);
        let id = if free(want, &self.windows) {
            want
        } else {
            while !free(self.next_id, &self.windows) {
                self.next_id = self.next_id.wrapping_add(1);
            }
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1);
            id
        };
        win.id = id;
        // New windows open on the desktop the user is looking at.
        win.workspace = self.workspace;
        self.windows.push(win);
        id
    }

    /// Start window ids at `base` (a restarted compositor uses a range distinct
    /// from its predecessor's, so re-adopted windows keep their ids).
    pub fn set_id_base(&mut self, base: u32) {
        self.next_id = base.max(1);
    }

    pub fn launcher_open(&self) -> bool {
        self.start_open
    }

    // Popup sub-rects are written for LTR and mirrored inside the popup `p`
    // for RTL, so the painter and the click handler (which share them) agree.

    /// Wi-Fi toggle rect inside the Network popup.
    fn netpop_toggle(p: Rect) -> Rect {
        mirror_rect(Rect::new(p.x + p.w as i32 - 20 - 46, p.y + 18, 46, 26), p)
    }
    /// "Renew DHCP" button inside the Network popup (lower-left).
    fn netpop_renew(p: Rect) -> Rect {
        let bw = (p.w as i32 - 40 - 10) / 2;
        mirror_rect(Rect::new(p.x + 20, p.y + p.h as i32 - 20 - 34, bw as u32, 34), p)
    }
    /// "Settings" button inside the Network popup (lower-right).
    fn netpop_settings(p: Rect) -> Rect {
        let bw = (p.w as i32 - 40 - 10) / 2;
        mirror_rect(Rect::new(p.x + 20 + bw + 10, p.y + p.h as i32 - 20 - 34, bw as u32, 34), p)
    }

    /// Read eth0's real link state + IP from the kernel and cache it for the tray
    /// Wi-Fi indicator / Network popup. Cheap; called when the popup opens or a
    /// link action is taken.
    pub(super) fn refresh_net(&mut self) {
        let mut ifaces = [crate::sys::NetIface::zeroed(); 8];
        let n = crate::sys::net_ifaces(&mut ifaces);
        if n <= 0 {
            return;
        }
        for ifc in ifaces.iter().take(n as usize) {
            if &ifc.name[..4] == b"eth0" {
                self.wifi_on = ifc.state == 1;
                self.net_ip = ifc.ip;
                self.net_gw = ifc.gateway;
                self.net_synced = true;
                return;
            }
        }
    }

    /// Bring the link up or down (the tray Wi-Fi switch), then re-read state.
    pub(super) fn set_wifi(&mut self, on: bool) {
        let _ = crate::sys::net_ifctl(if on { 1 } else { 0 });
        self.wifi_on = on;
        self.refresh_net();
    }

    /// Renew the DHCP lease (tray "Renew DHCP" button), then re-read state.
    pub(super) fn renew_dhcp(&mut self) {
        let _ = crate::sys::net_ifctl(2);
        self.refresh_net();
    }
    /// Volume slider track inside the Volume popup.
    /// Mute toggle (round speaker button) left of the volume slider.
    fn volpop_mute(p: Rect) -> Rect {
        mirror_rect(Rect::new(p.x + 20, p.y + 58, 32, 32), p)
    }
    fn volpop_slider(p: Rect) -> Rect {
        mirror_rect(Rect::new(p.x + 66, p.y + 71, (p.w as i32 - 66 - 26).max(0) as u32, 6), p)
    }
    /// "Test sound" / "Sound settings" buttons along the bottom.
    fn volpop_test(p: Rect) -> Rect {
        let bw = (p.w as i32 - 40 - 10) / 2;
        mirror_rect(Rect::new(p.x + 20, p.y + p.h as i32 - 20 - 34, bw as u32, 34), p)
    }
    fn volpop_settings(p: Rect) -> Rect {
        let bw = (p.w as i32 - 40 - 10) / 2;
        mirror_rect(Rect::new(p.x + 20 + bw + 10, p.y + p.h as i32 - 20 - 34, bw as u32, 34), p)
    }
    /// "Clear all" button inside the Notifications popup.
    fn notifpop_clear(p: Rect) -> Rect {
        mirror_rect(Rect::new(p.x + p.w as i32 - 16 - 96, p.y + 16, 96, 26), p)
    }

    pub fn overlay_open(&self) -> bool {
        self.start_open || self.tray_panel != TrayPanel::None || self.menu.is_some() || self.switcher.is_some() || self.capture.is_some()
    }

    // ── Context-menu system API ──────────────────────────────────────────────

    /// Open a context menu at `(x, y)` with the given items — the general system
    /// API any caller (desktop, window chrome, a future app) can use. The menu is
    /// sized to its labels and nudged on-screen. `target_win` is the window id the
    /// `Win*` actions apply to.
    pub fn open_menu(&mut self, x: i32, y: i32, items: Vec<MenuItem>, target_win: Option<u32>) {
        let longest = items
            .iter()
            .map(|it| it.label.chars().count() + if it.hint.is_empty() { 0 } else { it.hint.chars().count() + 3 } + if it.submenu { 2 } else { 0 })
            .max()
            .unwrap_or(0) as i32;
        let mw = (longest * 11 + 36).clamp(160, 340);
        // RTL menus open leftwards from the pointer (their right edge at x).
        let rtl = is_rtl();
        let mut menu = ContextMenu { x: if rtl { x - mw } else { x }, y, w: mw, items, target_win, hot: -1 };
        // Keep fully on-screen (flip/clamp against the last composed bounds).
        let (sw, sh) = (self.shell_w() as i32, self.shell_h() as i32);
        if rtl && menu.x < 6 {
            menu.x = x.min(sw - 6 - mw).max(6);
        }
        if menu.x + mw > sw - 6 {
            menu.x = (sw - 6 - mw).max(6);
        }
        let mh = menu.height();
        if menu.y + mh > sh - 6 {
            menu.y = (menu.y - mh).max(6);
        }
        self.menu = Some(menu);
    }

    /// The default desktop right-click menu.
    pub(super) fn open_desktop_menu(&mut self, x: i32, y: i32) {
        let mut items = self.desk_menu_items();
        items.extend(alloc::vec![
                MenuItem::new(tr("menu.new_terminal"), MenuAction::NewTerminal),
                MenuItem::new(tr("app.files"), MenuAction::OpenFiles),
                MenuItem::new(tr("app.taskmanager"), MenuAction::OpenMonitor),
                MenuItem::sep(),
                MenuItem::new(tr("menu.change_wallpaper"), MenuAction::ChangeWallpaper),
                MenuItem::new(tr("menu.display_settings"), MenuAction::DisplaySettings),
                MenuItem::new(tr(if palette::is_dark() { "menu.light_mode" } else { "menu.dark_mode" }), MenuAction::ToggleDark),
                MenuItem::new(tr("menu.take_screenshot"), MenuAction::Screenshot).hint(tr("menu.key_print")),
                MenuItem::new(tr("menu.screenshot_tool"), MenuAction::ScreenshotTool).hint(tr("menu.key_shot_tool")),
                MenuItem::sep(),
                MenuItem::new(tr("app.settings"), MenuAction::OpenSettings),
        ]);
        self.open_menu(x, y, items, None);
    }

    /// The right-click menu for a window's chrome.
    fn open_window_menu(&mut self, x: i32, y: i32, win_id: u32) {
        self.open_menu(
            x,
            y,
            {
                let (top, ws) = self
                    .windows
                    .iter()
                    .find(|w| w.id == win_id)
                    .map_or((false, 0), |w| (w.topmost, w.workspace));
                let mut items = alloc::vec![
                    MenuItem::new(tr("menu.minimize"), MenuAction::WinMinimize),
                    MenuItem::new(tr("menu.maximize"), MenuAction::WinMaximize),
                    MenuItem::new(tr("menu.fullscreen"), MenuAction::WinFullscreen).hint("F11"),
                    MenuItem::new(tr(if top { "menu.always_on_top_on" } else { "menu.always_on_top" }), MenuAction::WinTopmost),
                    MenuItem::sep(),
                ];
                // "Move to Desktop N" for every other workspace.
                for k in 0..N_WORKSPACES {
                    if k != ws {
                        let n = crate::i18n::fmt().digits(&alloc::format!("{}", k + 1));
                        items.push(MenuItem::new(&trf("menu.move_to_desktop", &n), MenuAction::WinToWorkspace(k)));
                    }
                }
                items.push(MenuItem::sep());
                items.push(MenuItem::new(tr("common.close"), MenuAction::WinClose).hint("Alt+F4"));
                items
            },
            Some(win_id),
        );
    }

    /// Index into `DOCK` for an `AppKind`.
    fn app_index(kind: AppKind) -> usize {
        DOCK.iter().position(|a| a.kind == kind).unwrap_or(0)
    }

    /// Open the system ("home") menu anchored above the dock's system button.
    /// System actions only — no app shortcuts (apps live in the launcher):
    /// settings, about, lock, sleep, log out, restart, shut down.
    pub fn open_system_menu(&mut self, w: u32, h: u32) {
        let (w, h) = (w / ui(), h / ui());
        let slots = 2 + self.taskbar_groups().len();
        let r = Self::dock_slot_rect(1, slots, w, h);
        let items = alloc::vec![
            MenuItem::new(tr("menu.system_settings"), MenuAction::OpenSettings),
            MenuItem::new(tr("menu.clipboard_history"), MenuAction::Clipboard),
            MenuItem::new(tr("about.title"), MenuAction::About),
            MenuItem::sep(),
            MenuItem::new(tr("menu.lock_screen"), MenuAction::LockScreen),
            MenuItem::new(tr("power.sleep"), MenuAction::Sleep),
            MenuItem::new(tr(if self.guest_session { "menu.end_guest_session" } else { "power.logout" }), MenuAction::LogOut),
            MenuItem::sep(),
            MenuItem::new(tr("power.restart"), MenuAction::Restart),
            MenuItem::new(tr("power.shutdown"), MenuAction::ShutDown),
        ];
        // Anchor at the system button (its leading edge: open_menu opens RTL
        // menus leftwards); the card flips UP so it rises above the dock.
        self.start_open = false;
        let ax = if is_rtl() { r.x + r.w as i32 } else { r.x };
        self.open_menu(ax, r.y, items, None);
    }

    /// Put the greeter up as the full-screen login overlay (lock / log out):
    /// close any open shell overlay and record the greeter's pid so it gets
    /// the chromeless, topmost treatment (an unrecorded pid opened as an
    /// ordinary window — the lock could simply be clicked past).
    /// Once-a-second Settings housekeeping: the Automatic theme (dark at
    /// night), automatic sleep after the idle timeout, and the Sleep / Lock
    /// now requests made from the Settings window.
    pub fn settings_tick(&mut self, secs: i64) {
        let idle = if self.logged_in { secs - self.last_input_secs } else { 0 };
        let r = settings_panel::shell_tick(secs, idle);
        if r.sleep && !self.asleep {
            self.asleep = true;
            self.full_redraw = true;
        }
        if r.lock && self.logged_in && !self.lock_active() {
            self.show_login_overlay();
            self.full_redraw = true;
        }
    }

    fn show_login_overlay(&mut self) {
        self.start_open = false;
        self.tray_panel = TrayPanel::None;
        self.menu = None;
        let gp = sys::spawn(b"/System/greeter");
        if gp > 0 {
            self.set_login_pid(gp as u64);
        }
    }

    /// True once after Ctrl+Alt+Backspace: the compositor should exit with a
    /// failure status so serviced restarts it (clients are re-adopted).
    pub fn take_restart_request(&mut self) -> bool {
        core::mem::take(&mut self.restart_requested)
    }

    /// True once after Log Out (see `logout_pending`).
    /// The effective shell UI scale (1 or 2), e.g. for sizing the cursor.
    pub fn ui_scale(&self) -> u32 {
        ui()
    }

    pub fn take_logout(&mut self) -> bool {
        core::mem::take(&mut self.logout_pending)
    }

    /// Wake from the Sleep screen-off overlay. Returns true if it consumed input.
    pub fn is_asleep(&self) -> bool {
        self.asleep
    }
    pub fn wake(&mut self) {
        self.asleep = false;
    }

    /// "About This Device" — a small in-process window with system info.
    fn open_about(&mut self, w: u32, h: u32) {
        let t = &self.theme;
        // Real numbers: the framebuffer mode from `fb_info`, physical memory in
        // use (allocated 4 KiB frames) and the kernel heap from `sysinfo`.
        let f = crate::i18n::fmt();
        let num = |n: u64| f.digits(&alloc::format!("{}", n));
        let gfx = match sys::fb_info() {
            Some(i) => alloc::format!(
                "{}  {} × {} · {}",
                tr("about.graphics"),
                num(i.width as u64),
                num(i.height as u64),
                trf("settings.bit_color", &num(i.bpp as u64))
            ),
            None => alloc::format!("{}  {}", tr("about.graphics"), tr("common.unavailable")),
        };
        let mut si = sys::SysInfo::zeroed();
        let (mem, heap, up) = if sys::sysinfo(&mut si) >= 0 {
            let up = si.uptime_ticks / 100;
            let procs = trf("about.n_processes", &f.int(si.process_count as i64));
            (
                alloc::format!("{}  {}", tr("settings.memory_in_use"), f.bytes(si.frames_allocated.saturating_mul(4096))),
                if si.heap_allocated > 0 {
                    alloc::format!("{}  {}  ·  {}", tr("settings.kernel_heap"), f.bytes(si.heap_allocated), procs)
                } else {
                    procs
                },
                alloc::format!("{}  {}", tr("settings.uptime"), shell_ext::fmt_uptime(up)),
            )
        } else {
            (alloc::format!("{}  {}", tr("settings.memory"), tr("common.unavailable")), String::new(), String::new())
        };
        let version = alloc::format!("{} · {} · x86-64", trf("about.version", &f.digits("0.1")), tr("settings.rust_microkernel"));
        let content = Panel::new(Layout::Vertical)
            .add(Label::colored("MikroOS", t.fg, 3))
            .add(Label::colored(&version, t.muted, 2))
            .add(Label::colored(&gfx, t.fg, 2))
            .add(Label::colored(&mem, t.fg, 2))
            .add(Label::colored(&heap, t.muted, 2))
            .add(Label::colored(&up, t.muted, 2));
        let u = ui() as i32;
        let (ww, hh) = (420i32 * u, 290i32 * u);
        let x = ((w as i32 - ww) / 2).max(20);
        let y = ((h as i32 - hh) / 2).max(MENU_H as i32);
        let win = Window::new(x, y, ww as u32, hh as u32, "About This Device", design::color::ACCENT, Icon::Settings, content);
        self.add(win);
    }

    /// "Clipboard History" — a clickable list of recent clips (the clipboard
    /// manager). Clicking a past entry promotes it to the current clipboard.
    pub fn open_clipboard(&mut self, w: u32, h: u32) {
        let content = ClipboardList::new();
        let u = ui() as i32;
        let (ww, hh) = (440i32 * u, 470i32 * u);
        let x = ((w as i32 - ww) / 2).max(20);
        let y = ((h as i32 - hh) / 2).max(MENU_H as i32);
        let win = Window::new(x, y, ww as u32, hh as u32, "Clipboard", design::color::ACCENT, Icon::Folder, content);
        self.add(win);
    }

    /// Run a menu action (the menu is closed by the caller).
    fn menu_dispatch(&mut self, action: MenuAction, target_win: Option<u32>, w: u32, h: u32) {
        match action {
            MenuAction::DeskNewFolder
            | MenuAction::DeskNewFile
            | MenuAction::DeskSort
            | MenuAction::DeskOpenFolder
            | MenuAction::DeskOpen
            | MenuAction::DeskRename
            | MenuAction::DeskTrash
            | MenuAction::DeskReveal
            | MenuAction::DeskEmptyTrash
            | MenuAction::DeskWidget(_)
            | MenuAction::DeskWidgetsMenu
            | MenuAction::DeskRemoveWidget
            | MenuAction::DeskCmd(_) => self.desk_menu_action(action),
            MenuAction::NewTerminal => self.spawn_window_for(Self::app_index(AppKind::Terminal), w, h),
            MenuAction::OpenFiles => self.spawn_window_for(Self::app_index(AppKind::Files), w, h),
            MenuAction::OpenSettings => self.spawn_window_for(Self::app_index(AppKind::Settings), w, h),
            // "About This Device" opens the full System Information app.
            MenuAction::About => self.launch_kind(AppKind::SystemInfo, w, h),
            MenuAction::Clipboard => self.open_clipboard(w, h),
            // Re-show the login greeter over the desktop (lock / log out). It is a
            // full-screen borderless client; on a successful login it exits and the
            // desktop is revealed again.
            MenuAction::LockScreen => self.show_login_overlay(),
            MenuAction::LogOut => self.begin_session_end(session::EndAction::LogOut),
            MenuAction::Sleep => self.asleep = true,
            MenuAction::Restart => self.begin_session_end(session::EndAction::Restart),
            MenuAction::ShutDown => self.begin_session_end(session::EndAction::ShutDown),
            MenuAction::ChangeWallpaper => self.open_settings_at(settings_panel::Tab::Wallpaper, w, h),
            MenuAction::DisplaySettings => self.open_settings_at(settings_panel::Tab::Display, w, h),
            MenuAction::OpenMonitor => self.spawn_window_for(Self::app_index(AppKind::TaskManager), w, h),
            MenuAction::ToggleDark => self.toggle_dark(),
            MenuAction::Screenshot => self.request_screenshot(),
            MenuAction::ScreenshotTool => self.open_capture(capture::CapMode::Area),
            MenuAction::LauncherPin => {
                if let Some(ai) = self.launcher_menu_app.take() {
                    self.toggle_pin(ai);
                }
            }
            MenuAction::WinTopmost | MenuAction::WinFullscreen | MenuAction::WinToWorkspace(_) => {
                if let Some(i) = target_win.and_then(|id| self.windows.iter().position(|win| win.id == id)) {
                    match action {
                        MenuAction::WinTopmost => self.windows[i].topmost = !self.windows[i].topmost,
                        MenuAction::WinFullscreen => self.toggle_fullscreen(i, w, h),
                        MenuAction::WinToWorkspace(k) => self.move_to_workspace(i, k),
                        _ => {}
                    }
                }
            }
            MenuAction::WinMinimize | MenuAction::WinMaximize | MenuAction::WinClose => {
                if let Some(id) = target_win {
                    if let Some(i) = self.windows.iter().position(|win| win.id == id) {
                        match action {
                            MenuAction::WinMinimize => {
                                self.windows[i].anim = Anim::start(anim_frames(ANIM_MIN), Easing::EaseInOutQuad);
                                self.windows[i].anim_kind = AnimKind::Minimize;
                            }
                            MenuAction::WinMaximize => self.toggle_max(i, w, h),
                            MenuAction::WinClose => {
                                self.windows[i].anim = Anim::start(anim_frames(ANIM_CLOSE), Easing::EaseOutCubic);
                                self.windows[i].anim_kind = AnimKind::Close;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    /// Draw the open context menu (glass card + rows), on top of everything.
    fn draw_menu(&self, canvas: &mut Canvas) {
        let menu = match &self.menu {
            Some(m) => m,
            None => return,
        };
        let r = menu.rect();
        canvas.soft_shadow_round(r.x, r.y, r.w, r.h, 12, 4, 18, 0x2A);
        canvas.fill_round_rect_blend(r.x, r.y, r.w, r.h, 12, PANEL_GLASS());
        for (i, it) in menu.items.iter().enumerate() {
            let y = menu.row_y(i);
            if it.separator {
                canvas.fill_rect_alpha(r.x + 10, y + MENU_SEP_H / 2, r.w - 20, 1, 0x18000000);
                continue;
            }
            let enabled = it.action.is_some();
            if enabled && menu.hot == i as i32 {
                canvas.fill_round_rect_blend(r.x + 5, y + 2, r.w - 10, (MENU_ITEM_H - 4) as u32, 7, 0x60000000 | accent());
            }
            let col = if !enabled { SHELF_DIM() } else if menu.hot == i as i32 { 0xFFFFFF } else { SHELF_TEXT() };
            // Label on the leading side; shortcut hint / submenu chevron on the
            // trailing side (mirrored in RTL).
            let ty = y + (MENU_ITEM_H - 16) / 2;
            let lw = canvas.measure_text(&it.label, 2);
            canvas.draw_text(mirror_x(r.x + 16, lw, r.x, r.w as i32), ty, &it.label, col, None, 2);
            let hcol = if menu.hot == i as i32 && enabled { 0xE6E8F0 } else { SHELF_DIM() };
            if !it.hint.is_empty() {
                let hw = canvas.measure_text_px(&it.hint, 13);
                canvas.draw_text_px(mirror_x(r.x + r.w as i32 - 14 - hw, hw, r.x, r.w as i32), ty + 1, &it.hint, hcol, 13);
            }
            if it.submenu {
                let c = Rect::new(mirror_x(r.x + r.w as i32 - 26, 14, r.x, r.w as i32), y, 14, MENU_ITEM_H as u32);
                Self::draw_chevron(canvas, c, is_rtl(), hcol);
            }
        }
    }

    fn set_volume_track(&mut self, s: Rect, mx: i32) {
        // RTL sliders fill from the right.
        let d = if is_rtl() { s.x + s.w as i32 - mx } else { mx - s.x };
        self.volume = (d * 100 / (s.w as i32).max(1)).clamp(0, 100);
        // Dragging the level is an implicit unmute (as on every desktop OS).
        self.muted = false;
        // Applied live (every drag-move), not just on release — the slider
        // should audibly track the drag, not just persist a number to disk.
        sys::set_volume(self.volume as u8);
    }

    /// Toggle output mute (tray speaker button). The level is kept, so
    /// unmuting restores it; persisted immediately.
    pub(super) fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        sys::set_volume(if self.muted { 0 } else { self.volume as u8 });
        self.save_desktop_config();
    }

    /// Persist the current volume level to `/etc/system/desktop.conf`. Called
    /// once a volume-slider drag ends, not per intermediate pixel.
    pub(super) fn save_desktop_config(&self) {
        // Read-modify-write: this only knows about the volume it just
        // dragged, so preserve whatever else is on disk (e.g. the
        // notification-sound toggle set from the Settings app) rather than
        // clobbering it with a struct default.
        let mut cfg = crate::desktop_config::DesktopConfig::load();
        cfg.volume = self.volume;
        cfg.muted = self.muted;
        cfg.save();
    }

    /// Play the UI click-feedback sound. Called at discrete control
    /// activations (dock launches, window buttons, tray toggles, menu
    /// selections) — deliberately NOT on every raw mouse-down, so dragging a
    /// window or clicking-and-holding a scrollbar doesn't chirp.
    pub(super) fn play_click(&self) {
        // Read fresh (human-paced, like `push_notification`) so the Settings
        // → Sound toggle applies immediately. Muted output stays silent.
        let cfg = crate::desktop_config::DesktopConfig::load();
        if cfg.click_sound && !cfg.muted {
            sys::play_sound_asset("click.wav");
        }
    }

    /// Push a real notification into the tray — from `wsproto::NOTIFY` (sent by
    /// any other process) via `pump_ipc`, or called directly by the compositor
    /// binary itself for its own genuine events (e.g. the self-heal respawn in
    /// `compositor/src/main.rs`). Oldest entries are evicted past
    /// `MAX_NOTIFICATIONS` so a spammy/misbehaving sender can't grow this
    /// without bound.
    /// The sender is the identity "System" (shown translated).
    pub fn push_notification(&mut self, title: String, body: String) {
        self.post_notification(String::from("System"), title, body);
    }

    /// Unread notification count (the bell bubble digit).
    pub(super) fn notif_count(&self) -> usize {
        self.notifications.len()
    }

    /// Rect of the topmost visible window (for damage-tracked presents).
    pub fn focused_rect(&self) -> Option<Rect> {
        self.focused_idx().map(|i| self.windows[i].rect)
    }

    /// Whether a drag/resize is currently in progress.
    pub fn is_grabbing(&self) -> bool {
        self.grab.is_some()
    }

    /// True if (mx, my) is over any visible window — the compositor uses this to
    /// decide whether a mouse-move needs a full recompose (for hover feedback) or
    /// just a cheap cursor update.
    pub fn pointer_over_window(&self, mx: i32, my: i32) -> bool {
        (0..self.windows.len()).any(|i| self.is_shown(i) && self.windows[i].rect.contains(mx, my))
    }

    /// Launch the app identified by `kind` (used at startup and by the menu).
    pub fn launch_kind(&mut self, kind: AppKind, w: u32, h: u32) {
        if let Some(i) = DOCK.iter().position(|a| a.kind == kind) {
            self.spawn_window_for(i, w, h);
        }
    }

    fn spawn_window_for(&mut self, app_idx: usize, w: u32, h: u32) {
        self.note_launch(app_idx);
        let app = &DOCK[app_idx];
        // Standalone client processes: launch them; they register their own
        // windows over the window-server protocol (see `pump_ipc`).
        if app.kind == AppKind::Terminal {
            if sys::spawn(b"/Applications/terminal") < 0 {
                sys::debug(b"[compositor] failed to spawn /apps/terminal");
            }
            return;
        }
        if app.kind == AppKind::Calculator {
            if sys::spawn(b"/Applications/calculator") < 0 {
                sys::debug(b"[compositor] failed to spawn /apps/calculator");
            }
            return;
        }
        if app.kind == AppKind::TaskManager {
            if sys::spawn(b"/Applications/taskmanager") < 0 {
                sys::debug(b"[compositor] failed to spawn /apps/taskmanager");
            }
            return;
        }
        if app.kind == AppKind::Files {
            if sys::spawn(b"/Applications/filemanager") < 0 {
                sys::debug(b"[compositor] failed to spawn /apps/filemanager");
            }
            return;
        }
        if app.kind == AppKind::Preview {
            if sys::spawn(b"/Applications/preview") < 0 {
                sys::debug(b"[compositor] failed to spawn /apps/preview");
            }
            return;
        }
        if app.kind == AppKind::Notepad {
            if sys::spawn(b"/Applications/notepad") < 0 {
                sys::debug(b"[compositor] failed to spawn /apps/notepad");
            }
            return;
        }
        if app.kind == AppKind::Paint {
            if sys::spawn(b"/Applications/paint") < 0 {
                sys::debug(b"[compositor] failed to spawn /apps/paint");
            }
            return;
        }
        if app.kind == AppKind::Camera {
            if sys::spawn(b"/Applications/camera") < 0 {
                sys::debug(b"[compositor] failed to spawn /apps/camera");
            }
            return;
        }
        // Standalone app processes (their own crates under apps/gui).
        let path: Option<&[u8]> = match app.kind {
            AppKind::Notes => Some(b"/Applications/notes"),
            AppKind::Calendar => Some(b"/Applications/calendar"),
            AppKind::Reminders => Some(b"/Applications/reminders"),
            AppKind::Photos => Some(b"/Applications/photos"),
            AppKind::DiskUtility => Some(b"/Applications/diskutil"),
            AppKind::SystemInfo => Some(b"/Applications/systeminfo"),
            AppKind::Screenshot => Some(b"/Applications/screenshot"),
            _ => None,
        };
        if let Some(path) = path {
            if sys::spawn(path) < 0 {
                sys::debug(alloc::format!("[compositor] failed to spawn {}", core::str::from_utf8(path).unwrap_or("?")).as_bytes());
            }
            return;
        }
        self.spawn_app_window(app_idx, None, w, h);
    }

    /// Open (a new) Settings window directly on `tab` — e.g. the tray Sound
    /// popup's "Sound settings" button.
    pub(super) fn open_settings_at(&mut self, tab: settings_panel::Tab, w: u32, h: u32) {
        self.spawn_app_window(Self::app_index(AppKind::Settings), Some(tab), w, h);
    }

    /// Create an in-process app window (the non-client half of
    /// `spawn_window_for`); `tab` picks the Settings page to open on.
    fn spawn_app_window(&mut self, app_idx: usize, tab: Option<settings_panel::Tab>, w: u32, h: u32) {
        // Network is a page of Settings, not a second window.
        let (app_idx, tab) = if DOCK[app_idx].kind == AppKind::Network {
            (Self::app_index(AppKind::Settings), Some(settings_panel::Tab::Network))
        } else {
            (app_idx, tab)
        };
        let app = &DOCK[app_idx];
        // Settings is single-instance: re-opening it brings the existing window
        // forward (restoring it if minimized) and switches to the asked page.
        if app.kind == AppKind::Settings {
            let existing = (0..self.windows.len())
                .find(|&i| self.windows[i].title == app.title && !self.is_external(self.windows[i].id));
            if let Some(i) = existing {
                // Bring it to the desktop the user is on.
                self.windows[i].workspace = self.workspace;
                let i = if self.windows[i].state == WinState::Minimized {
                    self.restore_window(i);
                    self.windows.len() - 1
                } else {
                    self.raise(i)
                };
                if let Some(t) = tab {
                    self.windows[i].content.show_page(t.index());
                }
                self.windows[i].mark_dirty();
                return;
            }
        }
        let n = self.spawn_n % 8;
        self.spawn_n += 1;
        let (content, ww, hh): (Box<dyn Widget>, i32, i32) = match app.kind {
            AppKind::Files => (build_files(), 460, 360),
            AppKind::Settings => (SettingsPanel::new_at(tab.unwrap_or(settings_panel::Tab::Appearance)), 740, 560),
            // One network UI: the Network app is Settings opened on its page.
            AppKind::Network => (SettingsPanel::new_at(settings_panel::Tab::Network), 740, 560),
            AppKind::Gallery => (build_gallery(), 540, 600),
            _ => (
                Panel::new(Layout::Vertical)
                    .add(Label::colored(app.name(), self.theme.fg, 2))
                    .add(Label::colored(tr("shell.coming_soon"), self.theme.muted, 2)),
                480,
                320,
            ),
        };
        let _ = n;
        // In-process windows are laid out in logical units (× UI scale on screen).
        let (ww, hh) = (ww * ui() as i32, hh * ui() as i32);
        let r = self.place_new(app.title, ww as u32, hh as u32, w, h, None);
        let win = Window::new(r.x, r.y, r.w, r.h, app.title, app.color, app.icon, content);
        self.add(win);
    }

    /// Poll every window's content for asynchronous updates (e.g. a terminal
    /// streaming a running child's output). Returns the union of the bounds of
    /// the visible windows that changed, so the compositor can recompose and
    /// present just that region.
    pub fn tick(&mut self) -> Option<Rect> {
        let mut dmg: Option<Rect> = self.splash_tick();
        if let Some(r) = self.widgets_tick() {
            dmg = Some(dmg.map_or(r, |d| d.union(r)));
        }
        for win in self.windows.iter_mut() {
            // Always tick (so minimized windows keep draining their child's
            // output and don't overflow the kernel buffer), but only a visible
            // window contributes to the on-screen damage region.
            let changed = win.content.tick();
            if changed {
                win.surface.dirty = true; // content changed → re-render surface
                if win.state != WinState::Minimized && (win.workspace == self.workspace || win.borderless) {
                    dmg = Some(match dmg {
                        Some(r) => r.union(win.rect),
                        None => win.rect,
                    });
                }
            }
        }
        dmg
    }

    /// Advance every in-flight window animation by one frame. Returns the damage
    /// region (union of the animating windows' bounds) so the compositor presents
    /// it, or None when nothing is animating (the loop can then go idle). Windows
    /// finishing a Close are removed; a finishing Minimize becomes Minimized.
    pub fn animate(&mut self) -> Option<Rect> {
        self.tick_tooltip();
        let u = ui() as i32;
        let mut dmg: Option<Rect> = self.animate_toasts().map(|r| Rect::new(r.x * u, r.y * u, r.w * u as u32, r.h * u as u32));
        // The "Desktop N" toast counts down; its last frame repaints it away.
        if self.ws_flash > 0 {
            self.ws_flash -= 1;
            if self.screen_w > 0 {
                let u = ui() as i32;
                let r = Self::ws_toast_rect(self.shell_w(), self.shell_h()).expand(24);
                let r = Rect::new(r.x * u, r.y * u, r.w * u as u32, r.h * u as u32);
                dmg = Some(dmg.map_or(r, |d| d.union(r)));
            }
        }
        let mut i = 0;
        while i < self.windows.len() {
            if self.windows[i].anim_kind == AnimKind::None {
                i += 1;
                continue;
            }
            // Expanded for the scale + any leftover shadow so we never leave a
            // ghost ring behind a shrinking/growing window.
            let wr = self.windows[i].rect.expand(36);
            dmg = Some(match dmg {
                Some(d) => d.union(wr),
                None => wr,
            });

            self.windows[i].anim.step();
            if !self.windows[i].anim.active() {
                let kind = self.windows[i].anim_kind;
                self.windows[i].anim_kind = AnimKind::None;
                match kind {
                    AnimKind::Close => {
                        // Drop the window — its surface + shadow buffers free here.
                        self.windows.remove(i);
                        continue; // don't advance i — next window shifted down
                    }
                    AnimKind::Minimize => {
                        self.windows[i].state = WinState::Minimized;
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        dmg
    }

    /// Route a keyboard byte to the focused window's content. Returns true if it
    /// was consumed (the focused window needs redrawing).
    pub fn feed_key(&mut self, b: u8) -> bool {
        // The launcher search box captures the keyboard while open.
        if self.start_open {
            return self.launcher_key(b);
        }
        if let Some(i) = self.focused_idx() {
            let wid = self.windows[i].id;
            // External (client-process) window: forward the keystroke over IPC.
            if let Some(pid) = self.external_pid(wid) {
                if !self.has_modal_child(wid) {
                    let _ = sys::msgsend(pid, wsproto::key(wid, &[b]).as_slice());
                }
                return false; // the client repaints by COMMITting its surface
            }
            if self.windows[i].content.on_key(b) {
                self.windows[i].mark_dirty();
                true
            } else {
                false
            }
        } else {
            false
        }
    }

    /// The pointer shape for the current hover context — resize arrows on window
    /// edges, a hand over controls/shelf, an I-beam over text fields, a
    /// client's requested shape (wsproto CURSOR) over its content, else arrow.
    pub fn cursor_kind(&self, mx: i32, my: i32) -> CursorKind {
        if let Some(k) = self.capture_cursor(mx, my) {
            return k;
        }
        let u = ui() as i32;
        let (lx, ly) = (mx / u, my / u);
        // The open launcher covers everything: hand over a tile, I-beam over
        // the search box, arrow elsewhere (never the windows' resize edges).
        if self.start_open {
            if self.launcher_hover.is_some() || self.launcher_setting_hover.is_some() {
                return CursorKind::Pointer;
            }
            if Self::search_box_rect(self.shell_w()).contains(lx, ly) {
                return CursorKind::Text;
            }
            return CursorKind::Default;
        }
        if let Some(m) = &self.menu {
            if m.rect().contains(lx, ly) {
                return CursorKind::Pointer;
            }
        }
        if self.session_end.as_ref().map_or(false, |se| se.prompt_hit(self, lx, ly)) {
            return CursorKind::Pointer;
        }
        for i in self.paint_order().into_iter().rev() {
            let win = &self.windows[i];
            if !win.rect.contains(mx, my) {
                continue;
            }
            let e = win.resize_edges(mx, my);
            if (e.b && e.r) || (e.t && e.l) {
                return CursorKind::ResizeNWSE;
            }
            if (e.b && e.l) || (e.t && e.r) {
                return CursorKind::ResizeNESW;
            }
            if e.l || e.r {
                return CursorKind::ResizeEW;
            }
            if e.b || e.t {
                return CursorKind::ResizeNS;
            }
            for k in 0..3 {
                if win.ctrl_hit(k, mx, my) {
                    return CursorKind::Pointer;
                }
            }
            if let Some(ext) = self.externals.iter().find(|x| x.id == win.id) {
                // A window blocked by a modal child shows the plain arrow.
                let in_content = win.borderless || my >= win.rect.y + title_h() as i32;
                if in_content && !self.has_modal_child(win.id) {
                    return session::cursor_from_wire(ext.cursor);
                }
                return CursorKind::Default;
            }
            let k = win.content.cursor_hint(mx, my);
            if k != CursorKind::Default {
                return k;
            }
            return CursorKind::Default;
        }
        // Desktop text fields (rename box, widget editors): an I-beam.
        if self.logged_in && self.desk_text_at(mx, my) {
            return CursorKind::Text;
        }
        if self.screen_h > 0 && (my as u32) >= self.screen_h.saturating_sub(dock_band()) {
            return CursorKind::Pointer;
        }
        CursorKind::Default
    }
}

// ── App content builders (widget toolkit showcase) ───────────────────────────

/// Position a widget within an `Absolute` panel (bounds are panel-relative).

// ── extracted submodules ──────────────────────────────────────────────────────
mod menu;
mod external;
mod input;
mod layout;
mod render;
mod window;
mod icons;
mod pen;
mod appbuilders;
mod clock;
mod settings_panel;
mod trayicons;
mod keys;
pub mod palette;
mod shell_ext;
mod session;
mod splash;
mod desktop;
mod widgets;
mod dnd;
mod capture;
pub mod capture_geom;

pub use menu::{ContextMenu, MenuAction, MenuItem};
use menu::{MENU_ITEM_H, MENU_SEP_H};
pub use window::Window;
use window::*;
pub use icons::IconSet; // public API (the compositor constructs the icon set)
use icons::glyph_or;
use pen::*;
use appbuilders::*;
use clock::*;
use settings_panel::SettingsPanel;
use trayicons::*;
use palette::*;
