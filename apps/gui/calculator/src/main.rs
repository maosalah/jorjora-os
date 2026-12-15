//! MikroOS Calculator — a standalone Ring-3 window-server client. A glassy,
//! light-themed calculator: a frosted display and colored buttons (neutral
//! digits, accent operators, a prominent equals). It renders into a shared
//! surface at REAL 2× supersampling (drawn into a 2× offscreen canvas, then
//! box-downsampled into the 1× shared surface) and handles mouse + keyboard.
//! Strings are localized (`calc.*`) and text follows the system text size
//! (capped so it always fits its key). The window is fixed-size (the
//! compositor marks it so); a RESIZE just re-commits the full frame.

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

pub const GUI_HEAP_SIZE: usize = 6 * 1024 * 1024;

use mikro_gui::sys;
#[path = "../../src/rt.rs"]
mod rt;
use mikro_gui::ttf;
use mikro_gui::canvas;
use mikro_gui::i18n::tr;
use mikro_gui::widget;
use mikro_gui::widget::tpx;
use mikro_gui::wsproto;

use alloc::string::String;
use alloc::vec::Vec;
use canvas::Canvas;
use widget::Rect;

// Client content size (the compositor adds the title bar). 2× supersampled.
const W: u32 = 300;
const H: u32 = 430;
const SS: i32 = 2;

// ── Palette (light glassy theme) ─────────────────────────────────────────────
const BG_TOP: (u8, u8, u8) = (0xF4, 0xF5, 0xF9);
const BG_BOT: (u8, u8, u8) = (0xE9, 0xEA, 0xF1);
#[allow(non_snake_case)]
fn INK() -> u32 { mikro_gui::apptheme::pick(0x23252F, 0xEDEFF5) } // primary text
#[allow(non_snake_case)]
fn MUTED() -> u32 { mikro_gui::apptheme::pick(0x8A8D9E, 0x9EA2B3) } // secondary
#[allow(non_snake_case)]
fn ACCENT() -> u32 { mikro_gui::design::color::accent() } // operators / equals
#[allow(non_snake_case)]
fn ACCENT_DK() -> u32 { mikro_gui::design::mix(mikro_gui::design::color::accent(), 0x000000, 40) }
const WHITE: u32 = 0xFFFFFF;

#[allow(non_snake_case)]
fn DISPLAY_GLASS() -> u32 { mikro_gui::apptheme::pick(0xE8FFFFFF, 0xD0262A35) } // frosted display panel
#[allow(non_snake_case)]
fn KEY_DIGIT() -> u32 { mikro_gui::apptheme::pick(0xF0FFFFFF, 0xD8323644) } // frosted white digit key
#[allow(non_snake_case)]
fn KEY_FUNC() -> u32 { mikro_gui::apptheme::pick(0xE6DDE0EA, 0xD84A4F60) } // light-gray function key (AC, +/-, %)

// ── Button model ─────────────────────────────────────────────────────────────
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Digit(u8),
    Decimal,
    Op(u8), // b'+', b'-', b'*', b'/'
    Equals,
    Clear,
    Sign,
    Percent,
    Back,
}

struct Btn {
    rect: Rect,
    kind: Kind,
    label: &'static str,
}

impl Btn {
    /// The key's caption (AC follows the live UI language).
    fn caption(&self) -> &'static str {
        if self.kind == Kind::Clear { tr("calc.clear") } else { self.label }
    }
}

