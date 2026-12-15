//! Screen capture (a further `impl WindowManager` block): the capture
//! toolbar overlay, area / window selection, the timer, the post-capture
//! thumbnail toast, and the background PNG pipeline.
//!
//! * **Shortcuts** — Print: the whole screen, saved to `~/Pictures` and
//!   copied; Shift+Print: area selection; Alt+Print: the focused window;
//!   Super+Shift+S: the capture toolbar.
//! * **Toolbar** (bottom centre, like macOS Cmd+Shift+5 / Snipping Tool):
//!   Screen / Area / Window, a timer (off / 3 s / 5 s), what happens after
//!   (save & copy / copy only / edit), Capture and close.
//! * **Area** — the screen dims, a crosshair drags a rectangle (size label),
//!   eight handles + dragging inside adjust it, arrow keys nudge it
//!   (Shift = 10 px); Enter / double-click / Capture confirms, Esc cancels.
//! * **Window** — the window under the pointer is highlighted; a click
//!   captures it alone (frame included, nothing that overlaps it), rendered
//!   twice (over black and over white) so its rounded corners keep their
//!   real transparency.
//! * The capture UI, the toasts and the pointer never appear in the image.
//! * **After** — a thumbnail toast (bottom corner, ~5 s): click it to edit;
//!   Copy / Save / Edit buttons. The PNG is encoded a band of rows per frame
//!   (`image::png::Encoder`) so the desktop stays live, then copied to the
//!   image clipboard and/or written to `~/Pictures/Screenshot-<time>.png`
//!   (falling back to the desktop service's folder when the compositor's
//!   service uid may not write the user's home). "Edit" opens the Screenshot
//!   editor (`/Applications/screenshot <png>` or `--clipboard`).

use alloc::string::String;
use alloc::vec::Vec;

use mikro_abi::{KeyEvent, KEY_DOWN, KEY_ENTER, KEY_ESC, KEY_LEFT, KEY_PRINT, KEY_RIGHT, KEY_SPACE, KEY_TAB, KEY_UP, KMOD_SHIFT};

use crate::canvas::Canvas;
use crate::desktop_config::DesktopConfig;
use crate::image::{self, Image};
use crate::widget::{CursorKind, EventCtx, Rect};

use super::capture_geom::{self as cg, Handle, SRect};
use super::shell_ext::{ellipsize_px, now_ms, session_home};
use super::*;

/// What the capture grabs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CapMode {
    Screen,
    Area,
    Window,
}

/// What happens once the image is taken.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CapAfter {
    /// Save to ~/Pictures and copy to the clipboard (the default).
    SaveCopy,
    /// Only copy to the clipboard.
    Copy,
    /// Copy, then open the Screenshot editor.
    Edit,
}

/// A resolved capture request.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    Screen,
    Area(SRect),
    Window(u32),
}

/// Toolbar items.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tb {
    Mode(CapMode),
    Timer,
    After,
    Capture,
    Close,
}

/// Thumbnail-toast hit targets.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Th {
    Thumb,
    Copy,
    Save,
    Edit,
    Close,
}

/// An area-selection drag in progress.
#[derive(Clone, Copy)]
struct SelDrag {
    /// None = drawing a new rectangle from `anchor`.
    handle: Option<Handle>,
    anchor: (i32, i32),
    orig: SRect,
}

/// The capture toolbar / selection overlay (open while `Some`).
pub(super) struct CaptureUi {
    mode: CapMode,
    /// The area selection (screen px).
    sel: Option<SRect>,
    drag: Option<SelDrag>,
    hover_win: Option<u32>,
    hot: Option<Tb>,
    /// Toolbar item rects (logical), cached by the last draw for hit-testing.
    items: Vec<(Tb, Rect)>,
    bar: Rect,
    last_press: (i64, i32, i32),
}

/// A timed capture: the toolbar is gone (the desktop stays usable — open a
/// menu, hover something) and a small countdown pill shows until it fires.
pub(super) struct Countdown {
    at_ms: i64,
    target: Target,
    after: CapAfter,
    shown_secs: i64,
}

/// The last capture: its pixels, the PNG pipeline and the thumbnail toast.
pub(super) struct Shot {
    img: Image,
    enc: Option<image::png::Encoder>,
    png: Option<Vec<u8>>,
    want_save: bool,
    want_copy: bool,
    want_edit: bool,
    copied: bool,
    copy_failed: bool,
    /// Clipboard serial right after our copy (is it still ours?).
    clip_serial: u64,
    /// The file write is under way (`shot_write`).
    saving: bool,
    saved: Option<String>,
    /// File name for the save (fixed at capture time).
    name: String,
    /// Device-pixel thumbnail for the toast.
    thumb: Image,
    born_ms: i64,
    toast: bool,
    hot: Option<Th>,
    rects: Vec<(Th, Rect)>,
}

/// Toast geometry (logical px).
const TOAST_W: i32 = 228;
const THUMB_H: i32 = 128;
const TOAST_PAD: i32 = 10;
const TOAST_BTN_H: i32 = 28;
const TOAST_LIFE_MS: i64 = 5000;
/// Toolbar geometry (logical px).
const BAR_H: i32 = 46;
const BAR_PAD: i32 = 6;
const ITEM_H: i32 = 34;
/// Encoding budget per compositor frame.
const ENCODE_BUDGET_MS: i64 = 8;
/// Handle grab tolerance (logical px).
const HANDLE_TOL: i32 = 7;

impl CaptureUi {
    fn new(mode: CapMode) -> CaptureUi {
        CaptureUi {
            mode,
            sel: None,
            drag: None,
            hover_win: None,
            hot: None,
            items: Vec::new(),
            bar: Rect::new(0, 0, 0, 0),
            last_press: (-1, 0, 0),
        }
    }
}

