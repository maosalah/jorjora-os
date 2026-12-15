//! MikroOS Disk Utility — a window-server client with three pages:
//!
//! * **Disks** — every disk and its partitions / volumes in a sidebar tree;
//!   the selection's capacity bar (used / free, or the partition map of a
//!   disk) and details (model, bus, scheme, filesystem, label, mount point,
//!   used / free). Toolbar: Mount / Unmount, Erase… (FAT16/FAT32, optionally
//!   GPT for a whole disk), Partition… (new GPT with 1-4 equal partitions,
//!   optionally formatted), Info, Refresh. Unavailable actions are dimmed and
//!   say why (not an administrator, system disk, mounted, busy…). Erasing
//!   needs the device name typed as a confirmation; the kernel enforces the
//!   same rules again (admin-only, never the system disk, never a mounted or
//!   busy device — see `kernel::syscall::disks`). Formatting runs as an
//!   incremental kernel job with a progress bar.
//! * **Usage** — "what is using space": scans a folder (Home, the whole
//!   system or a mounted volume) incrementally, shows a squarified treemap
//!   and the biggest items with sizes and percentages; click to select,
//!   double-click (or Enter) to drill down, breadcrumbs / Backspace to go up;
//!   Show in Files and Move to Trash (confirmed).
//! * **Cleanup** — reclaimable space: Trash, caches, the user's temporary
//!   files, rotated logs and large files, each with a checkbox and its size;
//!   Clean… (confirmed) deletes incrementally, then re-scans.
//!
//! Long work (scans, deletes, formats) is done a bounded slice per frame, so
//! the window keeps painting. Follows the system theme, accent, UI scale and
//! language live; RTL mirrors the layout (painter and hit-testing share the
//! regions the painter records).
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

pub const GUI_HEAP_SIZE: usize = 48 * 1024 * 1024;

#[path = "../../src/rt.rs"]
mod rt;

mod cleanup;
mod disks;
mod model;
mod scan;
mod sheet;
mod ui;
mod usage;

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use mikro_gui::apptheme;
use mikro_gui::canvas::Canvas;
use mikro_gui::i18n::{self, tr};
use mikro_gui::sys;
use mikro_gui::ttf;
use mikro_gui::widget::Rect;
use mikro_gui::wsproto;

use ui::*;

const W: u32 = 900;
const H: u32 = 600;
pub const HEADER_H: i32 = 56;
pub const FOOTER_H: i32 = 30;
const DOUBLE_CLICK_MS: i64 = 450;
const TABS: [&str; 3] = ["disk.tab.disks", "disk.tab.usage", "disk.tab.cleanup"];

pub fn now_ms() -> i64 {
    let t = sys::vdso_uptime_ms();
    if t >= 0 { t } else { sys::gettime() * 1000 }
}

pub fn cpath(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

pub fn cstr_field(b: &[u8]) -> &str {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    core::str::from_utf8(&b[..n]).unwrap_or("")
}

/// `tpl` with its `{}` placeholders replaced by `args`, in order.
pub fn fill(tpl: &str, args: &[&str]) -> String {
    let mut out = String::new();
    let mut it = args.iter();
    let mut rest = tpl;
    while let Some(i) = rest.find("{}") {
        out.push_str(&rest[..i]);
        out.push_str(it.next().copied().unwrap_or(""));
        rest = &rest[i + 2..];
    }
    out.push_str(rest);
    out
}

pub fn bytes(b: u64) -> String {
    i18n::fmt().bytes(b)
}
pub fn bytes_short(b: u64) -> String {
    i18n::fmt().bytes_short(b)
}
pub fn count(n: u64) -> String {
    i18n::fmt().int(n as i64)
}
/// Permille as a whole percentage ("<1 %" for small non-zero shares).
pub fn pct(pm: u32) -> String {
    let f = i18n::fmt();
    if pm > 0 && pm < 10 {
        return String::from("<") + &f.percent(1);
    }
    f.percent(((pm + 5) / 10) as i64)
}

/// Human-readable error for a negative errno from the disk / file syscalls.
pub fn err_text(code: i64) -> &'static str {
    match code {
        -1 => tr("disk.err.eperm"),
        -13 => tr("disk.err.eacces"),
        -16 => tr("disk.err.ebusy"),
        -6 | -2 => tr("disk.err.enxio"),
        -22 => tr("disk.err.einval"),
        -5 => tr("disk.err.eio"),
        -38 => tr("disk.err.enosys"),
        -39 => tr("disk.err.enotempty"),
        _ => tr("disk.err.other"),
    }
}

