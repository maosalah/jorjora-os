//! MikroOS Terminal Settings — a standalone Ring-3 window for editing the
//! terminal's appearance (theme, font, text size, cursor style).
//!
//! It is a window-server client just like the terminal: it renders into a shared
//! surface and registers with the compositor. Every click updates an in-memory
//! `TermConfig` and writes it to `/etc/terminal.conf`, which the terminal polls
//! and re-applies live. Launched by the terminal when its title-bar gear is
//! clicked (and pinnable from the dock).

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

// Room for a full-screen canvas after a maximize (1024×768 = 3 MiB; the old
// buffer is freed only after the new one is allocated) plus the font.
pub const GUI_HEAP_SIZE: usize = 8 * 1024 * 1024;

use mikro_gui::sys;
#[path = "../../src/rt.rs"]
mod rt;
use mikro_gui::ttf;
use mikro_gui::canvas;
use mikro_gui::widget;
use mikro_gui::settings;
use mikro_gui::wsproto;

use canvas::Canvas;
use mikro_gui::i18n::{is_rtl, mirror_rect, tr};
use settings::{TermConfig, CURSOR_BAR, CURSOR_BLOCK, CURSOR_UNDERLINE};
use widget::Rect;

const W: u32 = 440;
const H: u32 = 420;
// Smallest content size we lay out for (the compositor's minimum window).
const MIN_W: u32 = 258;
const MIN_H: u32 = 115;

// Palette: follows the system light / dark appearance and accent.
use mikro_gui::apptheme::pick;
fn bg() -> u32 { pick(0xFFFFFF, 0x1C1F27) }
fn panel() -> u32 { pick(0xF1F2F6, 0x2A2E3A) }
fn line() -> u32 { pick(0xE4E6EE, 0x343846) }
fn fg() -> u32 { pick(0x1B2230, 0xE8EAF1) }
fn dim() -> u32 { pick(0x6A7286, 0x9599AB) }
fn accent() -> u32 { mikro_gui::design::color::accent() }

// The option groups (i18n keys, shared with Settings → Appearance). Each
// button's index maps to a stored value (see `layout`).
const THEMES: [&str; 6] = ["settings.term_auto", "settings.mode_dark", "settings.mode_light", "settings.term_solar", "settings.term_matrix", "settings.term_nord"];
/// Swatch colours (bg, fg) per terminal theme button (Auto: split).
const THEME_SWATCH: [(u32, u32); 6] = [
    (0xF6F7F9, 0x10131C),
    (0x10131C, 0xCAD3E6),
    (0xF6F7F9, 0x2B2F3A),
    (0x002B36, 0x93A1A1),
    (0x020A02, 0x33FF66),
    (0x2E3440, 0xD8DEE9),
];
const FONTS: [&str; 4] = ["settings.font_mono", "settings.font_mono_bold", "settings.font_sans", "settings.font_cond"];
const SIZES: [&str; 4] = ["settings.size_s", "settings.size_m", "settings.size_l", "settings.size_xl"];
const CURSORS: [&str; 3] = ["settings.cursor_block", "settings.cursor_underline", "settings.cursor_bar"];

/// A clickable option button with its group id and value.
#[derive(Clone, Copy)]
struct Btn {
    rect: Rect,
    group: u8, // 0=theme 1=font 2=size 3=cursor
    /// Position within its group (theme swatch lookup).
    idx: u8,
    value: u8,
    label: &'static str,
}

