//! MikroOS Camera — live preview and photos from a USB (UVC) webcam
//! (window-server client).
//!
//! Streams through the kernel's `camera_*` syscalls (`drivers::xhci` +
//! `drivers::usb::uvc`): MJPEG frames are decoded with the shared JPEG
//! decoder (after inserting the standard Huffman tables most webcams omit),
//! YUY2/NV12 frames are converted with integer math; the frame is scaled to
//! fit the view. The shutter (button, Space or Enter) saves the frame as it is
//! shown to `~/Pictures/Photo-<date>-<time>.png`, flashes, shows a toast and a
//! thumbnail (click it to open the photo in Preview). M toggles the mirrored
//! ("selfie") preview. Without a camera the window shows an empty state and
//! keeps polling — a webcam plugged in later appears by itself.
//!
//! The stream is stopped when the window closes; the kernel also stops it on
//! its own a few seconds after this process stops fetching frames (exit,
//! crash). Strings are localized (`cam.*`), the layout mirrors for RTL, and
//! the chrome follows the system theme and UI scale.

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

pub const GUI_HEAP_SIZE: usize = 48 * 1024 * 1024;

use mikro_gui::sys;
#[path = "../../src/rt.rs"]
mod rt;
use mikro_gui::canvas;
use mikro_gui::i18n::{self, is_rtl, tr, trf};
use mikro_gui::icon::{self, Icon};
use mikro_gui::image::{self, Image};
use mikro_gui::widget::tpx;
use mikro_gui::ttf;
use mikro_gui::wsproto;

use alloc::string::String;
use alloc::vec::Vec;
use canvas::Canvas;

const W: u32 = 720;
const H: u32 = 600;
const TOP_H: i32 = 48;
const BOTTOM_H: i32 = 96;
const TIP_DELAY_MS: i64 = 500;
/// How often to look for a camera while none is attached.
const PROBE_MS: i64 = 1000;
/// Largest frame buffer we'll grow to (the kernel's own cap).
const MAX_FRAME: usize = 4 * 1024 * 1024;

// errno values the camera syscalls return.
const EACCES: i64 = -13;
const EBUSY: i64 = -16;
const ENXIO: i64 = -6;
const EMSGSIZE: i64 = -36;
const ENOTCONN: i64 = -107;

#[allow(non_snake_case)]
fn BG() -> u32 { mikro_gui::apptheme::pick(0xEEF0F4, 0x14161E) }
#[allow(non_snake_case)]
fn BAR_BG() -> u32 { mikro_gui::apptheme::pick(0xF8F9FB, 0x1B1E28) }
#[allow(non_snake_case)]
fn FG() -> u32 { mikro_gui::apptheme::pick(0x1B2230, 0xE8E9F0) }
#[allow(non_snake_case)]
fn MUTED() -> u32 { mikro_gui::apptheme::pick(0x6A7286, 0x9498A8) }
#[allow(non_snake_case)]
fn DIVIDER() -> u32 { mikro_gui::apptheme::pick(0xE1E4EB, 0x262A36) }
#[allow(non_snake_case)]
fn BTN_BG() -> u32 { mikro_gui::apptheme::pick(0xE6E8EF, 0x262A36) }
#[allow(non_snake_case)]
fn BTN_HOVER() -> u32 { mikro_gui::apptheme::pick(0xDADDE6, 0x323748) }
#[allow(non_snake_case)]
fn ACCENT() -> u32 { mikro_gui::design::color::accent() }
const VIEW_BG: u32 = 0x0B0C10;
const TIP_BG: u32 = 0x2B2D3A;

/// System UI scale (1 or 2): logical px = window px ÷ scale.
fn us() -> i32 {
    mikro_gui::apptheme::ui_scale()
}
/// Scaled text height for base size `px`.
fn th(px: i32) -> i32 {
    tpx(px as u32) as i32
}

