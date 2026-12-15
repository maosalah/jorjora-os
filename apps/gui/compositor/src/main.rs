//! MikroOS compositor — owns the framebuffer and runs the window manager +
//! desktop shell. Composes everything into a `Canvas` backbuffer and presents it
//! in one syscall (double-buffered, flicker-free), drawing its own mouse cursor
//! and routing input to a z-ordered window stack of widget trees.
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

/// Compositor heap — holds the backbuffer, wallpaper, partial-present scratch,
/// glyph cache, and in-process app window surfaces (external windows use SHM).
// 16 MiB: the wallpaper + font now load onto the heap at runtime (a transient
// ~2.36 MiB read buffer during BMP decode) rather than living in the binary's
// rodata, so the compositor needs a little more headroom than the old 13 MiB.
// 48 MiB. Post-login the compositor's working set (3 MiB backbuffer + decoded
// wallpaper + a cached offscreen Surface per window + shadow textures + the 2×
// supersample scratch for chrome + transient per-frame churn) is well above the
// old 24 MiB ceiling once real apps are open and a terminal is streaming command
// output — which is when it OOM'd (exit 102). The greeter already uses 40 MiB for
// comparable full-screen 2× work. The heap is demand-zero backed, so untouched
// pages cost nothing; this is a ceiling, not a reservation.
pub const GUI_HEAP_SIZE: usize = 48 * 1024 * 1024;

use mikro_gui::sys;
#[path = "../../src/rt.rs"]
mod rt;
use mikro_gui::canvas;
use mikro_gui::design;
use mikro_gui::icon;
use mikro_gui::ttf;
use mikro_gui::terminal_view;
use mikro_gui::widget;
use mikro_gui::image;
use mikro_gui::wm;
use mikro_gui::wsproto;

use alloc::boxed::Box;
use canvas::Canvas;
use icon::Icon;
use widget::{Button, ImageView, Label, Layout, Panel, Theme, Widget};
use wm::{AppKind, IconSet, Window, WindowManager};

// Desktop wallpaper, pre-scaled to the screen resolution (1024×768) and stored as
// an uncompressed 24-bit BMP. JPEG decoding (Huffman + DCT + upsampling per block)
// cost ~3s of boot under TCG; BMP "decode" is a flat per-pixel copy, so the desktop
// appears almost immediately. The ~2.2 MB size delta is worth it. To regenerate:
//   sips -s format bmp wallpaper_bg.jpg --out wallpaper_bg.bmp
// Assets now live in the VFS at /etc/system/assets (installed by the kernel from
// gui/assets), loaded at runtime instead of baked into the binary. NUL-terminated
// for the `open` syscall.
const A_WALLPAPER: &[u8] = b"/etc/system/assets/wallpaper.bmp\0";
const A_FONT: &[u8] = b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0";
const A_IC_FOLDER: &[u8] = b"/etc/system/assets/icons/folder.svg\0";
const A_IC_TERMINAL: &[u8] = b"/etc/system/assets/icons/terminal.svg\0";
const A_IC_SETTINGS: &[u8] = b"/etc/system/assets/icons/settings.svg\0";
const A_IC_WIFI: &[u8] = b"/etc/system/assets/icons/wifi.svg\0";
const A_IC_VOLUME: &[u8] = b"/etc/system/assets/icons/volume.svg\0";
const A_IC_NOTIFICATION: &[u8] = b"/etc/system/assets/icons/notification.svg\0";
const A_IC_BATTERY: &[u8] = b"/etc/system/assets/icons/battery.svg\0";
const A_IC_DOCUMENT: &[u8] = b"/etc/system/assets/icons/document.svg\0";
const A_IC_HOME: &[u8] = b"/etc/system/assets/icons/home.svg\0";
const A_IC_TRASH: &[u8] = b"/etc/system/assets/icons/trash.svg\0";
const A_IC_EDIT: &[u8] = b"/etc/system/assets/icons/edit.svg\0";
const A_IC_PICTURE: &[u8] = b"/etc/system/assets/icons/picture.svg\0";
const A_IC_GLOBE: &[u8] = b"/etc/system/assets/icons/globe.svg\0";
const A_IC_COLUMNS: &[u8] = b"/etc/system/assets/icons/view-columns.svg\0";
const A_IC_GRID: &[u8] = b"/etc/system/assets/icons/view-grid.svg\0";
const A_CUR_ARROW: &[u8] = b"/etc/system/assets/cursors/arrow.svg\0";
const A_CUR_POINTER: &[u8] = b"/etc/system/assets/cursors/pointer.svg\0";
const A_CUR_TEXT: &[u8] = b"/etc/system/assets/cursors/text.svg\0";
const A_CUR_NS: &[u8] = b"/etc/system/assets/cursors/resize-ns.svg\0";
const A_CUR_EW: &[u8] = b"/etc/system/assets/cursors/resize-ew.svg\0";
const A_CUR_NWSE: &[u8] = b"/etc/system/assets/cursors/resize-nwse.svg\0";
const A_CUR_NESW: &[u8] = b"/etc/system/assets/cursors/resize-nesw.svg\0";

// Embedded test images — decoded by the real decoders to dogfood rendering.
static TEST_BMP: &[u8] = include_bytes!("../../assets/test.bmp");
static TEST_PNG: &[u8] = include_bytes!("../../assets/test.png");
static TEST_ICO: &[u8] = include_bytes!("../../assets/test.ico");
static TEST_JPG: &[u8] = include_bytes!("../../assets/test.jpg");
static TEST_SVG: &[u8] = include_bytes!("../../assets/test.svg");

fn files_window(theme: &Theme) -> Window {
    let content = Panel::new(Layout::Vertical)
        .add(Label::colored(mikro_gui::i18n::tr("app.files"), theme.fg, 2))
        .add(Label::colored("bin  home  etc  apps", theme.muted, 2))
        .add(Button::new(mikro_gui::i18n::tr("common.open")));
    Window::new(60, 70, 440, 300, "Files", design::color::ACCENT, Icon::Folder, content)
}