/// Build the button layout in the current locale (rebuilt on resize and on a
/// language change). Buttons flow left-to-right and are then mirrored for RTL
/// (first button at the right edge). Each group reserves a label row above
/// its buttons.
fn layout(canvas: &mut Canvas, win_w: u32) -> alloc::vec::Vec<Btn> {
    let win_w = win_w.max(MIN_W) as i32;
    let mut v = alloc::vec::Vec::new();
    let pad = 18i32;
    let mut y = 64i32;
    let groups: [(u8, &[&'static str]); 4] = [(0, &THEMES), (1, &FONTS), (2, &SIZES), (3, &CURSORS)];
    let area = Rect::new(0, 0, win_w as u32, 0);
    for (gid, keys) in groups {
        y += 26; // section label row
        let mut x = pad;
        let bh = 28u32;
        for (i, &key) in keys.iter().enumerate() {
            let lab = tr(key);
            let tw = canvas.measure_text_px(lab, 14);
            let bw = (tw + 28).max(40) as u32 + if gid == 0 { 22 } else { 0 };
            if x + bw as i32 > win_w - pad && x > pad {
                x = pad;
                y += bh as i32 + 8;
            }
            // Theme button 0 is "Auto" (THEME_AUTO); the rest are 0-based themes.
            let value = if gid == 0 { if i == 0 { mikro_gui::settings::THEME_AUTO } else { (i - 1) as u8 } } else { i as u8 };
            let rect = mirror_rect(Rect::new(x, y, bw, bh), area);
            v.push(Btn { rect, group: gid, idx: i as u8, value, label: lab });
            x += bw as i32 + 8;
        }
        y += bh as i32 + 16;
    }
    v
}

fn group_label(gid: u8) -> &'static str {
    match gid {
        0 => tr("settings.tab.theme"),
        1 => tr("settings.font"),
        2 => tr("settings.text_size"),
        _ => tr("settings.cursor"),
    }
}

/// x for `text` at the leading edge of the window (18 px inset): left for
/// LTR, right-aligned for RTL.
fn lead_x(canvas: &mut Canvas, cw: u32, text: &str, px: u32) -> i32 {
    if is_rtl() { cw as i32 - 18 - canvas.measure_text_px(text, px) } else { 18 }
}

fn current_value(cfg: &TermConfig, gid: u8) -> u8 {
    match gid {
        0 => cfg.theme,
        1 => cfg.font,
        2 => cfg.size,
        _ => cfg.cursor,
    }
}

fn set_value(cfg: &mut TermConfig, gid: u8, value: u8) {
    match gid {
        0 => cfg.theme = value,
        1 => cfg.font = value,
        2 => cfg.size = value,
        _ => {
            cfg.cursor = match value {
                1 => CURSOR_UNDERLINE,
                2 => CURSOR_BAR,
                _ => CURSOR_BLOCK,
            }
        }
    }
}

fn render(canvas: &mut Canvas, cfg: &TermConfig, btns: &[Btn], cw: u32, ch: u32) {
    let (cw, ch) = (cw.max(MIN_W), ch.max(MIN_H));
    canvas.fill_rect(0, 0, cw, ch, bg());
    let title = tr("tset.title");
    let tx = lead_x(canvas, cw, title, 18);
    canvas.draw_text_px(tx, 18, title, fg(), 18);
    canvas.fill_rect(18, 46, cw.saturating_sub(36), 1, line());

    // Section labels + buttons. The label for a group is drawn just above its
    // first button row (the layout reserves a row for it).
    let mut drawn_label = [false; 4];
    for b in btns {
        if !drawn_label[b.group as usize] {
            drawn_label[b.group as usize] = true;
            let gl = group_label(b.group);
            let gx = lead_x(canvas, cw, gl, 13);
            canvas.draw_text_px(gx, b.rect.y - 24, gl, dim(), 13);
        }
        let selected = current_value(cfg, b.group) == b.value;
        let bgc = if selected { accent() } else { panel() };
        canvas.fill_round_rect_aa(b.rect.x, b.rect.y, b.rect.w, b.rect.h, 8, bgc);
        let tcol = if selected { 0xFFFFFF } else { fg() };
        let tw = canvas.measure_text_px(b.label, 14);
        let mut tx = b.rect.x + (b.rect.w as i32 - tw) / 2;
        if b.group == 0 {
            // A small swatch of the theme's background / text colours, on the
            // button's leading side.
            let k = (b.idx as usize).min(THEME_SWATCH.len() - 1);
            let (sbg, sfg) = THEME_SWATCH[k];
            let sx = if is_rtl() { b.rect.x + b.rect.w as i32 - 9 - 14 } else { b.rect.x + 9 };
            let sy = b.rect.y + 7;
            canvas.fill_round_rect_aa(sx, sy, 14, 14, 4, sbg);
            if k == 0 {
                canvas.fill_rect(sx + 7, sy + 1, 6, 12, sfg);
            } else {
                canvas.fill_rect(sx + 3, sy + 6, 8, 2, sfg);
            }
            tx += if is_rtl() { -10 } else { 10 };
        }
        canvas.draw_text_px(tx, b.rect.y + 6, b.label, tcol, 14);
    }

    // Footer, wrapped to at most two lines above the bottom edge.
    let lines = mikro_gui::widget::wrap_text_px(canvas, tr("tset.footer"), 12, cw as i32 - 36);
    let n = lines.len().min(2) as i32;
    for (i, l) in lines.iter().take(2).enumerate() {
        let lx = lead_x(canvas, cw, l, 12);
        canvas.draw_text_px(lx, ch as i32 - 10 - (n - i as i32) * 16, l, dim(), 12);
    }
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    sys::debug(b"[settings] starting (terminal settings window)");
    mikro_gui::apptheme::init();

    // Shared surface sized to the whole SCREEN once (sw = stride): the window
    // renders into its top-left sub-region, so a maximize/resize just changes
    // that sub-region — no reallocation (same scheme as the terminal).
    let (sw, sh) = match sys::fb_info() {
        Some(i) => (i.width.max(W), i.height.max(H)),
        None => (1024u32, 768u32),
    };
    let shm = sys::shm_create((sw * sh * 4) as usize);
    if shm <= 0 {
        sys::debug(b"[settings] shm_create failed");
        return 1;
    }
    let map = match sys::shm_attach(shm as u64) {
        Some(m) => m,
        None => {
            sys::debug(b"[settings] shm_attach failed");
            return 1;
        }
    };

    let mut server = 0u64;
    for _ in 0..3000 {
        server = sys::display_server_pid();
        if server != 0 {
            break;
        }
        sys::sleep(1);
    }
    if server == 0 {
        sys::debug(b"[settings] no compositor found");
        return 1;
    }
    // Logical layout × the system UI scale (drawn through the canvas scale).
    let u = mikro_gui::apptheme::ui_scale() as u32;
    let reg = wsproto::register((W * u).min(sw) as u16, (H * u).min(sh) as u16, sw as u16, shm as u64, b"Settings");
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

    let mut canvas = Canvas::new((W * u).min(sw), (H * u).min(sh));
    canvas.set_mapped_fb(map.ptr as *mut u32, sw as usize);
    canvas.set_scale(u as i32);
    if let Some(f) = sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0")
        .and_then(|b| ttf::Ttf::load(&b))
    {
        canvas.set_ttf(f);
    }

    let mut cfg = TermConfig::load();
    // Physical window size; the layout works in logical units (÷ scale).
    let (mut cur_w, mut cur_h) = ((W * u).min(sw), (H * u).min(sh));
    let lg = |v: u32| v / mikro_gui::apptheme::ui_scale() as u32;
    let mut btns = layout(&mut canvas, lg(cur_w));
    render(&mut canvas, &cfg, &btns, lg(cur_w), lg(cur_h));
    canvas.present();
    sys::display_send_to(server, wsproto::commit(window_id, 0, 0, cur_w as u16, cur_h as u16).as_slice());

    loop {
        let mut dirty = false;
        loop {
            let (n, _from) = sys::msgrecv_from_server(&mut buf);
            if n == 0 {
                break;
            }
            match wsproto::tag(&buf[..n]) {
                wsproto::MOUSE => {
                    let (kind, _wid, mx, my, btn) = wsproto::parse_mouse(&buf[..n]);
                    // Left button only: right/middle arrive as MOUSE_AUX_* kinds,
                    // and `btn` is a bitmask, so check the left bit explicitly.
                    if kind == wsproto::MOUSE_PRESS && btn & wsproto::MOUSE_LEFT != 0 {
                        let us = mikro_gui::apptheme::ui_scale();
                        for b in &btns {
                            if b.rect.contains(mx as i32 / us, my as i32 / us) {
                                set_value(&mut cfg, b.group, b.value);
                                cfg.save();
                                dirty = true;
                                break;
                            }
                        }
                    }
                }
                wsproto::RESIZE => {
                    // Maximize / resize-drag end: re-flow the buttons at the new
                    // size, then present + COMMIT the whole new area (present_diff
                    // would skip rows that match stale surface contents).
                    let (_wid, rw, rh) = wsproto::parse_resize(&buf[..n]);
                    let (nw, nh) = wsproto::clamp_resize(rw, rh, sw, sh);
                    cur_w = nw;
                    cur_h = nh;
                    canvas.resize(nw, nh);
                    canvas.set_mapped_fb(map.ptr as *mut u32, sw as usize);
                    btns = layout(&mut canvas, lg(cur_w));
                    render(&mut canvas, &cfg, &btns, lg(cur_w), lg(cur_h));
                    canvas.present();
                    sys::display_send_to(server, wsproto::commit(window_id, 0, 0, nw as u16, nh as u16).as_slice());
                }
                wsproto::CLOSEREQ => {
                    sys::display_send_to(server, wsproto::close(window_id).as_slice());
                    let _ = sys::shm_detach(shm as u64);
                    sys::exit(0);
                }
                _ => {}
            }
        }
        // Appearance, scale or language changed: re-layout (labels, widths
        // and the RTL mirroring all depend on the locale) and repaint.
        if mikro_gui::apptheme::poll() {
            canvas.set_scale(mikro_gui::apptheme::ui_scale());
            btns = layout(&mut canvas, lg(cur_w));
            dirty = true;
        }
        if dirty {
            render(&mut canvas, &cfg, &btns, lg(cur_w), lg(cur_h));
            // Diff-present: copy + COMMIT only the changed rows (a toggled
            // option repaints one control group, not the whole window).
            if let Some((y0, y1)) = canvas.present_diff() {
                sys::display_send_to(server, wsproto::commit(window_id, 0, y0 as u16, cur_w as u16, (y1 - y0) as u16).as_slice());
            }
        }
        sys::sleep(1);
    }
}
