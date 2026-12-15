//! MikroOS login greeter — the full-screen lock/login screen shown before the
//! desktop. It paints a dawn-gradient backdrop, a user selector (when more than
//! one account exists), a password field, a "remember me" toggle and power
//! controls, authenticates via the `login` syscall (it holds `LOGIN_AGENT`), and
//! on success exits so the compositor starts the desktop session.
//!
//! It registers a single borderless full-screen window titled "Login" (the
//! compositor strips all chrome for it, and forwards mouse MOVE events so the
//! greeter can do hover effects). Icons are SVGs from /etc/system/assets/icons,
//! tinted to the UI colour. Buttons have hover + pressed states.
//!
//! Localized (English / Français / العربية via `mikro_gui::i18n`): the language
//! pill cycles the UI language for this screen, and an Arabic locale mirrors the
//! layout (right-to-left). Keyboard accessible: in the user selector the arrow
//! keys / Tab move the focus ring and Enter / Space choose the user; Esc goes
//! back from the password screen.
//!
//! Rendering uses REAL 2× supersampling: the whole UI is drawn into an offscreen
//! canvas at twice the screen resolution, then box-downsampled into the 1× shared
//! surface. The factor drops to 1× automatically if the 2× buffer would exceed
//! the heap budget, so the greeter never OOMs.

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

// Holds the 2× offscreen canvas PLUS a same-size cached background snapshot
// (so animation frames restore the wallpaper instead of re-upscaling it), the
// decoded wallpaper, fonts and icons. The kernel shared heap (96 MiB) covers it.
pub const GUI_HEAP_SIZE: usize = 40 * 1024 * 1024;

use mikro_gui::sys;
#[path = "../../src/rt.rs"]
mod rt;
use mikro_gui::ttf;
use mikro_gui::canvas;
use mikro_gui::image;
use mikro_gui::widget;
use mikro_gui::wsproto;
use mikro_gui::i18n::{self, tr};

use alloc::string::String;
use alloc::vec::Vec;
use canvas::Canvas;
use image::Image;
use widget::Rect;

// ── Palette (light "dawn" theme) ─────────────────────────────────────────────
const INK: u32 = 0x2B2D3A;
const MUTED: u32 = 0x6E7186;
const FAINT: u32 = 0x9A9DB2;
const ACCENT: u32 = 0x6E56E8;
const ERR: u32 = 0xD8506A;
const WHITE: u32 = 0xFFFFFF;

const PILL_BG: u32 = 0xBEFFFFFF; // frosted glass: translucent so the wallpaper softly shows through
const FROST: u32 = 0xB0FFFFFF;
const POWER_BG: u32 = 0x8AFFFFFF; // frosted power circle (opaque enough for any bg)
const POWER_HOVER: u32 = 0xC4FFFFFF;
const POWER_LABEL: u32 = 0x33364A; // dark, readable over the photo

const SKY_TOP: (u8, u8, u8) = (0xCB, 0xD3, 0xEC);
const SKY_MID: (u8, u8, u8) = (0xDD, 0xD8, 0xEA);
const SKY_BOT: (u8, u8, u8) = (0xF3, 0xDE, 0xE2);

// Per-user avatar tints (indexed by account order).
/// The guest entry appended to the user selector (no account behind it — it
/// opens the kernel's temporary guest session via `sys::guest_login`).
const GUEST_UID: u32 = 65534;
/// Internal account label of the guest entry (shown as `greeter.guest`).
const GUEST_NAME: &str = "Guest";
const GUEST_COLOR: u32 = 0x8A90A2;
const AV_COLORS: [u32; 6] = [0x6E56E8, 0x2BB3C0, 0xE0795B, 0x3FA66A, 0xD15B9E, 0xE0A93B];

const PI: f32 = 3.14159265;
const TWO_PI: f32 = 6.2831853;

fn sinf(mut x: f32) -> f32 {
    while x > PI {
        x -= TWO_PI;
    }
    while x < -PI {
        x += TWO_PI;
    }
    let x2 = x * x;
    x * (1.0 - x2 * (1.0 / 6.0 - x2 * (1.0 / 120.0 - x2 * (1.0 / 5040.0))))
}
fn cosf(x: f32) -> f32 {
    sinf(x + PI / 2.0)
}

// ── SVG icon set (tinted at draw time, so the source colour is irrelevant) ────
struct Icons {
    lock: Image,
    arrow: Image,
    /// `arrow` flipped horizontally (the submit arrow points left in RTL).
    arrow_rtl: Image,
    power: Image,
    restart: Image,
    sleep: Image,
    globe: Image,
    check: Image,
}

fn dec(path: &[u8]) -> Image {
    // 32 px source is ample for the ≤22 px on-screen sizes (we draw via bilinear).
    sys::read_file_all(path)
        .and_then(|b| image::svg::decode_size(&b, 32).ok())
        .unwrap_or_else(|| Image::new(1, 1))
}

/// Mirror an image left↔right.
fn flip_h(img: &Image) -> Image {
    let mut out = Image::new(img.w, img.h);
    let w = img.w as usize;
    for (dst, src) in out.px.chunks_mut(w.max(1)).zip(img.px.chunks(w.max(1))) {
        for (k, p) in src.iter().enumerate() {
            dst[w - 1 - k] = *p;
        }
    }
    out
}

fn load_icons() -> Icons {
    let arrow = dec(b"/etc/system/assets/icons/arrow.svg\0");
    Icons {
        lock: dec(b"/etc/system/assets/icons/lock.svg\0"),
        arrow_rtl: flip_h(&arrow),
        arrow,
        power: dec(b"/etc/system/assets/icons/power.svg\0"),
        restart: dec(b"/etc/system/assets/icons/restart.svg\0"),
        sleep: dec(b"/etc/system/assets/icons/sleep.svg\0"),
        globe: dec(b"/etc/system/assets/icons/globe.svg\0"),
        check: dec(b"/etc/system/assets/icons/check.svg\0"),
    }
}