// ── Drawing pen (logical units → device pixels) ─────────────────────────────
struct Pen<'a> {
    c: &'a mut Canvas,
    s: i32,
}
impl<'a> Pen<'a> {
    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, col: u32) {
        self.c.fill_rect(x * self.s, y * self.s, (w * self.s).max(0) as u32, (h * self.s).max(0) as u32, col);
    }
    fn rrect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, col: u32) {
        self.c.fill_round_rect_aa(x * self.s, y * self.s, (w * self.s).max(0) as u32, (h * self.s).max(0) as u32, (r * self.s).max(0) as u32, col);
    }
    fn rrect_blend(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, argb: u32) {
        self.c.fill_round_rect_blend(x * self.s, y * self.s, (w * self.s).max(0) as u32, (h * self.s).max(0) as u32, (r * self.s).max(0) as u32, argb);
    }
    fn circle(&mut self, cx: i32, cy: i32, r: i32, col: u32) {
        self.c.fill_circle_aa(cx * self.s, cy * self.s, (r * self.s).max(1) as u32, col);
    }
    fn measure(&mut self, t: &str, px: i32) -> i32 {
        self.c.measure_text_px(t, (th(px) * self.s).max(1) as u32) / self.s
    }
    fn text(&mut self, x: i32, y: i32, t: &str, col: u32, px: i32) {
        self.c.draw_text_px(x * self.s, y * self.s, t, col, (th(px) * self.s).max(1) as u32);
    }
    fn text_c(&mut self, cx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px);
        self.text(cx - w / 2, y, t, col, px);
    }
    fn elide(&mut self, t: &str, px: i32, max_w: i32) -> String {
        if self.measure(t, px) <= max_w {
            return String::from(t);
        }
        let mut s = String::from(t);
        while !s.is_empty() && self.measure(&(s.clone() + "…"), px) > max_w {
            s.pop();
        }
        s + "…"
    }
}

// ── State ───────────────────────────────────────────────────────────────────
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// No camera attached (polling).
    NoCamera,
    /// Asking the kernel to start streaming.
    Starting,
    Streaming,
    /// Another app streams.
    Busy,
    /// The device failed; Retry restarts.
    Error,
    /// Not the logged-in session's process.
    Denied,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Shutter,
    Mirror,
    Retry,
    Thumb,
}

struct Toast {
    text: String,
    until: i64,
}

struct State {
    phase: Phase,
    info: sys::CameraInfo,
    /// Frame bytes from the kernel.
    buf: Vec<u8>,
    /// Decoded frame as displayed (mirrored when `mirror`).
    view: Option<Image>,
    view_seq: u64,
    decode_failed: bool,
    mirror: bool,
    /// Last saved photo: path + thumbnail.
    last_photo: Option<(String, Image)>,
    toast: Option<Toast>,
    flash_until: i64,
    /// The shutter was pressed: save after the flash has been drawn.
    pending_shot: bool,
    next_probe: i64,
    ww: i32,
    wh: i32,
    hover: Option<Hit>,
    mouse: (i32, i32),
    tip_since: i64,
    tip_shown: bool,
    /// Frames shown in the last second (status pill).
    fps_count: u32,
    fps_window: i64,
    fps_shown: u32,
}

fn now_ms() -> i64 {
    sys::vdso_uptime_ms()
}

impl State {
    fn camera_name(&self) -> &str {
        let n = self.info.name.iter().position(|&c| c == 0).unwrap_or(self.info.name.len());
        core::str::from_utf8(&self.info.name[..n]).unwrap_or("")
    }

    /// Refresh `info`; returns whether a camera is attached.
    fn probe(&mut self) -> bool {
        let r = sys::camera_info(&mut self.info);
        if r == EACCES {
            self.phase = Phase::Denied;
            return false;
        }
        r > 0
    }

    /// Ask the kernel to stream; sets the phase from the outcome.
    fn start(&mut self) {
        let r = sys::camera_start();
        self.phase = match r {
            0 => {
                let _ = self.probe();
                Phase::Streaming
            }
            EBUSY => Phase::Busy,
            ENXIO => Phase::NoCamera,
            EACCES => Phase::Denied,
            _ => Phase::Error,
        };
        if self.phase == Phase::Streaming {
            let need = (self.info.max_frame_bytes as usize).clamp(64 * 1024, MAX_FRAME);
            if self.buf.len() < need {
                self.buf.resize(need, 0); // touches every page: the kernel copies into it
            }
        } else {
            self.view = None;
        }
        self.next_probe = now_ms() + PROBE_MS;
    }

