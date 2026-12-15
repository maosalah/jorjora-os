//! MikroOS terminal — a standalone Ring-3 windowed app (window-server client).
//!
//! It renders the terminal grid into a shared-memory surface, registers a window
//! with the compositor over IPC, and commits dirty frames. Keyboard input arrives
//! as `KEY` events from the compositor and is fed to the line editor / running
//! child (which is still spawned and streamed via `SYS_TERM_*`). Pixels never
//! cross IPC — they live in the shared surface the compositor composites.

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

/// Terminal heap — its own backbuffer + glyph cache. Far smaller than the
/// compositor so several terminals fit in the kernel's heap at once.
pub const GUI_HEAP_SIZE: usize = 8 * 1024 * 1024;

use mikro_gui::sys;
#[path = "../../src/rt.rs"]
mod rt;
use mikro_gui::ttf;
use mikro_gui::canvas;
use mikro_gui::widget;
use mikro_gui::terminal_view;
use mikro_gui::settings;
use mikro_gui::wsproto;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use canvas::Canvas;
use widget::{DrawCtx, EditColors, EditResult, LineEdit, Rect, Theme, Widget};

const W: u32 = 680;
const H: u32 = 420;

// Each tab is an independent terminal session (own scrollback, line editor,
// running child, cwd). Only the active tab is fed keystrokes, ticked, rendered.
// The tab STRIP is drawn by the compositor in the title bar (single-row layout);
// the terminal just publishes its tabs over IPC and reacts to TABACTION clicks.
const MAX_TABS: usize = 8;

/// One terminal tab: its view, the cwd it was last at (so cwd is per-tab —
/// switching tabs `chdir`s back to that tab's directory), and an optional custom
/// name (overrides the cwd-derived label when set).
struct Tab {
    view: Box<terminal_view::Terminal>,
    cwd: String,
    name: Option<String>,
}

/// The content area a tab's view renders into. The tab strip now lives in the
/// compositor's title bar (single-row layout), so the view fills the whole
/// surface.
///
/// `w`×`h` are window pixels; the view lays out in logical units (÷ the
/// system UI scale) and is drawn through the canvas scale.
fn content_rect(w: u32, h: u32) -> Rect {
    let u = mikro_gui::apptheme::ui_scale() as u32;
    Rect::new(0, 0, w / u, h / u)
}

/// The label shown for a tab: its custom name if set, else the cwd basename.
fn tab_display(t: &Tab) -> String {
    match &t.name {
        Some(n) if !n.is_empty() => n.clone(),
        // A running program names its tab (like other terminals), else the cwd.
        _ => match t.view.job_name() {
            Some(j) => String::from(j),
            None => tab_label(&t.cwd),
        },
    }
}

/// End a tab rename: keep the typed name (an empty one restores the
/// automatic label) or, cancelled, put the old one back.
fn rename_finish(tab: &mut Tab, rename: &mut Option<TabRename>, keep: bool) {
    let Some(rn) = rename.take() else { return };
    tab.name = if keep {
        let t = rn.ed.value().trim();
        if t.is_empty() || (rn.old.is_none() && t == rn.init) { None } else { Some(String::from(t)) }
    } else {
        rn.old
    };
}

/// Open a new terminal WINDOW (a new process) starting in `cwd`.
fn new_window(cwd: &str) {
    let argv = alloc::format!("/Applications/terminal\0{}\0", cwd);
    let _ = sys::spawn_ex(argv.as_bytes(), None);
}

/// The start folder passed as argv[1], if it is an absolute path.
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

/// `chdir` to a tab's directory (NUL-terminated for the syscall).
fn chdir_to(cwd: &str) {
    let mut p = String::from(cwd);
    p.push('\0');
    sys::chdir(p.as_bytes());
}