// ── Scaled drawing pen (1× logical coords → supersampled device pixels) ───────
struct Pen<'a> {
    c: &'a mut Canvas,
    s: i32,
}
impl<'a> Pen<'a> {
    fn rrect_blend(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, argb: u32) {
        self.c.fill_round_rect_blend(x * self.s, y * self.s, (w * self.s).max(0) as u32, (h * self.s).max(0) as u32, (r * self.s).max(0) as u32, argb);
    }
    fn disc(&mut self, cx: i32, cy: i32, r: i32, col: u32) {
        self.c.fill_circle_aa(cx * self.s, cy * self.s, (r * self.s).max(0) as u32, col);
    }
    fn disc_blend(&mut self, cx: i32, cy: i32, r: i32, argb: u32) {
        self.rrect_blend(cx - r, cy - r, 2 * r, 2 * r, r, argb);
    }
    fn ring(&mut self, cx: i32, cy: i32, r: i32, wd: i32, col: u32) {
        self.arc(cx, cy, r, 0.0, TWO_PI, wd, col);
    }
    /// Stroked arc from angle `a0` to `a1` (radians) — used for the login spinner.
    fn arc(&mut self, cx: i32, cy: i32, r: i32, a0: f32, a1: f32, wd: i32, col: u32) {
        let steps = (r * self.s).clamp(16, 160);
        let (cf, cyf, rf, sf) = (cx as f32, cy as f32, r as f32, self.s as f32);
        let w = (wd * self.s).max(1) as u32;
        let mut prev = (0i32, 0i32);
        let mut k = 0;
        while k <= steps {
            let t = a0 + (a1 - a0) * (k as f32 / steps as f32);
            let px = ((cf + cosf(t) * rf) * sf) as i32;
            let py = ((cyf + sinf(t) * rf) * sf) as i32;
            if k > 0 {
                self.c.stroke_line_aa(prev.0, prev.1, px, py, w, col);
            }
            prev = (px, py);
            k += 1;
        }
    }
    fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, wd: i32, col: u32) {
        self.c.stroke_line_aa(x0 * self.s, y0 * self.s, x1 * self.s, y1 * self.s, (wd * self.s).max(1) as u32, col);
    }
    /// Draw `img` centered at (cx, cy) at `size`×`size` (1× logical), tinted.
    fn icon(&mut self, img: &Image, cx: i32, cy: i32, size: i32, tint: u32) {
        let d = (size * self.s).max(1) as u32;
        let x = cx * self.s - d as i32 / 2;
        let y = cy * self.s - d as i32 / 2;
        self.c.blit_image_fit(x, y, d, d, &img.px, img.w, img.h, Some(tint));
    }
    fn measure(&mut self, t: &str, px: i32) -> i32 {
        self.c.measure_text_px(t, (px * self.s).max(1) as u32)
    }
    fn text(&mut self, x: i32, y: i32, t: &str, col: u32, px: i32) {
        self.c.draw_text_px(x * self.s, y * self.s, t, col, (px * self.s).max(1) as u32);
    }
    fn text_c(&mut self, cx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px);
        self.c.draw_text_px(cx * self.s - w / 2, y * self.s, t, col, (px * self.s).max(1) as u32);
    }
    fn text_r(&mut self, rx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px);
        self.c.draw_text_px(rx * self.s - w, y * self.s, t, col, (px * self.s).max(1) as u32);
    }
}

// ── Interactive targets (for hover/press tracking) ───────────────────────────
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    None,
    Submit,
    Power(u8),
    Lang,
    Remember,
    Pill,
    Avatar(u8),
    Back,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Select,
    Password,
}

struct Layout {
    w: i32,
    h: i32,
    cx: i32,
    av_cy: i32,
    av_r: i32,
    name_y: i32,
    sub_y: i32,
    pill: Rect,
    pill_r: i32,
    arrow_cx: i32,
    arrow_cy: i32,
    arrow_r: i32,
    remember: Rect,
    power_cy: i32,
    power_r: i32,
    power: [Rect; 3],
    lang: Rect,
    back: Rect,
    // selector
    sel_cy: i32,
    sel_r: i32,
    /// Right-to-left (Arabic) layout: everything below is already mirrored.
    rtl: bool,
}

fn layout(w: i32, h: i32) -> Layout {
    let cx = w / 2;
    let av_r = 50;
    let av_cy = h * 35 / 100;
    let name_y = av_cy + av_r + 20;
    let sub_y = name_y + 34;
    let pw = (w * 30 / 100).clamp(300, 420);
    let ph = 54;
    let px0 = cx - pw / 2;
    let py0 = sub_y + 32;
    let power_cy = h - 92;
    let sp = 112;
    let prr = 22;
    let mk = |c: i32| Rect::new(c - 30, power_cy - 30, 60, 76);
    let rtl = i18n::is_rtl();
    // Mirror an x span across the screen for RTL locales.
    let mx = |x: i32, wd: i32| if rtl { w - x - wd } else { x };
    let mr = |r: Rect| Rect::new(mx(r.x, r.w as i32), r.y, r.w, r.h);
    let arrow_cx = px0 + pw - 28;
    Layout {
        w,
        h,
        cx,
        av_cy,
        av_r,
        name_y,
        sub_y,
        pill: Rect::new(px0, py0, pw as u32, ph as u32),
        pill_r: ph / 2,
        arrow_cx: mx(arrow_cx, 0),
        arrow_cy: py0 + ph / 2,
        arrow_r: 18,
        remember: Rect::new(cx - 110, py0 + ph + 12, 220, 30),
        power_cy,
        power_r: prr,
        // Reading order: Shut Down first (leftmost in LTR, rightmost in RTL).
        power: [mr(mk(cx - sp)), mk(cx), mr(mk(cx + sp))],
        lang: mr(Rect::new(24, h - 46, 60, 32)),
        back: mr(Rect::new(28, 52, 40, 40)),
        sel_cy: h * 44 / 100,
        sel_r: 46,
        rtl,
    }
}

/// Center of selector avatar `i` of `n`.
fn avatar_pos(l: &Layout, i: usize, n: usize) -> (i32, i32) {
    let gap = l.sel_r * 2 + 56; // spacing between avatar centers
    let total = (n as i32 - 1) * gap;
    // RTL: the first account is the rightmost.
    let k = if l.rtl { n as i32 - 1 - i as i32 } else { i as i32 };
    (l.cx - total / 2 + k * gap, l.sel_cy)
}

struct State {
    mode: Mode,
    users: Vec<(u32, String)>,
    /// Prepared avatar pictures, parallel to `users` (None = initials).
    avatars: Vec<Option<AvatarPic>>,
    sel: usize,
    /// The password being typed (masked editor: caret, selection, word
    /// keys; never copied to the clipboard).
    pass: widget::LineEdit,
    remember: bool,
    /// Status message as an i18n key ("" = none), translated at draw time so
    /// a language switch updates it too (non-key text is shown verbatim).
    status: &'static str,
    status_col: u32,
    clock: String,
    mouse: (i32, i32),
    /// When the password pill was last clicked (double click = select all).
    pass_click: i64,
    /// A left-button drag in the password pill is extending the selection.
    pass_drag: bool,
    hover: Hit,
    pressed: Hit,
    blink: bool,    // password caret blink phase
    sleeping: bool, // screen blanked by the Sleep button (wakes on input)
    anim: i32,      // frames since the last screen change (entrance animation)
    shake: i32,     // remaining frames of the wrong-password shake
    fails: u8,      // consecutive failed attempts (triggers lockout)
    lock_until: i64, // Unix second until which input is locked (0 = unlocked)
    logging_in: i32, // ≥0 once auth succeeds: frames of the success spinner
    /// First-boot password creation for an account that has none yet:
    /// 0 = normal login, 1 = entering the new password, 2 = confirming it.
    setup: u8,
    /// The first entry, kept while the user confirms it (stage 2).
    setup_first: String,
    /// Keyboard navigation is in use: draw the focus ring in the selector.
    kbd_focus: bool,
    /// Key escape parser: 0 ground, 1 saw ESC, 2 inside `ESC [`.
    esc: u8,
    /// Loop ticks since a pending lone ESC arrived.
    esc_age: u8,
    /// Local-time offset (minutes) and clock style from desktop.conf.
    tz_min: i32,
    clock_24h: bool,
}

/// Mirrors the kernel's `users::MIN_PASSWORD_LEN`.
const MIN_PASSWORD_LEN: usize = 6;
/// `sys_login`'s "this account has no password yet" result (-EAGAIN).
const LOGIN_SETUP_REQUIRED: i64 = -11;