    /// One step of the state machine. Returns true if the screen changed.
    fn step(&mut self) -> bool {
        let t = now_ms();
        match self.phase {
            Phase::NoCamera | Phase::Busy => {
                if t < self.next_probe {
                    return false;
                }
                self.next_probe = t + if self.phase == Phase::Busy { 3 * PROBE_MS } else { PROBE_MS };
                let before = self.phase;
                if self.probe() {
                    self.phase = Phase::Starting;
                    return true;
                }
                if self.phase != Phase::Denied {
                    self.phase = Phase::NoCamera;
                }
                self.phase != before
            }
            Phase::Starting => {
                self.start();
                true
            }
            Phase::Streaming => self.pull_frame(),
            Phase::Error | Phase::Denied => false,
        }
    }

    /// Fetch and decode the newest frame (if there is one).
    fn pull_frame(&mut self) -> bool {
        let mut meta = sys::CameraFrameMeta::zeroed();
        let mut r = sys::camera_frame(&mut self.buf, &mut meta);
        if r == EMSGSIZE && (meta.bytes as usize) <= MAX_FRAME && meta.bytes as usize > self.buf.len() {
            self.buf.resize(meta.bytes as usize, 0);
            r = sys::camera_frame(&mut self.buf, &mut meta);
        }
        if r == ENOTCONN {
            // Unplugged, or the driver stopped us: start over.
            self.view = None;
            self.phase = if self.probe() { Phase::Starting } else if self.phase == Phase::Denied { Phase::Denied } else { Phase::NoCamera };
            return true;
        }
        if r <= 0 {
            return false;
        }
        let n = (r as usize).min(self.buf.len());
        let (w, h) = (meta.width, meta.height);
        let img = decode_frame(meta.format, &self.buf[..n], w, h);
        self.decode_failed = img.is_none();
        if let Some(mut img) = img {
            if self.mirror {
                flip_h(&mut img);
            }
            self.view = Some(img);
            self.view_seq = meta.sequence;
            self.fps_count += 1;
        }
        let t = now_ms();
        if t - self.fps_window >= 1000 {
            self.fps_shown = self.fps_count;
            self.fps_count = 0;
            self.fps_window = t;
        }
        true
    }

    fn toggle_mirror(&mut self) {
        self.mirror = !self.mirror;
        if let Some(img) = self.view.as_mut() {
            flip_h(img);
        }
    }

    /// Save the frame as shown to ~/Pictures.
    fn take_photo(&mut self) {
        let Some(img) = self.view.as_ref() else { return };
        let png = image::png::encode(img);
        let dir = mikro_gui::filedialog::home_dir() + "/Pictures";
        let _ = sys::mkdir(&cstr(&dir), 0o755);
        let base = alloc::format!("{}/Photo-{}", dir, timestamp());
        let mut path = base.clone() + ".png";
        let mut k = 2;
        while exists(&path) && k < 100 {
            path = alloc::format!("{}-{}.png", base, k);
            k += 1;
        }
        let t = now_ms();
        if !png.is_empty() && sys::write_file(&cstr(&path), &png) {
            let tw = 96u32;
            let thh = (img.h as u64 * tw as u64 / img.w.max(1) as u64).clamp(1, 96) as u32;
            let thumb = image::scale(img, tw, thh);
            self.toast = Some(Toast { text: trf("cam.saved_to", &display_path(&path)), until: t + 3000 });
            sys::notify(tr("cam.photo_saved"), &display_path(&path));
            self.last_photo = Some((path, thumb));
        } else {
            self.toast = Some(Toast { text: String::from(tr("cam.save_failed")), until: t + 3000 });
        }
    }

    fn open_last_photo(&self) {
        if let Some((path, _)) = &self.last_photo {
            if sys::write_file(b"/tmp/.open-preview\0", path.as_bytes()) {
                let _ = sys::spawn(b"/Applications/preview");
            }
        }
    }
}

