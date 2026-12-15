//! MikroOS Photos — the picture library (window-server client).
//!
//! Lists every picture in `~/Pictures` (recursively, bounded) plus the
//! read-only system pictures, newest first, grouped by day or month in a
//! responsive square-thumbnail grid (zoom slider, smooth scrolling, click /
//! Ctrl / Shift / rubber-band selection). The sidebar switches between the
//! Library, Favorites, Recents, albums (= subfolders of `~/Pictures`; "New
//! album" creates one, "Add to album" files photos into it) and the Trash
//! (the same `~/.Trash` Files uses — restore / delete permanently).
//!
//! Opening a photo shows it full-window: fit / zoom / pan, previous / next
//! (arrows mirrored in RTL) and a filmstrip, an info panel, favorite,
//! rotation (saved as a copy or over the original after confirmation),
//! move to Trash, set as wallpaper, open in Paint, animated GIFs, and a
//! timed, pausable full-screen slideshow. "Import…" (file dialog) and
//! drag-and-drop copy pictures into the library.
//!
//! Thumbnails decode lazily (see `thumbs.rs`): a memory-bounded LRU of
//! device-size tiles over an on-disk PNG cache in `~/.cache/thumbs`.
//!
//! argv[1] (optional): an image path to open straight in the viewer — in
//! the library when it belongs to it, else on its own.
//!
//! Follows the system theme, UI scale and language live; every string is
//! localized and the layout mirrors for right-to-left locales (photos are
//! never mirrored).

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

// Canvas (window-sized, no supersampling) + thumbnail tiles (20 MiB LRU) +
// the viewer's photo (≤ 12 MP = 48 MiB decoded) + decoder scratch.
pub const GUI_HEAP_SIZE: usize = 96 * 1024 * 1024;

#[path = "../../src/rt.rs"]
mod rt;

mod app;
mod input;
mod library;
mod model;
mod thumbs;
mod ui;
mod viewer;

use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::canvas::Canvas;
use mikro_gui::sys;
use mikro_gui::ttf;
use mikro_gui::wsproto;

use app::{us, State, FILM_TILE};

/// Default window size (logical px).
const W: u32 = 1080;
const H: u32 = 720;