// Frame counts (the greeter loop sleeps(1)/iter ≈ 100 Hz when idle, but is
// render-bound — slower — while continuously animating, so these run a touch
// longer than the nominal 10 ms/frame). BLINK is the one that must feel right
// when idle, and 50 idle frames ≈ 0.5 s.
const ANIM_DUR: i32 = 16; // entrance slide
const SHAKE_DUR: i32 = 26; // wrong-password shake
const BLINK_TICKS: u32 = 50; // caret toggles every ≈ 500 ms (idle loop)
const LOGIN_SPINNER: i32 = 48; // success spinner before handing off to the desktop
const LOCK_FAILS: u8 = 3; // failed attempts before a lockout
const LOCK_SECS: i64 = 15; // lockout duration

impl State {
    fn username(&self) -> &str {
        self.users.get(self.sel).map(|u| u.1.as_str()).unwrap_or("root")
    }
    /// Restart the entrance animation (called on every screen change).
    fn animate_in(&mut self) {
        self.anim = 0;
    }
    /// Seconds of lockout remaining at `now` (0 = not locked).
    fn lock_remaining(&self, now: i64) -> i64 {
        (self.lock_until - now).max(0)
    }
}

fn dist_le(x: i32, y: i32, cx: i32, cy: i32, r: i32) -> bool {
    let (dx, dy) = (x - cx, y - cy);
    dx * dx + dy * dy <= r * r
}

fn hit_test(l: &Layout, st: &State, x: i32, y: i32) -> Hit {
    // Bottom controls + language pill are present in both modes.
    for i in 0..3 {
        if l.power[i].contains(x, y) {
            return Hit::Power(i as u8);
        }
    }
    if l.lang.contains(x, y) {
        return Hit::Lang;
    }
    match st.mode {
        Mode::Select => {
            let n = st.users.len();
            for i in 0..n {
                let (acx, acy) = avatar_pos(l, i, n);
                if dist_le(x, y, acx, acy, l.sel_r + 8) {
                    return Hit::Avatar(i as u8);
                }
            }
            Hit::None
        }
        Mode::Password => {
            if dist_le(x, y, l.arrow_cx, l.arrow_cy, l.arrow_r + 6) {
                Hit::Submit
            } else if l.remember.contains(x, y) {
                Hit::Remember
            } else if l.pill.contains(x, y) {
                Hit::Pill
            } else if l.back.contains(x, y) {
                Hit::Back
            } else {
                Hit::None
            }
        }
    }
}

// ── Render ────────────────────────────────────────────────────────────────
/// Paint the static backdrop ONCE (cached by the caller). Re-rendering this —
/// a full-screen bilinear wallpaper upscale — every animation frame was the
/// source of the slowdown, so it's split out and snapshotted.
fn render_bg(c: &mut Canvas, s: i32, l: &Layout, wp: Option<&Image>) {
    let p = Pen { c, s };
    let (fw, fh) = ((l.w * s) as u32, (l.h * s) as u32);
    match wp {
        Some(img) => {
            p.c.blit_image_fit(0, 0, fw, fh, &img.px, img.w, img.h, None);
            // Light wash so dark UI text stays legible over any photo.
            p.c.fill_round_rect_blend(0, 0, fw, fh, 0, 0x4AF2F0F8);
        }
        None => {
            let midy = l.h * 55 / 100;
            p.c.gradient_v(0, 0, fw, (midy * s) as u32, SKY_TOP, SKY_MID);
            p.c.gradient_v(0, midy * s, fw, ((l.h - midy) * s) as u32, SKY_MID, SKY_BOT);
        }
    }
}

/// Paint the dynamic foreground over the (already restored) cached backdrop.
fn render_fg(c: &mut Canvas, s: i32, l: &Layout, st: &State, ic: &Icons) {
    let mut p = Pen { c, s };
    let (fw, fh) = ((l.w * s) as u32, (l.h * s) as u32);

    // Top bar (clock only; no status icons on the lock screen). Mirrored in RTL.
    if l.rtl {
        p.text_r(l.w - 28, 20, "mikroOS", INK, 18);
        p.text(28, 22, &st.clock, INK, 15);
    } else {
        p.text(28, 20, "mikroOS", INK, 18);
        p.text_r(l.w - 28, 22, &st.clock, INK, 15);
    }

    // Entrance slide: the center block eases up into place after a screen change.
    let frac = (ANIM_DUR - st.anim).max(0) as i32; // ANIM_DUR → 0
    let dy = frac * frac * 24 / (ANIM_DUR * ANIM_DUR); // ease-out, ~24px → 0

    match st.mode {
        Mode::Select => render_select(&mut p, l, st, dy),
        Mode::Password => render_password(&mut p, l, st, ic, dy),
    }

    // Power controls (both modes).
    let labels = [tr("power.shutdown"), tr("power.restart"), tr("power.sleep")];
    for i in 0..3 {
        let r = &l.power[i];
        let pcx = r.x + r.w as i32 / 2;
        let hovered = st.hover == Hit::Power(i as u8);
        let pressed = st.pressed == Hit::Power(i as u8) && hovered;
        let bg = if pressed { 0xE6FFFFFF } else if hovered { POWER_HOVER } else { POWER_BG };
        p.disc_blend(pcx, l.power_cy, l.power_r, bg);
        let tint = if hovered { ACCENT } else { INK };
        let sz = if pressed { 17 } else { 18 };
        let img = match i {
            0 => &ic.power,
            1 => &ic.restart,
            _ => &ic.sleep,
        };
        p.icon(img, pcx, l.power_cy, sz, tint);
        p.text_c(pcx, l.power_cy + l.power_r + 12, labels[i], POWER_LABEL, 12);
    }

    // Language pill (both modes).
    let lg = l.lang;
    let lang_hover = st.hover == Hit::Lang;
    p.rrect_blend(lg.x, lg.y, lg.w as i32, lg.h as i32, lg.h as i32 / 2, if lang_hover { 0xE6FFFFFF } else { FROST });
    // Globe leads (left in LTR, right in RTL), the language code follows.
    let ty = lg.y + (lg.h as i32 - 13) / 2;
    if l.rtl {
        p.icon(&ic.globe, lg.x + lg.w as i32 - 16, lg.y + lg.h as i32 / 2, 16, INK);
        p.text_r(lg.x + lg.w as i32 - 30, ty, i18n::locale().short(), INK, 13);
    } else {
        p.icon(&ic.globe, lg.x + 16, lg.y + lg.h as i32 / 2, 16, INK);
        p.text(lg.x + 30, ty, i18n::locale().short(), INK, 13);
    }
    let _ = (fw, fh);
}

/// Just the rotating spinner + label (drawn over an already-dimmed background).
fn render_spinner(c: &mut Canvas, s: i32, l: &Layout, st: &State) {
    let mut p = Pen { c, s };
    let cy = l.h / 2;
    let a0 = st.logging_in as f32 * 0.42;
    p.arc(l.cx, cy, 22, a0, a0 + PI * 1.35, 3, ACCENT);
    p.text_c(l.cx, cy + 46, tr("greeter.signing_in"), MUTED, 15);
}

/// Greeting for the local hour.
fn greeting(st: &State) -> &'static str {
    let local = sys::gettime() + st.tz_min as i64 * 60;
    match local.rem_euclid(86_400) / 3600 {
        5..=11 => tr("greeter.good_morning"),
        12..=17 => tr("greeter.good_afternoon"),
        _ => tr("greeter.good_evening"),
    }
}