fn cstr(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

fn exists(path: &str) -> bool {
    let fd = sys::open(&cstr(path), sys::O_RDONLY, 0);
    if fd >= 0 {
        sys::close(fd);
        true
    } else {
        false
    }
}

/// `~/…` for paths in the home folder.
fn display_path(path: &str) -> String {
    let home = mikro_gui::filedialog::home_dir();
    match path.strip_prefix(home.as_str()) {
        Some(rest) if rest.starts_with('/') => String::from("~") + rest,
        _ => String::from(path),
    }
}

/// Local `YYYY-MM-DD-HHMMSS`.
fn timestamp() -> String {
    let tz = mikro_gui::desktop_config::DesktopConfig::load().tz_offset_min as i64;
    let d = i18n::DateTime::from_unix(sys::gettime() + tz * 60);
    alloc::format!("{:04}-{:02}-{:02}-{:02}{:02}{:02}", d.year, d.month, d.day, d.hour, d.minute, d.second)
}

fn flip_h(img: &mut Image) {
    let w = img.w as usize;
    if w == 0 {
        return;
    }
    for row in img.px.chunks_exact_mut(w) {
        row.reverse();
    }
}

/// Decode one camera frame into an opaque image.
fn decode_frame(format: u32, data: &[u8], w: u32, h: u32) -> Option<Image> {
    match format {
        sys::CAM_FMT_MJPEG => {
            let fixed = mikro_uvc::mjpeg::with_default_huffman(data);
            let bytes = fixed.as_deref().unwrap_or(data);
            image::jpeg::decode(bytes).ok()
        }
        sys::CAM_FMT_YUY2 | sys::CAM_FMT_NV12 => {
            if w == 0 || h == 0 || w > 4096 || h > 4096 {
                return None;
            }
            let mut img = Image::new(w, h);
            let ok = if format == sys::CAM_FMT_YUY2 {
                mikro_uvc::convert::yuy2_to_argb(data, w as usize, h as usize, &mut img.px)
            } else {
                mikro_uvc::convert::nv12_to_argb(data, w as usize, h as usize, &mut img.px)
            };
            if ok { Some(img) } else { None }
        }
        _ => None,
    }
}

fn format_name(f: u32) -> &'static str {
    match f {
        sys::CAM_FMT_MJPEG => "MJPEG",
        sys::CAM_FMT_YUY2 => "YUY2",
        sys::CAM_FMT_NV12 => "NV12",
        _ => "",
    }
}

// ── Layout ──────────────────────────────────────────────────────────────────
fn view_rect(st: &State) -> (i32, i32, i32, i32) {
    (0, TOP_H, st.ww, (st.wh - TOP_H - BOTTOM_H).max(0))
}
fn shutter_center(st: &State) -> (i32, i32, i32) {
    (st.ww / 2, st.wh - BOTTOM_H / 2, 30)
}
fn mirror_rect(p: &mut Pen, st: &State) -> (i32, i32, i32, i32) {
    let w = p.measure(tr("cam.mirror"), 13) + 28;
    let (h, y) = (30, (TOP_H - 30) / 2);
    (i18n::mirror_x(st.ww - 14 - w, w, 0, st.ww), y, w, h)
}
fn thumb_rect(st: &State) -> Option<(i32, i32, i32, i32)> {
    let (_, img) = st.last_photo.as_ref()?;
    let h = 56;
    let w = ((img.w as i32 * h) / img.h.max(1) as i32).clamp(32, 96);
    let x = 20;
    Some((i18n::mirror_x(x, w, 0, st.ww), st.wh - BOTTOM_H / 2 - h / 2, w, h))
}
fn retry_rect(p: &mut Pen, st: &State) -> (i32, i32, i32, i32) {
    let (vx, vy, vw, vh) = view_rect(st);
    let w = p.measure(tr("cam.retry"), 14) + 36;
    (vx + (vw - w) / 2, vy + vh / 2 + 54, w, 34)
}
fn inside(r: (i32, i32, i32, i32), x: i32, y: i32) -> bool {
    x >= r.0 && x < r.0 + r.2 && y >= r.1 && y < r.1 + r.3
}

