//! MikroOS Screenshot — annotate, crop, copy and save a screen capture
//! (window-server client).
//!
//! Launch contract (argv[1]):
//! * `/Applications/screenshot <absolute-png-path>` — opens that capture
//!   (the compositor saved it to `~/Pictures/Screenshot-…png`); Save writes
//!   back to it.
//! * `/Applications/screenshot --clipboard` — the capture was copy-only: the
//!   image is read from the image clipboard; Save makes a new file in
//!   `~/Pictures`.
//! * no argument (dock) — an empty state with Open… and (when the clipboard
//!   holds an image) Paste.
//!
//! Annotations stay objects until export (Copy / Save flatten them): arrow,
//! freehand pen, highlighter, rectangle, ellipse, line, text, numbered step
//! badges and pixelate, plus crop; select / move / delete; colour, thickness
//! and text size; undo / redo; fit or 100 % zoom.
//!
//! Shortcuts: tools V A P H R O L T N B C; 1/2/3 thickness; Ctrl+Z,
//! Ctrl+Shift+Z / Ctrl+Y; Ctrl+C copy; Ctrl+S save; Ctrl+Shift+S save as;
//! Ctrl+O open; Ctrl+V paste an image; Ctrl+0 fit; Ctrl+1 100 %; Delete /
//! Backspace remove the selection; arrows nudge it (Shift: 10 px); Enter
//! applies a crop; Esc cancels a gesture / crop or deselects; Shift while
//! dragging constrains lines to 45° and boxes to squares; wheel (Shift:
//! horizontal) or middle-drag scrolls at 100 %.
//!
//! The chrome follows the system theme, accent and UI scale, is localized
//! (`shot.*`) and mirrors for right-to-left locales; the image and its
//! pointer mapping never mirror. Repaints are damage-limited (see `ui`).

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

// The window canvas (up to the whole screen) + the base image, the composite
// (each up to 3840×2400×4 ≈ 35 MiB) + the view's display cache + encoder
// buffers. The heap is demand-zero BSS; the kernel caps a BSS at 128 MiB.
pub const GUI_HEAP_SIZE: usize = 120 * 1024 * 1024;

#[path = "../../src/rt.rs"]
mod rt;

mod app;
mod geom;
mod model;
mod raster;
mod render;
mod ui;

use alloc::string::String;
use alloc::vec::Vec;

use app::App;
use geom::Rect;
use mikro_gui::canvas::Canvas;
use mikro_gui::sys;
use mikro_gui::ttf;
use mikro_gui::widget::{self, DrawCtx, Widget};
use mikro_gui::wsproto;
use ui::Pen;

const W: u32 = 1000;
const H: u32 = 700;

struct Gfx {
    canvas: Canvas,
    shm: &'static mut [u32],
    stride: u32,
    server: u64,
    wid: u32,
    region: Vec<u32>,
    buf: Vec<u32>,
    /// Logical rects of the toast / tooltip last painted.
    toast: Option<Rect>,
    tip: Option<Rect>,
}

impl Gfx {
    fn commit(&self, r: Rect) {
        let r = r.intersect(Rect::new(0, 0, self.canvas.w as i32, self.canvas.h as i32));
        if !r.is_empty() {
            sys::display_send_to(self.server, wsproto::commit(self.wid, r.x as u16, r.y as u16, r.w as u16, r.h as u16).as_slice());
        }
    }
    /// Copy a device rect of the canvas into the shared surface.
    fn copy_out(&mut self, r: Rect) {
        let r = r.intersect(Rect::new(0, 0, self.canvas.w as i32, self.canvas.h as i32));
        if r.is_empty() {
            return;
        }
        self.canvas.read_region(r.x, r.y, r.w as u32, r.h as u32, &mut self.region);
        for j in 0..r.h {
            let s = (j * r.w) as usize;
            let d = ((r.y + j) as u32 * self.stride + r.x as u32) as usize;
            if d + r.w as usize <= self.shm.len() {
                self.shm[d..d + r.w as usize].copy_from_slice(&self.region[s..s + r.w as usize]);
            }
        }
    }
}

fn dev(r: Rect, u: i32) -> Rect {
    Rect::new(r.x * u, r.y * u, r.w * u, r.h * u)
}