/// The name shown for account `u` (the guest entry is localized).
fn display_name(u: &(u32, String)) -> &str {
    if u.0 == GUEST_UID { tr("greeter.guest") } else { &u.1 }
}

/// A user's avatar picture, decoded + circle-cropped ONCE at load time at the
/// two device-pixel diameters the greeter draws (selector and sign-in view),
/// so frames only blend pre-made pixels (no per-frame decode or rescale).
struct AvatarPic {
    sel: Image,
    big: Image,
}

/// Largest avatar the greeter will decode (pixels): the kernel already caps
/// stored avatars at 1024×1024; this keeps a decode's transient buffer small.
const AVATAR_MAX_PX: u64 = 1024 * 1024;

/// Width/height from a PNG's IHDR (the kernel validated the structure; this
/// only sizes the decode before committing memory to it).
fn png_dims(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 24 || &b[..8] != b"\x89PNG\r\n\x1a\n" || &b[12..16] != b"IHDR" {
        return None;
    }
    let be = |o: usize| u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    Some((be(16), be(20)))
}

/// Center-crop `img` to a square, scale it to `d`×`d` and mask it to an
/// anti-aliased disc (straight alpha, ready for `Canvas::blit_image`).
fn circle_avatar(img: &Image, d: u32) -> Image {
    let side = img.w.min(img.h).max(1);
    let (ox, oy) = ((img.w - side) / 2, (img.h - side) / 2);
    let mut sq = Image::new(side, side);
    for y in 0..side {
        let src = ((oy + y) * img.w + ox) as usize;
        let dst = (y * side) as usize;
        sq.px[dst..dst + side as usize].copy_from_slice(&img.px[src..src + side as usize]);
    }
    let mut out = if side == d { sq } else { image::scale(&sq, d, d) };
    // Coverage of each pixel by the disc, from its centre's distance to the
    // disc centre (1-px linear ramp at the rim), in 1/256 units.
    let r = d as i64 * 128; // radius in 1/256 px
    let c = d as i64 * 128; // centre in 1/256 px
    for y in 0..d {
        for x in 0..d {
            let dx = x as i64 * 256 + 128 - c;
            let dy = y as i64 * 256 + 128 - c;
            let dist = isqrt((dx * dx + dy * dy) as u64) as i64;
            let cov = (r - dist + 128).clamp(0, 256) as u32; // 0..=256
            let i = (y * d + x) as usize;
            let p = out.px[i];
            let a = ((p >> 24) * cov) >> 8;
            out.px[i] = (a << 24) | (p & 0x00FF_FFFF);
        }
    }
    out
}

fn isqrt(v: u64) -> u64 {
    if v < 2 {
        return v;
    }
    let mut x = v;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + v / x) / 2;
    }
    x
}

/// Fetch, decode and prepare the avatar of account `name` (None = no avatar
/// set, or it could not be decoded — the initials placeholder is used).
fn load_avatar(name: &str, ss: i32, l: &Layout) -> Option<AvatarPic> {
    let png = sys::user_avatar(name)?;
    let (w, h) = png_dims(&png)?;
    if w == 0 || h == 0 || w as u64 * h as u64 > AVATAR_MAX_PX {
        return None;
    }
    let img = image::decode(&png).ok()?;
    drop(png);
    if img.w == 0 || img.h == 0 || img.px.len() < (img.w * img.h) as usize {
        return None;
    }
    Some(AvatarPic {
        sel: circle_avatar(&img, (2 * l.sel_r * ss) as u32),
        big: circle_avatar(&img, (2 * l.av_r * ss) as u32),
    })
}

/// Draw a prepared avatar picture as the disc of radius `r` at (cx, cy):
/// 1:1 when the cached size matches, else a bilinear fit (pressed state).
fn avatar_pic(p: &mut Pen, cx: i32, cy: i32, r: i32, img: &Image) {
    let d = (2 * r * p.s).max(1) as u32;
    let (x, y) = ((cx - r) * p.s, (cy - r) * p.s);
    if img.w == d && img.h == d {
        p.c.blit_image(x, y, d, d, &img.px);
    } else {
        p.c.blit_image_fit(x, y, d, d, &img.px, img.w, img.h, None);
    }
}

fn avatar(p: &mut Pen, cx: i32, cy: i32, r: i32, idx: usize, name: &str, guest: bool, glow: bool, pic: Option<&Image>) {
    let col = if guest { GUEST_COLOR } else { AV_COLORS[idx % AV_COLORS.len()] };
    if glow {
        p.disc_blend(cx, cy, r + 9, 0x33000000 | (col & 0xFFFFFF));
    }
    p.disc(cx, cy, r, col);
    if let Some(img) = pic {
        // The tinted disc stays underneath, so transparent avatar pixels
        // show the account colour rather than the wallpaper.
        avatar_pic(p, cx, cy, r, img);
        return;
    }
    // Uppercase first initial, centered.
    let mut init = String::new();
    if let Some(ch) = name.chars().next() {
        for u in ch.to_uppercase() {
            init.push(u);
        }
    }
    if init.is_empty() {
        init.push('?');
    }
    // Size the initial to ~85% of the radius and place it so its cap height is
    // optically centered: draw_text_px puts the baseline ~0.75·px below the top,
    // and a capital's center sits ~0.39·px below that — so top = cy − 0.39·px.
    let px = r * 85 / 100;
    p.text_c(cx, cy - px * 39 / 100, &init, WHITE, px);
}

fn render_select(p: &mut Pen, l: &Layout, st: &State, dy: i32) {
    // Extra breathing room between the heading block and the avatar row.
    p.text_c(l.cx, l.sel_cy - l.sel_r - 108 + dy, greeting(st), INK, 30);
    p.text_c(l.cx, l.sel_cy - l.sel_r - 70 + dy, tr("greeter.select_user"), MUTED, 14);
    let n = st.users.len();
    for i in 0..n {
        let (acx, acy0) = avatar_pos(l, i, n);
        let acy = acy0 + dy;
        let hovered = st.hover == Hit::Avatar(i as u8);
        let pressed = st.pressed == Hit::Avatar(i as u8) && hovered;
        let r = if pressed { l.sel_r - 2 } else { l.sel_r };
        let focused = st.kbd_focus && st.sel == i;
        let guest = st.users[i].0 == GUEST_UID;
        let pic = st.avatars.get(i).and_then(|a| a.as_ref()).map(|a| &a.sel);
        avatar(p, acx, acy, r, i, display_name(&st.users[i]), guest, hovered || focused, pic);
        if focused {
            // Keyboard focus ring (visible, high-contrast).
            p.ring(acx, acy, l.sel_r + 6, 3, ACCENT);
        }
        let col = if hovered || focused { ACCENT } else { INK };
        p.text_c(acx, acy + l.sel_r + 18, display_name(&st.users[i]), col, 16);
        if guest {
            p.text_c(acx, acy + l.sel_r + 40, tr("greeter.temporary_session"), MUTED, 12);
        }
    }
    if !st.status.is_empty() {
        p.text_c(l.cx, l.sel_cy + l.sel_r + 74 + dy, tr(st.status), st.status_col, 14);
    }
    // Keyboard hint above the power row.
    p.text_c(l.cx, l.power_cy - l.power_r - 44, tr("greeter.keyboard_hint"), FAINT, 12);
}