/// Build the 4-column grid (display reserved at the top). Recomputed each frame
/// so it tracks the content size.
fn layout() -> Vec<Btn> {
    let pad = 16i32;
    let gap = 10i32;
    let disp_h = 96i32;
    let cols = 4i32;
    let cw = (W as i32 - 2 * pad - (cols - 1) * gap) / cols;
    let top = pad + disp_h + 14;
    let rows = 5i32;
    let rh = (H as i32 - top - pad - (rows - 1) * gap) / rows;
    let cellx = |c: i32| pad + c * (cw + gap);
    let celly = |r: i32| top + r * (rh + gap);

    // (label, kind, col, row, wide?)
    let spec: &[(&str, Kind, i32, i32, bool)] = &[
        ("", Kind::Clear, 0, 0, false), // localized at draw time
        ("+/-", Kind::Sign, 1, 0, false),
        ("%", Kind::Percent, 2, 0, false),
        ("÷", Kind::Op(b'/'), 3, 0, false),
        ("7", Kind::Digit(7), 0, 1, false),
        ("8", Kind::Digit(8), 1, 1, false),
        ("9", Kind::Digit(9), 2, 1, false),
        ("×", Kind::Op(b'*'), 3, 1, false),
        ("4", Kind::Digit(4), 0, 2, false),
        ("5", Kind::Digit(5), 1, 2, false),
        ("6", Kind::Digit(6), 2, 2, false),
        ("−", Kind::Op(b'-'), 3, 2, false),
        ("1", Kind::Digit(1), 0, 3, false),
        ("2", Kind::Digit(2), 1, 3, false),
        ("3", Kind::Digit(3), 2, 3, false),
        ("+", Kind::Op(b'+'), 3, 3, false),
        ("0", Kind::Digit(0), 0, 4, true),
        (".", Kind::Decimal, 2, 4, false),
        ("=", Kind::Equals, 3, 4, false),
    ];
    let mut v = Vec::new();
    for &(label, kind, c, r, wide) in spec {
        let x = cellx(c);
        let w = if wide { (cw * 2 + gap) as u32 } else { cw as u32 };
        v.push(Btn { rect: Rect::new(x, celly(r), w, rh as u32), kind, label });
    }
    v
}

// ── Calculator state machine (f64) ───────────────────────────────────────────
struct Calc {
    entry: String,      // the number currently being typed
    acc: f64,           // accumulated left-hand value
    op: Option<u8>,     // pending operator
    fresh: bool,        // next digit starts a new entry
    expr: String,       // small secondary line (e.g. "12 +")
    error: bool,
}

impl Calc {
    fn new() -> Self {
        Calc { entry: String::from("0"), acc: 0.0, op: None, fresh: true, expr: String::new(), error: false }
    }
    fn cur(&self) -> f64 {
        self.entry.parse::<f64>().unwrap_or(0.0)
    }
    fn input_digit(&mut self, d: u8) {
        if self.error {
            self.clear();
        }
        if self.fresh {
            self.entry.clear();
            self.fresh = false;
        }
        if self.entry == "0" {
            self.entry.clear();
        }
        if self.entry.chars().filter(|c| c.is_ascii_digit()).count() < 12 {
            self.entry.push((b'0' + d) as char);
        }
        if self.entry.is_empty() {
            self.entry.push('0');
        }
    }
    fn input_decimal(&mut self) {
        if self.error {
            self.clear();
        }
        if self.fresh {
            self.entry = String::from("0");
            self.fresh = false;
        }
        if !self.entry.contains('.') {
            self.entry.push('.');
        }
    }
    /// Show a computed value, or enter the error state when it can't be shown.
    fn set_entry(&mut self, v: Option<String>) {
        match v {
            Some(s) => self.entry = s,
            None => {
                self.error = true;
                self.entry = String::from("0");
            }
        }
    }
    fn set_op(&mut self, op: u8) {
        if self.error {
            return;
        }
        if self.op.is_some() && !self.fresh {
            self.eval();
            if self.error {
                return;
            }
        } else {
            self.acc = self.cur();
        }
        self.op = Some(op);
        self.fresh = true;
        self.expr = fmt_num(self.acc).unwrap_or_default();
        self.expr.push(' ');
        self.expr.push(op_char(op));
    }
    fn eval(&mut self) {
        if let Some(op) = self.op {
            let rhs = self.cur();
            let r = match op {
                b'+' => self.acc + rhs,
                b'-' => self.acc - rhs,
                b'*' => self.acc * rhs,
                _ => {
                    if rhs == 0.0 {
                        self.error = true;
                        self.entry = String::from("0");
                        self.op = None;
                        self.expr.clear();
                        return;
                    }
                    self.acc / rhs
                }
            };
            self.acc = r;
            self.set_entry(fmt_num(r));
            self.op = None;
            self.fresh = true;
            self.expr.clear();
        }
    }
    fn sign(&mut self) {
        if self.error || self.entry == "0" {
            return;
        }
        if let Some(s) = self.entry.strip_prefix('-') {
            self.entry = String::from(s);
        } else {
            let mut s = String::from("-");
            s.push_str(&self.entry);
            self.entry = s;
        }
    }
    fn percent(&mut self) {
        if self.error {
            return;
        }
        self.set_entry(fmt_num(self.cur() / 100.0));
        self.fresh = false;
    }
    fn back(&mut self) {
        if self.error {
            self.clear();
            return;
        }
        if self.fresh {
            return;
        }
        self.entry.pop();
        if self.entry.is_empty() || self.entry == "-" {
            self.entry = String::from("0");
            self.fresh = true;
        }
    }
    fn clear(&mut self) {
        *self = Calc::new();
    }
}