/// Rasterize the UI icon SVGs once, into a 72px sheet each (re-scaled per use).
/// A glyph that fails to decode falls back to a 1×1 transparent image, so the
/// window manager just draws its built-in vector for that slot.
fn dec_svg(path: &[u8], px: u32) -> image::Image {
    sys::read_file_all(path)
        .and_then(|b| image::svg::decode_size(&b, px).ok())
        .unwrap_or_else(|| image::Image::new(1, 1))
}

fn load_icons() -> IconSet {
    // 56px is ample for the largest on-screen use (the ~40px dock tiles), and a
    // smaller raster than the old 72px noticeably cuts SVG rasterization time.
    IconSet {
        folder: dec_svg(A_IC_FOLDER, 56),
        terminal: dec_svg(A_IC_TERMINAL, 56),
        settings: dec_svg(A_IC_SETTINGS, 56),
        wifi: dec_svg(A_IC_WIFI, 56),
        volume: dec_svg(A_IC_VOLUME, 56),
        bell: dec_svg(A_IC_NOTIFICATION, 56),
        battery: dec_svg(A_IC_BATTERY, 56),
        document: dec_svg(A_IC_DOCUMENT, 56),
        paint: dec_svg(A_IC_EDIT, 56),
        picture: dec_svg(A_IC_PICTURE, 56),
        globe: dec_svg(A_IC_GLOBE, 56),
        activity: dec_svg(A_IC_COLUMNS, 56),
        grid: dec_svg(A_IC_GRID, 56),
        home: dec_svg(A_IC_HOME, 56),
        trash: dec_svg(A_IC_TRASH, 56),
    }
}

/// SVG cursor sprites + per-kind hotspot, rasterized once at startup (and
/// again when the shell UI scale changes, so cursors grow at 200 %).
struct CursorSet {
    scale: u32,
    arrow: image::Image,
    pointer: image::Image,
    text: image::Image,
    ns: image::Image,
    ew: image::Image,
    nwse: image::Image,
    nesw: image::Image,
    cross: image::Image,
}

/// Rasterize a 24-unit cursor SVG at `scale` and give it a soft drop shadow
/// (offset down-right, so the hotspot — top-left origin — doesn't move).
fn cursor_sprite(path: &[u8], scale: u32) -> image::Image {
    let src = dec_svg(path, 24 * scale);
    if src.w <= 1 {
        return src;
    }
    let (ox, oy, pad) = (scale as i32, 2 * scale as i32, 3 * scale);
    let (w, h) = (src.w + pad, src.h + pad);
    // Shadow alpha: the sprite's alpha shifted by (ox, oy), box-blurred.
    let r = scale as i32;
    let mut sh = alloc::vec![0u32; (w * h) as usize];
    for y in 0..h as i32 {
        for x in 0..w as i32 {
            let (mut sum, mut n) = (0u32, 0u32);
            for dy in -r..=r {
                for dx in -r..=r {
                    let (sx, sy) = (x - ox + dx, y - oy + dy);
                    n += 1;
                    if sx >= 0 && sy >= 0 && (sx as u32) < src.w && (sy as u32) < src.h {
                        sum += src.px[(sy as u32 * src.w + sx as u32) as usize] >> 24;
                    }
                }
            }
            sh[(y as u32 * w + x as u32) as usize] = sum / n * 90 / 255;
        }
    }
    let mut out = image::Image::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let sa = sh[(y * w + x) as usize];
            let p = if x < src.w && y < src.h { src.px[(y * src.w + x) as usize] } else { 0 };
            let a = p >> 24;
            // Source-over: sprite (a) over black shadow (sa).
            let oa = a + sa * (255 - a) / 255;
            let px = if oa == 0 {
                0
            } else {
                let ch = |sft: u32| ((p >> sft) & 255) * a / oa;
                (oa << 24) | (ch(16) << 16) | (ch(8) << 8) | ch(0)
            };
            out.px[(y * w + x) as usize] = px;
        }
    }
    out
}

fn load_cursors(scale: u32) -> CursorSet {
    let scale = scale.clamp(1, 2);
    CursorSet {
        scale,
        arrow: cursor_sprite(A_CUR_ARROW, scale),
        pointer: cursor_sprite(A_CUR_POINTER, scale),
        text: cursor_sprite(A_CUR_TEXT, scale),
        ns: cursor_sprite(A_CUR_NS, scale),
        ew: cursor_sprite(A_CUR_EW, scale),
        nwse: cursor_sprite(A_CUR_NWSE, scale),
        nesw: cursor_sprite(A_CUR_NESW, scale),
        cross: crosshair_sprite(scale),
    }
}

/// A 24-unit crosshair (white bars with a dark outline, open centre) — drawn
/// procedurally; the hotspot is its centre (12, 12).
fn crosshair_sprite(scale: u32) -> image::Image {
    let s = 24 * scale;
    let mut img = image::Image::new(s, s);
    let c = (12 * scale) as i32;
    let (half_w, gap) = (scale as i32, 3 * scale as i32);
    let outline = 0xE0101218u32;
    let ink = 0xFFFFFFFFu32;
    // Outline pass (1 px wider all round), then the white bars.
    for pass in 0..2 {
        let grow = if pass == 0 { scale as i32 } else { 0 };
        let col = if pass == 0 { outline } else { ink };
        for y in 0..s as i32 {
            for x in 0..s as i32 {
                let (dx, dy) = (x - c, y - c);
                let horiz = dy.abs() <= half_w - 1 + grow && dx.abs() >= gap - grow && dx.abs() <= c - 1 + grow - scale as i32;
                let vert = dx.abs() <= half_w - 1 + grow && dy.abs() >= gap - grow && dy.abs() <= c - 1 + grow - scale as i32;
                let dot = dx.abs() <= grow && dy.abs() <= grow && pass == 0 || (dx == 0 && dy == 0);
                if horiz || vert || dot {
                    img.px[(y as u32 * s + x as u32) as usize] = col;
                }
            }
        }
    }
    img
}