/// Paint everything inside device rect `clip`.
fn paint(g: &mut Gfx, app: &mut App, clip: Rect) {
    let u = app.u;
    g.canvas.set_clip(clip.x, clip.y, clip.w.max(0) as u32, clip.h.max(0) as u32);
    let vr = app.view_rect();
    if clip.intersects(vr) {
        if app.base.is_some() {
            ui::render_view(app, &mut g.canvas, clip, &mut g.buf);
        } else {
            let mut p = Pen { c: &mut g.canvas, s: u };
            ui::paint_empty(&mut p, app);
        }
    }
    let bars_hit = clip.y < ui_top(app) || clip.y1() > ui_bottom(app);
    {
        let mut p = Pen { c: &mut g.canvas, s: u };
        if bars_hit {
            ui::paint_bars(&mut p, app);
        }
        if let Some((r, text)) = ui::toast_rect(&mut p, app) {
            if dev(r, u).intersects(clip) {
                ui::paint_toast(&mut p, r, &text);
            }
        }
        if let Some((r, text)) = ui::tip_rect(&mut p, app) {
            if dev(r, u).inflate(2).intersects(clip) {
                ui::paint_tip(&mut p, r, &text);
            }
        }
    }
    let (ww, wh) = (app.ww, app.wh);
    if let Some(d) = app.dialog.as_mut() {
        d.render(&mut g.canvas, u, ww, wh);
    }
    if app.confirm.is_open() {
        app.confirm.set_bounds(widget::Rect::new(0, 0, ww as u32, wh as u32));
        let theme = mikro_gui::apptheme::theme();
        widget::with_scale(&mut g.canvas, u, |c| {
            let mut ctx = DrawCtx { canvas: c, theme: &theme };
            app.confirm.draw_overlay(&mut ctx);
        });
    }
    g.canvas.clear_clip();
}

fn ui_top(app: &App) -> i32 {
    app::TOP_H * app.u
}
fn ui_bottom(app: &App) -> i32 {
    (app.wh - app::BOT_H) * app.u
}

/// Repaint and publish whatever is damaged.
fn present(g: &mut Gfx, app: &mut App) {
    let u = app.u;
    if app.layout_dirty {
        let mut p = Pen { c: &mut g.canvas, s: u };
        app.hits = ui::layout(&mut p, app);
        app.layout_dirty = false;
    }
    // Toast / tooltip appear, change or expire.
    let (toast, tip) = {
        let mut p = Pen { c: &mut g.canvas, s: u };
        (ui::toast_rect(&mut p, app).map(|(r, _)| r), ui::tip_rect(&mut p, app).map(|(r, _)| r))
    };
    if toast != g.toast {
        for r in [g.toast, toast].into_iter().flatten() {
            app.damage(dev(r, u).inflate(2));
        }
        g.toast = toast;
    }
    if tip != g.tip {
        for r in [g.tip, tip].into_iter().flatten() {
            app.damage(dev(r, u).inflate(2));
        }
        g.tip = tip;
    }
    if !app.dmg.full && app.dmg.rects.is_empty() {
        return;
    }
    let dmg = core::mem::take(&mut app.dmg);
    let whole = Rect::new(0, 0, g.canvas.w as i32, g.canvas.h as i32);
    if dmg.full || app.modal() {
        paint(g, app, whole);
        let (cw, ch) = (g.canvas.w, g.canvas.h);
        let diff = g.canvas.resolve_downsample_diff(1, g.shm, g.stride);
        if dmg.full {
            g.commit(Rect::new(0, 0, cw as i32, ch as i32));
        } else if let Some((y0, y1)) = diff {
            g.commit(Rect::new(0, y0 as i32, cw as i32, (y1 - y0) as i32));
        }
        return;
    }
    for r in merge(dmg.rects) {
        let r = r.intersect(whole);
        if r.is_empty() {
            continue;
        }
        paint(g, app, r);
        g.copy_out(r);
        g.commit(r);
    }
}

/// Merge overlapping / many rects (keeps per-frame commits few).
fn merge(mut v: Vec<Rect>) -> Vec<Rect> {
    v.retain(|r| !r.is_empty());
    if v.len() > 12 {
        let u = v.iter().fold(Rect::EMPTY, |a, r| a.union(*r));
        return alloc::vec![u];
    }
    let mut out: Vec<Rect> = Vec::new();
    for r in v {
        let mut cur = r;
        // Absorb every rect the growing one overlaps or nearly covers.
        loop {
            let mut merged = false;
            let mut i = 0;
            while i < out.len() {
                let o = out[i];
                let un = o.union(cur);
                if o.intersects(cur) || un.area() <= o.area() + cur.area() + cur.area() / 2 {
                    cur = un;
                    out.swap_remove(i);
                    merged = true;
                } else {
                    i += 1;
                }
            }
            if !merged {
                break;
            }
        }
        out.push(cur);
    }
    out
}