fn hit_test(p: &mut Pen, st: &State, x: i32, y: i32) -> Option<Hit> {
    let (cx, cy, r) = shutter_center(st);
    if st.phase == Phase::Streaming && (x - cx) * (x - cx) + (y - cy) * (y - cy) <= r * r {
        return Some(Hit::Shutter);
    }
    if st.phase == Phase::Streaming && inside(mirror_rect(p, st), x, y) {
        return Some(Hit::Mirror);
    }
    if matches!(st.phase, Phase::Error | Phase::Busy) && inside(retry_rect(p, st), x, y) {
        return Some(Hit::Retry);
    }
    if thumb_rect(st).map_or(false, |r| inside(r, x, y)) {
        return Some(Hit::Thumb);
    }
    None
}

// ── Rendering ───────────────────────────────────────────────────────────────
fn render(p: &mut Pen, st: &mut State) {
    let (ww, wh) = (st.ww, st.wh);
    p.rect(0, 0, ww, wh, BG());
    render_view(p, st);

    // Top bar: camera name + stream info (leading), Mirror (trailing).
    p.rect(0, 0, ww, TOP_H, BAR_BG());
    p.rect(0, TOP_H - 1, ww, 1, DIVIDER());
    let mut lead_w = ww - 32;
    if st.phase == Phase::Streaming {
        let (mx, my, mw, mh) = mirror_rect(p, st);
        let on = st.mirror;
        let bg = if on { ACCENT() } else if st.hover == Some(Hit::Mirror) { BTN_HOVER() } else { BTN_BG() };
        p.rrect(mx, my, mw, mh, 8, bg);
        p.text_c(mx + mw / 2, my + (mh - th(13)) / 2, tr("cam.mirror"), if on { 0xFFFFFF } else { FG() }, 13);
        lead_w = ww - mw - 48;
    }
    if st.info.present != 0 {
        let name = if st.camera_name().is_empty() { String::from(tr("app.camera")) } else { String::from(st.camera_name()) };
        let mut detail = String::new();
        if st.info.width > 0 {
            let f = i18n::fmt();
            detail = f.int(st.info.width as i64) + "×" + &f.int(st.info.height as i64) + " · " + format_name(st.info.format);
            if st.phase == Phase::Streaming {
                detail = detail + " · " + &trf("cam.fps", &f.int(st.fps_shown as i64));
            }
        }
        let nw = p.measure(&name, 14).min(lead_w * 3 / 5);
        let name = p.elide(&name, 14, nw.max(40));
        let dw = p.measure(&detail, 12);
        let detail = p.elide(&detail, 12, (lead_w - nw - 12).max(0));
        let ty = (TOP_H - th(14)) / 2;
        if is_rtl() {
            let nm = p.measure(&name, 14);
            p.text(ww - 16 - nm, ty, &name, FG(), 14);
            let x = ww - 16 - nw - 12 - dw.min(lead_w - nw - 12);
            p.text(x, ty + (th(14) - th(12)) / 2 + 1, &detail, MUTED(), 12);
        } else {
            p.text(16, ty, &name, FG(), 14);
            p.text(16 + nw + 12, ty + (th(14) - th(12)) / 2 + 1, &detail, MUTED(), 12);
        }
    }

    // Bottom bar: shutter centred, last photo thumbnail at the leading edge.
    let by = wh - BOTTOM_H;
    p.rect(0, by, ww, BOTTOM_H, BAR_BG());
    p.rect(0, by, ww, 1, DIVIDER());
    let (cx, cy, r) = shutter_center(st);
    let live = st.phase == Phase::Streaming && st.view.is_some();
    let ring = if live { FG() } else { MUTED() };
    p.circle(cx, cy, r, ring);
    p.circle(cx, cy, r - 4, BAR_BG());
    let core = if !live { BTN_BG() } else if st.hover == Some(Hit::Shutter) { mikro_gui::design::mix(0xFFFFFF, ACCENT(), 40) } else { 0xFFFFFF };
    p.circle(cx, cy, r - 7, core);
    if let (Some(rect), Some((_, img))) = (thumb_rect(st), st.last_photo.as_ref()) {
        let (x, y, w, h) = rect;
        p.rrect(x - 2, y - 2, w + 4, h + 4, 8, if st.hover == Some(Hit::Thumb) { ACCENT() } else { DIVIDER() });
        let s = p.s;
        p.c.blit_image_fit(x * s, y * s, (w * s) as u32, (h * s) as u32, &img.px, img.w, img.h, None);
    }

    // Toast above the bottom bar.
    let t = now_ms();
    if let Some(toast) = st.toast.as_ref().filter(|to| t < to.until) {
        let w = (p.measure(&toast.text, 13) + 28).min(ww - 32);
        let text = p.elide(&toast.text, 13, w - 28);
        let h = th(13) + 16;
        let (x, y) = ((ww - w) / 2, by - h - 14);
        p.rrect_blend(x, y, w, h, h / 2, 0xD8202330);
        p.text_c(ww / 2, y + (h - th(13)) / 2, &text, 0xFFFFFF, 13);
    }

    // Tooltip.
    if st.tip_shown {
        let key = match st.hover {
            Some(Hit::Shutter) => Some("cam.shutter_tip"),
            Some(Hit::Mirror) => Some("cam.mirror_tip"),
            _ => None,
        };
        if let Some(k) = key {
            let text = tr(k);
            let w = p.measure(text, 13) + 20;
            let h = th(13) + 14;
            let (mx, my) = st.mouse;
            let x = if is_rtl() { mx - 12 - w } else { mx + 12 };
            let x = x.min(ww - w - 4).max(4);
            let y = if my + 22 + h > wh - 4 { my - h - 10 } else { my + 22 };
            p.rrect(x, y, w, h, 8, TIP_BG);
            p.text(x + 10, y + (h - th(13)) / 2, text, 0xFFFFFF, 13);
        }
    }
}