// ── Hit regions ─────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Act {
    Mount,
    Unmount,
    Erase,
    Partition,
    Info,
    Refresh,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hit {
    Tab(u8),
    // Disks
    Side(usize),
    Action(Act),
    // Usage
    Loc(usize),
    Crumb(u32),
    Rescan,
    Cell(u32),
    Row(u32),
    ShowInFiles,
    Trash,
    // Cleanup
    Cat(usize),
    Threshold(u8),
    Big(usize),
    Clean,
    CleanRescan,
    // Sheets
    Backdrop,
    Field(u8),
    Opt(u8, u8),
    Check(u8),
    Ok,
    Cancel,
}

/// A format / erase in progress (driven by `disk_job` steps).
pub struct JobRun {
    pub title: String,
    pub done: u64,
    pub total: u64,
    /// More formats to run after this one: (device, label, fs).
    pub queue: Vec<(String, String, u32)>,
    /// Devices formatted so far (mounted when everything is done).
    pub finished: Vec<String>,
}

/// An incremental delete (Cleanup / Move to Trash already happened inline).
pub struct DelRun {
    /// (path, is_dir, bytes) in delete order (children before folders).
    pub ops: Vec<(String, bool, u64)>,
    pub i: usize,
    pub failed: u32,
    pub removed: u32,
    pub freed: u64,
}

pub struct App {
    pub tab: u8,
    pub regions: Vec<(Rect, Hit)>,
    pub hover: Option<Hit>,
    pub mouse: (i32, i32),
    /// Modifier keys last seen (Shift+click extends a field selection).
    pub mods: u8,
    pub status: String,
    pub status_err: bool,
    pub sheet: sheet::Sheet,
    pub home: String,
    pub uid: u32,
    pub last_click: (i64, Option<Hit>),
    pub disks: disks::DisksPage,
    pub usage: usage::UsagePage,
    pub clean: cleanup::CleanPage,
    pub job: Option<JobRun>,
    pub del: Option<DelRun>,
}

impl App {
    pub fn region(&mut self, r: Rect, hit: Hit) {
        self.regions.push((r, hit));
    }
    pub fn hovered(&self, hit: Hit) -> bool {
        self.hover == Some(hit)
    }
    pub fn say(&mut self, msg: String, err: bool) {
        self.status = msg;
        self.status_err = err;
    }
    fn hit_at(&self, x: i32, y: i32) -> Option<Hit> {
        self.regions.iter().rev().find(|(r, _)| r.contains(x, y)).map(|(_, h)| *h)
    }
    /// Work to do this frame (scans, jobs, deletes). True if anything changed.
    fn work(&mut self) -> bool {
        let mut changed = false;
        if self.job.is_some() {
            changed |= disks::drive_job(self);
        }
        if self.del.is_some() {
            changed |= cleanup::drive_delete(self);
        }
        if self.tab == 1 {
            if self.usage.scanner.is_none() {
                usage::ensure_started(self);
                changed = true;
            }
            changed |= self.usage.step();
        }
        if self.tab == 2 {
            changed |= self.clean.step(self.uid, &self.home);
        }
        changed
    }
    pub fn busy_anim(&self) -> bool {
        self.job.is_some()
            || self.del.is_some()
            || (self.tab == 1 && self.usage.scanning())
            || (self.tab == 2 && self.clean.scanning())
            || matches!(self.sheet, sheet::Sheet::Erase(_) | sheet::Sheet::Partition(_))
    }
}

fn tab_rect(i: usize) -> Rect {
    let tw = 112;
    let x0 = w() - 16 - 3 * tw - 8;
    Rect::new(x0 + 4 + i as i32 * tw, 12, tw as u32, 32)
}

fn render(c: &mut Canvas, app: &mut App) {
    app.regions.clear();
    let (cw, ch) = (w(), h());
    rect(c, 0, 0, cw, ch, bg());
    // Header: app glyph + title at the leading edge, segmented tabs trailing.
    rect(c, 0, 0, cw, HEADER_H, panel());
    rect(c, 0, HEADER_H - 1, cw, 1, border());
    mikro_gui::icon::tile(c, mx(16, 30), 13, 30, 0x5B6B82);
    mikro_gui::icon::draw(mikro_gui::icon::Icon::Disk, c, mx(16, 30) + 5, 18, 20, 0xFFFFFF);
    let seg = tab_rect(0);
    let title = fit(c, tr("app.diskutil"), 17, seg.x - 4 - 56 - 8);
    t(c, 56, 18, &title, ink(), 17);
    frame(c, seg.x - 4, seg.y - 4, 3 * seg.w as i32 + 8, seg.h as i32 + 8, 10, field(), border());
    for (i, key) in TABS.iter().enumerate() {
        let r = tab_rect(i);
        let active = app.tab as usize == i;
        if active {
            rrect(c, r.x, r.y, r.w as i32, r.h as i32, 8, accent());
        } else if app.hovered(Hit::Tab(i as u8)) {
            rrect(c, r.x, r.y, r.w as i32, r.h as i32, 8, hover_bg());
        }
        let label = fit(c, tr(key), 13, r.w as i32 - 8);
        t_mid(c, r.x, r.w as i32, r.y + 8, &label, if active { 0xFFFFFF } else { muted() }, 13);
        app.region(r, Hit::Tab(i as u8));
    }

    match app.tab {
        0 => disks::render(c, app),
        1 => usage::render(c, app),
        _ => cleanup::render(c, app),
    }

    // Footer: a status line (hover explanations win over the last message).
    rect(c, 0, ch - FOOTER_H, cw, FOOTER_H, panel());
    rect(c, 0, ch - FOOTER_H, cw, 1, border());
    let (msg, col) = match app.hover.and_then(|h| disks::why_disabled(app, h)) {
        Some(why) => (String::from(why), AMBER),
        None => (app.status.clone(), if app.status_err { RED } else { muted() }),
    };
    let msg = fit(c, &msg, 12, cw - 32);
    t(c, 16, ch - FOOTER_H + 8, &msg, col, 12);

    sheet::render(c, app);
}