fn render_password(p: &mut Pen, l: &Layout, st: &State, ic: &Icons, dy: i32) {
    // Back chevron (top-left, fixed — returns to the selector).
    {
        let b = l.back;
        let hovered = st.hover == Hit::Back;
        p.rrect_blend(b.x, b.y, b.w as i32, b.h as i32, b.h as i32 / 2, if hovered { 0xE6FFFFFF } else { FROST });
        let (bx, by) = (b.x + b.w as i32 / 2, b.y + b.h as i32 / 2);
        // The chevron points "back" — leftward in LTR, rightward in RTL.
        let d = if l.rtl { -1 } else { 1 };
        p.line(bx + 3 * d, by - 6, bx - 4 * d, by, 2, INK);
        p.line(bx - 4 * d, by, bx + 3 * d, by + 6, 2, INK);
    }

    let lock = st.lock_remaining(sys::gettime());
    // Wrong-password shake: a damped horizontal wobble of the input row.
    let sx = if st.shake > 0 {
        let t = st.shake as f32;
        (sinf(t * 0.9) * (t / SHAKE_DUR as f32) * 14.0) as i32
    } else {
        0
    };

    // Avatar + name (slide-animated).
    let shown = st.users.get(st.sel).map_or(st.username(), display_name);
    let guest = st.users.get(st.sel).map_or(false, |u| u.0 == GUEST_UID);
    let pic = st.avatars.get(st.sel).and_then(|a| a.as_ref()).map(|a| &a.big);
    avatar(p, l.cx, l.av_cy + dy, l.av_r, st.sel, shown, guest, false, pic);
    p.text_c(l.cx, l.name_y + dy, shown, INK, 22);
    if lock > 0 {
        let m = i18n::trf("greeter.locked", &i18n::fmt().int(lock));
        p.text_c(l.cx, l.sub_y + dy, &m, ERR, 14);
    } else if st.status.is_empty() {
        let prompt = match st.setup {
            1 => tr("greeter.create_password"),
            2 => tr("greeter.confirm_password"),
            _ => tr("greeter.enter_password"),
        };
        p.text_c(l.cx, l.sub_y + dy, prompt, MUTED, 14);
    } else {
        p.text_c(l.cx, l.sub_y + dy, tr(st.status), st.status_col, 14);
    }

    // Password pill (shaken on a wrong attempt; dimmed while locked out).
    let pl = l.pill;
    let plx = pl.x + sx;
    let py = pl.y + dy;
    // Focus glow — accent normally (a soft wider halo), red while shaking / showing
    // an error / locked, then a clean frosted-glass body (no glossy top-sheen line —
    // pure glass, matching the toolkit widgets).
    let err = st.shake > 0 || lock > 0 || (!st.status.is_empty() && st.status_col == ERR);
    let glow = if err { 0x55000000 | (ERR & 0xFFFFFF) } else { 0x3A000000 | (ACCENT & 0xFFFFFF) };
    p.rrect_blend(plx - 4, py - 4, pl.w as i32 + 8, pl.h as i32 + 8, l.pill_r + 4, glow);
    let body = if lock > 0 { 0xC8E6E6EE } else { PILL_BG };
    p.rrect_blend(plx, py, pl.w as i32, pl.h as i32, l.pill_r, body);
    // RTL: lock icon on the right, text grows leftward, submit on the left.
    let lock_cx = if l.rtl { plx + pl.w as i32 - 26 } else { plx + 26 };
    p.icon(&ic.lock, lock_cx, py + pl.h as i32 / 2, 18, FAINT);

    let text_x = if l.rtl { plx + pl.w as i32 - 50 } else { plx + 50 };
    let step = if l.rtl { -13 } else { 13 };
    let dot_cy = py + pl.h as i32 / 2;
    let sign = if l.rtl { -1 } else { 1 };
    let n = st.pass.char_count() as i32;
    // Selected dots sit on an accent band.
    if let Some((s0, s1)) = st.pass.selection() {
        let (a, b) = (pass_caret_x(text_x, step, s0), pass_caret_x(text_x, step, s1));
        let (x0, x1) = (a.min(b), a.max(b));
        p.rrect_blend(x0, dot_cy - 9, (x1 - x0).max(1), 18, 4, 0x55000000 | (ACCENT & 0xFFFFFF));
    }
    let mut dx = text_x + 3 * sign;
    if st.pass.is_empty() {
        if lock == 0 {
            let ph = tr("greeter.password");
            if l.rtl {
                p.text_r(text_x, py + (pl.h as i32 - 16) / 2, ph, FAINT, 16);
            } else {
                p.text(text_x, py + (pl.h as i32 - 16) / 2, ph, FAINT, 16);
            }
        }
    } else {
        for _ in 0..n {
            p.disc(dx, dot_cy, 3, INK);
            dx += step;
        }
    }
    // Blinking caret (focused field, settled, not locked) between the dots.
    if st.blink && st.anim >= ANIM_DUR && lock == 0 && !st.pass.has_selection() {
        let cx = if st.pass.is_empty() { text_x } else { pass_caret_x(text_x, step, st.pass.caret) };
        p.line(cx, dot_cy - 9, cx, dot_cy + 9, 1, ACCENT);
    }

    // Submit arrow (accent on press / hover).
    let sub_hover = st.hover == Hit::Submit;
    let sub_press = st.pressed == Hit::Submit && sub_hover;
    let (abg, atint) = if sub_press {
        (0xF0000000 | (ACCENT & 0xFFFFFF), WHITE)
    } else if sub_hover {
        (0x4D000000 | (ACCENT & 0xFFFFFF), ACCENT)
    } else {
        (0x14000000, INK)
    };
    p.disc_blend(l.arrow_cx + sx, l.arrow_cy + dy, l.arrow_r, abg);
    p.icon(if l.rtl { &ic.arrow_rtl } else { &ic.arrow }, l.arrow_cx + sx, l.arrow_cy + dy, 16, atint);

    // Remember me.
    let rm = l.remember;
    let rm_hover = st.hover == Hit::Remember;
    // Centre [toggle + gap + label] in the row; the toggle leads (left in LTR,
    // right in RTL).
    let label = tr("greeter.remember");
    let tw = p.measure(label, 14) / p.s;
    let total = 22 + 8 + tw;
    let left = rm.x + (rm.w as i32 - total) / 2;
    let box_cx = if l.rtl { left + total - 11 } else { left + 11 };
    let box_cy = rm.y + rm.h as i32 / 2 + dy;
    if st.remember {
        p.disc(box_cx, box_cy, 10, ACCENT);
        p.icon(&ic.check, box_cx, box_cy, 16, WHITE);
    } else {
        p.ring(box_cx, box_cy, 9, 2, if rm_hover { ACCENT } else { MUTED });
    }
    if l.rtl {
        p.text_r(box_cx - 19, box_cy - 8, label, INK, 14);
    } else {
        p.text(box_cx + 19, box_cy - 8, label, INK, 14);
    }
}

