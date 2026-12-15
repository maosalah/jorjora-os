//! MikroOS Paint — a raster image editor (window-server client).
//!
//! One ARGB document (with transparency), shown in a zoomable / pannable
//! viewport (checkerboard under transparency, pixel grid at high zoom).
//! Tools: rectangular selection (move / copy-move / nudge / transform),
//! hand, brush (size / hardness / opacity), pencil, eraser (to transparency
//! or the secondary colour), flood fill (tolerance, contiguous), eyedropper,
//! TrueType text, line, rectangle, ellipse and rounded rectangle (outline /
//! fill / both) and zoom. Colours: primary / secondary, swatches, recent
//! colours and an HSV picker with hex + opacity. Image and Adjust menus
//! (resize, canvas size, crop, rotate, flip, invert, grayscale, sepia,
//! brightness / contrast, blur, sharpen) work on the selection when there is
//! one. Undo / redo store only the rectangles an edit touched, within a byte
//! budget. Open: PNG / JPEG / GIF / BMP / ICO (also by dropping a file on
//! the window); Save: PNG / JPEG / BMP by extension.
//!
//! Copy / Cut also put the selection on the system image clipboard (PNG), and
//! Paste inserts an image from it (a screenshot, another app's copy) as a
//! floating selection; Paint's own copy remains the fallback when the
//! clipboard holds text or the image was too large for it.
//!
//! Layers: deliberately NOT implemented — a single raster with alpha keeps
//! every tool, filter, selection and undo path simple and fast under CPU
//! emulation (each layer would multiply compositing work per repaint and
//! the undo bookkeeping); a floating selection covers the "temporary layer"
//! use (paste, move, transform before committing).
//!
//! Rendering is damage-driven: a brush dab repaints only the device pixels
//! it touched, composed straight into the shared surface; the chrome is
//! painted per section (status bar, palette, …) and overlays per rect.
//!
//! Right-to-left locales mirror the chrome (rail on the right, options /
//! menus / status from the right, popups mirrored); the image itself and its
//! pointer mapping are never mirrored.
//!
//! Shortcuts: tools M H B P E G I T L R O U Z; X swap colours, D default
//! colours, [ ] size; Ctrl+N/O/S/Shift+S/Q; Ctrl+Z, Ctrl+Y / Ctrl+Shift+Z;
//! Ctrl+X/C/V, Del, Ctrl+A, Ctrl+D, Ctrl+Shift+X crop; Ctrl+R resize,
//! Ctrl+Shift+R canvas, Ctrl+[ / ] rotate, Ctrl+Shift+H/V flip, Ctrl+I
//! invert, Ctrl+Shift+U grayscale, Ctrl+B brightness/contrast; Ctrl + / − /
//! 0 / 1 zoom, Ctrl+G grid, Ctrl+wheel zoom, wheel / Shift+wheel scroll,
//! Space-drag or middle-drag pan; arrows nudge the selection; Enter commits,
//! Esc cancels / deselects.

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

// Window canvas (up to the whole screen: ~8 MiB at 1920×1080) + the image and
// its gesture snapshot (each up to io::MAX_PX × 4 = 12 MiB) + filter
// temporaries (blur: two more image-sized planes) + the undo budget (32 MiB).
// The heap is demand-zero BSS; the kernel caps a BSS at 128 MiB.
pub const GUI_HEAP_SIZE: usize = 112 * 1024 * 1024;

#[path = "../../src/rt.rs"]
mod rt;

mod app;
mod color;
mod filters;
mod form;
mod history;
mod io;
mod menu;
mod picker;
mod raster;
mod texttool;
mod tools;
mod ui;
mod view;

use alloc::vec::Vec;
use app::App;
use mikro_gui::canvas::Canvas;
use mikro_gui::sys;
use mikro_gui::ttf;
use mikro_gui::widget::{self, DrawCtx, Widget};
use mikro_gui::wsproto;
use raster::IRect;
use ui::Pen;

const W: u32 = 960;
const H: u32 = 680;

/// Everything the presenter needs besides the app.
struct Gfx {
    canvas: Canvas,
    shm: &'static mut [u32],
    stride: u32,
    server: u64,
    wid: u32,
    line: Vec<u32>,
    cols: Vec<i32>,
    region: Vec<u32>,
    /// Bounds of the non-modal overlays (menu, picker, tooltip) last painted.
    overlay: Vec<IRect>,
}