/// Just the arrow cursor (the only sprite the login screen needs), so the boot
/// doesn't pay to rasterize the resize/text/pointer cursors before login. The
/// rest are placeholders, replaced by `load_cursors(scale)` once a session exists.
fn load_cursors_minimal() -> CursorSet {
    let ph = || image::Image::new(1, 1);
    CursorSet { scale: 0, arrow: cursor_sprite(A_CUR_ARROW, 1), pointer: ph(), text: ph(), ns: ph(), ew: ph(), nwse: ph(), nesw: ph(), cross: ph() }
}

/// Load the desktop-only assets (dock/tray SVG icons + the wallpaper). Deferred
/// until a session exists so the pre-login boot pays for none of it.
fn load_desktop_assets(wmgr: &mut WindowManager) {
    wmgr.set_icons(load_icons());
    // Settings → Wallpaper's choice (`DesktopConfig::wallpaper_path`), any
    // decodable format, scaled to the screen; falls back to the built-in
    // A_WALLPAPER, then to the gradient. Re-run by `poll_config` whenever
    // Settings saves a different wallpaper.
    let _ = A_WALLPAPER;
    wmgr.load_wallpaper();
}

impl CursorSet {
    /// Sprite + hotspot (hx, hy) for a cursor kind.
    fn get(&self, kind: widget::CursorKind) -> (&image::Image, i32, i32) {
        use widget::CursorKind::*;
        let s = self.scale.max(1) as i32;
        let (img, hx, hy) = match kind {
            Default => (&self.arrow, 3, 2),
            Pointer => (&self.pointer, 10, 2),
            Text => (&self.text, 12, 12),
            ResizeNS => (&self.ns, 12, 12),
            ResizeEW => (&self.ew, 12, 12),
            ResizeNWSE => (&self.nwse, 12, 12),
            ResizeNESW => (&self.nesw, 12, 12),
            Crosshair => (&self.cross, 12, 12),
        };
        (img, hx * s, hy * s)
    }
}

/// Decode `bytes` and return a scaled ImageView, or a red error label on failure.
fn img_or_err(bytes: &[u8], scale: u32) -> Box<dyn Widget> {
    match image::decode(bytes) {
        Ok(img) => ImageView::scaled(img, scale),
        Err(_) => Label::colored("ERR", 0xC83030, 2),
    }
}

fn image_window(theme: &Theme) -> Window {
    // The decoder samples read in a fixed order (matches the label above).
    let mut row = Panel::new(Layout::Horizontal).ltr();
    row.pad = 4;
    row.gap = 16;
    let row = row
        .add(img_or_err(TEST_BMP, 4)) // 16×16 → 64
        .add(img_or_err(TEST_PNG, 4))
        .add(img_or_err(TEST_ICO, 4))
        .add(img_or_err(TEST_JPG, 2)) // 32×32 → 64
        .add(img_or_err(TEST_SVG, 1)); // 64×64
    let content = Panel::new(Layout::Vertical)
        .add(Label::colored("BMP   PNG   ICO   JPG   SVG", theme.fg, 2))
        .add(row);
    Window::new(380, 210, 600, 340, "Image viewer", 0x3FCB8E, Icon::Image, content)
}

/// A real terminal window — the first built-in app.
fn terminal_window() -> Window {
    let content = terminal_view::Terminal::new();
    // Sized to fit a full 80×25 TUI (e.g. `edit`) at a comfortable cell size.
    Window::new(240, 140, 740, 470, "Terminal", 0x3FCB8E, Icon::Terminal, content).full_bleed()
}

/// Shortest interval between two presents (~60 Hz cap). The loop wakes on a
/// 10 ms tick, so the effective cadence is 50–100 Hz bounded by this.
const FRAME_MS: i64 = 16;

/// Milliseconds since boot (vDSO, no syscall), falling back to the RTC.
fn now_ms() -> i64 {
    let t = sys::vdso_uptime_ms();
    if t >= 0 {
        t
    } else {
        sys::gettime() * 1000
    }
}

/// Repaint work deferred by the frame cap: merged into the next frame instead
/// of being presented now (a burst of commits faster than the cap collapses
/// into one present — frames are dropped, never queued).
#[derive(Default)]
struct Carry {
    any: bool,
    structural: bool,
    ipc_rect: Option<widget::Rect>,
    tick_rect: Option<widget::Rect>,
    clock: bool,
    reaped: bool,
    full: bool,
    io_done: bool,
    layout: bool,
    kbd: bool,
    overlay: bool,
    pressed: bool,
    released: bool,
    prev_ptr: Option<(i32, i32)>,
    before: Option<Option<widget::Rect>>,
}

fn union_opt(a: Option<widget::Rect>, b: Option<widget::Rect>) -> Option<widget::Rect> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.union(y)),
        (x, y) => x.or(y),
    }
}

/// Button level sequence for one poll: normally just the current level, but a
/// press+release (or release+press) that both happened between two polls —
/// latched by the kernel as edges — is replayed as two steps so the click
/// isn't lost.
fn button_steps(prev: bool, now: bool, pressed_edge: bool, released_edge: bool) -> ([bool; 2], usize) {
    if !prev && !now && pressed_edge {
        ([true, false], 2)
    } else if prev && now && released_edge {
        ([false, true], 2)
    } else {
        ([now, now], 1)
    }
}