fn cstr(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

/// The clipboard's change serial.
fn clip_serial() -> u64 {
    let mut info = sys::ClipInfo::zeroed();
    sys::clip_info(&mut info);
    info.serial
}

/// Launch the Screenshot editor on `arg` (a PNG path or `--clipboard`).
fn open_editor(arg: &str) {
    let argv = alloc::format!("/Applications/screenshot\0{}\0", arg);
    if sys::spawn_ex(argv.as_bytes(), None) < 0 {
        sys::debug(b"[compositor] failed to spawn /Applications/screenshot");
    }
}

impl WindowManager {
    // ── Entry points ─────────────────────────────────────────────────────────

    /// Close the shell overlays that must not be in a capture.
    fn close_overlays_for_capture(&mut self) {
        self.tray_panel = TrayPanel::None;
        self.menu = None;
        self.start_open = false;
        self.switcher = None;
        self.tooltip = None;
        self.full_redraw = true;
    }

    /// Print Screen / quick settings / desktop menu: the whole screen,
    /// saved and copied, right away.
    pub fn request_screenshot(&mut self) {
        self.close_overlays_for_capture();
        self.capture = None;
        self.cap_req = Some((Target::Screen, CapAfter::SaveCopy));
    }

    /// Open the capture toolbar in `mode` (Super+Shift+S: Area).
    pub(super) fn open_capture(&mut self, mode: CapMode) {
        self.close_overlays_for_capture();
        self.capture = Some(CaptureUi::new(mode));
    }

    /// Alt+Print: the focused window (or the toolbar in Window mode when no
    /// window has focus).
    pub(super) fn capture_focused_window(&mut self) {
        let id = self.focused_idx().filter(|&i| !self.is_login_overlay(i)).map(|i| self.windows[i].id);
        match id {
            Some(id) => {
                self.close_overlays_for_capture();
                self.capture = None;
                self.cap_req = Some((Target::Window(id), CapAfter::SaveCopy));
            }
            None => self.open_capture(CapMode::Window),
        }
    }

    pub(super) fn capture_open(&self) -> bool {
        self.capture.is_some()
    }

    /// Anything of the capture UI on screen (toolbar, countdown pill,
    /// thumbnail toast) — the single-window fast present would paint over it.
    pub(super) fn capture_overlays_visible(&self) -> bool {
        self.capture.is_some() || self.cap_countdown.is_some() || self.shot.as_ref().map_or(false, |s| s.toast)
    }

    /// Esc during a timed capture cancels it. True if it did.
    pub(super) fn cancel_countdown(&mut self) -> bool {
        if self.cap_countdown.take().is_some() {
            self.full_redraw = true;
            return true;
        }
        false
    }

    /// True once per pending capture (consumed by the compositor loop, which
    /// then calls [`Self::run_capture`] with its backbuffer).
    pub fn take_screenshot_request(&mut self) -> bool {
        self.cap_req.is_some()
    }

    /// Fire `target`: now, or after the toolbar's timer.
    fn fire(&mut self, target: Target) {
        let after = self.cap_after;
        self.capture = None;
        self.full_redraw = true;
        if self.cap_timer > 0 {
            let secs = self.cap_timer as i64;
            self.cap_countdown = Some(Countdown { at_ms: now_ms() + secs * 1000, target, after, shown_secs: secs });
            return;
        }
        self.cap_req = Some((target, after));
    }

    /// The target the toolbar's Capture button / Enter would take now.
    fn current_target(&self) -> Option<Target> {
        let c = self.capture.as_ref()?;
        match c.mode {
            CapMode::Screen => Some(Target::Screen),
            CapMode::Area => c.sel.filter(|s| s.w >= 2 && s.h >= 2).map(Target::Area),
            CapMode::Window => c.hover_win.or_else(|| self.focused_idx().map(|i| self.windows[i].id)).map(Target::Window),
        }
    }

    // ── Capturing (called by the compositor with its backbuffer) ─────────────

    /// Take the pending capture: compose a clean frame (no capture UI, no
    /// toasts, no cursor) or render the chosen window alone, then start the
    /// PNG pipeline and show the thumbnail toast.
    pub fn run_capture(&mut self, canvas: &mut Canvas) {
        let Some((target, after)) = self.cap_req.take() else { return };
        let (sw, sh) = (canvas.width() as i32, canvas.height() as i32);
        let screen = SRect::new(0, 0, sw, sh);
        let img = match target {
            Target::Window(id) => match self.windows.iter().position(|w| w.id == id).filter(|&i| self.is_shown(i)) {
                Some(i) => self.render_window_alone(canvas, i),
                None => self.grab_composed(canvas, screen),
            },
            Target::Area(r) => self.grab_composed(canvas, r.intersect(screen)),
            Target::Screen => self.grab_composed(canvas, screen),
        };
        let Some(img) = img else { return };
        if !DesktopConfig::load().muted {
            sys::play_sound_asset("click.wav"); // shutter
        }
        self.start_shot(img, after);
    }

    /// Compose a clean frame and read `r` (screen px) back as an opaque image.
    fn grab_composed(&mut self, canvas: &mut Canvas, r: SRect) -> Option<Image> {
        if r.is_empty() {
            return None;
        }
        self.capturing = true;
        let toasts = core::mem::take(&mut self.toasts);
        self.compose(canvas);
        self.toasts = toasts;
        self.capturing = false;
        let mut px = Vec::new();
        canvas.read_region(r.x, r.y, r.w as u32, r.h as u32, &mut px);
        for p in px.iter_mut() {
            *p |= 0xFF00_0000;
        }
        Some(Image { w: r.w as u32, h: r.h as u32, px })
    }

    /// Render window `i` by itself (frame + content, nothing on top of it)
    /// over black and over white, and recover its true alpha (rounded
    /// corners) from the difference. Clipped to the screen.
    fn render_window_alone(&mut self, canvas: &mut Canvas, i: usize) -> Option<Image> {
        let (sw, sh) = (canvas.width() as i32, canvas.height() as i32);
        let wr = self.windows[i].rect;
        let r = SRect::new(wr.x, wr.y, wr.w as i32, wr.h as i32).intersect(SRect::new(0, 0, sw, sh));
        if r.is_empty() {
            return None;
        }
        let u = canvas.scale();
        canvas.set_scale(1);
        let mut planes: [Vec<u32>; 2] = [Vec::new(), Vec::new()];
        let theme = self.theme;
        for (k, bg) in [0x000000u32, 0xFFFFFF].into_iter().enumerate() {
            canvas.set_clip(r.x, r.y, r.w as u32, r.h as u32);
            canvas.fill_rect(r.x, r.y, r.w as u32, r.h as u32, bg);
            if self.is_external(self.windows[i].id) {
                self.paint_external(canvas, i, true);
            } else {
                self.windows[i].mark_dirty();
                self.windows[i].render_surface(canvas, &theme, true);
                let wr = self.windows[i].rect;
                canvas.blit_surface(wr.x, wr.y, &self.windows[i].surface);
            }
            canvas.clear_clip();
            canvas.read_region(r.x, r.y, r.w as u32, r.h as u32, &mut planes[k]);
        }
        canvas.set_scale(u);
        let mut px = Vec::new();
        cg::alpha_from_black_white(&planes[0], &planes[1], &mut px);
        // The surface cache now matches "focused"; let the next compose redo it.
        self.windows[i].mark_dirty();
        self.full_redraw = true;
        Some(Image { w: r.w as u32, h: r.h as u32, px })
    }

    /// Start the PNG pipeline + toast for a fresh capture.
    fn start_shot(&mut self, img: Image, after: CapAfter) {
        // A previous capture still busy: finish it synchronously first.
        self.flush_shot();
        let (y, mo, d) = civil_from_days(self.now_secs.div_euclid(86400));
        let rem = self.now_secs.rem_euclid(86400);
        let name = cg::shot_file_name(y, mo, d, rem / 3600, (rem / 60) % 60, rem % 60);
        let u = ui();
        let (tw, th) = cg::thumb_size(img.w, img.h, ((TOAST_W - 2 * TOAST_PAD) as u32) * u, THUMB_H as u32 * u);
        let thumb = image::scale(&img, tw, th);
        let opaque = img.px.iter().all(|&p| p >> 24 == 0xFF);
        let enc = image::png::Encoder::new(img.w, img.h, opaque);
        self.shot = Some(Shot {
            img,
            enc: Some(enc),
            png: None,
            want_save: after == CapAfter::SaveCopy,
            want_copy: true,
            want_edit: after == CapAfter::Edit,
            copied: false,
            copy_failed: false,
            clip_serial: 0,
            saving: false,
            saved: None,
            name,
            thumb,
            born_ms: now_ms(),
            toast: true,
            hot: None,
            rects: Vec::new(),
        });
        self.full_redraw = true;
    }

    /// Run the pending capture's pipeline to completion right now (a new
    /// capture replaces it).
    fn flush_shot(&mut self) {
        let Some(s) = self.shot.as_mut() else { return };
        if let Some(enc) = s.enc.take() {
            s.png = Some(enc.finish(&s.img.px));
        }
        self.after_encode();
        if let Some(p) = self.shot_write.take() {
            self.finish_write(p, true);
        }
        self.shot = None;
    }

    /// Advance the screenshot pipeline one frame (encode a band within the
    /// budget, then copy / save / open the editor) and expire the toast.
    /// Returns true when the screen needs repainting.
    pub(super) fn pump_capture(&mut self) -> bool {
        let mut dirty = false;
        // Timed capture.
        if let Some(cd) = self.cap_countdown.as_mut() {
            let t = now_ms();
            if t >= cd.at_ms {
                let (target, after) = (cd.target, cd.after);
                self.cap_countdown = None;
                // Close whatever would cover the shot? No: a timer exists so
                // that menus / hover states CAN be captured — take it as is.
                self.cap_req = Some((target, after));
                self.full_redraw = true;
                return true;
            }
            let secs = (cd.at_ms - t + 999) / 1000;
            if cd.shown_secs != secs {
                cd.shown_secs = secs;
                dirty = true;
            }
        }
        let Some(s) = self.shot.as_mut() else { return dirty };
        if let Some(enc) = s.enc.as_mut() {
            let t0 = now_ms();
            let mut done = false;
            while !done && now_ms() - t0 < ENCODE_BUDGET_MS {
                done = enc.step(&s.img.px, 8);
            }
            if done {
                if let Some(enc) = s.enc.take() {
                    s.png = Some(enc.finish(&s.img.px));
                }
                self.after_encode();
                dirty = true;
            }
        }
        // Toast expiry: once the work is done and nobody hovers it.
        let busy = |s: &Shot| s.enc.is_some() || s.saving || (s.want_edit && s.png.is_none());
        if let Some(s) = self.shot.as_mut() {
            if s.toast && s.hot.is_none() && now_ms() - s.born_ms > TOAST_LIFE_MS && !busy(s) {
                s.toast = false;
                dirty = true;
            }
            if !s.toast && !busy(s) {
                self.shot = None;
                dirty = true;
            }
        }
        if dirty {
            self.full_redraw = true;
        }
        dirty
    }

    /// The PNG is ready: honour the pending copy / save / edit requests.
    fn after_encode(&mut self) {
        let Some(s) = self.shot.as_mut() else { return };
        let Some(png) = s.png.as_ref() else { return };
        if s.want_copy && !s.copied {
            s.want_copy = false;
            s.copied = crate::widget::clip_write_png(png);
            s.copy_failed = !s.copied;
            s.clip_serial = clip_serial();
            if !s.copied {
                sys::debug(alloc::format!("[compositor] screenshot: clipboard refused {} bytes", png.len()).as_bytes());
            }
        }
        if s.want_edit && !s.want_save && s.saved.is_none() && !s.saving && !s.copied {
            // Too big for the clipboard: hand the editor a file instead.
            s.want_save = true;
        }
        if s.want_save && s.saved.is_none() && !s.saving {
            s.want_save = false;
            self.begin_save();
        } else if s.want_edit && !s.saving {
            self.launch_editor();
        }
    }

    /// Open the file for the PNG (home Pictures, else the desktop folder) and
    /// queue the chunked write.
    fn begin_save(&mut self) {
        let Some(s) = self.shot.as_mut() else { return };
        let Some(png) = s.png.clone() else { return };
        let name = s.name.clone();
        if let Some(p) = self.shot_write.take() {
            self.finish_write(p, true);
        }
        let home_pics = alloc::format!("{}/Pictures", session_home());
        let mut opened = None;
        for dir in [home_pics.as_str(), super::shell_ext::SCREENSHOT_FALLBACK_DIR] {
            let _ = sys::mkdir(&cstr(dir), 0o755);
            let path = alloc::format!("{}/{}", dir, name);
            let fd = sys::open(&cstr(&path), sys::O_WRONLY | sys::O_CREAT | sys::O_TRUNC, 0o644);
            if fd >= 0 {
                opened = Some((fd, path));
                break;
            }
            sys::debug(alloc::format!("[compositor] screenshot: cannot create {} ({})", path, fd).as_bytes());
        }
        match opened {
            Some((fd, path)) => {
                if let Some(s) = self.shot.as_mut() {
                    s.saving = true;
                }
                self.shot_write = Some(super::shell_ext::PendingWrite::new(fd, png, path, name));
            }
            None => {
                self.screenshot_done(false, &home_pics, &name, 0);
                if let Some(s) = self.shot.as_mut() {
                    s.want_edit = false;
                }
            }
        }
    }

    /// The file write finished (from `screenshot_done`).
    pub(super) fn shot_saved(&mut self, ok: bool, path: &str) {
        let Some(s) = self.shot.as_mut() else { return };
        s.saving = false;
        if ok {
            s.saved = Some(String::from(path));
            if s.want_edit {
                self.launch_editor();
            }
        } else {
            s.want_edit = false;
        }
        self.full_redraw = true;
    }

    /// Open the editor on the capture (its file, else the clipboard copy).
    fn launch_editor(&mut self) {
        let Some(s) = self.shot.as_mut() else { return };
        s.want_edit = false;
        if let Some(p) = s.saved.clone() {
            open_editor(&p);
        } else if let Some(png) = s.png.as_ref() {
            // Re-copy if the clipboard changed since our copy.
            let ours = s.copied && clip_serial() == s.clip_serial;
            if ours || crate::widget::clip_write_png(png) {
                s.copied = true;
                s.clip_serial = clip_serial();
                open_editor("--clipboard");
            } else {
                s.want_edit = true;
                s.want_save = true;
                self.begin_save();
                return;
            }
        } else {
            s.want_edit = true; // after the encode
            return;
        }
        s.toast = false;
        self.full_redraw = true;
    }

    fn toast_action(&mut self, h: Th) {
        let ready = self.shot.as_ref().map_or(false, |s| s.png.is_some());
        let Some(s) = self.shot.as_mut() else { return };
        s.born_ms = now_ms();
        match h {
            Th::Thumb | Th::Edit => {
                s.want_edit = true;
                if ready && !s.saving {
                    self.launch_editor();
                }
            }
            Th::Copy => {
                s.want_copy = true;
                s.copied = false;
                if ready {
                    self.after_encode();
                }
            }
            Th::Save => {
                if s.saved.is_none() && !s.saving {
                    s.want_save = true;
                    if ready {
                        self.after_encode();
                    }
                }
            }
            Th::Close => s.toast = false,
        }
        self.full_redraw = true;
    }

    // ── Keyboard ─────────────────────────────────────────────────────────────

    /// A key while the capture UI is open (it owns the keyboard). Returns
    /// true if the screen needs repainting.
    pub(super) fn capture_key(&mut self, ev: &KeyEvent) -> bool {
        if !ev.down() {
            return false;
        }
        let shift = ev.mods & KMOD_SHIFT != 0;
        let Some(c) = self.capture.as_mut() else { return false };
        match ev.code {
            KEY_ESC => self.capture = None,
            KEY_ENTER | KEY_SPACE | KEY_PRINT => {
                if let Some(t) = self.current_target() {
                    self.fire(t);
                }
            }
            KEY_TAB => {
                c.mode = match (c.mode, shift) {
                    (CapMode::Screen, false) | (CapMode::Window, true) => CapMode::Area,
                    (CapMode::Area, false) | (CapMode::Screen, true) => CapMode::Window,
                    _ => CapMode::Screen,
                };
                c.drag = None;
            }
            KEY_LEFT | KEY_RIGHT | KEY_UP | KEY_DOWN => {
                let step = if shift { 10 } else { 1 };
                let (dx, dy) = match ev.code {
                    KEY_LEFT => (-step, 0),
                    KEY_RIGHT => (step, 0),
                    KEY_UP => (0, -step),
                    _ => (0, step),
                };
                let screen = SRect::new(0, 0, self.screen_w as i32, self.screen_h as i32);
                if let Some(s) = c.sel {
                    c.sel = Some(cg::drag_handle(s, Handle::Move, dx, dy, screen));
                }
            }
            _ => return false,
        }
        self.full_redraw = true;
        true
    }

    // ── Pointer ──────────────────────────────────────────────────────────────

    /// The thumbnail toast's hit target under the pointer (logical).
    fn toast_hit(&self, lx: i32, ly: i32) -> Option<Th> {
        let s = self.shot.as_ref().filter(|s| s.toast)?;
        s.rects.iter().rev().find(|(_, r)| r.contains(lx, ly)).map(|(h, _)| *h)
    }

    /// Pointer input for the toast (always) and the capture UI (while open).
    /// Returns Some(dirty) when it consumed the event.
    pub(super) fn capture_mouse(&mut self, ev: &EventCtx) -> Option<bool> {
        let u = ui() as i32;
        let (lx, ly) = (ev.mx / u, ev.my / u);
        // Thumbnail toast (not while the toolbar is up).
        if self.capture.is_none() && self.shot.as_ref().map_or(false, |s| s.toast) {
            let hit = self.toast_hit(lx, ly);
            let mut dirty = false;
            if let Some(s) = self.shot.as_mut() {
                if s.hot != hit {
                    s.hot = hit;
                    s.born_ms = now_ms();
                    self.full_redraw = true;
                    dirty = true;
                }
            }
            if let Some(h) = hit {
                if ev.pressed {
                    self.play_click();
                    self.toast_action(h);
                    return Some(true);
                }
                return Some(dirty);
            }
            // Left the toast: the repaint is queued; the event itself goes on
            // to whatever is under the pointer.
        }
        let c = self.capture.as_mut()?;
        if ev.right_pressed {
            // Right-click cancels (a timer, a selection, the toolbar).
            self.capture = None;
            self.full_redraw = true;
            return Some(true);
        }
        let screen = SRect::new(0, 0, self.screen_w as i32, self.screen_h as i32);
        let (mx, my) = (ev.mx, ev.my);
        // Toolbar.
        let tb = if c.drag.is_none() { c.items.iter().find(|(_, r)| r.contains(lx, ly)).map(|(t, _)| *t) } else { None };
        let on_bar = c.drag.is_none() && c.bar.contains(lx, ly);
        if c.hot != tb {
            c.hot = tb;
            self.full_redraw = true;
        }
        if on_bar {
            if ev.pressed {
                if let Some(t) = tb {
                    self.play_click();
                    self.toolbar_action(t);
                }
            }
            return Some(true);
        }
        let mode = c.mode;
        match mode {
            CapMode::Screen => {
                if ev.pressed {
                    self.fire(Target::Screen);
                }
                Some(ev.pressed)
            }
            CapMode::Window => {
                let hover = self
                    .window_at(mx, my)
                    .filter(|&i| !self.is_login_overlay(i))
                    .map(|i| self.windows[i].id);
                let Some(c) = self.capture.as_mut() else { return Some(false) };
                let changed = c.hover_win != hover;
                c.hover_win = hover;
                if ev.pressed {
                    if let Some(id) = hover {
                        self.fire(Target::Window(id));
                        return Some(true);
                    }
                }
                if changed {
                    self.full_redraw = true;
                }
                Some(changed)
            }
            CapMode::Area => {
                let c = self.capture.as_mut()?;
                let tol = HANDLE_TOL * u;
                if ev.pressed {
                    // Double-click inside the selection confirms it.
                    let t = now_ms();
                    let (pt, px, py) = c.last_press;
                    c.last_press = (t, mx, my);
                    if let Some(s) = c.sel {
                        if pt >= 0 && t - pt < 400 && (px - mx).abs() < 6 && (py - my).abs() < 6 && s.contains(mx, my) {
                            self.fire(Target::Area(s));
                            return Some(true);
                        }
                    }
                    let handle = c.sel.and_then(|s| cg::handle_at(s, mx, my, tol));
                    c.drag = Some(SelDrag { handle, anchor: (mx, my), orig: c.sel.unwrap_or(SRect::new(mx, my, 0, 0)) });
                    if handle.is_none() {
                        c.sel = Some(SRect::new(mx.clamp(0, screen.w), my.clamp(0, screen.h), 0, 0));
                    }
                    self.full_redraw = true;
                    return Some(true);
                }
                if let Some(d) = c.drag {
                    let (dx, dy) = (mx - d.anchor.0, my - d.anchor.1);
                    let r = match d.handle {
                        Some(h) => cg::drag_handle(d.orig, h, dx, dy, screen),
                        None => {
                            let cl = |x: i32, y: i32| (x.clamp(0, screen.w), y.clamp(0, screen.h));
                            SRect::from_points(cl(d.anchor.0, d.anchor.1), cl(mx, my))
                        }
                    };
                    c.sel = Some(r);
                    if ev.released || !ev.left_down {
                        c.drag = None;
                        // A click without a drag clears the selection.
                        if r.w < 3 || r.h < 3 {
                            c.sel = None;
                        }
                    }
                    self.full_redraw = true;
                    return Some(true);
                }
                Some(false)
            }
        }
    }

    fn toolbar_action(&mut self, t: Tb) {
        match t {
            Tb::Mode(m) => {
                if let Some(c) = self.capture.as_mut() {
                    c.mode = m;
                    c.drag = None;
                    c.hover_win = None;
                }
            }
            Tb::Timer => {
                self.cap_timer = match self.cap_timer {
                    0 => 3,
                    3 => 5,
                    _ => 0,
                };
            }
            Tb::After => {
                self.cap_after = match self.cap_after {
                    CapAfter::SaveCopy => CapAfter::Copy,
                    CapAfter::Copy => CapAfter::Edit,
                    CapAfter::Edit => CapAfter::SaveCopy,
                };
            }
            Tb::Capture => {
                if let Some(target) = self.current_target() {
                    self.fire(target);
                }
            }
            Tb::Close => self.capture = None,
        }
        self.full_redraw = true;
    }

    /// The pointer shape while the capture UI is open (None = not ours).
    pub(super) fn capture_cursor(&self, mx: i32, my: i32) -> Option<CursorKind> {
        let u = ui() as i32;
        let (lx, ly) = (mx / u, my / u);
        if self.capture.is_none() {
            return self.toast_hit(lx, ly).map(|_| CursorKind::Pointer);
        }
        let c = self.capture.as_ref()?;
        if c.drag.is_none() && c.bar.contains(lx, ly) {
            return Some(if c.items.iter().any(|(_, r)| r.contains(lx, ly)) { CursorKind::Pointer } else { CursorKind::Default });
        }
        Some(match c.mode {
            CapMode::Screen => CursorKind::Pointer,
            CapMode::Window => {
                if c.hover_win.is_some() {
                    CursorKind::Pointer
                } else {
                    CursorKind::Default
                }
            }
            CapMode::Area => {
                let h = match c.drag {
                    Some(d) => d.handle,
                    None => c.sel.and_then(|s| cg::handle_at(s, mx, my, HANDLE_TOL * u)),
                };
                match h {
                    Some(Handle::N) | Some(Handle::S) => CursorKind::ResizeNS,
                    Some(Handle::E) | Some(Handle::W) => CursorKind::ResizeEW,
                    Some(Handle::NW) | Some(Handle::SE) => CursorKind::ResizeNWSE,
                    Some(Handle::NE) | Some(Handle::SW) => CursorKind::ResizeNESW,
                    Some(Handle::Move) => CursorKind::Pointer,
                    None => CursorKind::Crosshair,
                }
            }
        })
    }

    // ── Drawing ──────────────────────────────────────────────────────────────

    /// The selection scrim, highlight, handles and size label (screen px,
    /// canvas at scale 1) — drawn before the logical-scale chrome.
    pub(super) fn draw_capture_scene(&mut self, canvas: &mut Canvas) {
        if self.capturing {
            return;
        }
        let u = ui() as i32;
        let (w, h) = (canvas.width() as i32, canvas.height() as i32);
        let Some(c) = self.capture.as_ref() else { return };
        let acc = accent();
        match c.mode {
            CapMode::Area => {
                const KEEP: u32 = 120;
                match c.sel.filter(|s| !s.is_empty()) {
                    None => canvas.darken_rect(0, 0, w as u32, h as u32, KEEP),
                    Some(s) => {
                        // Dim everything but the selection.
                        canvas.darken_rect(0, 0, w as u32, s.y.max(0) as u32, KEEP);
                        canvas.darken_rect(0, s.y1(), w as u32, (h - s.y1()).max(0) as u32, KEEP);
                        canvas.darken_rect(0, s.y, s.x.max(0) as u32, s.h as u32, KEEP);
                        canvas.darken_rect(s.x1(), s.y, (w - s.x1()).max(0) as u32, s.h as u32, KEEP);
                        // Border (outside the selection so it never lands in the image).
                        let b = u.max(1);
                        canvas.fill_rect(s.x - b, s.y - b, (s.w + 2 * b) as u32, b as u32, 0xFFFFFF);
                        canvas.fill_rect(s.x - b, s.y1(), (s.w + 2 * b) as u32, b as u32, 0xFFFFFF);
                        canvas.fill_rect(s.x - b, s.y, b as u32, s.h as u32, 0xFFFFFF);
                        canvas.fill_rect(s.x1(), s.y, b as u32, s.h as u32, 0xFFFFFF);
                        {
                            let hr = 5 * u;
                            for (_, hx, hy) in cg::handle_points(s) {
                                canvas.fill_circle_aa(hx, hy, (hr + u) as u32, acc);
                                canvas.fill_circle_aa(hx, hy, hr as u32, 0xFFFFFF);
                            }
                            // Size label: above the selection, else inside it.
                            let f = crate::i18n::fmt();
                            let label = f.digits(&alloc::format!("{} × {}", s.w, s.h));
                            let px = (13 * u) as u32;
                            let lw = canvas.measure_text_px(&label, px) + 16 * u;
                            let lh = 22 * u;
                            let mut ly = s.y - lh - 8 * u;
                            if ly < 4 {
                                ly = s.y + 8 * u;
                            }
                            let lx = s.x.clamp(4, (w - lw - 4).max(4));
                            canvas.fill_round_rect_blend(lx, ly, lw as u32, lh as u32, (lh / 2) as u32, 0xD0141620);
                            canvas.draw_text_px(lx + 8 * u, ly + (lh - px as i32) / 2 - u, &label, 0xFFFFFF, px);
                        }
                    }
                }
            }
            CapMode::Window => {
                if let Some(i) = c.hover_win.and_then(|id| self.windows.iter().position(|w| w.id == id)) {
                    let r = self.windows[i].rect;
                    canvas.fill_round_rect_blend(r.x, r.y, r.w, r.h, (WIN_RADIUS * ui()) as u32, 0x40000000 | (acc & 0xFFFFFF));
                    let b = (2 * u) as u32;
                    canvas.fill_rect(r.x, r.y, r.w, b, acc);
                    canvas.fill_rect(r.x, r.y + r.h as i32 - b as i32, r.w, b, acc);
                    canvas.fill_rect(r.x, r.y, b, r.h, acc);
                    canvas.fill_rect(r.x + r.w as i32 - b as i32, r.y, b, r.h, acc);
                }
            }
            CapMode::Screen => {
                let b = (3 * u) as u32;
                canvas.fill_rect(0, 0, w as u32, b, acc);
                canvas.fill_rect(0, h - b as i32, w as u32, b, acc);
                canvas.fill_rect(0, 0, b, h as u32, acc);
                canvas.fill_rect(w - b as i32, 0, b, h as u32, acc);
            }
        }
    }

    /// The toolbar, hint and countdown (logical px, canvas at UI scale).
    pub(super) fn draw_capture_chrome(&mut self, canvas: &mut Canvas, lw: u32, lh: u32) {
        if self.capturing {
            return;
        }
        let (lw, lh) = (lw as i32, lh as i32);
        if let Some(cd) = self.cap_countdown.as_ref() {
            // A small pill at the top centre (never in the image).
            let secs = ((cd.at_ms - now_ms() + 999) / 1000).max(1);
            let t = trf("shell.cap_in", &crate::i18n::fmt().digits(&alloc::format!("{}", secs)));
            let tw = canvas.measure_text_px(&t, 15);
            let (pw, ph) = (tw + 56, 36);
            let r = Rect::new((lw - pw) / 2, 18, pw as u32, ph as u32);
            canvas.fill_round_rect_blend(r.x, r.y, r.w, r.h, 18, 0xD8141620);
            let dot = mirror_x(r.x + 14, 14, r.x, pw);
            canvas.fill_circle_aa(dot + 7, r.y + ph / 2, 6, 0xE5484D);
            let tx = mirror_x(r.x + 38, tw, r.x, pw);
            canvas.draw_text_px(tx, r.y + (ph - 19) / 2, &t, 0xFFFFFF, 15);
        }
        let Some(c) = self.capture.as_ref() else { return };
        let (mode, hot) = (c.mode, c.hot);
        let timer = self.cap_timer;
        let after = self.cap_after;
        let can_capture = self.current_target().is_some();
        // Items: (kind, label, icon kind).
        let timer_label = if timer == 0 { String::from(tr("shell.cap_timer_off")) } else { trf("shell.cap_timer_s", &crate::i18n::fmt().digits(&alloc::format!("{}", timer))) };
        let after_label = tr(match after {
            CapAfter::SaveCopy => "shell.cap_after_save",
            CapAfter::Copy => "shell.cap_after_copy",
            CapAfter::Edit => "shell.cap_after_edit",
        });
        let items: [(Tb, String); 7] = [
            (Tb::Mode(CapMode::Screen), String::from(tr("shell.cap_screen"))),
            (Tb::Mode(CapMode::Area), String::from(tr("shell.cap_area"))),
            (Tb::Mode(CapMode::Window), String::from(tr("shell.cap_window"))),
            (Tb::Timer, timer_label),
            (Tb::After, String::from(after_label)),
            (Tb::Capture, String::from(tr("shell.cap_capture"))),
            (Tb::Close, String::new()),
        ];
        const ICON: i32 = 18;
        const GAP: i32 = 4;
        const SEP: i32 = 14;
        let widths: Vec<i32> = items
            .iter()
            .map(|(t, l)| match t {
                Tb::Close => ITEM_H,
                Tb::Capture => canvas.measure_text_px(l, 13) + 28,
                _ => ICON + 8 + canvas.measure_text_px(l, 13) + 22,
            })
            .collect();
        let total: i32 = widths.iter().sum::<i32>() + GAP * 6 + 2 * SEP + 2 * BAR_PAD;
        let bar_w = total.min(lw - 16);
        let bar = Rect::new((lw - bar_w) / 2, lh - (DOCK_H as i32) - BAR_H - 20, bar_w as u32, BAR_H as u32);
        canvas.soft_shadow_round(bar.x, bar.y, bar.w, bar.h, 14, 4, 18, 0x30);
        canvas.fill_round_rect_aa(bar.x, bar.y, bar.w, bar.h, 14, POP_BORDER());
        canvas.fill_round_rect_aa(bar.x + 1, bar.y + 1, bar.w - 2, bar.h - 2, 13, POP_BG());
        // Lay the items out in reading order (mirrored for RTL).
        let mut rects: Vec<(Tb, Rect)> = Vec::new();
        let mut x = bar.x + BAR_PAD;
        let y = bar.y + (BAR_H - ITEM_H) / 2;
        for (k, (t, label)) in items.iter().enumerate() {
            if k == 3 || k == 5 {
                // Separators before Timer and before Capture.
                let sx = mirror_x(x + SEP / 2, 1, bar.x, bar.w as i32);
                canvas.fill_rect(sx, bar.y + 10, 1, (BAR_H - 20) as u32, POP_DIVIDER());
                x += SEP;
            }
            let w = widths[k];
            let r = mirror_rect(Rect::new(x, y, w as u32, ITEM_H as u32), bar);
            x += w + GAP;
            let selected = matches!(t, Tb::Mode(m) if *m == mode);
            let is_hot = hot == Some(*t);
            let enabled = *t != Tb::Capture || can_capture;
            let (bg, fg) = match t {
                Tb::Capture if enabled => (if is_hot { design::mix(accent(), 0xFFFFFF, 30) } else { accent() }, 0xFFFFFF),
                Tb::Capture => (BTN_SECONDARY(), SHELF_DIM()),
                _ if selected => (design::mix(POP_BG(), accent(), 52), accent()),
                _ if is_hot => (BTN_SECONDARY(), SHELF_TEXT()),
                _ => (POP_BG(), SHELF_TEXT()),
            };
            if bg != POP_BG() {
                canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, 10, bg);
            }
            match t {
                Tb::Close => {
                    let (cx, cy) = (r.x + r.w as i32 / 2, r.y + r.h as i32 / 2);
                    canvas.stroke_line_aa(cx - 5, cy - 5, cx + 5, cy + 5, 2, SHELF_DIM());
                    canvas.stroke_line_aa(cx - 5, cy + 5, cx + 5, cy - 5, 2, SHELF_DIM());
                }
                Tb::Capture => {
                    let tw = canvas.measure_text_px(label, 13);
                    canvas.draw_text_px(r.x + (r.w as i32 - tw) / 2, r.y + (ITEM_H - 16) / 2, label, fg, 13);
                }
                _ => {
                    let tw = canvas.measure_text_px(label, 13);
                    let (ix, tx) = if is_rtl() {
                        (r.x + r.w as i32 - 11 - ICON, r.x + r.w as i32 - 11 - ICON - 8 - tw)
                    } else {
                        (r.x + 11, r.x + 11 + ICON + 8)
                    };
                    Self::draw_cap_icon(canvas, *t, ix, r.y + (ITEM_H - ICON) / 2, ICON, fg);
                    canvas.draw_text_px(tx, r.y + (ITEM_H - 16) / 2, label, fg, 13);
                }
            }
            rects.push((*t, r));
        }
        // Hint above the bar.
        let hint = tr(match mode {
            CapMode::Area => "shell.cap_hint_area",
            CapMode::Window => "shell.cap_hint_window",
            CapMode::Screen => "shell.cap_hint_screen",
        });
        let hw = (canvas.measure_text_px(hint, 13) + 28).min(lw - 16);
        let hint = ellipsize_px(canvas, hint, 13, hw - 28);
        let hr = Rect::new((lw - hw) / 2, bar.y - 40, hw as u32, 28);
        canvas.fill_round_rect_blend(hr.x, hr.y, hr.w, hr.h, 14, 0xD0141620);
        let tw = canvas.measure_text_px(&hint, 13);
        canvas.draw_text_px(hr.x + (hw - tw) / 2, hr.y + 5, &hint, 0xFFFFFF, 13);
        if let Some(c) = self.capture.as_mut() {
            c.items = rects;
            c.bar = Rect::new(bar.x, hr.y, bar.w, (bar.y + bar.h as i32 - hr.y) as u32);
        }
    }

    /// Small line icons for the toolbar (logical px).
    fn draw_cap_icon(canvas: &mut Canvas, t: Tb, x: i32, y: i32, s: i32, col: u32) {
        match t {
            Tb::Mode(CapMode::Screen) => {
                canvas.stroke_round_rect_aa(x + 1, y + 2, (s - 2) as u32, (s - 7) as u32, 2, col);
                canvas.fill_rect(x + s / 2 - 1, y + s - 5, 2, 3, col);
                canvas.fill_rect(x + s / 2 - 4, y + s - 2, 8, 2, col);
            }
            Tb::Mode(CapMode::Area) => {
                let l = 5;
                let (x0, y0, x1, y1) = (x + 1, y + 2, x + s - 2, y + s - 3);
                for (cx, cy, dx, dy) in [(x0, y0, 1, 1), (x1, y0, -1, 1), (x0, y1, 1, -1), (x1, y1, -1, -1)] {
                    canvas.stroke_line_aa(cx, cy, cx + dx * l, cy, 2, col);
                    canvas.stroke_line_aa(cx, cy, cx, cy + dy * l, 2, col);
                }
                canvas.fill_circle_aa(x + s / 2, y + s / 2, 2, col);
            }
            Tb::Mode(CapMode::Window) => {
                canvas.stroke_round_rect_aa(x + 1, y + 2, (s - 2) as u32, (s - 4) as u32, 3, col);
                canvas.fill_rect(x + 2, y + 3, (s - 4) as u32, 4, col);
            }
            Tb::Timer => {
                let (cx, cy, r) = (x + s / 2, y + s / 2 + 1, s / 2 - 1);
                canvas.fill_circle_aa(cx, cy, r as u32, col);
                canvas.fill_circle_aa(cx, cy, (r - 2) as u32, POP_BG());
                canvas.stroke_line_aa(cx, cy, cx, cy - r + 4, 2, col);
                canvas.stroke_line_aa(cx, cy, cx + 3, cy + 2, 2, col);
                canvas.fill_rect(cx - 2, y - 1, 4, 2, col);
            }
            Tb::After => {
                // A clipboard.
                canvas.stroke_round_rect_aa(x + 3, y + 2, (s - 6) as u32, (s - 3) as u32, 3, col);
                canvas.fill_round_rect_aa(x + s / 2 - 4, y, 8, 5, 2, col);
                canvas.fill_rect(x + 7, y + 9, (s - 14) as u32, 2, col);
                canvas.fill_rect(x + 7, y + 13, (s - 14) as u32, 2, col);
            }
            _ => {}
        }
    }

    /// The post-capture thumbnail toast (bottom corner, logical px).
    pub(super) fn draw_shot_toast(&mut self, canvas: &mut Canvas, lw: u32, lh: u32) {
        if self.capturing || self.capture.is_some() {
            return;
        }
        let Some(s) = self.shot.as_ref().filter(|s| s.toast) else { return };
        let u = ui() as i32;
        let (lw, lh) = (lw as i32, lh as i32);
        let (tw, th) = ((s.thumb.w as i32 + u - 1) / u, (s.thumb.h as i32 + u - 1) / u);
        let card_h = TOAST_PAD + THUMB_H + 8 + TOAST_BTN_H + TOAST_PAD;
        let card = Rect::new(
            mirror_x(lw - 16 - TOAST_W, TOAST_W, 0, lw),
            lh - DOCK_H as i32 - 14 - card_h,
            TOAST_W as u32,
            card_h as u32,
        );
        Self::popup_card(canvas, card);
        let mut rects: Vec<(Th, Rect)> = Vec::new();
        // Thumbnail (device pixels, centred in its box).
        let tb = Rect::new(card.x + TOAST_PAD, card.y + TOAST_PAD, (TOAST_W - 2 * TOAST_PAD) as u32, THUMB_H as u32);
        canvas.fill_round_rect_aa(tb.x, tb.y, tb.w, tb.h, 8, BTN_SECONDARY());
        let (ix, iy) = (tb.x + (tb.w as i32 - tw) / 2, tb.y + (THUMB_H - th) / 2);
        canvas.set_scale(1);
        canvas.fill_rect(ix * u - 1, iy * u - 1, s.thumb.w + 2, s.thumb.h + 2, POP_BORDER());
        canvas.blit_image(ix * u, iy * u, s.thumb.w, s.thumb.h, &s.thumb.px);
        canvas.set_scale(u);
        if s.hot == Some(Th::Thumb) {
            canvas.fill_round_rect_blend(tb.x, tb.y, tb.w, tb.h, 8, 0x30000000 | (accent() & 0xFFFFFF));
            let hint = tr("shell.cap_click_edit");
            let hw = canvas.measure_text_px(hint, 12) + 16;
            let hr = Rect::new(tb.x + (tb.w as i32 - hw) / 2, tb.y + tb.h as i32 - 30, hw as u32, 22);
            canvas.fill_round_rect_blend(hr.x, hr.y, hr.w, hr.h, 11, 0xD0141620);
            canvas.draw_text_px(hr.x + 8, hr.y + 3, hint, 0xFFFFFF, 12);
        }
        rects.push((Th::Thumb, tb));
        // Status / buttons.
        let by = tb.y + THUMB_H + 8;
        let bw = (TOAST_W - 2 * TOAST_PAD - 2 * 6) / 3;
        let busy = s.enc.is_some();
        let labels = [
            (Th::Copy, if s.copied { tr("shell.cap_copied") } else { tr("shell.cap_copy") }, !s.copied),
            (
                Th::Save,
                if s.saved.is_some() { tr("shell.cap_saved") } else if s.saving { tr("shell.cap_saving") } else { tr("shell.cap_save") },
                s.saved.is_none() && !s.saving,
            ),
            (Th::Edit, tr("shell.cap_edit"), true),
        ];
        for (k, (h, label, live)) in labels.iter().enumerate() {
            let r = mirror_rect(Rect::new(card.x + TOAST_PAD + k as i32 * (bw + 6), by, bw as u32, TOAST_BTN_H as u32), card);
            let hot = s.hot == Some(*h);
            let primary = *h == Th::Edit;
            let (bg, fg) = if primary {
                (if hot { design::mix(accent(), 0xFFFFFF, 30) } else { accent() }, 0xFFFFFF)
            } else if hot && *live {
                (design::mix(BTN_SECONDARY(), accent(), 40), SHELF_TEXT())
            } else {
                (BTN_SECONDARY(), if *live { SHELF_TEXT() } else { SHELF_DIM() })
            };
            canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, 9, bg);
            let label = ellipsize_px(canvas, label, 12, r.w as i32 - 10);
            let lw2 = canvas.measure_text_px(&label, 12);
            canvas.draw_text_px(r.x + (r.w as i32 - lw2) / 2, r.y + (TOAST_BTN_H - 15) / 2, &label, fg, 12);
            rects.push((*h, r));
        }
        if busy {
            // Encoding progress along the thumbnail's bottom edge.
            let done = s.enc.as_ref().map_or(s.img.h, |e| e.rows_done() as u32);
            let pw = (tb.w as u64 * done as u64 / s.img.h.max(1) as u64) as u32;
            canvas.fill_rect(tb.x, tb.y + tb.h as i32 - 3, pw.min(tb.w), 3, accent());
        }
        if s.copy_failed {
            let msg = ellipsize_px(canvas, tr("shell.cap_copy_failed"), 11, card.w as i32 - 20);
            let mw = canvas.measure_text_px(&msg, 11) + 12;
            canvas.fill_round_rect_blend(tb.x + 4, tb.y + 4, mw as u32, 20, 10, 0xD0B03030);
            canvas.draw_text_px(tb.x + 10, tb.y + 7, &msg, 0xFFFFFF, 11);
        }
        // Close (×) in the card's trailing top corner.
        let cr = mirror_rect(Rect::new(card.x + card.w as i32 - 12 - 10, card.y - 10, 22, 22), card);
        let (cx, cy) = (cr.x + 11, cr.y + 11);
        canvas.fill_circle_aa(cx, cy, 11, if s.hot == Some(Th::Close) { SHELF_TEXT() } else { POP_BORDER() });
        canvas.fill_circle_aa(cx, cy, 10, if s.hot == Some(Th::Close) { SHELF_TEXT() } else { POP_BG() });
        let gc = if s.hot == Some(Th::Close) { POP_BG() } else { SHELF_DIM() };
        canvas.stroke_line_aa(cx - 4, cy - 4, cx + 4, cy + 4, 2, gc);
        canvas.stroke_line_aa(cx - 4, cy + 4, cx + 4, cy - 4, 2, gc);
        rects.push((Th::Close, cr));
        if let Some(s) = self.shot.as_mut() {
            s.rects = rects;
        }
    }
}
