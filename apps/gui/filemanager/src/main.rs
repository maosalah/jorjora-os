//! MikroOS Files — a windowed file manager (window-server client).
//!
//! Three-pane layout modeled on a modern explorer: a left sidebar (Locations /
//! Quick Access, with the logged-in user's Home and a real per-user Trash), a
//! center list or icon grid with real directory navigation via the
//! `readdir`/`stat` syscalls, and a right detail panel for the selection.
//! Supports new folder, rename, move-to-Trash / restore / permanent delete,
//! copy / cut / paste (recursive), open-with (Notepad, Preview, or spawning an
//! executable), properties, hidden files, search-as-you-type, multi-select, a
//! context menu, wheel scrolling and clickable breadcrumbs.
//!
//! The whole UI renders at 2× supersampling into an offscreen canvas, then
//! box-downsamples into the shared surface.
//!
//! Modules: [`app`] (state + actions + input dispatch), [`ui`] (palette,
//! geometry, rendering), [`fsops`] (filesystem + Trash), [`keys`] (VT key
//! decoding across one-byte KEY messages).
//!
//! Keyboard: arrows / Home / End / PgUp / PgDn move (Shift extends the
//! selection), Enter opens, Backspace goes up, Delete → Trash (Shift+Delete or
//! inside Trash: permanent, after a confirmation), Ctrl+A/C/X/V
//! select-all/copy/cut/paste, Ctrl+N new folder, Ctrl+E new file, Ctrl+R
//! rename (F-keys aren't delivered, so no F2), Ctrl+P properties, Ctrl+F search,
//! Ctrl+L type a location (also: click empty space in the breadcrumb), Ctrl+G
//! toggle list/grid, typing filters, Esc clears. Ctrl+H can't toggle hidden
//! files (it's byte 8 = Backspace) — use the toolbar "…" menu.
//!
//! The window is resizable: the SHM surface is allocated once at the screen
//! size (row stride `sw`) and RESIZE re-lays out at the new size; the detail
//! pane hides below [`ui::NARROW_W`].

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

// The canvas is reserved up front for the whole screen (so a maximize never
// reallocates), plus room for Quick Look's decoded images.
pub const GUI_HEAP_SIZE: usize = 48 * 1024 * 1024;

/// Largest 2× supersampled canvas (bytes); bigger screens render at 1×. The
/// surface itself always covers the full screen, so a maximized window is
/// filled edge to edge.
const SS_CANVAS_BUDGET: u64 = 24 * 1024 * 1024;

use mikro_gui::sys;
#[path = "../../src/rt.rs"]
mod rt;
mod app;
mod fsops;
mod keys;
mod look;
mod search;
mod ui;

use alloc::string::String;
use alloc::vec::Vec;
use mikro_gui::canvas::Canvas;
use mikro_gui::ttf;
use mikro_gui::widget::EventCtx;
use mikro_gui::wsproto;

use app::State;
use keys::KeyParser;
use ui::{Pen, H, W};


// Right/middle button edges (wsproto MOUSE_AUX_PRESS / MOUSE_RIGHT); local so
// this builds against either revision of the protocol module.
const MOUSE_AUX_PRESS: u8 = 3;
const MOUSE_RIGHT: u8 = 2;