/// Map the framebuffer into the canvas for direct (memcpy) presents.
fn map_screen(canvas: &mut Canvas, w: u32, h: u32) {
    if let Some(m) = sys::fb_map() {
        if m.width == w && m.height == h {
            canvas.set_mapped_fb_screen(m.ptr as *mut u32, (m.pitch / 4) as usize);
            sys::debug(b"[compositor] framebuffer mapped (direct present)");
        }
    }
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    sys::debug(b"[compositor] starting");
    // R3-P3: publish the compositor as the "display" service so clients can resolve
    // the display server by name (and obtain an endpoint handle to it) instead of
    // relying on the hardcoded DISPLAY_SERVER role identity.
    if sys::svc_register("display") == 0 {
        sys::debug(b"[compositor] registered service \"display\" in the kernel registry");
    }
    // Restore the display mode chosen in Settings → Display (if any) before
    // anything is sized from the framebuffer geometry.
    {
        let dc = mikro_gui::desktop_config::DesktopConfig::load();
        // Only restore a mode the display actually offers and that a
        // full-screen client surface (the login greeter) can be created at
        // (16 MiB SHM segment cap). Anything else would leave the machine at a
        // login screen that can't start — fall back to the boot mode.
        let w = dc.display_w as u32;
        let h = dc.display_h as u32;
        let offered = sys::display_modes().iter().any(|m| m.width == w && m.height == h);
        let fits = (w as u64) * (h as u64) * 4 <= 16 * 1024 * 1024;
        if w != 0 && h != 0 && !(offered && fits) {
            sys::debug(alloc::format!("[compositor] ignoring saved display mode {}x{} (unsupported)", w, h).as_bytes());
        }
        if w != 0 && h != 0 && offered && fits {
            if let Some(cur) = sys::fb_info() {
                if (cur.width, cur.height) != (dc.display_w as u32, dc.display_h as u32) {
                    let ok = sys::set_display_mode(dc.display_w as u32, dc.display_h as u32);
                    sys::debug(alloc::format!("[compositor] restore display mode {}x{}: {}", dc.display_w, dc.display_h, if ok { "ok" } else { "refused" }).as_bytes());
                }
            }
        }
    }
    let info = match sys::fb_info() {
        Some(i) => i,
        None => {
            sys::debug(b"[compositor] no framebuffer - exiting");
            return 1;
        }
    };
    let (mut w, mut h) = (info.width, info.height);
    let mut canvas = Canvas::new(w, h);
    // Map the framebuffer directly into our address space so every present is a
    // userspace memcpy instead of a copying syscall (the kernel's fb_present
    // allocates + copies a multi-MB buffer each frame). Falls back to fb_present
    // if the kernel can't map it.
    map_screen(&mut canvas, w, h);
    // Load the Noto Sans vector font from /etc/system/assets/fonts so all UI text
    // renders from anti-aliased TrueType outlines. Falls back to the built-in
    // EPX+AA bitmap font if the file is missing or unparseable.
    match sys::read_file_all(A_FONT).and_then(|b| ttf::Ttf::load(&b)) {
        Some(f) => {
            canvas.set_ttf(f);
            sys::debug(b"[compositor] loaded NotoSans-Regular.ttf");
        }
        None => sys::debug(b"[compositor] font load failed; using built-in font"),
    }
    let theme = Theme::light();

    let mut wmgr = WindowManager::new(theme);
    // Window ids from a range distinct from any previous compositor's (pid-
    // based), so clients re-adopted after a restart keep their window ids.
    wmgr.set_id_base(((sys::getpid() as u32) & 0xFFFF) << 12 | 1);
    // Desktop assets (dock/tray icons, the full cursor set, the wallpaper) are
    // DEFERRED until a session exists: the login greeter paints its own
    // background and needs only the arrow pointer, so rasterizing 14 SVGs + the
    // 2.36 MB wallpaper up front merely delayed the login screen. Load the arrow
    // alone now; the rest loads at login, just before the desktop starts.
    let mut cursors = load_cursors_minimal();

    // Restart recovery (B-4): if we are a compositor restarted by serviced,
    // GUI clients of the previous instance are still alive. Ask them to
    // re-register their windows here (RECONNECT; their client library does
    // it transparently) and adopt a surviving greeter instead of spawning a
    // second one.
    let survivors = wmgr.broadcast_reconnect();
    let old_greeter = {
        let p = sys::find_pid_by_name(b"/System/greeter");
        if p != 0 { p } else { sys::find_pid_by_name(b"/system/greeter") }
    };
    if survivors > 0 || old_greeter != 0 {
        sys::debug(alloc::format!("[compositor] restart recovery: asked {} app process(es) to reconnect; greeter pid={}", survivors, old_greeter).as_bytes());
    }

    // Authentication gate: the desktop is only launched once a user is logged in.
    // On a fresh boot there is no session, so we show the login greeter first and
    // defer the desktop until `session_info()` reports an authenticated session
    // (set by the greeter's `login` syscall, after which the greeter exits).
    let _ = AppKind::Gallery;
    let mut desktop_started = false;
    let mut last_respawn_secs: i64 = 0; // cooldown for terminal self-heal respawn
    // Pid of the terminal we last launched: while it is still alive (e.g. it
    // hasn't registered its window yet when the greeter's window goes away)
    // the desktop isn't really empty, so self-heal must not spawn a second one.
    let mut term_pid: u64 = 0;
    // Restart recovery: give surviving clients a moment to re-register before
    // deciding the desktop is empty and launching a fresh terminal.
    let mut adopt_deadline: i64 = 0;
    if sys::session_info().has_session == 1 {
        load_desktop_assets(&mut wmgr);
        cursors = load_cursors(wmgr.ui_scale());
        wmgr.set_logged_in(true);
        wmgr.start_desktop_agent();
        if old_greeter != 0 {
            // A lock screen survived the restart: keep it as the overlay.
            wmgr.set_login_pid(old_greeter);
        }
        if survivors > 0 {
            adopt_deadline = sys::gettime() + 3;
        } else {
            let tp = sys::spawn(b"/Applications/terminal");
            term_pid = tp.max(0) as u64;
            if tp < 0 {
                sys::debug(b"[compositor] failed to spawn /apps/terminal");
            }
        }
        desktop_started = true;
    } else if old_greeter != 0 {
        wmgr.set_login_pid(old_greeter);
        sys::debug(b"[compositor] adopted the running login greeter");
    } else {
        // No session yet: show the login greeter. The desktop launches from the
        // main loop once `session_info()` reports the authenticated session.
        let gp = sys::spawn(b"/System/greeter");
        if gp < 0 {
            sys::debug(b"[compositor] failed to spawn /System/greeter");
        } else {
            wmgr.set_login_pid(gp as u64);
            sys::debug(b"[compositor] launched login greeter");
        }
    }

    let _ = image_window; // (kept for the decoder demo; launch via code if wanted)
    let _ = terminal_window; // (former in-process terminal; superseded by the client)
    let _ = files_window; // (superseded by the widget-based Files app builder)

    // Render pipeline: framebuffer ← double buffer ← compositor ← window manager.
    // A full recompose + present only happens when the layout changes (or the
    // pointer is over a window, for hover feedback). Plain mouse movement over the
    // desktop updates just the software cursor via tiny dirty-rect presents.
    let st0 = sys::input_poll();
    let mut prev_left = st0.left();
    let mut prev_right = st0.right();
    let mut prev_middle = st0.buttons & 4 != 0;
    let mut last_mx = st0.mouse_x;
    let mut last_my = st0.mouse_y;
    let mut last_secs: i64 = -1; // RTC second the clock string was last built for
    let mut prev_left_for_idle = prev_left;
    let mut mode_gen = sys::display_mode_gen();
    let mut last_present: i64 = 0;
    let mut carry = Carry::default();

    // Install the real (SVG) arrow sprite before the first present so the boot
    // never shows the built-in fallback cursor.
    let (c0, c0x, c0y) = cursors.get(wmgr.cursor_kind(last_mx, last_my));
    canvas.set_cursor(&c0.px, c0.w, c0.h, c0x, c0y);
    wmgr.set_time(sys::gettime());
    wmgr.compose(&mut canvas);
    canvas.stamp_cursor(last_mx, last_my);
    canvas.present();
    sys::debug(b"[compositor] background composed (pre-login)");

    loop {
        // Display mode switched (Settings → Display calls sys::set_display_mode
        // in this process; an external switch shows up as new fb_info
        // geometry): rebuild the backbuffer at the new size, re-map the
        // framebuffer and re-lay-out the desktop.
        let g = sys::display_mode_gen();
        let mut mode_changed = g != mode_gen;
        mode_gen = g;
        if !mode_changed && last_secs != sys::vdso_unix_secs() {
            // (≈ once a second) catch a mode set by another display server instance
            if let Some(i) = sys::fb_info() {
                mode_changed = (i.width, i.height) != (w, h);
            }
        }
        if mode_changed {
            if let Some(i) = sys::fb_info() {
                if (i.width, i.height) != (w, h) {
                    let font = canvas.take_ttf();
                    canvas = Canvas::new(i.width, i.height);
                    if let Some(f) = font {
                        canvas.set_ttf(f);
                    }
                    w = i.width;
                    h = i.height;
                    map_screen(&mut canvas, w, h);
                    wmgr.on_display_changed(w, h);
                    let mut dc = mikro_gui::desktop_config::DesktopConfig::load();
                    if (dc.display_w as u32, dc.display_h as u32) != (w, h) {
                        dc.display_w = w as u16;
                        dc.display_h = h as u16;
                        dc.save();
                    }
                    last_mx = last_mx.min(w as i32 - 1);
                    last_my = last_my.min(h as i32 - 1);
                    let (ci, cx, cy) = cursors.get(wmgr.cursor_kind(last_mx, last_my));
                    canvas.set_cursor(&ci.px, ci.w, ci.h, cx, cy);
                    wmgr.compose(&mut canvas);
                    canvas.stamp_cursor(last_mx, last_my);
                    canvas.present();
                    last_present = now_ms();
                    carry = Carry::default();
                }
            }
        }

        // A capture is due (Print Screen, the capture toolbar, a timer):
        // the WM composes a clean frame (no cursor, toasts or capture UI) or
        // renders the chosen window alone, takes the pixels and starts the
        // background PNG pipeline; then repaint the real frame.
        if wmgr.take_screenshot_request() {
            canvas.invalidate_cursor();
            wmgr.run_capture(&mut canvas);
            wmgr.compose(&mut canvas);
            canvas.stamp_cursor(last_mx, last_my);
            canvas.present();
        }
        // A screenshot being written goes out one chunk per frame (the UI
        // stays live); its completion toast needs a repaint.
        let io_done = wmgr.pump_background_io();
        // Settings saved something the shell mirrors (wallpaper, clock format,
        // dark mode, DND, idle lock, pins) → re-apply; queues a full redraw.
        wmgr.poll_config();

        // Once the greeter authenticates (session appears), launch the desktop and
        // stop polling. The greeter exits itself, freeing its window.
        if wmgr.take_logout() {
            desktop_started = false; // start a fresh desktop at the next login
            wmgr.end_desktop_session();
        }
        if !desktop_started && sys::session_info().has_session == 1 {
            sys::debug(b"[compositor] session established; loading desktop assets");
            load_desktop_assets(&mut wmgr);
            cursors = load_cursors(wmgr.ui_scale());
            wmgr.set_logged_in(true);
            wmgr.start_desktop_agent();
            let tp = sys::spawn(b"/Applications/terminal");
            term_pid = tp.max(0) as u64;
            sys::debug(alloc::format!("[compositor] session established; spawned /apps/terminal -> pid={}", tp).as_bytes());
            desktop_started = true;
        }

        let st = sys::input_poll();
        let left = st.left();
        let right = st.right();
        let middle = st.buttons & 4 != 0;
        let (pe, re) = (st.pressed_edges(), st.released_edges());
        let (mx, my) = (st.mouse_x, st.mouse_y);
        // Button sequences for this poll (a sub-frame click replays as 2 steps).
        let (lsteps, ln) = button_steps(prev_left, left, pe & 1 != 0, re & 1 != 0);
        let (rsteps, rn) = button_steps(prev_right, right, pe & 2 != 0, re & 2 != 0);
        let (msteps, mn) = button_steps(prev_middle, middle, pe & 4 != 0, re & 4 != 0);
        let nsteps = ln.max(rn).max(mn);

        let moved = mx != last_mx || my != last_my;
        let (prev_mx, prev_my) = (last_mx, last_my);
        last_mx = mx;
        last_my = my;

        // Drain keyboard events: global shortcuts (Alt+Tab, Super, Alt+F4,
        // Super+arrows, F11, desktops) are intercepted by the WM; the rest are
        // typed into the focused window (or the launcher search box).
        let overlay_was_open = wmgr.overlay_open();
        let mut kevs = [sys::KeyEvent::zeroed(); 32];
        let kn = sys::kbd_events(&mut kevs);
        // Any input resets the idle-lock timer.
        if kn > 0 || moved || left != prev_left_for_idle || right || middle || st.wheel != 0 || pe != 0 {
            wmgr.note_input(sys::gettime());
        }
        prev_left_for_idle = left;
        let mut kbd_dirty = false;
        for kev in &kevs[..kn] {
            if wmgr.feed_key_event(kev) {
                kbd_dirty = true;
            }
        }

        if wmgr.take_restart_request() {
            // Exit with a failure status: serviced's OnFailure policy restarts
            // the compositor, which then re-adopts the surviving clients.
            sys::exit(1);
        }

        // Poll windows for async updates (a terminal streaming a child's output).
        // Called every frame so buffers drain even when idle; the returned rect is
        // the region that changed on screen.
        let tick_rect = wmgr.tick();

        // Advance window open/close/minimize animations. While any is running this
        // returns its damage region, which (like tick) forces a present each frame
        // so the motion is smooth; it's None when everything is settled.
        let anim_rect = wmgr.animate();

        // Window server: drain client REGISTER/COMMIT/CLOSE (external app windows).
        // `ipc_structural` (register/close) needs a full recompose; per-frame
        // COMMITs only damage the window's rect → fold into the partial-present path.
        // Block up to one tick (~10 ms) waiting for a client message, woken the
        // instant one arrives. This paces the whole frame loop: no busy-spin when
        // idle, immediate response to a commit, and ~100 FPS while animating. Input
        // (kbd/mouse) is polled each iteration, so its latency stays ~one tick.
        let (ipc_structural, ipc_rect) = wmgr.pump_ipc(1);
        // Log Out / Restart / Shut Down waiting for apps to close.
        let session_dirty = wmgr.session_tick();

        let tick_rect = union_opt(tick_rect, anim_rect);

        // System clock: read the RTC each frame (cheap), but only rebuild the
        // "Mon DD  HH:MM" string when the second changes; repaint when the minute
        // ticks over. Cheap enough at the idle ~18 Hz wake rate.
        let secs = sys::gettime();
        let mut clock_changed = false;
        let mut reaped = false;
        if secs != last_secs {
            last_secs = secs;
            clock_changed = wmgr.set_time(secs);
            // Once a second, drop windows whose client process has died.
            reaped = wmgr.reap_dead_externals();
            // Idle locking (Settings → Display → Automatic lock).
            if desktop_started && wmgr.idle_tick(secs) {
                reaped = true; // force the full-recompose path this frame
            }
            if desktop_started {
                wmgr.settings_tick(secs);
            }
            // Restart recovery: surviving clients had their chance to re-register.
            if adopt_deadline != 0 && secs >= adopt_deadline {
                adopt_deadline = 0;
                if desktop_started && wmgr.external_count() == 0 {
                    let tp = sys::spawn(b"/Applications/terminal");
                    term_pid = tp.max(0) as u64;
                    sys::debug(alloc::format!("[compositor] no client re-registered after restart; spawned /apps/terminal -> pid={}", tp).as_bytes());
                }
            }
            // Self-heal: if a client died and left the desktop with NO app windows
            // (e.g. the terminal crashed), respawn a terminal so the session stays
            // usable instead of stranding the user on an empty, dead-looking
            // desktop. The cooldown stops a spawn storm if it keeps crashing.
            if reaped && desktop_started && adopt_deadline == 0 && wmgr.external_count() == 0 && secs - last_respawn_secs >= 2
                && !(term_pid != 0 && sys::process_alive(term_pid))
            {
                let tp = sys::spawn(b"/Applications/terminal");
                term_pid = tp.max(0) as u64;
                sys::debug(alloc::format!("[compositor] desktop empty after client death; respawned /apps/terminal -> pid={}", tp).as_bytes());
                wmgr.push_notification(
                    alloc::string::String::from(mikro_gui::i18n::tr("shell.app_crashed_title")),
                    alloc::string::String::from(mikro_gui::i18n::tr("shell.app_crashed_body")),
                );
                last_respawn_secs = secs;
            }
        }

        let before = wmgr.focused_rect();
        // Mouse: one or two steps (see `button_steps`). Right-release and
        // middle edges go to the client under the pointer (the right PRESS is
        // routed by on_mouse, which decides between the WM window menu on a
        // title bar and the app's own content).
        let mut layout_dirty = false;
        let (mut any_pressed, mut any_released) = (false, false);
        let mut wheel = st.wheel;
        for k in 0..nsteps {
            let l = lsteps[k.min(ln - 1)];
            let r = rsteps[k.min(rn - 1)];
            let m = msteps[k.min(mn - 1)];
            if !r && prev_right {
                layout_dirty |= wmgr.on_aux_button(mx, my, wsproto::MOUSE_RIGHT, false);
            }
            if m != prev_middle {
                layout_dirty |= wmgr.on_aux_button(mx, my, wsproto::MOUSE_MIDDLE, m);
            }
            let ev = widget::EventCtx {
                mx,
                my,
                left_down: l,
                pressed: l && !prev_left,
                released: !l && prev_left,
                right_pressed: r && !prev_right,
                wheel,
            };
            wheel = 0;
            any_pressed |= ev.pressed;
            any_released |= ev.released;
            layout_dirty |= wmgr.on_mouse(&ev, w, h);
            prev_left = l;
            prev_right = r;
            prev_middle = m;
        }
        wmgr.sync_focus(); // notify external windows of focus changes
        let grabbing = wmgr.is_grabbing();
        // A shortcut (switch window/desktop, snap, fullscreen…) restacked or
        // hid windows: treat it like a structural change → full recompose.
        let full_redraw = wmgr.take_full_redraw() || session_dirty;
        // An open overlay (launcher / tray panel) needs a full repaint when typed
        // into, dragged (volume), or closed — those aren't press-edge events.
        let overlay_dirty = (overlay_was_open || wmgr.overlay_open()) && (kbd_dirty || layout_dirty);

        // Cursors follow the shell UI scale (re-rasterized when it changes).
        if cursors.scale != 0 && cursors.scale != wmgr.ui_scale() {
            cursors = load_cursors(wmgr.ui_scale());
        }
        // Pick the cursor sprite for the current hover context (resize/hand/text…).
        let (cimg, chx, chy) = cursors.get(wmgr.cursor_kind(mx, my));
        canvas.set_cursor(&cimg.px, cimg.w, cimg.h, chx, chy);

        // Frame cap: anything to paint less than FRAME_MS after the previous
        // present is folded into the next frame (dropped, not queued). Button
        // edges always paint at once so clicks feel immediate.
        let wants_paint = moved || layout_dirty || kbd_dirty || overlay_dirty || full_redraw || ipc_structural
            || ipc_rect.is_some() || tick_rect.is_some() || clock_changed || reaped || io_done || any_pressed || any_released;
        let now = now_ms();
        if wants_paint && !any_pressed && !any_released && now - last_present < FRAME_MS {
            carry.any = true;
            carry.structural |= ipc_structural;
            carry.ipc_rect = union_opt(carry.ipc_rect, ipc_rect);
            carry.tick_rect = union_opt(carry.tick_rect, tick_rect);
            carry.clock |= clock_changed;
            carry.reaped |= reaped;
            carry.full |= full_redraw;
            carry.io_done |= io_done;
            carry.layout |= layout_dirty;
            carry.kbd |= kbd_dirty;
            carry.overlay |= overlay_dirty;
            if carry.prev_ptr.is_none() {
                carry.prev_ptr = Some((prev_mx, prev_my));
            }
            if carry.before.is_none() {
                carry.before = Some(before);
            }
            continue;
        }
        // Merge whatever an earlier capped iteration deferred.
        let c = core::mem::take(&mut carry);
        let ipc_structural = ipc_structural || c.structural;
        let ipc_rect = union_opt(ipc_rect, c.ipc_rect);
        let tick_rect = union_opt(tick_rect, c.tick_rect);
        let clock_changed = clock_changed || c.clock;
        let reaped = reaped || c.reaped;
        let full_redraw = full_redraw || c.full;
        let io_done = io_done || c.io_done;
        let layout_dirty = layout_dirty || c.layout;
        let kbd_dirty = kbd_dirty || c.kbd;
        let overlay_dirty = overlay_dirty || c.overlay;
        let (prev_mx, prev_my) = c.prev_ptr.unwrap_or((prev_mx, prev_my));
        let before = c.before.unwrap_or(before);
        let moved = moved || (prev_mx, prev_my) != (mx, my);
        let (ev_pressed, ev_released) = (any_pressed || c.pressed, any_released || c.released);
        if wants_paint || c.any {
            last_present = now;
        }

        // A pure external-window COMMIT (nothing else dirty) can repaint just that
        // window's surface — skip the wallpaper + other windows entirely.
        let fast_id = if ipc_rect.is_some()
            && !ipc_structural
            && !layout_dirty
            && !kbd_dirty
            && tick_rect.is_none()
            && !clock_changed
            && !overlay_dirty
            && !full_redraw
            && !grabbing
            // The fast path blits the window straight onto the screen; with an
            // overlay (launcher / tray popup / menu) open that would paint the
            // window's content through the overlay.
            && !wmgr.overlay_open()
        {
            ipc_rect.and_then(|r| wmgr.commit_fast_target(r))
        } else {
            None
        };

        if layout_dirty && grabbing {
            // Drag/resize: clip the recompose to the damaged region (old ∪ new
            // window bounds + cursor) so a frame's work — gradient, windows,
            // chrome — is proportional to what moved, not the whole screen. Then
            // present only that region (small copy, small kernel allocation).
            let after = wmgr.focused_rect();
            let mut dmg = match (before, after) {
                (Some(a), Some(b)) => a.union(b),
                (_, Some(b)) => b,
                (Some(a), _) => a,
                (None, None) => widget::Rect::new(0, 0, w, h),
            }
            // Expand by the shadow extent so a moved window's old shadow is fully
            // repainted (no ghost ring left behind).
            .expand(32);
            // The drag-to-edge snap preview appearing/vanishing.
            if let Some(x) = wmgr.take_extra_damage() {
                dmg = dmg.union(x);
            }
            // Restore what was under the cursor where it was really drawn
            // (not where the pointer was last polled — those differ after
            // frame-capped iterations), so no stale cursor image survives.
            if let Some((ox, oy, ow, oh)) = canvas.unstamp_cursor() {
                dmg = dmg.union(widget::Rect::new(ox, oy, ow, oh));
            }
            canvas.set_clip(dmg.x, dmg.y, dmg.w, dmg.h);
            wmgr.compose(&mut canvas);
            canvas.clear_clip();
            let (nx, ny, nw, nh) = canvas.stamp_cursor(mx, my);
            dmg = dmg.union(widget::Rect::new(nx, ny, nw, nh));
            canvas.present_rect(dmg.x, dmg.y, dmg.w, dmg.h);
        } else if clock_changed
            && !grabbing && !layout_dirty && !kbd_dirty && !overlay_dirty && !full_redraw
            && !ipc_structural && !reaped && !ev_pressed && !ev_released && !moved
            && tick_rect.is_none() && ipc_rect.is_none()
        {
            // ONLY the clock ticked (the common idle once-a-minute case) → recompose
            // and present JUST the tray region instead of redrawing the whole 786K-px
            // wallpaper + every window + all chrome to update a few characters.
            let mut tr = wmgr.clock_damage_rect(w, h).expand(4);
            if let Some((ox, oy, ow, oh)) = canvas.unstamp_cursor() {
                tr = tr.union(widget::Rect::new(ox, oy, ow, oh));
            }
            canvas.set_clip(tr.x, tr.y, tr.w, tr.h);
            wmgr.compose(&mut canvas);
            canvas.clear_clip();
            let (nx, ny, nw, nh) = canvas.stamp_cursor(mx, my);
            tr = tr.union(widget::Rect::new(nx, ny, nw, nh));
            canvas.present_rect(tr.x, tr.y, tr.w, tr.h);
        } else if (layout_dirty && ev_pressed) || ev_released || clock_changed || overlay_dirty || ipc_structural || reaped || full_redraw || io_done {
            // Structural change (click / raise / open / close / minimize), a drag
            // just ended, the clock ticked, or a client window registered/closed →
            // full recompose + present.
            canvas.invalidate_cursor();
            wmgr.compose(&mut canvas);
            canvas.stamp_cursor(mx, my);
            canvas.present();
        } else if let Some(id) = fast_id {
            // Fast path: only the focused external window's content changed.
            // Erase the old cursor, re-blit just the COMMITTED region of that
            // window (clients now send real damage rects — a streaming
            // terminal's frame is typically a few text rows, and the clip
            // makes the title-bar/corner passes skip themselves), restamp the
            // cursor, present the small union.
            let ir = ipc_rect.unwrap_or_else(|| widget::Rect::new(0, 0, w, h));
            let old = canvas.unstamp_cursor();
            canvas.set_clip(ir.x, ir.y, ir.w, ir.h);
            wmgr.blit_window(&mut canvas, id);
            canvas.clear_clip();
            let (nx, ny, nw, nh) = canvas.stamp_cursor(mx, my);
            let mut dmg = ir.union(widget::Rect::new(nx, ny, nw, nh));
            if let Some((ox, oy, ow, oh)) = old {
                dmg = dmg.union(widget::Rect::new(ox, oy, ow, oh));
            }
            canvas.present_rect(dmg.x, dmg.y, dmg.w, dmg.h);
        } else if layout_dirty || kbd_dirty || tick_rect.is_some() || ipc_rect.is_some() {
            // Hover change, the focused window consumed a keystroke (terminal), or
            // a window streamed new async output: recompose and present JUST the
            // affected region — not the whole screen. This is what kept the cursor
            // from lagging over windows. The window is static here (hover / typing /
            // streaming), so its shadow is unchanged — a tight rect keeps the
            // present small (no shadow expand).
            //
            // The focused window's rect is only pulled in for hover/keyboard
            // changes (chrome hot-state lives anywhere on the window). Pure
            // content damage (a client COMMIT, streamed tick output) repaints
            // ONLY the damaged rects — this is what makes a glassy terminal's
            // streaming cost proportional to the committed rows, not the window.
            let mut fr: Option<widget::Rect> = if layout_dirty || kbd_dirty {
                wmgr.focused_rect().map(|r| r.expand(4))
            } else {
                None
            };
            if let Some(tr) = tick_rect {
                fr = union_opt(fr, Some(tr.expand(4)));
            }
            if let Some(ir) = ipc_rect {
                fr = union_opt(fr, Some(ir.expand(4)));
            }
            let fr = fr.unwrap_or(widget::Rect::new(0, 0, w, h));
            let mut dmg = fr;
            // Erase the cursor where it was actually stamped (see the grab path).
            if let Some((ox, oy, ow, oh)) = canvas.unstamp_cursor() {
                dmg = dmg.union(widget::Rect::new(ox, oy, ow, oh));
            }
            canvas.set_clip(dmg.x, dmg.y, dmg.w, dmg.h);
            wmgr.compose(&mut canvas);
            canvas.clear_clip();
            let (nx, ny, nw, nh) = canvas.stamp_cursor(mx, my);
            dmg = dmg.union(widget::Rect::new(nx, ny, nw, nh));
            canvas.present_rect(dmg.x, dmg.y, dmg.w, dmg.h);
        } else if moved {
            // Cursor-only move: restore the old cursor's pixels and stamp the new
            // one in the backbuffer, then present the UNION of both rects in a
            // single pass — so the old position is always fully cleared (no trail)
            // and there's no flicker between two separate presents.
            let old = canvas.unstamp_cursor();
            let (nx, ny, nw, nh) = canvas.stamp_cursor(mx, my);
            let mut dmg = widget::Rect::new(nx, ny, nw, nh);
            if let Some((ox, oy, ow, oh)) = old {
                dmg = dmg.union(widget::Rect::new(ox, oy, ow, oh));
            }
            canvas.present_rect(dmg.x, dmg.y, dmg.w, dmg.h);
        }

        // Frame pacing: the blocking pump_ipc(1) above sleeps the loop until a
        // client message or ~one tick; presents are additionally capped at
        // FRAME_MS (see `Carry`), and each present's fb_flush returns only once
        // virtio-gpu has completed the transfer+flush, so a present never
        // overlaps the previous one.
    }
}