/// Authenticate. On success start the hand-off spinner (the loop exits when it
/// finishes); on failure shake the field and count toward a temporary lockout.
fn submit(st: &mut State) {
    let now = sys::gettime();
    if st.lock_remaining(now) > 0 || st.logging_in >= 0 {
        return; // locked out, or already signing in
    }
    if st.setup != 0 {
        submit_setup(st);
        return;
    }
    let rc = sys::login(st.username().as_bytes(), st.pass.value().as_bytes());
    if rc == LOGIN_SETUP_REQUIRED {
        // Fresh account (e.g. root on first boot): create a password first.
        st.setup = 1;
        st.pass.clear();
        st.status = "";
        return;
    }
    if rc >= 0 {
        sys::debug(b"[greeter] login ok");
        st.logging_in = 0; // begin the success spinner; the loop exits at the end
        return;
    }
    // Wrong password: clear it, shake, and after a few tries lock out for a while.
    st.pass.clear();
    st.shake = SHAKE_DUR;
    st.fails += 1;
    if st.fails >= LOCK_FAILS {
        st.fails = 0;
        st.lock_until = now + LOCK_SECS;
        st.status = "";
    } else {
        st.status = "greeter.incorrect";
    }
    st.status_col = ERR;
}

/// The two-step "create a password" flow (`State::setup`): enter, confirm,
/// then set it in the kernel and sign in with it.
fn submit_setup(st: &mut State) {
    if st.setup == 1 {
        if st.pass.char_count() < MIN_PASSWORD_LEN {
            st.status = "greeter.too_short";
            st.status_col = ERR;
            st.shake = SHAKE_DUR;
            st.pass.clear();
            return;
        }
        st.setup_first = String::from(st.pass.value());
        st.pass.clear();
        st.setup = 2;
        st.status = "";
        return;
    }
    if st.pass.value() != st.setup_first {
        st.status = "greeter.mismatch";
        st.status_col = ERR;
        st.shake = SHAKE_DUR;
        st.pass.clear();
        st.setup_first.clear();
        st.setup = 1;
        return;
    }
    let user = String::from(st.username());
    if sys::set_initial_password(user.as_bytes(), st.pass.value().as_bytes()) < 0
        || sys::login(user.as_bytes(), st.pass.value().as_bytes()) < 0
    {
        st.status = "greeter.set_failed";
        st.status_col = ERR;
        st.pass.clear();
        st.setup_first.clear();
        st.setup = 1;
        return;
    }
    st.pass.clear();
    st.setup_first.clear();
    st.setup = 0;
    sys::debug(b"[greeter] initial password set; login ok");
    st.logging_in = 0;
}

/// The masked password editor.
fn pass_field() -> widget::LineEdit {
    let mut e = widget::LineEdit::new().max_bytes(256);
    e.mask = true;
    e
}

/// X of the caret before dot `i` (dots `step` px apart from `text_x`).
fn pass_caret_x(text_x: i32, step: i32, i: usize) -> i32 {
    let sign = step.signum();
    text_x + 3 * sign - step / 2 + i as i32 * step
}

/// A click in the password pill: the caret goes between the nearest dots
/// (a double click selects everything).
/// The password dot boundary nearest window x `x` (0..=char count).
fn pass_index(st: &State, l: &Layout, x: i32) -> usize {
    let pl = l.pill;
    let text_x = if l.rtl { pl.x + pl.w as i32 - 50 } else { pl.x + 50 };
    let step = if l.rtl { -13 } else { 13 };
    let base = pass_caret_x(text_x, step, 0);
    let rel = (x - base) * step.signum();
    ((rel + 6).div_euclid(13)).clamp(0, st.pass.char_count() as i32) as usize
}

/// A press in the password pill: one click places the caret and arms a drag
/// selection; a double / triple click selects everything (a masked field has
/// no visible words).
fn pass_click(st: &mut State, l: &Layout, x: i32) {
    let i = pass_index(st, l, x);
    let now = sys::vdso_uptime_ms();
    let double = now - st.pass_click < 450;
    st.pass_click = now;
    if double {
        st.pass.select_all();
        st.pass_drag = false;
    } else {
        st.pass.set_caret(i, false);
        st.pass_drag = true;
    }
}

/// The top-bar clock in the UI locale (local time, 12/24 h per desktop.conf).
fn fmt_clock(secs: i64, tz_min: i32, h24: bool) -> String {
    let d = i18n::DateTime::from_unix(secs + tz_min as i64 * 60);
    let f = i18n::fmt();
    alloc::format!("{}  {}", f.date_medium(&d), f.time(d.hour, d.minute, h24))
}
/// Esc: from the password screen back to the user selector.
fn key_escape(st: &mut State) -> bool {
    if st.mode != Mode::Password {
        return false;
    }
    st.mode = Mode::Select;
    st.pass.clear();
    st.setup = 0;
    st.setup_first.clear();
    st.status = "";
    st.animate_in();
    true
}

/// Move the selector focus one avatar visually left (-1) or right (+1).
fn move_focus(st: &mut State, l: &Layout, visual: i32) {
    let n = st.users.len();
    if n == 0 {
        return;
    }
    let step = if l.rtl { -visual } else { visual };
    st.sel = ((st.sel as i32 + step).rem_euclid(n as i32)) as usize;
    st.kbd_focus = true;
}

/// One key byte from the window server. Returns true if the screen changed.
fn handle_key(st: &mut State, l: &Layout, b: u8) -> bool {
    // Escape sequences (ESC [ … final): arrows never reach the password.
    match st.esc {
        1 => {
            if b == b'[' {
                st.esc = 2;
                if st.mode == Mode::Password {
                    // A CSI sequence: the password editor decodes it.
                    st.pass.key_byte(0x1b);
                    st.pass.key_byte(b'[');
                }
                return false;
            }
            st.esc = 0;
            let changed = key_escape(st);
            return handle_key(st, l, b) || changed;
        }
        2 => {
            if st.mode == Mode::Password {
                // Arrows / Home / End / Delete (with Shift / Ctrl) edit.
                let locked = st.lock_remaining(sys::gettime()) > 0;
                let r = if locked { widget::EditResult::Ignored } else { st.pass.key_byte(b) };
                if !(b.is_ascii_digit() || b == b';') {
                    st.esc = 0;
                }
                return r.handled() && st.esc == 0;
            }
            if b.is_ascii_digit() || b == b';' {
                return false;
            }
            st.esc = 0;
            if st.mode == Mode::Select {
                match b {
                    b'C' => move_focus(st, l, 1),
                    b'D' => move_focus(st, l, -1),
                    b'A' | b'B' => st.kbd_focus = true,
                    _ => return false,
                }
                return true;
            }
            return false;
        }
        _ => {}
    }
    match st.mode {
        Mode::Select => match b {
            0x1b => {
                st.esc = 1;
                false
            }
            b'\t' => {
                // Tab follows reading order.
                move_focus(st, l, if l.rtl { -1 } else { 1 });
                true
            }
            b'\n' | b'\r' | b' ' => {
                // Choose the focused user.
                let i = st.sel.min(st.users.len().saturating_sub(1));
                activate(st, Hit::Avatar(i as u8));
                true
            }
            _ => false,
        },
        Mode::Password => match b {
            0x1b => {
                st.esc = 1;
                false
            }
            b'\n' | b'\r' => {
                submit(st);
                true
            }
            _ => {
                if st.lock_remaining(sys::gettime()) > 0 {
                    return false;
                }
                // Typing, Backspace, Ctrl+A / Ctrl+W / Ctrl+V… (UTF-8 one byte
                // at a time; never Ctrl+C / Ctrl+X: the editor is masked).
                let r = st.pass.key_byte(b);
                if r.changed() {
                    st.status = "";
                }
                r.handled()
            }
        },
    }
}