fn on_press(app: &mut App, x: i32, y: i32) {
    let Some(hit) = app.hit_at(x, y) else { return };
    let t = now_ms();
    let double = app.last_click.1 == Some(hit) && t - app.last_click.0 < DOUBLE_CLICK_MS;
    app.last_click = (t, Some(hit));
    if !matches!(app.sheet, sheet::Sheet::None) {
        sheet::on_hit(app, hit);
        return;
    }
    match hit {
        Hit::Tab(i) => {
            app.tab = i;
            if i == 1 {
                usage::ensure_started(app);
            }
        }
        Hit::Side(_) | Hit::Action(_) => disks::on_hit(app, hit),
        Hit::Loc(_) | Hit::Crumb(_) | Hit::Rescan | Hit::Cell(_) | Hit::Row(_) | Hit::ShowInFiles | Hit::Trash => {
            usage::on_hit(app, hit, double)
        }
        Hit::Cat(_) | Hit::Threshold(_) | Hit::Big(_) | Hit::Clean | Hit::CleanRescan => cleanup::on_hit(app, hit),
        _ => {}
    }
}

fn on_key(app: &mut App, k: &sys::KeyEvent) {
    if !matches!(app.sheet, sheet::Sheet::None) {
        sheet::on_key(app, k);
        return;
    }
    let ctrl = k.mods & sys::KMOD_CTRL != 0;
    match k.code {
        c if ctrl && (sys::KEY_1..sys::KEY_1 + 3).contains(&c) => {
            app.tab = c - sys::KEY_1;
            if app.tab == 1 {
                usage::ensure_started(app);
            }
        }
        sys::KEY_TAB if ctrl => {
            app.tab = (app.tab + 1) % 3;
        }
        _ => match app.tab {
            0 => disks::on_key(app, k),
            1 => usage::on_key(app, k),
            _ => cleanup::on_key(app, k),
        },
    }
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    sys::debug(b"[diskutil] starting");
    apptheme::init();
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
    let us = apptheme::ui_scale() as u32;
    let (iw, ih) = ((W * us).min(sw), (H * us).min(sh));
    CUR_W.store(iw, Ordering::Relaxed);
    CUR_H.store(ih, Ordering::Relaxed);
    sys::display_send_to(
        server,
        wsproto::register_ex(iw as u16, ih as u16, sw as u16, shm as u64, tr("app.diskutil").as_bytes(), wsproto::REG_KEY_EVENTS, 0).as_slice(),
    );
    let mut window_id = 0u32;
    let mut buf = [0u8; 64];
    for _ in 0..3000 {
        let (n, _f) = sys::msgrecv_from_server(&mut buf);
        if n > 0 && wsproto::tag(&buf[..n]) == wsproto::REGISTERED {
            window_id = wsproto::parse_window_id(&buf[..n]);
            break;
        }
        sys::sleep(1);
    }

    let mut canvas = Canvas::new(sw, sh);
    canvas.resize(iw, ih);
    if let Some(f) = sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0").and_then(|b| ttf::Ttf::load(&b)) {
        canvas.set_ttf(f);
    }
    canvas.load_fallback_fonts();
    canvas.set_scale(apptheme::ui_scale());

    let home = mikro_gui::filedialog::home_dir();
    let uid = {
        let si = sys::session_info();
        if si.has_session != 0 { si.uid } else { sys::getuid() }
    };
    let mut app = App {
        tab: 0,
        regions: Vec::new(),
        hover: None,
        mouse: (0, 0),
        mods: 0,
        status: String::new(),
        status_err: false,
        sheet: sheet::Sheet::None,
        clean: cleanup::CleanPage::new(&home),
        usage: usage::UsagePage::new(),
        home,
        uid,
        last_click: (0, None),
        disks: disks::DisksPage::new(),
        job: None,
        del: None,
    };
    disks::refresh(&mut app);

    let mut present = |canvas: &mut Canvas, app: &mut App| -> Option<(u32, u32)> {
        render(canvas, app);
        canvas.resolve_downsample_diff(1, shm_px, sw)
    };
    let _ = present(&mut canvas, &mut app);
    sys::display_send_to(server, wsproto::commit(window_id, 0, 0, iw as u16, ih as u16).as_slice());

    let mut last_anim = now_ms();
    let mut pointer = sys::PointerShape::new(); // I-beam over sheet fields
    loop {
        let mut dirty = false;
        loop {
            let (n, _f) = sys::msgrecv_from_server(&mut buf);
            if n == 0 {
                break;
            }
            match wsproto::tag(&buf[..n]) {
                wsproto::MOUSE => {
                    let (kind, _wid, ex, ey, btn) = wsproto::parse_mouse(&buf[..n]);
                    let u = apptheme::ui_scale();
                    let (x, y) = (logical_x(ex as i32 / u), ey as i32 / u);
                    app.mouse = (x, y);
                    if kind == wsproto::MOUSE_MOVE || kind == wsproto::MOUSE_PRESS {
                        pointer.text_if(server, window_id, matches!(app.hit_at(x, y), Some(Hit::Field(_))));
                    }
                    // A sheet field's drag selection (screen x: it mirrors itself).
                    if (kind == wsproto::MOUSE_MOVE && btn & wsproto::MOUSE_LEFT != 0) || kind == wsproto::MOUSE_RELEASE {
                        if sheet::on_drag(&mut app, ex as i32 / u, y, kind == wsproto::MOUSE_RELEASE) {
                            dirty = true;
                        }
                    }
                    if kind == wsproto::MOUSE_MOVE {
                        let hv = app.hit_at(x, y);
                        if hv != app.hover {
                            app.hover = hv;
                            dirty = true;
                        }
                    }
                    if kind == wsproto::MOUSE_PRESS && btn & wsproto::MOUSE_LEFT != 0 {
                        on_press(&mut app, x, y);
                        dirty = true;
                    }
                }
                wsproto::SCROLL => {
                    let (_wid, _x, _y, delta) = wsproto::parse_scroll(&buf[..n]);
                    match app.tab {
                        0 => disks::on_scroll(&mut app, delta as i32),
                        1 => usage::on_scroll(&mut app, delta as i32),
                        _ => cleanup::on_scroll(&mut app, delta as i32),
                    }
                    dirty = true;
                }
                wsproto::KEYEV => {
                    let (_wid, k) = wsproto::parse_keyev(&buf[..n]);
                    app.mods = k.mods;
                    if k.down() {
                        on_key(&mut app, &k);
                        dirty = true;
                    }
                }
                wsproto::RESIZE => {
                    let (_wid, rw, rh) = wsproto::parse_resize(&buf[..n]);
                    let (nw, nh) = wsproto::clamp_resize(rw, rh, sw, sh);
                    CUR_W.store(nw, Ordering::Relaxed);
                    CUR_H.store(nh, Ordering::Relaxed);
                    canvas.resize(nw, nh);
                    let _ = present(&mut canvas, &mut app);
                    sys::display_send_to(server, wsproto::commit(window_id, 0, 0, nw as u16, nh as u16).as_slice());
                }
                wsproto::CLOSEREQ => {
                    if app.job.is_some() {
                        // Never abandon a half-written volume silently: finish first.
                        app.say(String::from(tr("disk.wait_job")), true);
                        dirty = true;
                        continue;
                    }
                    sys::display_send_to(server, wsproto::close(window_id).as_slice());
                    let _ = sys::shm_detach(shm as u64);
                    sys::exit(0);
                }
                _ => {}
            }
        }
        if app.work() {
            dirty = true;
        }
        if apptheme::poll() {
            canvas.set_scale(apptheme::ui_scale());
            dirty = true;
        }
        let t = now_ms();
        if app.busy_anim() && t - last_anim >= 60 {
            last_anim = t;
            dirty = true;
        }
        if dirty {
            if let Some((y0, y1)) = present(&mut canvas, &mut app) {
                sys::display_send_to(
                    server,
                    wsproto::commit(window_id, 0, y0 as u16, CUR_W.load(Ordering::Relaxed) as u16, (y1 - y0) as u16).as_slice(),
                );
            }
        }
        sys::sleep(if app.busy_anim() { 1 } else { 5 });
    }
}