impl Gfx {
    fn commit(&self, r: IRect) {
        let r = r.intersect(IRect::new(0, 0, self.canvas.w as i32, self.canvas.h as i32));
        if !r.is_empty() {
            sys::display_send_to(self.server, wsproto::commit(self.wid, r.x as u16, r.y as u16, r.w as u16, r.h as u16).as_slice());
        }
    }
    /// Copy a device rect of the canvas into the shared surface.
    fn copy_out(&mut self, r: IRect) {
        let r = r.intersect(IRect::new(0, 0, self.canvas.w as i32, self.canvas.h as i32));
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

/// Device rects of the non-modal overlays currently showing.
fn overlay_bounds(p: &mut Pen, app: &mut App) -> Vec<IRect> {
    let u = app.u;
    let dev = |r: IRect| IRect::new(r.x * u - 12 * u, r.y * u - 12 * u, (r.w + 24) * u, (r.h + 24) * u);
    let mut out = Vec::new();
    if let Some(m) = app.menu {
        let (card, items) = menu::dropdown(p, m, app.ww, app.wh);
        app.menu_card = card;
        app.menu_items = items;
        out.push(dev(card));
    }
    if let Some(pk) = &app.picker {
        out.push(dev(pk.card));
    }
    if app.tip_shown {
        if let Some(t) = app.hover.and_then(|h| ui::tip_text(app, h)) {
            out.push(dev(ui::tip_rect(p, app, &t)));
        }
    }
    out
}

/// Paint everything inside device rect `clip` (view, chrome, overlays).
fn paint(g: &mut Gfx, app: &mut App, clip: IRect) {
    g.canvas.set_clip(clip.x, clip.y, clip.w.max(0) as u32, clip.h.max(0) as u32);
    view::render(app, &mut g.canvas, clip, None, &mut g.line, &mut g.cols);
    {
        let mut p = Pen { c: &mut g.canvas };
        ui::render_chrome(&mut p, app);
        if let Some(m) = app.menu {
            let (en, ck) = (|c| app_enabled(app, c), |c| app.cmd_checked(c));
            menu::render_dropdown(&mut p, m, app.menu_hover, app.ww, app.wh, &en, &ck);
        }
        if let Some(pk) = app.picker.as_mut() {
            pk.render(&mut p);
        }
        if app.tip_shown && !app.modal() && app.menu.is_none() {
            if let Some(t) = app.hover.and_then(|h| ui::tip_text(app, h)) {
                ui::render_tip(&mut p, app, &t);
            }
        }
        let (ww, wh) = (app.ww, app.wh);
        if let Some(f) = app.form.as_mut() {
            f.render(&mut p, ww, wh);
        }
    }
    if app.confirm.is_open() {
        app.confirm.set_bounds(widget::Rect::new(0, 0, app.ww as u32, app.wh as u32));
        let theme = mikro_gui::apptheme::theme();
        let u = app.u;
        widget::with_scale(&mut g.canvas, u, |c| {
            let mut ctx = DrawCtx { canvas: c, theme: &theme };
            app.confirm.draw_overlay(&mut ctx);
        });
    }
    if let Some(d) = app.dialog.as_mut() {
        d.render(&mut g.canvas, app.u, app.ww, app.wh);
    }
    g.canvas.clear_clip();
}

fn app_enabled(app: &App, c: menu::Cmd) -> bool {
    app.cmd_enabled(c)
}

/// Repaint and publish whatever the app marked damaged.
fn present(g: &mut Gfx, app: &mut App) {
    // Overlay bounds changed (menu opened / hovered, tooltip, picker drag).
    if app.overlay_dirty {
        app.overlay_dirty = false;
        let new = {
            let mut p = Pen { c: &mut g.canvas };
            overlay_bounds(&mut p, app)
        };
        let old = core::mem::replace(&mut g.overlay, new.clone());
        app.dmg.rects.extend(old);
        app.dmg.rects.extend(new);
    }
    if !app.dmg.any() {
        return;
    }
    let dmg = core::mem::take(&mut app.dmg);
    let whole = IRect::new(0, 0, g.canvas.w as i32, g.canvas.h as i32);
    // Modal cards dim the whole window: any change repaints it all.
    if dmg.full || app.modal() {
        paint(g, app, whole);
        let (cw, ch) = (g.canvas.w, g.canvas.h);
        let diff = g.canvas.resolve_downsample_diff(1, g.shm, g.stride);
        if dmg.full {
            g.commit(IRect::new(0, 0, cw as i32, ch as i32));
        } else if let Some((y0, y1)) = diff {
            g.commit(IRect::new(0, y0 as i32, cw as i32, (y1 - y0) as i32));
        }
        return;
    }
    let mut general = dmg.rects;
    let overlays = app.overlay_open() || !g.overlay.is_empty();
    // View-only damage: composed straight into the surface, unless an overlay
    // could cover it (then it goes through the general path).
    let mut fast: Vec<IRect> = Vec::new();
    for r in dmg.view {
        let r = r.intersect(app.view.vr);
        if r.is_empty() {
            continue;
        }
        if overlays && g.overlay.iter().any(|o| !o.intersect(r).is_empty()) {
            general.push(r);
        } else {
            fast.push(r);
        }
    }
    let merged = merge(fast);
    for r in merged {
        view::render(app, &mut g.canvas, r, Some((&mut *g.shm, g.stride)), &mut g.line, &mut g.cols);
        g.commit(r);
    }
    for r in merge(general) {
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
fn merge(mut v: Vec<IRect>) -> Vec<IRect> {
    v.retain(|r| !r.is_empty());
    if v.len() > 12 {
        let u = v.iter().fold(IRect::EMPTY, |a, r| a.union(*r));
        return alloc::vec![u];
    }
    let mut out: Vec<IRect> = Vec::new();
    'outer: for r in v {
        for o in out.iter_mut() {
            let i = o.intersect(r);
            let u = o.union(r);
            // Merge when they overlap / touch and the union wastes little.
            if !i.is_empty() || u.area() <= o.area() + r.area() + r.area() / 2 {
                *o = u;
                continue 'outer;
            }
        }
        out.push(r);
    }
    out
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    mikro_gui::apptheme::init();
    sys::debug(b"[paint] starting (image editor)");

    // Shared-memory surface sized to the whole SCREEN once (the stride), so a
    // maximize/resize just renders into a bigger top-left sub-region.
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
    // The window title stays "Paint": the compositor matches it to the dock entry.
    let u = mikro_gui::apptheme::ui_scale();
    let (pw, ph) = ((W * u as u32).min(sw), (H * u as u32).min(sh));
    let reg = wsproto::register_ex(pw as u16, ph as u16, sw as u16, shm as u64, b"Paint", wsproto::REG_KEY_EVENTS, 0);
    sys::display_send_to(server, reg.as_slice());

    let mut window_id = 0u32;
    let mut buf = [0u8; 300];
    for _ in 0..3000 {
        let (n, _from) = sys::msgrecv_from_server(&mut buf);
        if n > 0 && wsproto::tag(&buf[..n]) == wsproto::REGISTERED {
            window_id = wsproto::parse_window_id(&buf[..n]);
            break;
        }
        sys::sleep(1);
    }

    let mut canvas = Canvas::new(pw, ph);
    canvas.set_scale(u);
    if let Some(f) = sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0").and_then(|b| ttf::Ttf::load(&b)) {
        canvas.set_ttf(f);
    }
    canvas.load_fallback_fonts();

    let mut app = App::new(pw as i32 / u, ph as i32 / u, u);
    // `paint <file>` opens it.
    if argc > 1 && !argv.is_null() {
        let arg = unsafe { *argv.add(1) };
        if !arg.is_null() {
            let mut n = 0;
            while unsafe { *arg.add(n) } != 0 && n < 1024 {
                n += 1;
            }
            let bytes = unsafe { core::slice::from_raw_parts(arg, n) };
            if let Ok(p) = core::str::from_utf8(bytes) {
                if p.starts_with('/') {
                    app.load(p);
                }
            }
        }
    }

    let mut g = Gfx { canvas, shm: shm_px, stride: sw, server, wid: window_id, line: Vec::new(), cols: Vec::new(), region: Vec::new(), overlay: Vec::new() };
    app.full();
    present(&mut g, &mut app);

    let mut dropped: Vec<u8> = Vec::new();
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
                    g.canvas.set_scale(us);
                    app.relayout(nw as i32 / us, nh as i32 / us, us);
                }
                wsproto::CLOSEREQ => app.on_close_request(),
                wsproto::FOCUS => {
                    let (_wid, gained) = wsproto::parse_focus(m);
                    if !gained {
                        app.on_blur();
                    }
                }
                wsproto::DND_OVER => app.set_dnd_over(true),
                wsproto::DND_LEAVE => app.set_dnd_over(false),
                wsproto::DND_PAYLOAD => {
                    if dropped.len() < wsproto::DND_MAX {
                        dropped.extend_from_slice(wsproto::parse_dnd_chunk(m));
                    }
                }
                wsproto::DND_DROP => {
                    let paths = wsproto::dnd_paths(&core::mem::take(&mut dropped));
                    app.on_drop(paths);
                }
                _ => {}
            }
            if got >= 64 {
                break;
            }
        }
        app.tick(sys::vdso_uptime_ms());
        if let Some(c) = app.cursor_update() {
            let _ = sys::set_cursor_shape(server, window_id, c);
        }
        if app.want_exit {
            sys::display_send_to(server, wsproto::close(window_id).as_slice());
            let _ = sys::shm_detach(shm as u64);
            sys::exit(0);
        }
        if mikro_gui::apptheme::poll() {
            let us = mikro_gui::apptheme::ui_scale();
            g.canvas.set_scale(us);
            app.relayout(g.canvas.w as i32 / us, g.canvas.h as i32 / us, us);
            app.text_render();
        }
        present(&mut g, &mut app);
        if got == 0 {
            sys::sleep(1);
        }
    }
}