/// Publish the current tab strip to the compositor (drawn in the title bar).
fn send_tabs(server: u64, wid: u32, tabs: &[Tab], active: usize) {
    let labels: Vec<String> = tabs.iter().map(tab_display).collect();
    let items: Vec<(bool, &str)> = labels.iter().map(|s| (true, s.as_str())).collect();
    sys::display_send_to(server, wsproto::tabs(wid, active as u8, &items).as_slice());
}

/// A signature of the visible tab state, so we only resend TABS on real change.
fn tabs_sig(tabs: &[Tab], active: usize) -> String {
    let mut s = alloc::format!("{}#{}|", active, tabs.len());
    for t in tabs {
        s.push_str(&tab_display(t));
        s.push('\u{1}');
    }
    s
}

/// Open a new tab inheriting the current cwd; it becomes active.
fn open_tab(tabs: &mut Vec<Tab>, active: &mut usize, cfg: &settings::TermConfig, cw: u32, ch: u32) {
    if tabs.len() >= MAX_TABS {
        return;
    }
    tabs[*active].cwd = current_cwd();
    let mut v = terminal_view::Terminal::new();
    v.set_bounds(content_rect(cw, ch));
    v.apply_config(cfg);
    tabs.push(Tab { view: v, cwd: current_cwd(), name: None });
    *active = tabs.len() - 1;
}

/// Close tab `idx`. Returns true if it was the last tab (caller should exit).
fn close_tab(tabs: &mut Vec<Tab>, active: &mut usize, idx: usize) -> bool {
    if tabs.len() <= 1 {
        return true;
    }
    if idx >= tabs.len() {
        return false;
    }
    tabs.remove(idx);
    if *active >= tabs.len() {
        *active = tabs.len() - 1;
    } else if idx < *active {
        *active -= 1;
    }
    chdir_to(&tabs[*active].cwd);
    false
}

/// Switch focus to tab `idx`.
fn select_tab(tabs: &mut [Tab], active: &mut usize, idx: usize) {
    if idx >= tabs.len() || idx == *active {
        return;
    }
    tabs[*active].cwd = current_cwd();
    *active = idx;
    chdir_to(&tabs[*active].cwd);
}

/// A short tab label: the basename of the cwd ("local" at the root, so a fresh
/// shell reads nicely instead of just "/").
fn tab_label(cwd: &str) -> String {
    let trimmed = cwd.trim_end_matches('/');
    if trimmed.is_empty() {
        return String::from("/");
    }
    // A home folder (/root, /Users/<name>) reads as "~", like other terminals.
    let is_home = trimmed == "/root"
        || trimmed.strip_prefix("/Users/").map_or(false, |rest| !rest.is_empty() && !rest.contains('/'));
    if is_home {
        return String::from("~");
    }
    String::from(trimmed.rsplit('/').next().unwrap_or(trimmed))
}

/// Query the process cwd into a `String` (falls back to "/").
fn current_cwd() -> String {
    let mut buf = [0u8; 256];
    let n = sys::getcwd(&mut buf);
    if n > 0 {
        String::from(core::str::from_utf8(&buf[..n as usize]).unwrap_or("/"))
    } else {
        String::from("/")
    }
}

/// Redraw the active tab's view into the shared surface (the tab strip is drawn
/// by the compositor in the title bar). Returns the row span `(y0, y1)` that
/// actually changed in the SHM surface — the damage rect to COMMIT — or `None`
/// when the frame is identical (no commit needed at all).
fn render(tabs: &mut [Tab], active: usize, canvas: &mut Canvas, theme: &Theme, rename: Option<&mut TabRename>) -> Option<(u32, u32)> {
    {
        let mut ctx = DrawCtx { canvas, theme };
        tabs[active].view.draw(&mut ctx);
    }
    if let Some(rn) = rename {
        draw_rename(canvas, theme, tabs[active].view.bounds(), rn);
    }
    // Diff-present: copy only the changed rows into the mapped SHM surface and
    // report their span, so the compositor recomposes just those rows instead
    // of the whole window (a blinking cursor is ~1 text row, not 680×420).
    canvas.present_diff()
}