// ── Main ─────────────────────────────────────────────────────────────────────
#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    sys::debug(b"[filemanager] starting (Files window)");

    // Shared-memory surface sized to the whole SCREEN once (`sw` is the row
    // stride); the window content lives in its top-left sub-region, so a RESIZE
    // only changes that sub-region — no new SHM.
    let (sw, sh) = match sys::fb_info() {
        Some(i) => (i.width.max(W), i.height.max(H)),
        None => (W.max(1024), H.max(768)),
    };
    let shm = sys::shm_create((sw * sh * 4) as usize);
    if shm <= 0 { return 1; }
    let map = match sys::shm_attach(shm as u64) { Some(m) => m, None => return 1 };
    let shm_px = unsafe { core::slice::from_raw_parts_mut(map.ptr as *mut u32, (sw * sh) as usize) };

    let mut server = 0u64;
    for _ in 0..3000 {
        server = sys::display_server_pid();
        if server != 0 { break; }
        sys::sleep(1);
    }
    if server == 0 { return 1; }
    // Light / dark, accent and UI scale follow the system (re-checked in the loop).
    mikro_gui::apptheme::init();
    // The UI is laid out in logical units; the window is that × the UI scale.
    let us0 = us() as u32;
    let mut phys = ((W * us0).min(sw), (H * us0).min(sh));
    // KEYEV: real key codes (F-keys, Space, Ctrl+digits) and key-ups, so the
    // modifier state is known for Ctrl/Shift+click.
    let reg = wsproto::register_ex(phys.0 as u16, phys.1 as u16, sw as u16, shm as u64, b"Files", wsproto::REG_KEY_EVENTS, 0);
    sys::display_send_to(server, reg.as_slice());

    let mut window_id = 0u32;
    // Large enough for drag-and-drop payload chunks.
    let mut buf = [0u8; 512];
    for _ in 0..3000 {
        let (n, _from) = sys::msgrecv_from_server(&mut buf);
        if n > 0 && wsproto::tag(&buf[..n]) == wsproto::REGISTERED {
            window_id = wsproto::parse_window_id(&buf[..n]);
            break;
        }
        sys::sleep(1);
    }


    // Reserve the 2× canvas at the full surface size, then shrink to the
    // window: `Canvas::resize` keeps the capacity.
    let ss: i32 = if (sw as u64 * 2) * (sh as u64 * 2) * 4 <= SS_CANVAS_BUDGET { 2 } else { 1 };
    let mut canvas = Canvas::new(sw * ss as u32, sh * ss as u32);
    canvas.resize(phys.0 * ss as u32, phys.1 * ss as u32);
    ui::set_size(phys.0 as i32 / us(), phys.1 as i32 / us());
    if let Some(f) = sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0").and_then(|b| ttf::Ttf::load(&b)) {
        canvas.set_ttf(f);
    }
    // Per-glyph fallback faces (Arabic, …) for chars Noto Sans lacks.
    canvas.load_fallback_fonts();
    let icons = ui::load_icons();

    let mut st = State::new();
    // argv[1]: a folder to open in (the desktop opens folders this way).
    if let Some(dir) = start_dir(argc, argv) {
        st.navigate(&dir);
    }
    let mut kp = KeyParser::new();
    let mut pointer = sys::PointerShape::new();
    let mut evs: Vec<keys::KeyEv> = Vec::new();

    let mut redraw = |canvas: &mut Canvas, st: &mut State| {
        {
            let mut p = Pen::new(canvas, ss * us());
            ui::render(&mut p, st, &icons);
        }
        // Diff-resolve: write + COMMIT only the row span that actually changed
        // (hover highlights, selection moves); identical frames skip the commit.
        if let Some((y0, y1)) = canvas.resolve_downsample_diff(ss as u32, shm_px, sw) {
            sys::display_send_to(server, wsproto::commit(window_id, 0, y0 as u16, (ui::vw() * us()) as u16, (y1 - y0) as u16).as_slice());
        }
    };
    redraw(&mut canvas, &mut st);

    loop {
        let mut dirty = false;
        loop {
            let (n, _from) = sys::msgrecv_from_server(&mut buf);
            if n == 0 { break; }
            let msg = &buf[..n];
            match wsproto::tag(msg) {
                wsproto::KEY => {
                    // One byte per message is typical; escape sequences span
                    // messages and are reassembled by the parser. While a text
                    // target (dialog / location field / Properties) is active,
                    // the raw bytes go to it too and only Enter / Esc are acted on.
                    let (_wid, bytes) = wsproto::parse_key(msg);
                    for &b in bytes {
                        let raw = st.wants_raw();
                        if raw { st.raw_byte(b); }
                        kp.feed(b, st.tick, &mut evs);
                        for ev in evs.drain(..) { if raw { st.raw_ev(ev) } else { st.key(ev) } }
                        dirty = true;
                    }
                }
                wsproto::KEYEV => {
                    let (_wid, kev) = wsproto::parse_keyev(msg);
                    st.mods = kev.mods;
                    if !kev.down() { continue; }
                    if st.wants_raw() && st.dlg.is_none() {
                        // Location / Properties fields: the shared editor
                        // takes the key event (modifiers, word keys, …).
                        st.raw_keyev(&kev);
                    } else if st.wants_raw() {
                        // A toolkit dialog: its field takes the full editing
                        // model; Enter / Esc resolve it.
                        st.dlg_keyev(&kev);
                    } else if let Some(ev) = keys::from_keyev(&kev) {
                        st.key(ev);
                    }
                    dirty = true;
                }
                wsproto::MOUSE => {
                    let (kind, _wid, mx, my, btn) = wsproto::parse_mouse(msg);
                    // `wx` is the window x (toolkit widgets, which mirror
                    // themselves); everything else hit-tests in layout x.
                    let (wx, y) = (mx as i32 / us(), my as i32 / us());
                    // I-beam over editable fields (sent only on change).
                    if kind == wsproto::MOUSE_MOVE || kind == wsproto::MOUSE_PRESS {
                        pointer.set(server, window_id, st.cursor_at(wx, ui::lx(wx), y));
                    }
                    if st.dlg.is_some() {
                        if st.dialog_mouse(EventCtx::from_ws_mouse(kind, wx, y, btn)) { dirty = true; }
                        continue;
                    }
                    let x = ui::lx(wx);
                    match kind {
                        wsproto::MOUSE_MOVE => {
                            if btn & wsproto::MOUSE_LEFT != 0 { st.drag_motion(x, y); }
                            if st.hover_at(x, y) { dirty = true; }
                            if st.field_drag(EventCtx::from_ws_mouse(kind, wx, y, btn)) { dirty = true; }
                        }
                        wsproto::MOUSE_PRESS => {
                            let mut p = Pen::new(&mut canvas, ss * us());
                            st.press(&mut p, x, y);
                            dirty = true;
                        }
                        wsproto::MOUSE_RELEASE => {
                            st.drag_cand = None;
                            if st.field_drag(EventCtx::from_ws_mouse(kind, wx, y, btn)) { dirty = true; }
                        }
                        MOUSE_AUX_PRESS if btn & MOUSE_RIGHT != 0 => { st.right_press(x, y); dirty = true; }
                        MOUSE_AUX_PRESS if btn & wsproto::MOUSE_MIDDLE != 0 => { st.middle_press(x, y); dirty = true; }
                        _ => {}
                    }
                }
                wsproto::DND_OVER => {
                    let (_wid, x, y, _) = wsproto::parse_dnd_pos(msg);
                    if st.dnd_over(ui::lx(x as i32 / us()), y as i32 / us()) { dirty = true; }
                }
                wsproto::DND_LEAVE => { if st.dnd_leave() { dirty = true; } }
                wsproto::DND_PAYLOAD => {
                    if st.dnd_in.len() < wsproto::DND_MAX { st.dnd_in.extend_from_slice(wsproto::parse_dnd_chunk(msg)); }
                }
                wsproto::DND_DROP => {
                    let (_wid, x, y, copy) = wsproto::parse_dnd_pos(msg);
                    st.dnd_drop(ui::lx(x as i32 / us()), y as i32 / us(), copy);
                    dirty = true;
                }
                wsproto::DND_DONE => { st.dnd_done(); dirty = true; }
                wsproto::SCROLL => {
                    let (_wid, x, y, delta) = wsproto::parse_scroll(msg);
                    if st.wheel(ui::lx(x as i32 / us()), y as i32 / us(), delta as i32) { dirty = true; }
                }
                wsproto::RESIZE => {
                    // Maximize / resize-drag end: re-lay out at the new size
                    // (clamped to what the surface holds).
                    let (_wid, rw, rh) = wsproto::parse_resize(msg);
                    let (nw, nh) = wsproto::clamp_resize(rw, rh, sw, sh);
                    if (nw, nh) != phys {
                        phys = (nw, nh);
                        canvas.resize(nw * ss as u32, nh * ss as u32);
                        ui::set_size(nw as i32 / us(), nh as i32 / us());
                        st.relayout();
                        redraw(&mut canvas, &mut st);
                        // The diff-commit only covers rows whose pixels changed;
                        // the compositor needs the whole new area once.
                        sys::display_send_to(server, wsproto::commit(window_id, 0, 0, nw as u16, nh as u16).as_slice());
                    }
                }
                wsproto::CLOSEREQ => {
                    sys::display_send_to(server, wsproto::close(window_id).as_slice());
                    let _ = sys::shm_detach(shm as u64);
                    sys::exit(0);
                }
                _ => {}
            }
        }
        // A lone ESC (no sequence followed) becomes the Escape key.
        if kp.pending() {
            kp.flush(st.tick, &mut evs);
            for ev in evs.drain(..) {
                if st.wants_raw() { st.raw_ev(ev) } else { st.key(ev) }
                dirty = true;
            }
        }
        if let Some((label, count, payload)) = st.dnd_out.take() {
            sys::display_send_to(server, wsproto::dnd_start(window_id, count, label.as_bytes()).as_slice());
            for chunk in wsproto::dnd_data(payload.as_bytes()) {
                sys::display_send_to(server, chunk.as_slice());
            }
        }
        if let Some(op) = st.winreq.take() {
            sys::display_send_to(server, wsproto::winctl(window_id, op).as_slice());
        }
        if st.quit {
            sys::display_send_to(server, wsproto::close(window_id).as_slice());
            let _ = sys::shm_detach(shm as u64);
            sys::exit(0);
        }
        if mikro_gui::apptheme::poll() {
            // Theme / accent / UI scale / language changed: re-lay-out at the
            // same window size (a new locale may also flip the direction).
            ui::set_size(phys.0 as i32 / us(), phys.1 as i32 / us());
            st.relayout();
            st.full_redraw = true;
            dirty = true;
        }
        if st.search_tick() { dirty = true; }
        if st.expire_status() { dirty = true; }
        if st.tick_tip() { dirty = true; }
        // One pending icon-view thumbnail per frame.
        if !dirty && !st.thumb_want.is_empty() && st.load_one_thumb() { dirty = true; }
        if dirty { redraw(&mut canvas, &mut st); }
        st.tick = st.tick.wrapping_add(1);
        sys::sleep(1);
    }
}

/// The system UI scale (1 or 2): logical px = window px ÷ scale.
fn us() -> i32 {
    mikro_gui::apptheme::ui_scale()
}

/// The folder passed as argv[1], if any.
fn start_dir(argc: usize, argv: *const *const u8) -> Option<String> {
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