/// Handle a click release on `target` (mouse went down and up on the same hit).
fn activate(st: &mut State, target: Hit) {
    match target {
        Hit::Power(0) => sys::power(0), // shut down (does not return)
        Hit::Power(1) => sys::power(1), // reboot (does not return)
        Hit::Power(_) => st.sleeping = true, // Sleep: blank the screen until input
        Hit::Lang => {
            // Cycle the UI language for this screen (the main loop rebuilds the
            // layout when the direction flips).
            i18n::set_locale(i18n::locale().next());
            st.clock = fmt_clock(sys::gettime(), st.tz_min, st.clock_24h);
            st.animate_in();
        }
        Hit::Avatar(i) if st.users.get(i as usize).map_or(false, |u| u.0 == GUEST_UID) => {
            // Guest: no password — the kernel opens a temporary session with
            // a fresh, empty home that is wiped when the session ends.
            let rc = sys::guest_login();
            sys::debug(alloc::format!("[greeter] guest_login rc={}", rc).as_bytes());
            if rc >= 0 {
                sys::debug(b"[greeter] guest session opened");
                st.sel = i as usize;
                st.status = "";
                st.logging_in = 0;
            } else {
                st.status = if rc == -1 { "greeter.session_locked" } else { "greeter.guest_unavailable" };
                st.status_col = ERR;
            }
        }
        Hit::Avatar(i) => {
            st.sel = i as usize;
            st.pass.clear();
            st.setup = 0;
            st.setup_first.clear();
            st.status = "";
            st.mode = Mode::Password;
            st.animate_in();
        }
        Hit::Back => {
            st.pass.clear();
            st.setup = 0;
            st.setup_first.clear();
            st.status = "";
            st.mode = Mode::Select;
            st.animate_in();
        }
        Hit::Submit => submit(st),
        Hit::Remember => st.remember = !st.remember,
        Hit::Pill | Hit::None => {}
    }
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    sys::debug(b"[greeter] starting (full-screen login)");

    let fb = match sys::fb_info() {
        Some(i) if i.width > 0 && i.height > 0 => i,
        _ => {
            sys::debug(b"[greeter] no framebuffer info");
            return 1;
        }
    };
    let (w, h) = (fb.width, fb.height);

    let shm = sys::shm_create((w * h * 4) as usize);
    if shm <= 0 {
        return 1;
    }
    let map = match sys::shm_attach(shm as u64) {
        Some(m) => m,
        None => return 1,
    };
    let shm_px = unsafe { core::slice::from_raw_parts_mut(map.ptr as *mut u32, (w * h) as usize) };

    // R3: resolve the display server to a capability endpoint handle (preferred) and
    // keep its pid as a legacy fallback. All sends go through `sys::display_send`,
    // which uses the handle when available (send-to-handle) — proving a real GUI
    // client driving the compositor over the R3 handle path, not the hardcoded ACL.
    let dh = sys::connect_display();
    let mut server = 0u64;
    if dh <= 0 {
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
    }
    sys::debug(if dh > 0 { b"[greeter] display via R3 endpoint handle" } else { b"[greeter] display via legacy pid" });
    let reg = wsproto::register(w as u16, h as u16, w as u16, shm as u64, b"Login");
    sys::display_send(dh, server, reg.as_slice());

    let mut window_id = 0u32;
    let mut buf = [0u8; 64];
    for _ in 0..3000 {
        let (n, _from) = sys::msgrecv_from_server(&mut buf);
        if n > 0 && wsproto::tag(&buf[..n]) == wsproto::REGISTERED {
            window_id = wsproto::parse_window_id(&buf[..n]);
            break;
        }
        sys::sleep(1);
    }

    // Two 2× buffers (canvas + cached background) must fit the heap, so the 2×
    // path is used only up to ~3.5M output px (e.g. 1024×768); larger → 1×.
    const SS_BUDGET_PX: u64 = 3_500_000;
    let ss: i32 = if (w as u64 * 2) * (h as u64 * 2) <= SS_BUDGET_PX { 2 } else { 1 };
    sys::debug(if ss == 2 { b"[greeter] rendering at 2x supersampling" } else { b"[greeter] rendering at 1x" });

    sys::debug(if ss == 2 { b"[greeter] rendering at 2x supersampling load font" } else { b"[greeter] rendering at 1x" });
    let mut canvas = Canvas::new(w * ss as u32, h * ss as u32);
    if let Some(f) = sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0").and_then(ttf::Ttf::load_owned) {
        canvas.set_ttf(f);
    }
    // Arabic (and future script) fallback faces for translated strings / names.
    canvas.load_fallback_fonts();
    let dcfg = mikro_gui::desktop_config::DesktopConfig::load();
    i18n::set_locale_id(dcfg.locale);
    let icons = load_icons();

    sys::debug(if ss == 2 { b"[greeter] rendering at 2x supersampling load image" } else { b"[greeter] rendering at 1x" });
    // Dedicated login background (decoded once into the cached backdrop).
    let t0 = sys::vdso_uptime_ms();
    let raw = sys::read_file_all(b"/etc/system/assets/login.jpg\0");
    let t1 = sys::vdso_uptime_ms();
    let wallpaper = raw.and_then(|b| image::decode(&b).ok());
    let t2 = sys::vdso_uptime_ms();
    sys::debug(alloc::format!("[greeter] TIMING read={}ms decode={}ms", t1 - t0, t2 - t1).as_bytes());

    // Enumerate accounts for the user selector.
    let mut users = sys::list_users();
    if users.is_empty() {
        users.push((0, String::from("root")));
    }
    users.push((GUEST_UID, String::from(GUEST_NAME)));
        sys::debug(if ss == 2 { b"[greeter] rendering at 2x supersampling load layout" } else { b"[greeter] rendering at 1x" });

    let mut l = layout(w as i32, h as i32);
    let mut st = State {
        // Always open on the user selector first (even with a single account),
        // matching the reference design.
        mode: Mode::Select,
        users,
        avatars: Vec::new(),
        sel: 0,
        pass: pass_field(),
        remember: false,
        status: "",
        status_col: MUTED,
        clock: fmt_clock(sys::gettime(), dcfg.tz_offset_min, dcfg.clock_24h),
        mouse: (-1, -1),
        pass_click: i64::MIN / 2,
        pass_drag: false,
        hover: Hit::None,
        pressed: Hit::None,
        blink: true,
        sleeping: false,
        anim: 0,
        shake: 0,
        fails: 0,
        lock_until: 0,
        logging_in: -1,
        setup: 0,
        setup_first: String::new(),
        kbd_focus: false,
        esc: 0,
        esc_age: 0,
        tz_min: dcfg.tz_offset_min,
        clock_24h: dcfg.clock_24h,
    };

    sys::debug(if ss == 2 { b"[greeter] rendering at 2x supersampling render_bg" } else { b"[greeter] rendering at 1x" });

    // Compose the static backdrop ONCE and snapshot it; foreground frames just
    // restore this instead of re-upscaling the wallpaper (the slow part).
    render_bg(&mut canvas, ss, &l, wallpaper.as_ref());
    let mut bg: Vec<u32> = Vec::new();
    canvas.capture_buf(&mut bg);
    drop(wallpaper); // the composed result is cached in `bg`; free the source image

    // Account pictures: decoded once, after the wallpaper's buffers are freed.
    st.avatars = st
        .users
        .iter()
        .map(|u| if u.0 == GUEST_UID { None } else { load_avatar(&u.1, ss, &l) })
        .collect();

    let (fw, fh) = (w * ss as u32, h * ss as u32);
    let mut dim_baked = false; // the dimmed sign-in backdrop is baked into `bg` once
    let mut present = |canvas: &mut Canvas, l: &Layout, st: &State, icons: &Icons| {
        if st.sleeping {
            canvas.clear(0x05070C);
        } else if st.logging_in >= 0 {
            // Bake the dim wash into `bg` once, then each spinner frame only
            // restores it + redraws the small arc — no per-frame full-screen blend.
            if !dim_baked {
                canvas.restore_buf(&bg);
                canvas.fill_round_rect_blend(0, 0, fw, fh, 0, 0xD2F2F0F8);
                canvas.capture_buf(&mut bg);
                dim_baked = true;
            }
            canvas.restore_buf(&bg);
            render_spinner(canvas, ss, l, st);
        } else {
            canvas.restore_buf(&bg);
            render_fg(canvas, ss, l, st, icons);
        }
        // Diff-resolve: write only the changed rows into the shared surface and
        // return their span — the caret blink and the login spinner then commit
        // a few rows instead of the whole 1024×768 screen every frame.
        canvas.resolve_downsample_diff(ss as u32, shm_px, w)
    };

    let _ = present(&mut canvas, &l, &st, &icons);
    // First commit is always the full screen (nothing shown yet).
    sys::display_send(dh, server, wsproto::commit(window_id, 0, 0, w as u16, h as u16).as_slice());

    sys::debug(b"[greeter] entering main loop");
    let mut tick = 0u32;
    let mut pointer = sys::PointerShape::new();
    loop {
        let mut dirty = false;
        loop {
            let (n, _from) = sys::msgrecv_from_server(&mut buf);
            if n == 0 {
                break;
            }
            let tag = wsproto::tag(&buf[..n]);
            // While "asleep" the screen is blanked; the next key or click wakes it
            // (mouse moves are ignored so stray jitter doesn't wake it).
            if st.sleeping {
                let wake = tag == wsproto::KEY
                    || (tag == wsproto::MOUSE && {
                        let (kind, _w, _x, _y, _b) = wsproto::parse_mouse(&buf[..n]);
                        kind == wsproto::MOUSE_PRESS
                    });
                if wake {
                    st.sleeping = false;
                    dirty = true;
                }
                continue;
            }
            // Signing in: ignore all input until the spinner finishes / we exit.
            if st.logging_in >= 0 {
                continue;
            }
            match tag {
                wsproto::KEY => {
                    let (_wid, bytes) = wsproto::parse_key(&buf[..n]);
                    for &b in bytes {
                        if handle_key(&mut st, &l, b) {
                            dirty = true;
                        }
                    }
                    st.esc_age = 0;
                }
                wsproto::MOUSE => {
                    let (kind, _wid, mx, my, btn) = wsproto::parse_mouse(&buf[..n]);
                    let (x, y) = (mx as i32, my as i32);
                    st.mouse = (x, y);
                    let over = hit_test(&l, &st, x, y);
                    // I-beam over the password field, the arrow elsewhere.
                    pointer.text_if(server, window_id, over == Hit::Pill && st.mode == Mode::Password);
                    match kind {
                        wsproto::MOUSE_MOVE => {
                            // Dragging in the pill extends the selection (even
                            // when the pointer leaves it).
                            if st.pass_drag {
                                if btn & wsproto::MOUSE_LEFT != 0 && st.mode == Mode::Password {
                                    let i = pass_index(&st, &l, x);
                                    if i != st.pass.caret {
                                        st.pass.set_caret(i, true);
                                        st.blink = true;
                                        dirty = true;
                                    }
                                } else {
                                    st.pass_drag = false;
                                }
                            }
                            if st.hover != over {
                                st.hover = over;
                                dirty = true;
                            }
                        }
                        wsproto::MOUSE_PRESS => {
                            st.hover = over;
                            st.pressed = over;
                            if over == Hit::Pill && st.mode == Mode::Password {
                                pass_click(&mut st, &l, x);
                            }
                            dirty = true;
                        }
                        wsproto::MOUSE_RELEASE => {
                            st.pass_drag = false;
                            let target = hit_test(&l, &st, x, y);
                            if st.pressed != Hit::None && st.pressed == target {
                                activate(&mut st, target);
                                if target == Hit::Lang && l.rtl != i18n::is_rtl() {
                                    // Direction flipped: rebuild the mirrored layout.
                                    l = layout(w as i32, h as i32);
                                }
                            }
                            st.pressed = Hit::None;
                            st.hover = target;
                            dirty = true;
                        }
                        _ => {}
                    }
                }
                wsproto::CLOSEREQ => {}
                _ => {}
            }
        }

        tick = tick.wrapping_add(1);
        // A lone ESC (no `[` followed within a few loop ticks — the window
        // server may deliver an arrow's bytes as separate messages) = Esc.
        if st.esc == 1 {
            st.esc_age = st.esc_age.saturating_add(1);
            if st.esc_age >= 4 {
                st.esc = 0;
                if key_escape(&mut st) {
                    dirty = true;
                }
            }
        }
        let now = sys::gettime();
        // Lockout expiry: clear the lock + message when the timer elapses.
        if st.lock_until != 0 && now >= st.lock_until {
            st.lock_until = 0;
            st.status = "";
            dirty = true;
        }
        // Once-a-second work: rebuild the clock; refresh the lockout countdown.
        if tick % 100 == 0 {
            let c = fmt_clock(now, st.tz_min, st.clock_24h);
            if c != st.clock {
                st.clock = c;
                dirty = true;
            }
            if st.lock_remaining(now) > 0 {
                dirty = true;
            }
        }
        // Entrance slide animation.
        if !st.sleeping && st.logging_in < 0 && st.anim < ANIM_DUR {
            st.anim += 1;
            dirty = true;
        }
        // Wrong-password shake decay.
        if st.shake > 0 {
            st.shake -= 1;
            dirty = true;
        }
        // Caret blink (~twice a second at the 100 Hz loop rate).
        if !st.sleeping && st.logging_in < 0 && st.mode == Mode::Password && tick % BLINK_TICKS == 0 {
            st.blink = !st.blink;
            dirty = true;
        }
        // Success spinner → hand off to the desktop when it finishes.
        if st.logging_in >= 0 {
            st.logging_in += 1;
            dirty = true;
            if st.logging_in >= LOGIN_SPINNER {
                sys::exit(0);
            }
        }

        if dirty {
            // Commit only the changed row span; identical frames commit nothing.
            if let Some((y0, y1)) = present(&mut canvas, &l, &st, &icons) {
                sys::display_send(dh, server, wsproto::commit(window_id, 0, y0 as u16, w as u16, (y1 - y0) as u16).as_slice());
            }
        }
        sys::sleep(1);
    }
}