/// argv[1] as a string.
fn arg1(argc: usize, argv: *const *const u8) -> Option<String> {
    if argc < 2 || argv.is_null() {
        return None;
    }
    let arg = unsafe { *argv.add(1) };
    if arg.is_null() {
        return None;
    }
    let mut n = 0;
    while unsafe { *arg.add(n) } != 0 && n < 4096 {
        n += 1;
    }
    let bytes = unsafe { core::slice::from_raw_parts(arg, n) };
    core::str::from_utf8(bytes).ok().map(String::from)
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    mikro_gui::apptheme::init();
    sys::debug(b"[screenshot] starting");

    // Shared surface sized to the whole screen (resize / maximize render into
    // its top-left; rows at y * sw).
    let (sw, sh) = match sys::fb_info() {
        Some(i) => (i.width.max(640), i.height.max(480)),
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
    let u = mikro_gui::apptheme::ui_scale();
    let (pw, ph) = ((W * u as u32).min(sw), (H * u as u32).min(sh));
    // The title must stay "Screenshot": the compositor matches it to the dock entry.
    let reg = wsproto::register_ex(pw as u16, ph as u16, sw as u16, shm as u64, b"Screenshot", wsproto::REG_KEY_EVENTS, 0);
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

    let mut canvas = Canvas::new(pw, ph);
    if let Some(f) = sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0").and_then(|b| ttf::Ttf::load(&b)) {
        canvas.set_ttf(f);
    }
    canvas.load_fallback_fonts();

    let mut app = App::new(pw as i32 / u, ph as i32 / u, u);
    app.refresh_clip();
    match arg1(argc, argv).as_deref() {
        Some("--clipboard") => {
            app.paste_clip();
        }
        Some(p) if p.starts_with('/') => {
            app.open_path(p);
        }
        _ => {}
    }

    let mut g = Gfx { canvas, shm: shm_px, stride: sw, server, wid: window_id, region: Vec::new(), buf: Vec::new(), toast: None, tip: None };
    let mut shape = sys::PointerShape::new();
    app.full();
    present(&mut g, &mut app);

    loop {
        let mut got = 0;
        loop {
            let (n, _from) = sys::msgrecv_from_server(&mut buf);
            if n == 0 {
                break;
            }
            got += 1;
            let m = &buf[..n];
            match wsproto::tag(m) {
                wsproto::KEYEV => {
                    let (_wid, ev) = wsproto::parse_keyev(m);
                    app.on_key(&ev);
                }
                wsproto::KEY => {
                    // Legacy byte keys (should not arrive with REG_KEY_EVENTS).
                    let (_wid, bytes) = wsproto::parse_key(m);
                    for &b in bytes {
                        let mut ev = sys::KeyEvent::zeroed();
                        ev.flags = sys::KEYF_DOWN;
                        ev.ch = b as u32;
                        ev.bytes[0] = b;
                        ev.len = 1;
                        app.on_key(&ev);
                    }
                }
                wsproto::MOUSE => {
                    let (kind, _wid, mx, my, btn) = wsproto::parse_mouse(m);
                    app.on_mouse(kind, mx as i32, my as i32, btn);
                }
                wsproto::SCROLL => {
                    let (_wid, x, y, delta) = wsproto::parse_scroll(m);
                    app.on_wheel(x as i32, y as i32, delta as i32);
                }
                wsproto::RESIZE => {
                    let (_wid, w, h) = wsproto::parse_resize(m);
                    let (nw, nh) = wsproto::clamp_resize(w, h, sw, sh);
                    if nw != g.canvas.w || nh != g.canvas.h {
                        // Free the old backbuffer before allocating the new one.
                        let font = g.canvas.take_ttf();
                        g.canvas = Canvas::new(1, 1);
                        g.canvas.resize(nw, nh);
                        if let Some(f) = font {
                            g.canvas.set_ttf(f);
                        }
                    }
                    let us = mikro_gui::apptheme::ui_scale();
                    app.relayout(nw as i32 / us, nh as i32 / us, us);
                }
                wsproto::CLOSEREQ => app.on_close_request(),
                wsproto::FOCUS => {
                    let (_wid, gained) = wsproto::parse_focus(m);
                    if gained {
                        app.refresh_clip();
                    } else {
                        app.on_blur();
                    }
                }
                _ => {}
            }
            if got >= 64 {
                break;
            }
        }
        app.tick(sys::vdso_uptime_ms());
        if got > 0 {
            shape.set(server, window_id, app.want_cursor());
        }
        if app.want_exit {
            sys::display_send_to(server, wsproto::close(window_id).as_slice());
            let _ = sys::shm_detach(shm as u64);
            sys::exit(0);
        }
        if mikro_gui::apptheme::poll() {
            let us = mikro_gui::apptheme::ui_scale();
            app.relayout(g.canvas.w as i32 / us, g.canvas.h as i32 / us, us);
        }
        present(&mut g, &mut app);
        if got == 0 {
            sys::sleep(1);
        }
    }
}