fn render_view(p: &mut Pen, st: &mut State) {
    let (vx, vy, vw, vh) = view_rect(st);
    if vh <= 0 {
        return;
    }
    p.rect(vx, vy, vw, vh, VIEW_BG);
    if st.phase == Phase::Streaming {
        if let Some(img) = st.view.as_ref() {
            if img.w > 0 && img.h > 0 {
                // Fit, keeping the aspect ratio (integer math).
                let (iw, ih) = (img.w as i64, img.h as i64);
                let (mut dw, mut dh) = (vw as i64, vw as i64 * ih / iw);
                if dh > vh as i64 {
                    dh = vh as i64;
                    dw = vh as i64 * iw / ih;
                }
                let (dx, dy) = (vx + (vw - dw as i32) / 2, vy + (vh - dh as i32) / 2);
                let s = p.s;
                p.c.set_clip(vx * s, vy * s, (vw * s) as u32, (vh * s) as u32);
                p.c.blit_image_fit(dx * s, dy * s, (dw as i32 * s).max(1) as u32, (dh as i32 * s).max(1) as u32, &img.px, img.w, img.h, None);
                p.c.clear_clip();
            }
        } else {
            let msg = if st.decode_failed { tr("cam.undecodable") } else { tr("cam.starting") };
            p.text_c(vx + vw / 2, vy + vh / 2 - th(15) / 2, msg, 0x9498A8, 15);
        }
        if now_ms() < st.flash_until {
            p.rect(vx, vy, vw, vh, 0xFFFFFF);
        }
        return;
    }
    // Empty / error states: a glyph, a title and a hint.
    let (title, hint) = match st.phase {
        Phase::NoCamera => (tr("cam.no_camera"), tr("cam.no_camera_hint")),
        Phase::Starting => (tr("cam.starting"), ""),
        Phase::Busy => (tr("cam.busy"), tr("cam.busy_hint")),
        Phase::Error => (tr("cam.error"), tr("cam.error_hint")),
        Phase::Denied => (tr("cam.denied"), ""),
        Phase::Streaming => ("", ""),
    };
    let cx = vx + vw / 2;
    let cy = vy + vh / 2;
    let gs = 72;
    let s = p.s;
    icon::draw(Icon::Camera, p.c, (cx - gs / 2) * s, (cy - 96) * s, gs * s, 0x47506A);
    let title = p.elide(title, 17, vw - 40);
    p.text_c(cx, cy - 4, &title, 0xE8E9F0, 17);
    if !hint.is_empty() {
        let hint = p.elide(hint, 13, vw - 40);
        p.text_c(cx, cy + th(17) + 6, &hint, 0x9498A8, 13);
    }
    if matches!(st.phase, Phase::Error | Phase::Busy) {
        let (x, y, w, h) = retry_rect(p, st);
        let bg = if st.hover == Some(Hit::Retry) { mikro_gui::design::mix(ACCENT(), 0xFFFFFF, 30) } else { ACCENT() };
        p.rrect(x, y, w, h, 10, bg);
        p.text_c(x + w / 2, y + (h - th(14)) / 2, tr("cam.retry"), 0xFFFFFF, 14);
    }
}