/// argv[1] when it is an absolute path.
fn start_path(argc: usize, argv: *const *const u8) -> Option<String> {
    if argc < 2 || argv.is_null() {
        return None;
    }
    // SAFETY: the kernel's ELF loader lays out argc C-string pointers.
    let s = unsafe {
        let p = *argv.add(1);
        if p.is_null() {
            return None;
        }
        let mut n = 0;
        while n < 1024 && *p.add(n) != 0 {
            n += 1;
        }
        core::str::from_utf8(core::slice::from_raw_parts(p, n)).ok().map(String::from)?
    };
    if s.starts_with('/') { Some(s) } else { None }
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    mikro_gui::apptheme::init();
    sys::debug(b"[photos] starting (picture library)");

    // Shared surface sized to the whole screen once (`sw` = row stride); the
    // window lives in its top-left sub-region, so resizing never reallocates.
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
    let mut phys = ((W * us() as u32).min(sw), (H * us() as u32).min(sh));
    let reg = wsproto::register_ex(phys.0 as u16, phys.1 as u16, sw as u16, shm as u64, b"Photos", wsproto::REG_KEY_EVENTS, 0);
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

    // Reserve the canvas at the full surface size, then shrink to the window
    // (`resize` keeps the capacity, so maximizing never reallocates).
    let mut canvas = Canvas::new(sw, sh);
    canvas.resize(phys.0, phys.1);
    if let Some(f) = sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0").and_then(|b| ttf::Ttf::load(&b)) {
        canvas.set_ttf(f);
    }
    canvas.load_fallback_fonts();

    let mut pointer = sys::PointerShape::new();
    let mut st = State::new(phys.0 as i32 / us(), phys.1 as i32 / us());
    if let Some(p) = start_path(argc, argv) {
        st.open_path(&p);
    }

    let mut redraw = |canvas: &mut Canvas, st: &mut State, full: bool| {
        ui::render(canvas, st);
        let (cw, ch) = ((st.ww * us()) as u16, (st.wh * us()) as u16);
        let diff = canvas.resolve_downsample_diff(1, shm_px, sw);
        if full {
            sys::display_send_to(server, wsproto::commit(window_id, 0, 0, cw, ch).as_slice());
        } else if let Some((y0, y1)) = diff {
            sys::display_send_to(server, wsproto::commit(window_id, 0, y0 as u16, cw, (y1 - y0) as u16).as_slice());
        }
    };
    redraw(&mut canvas, &mut st, true);

    let mut dropped: Vec<u8> = Vec::new();
    loop {
        let mut dirty = false;
        let mut full = false;
        // A photo whose "Loading…" frame is on screen decodes now.
        if st.viewer.as_ref().map_or(false, |v| v.need_load) {
            st.load_viewer();
            dirty = true;
        }
        loop {
            let (n, _from) = sys::msgrecv_from_server(&mut buf);
            if n == 0 {
                break;
            }
            let msg = &buf[..n];
            match wsproto::tag(msg) {
                wsproto::KEYEV => {
                    let (_wid, k) = wsproto::parse_keyev(msg);
                    if input::on_keyev(&mut st, &k) {
                        dirty = true;
                    }
                }
                wsproto::KEY => {
                    // Not sent to KEYEV clients; handled for safety (dialogs).
                    let (_wid, bytes) = wsproto::parse_key(msg);
                    if st.modal() {
                        for &b in bytes {
                            if let Some(o) = st.dialog.as_mut().map(|d| d.on_key(b)) {
                                st.apply_outcome(o);
                            }
                        }
                        dirty = true;
                    }
                }
                wsproto::MOUSE => {
                    let (kind, _wid, mx, my, btn) = wsproto::parse_mouse(msg);
                    let (x, y) = (mx as i32 / us(), my as i32 / us());
                    if input::on_mouse(&mut st, kind, x, y, btn) {
                        dirty = true;
                    }
                    // I-beam over a dialog's text field (sent only on change).
                    pointer.set(server, window_id, input::cursor_at(&st, x, y));
                }
                wsproto::SCROLL => {
                    let (_wid, x, y, delta) = wsproto::parse_scroll(msg);
                    if input::on_scroll(&mut st, x as i32 / us(), y as i32 / us(), delta) {
                        dirty = true;
                    }
                }
                wsproto::DND_OVER => {
                    let (_wid, x, y, _) = wsproto::parse_dnd_pos(msg);
                    if input::on_dnd_over(&mut st, x as i32 / us(), y as i32 / us()) {
                        dirty = true;
                    }
                }
                wsproto::DND_LEAVE => {
                    if input::on_dnd_leave(&mut st) {
                        dirty = true;
                    }
                }
                wsproto::DND_PAYLOAD => {
                    if dropped.len() < wsproto::DND_MAX {
                        dropped.extend_from_slice(wsproto::parse_dnd_chunk(msg));
                    }
                }
                wsproto::DND_DROP => {
                    let (_wid, x, y, _) = wsproto::parse_dnd_pos(msg);
                    let paths = wsproto::dnd_paths(&core::mem::take(&mut dropped));
                    if input::on_dnd_drop(&mut st, x as i32 / us(), y as i32 / us(), paths) {
                        dirty = true;
                    }
                }
                wsproto::RESIZE => {
                    let (_wid, w, h) = wsproto::parse_resize(msg);
                    let (nw, nh) = wsproto::clamp_resize(w, h, sw, sh);
                    if (nw, nh) != phys {
                        phys = (nw, nh);
                        canvas.resize(nw, nh);
                        st.ww = nw as i32 / us();
                        st.wh = nh as i32 / us();
                        if let Some(v) = st.viewer.as_mut() {
                            v.disp = None;
                            v.pan = (0.0, 0.0);
                        }
                        st.relayout();
                        dirty = true;
                        full = true;
                    }
                }
                wsproto::CLOSEREQ => st.want_exit = true,
                _ => {}
            }
        }
        if st.want_exit {
            st.save_prefs();
            sys::display_send_to(server, wsproto::close(window_id).as_slice());
            let _ = sys::shm_detach(shm as u64);
            sys::exit(0);
        }
        if st.want_fullscreen {
            st.want_fullscreen = false;
            sys::display_send_to(server, wsproto::winctl(window_id, wsproto::WINCTL_FULLSCREEN).as_slice());
        }
        let now = sys::vdso_uptime_ms();
        if input::tick(&mut st, now) {
            dirty = true;
        }
        if mikro_gui::apptheme::poll() {
            // Theme, UI scale or language changed.
            st.ww = phys.0 as i32 / us();
            st.wh = phys.1 as i32 / us();
            st.tz_secs = app::tz_secs();
            st.rebuild_view();
            dirty = true;
            full = true;
        }
        if dirty {
            redraw(&mut canvas, &mut st, full);
        }
        // Thumbnails missing from the last paint: build a few, then repaint.
        if !st.want.is_empty() && st.pump_thumbs((FILM_TILE * us()) as u32) {
            redraw(&mut canvas, &mut st, false);
        } else if !dirty {
            sys::sleep(1);
        }
    }
}