/// Renaming the active tab (Ctrl+E): the editor, the name before, and the
/// field's rect as last drawn (logical px).
struct TabRename {
    ed: LineEdit,
    old: Option<String>,
    /// The label the field started with (kept as-is = no custom name).
    init: String,
    field: Rect,
}

/// The rename bar: a small card at the top of the content with the field.
fn draw_rename(canvas: &mut Canvas, theme: &Theme, b: Rect, rn: &mut TabRename) {
    let w = (b.w as i32 - 24).clamp(120, 380);
    let h = 44;
    let x = b.x + (b.w as i32 - w) / 2;
    let y = b.y + 40;
    let dark = theme.is_dark();
    let card = if dark { 0x2A2D37 } else { 0xFFFFFF };
    canvas.soft_shadow_round(x, y, w as u32, h as u32, 10, 3, 10, 0x40);
    canvas.fill_round_rect_aa(x, y, w as u32, h as u32, 10, card);
    let px = theme.px(13);
    let label = mikro_gui::i18n::tr("term.tab_name");
    let lw = canvas.measure_text_px(label, px);
    let rtl = mikro_gui::i18n::is_rtl();
    let lx = if rtl { x + w - 12 - lw } else { x + 12 };
    canvas.draw_text_px(lx, y + (h - px as i32) / 2, label, theme.muted, px);
    let fw = (w - lw - 36).max(40);
    let fx = if rtl { x + 12 } else { x + w - 12 - fw };
    let f = Rect::new(fx, y + 7, fw as u32, (h - 14) as u32);
    canvas.fill_round_rect_aa(f.x, f.y, f.w, f.h, 7, if dark { 0x1F222B } else { 0xEFF1F7 });
    canvas.stroke_round_rect_aa(f.x, f.y, f.w, f.h, 7, theme.accent);
    rn.field = f;
    rn.ed.draw(canvas, f.inset(7, 2), px, &EditColors::from_theme(theme), true);
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    sys::debug(b"[terminal] starting (window-server client)");
    // New Window / Move Tab to New Window: start in the given folder.
    if let Some(dir) = start_dir(argc, argv) {
        chdir_to(&dir);
    }

    // 1) Shared-memory surface sized to the whole SCREEN once (the stride). We
    // render the window content into its top-left sub-region; resizing just changes
    // that sub-region — no new allocation, so no leaked kernel frames on resize.
    let (sw, sh) = match sys::fb_info() {
        Some(i) => (i.width.max(W), i.height.max(H)),
        None => (1024u32, 768u32),
    };
    let id = sys::shm_create((sw * sh * 4) as usize);
    if id <= 0 {
        sys::debug(b"[terminal] shm_create failed");
        return 1;
    }
    let map = match sys::shm_attach(id as u64) {
        Some(m) => m,
        None => {
            sys::debug(b"[terminal] shm_attach failed");
            return 1;
        }
    };
    sys::debug(alloc::format!("[terminal] shm attached: id={} addr={:#x} size={}", id, map.ptr, map.size).as_bytes());

    // The SHM is already zero-filled (black) by shm_create, so the window can be
    // registered and shown immediately — no canvas/fill needed yet. All the
    // expensive work (canvas alloc, TTF parse, first render) is deferred to AFTER
    // registration to minimize the time between clicking the icon and the window
    // appearing.
    sys::debug(b"[terminal] t1: shm ready");

    // Selectable terminal TEXT fonts (index matches FONT_NAMES in terminal_view):
    // JetBrains Mono (a real monospace face — the default), its Bold, and the
    // proportional Noto Sans / Condensed. The window chrome (menu bar,
    // Preferences) always uses Noto Sans; the text face is the canvas's
    // alternate font, swapped in by `Terminal::draw` for the transcript.
    static FONT_PATHS: [&[u8]; 4] = [
        b"/etc/system/assets/fonts/JetBrainsMono-Regular.ttf\0",
        b"/etc/system/assets/fonts/JetBrainsMono-Bold.ttf\0",
        b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0",
        b"/etc/system/assets/fonts/NotoSans_Condensed-Regular.ttf\0",
    ];
    const UI_FONT: &[u8] = b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0";
    fn load_ui_font(canvas: &mut Canvas) {
        if let Some(f) = sys::read_file_all(UI_FONT).and_then(|b| ttf::Ttf::load(&b)) {
            canvas.set_ttf(f);
        }
    }
    fn load_font(canvas: &mut Canvas, idx: usize) {
        let path = FONT_PATHS[idx.min(FONT_PATHS.len() - 1)];
        if let Some(f) = sys::read_file_all(path).and_then(|b| ttf::Ttf::load(&b)) {
            canvas.set_alt_ttf(f);
        }
    }

    // 3) Find the compositor (it may still be starting up) and register.
    let mut server = 0u64;
    for _ in 0..3000 {
        server = sys::display_server_pid();
        if server != 0 {
            break;
        }
        sys::sleep(1);
    }
    if server == 0 {
        sys::debug(b"[terminal] no compositor found");
        return 1;
    }
    mikro_gui::apptheme::init();
    let u0 = mikro_gui::apptheme::ui_scale() as u32;
    let (iw, ih) = ((W * u0).min(sw), (H * u0).min(sh));
    // KEYEV: key codes + modifiers, so Ctrl+Tab, Ctrl+Shift+T/W/N/C/V/P, Ctrl+, and
    // Ctrl+digits work; everything else is fed to the shell as its bytes.
    let reg = wsproto::register_ex(iw as u16, ih as u16, sw as u16, id as u64, b"Terminal", wsproto::REG_KEY_EVENTS, 0);
    sys::display_send_to(server, reg.as_slice());

    // 4) Await REGISTERED to learn our window id.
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
    sys::debug(alloc::format!("[terminal] window registered: window_id={} shm_id={} pid={}", window_id, id, sys::getpid()).as_bytes());

    // 5) Now do the expensive setup (canvas alloc, TTF parse, first render) and
    // commit the real content — the window is already on screen, so this fills it.
    let mut canvas = Canvas::new(iw, ih);
    canvas.set_mapped_fb(map.ptr as *mut u32, sw as usize);
    load_ui_font(&mut canvas);
    sys::debug(b"[terminal] content ready");
    canvas.set_scale(u0 as i32);
    let mut theme = mikro_gui::apptheme::theme();
    // Load persisted appearance settings (theme/font/size/cursor) before the first
    // render so the window appears already styled. `cfg` is retained so we can
    // detect later edits (made by the settings window) and re-apply them live.
    let mut cfg = settings::TermConfig::load();

    let mut cur_w = iw;
    let mut cur_h = ih;
    // The terminal hosts one or more tabs, each an independent session.
    let mut tabs: Vec<Tab> = Vec::new();
    {
        let mut v = terminal_view::Terminal::new();
        v.set_bounds(content_rect(cur_w, cur_h));
        v.apply_config(&cfg);
        tabs.push(Tab { view: v, cwd: current_cwd(), name: None });
    }
    let mut active = 0usize;
    load_font(&mut canvas, cfg.font as usize);
    let _ = render(&mut tabs, active, &mut canvas, &theme, None);
    sys::debug(b"[terminal] t3: first content rendered");
    // First commit is always the full window (the compositor hasn't shown any
    // of it yet), regardless of what the diff said.
    sys::display_send_to(server, wsproto::commit(window_id, 0, 0, iw as u16, ih as u16).as_slice());
    // Publish the initial tab strip to the compositor (drawn in the title bar).
    send_tabs(server, window_id, &tabs, active);
    let mut last_tabs = tabs_sig(&tabs, active);
    // Background opacity (Preferences → Background): the compositor composites
    // the window at this alpha. It registers us opaque, so only send a change.
    let mut sent_alpha: u8 = 255;
    fn sync_alpha(server: u64, window_id: u32, a: u8, sent: &mut u8) {
        if a != *sent {
            *sent = a;
            sys::display_send_to(server, wsproto::winctl_arg(window_id, wsproto::WINCTL_OPACITY, a).as_slice());
        }
    }
    sync_alpha(server, window_id, tabs[active].view.window_alpha(), &mut sent_alpha);
    let mut rename: Option<TabRename> = None; // active tab is being renamed (Ctrl+E)

    // 6) Event + render loop.
    let mut cfg_poll = 0u32; // throttles the /etc/terminal.conf live-reload poll
    let mut srv_check = 0u32; // throttles the window-server liveness check
    let mut pointer = sys::PointerShape::new(); // I-beam over text, arrow elsewhere
    let mut mods = 0u8; // last KEYEV modifiers (Shift+click extends in the rename field)
    loop {
        let mut dirty = false;
        // (B-4) A compositor restarted by serviced re-adopts this window: the
        // client library re-registers it transparently (sys::display_send_to /
        // msgrecv_from_server), so follow the new server instead of exiting.
        srv_check = srv_check.wrapping_add(1);
        if srv_check % 60 == 0 {
            let now = sys::display_server_pid();
            if now != 0 && now != server {
                sys::debug(b"[terminal] window server restarted; window re-adopted by the new compositor");
                server = now;
                sent_alpha = 255; // the new compositor adopted us opaque
                pointer.reset(); // ...and doesn't know our pointer shape
            }
        }
        // Event-driven pacing: block the FIRST receive up to one tick — woken the
        // instant a key/resize/close arrives (sub-tick input latency), and the
        // loop sleeps between frames instead of busy-`yield`ing a core while a
        // child streams. Drain the rest non-blocking. Child output (view.tick)
        // and config polling still run each iteration.
        let mut first = true;
        loop {
            let (n, _from) = if first {
                sys::msgrecv_from_server_timeout(&mut buf, 1)
            } else {
                sys::msgrecv_from_server(&mut buf)
            };
            first = false;
            if n == 0 {
                break;
            }
            // Keys: legacy KEY bytes, or KEYEV — tab / window chords are handled
            // here, everything else goes to the shell as the bytes it types.
            let mut key_bytes: Vec<u8> = Vec::new();
            let mut is_key = false;
            match wsproto::tag(&buf[..n]) {
                wsproto::KEY => {
                    is_key = true;
                    key_bytes.extend_from_slice(wsproto::parse_key(&buf[..n]).1);
                }
                wsproto::KEYEV => {
                    let (_wid, k) = wsproto::parse_keyev(&buf[..n]);
                    mods = k.mods;
                    if k.down() && rename.is_some() {
                        // Renaming: the field edits (caret, selection, clipboard).
                        if let Some(rn) = rename.as_mut() {
                            match rn.ed.key_event(&k) {
                                EditResult::Submit => rename_finish(&mut tabs[active], &mut rename, true),
                                EditResult::Cancel => rename_finish(&mut tabs[active], &mut rename, false),
                                EditResult::Changed => tabs[active].name = Some(String::from(rn.ed.value())),
                                _ => {}
                            }
                        }
                        dirty = true;
                        continue;
                    }
                    if k.down() {
                        is_key = true;
                        let ctrl = k.mods & sys::KMOD_CTRL != 0;
                        let shift = k.mods & sys::KMOD_SHIFT != 0;
                        let letter = |c: u8| k.code == sys::KEY_A + (c - b'a');
                        let digit = k.code.wrapping_sub(sys::KEY_1) as usize;
                        if rename.is_none() && ctrl && k.code == sys::KEY_TAB {
                            let n_t = tabs.len();
                            let t = if shift { (active + n_t - 1) % n_t } else { (active + 1) % n_t };
                            select_tab(&mut tabs, &mut active, t);
                        } else if rename.is_none() && ctrl && shift && letter(b't') {
                            open_tab(&mut tabs, &mut active, &cfg, cur_w, cur_h);
                        } else if rename.is_none() && ctrl && shift && letter(b'w') {
                            key_bytes.push(0x17); // same as Ctrl+W
                        } else if rename.is_none() && ctrl && shift && letter(b'n') {
                            new_window(&current_cwd());
                        } else if rename.is_none() && ctrl && shift && letter(b'c') {
                            tabs[active].view.copy();
                        } else if rename.is_none() && ctrl && shift && letter(b'v') {
                            tabs[active].view.paste();
                        } else if rename.is_none() && ctrl && (shift && letter(b'p') || k.code == sys::KEY_OTHER && k.len == 1 && k.bytes[0] == b',') {
                            // Ctrl+, / Ctrl+Shift+P — Terminal Preferences.
                            tabs[active].view.open_settings();
                        } else if rename.is_none() && ctrl && !shift && digit < 9 && digit < tabs.len() && tabs.len() > 1 {
                            select_tab(&mut tabs, &mut active, digit);
                        } else {
                            key_bytes.extend_from_slice(&k.bytes[..k.len as usize]);
                        }
                    }
                }
                _ => {}
            }
            if is_key {
                for &b in key_bytes.iter() {
                    if let Some(rn) = rename.as_mut() {
                        // Rename mode (legacy key bytes): edit the name live.
                        match rn.ed.key_byte(b) {
                            EditResult::Submit => rename_finish(&mut tabs[active], &mut rename, true),
                            EditResult::Changed => tabs[active].name = Some(String::from(rn.ed.value())),
                            _ => {}
                        }
                        continue;
                    }
                    match b {
                        // Ctrl+T — open a new tab (inherits the current cwd).
                        0x14 => open_tab(&mut tabs, &mut active, &cfg, cur_w, cur_h),
                        // Ctrl+W — close the active tab (last tab → close window).
                        0x17 => {
                            let cur = active;
                            if close_tab(&mut tabs, &mut active, cur) {
                                sys::display_send_to(server, wsproto::close(window_id).as_slice());
                                let _ = sys::shm_detach(id as u64);
                                sys::exit(0);
                            }
                        }
                        // Ctrl+E — rename the active tab (type a name, Enter to keep).
                        0x05 => {
                            let old = tabs[active].name.clone();
                            let init = tab_display(&tabs[active]);
                            let mut ed = LineEdit::with_text(&init).max_bytes(40);
                            ed.select_all();
                            rename = Some(TabRename { ed, old, init, field: Rect::new(0, 0, 0, 0) });
                        }
                        _ => {
                            tabs[active].view.on_key(b);
                        }
                    }
                }
                dirty = true;
                continue;
            }
            match wsproto::tag(&buf[..n]) {
                wsproto::RESIZE => {
                    let (_wid, nw, nh) = wsproto::parse_resize(&buf[..n]);
                    if nw > 0 && nh > 0 {
                        canvas.resize(nw as u32, nh as u32);
                        canvas.set_mapped_fb(map.ptr as *mut u32, sw as usize);
                        cur_w = nw as u32;
                        cur_h = nh as u32;
                        for t in tabs.iter_mut() {
                            t.view.set_bounds(content_rect(cur_w, cur_h));
                        }
                        dirty = true;
                    }
                }
                wsproto::TABACTION => {
                    // The compositor reports a title-bar tab click (it owns the strip).
                    let (_wid, action, idx) = wsproto::parse_tabaction(&buf[..n]);
                    match action {
                        wsproto::TAB_NEW => open_tab(&mut tabs, &mut active, &cfg, cur_w, cur_h),
                        wsproto::TAB_SELECT => select_tab(&mut tabs, &mut active, idx as usize),
                        wsproto::TAB_CLOSE => {
                            if close_tab(&mut tabs, &mut active, idx as usize) {
                                sys::display_send_to(server, wsproto::close(window_id).as_slice());
                                let _ = sys::shm_detach(id as u64);
                                sys::exit(0);
                            }
                        }
                        _ => {}
                    }
                    rename_finish(&mut tabs[active], &mut rename, true);
                    dirty = true;
                }
                wsproto::MOUSE => {
                    let (kind, _wid, mx, my, _btn) = wsproto::parse_mouse(&buf[..n]);
                    let us = mikro_gui::apptheme::ui_scale() as i16;
                    let (mx, my) = (mx / us, my / us);
                    if kind == wsproto::MOUSE_MOVE || kind == wsproto::MOUSE_PRESS {
                        // I-beam over the rename field / the text grid, arrow over
                        // the chrome (menu bar, scrollbar, dropdowns, Preferences).
                        let (x, y) = (mx as i32, my as i32);
                        let over_text = match rename.as_ref() {
                            Some(rn) => rn.field.contains(x, y),
                            None => tabs[active].view.cursor_hint(x, y) == widget::CursorKind::Text,
                        };
                        pointer.text_if(server, window_id, over_text);
                    }
                    // Press starts a click / scrollbar grab; MOVE (delivered while the
                    // button is held) drags the scrollbar thumb; RELEASE ends the drag.
                    // The rename field: caret / selection; a click elsewhere keeps the name.
                    if let Some(rn) = rename.as_mut() {
                        let (x, y) = (mx as i32, my as i32);
                        match kind {
                            wsproto::MOUSE_PRESS if rn.field.contains(x, y) => {
                                rn.ed.press(x, y, mods & sys::KMOD_SHIFT != 0, sys::vdso_uptime_ms());
                                dirty = true;
                                continue;
                            }
                            wsproto::MOUSE_MOVE if rn.ed.is_dragging() => {
                                if rn.ed.drag(x, y) {
                                    dirty = true;
                                }
                                continue;
                            }
                            wsproto::MOUSE_RELEASE if rn.ed.is_dragging() => {
                                rn.ed.release();
                                dirty = true;
                                continue;
                            }
                            wsproto::MOUSE_PRESS => {
                                rename_finish(&mut tabs[active], &mut rename, true);
                                dirty = true;
                            }
                            _ => {}
                        }
                    }
                    let changed = match kind {
                        wsproto::MOUSE_PRESS => tabs[active].view.on_mouse(mx as i32, my as i32, true),
                        wsproto::MOUSE_MOVE => tabs[active].view.on_mouse_move(mx as i32, my as i32),
                        wsproto::MOUSE_RELEASE => tabs[active].view.on_mouse_up(),
                        _ => false,
                    };
                    if changed {
                        dirty = true;
                    }
                    // A font change requested from the active tab's gear panel:
                    // reload the canvas TTF so subsequent renders use it.
                    if let Some(fi) = tabs[active].view.take_font_request() {
                        load_font(&mut canvas, fi);
                        dirty = true;
                    }
                }
                wsproto::SCROLL => {
                    // Mouse wheel over the window: scroll the scrollback. delta > 0 is
                    // up/away (into history); 3 lines per notch feels natural.
                    let (_wid, _mx, _my, delta) = wsproto::parse_scroll(&buf[..n]);
                    if tabs[active].view.scroll_lines(delta as i32 * 3) {
                        dirty = true;
                    }
                }
                wsproto::CLOSEREQ => {
                    sys::display_send_to(server, wsproto::close(window_id).as_slice());
                    let _ = sys::shm_detach(id as u64);
                    sys::exit(0);
                }
                wsproto::SETTINGS => {
                    // Title-bar gear: the Preferences sheet inside this window (its
                    // edits are saved to /etc/terminal.conf, which every terminal
                    // window polls) — no separate settings process.
                    tabs[active].view.open_settings();
                    dirty = true;
                }
                // FOCUS: the terminal is keyboard-driven; ignore for now.
                _ => {}
            }
        }
        // A menu action from the active tab that touches tab/window lifecycle
        // (terminal.rs owns the tab list + the window).
        if let Some(act) = tabs[active].view.take_host_action() {
            use terminal_view::HostAction::*;
            match act {
                NewTab => open_tab(&mut tabs, &mut active, &cfg, cur_w, cur_h),
                CloseTab => {
                    let cur = active;
                    if close_tab(&mut tabs, &mut active, cur) {
                        sys::display_send_to(server, wsproto::close(window_id).as_slice());
                        let _ = sys::shm_detach(id as u64);
                        sys::exit(0);
                    }
                }
                NextTab => {
                    let next = (active + 1) % tabs.len();
                    select_tab(&mut tabs, &mut active, next);
                }
                PrevTab => {
                    let prev = (active + tabs.len() - 1) % tabs.len();
                    select_tab(&mut tabs, &mut active, prev);
                }
                Quit => {
                    sys::display_send_to(server, wsproto::close(window_id).as_slice());
                    let _ = sys::shm_detach(id as u64);
                    sys::exit(0);
                }
                NewWindow => new_window(&current_cwd()),
                MoveTabToWindow => {
                    // Re-open the tab's folder in its own window, then close it here.
                    new_window(&current_cwd());
                    let cur = active;
                    if close_tab(&mut tabs, &mut active, cur) {
                        sys::display_send_to(server, wsproto::close(window_id).as_slice());
                        let _ = sys::shm_detach(id as u64);
                        sys::exit(0);
                    }
                }
            }
            rename_finish(&mut tabs[active], &mut rename, true);
            dirty = true;
        }

        // Drain the active tab's running child output (streams into the grid).
        if tabs[active].view.tick() {
            dirty = true;
        }
        // Periodically re-read the config: the settings window writes
        // /etc/terminal.conf, and polling lets its changes apply live without a
        // dedicated IPC channel. Cheap (a small file) and throttled to ~1/sec.
        cfg_poll += 1;
        if cfg_poll >= 60 {
            cfg_poll = 0;
            let fresh = settings::TermConfig::load();
            if fresh != cfg {
                cfg = fresh;
                let mut font_changed = false;
                for t in tabs.iter_mut() {
                    font_changed |= t.view.apply_config(&cfg);
                }
                if font_changed {
                    load_font(&mut canvas, cfg.font as usize);
                }
                dirty = true;
            }
        }
        // The system switched light / dark: the Auto theme and the toolkit
        // chrome follow it.
        if mikro_gui::apptheme::poll() {
            theme = mikro_gui::apptheme::theme();
            canvas.set_scale(mikro_gui::apptheme::ui_scale());
            for t in tabs.iter_mut() {
                t.view.set_bounds(content_rect(cur_w, cur_h));
            }
            dirty = true;
        }
        if dirty {
            // Keep the active tab's label in sync with the live cwd (after `cd`).
            tabs[active].cwd = current_cwd();
            // Commit only the row span that actually changed (full width — the
            // dominant updates are text rows); an identical frame commits nothing.
            if let Some((y0, y1)) = render(&mut tabs, active, &mut canvas, &theme, rename.as_mut()) {
                sys::display_send_to(
                    server,
                    wsproto::commit(window_id, 0, y0 as u16, cur_w as u16, (y1 - y0) as u16).as_slice(),
                );
            }
            // Republish the tab strip to the compositor only when it actually
            // changed (count / active / a label) to avoid flooding its mailbox.
            let sig = tabs_sig(&tabs, active);
            if sig != last_tabs {
                last_tabs = sig;
                send_tabs(server, window_id, &tabs, active);
            }
            sync_alpha(server, window_id, tabs[active].view.window_alpha(), &mut sent_alpha);
        }
        // Frame pacing is handled by the blocking first-receive at the top of the
        // loop (≤ one tick, or immediately on a message), so there's no busy-yield
        // or fixed sleep here — output still streams at ~100 Hz while a child runs.
    }
}