/// LEFT-TO-RIGHT MARK: pins a neutral-only string (digits, operators) to LTR.
const LRM: &str = "\u{200E}";

fn op_char(op: u8) -> char {
    match op {
        b'+' => '+',
        b'-' => '−',
        b'*' => '×',
        _ => '÷',
    }
}

/// Format an f64 for the display: trims trailing zeros, caps magnitude (None =
/// not displayable → the error state). Uses only basic float ops (no
/// `abs`/`trunc`/`is_finite` — those aren't in `core`).
fn fmt_num(x: f64) -> Option<String> {
    if x != x {
        return None; // NaN
    }
    let neg = x < 0.0;
    let a = if neg { -x } else { x }; // manual abs
    if a >= 1e15 {
        return None; // too large / infinite for this formatter
    }
    let ip = a as u64;
    let mut s = String::new();
    if neg && (ip != 0 || a - ip as f64 > 0.0) {
        s.push('-');
    }
    push_u64(&mut s, ip);
    let mut frac = a - ip as f64;
    if frac > 0.0 {
        let mut fs = String::new();
        for _ in 0..9 {
            frac *= 10.0;
            let d = frac as u32;
            fs.push((b'0' + d as u8) as char);
            frac -= d as f64;
            if frac <= 0.0 {
                break;
            }
        }
        while fs.ends_with('0') {
            fs.pop();
        }
        if !fs.is_empty() {
            s.push('.');
            s.push_str(&fs);
        }
    }
    Some(s)
}
fn push_u64(s: &mut String, mut v: u64) {
    if v == 0 {
        s.push('0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = 0;
    while v > 0 {
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        i += 1;
    }
    while i > 0 {
        i -= 1;
        s.push(buf[i] as char);
    }
}

// ── Scaled drawing pen (1× logical → 2× device) ──────────────────────────────
struct Pen<'a> {
    c: &'a mut Canvas,
    s: i32,
}
impl<'a> Pen<'a> {
    fn rrect_blend(&mut self, x: i32, y: i32, w: u32, h: u32, r: u32, argb: u32) {
        self.c.fill_round_rect_blend(x * self.s, y * self.s, w * self.s as u32, h * self.s as u32, r * self.s as u32, argb);
    }
    fn measure(&mut self, t: &str, px: u32) -> i32 {
        self.c.measure_text_px(t, px * self.s as u32)
    }
    fn text_r(&mut self, rx: i32, y: i32, t: &str, col: u32, px: u32) {
        let w = self.measure(t, px);
        self.c.draw_text_px(rx * self.s - w, y * self.s, t, col, px * self.s as u32);
    }
    fn text_c(&mut self, cx: i32, y: i32, t: &str, col: u32, px: u32) {
        let w = self.measure(t, px);
        self.c.draw_text_px(cx * self.s - w / 2, y * self.s, t, col, px * self.s as u32);
    }
}

/// Colors for a button: (background argb, text color), given press state.
fn key_style(kind: Kind, pressed: bool) -> (u32, u32) {
    match kind {
        Kind::Op(_) => {
            if pressed {
                (ACCENT_DK(), WHITE)
            } else {
                (0xE6000000 | (ACCENT() & 0xFFFFFF), WHITE)
            }
        }
        Kind::Equals => {
            if pressed {
                (ACCENT_DK(), WHITE)
            } else {
                (0xFF000000 | (ACCENT() & 0xFFFFFF), WHITE)
            }
        }
        Kind::Clear | Kind::Sign | Kind::Percent => {
            (if pressed { 0xFFD2D4DE } else { KEY_FUNC() }, INK())
        }
        _ => (if pressed { 0xFFE2E4EC } else { KEY_DIGIT() }, INK()),
    }
}

fn render(c: &mut Canvas, btns: &[Btn], calc: &Calc, pressed: usize) {
    let mut p = Pen { c, s: SS };
    // Backdrop gradient.
    p.c.gradient_v(0, 0, (W as i32 * SS) as u32, (H as i32 * SS) as u32, BG_TOP, BG_BOT);

    // Frosted display panel.
    let pad = 16;
    p.rrect_blend(pad, pad, W - 2 * pad as u32, 96, 16, DISPLAY_GLASS()); // clean glass, no sheen
    // Secondary expression line (small, top-right) + main value (large, right).
    // Both stay left-to-right in every locale (LRM: an RTL UI would otherwise
    // reorder "12 ×" into "× 12"); the display is right-aligned regardless.
    if !calc.expr.is_empty() {
        let e = String::from(LRM) + &calc.expr;
        p.text_r(W as i32 - pad - 16, pad + 14, &e, MUTED(), tpx(15).min(22));
    }
    let val = if calc.error { String::from(tr("calc.error")) } else { String::from(LRM) + &calc.entry };
    let val = val.as_str();
    // The largest value font (following the text size) that fits the panel.
    let avail = (W as i32 - 2 * pad - 32) * SS;
    let mut vpx = tpx(40).min(48);
    while vpx > 14 && p.measure(val, vpx) > avail {
        vpx -= 2;
    }
    p.text_r(W as i32 - pad - 16, pad + 86 - vpx as i32, val, INK(), vpx);

    // Buttons.
    for (i, b) in btns.iter().enumerate() {
        let (bg, fg) = key_style(b.kind, i == pressed);
        p.rrect_blend(b.rect.x, b.rect.y, b.rect.w, b.rect.h, b.rect.h / 2, bg); // clean keys, no sheen
        let cx = b.rect.x + b.rect.w as i32 / 2;
        let px = tpx(24).min(b.rect.h.saturating_sub(10)).max(12);
        p.text_c(cx, b.rect.y + (b.rect.h as i32 - px as i32) / 2, b.caption(), fg, px);
    }
}

fn act(calc: &mut Calc, kind: Kind) {
    match kind {
        Kind::Digit(d) => calc.input_digit(d),
        Kind::Decimal => calc.input_decimal(),
        Kind::Op(o) => calc.set_op(o),
        Kind::Equals => calc.eval(),
        Kind::Clear => calc.clear(),
        Kind::Sign => calc.sign(),
        Kind::Percent => calc.percent(),
        Kind::Back => calc.back(),
    }
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    mikro_gui::apptheme::init();
    // At 200 % the window is twice the size; the 2x canvas then maps 1:1.
    let u = mikro_gui::apptheme::ui_scale() as u32;
    let (pw, ph) = (W * u, H * u);
    sys::debug(b"[calculator] starting");

    let shm = sys::shm_create((pw * ph * 4) as usize);
    if shm <= 0 {
        return 1;
    }
    let map = match sys::shm_attach(shm as u64) {
        Some(m) => m,
        None => return 1,
    };
    let shm_px = unsafe { core::slice::from_raw_parts_mut(map.ptr as *mut u32, (pw * ph) as usize) };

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
    let reg = wsproto::register(pw as u16, ph as u16, pw as u16, shm as u64, b"Calculator");
    sys::display_send_to(server, reg.as_slice());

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

    let mut canvas = Canvas::new(W * SS as u32, H * SS as u32);
    if let Some(f) = sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0").and_then(|b| ttf::Ttf::load(&b)) {
        canvas.set_ttf(f);
    }
    // Per-glyph fallback faces (Arabic labels).
    canvas.load_fallback_fonts();

    let btns = layout();
    let mut calc = Calc::new();
    let mut pressed: usize = usize::MAX; // index of the currently mouse-pressed button
    let mut cursor_shape: u8 = wsproto::CURSOR_ARROW; // last pointer shape requested (wsproto CURSOR)

    // Diff-resolve into the shared surface: returns the changed row span — the
    // damage rect to COMMIT — or None when the frame is identical.
    let mut present = |canvas: &mut Canvas, calc: &Calc, pressed: usize| -> Option<(u32, u32)> {
        render(canvas, &btns, calc, pressed);
        canvas.resolve_downsample_diff(SS as u32 / u, shm_px, pw)
    };
    let _ = present(&mut canvas, &calc, pressed);
    // First commit is always the full window (nothing shown yet).
    sys::display_send_to(server, wsproto::commit(window_id, 0, 0, pw as u16, ph as u16).as_slice());

    loop {
        let mut dirty = false;
        loop {
            let (n, _from) = sys::msgrecv_from_server(&mut buf);
            if n == 0 {
                break;
            }
            match wsproto::tag(&buf[..n]) {
                wsproto::KEY => {
                    let (_wid, bytes) = wsproto::parse_key(&buf[..n]);
                    for &b in bytes {
                        let k = match b {
                            b'0'..=b'9' => Some(Kind::Digit(b - b'0')),
                            b'.' => Some(Kind::Decimal),
                            b'+' => Some(Kind::Op(b'+')),
                            b'-' => Some(Kind::Op(b'-')),
                            b'*' | b'x' => Some(Kind::Op(b'*')),
                            b'/' => Some(Kind::Op(b'/')),
                            b'=' | b'\n' | b'\r' => Some(Kind::Equals),
                            b'%' => Some(Kind::Percent),
                            8 | 127 => Some(Kind::Back),
                            0x1b | b'c' | b'C' => Some(Kind::Clear),
                            _ => None,
                        };
                        if let Some(k) = k {
                            act(&mut calc, k);
                            dirty = true;
                        }
                    }
                }
                wsproto::MOUSE => {
                    let (kind, _wid, mx, my, _btn) = wsproto::parse_mouse(&buf[..n]);
                    let (x, y) = (mx as i32 / u as i32, my as i32 / u as i32);
                    match kind {
                        wsproto::MOUSE_PRESS => {
                            pressed = btns.iter().position(|b| b.rect.contains(x, y)).unwrap_or(usize::MAX);
                            dirty = true;
                        }
                        wsproto::MOUSE_RELEASE => {
                            if pressed != usize::MAX && btns[pressed].rect.contains(x, y) {
                                act(&mut calc, btns[pressed].kind);
                            }
                            pressed = usize::MAX;
                            dirty = true;
                        }
                        wsproto::MOUSE_MOVE => {
                            // Hover (forwarded by the compositor): a hand over the
                            // keys, the arrow elsewhere — sent only on change.
                            let shape = if btns.iter().any(|b| b.rect.contains(x, y)) { wsproto::CURSOR_POINTER } else { wsproto::CURSOR_ARROW };
                            if shape != cursor_shape {
                                cursor_shape = shape;
                                sys::set_cursor_shape(server, window_id, shape);
                            }
                        }
                        _ => {}
                    }
                }
                wsproto::RESIZE => {
                    // Fixed-size window: the surface stays W×H; re-send the
                    // whole frame so the compositor has fresh pixels.
                    let _ = present(&mut canvas, &calc, pressed);
                    sys::display_send_to(server, wsproto::commit(window_id, 0, 0, pw as u16, ph as u16).as_slice());
                }
                wsproto::CLOSEREQ => {
                    sys::display_send_to(server, wsproto::close(window_id).as_slice());
                    let _ = sys::shm_detach(shm as u64);
                    sys::exit(0);
                }
                _ => {}
            }
        }
        if mikro_gui::apptheme::poll() { dirty = true; }
        if dirty {
            // Commit only the changed row span; identical frames commit nothing.
            if let Some((y0, y1)) = present(&mut canvas, &calc, pressed) {
                sys::display_send_to(server, wsproto::commit(window_id, 0, y0 as u16, pw as u16, (y1 - y0) as u16).as_slice());
            }
        }
        sys::sleep(1);
    }
}