fn activate(st: &mut State, hit: Hit) {
    match hit {
        Hit::Shutter => shutter(st),
        Hit::Mirror => st.toggle_mirror(),
        Hit::Retry => {
            st.phase = Phase::Starting;
            st.decode_failed = false;
        }
        Hit::Thumb => st.open_last_photo(),
    }
}

fn shutter(st: &mut State) {
    if st.phase == Phase::Streaming && st.view.is_some() && !st.pending_shot {
        st.flash_until = now_ms() + 160;
        st.pending_shot = true;
    }
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    mikro_gui::apptheme::init();
    let (pw, ph) = match sys::fb_info() {
        Some(i) => ((W * us() as u32).min(i.width), (H * us() as u32).min(i.height)),
        None => (W, H),
    };
    sys::debug(b"[camera] starting");

    // Shared surface sized to the whole screen (resize/maximize render into
    // its top-left; rows at y*sw).
    let (sw, sh) = match sys::fb_info() {
        Some(i) => (i.width.max(W), i.height.max(H)),
        None => (1024u32, 768u32),
    };
    let shm = sys::shm_create((sw * sh * 4) as usize);
    if shm <= 0 {
        return 1;
    }
    let map = match sys::shm_attach(shm as u64) {
        Some(m) => m,
        None => return 1,
    };
    let shm_px = unsafe { core::slice::from_raw_parts_mut(map.ptr as *mut u32, (sw * sh) as usize) };

    let mut server = 0u64;
    for _ in 0..3000 {
        server = sys::display_server_pid();
        if server != 0 {
            break;
        }
        sys::sleep(1);
    }
    if server == 0 {
        return 1;
    }
    let reg = wsproto::register(pw as u16, ph as u16, sw as u16, shm as u64, b"Camera");
    sys::display_send_to(server, reg.as_slice());
    let mut window_id = 0u32;
    let mut buf = [0u8; 512];
    for _ in 0..3000 {
        let (n, _from) = sys::msgrecv_from_server(&mut buf);
        if n > 0 && wsproto::tag(&buf[..n]) == wsproto::REGISTERED {
            window_id = wsproto::parse_window_id(&buf[..n]);
            break;
        }
        sys::sleep(1);
    }

    // 1× canvas: the preview changes every frame, and supersampling the
    // whole window at video rate would cost 4× the pixels.
    let mut canvas = Canvas::new(pw, ph);
    if let Some(f) = sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0").and_then(|b| ttf::Ttf::load(&b)) {
        canvas.set_ttf(f);
    }
    canvas.load_fallback_fonts();

    let mut st = State {
        phase: Phase::NoCamera,
        info: sys::CameraInfo::zeroed(),
        buf: Vec::new(),
        view: None,
        view_seq: 0,
        decode_failed: false,
        mirror: true,
        last_photo: None,
        toast: None,
        flash_until: 0,
        pending_shot: false,
        next_probe: 0,
        ww: pw as i32 / us(),
        wh: ph as i32 / us(),
        hover: None,
        mouse: (0, 0),
        tip_since: 0,
        tip_shown: false,
        fps_count: 0,
        fps_window: now_ms(),
        fps_shown: 0,
    };
    // First look: a camera present at launch starts right away.
    if st.probe() {
        st.phase = Phase::Starting;
    }

    let mut redraw = |canvas: &mut Canvas, st: &mut State, full: bool| {
        {
            let mut p = Pen { c: canvas, s: us() };
            render(&mut p, st);
        }
        let (cw, ch) = ((st.ww * us()) as u32, (st.wh * us()) as u32);
        let diff = canvas.resolve_downsample_diff(1, shm_px, sw);
        if full {
            sys::display_send_to(server, wsproto::commit(window_id, 0, 0, cw as u16, ch as u16).as_slice());
        } else if let Some((y0, y1)) = diff {
            sys::display_send_to(server, wsproto::commit(window_id, 0, y0 as u16, cw as u16, (y1 - y0) as u16).as_slice());
        }
    };
    redraw(&mut canvas, &mut st, true);

    let mut toast_visible = false;
    let mut flash_visible = false;
    loop {
        let mut dirty = false;
        let mut full = false;
        loop {
            let (n, _from) = sys::msgrecv_from_server(&mut buf);
            if n == 0 {
                break;
            }
            match wsproto::tag(&buf[..n]) {
                wsproto::KEY => {
                    let (_wid, bytes) = wsproto::parse_key(&buf[..n]);
                    for &b in bytes {
                        match b {
                            b' ' | b'\r' | b'\n' => {
                                shutter(&mut st);
                                dirty = true;
                            }
                            b'm' | b'M' => {
                                if st.phase == Phase::Streaming {
                                    st.toggle_mirror();
                                    dirty = true;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                wsproto::MOUSE => {
                    let (kind, _wid, mx, my, _btn) = wsproto::parse_mouse(&buf[..n]);
                    let (x, y) = (mx as i32 / us(), my as i32 / us());
                    let hit = {
                        let mut p = Pen { c: &mut canvas, s: us() };
                        hit_test(&mut p, &st, x, y)
                    };
                    match kind {
                        wsproto::MOUSE_MOVE => {
                            st.mouse = (x, y);
                            if hit != st.hover {
                                st.hover = hit;
                                st.tip_since = now_ms();
                                st.tip_shown = false;
                                dirty = true;
                            }
                        }
                        wsproto::MOUSE_PRESS => {
                            st.tip_shown = false;
                            st.tip_since = i64::MAX / 2;
                            if let Some(h) = hit {
                                activate(&mut st, h);
                            }
                            dirty = true;
                        }
                        _ => {}
                    }
                }
                wsproto::RESIZE => {
                    let (_wid, w, h) = wsproto::parse_resize(&buf[..n]);
                    let (nw, nh) = wsproto::clamp_resize(w, h, sw, sh);
                    if nw != canvas.w || nh != canvas.h {
                        let font = canvas.take_ttf();
                        canvas = Canvas::new(1, 1);
                        canvas.resize(nw, nh);
                        if let Some(f) = font {
                            canvas.set_ttf(f);
                        }
                    }
                    st.ww = nw as i32 / us();
                    st.wh = nh as i32 / us();
                    dirty = true;
                    full = true;
                }
                wsproto::CLOSEREQ => {
                    let _ = sys::camera_stop();
                    sys::display_send_to(server, wsproto::close(window_id).as_slice());
                    let _ = sys::shm_detach(shm as u64);
                    sys::exit(0);
                }
                _ => {}
            }
        }
        if st.step() {
            dirty = true;
        }
        // Timed overlays: repaint when they appear or expire.
        let t = now_ms();
        let tv = st.toast.as_ref().map_or(false, |to| t < to.until);
        let fv = t < st.flash_until;
        if tv != toast_visible || fv != flash_visible {
            toast_visible = tv;
            flash_visible = fv;
            dirty = true;
        }
        if st.hover.is_some() && !st.tip_shown && t - st.tip_since >= TIP_DELAY_MS {
            st.tip_shown = true;
            dirty = true;
        }
        if mikro_gui::apptheme::poll() {
            st.ww = canvas.w as i32 / us();
            st.wh = canvas.h as i32 / us();
            dirty = true;
            full = true;
        }
        if dirty {
            redraw(&mut canvas, &mut st, full);
        }
        if st.pending_shot {
            // The flash is on screen; encoding the PNG takes a moment.
            st.pending_shot = false;
            st.take_photo();
            continue;
        }
        sys::sleep(1);
    }
}
