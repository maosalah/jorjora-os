//! System Information — a hardware and software report, like macOS "System
//! Information" / Windows "msinfo32".
//!
//! * A sidebar of sections — Overview; Hardware: Processor, Memory, Graphics
//!   & Display, Storage, Audio, Network, USB, PCI, Power, Firmware; Software:
//!   Operating System, Kernel, Security, Services, Processes, Users — and a
//!   detail pane of key/value cards, status rows, meters and sortable tables
//!   (click a column header; again to reverse).
//! * File ▸ Save Report… (the shared file dialog) writes the whole report as
//!   text; Edit ▸ Copy Section / File ▸ Copy Full Report put it on the system
//!   clipboard; View ▸ Refresh re-reads everything.
//! * Data comes from the `hw_*` syscalls (350-356) plus the existing
//!   `meminfo` / `uname` / `blk_list` / `svc_list` / `procinfo` /
//!   `user_list` ones — gathered once at start and on Refresh only (CPU
//!   emulation is slow); the uptime ticks on locally.
//! * Follows the system theme / accent / UI scale / language live, mirrors
//!   for right-to-left (painting and hit-testing share one logical, LTR
//!   geometry; `mx` mirrors on the way out, `logical_x` on the way in).
//!
//! Keys: ↑/↓ section, PgUp/PgDn/Home/End scroll, Ctrl+C copy section,
//! Ctrl+Shift+C copy the full report, Ctrl+S save, F5 / Ctrl+R refresh,
//! F10 menus, Ctrl+W close.
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

pub const GUI_HEAP_SIZE: usize = 24 * 1024 * 1024;

#[path = "../../src/rt.rs"]
mod rt;

mod hwdb;
mod model;
mod report;

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use mikro_gui::apptheme::{self, pick};
use mikro_gui::canvas::Canvas;
use mikro_gui::design::color as dcolor;
use mikro_gui::filedialog::{FileDialog, Outcome};
use mikro_gui::i18n::{self, is_rtl, tr};
use mikro_gui::sys;
use mikro_gui::ttf;
use mikro_gui::widget::{self, menu_style, Rect};
use mikro_gui::wsproto;

use model::{fill, Data, Nav, Sec, N_TABLES, NAV};
use report::{Block, Tone};

const W: u32 = 900;
const H: u32 = 620;
const MIN_W: i32 = 420;
const MIN_H: i32 = 260;

static CUR_W: AtomicU32 = AtomicU32::new(W);
static CUR_H: AtomicU32 = AtomicU32::new(H);
fn w() -> i32 {
    (CUR_W.load(Ordering::Relaxed) as i32 / apptheme::ui_scale()).max(MIN_W)
}
fn h() -> i32 {
    (CUR_H.load(Ordering::Relaxed) as i32 / apptheme::ui_scale()).max(MIN_H)
}

// ── Palette (follows the system appearance) ──────────────────────────────────
fn bg() -> u32 { pick(0xFFFFFF, 0x1C1F27) }
fn panel() -> u32 { pick(0xF5F6FA, 0x232631) }
fn card() -> u32 { pick(0xF8F9FC, 0x262A35) }
fn border() -> u32 { pick(0xE4E6EE, 0x343846) }
fn ink() -> u32 { pick(0x1B2230, 0xE8EAF1) }
fn muted() -> u32 { pick(0x6A7286, 0x9599AB) }
fn faint() -> u32 { pick(0x9AA1B2, 0x6B7083) }
fn field() -> u32 { pick(0xF1F2F6, 0x2A2E3A) }
fn accent() -> u32 { dcolor::accent() }
fn sel_bg() -> u32 { mix(panel(), accent(), if apptheme::dark() { 80 } else { 46 }) }
const GREEN: u32 = 0x2FA86A;
const RED: u32 = 0xE0584F;
const AMBER: u32 = 0xD99A1E;

// ── Geometry (logical px) ────────────────────────────────────────────────────
const MENU_H: i32 = 32;
const FOOTER_H: i32 = 28;
const HEAD_H: i32 = 66;
const NAV_GROUP_H: i32 = 30;
const NAV_ITEM_H: i32 = 32;
const KV_H: i32 = 32;
const METER_H: i32 = 50;
const TH_H: i32 = 30;
const TR_H: i32 = 28;
const GAP: i32 = 14;
const HERO_H: i32 = 112;
const MENUS: [&str; 3] = ["notepad.menu_file", "notepad.menu_edit", "np.menu_view"];
const BUTTONS: [&str; 3] = ["sysinfo.act.refresh", "sysinfo.act.copy", "sysinfo.act.save"];

fn side_w() -> i32 {
    (w() * 26 / 100).clamp(150, 230)
}
fn content_x() -> i32 {
    side_w() + 24
}
fn content_w() -> i32 {
    (w() - side_w() - 48).max(100)
}
fn content_top() -> i32 {
    MENU_H + HEAD_H
}
fn content_bottom() -> i32 {
    h() - FOOTER_H
}

// ── Mirrored draw helpers (logical LTR in, physical out) ─────────────────────
fn mx(x: i32, wd: i32) -> i32 {
    i18n::mirror_x(x, wd, 0, w())
}
fn logical_x(x: i32) -> i32 {
    mx(x, 1)
}
fn prect_of(r: Rect) -> Rect {
    Rect::new(mx(r.x, r.w as i32), r.y, r.w, r.h)
}
/// Text whose leading edge is at logical `x`; returns its width.
fn t(c: &mut Canvas, x: i32, y: i32, s: &str, col: u32, px: u32) -> i32 {
    let tw = c.measure_text_px(s, px);
    c.draw_text_px(mx(x, tw), y, s, col, px);
    tw
}
/// Text whose trailing edge is at logical `rx`.
fn t_end(c: &mut Canvas, rx: i32, y: i32, s: &str, col: u32, px: u32) {
    let tw = c.measure_text_px(s, px);
    c.draw_text_px(mx(rx - tw, tw), y, s, col, px);
}
/// Text centred in the logical span `[x, x+wd)`.
fn tc(c: &mut Canvas, x: i32, wd: i32, y: i32, s: &str, col: u32, px: u32) {
    let tw = c.measure_text_px(s, px);
    c.draw_text_px(mx(x + (wd - tw) / 2, tw), y, s, col, px);
}
fn rect(c: &mut Canvas, x: i32, y: i32, wd: i32, ht: i32, col: u32) {
    c.fill_rect(mx(x, wd.max(0)), y, wd.max(0) as u32, ht.max(0) as u32, col);
}
fn rrect(c: &mut Canvas, x: i32, y: i32, wd: i32, ht: i32, r: i32, col: u32) {
    c.fill_round_rect_aa(mx(x, wd.max(0)), y, wd.max(0) as u32, ht.max(0) as u32, r.max(0) as u32, col);
}
fn frame(c: &mut Canvas, x: i32, y: i32, wd: i32, ht: i32, r: i32, fill_: u32, line: u32) {
    rrect(c, x, y, wd, ht, r, line);
    rrect(c, x + 1, y + 1, wd - 2, ht - 2, r - 1, fill_);
}
fn dot(c: &mut Canvas, cx: i32, cy: i32, r: u32, col: u32) {
    c.fill_circle_aa(mx(cx, 0), cy, r, col);
}
fn mix(a: u32, b: u32, t: u32) -> u32 {
    let ch = |s: u32| {
        let (x, y) = ((a >> s) & 0xFF, (b >> s) & 0xFF);
        ((x * (255 - t) + y * t) / 255) << s
    };
    ch(16) | ch(8) | ch(0)
}
/// `s` cut with an ellipsis to fit `maxw`.
fn fit(c: &mut Canvas, s: &str, px: u32, maxw: i32) -> String {
    if c.measure_text_px(s, px) <= maxw {
        return String::from(s);
    }
    let mut out = String::new();
    for ch in s.chars() {
        out.push(ch);
        if c.measure_text_px(&out, px) > maxw - 10 {
            out.pop();
            break;
        }
    }
    out.push('…');
    out
}
/// Greedy word wrap to `maxw`.
fn wrap(c: &mut Canvas, text: &str, px: u32, maxw: i32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split(' ') {
        let cand = if cur.is_empty() { String::from(word) } else { fill("{} {}", &[&cur, word]) };
        if !cur.is_empty() && c.measure_text_px(&cand, px) > maxw {
            lines.push(core::mem::take(&mut cur));
            cur = String::from(word);
        } else {
            cur = cand;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

// ── App state ────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum Act {
    Save,
    CopyAll,
    Close,
    CopySection,
    Refresh,
}

fn menu_items(menu: usize) -> Vec<Option<(&'static str, &'static str, Act)>> {
    match menu {
        0 => alloc::vec![
            Some(("sysinfo.act.save", "Ctrl+S", Act::Save)),
            Some(("sysinfo.act.copy_all", "Ctrl+Shift+C", Act::CopyAll)),
            None,
            Some(("sysinfo.act.close", "Ctrl+W", Act::Close)),
        ],
        1 => alloc::vec![Some(("sysinfo.act.copy_section", "Ctrl+C", Act::CopySection))],
        _ => alloc::vec![Some(("sysinfo.act.refresh", "F5", Act::Refresh))],
    }
}

/// A clickable table column header (logical rect).
struct SortHit {
    r: Rect,
    table: u8,
    col: usize,
}

struct App {
    data: Data,
    sec: Sec,
    blocks: Vec<Block>,
    sort: [Option<(usize, bool)>; N_TABLES],
    scroll: i32,
    content_h: i32,
    side_scroll: i32,
    hover_nav: i32,
    hover_btn: i32,
    menu_open: i32,
    menu_hover: i32,
    title_hover: i32,
    /// Measured at paint time: menu title widths, dropdown widths, buttons.
    title_w: [i32; 3],
    card_w: [i32; 3],
    btn_w: [i32; 3],
    hits: Vec<SortHit>,
    msg: String,
    dialog: Option<FileDialog>,
    want_exit: bool,
}

impl App {
    fn rebuild(&mut self) {
        let mut b = model::blocks(self.sec, &self.data);
        for blk in b.iter_mut() {
            if let Block::Table(tb) = blk {
                if let Some((col, desc)) = self.sort.get(tb.id as usize).copied().flatten() {
                    report::sort_table(tb, col, desc);
                }
            }
        }
        self.blocks = b;
    }
    fn select(&mut self, sec: Sec) {
        if sec != self.sec {
            self.sec = sec;
            self.scroll = 0;
            self.rebuild();
        }
    }
    fn step_section(&mut self, d: i32) {
        let all = model::sections();
        let i = all.iter().position(|s| *s == self.sec).unwrap_or(0) as i32;
        let n = (i + d).clamp(0, all.len() as i32 - 1) as usize;
        self.select(all[n]);
        self.reveal_nav();
    }
    fn refresh(&mut self) {
        self.data = Data::gather();
        self.rebuild();
        self.msg.clear();
    }
    fn max_scroll(&self) -> i32 {
        (self.content_h - (content_bottom() - content_top())).max(0)
    }
    fn scroll_by(&mut self, d: i32) {
        self.scroll = (self.scroll + d).clamp(0, self.max_scroll());
    }
    fn nav_total_h(&self) -> i32 {
        NAV.iter().map(|n| if matches!(n, Nav::Group(_)) { NAV_GROUP_H } else { NAV_ITEM_H }).sum::<i32>() + 16
    }
    fn clamp_side(&mut self) {
        let max = (self.nav_total_h() - (h() - MENU_H - FOOTER_H)).max(0);
        self.side_scroll = self.side_scroll.clamp(0, max);
    }
    fn reveal_nav(&mut self) {
        if let Some((y, hh, _)) = nav_rows(self).into_iter().find(|(_, _, n)| *n == Nav::Item(self.sec)) {
            if y < MENU_H {
                self.side_scroll -= MENU_H - y + 8;
            } else if y + hh > h() - FOOTER_H {
                self.side_scroll += y + hh - (h() - FOOTER_H) + 8;
            }
            self.clamp_side();
        }
    }
    fn section_title(&self) -> &'static str {
        tr(self.sec.key())
    }

    fn copy_section(&mut self) {
        let txt = report::section_text(self.section_title(), &self.blocks);
        let cut = widget::clip_write_text(&txt);
        self.msg = if cut { String::from(tr("sysinfo.msg.truncated")) } else { fill(tr("sysinfo.msg.copied"), &[self.section_title()]) };
    }
    fn copy_all(&mut self) {
        let txt = model::full_report(&self.data);
        let cut = widget::clip_write_text(&txt);
        self.msg = String::from(tr(if cut { "sysinfo.msg.truncated" } else { "sysinfo.msg.copied_all" }));
    }
    fn open_save(&mut self) {
        let mut d = FileDialog::save("", "system-report.txt", &["txt"]);
        d.set_title(tr("sysinfo.save_title"));
        self.dialog = Some(d);
        self.menu_open = -1;
    }
    fn save_to(&mut self, path: &str) {
        let txt = model::full_report(&self.data);
        let mut p = Vec::with_capacity(path.len() + 1);
        p.extend_from_slice(path.as_bytes());
        p.push(0);
        self.msg = if sys::write_file(&p, txt.as_bytes()) {
            fill(tr("sysinfo.msg.saved"), &[path])
        } else {
            fill(tr("sysinfo.msg.save_failed"), &[path])
        };
    }
    fn act(&mut self, a: Act) {
        self.menu_open = -1;
        self.menu_hover = -1;
        match a {
            Act::Save => self.open_save(),
            Act::CopyAll => self.copy_all(),
            Act::Close => self.want_exit = true,
            Act::CopySection => self.copy_section(),
            Act::Refresh => {
                self.refresh();
                self.msg = String::from(tr("sysinfo.msg.refreshed"));
            }
        }
    }
    fn apply_outcome(&mut self, o: Outcome) -> bool {
        match o {
            Outcome::Pending(r) => r,
            Outcome::Cancel => {
                self.dialog = None;
                true
            }
            Outcome::Accept(path) => {
                self.dialog = None;
                self.save_to(&path);
                true
            }
        }
    }
}

/// Sidebar rows: (top y, height, entry), scrolled.
fn nav_rows(app: &App) -> Vec<(i32, i32, Nav)> {
    let mut y = MENU_H + 8 - app.side_scroll;
    NAV.iter()
        .map(|n| {
            let hh = if matches!(n, Nav::Group(_)) { NAV_GROUP_H } else { NAV_ITEM_H };
            let r = (y, hh, *n);
            y += hh;
            r
        })
        .collect()
}

fn title_rect(app: &App, i: usize) -> Rect {
    let x = 8 + app.title_w[..i].iter().sum::<i32>();
    Rect::new(x, 4, app.title_w[i] as u32, (MENU_H - 8) as u32)
}

fn card_rect(app: &App) -> Rect {
    let m = app.menu_open.max(0) as usize;
    let tr_ = title_rect(app, m);
    let items = menu_items(m);
    let hh = menu_style::height_of(items.iter().map(|r| r.is_none()));
    Rect::new(tr_.x, MENU_H - 2, app.card_w[m] as u32, hh as u32)
}

fn btn_rect(app: &App, i: usize) -> Rect {
    // Trailing-aligned row: Save is the last (outermost) button.
    let mut x = w() - 16;
    for k in (i..3).rev() {
        x -= app.btn_w[k];
        if k != i {
            x -= 8;
        }
    }
    Rect::new(x, MENU_H + 18, app.btn_w[i] as u32, 30)
}

// ── Rendering ────────────────────────────────────────────────────────────────

fn render(c: &mut Canvas, app: &mut App) {
    let (cw, ch) = (w(), h());
    c.fill_rect(0, 0, cw as u32, ch as u32, bg());
    render_sidebar(c, app);
    render_detail(c, app);
    render_menubar(c, app);
    // Footer.
    rect(c, 0, ch - FOOTER_H, cw, FOOTER_H, panel());
    rect(c, 0, ch - FOOTER_H, cw, 1, border());
    let foot = if !app.msg.is_empty() { app.msg.clone() } else { String::from(tr("sysinfo.footer.hint")) };
    let foot = fit(c, &foot, 12, cw - 32);
    t(c, 16, ch - FOOTER_H + 7, &foot, muted(), 12);
    if app.menu_open >= 0 {
        render_dropdown(c, app);
    }
}

fn render_menubar(c: &mut Canvas, app: &mut App) {
    let cw = w();
    rect(c, 0, 0, cw, MENU_H, panel());
    rect(c, 0, MENU_H - 1, cw, 1, border());
    let px = widget::tpx(14);
    for i in 0..3 {
        app.title_w[i] = c.measure_text_px(tr(MENUS[i]), px) + 24;
    }
    for i in 0..3 {
        let r = prect_of(title_rect(app, i));
        menu_style::draw_bar_title(c, r, tr(MENUS[i]), px, ink(), app.menu_open == i as i32, app.menu_open < 0 && app.title_hover == i as i32);
    }
    for m in 0..3 {
        let items = menu_items(m);
        let rows: Vec<menu_style::Row> = items.iter().map(|r| r.map(|(k, hint, _)| menu_style::Item::new(tr(k), hint))).collect();
        app.card_w[m] = menu_style::width(c, &rows, 200);
    }
}

fn render_dropdown(c: &mut Canvas, app: &App) {
    let m = app.menu_open.max(0) as usize;
    let items = menu_items(m);
    let rows: Vec<menu_style::Row> = items.iter().map(|r| r.map(|(k, hint, _)| menu_style::Item::new(tr(k), hint))).collect();
    let pal = menu_style::MenuPalette::system(apptheme::dark());
    menu_style::draw(c, prect_of(card_rect(app)), &rows, app.menu_hover, &pal);
}

fn render_sidebar(c: &mut Canvas, app: &App) {
    let sw = side_w();
    let ch = h();
    rect(c, 0, MENU_H, sw, ch - MENU_H - FOOTER_H, panel());
    rect(c, sw - 1, MENU_H, 1, ch - MENU_H - FOOTER_H, border());
    let clip = c.push_clip(mx(0, sw), MENU_H, sw as u32, (ch - MENU_H - FOOTER_H).max(0) as u32);
    for (i, (y, hh, n)) in nav_rows(app).into_iter().enumerate() {
        if y + hh < MENU_H || y > ch - FOOTER_H {
            continue;
        }
        match n {
            Nav::Group(k) => {
                let label = fit(c, tr(k), 11, sw - 32);
                t(c, 18, y + 12, &label, faint(), 11);
            }
            Nav::Item(sec) => {
                let active = sec == app.sec;
                if active {
                    rrect(c, 8, y + 2, sw - 16, hh - 4, 8, sel_bg());
                } else if app.hover_nav == i as i32 {
                    rrect(c, 8, y + 2, sw - 16, hh - 4, 8, mix(panel(), border(), 150));
                }
                rrect(c, 16, y + 7, 18, 18, 5, sec.color());
                tc(c, 16, 18, y + 9, sec.glyph(), 0xFFFFFF, 11);
                let label = fit(c, tr(sec.key()), 13, sw - 52);
                t(c, 42, y + 8, &label, if active { ink() } else { mix(ink(), muted(), 90) }, 13);
            }
        }
    }
    c.restore_clip(clip);
}

fn render_detail(c: &mut Canvas, app: &mut App) {
    let (x0, cwid) = (content_x(), content_w());
    // Header: section title + counts, action buttons trailing.
    for i in 0..3 {
        app.btn_w[i] = (c.measure_text_px(tr(BUTTONS[i]), 13) + 28).max(72);
    }
    let first_btn = btn_rect(app, 0).x;
    let title = fit(c, app.section_title(), 20, first_btn - x0 - 12);
    t(c, x0, MENU_H + 14, &title, ink(), 20);
    let sub = model::subtitle(app.sec, &app.data);
    if !sub.is_empty() {
        let sub = fit(c, &sub, 12, first_btn - x0 - 12);
        t(c, x0, MENU_H + 42, &sub, muted(), 12);
    }
    for i in 0..3 {
        let r = btn_rect(app, i);
        let primary = i == 2;
        let hot = app.hover_btn == i as i32;
        let (fillc, fg) = if primary {
            (if hot { mix(accent(), 0x000000, 30) } else { accent() }, 0xFFFFFF)
        } else {
            (if hot { mix(field(), border(), 160) } else { field() }, ink())
        };
        if primary {
            rrect(c, r.x, r.y, r.w as i32, r.h as i32, 8, fillc);
        } else {
            frame(c, r.x, r.y, r.w as i32, r.h as i32, 8, fillc, border());
        }
        let label = fit(c, tr(BUTTONS[i]), 13, r.w as i32 - 12);
        tc(c, r.x, r.w as i32, r.y + 8, &label, fg, 13);
    }
    rect(c, side_w(), MENU_H + HEAD_H - 1, w() - side_w(), 1, border());

    // Content (scrolled, clipped).
    let top = content_top();
    let bottom = content_bottom();
    let clip = c.push_clip(mx(side_w(), w() - side_w()), top, (w() - side_w()) as u32, (bottom - top).max(0) as u32);
    app.hits.clear();
    let mut y = top + GAP - app.scroll;
    if app.sec == Sec::Overview {
        y = render_hero(c, app, x0, y, cwid) + GAP;
    }
    let mut i = 0;
    let blocks = core::mem::take(&mut app.blocks);
    while i < blocks.len() {
        match &blocks[i] {
            Block::Heading(hd) => {
                y += 6;
                let s = fit(c, hd, 14, cwid);
                t(c, x0 + 2, y + 8, &s, ink(), 14);
                y += 34;
                i += 1;
            }
            Block::Kv(..) | Block::Status(..) | Block::Meter(..) => {
                let start = i;
                while i < blocks.len() && matches!(blocks[i], Block::Kv(..) | Block::Status(..) | Block::Meter(..)) {
                    i += 1;
                }
                y = render_kv_card(c, &blocks[start..i], x0, y, cwid) + GAP;
            }
            Block::Note(n) => {
                let lines = wrap(c, n, 13, cwid - 28);
                let hh = 20 + lines.len() as i32 * 20;
                frame(c, x0, y, cwid, hh, 10, card(), border());
                for (k, l) in lines.iter().enumerate() {
                    t(c, x0 + 14, y + 10 + k as i32 * 20, l, ink(), 13);
                }
                y += hh + GAP;
                i += 1;
            }
            Block::Table(tb) => {
                y = render_table(c, app, tb, x0, y, cwid) + GAP;
                i += 1;
            }
        }
    }
    app.blocks = blocks;
    app.content_h = y + app.scroll - top;
    c.restore_clip(clip);
    // Scrollbar on the trailing edge.
    let view = bottom - top;
    if app.content_h > view && view > 0 {
        let th = (view * view / app.content_h).max(24);
        let ty = top + (view - th) * app.scroll / app.max_scroll().max(1);
        rrect(c, w() - 7, ty, 4, th, 2, mix(bg(), muted(), 120));
    }
}

fn render_hero(c: &mut Canvas, app: &App, x0: i32, y: i32, cwid: i32) -> i32 {
    frame(c, x0, y, cwid, HERO_H, 14, card(), border());
    // Logo: an accent tile with a stroked "M" (symmetric, so it needs no flip).
    let (lx, ly) = (x0 + 22, y + 22);
    rrect(c, lx, ly, 68, 68, 18, mix(accent(), 0x000000, 24));
    rrect(c, lx + 2, ly + 2, 64, 64, 16, accent());
    let p = mx(lx, 68);
    let pts = [(p + 17, ly + 50), (p + 17, ly + 19), (p + 34, ly + 39), (p + 51, ly + 19), (p + 51, ly + 50)];
    for k in 1..pts.len() {
        c.stroke_line_aa(pts[k - 1].0, pts[k - 1].1, pts[k].0, pts[k].1, 5, 0xFFFFFF);
    }
    let tx = lx + 68 + 20;
    let room = x0 + cwid - tx - 16;
    t(c, tx, y + 18, "MikroOS", ink(), 26);
    let ver = fill(tr("sysinfo.ov.version"), &[model_version(app)]);
    let line = fit(c, &fill("{} · {}", &[&ver, tr("sysinfo.ov.tagline")]), 13, room);
    t(c, tx, y + 54, &line, muted(), 13);
    let m = fit(c, &model::machine_line(&app.data), 13, room);
    t(c, tx, y + 76, &m, accent(), 13);
    y + HERO_H
}

fn model_version(app: &App) -> &str {
    hwdb::cstr(&app.data.kern.version)
}

/// A card of key/value rows; returns the y below it.
fn render_kv_card(c: &mut Canvas, rows: &[Block], x0: i32, y: i32, cwid: i32) -> i32 {
    let row_h = |b: &Block| if matches!(b, Block::Meter(..)) { METER_H } else { KV_H };
    let total: i32 = rows.iter().map(row_h).sum();
    frame(c, x0, y, cwid, total, 10, card(), border());
    let keyw = rows
        .iter()
        .map(|b| match b {
            Block::Kv(k, _) | Block::Status(k, _, _) | Block::Meter(k, _, _, _) => c.measure_text_px(k, 13),
            _ => 0,
        })
        .max()
        .unwrap_or(0);
    let kcol = (keyw + 32).clamp(110, cwid * 45 / 100);
    let mut ry = y;
    for (k, b) in rows.iter().enumerate() {
        let hh = row_h(b);
        if k > 0 {
            rect(c, x0 + 12, ry, cwid - 24, 1, border());
        }
        let vx = x0 + kcol;
        let vroom = cwid - kcol - 14;
        match b {
            Block::Kv(key, val) => {
                let ks = fit(c, key, 13, kcol - 24);
                t(c, x0 + 14, ry + 8, &ks, muted(), 13);
                let vs = fit(c, val, 13, vroom);
                t(c, vx, ry + 8, &vs, ink(), 13);
            }
            Block::Status(key, val, tone) => {
                let ks = fit(c, key, 13, kcol - 24);
                t(c, x0 + 14, ry + 8, &ks, muted(), 13);
                let col = match tone {
                    Tone::Good => GREEN,
                    Tone::Warn => AMBER,
                    Tone::Bad => RED,
                    Tone::Neutral => faint(),
                };
                dot(c, vx + 5, ry + hh / 2, 4, col);
                let vs = fit(c, val, 13, vroom - 16);
                t(c, vx + 16, ry + 8, &vs, ink(), 13);
            }
            Block::Meter(key, used, total_, cap) => {
                let ks = fit(c, key, 13, kcol - 24);
                t(c, x0 + 14, ry + 9, &ks, muted(), 13);
                let vs = fit(c, cap, 13, vroom);
                t(c, vx, ry + 9, &vs, ink(), 13);
                // Usage bar: fills from the leading edge (right in RTL).
                let bw = vroom.max(20);
                rrect(c, vx, ry + 32, bw, 6, 3, mix(card(), border(), 230));
                let f = if *total_ > 0 { (bw as u64 * (*used).min(*total_) / *total_) as i32 } else { 0 };
                let pct = if *total_ > 0 { *used * 100 / *total_ } else { 0 };
                let col = if pct >= 90 { RED } else if pct >= 75 { AMBER } else { accent() };
                if f > 0 {
                    rrect(c, vx, ry + 32, f.max(6), 6, 3, col);
                }
            }
            _ => {}
        }
        ry += hh;
    }
    y + total
}

/// A sortable table card; returns the y below it.
fn render_table(c: &mut Canvas, app: &mut App, tb: &report::Table, x0: i32, y: i32, cwid: i32) -> i32 {
    let n = tb.rows.len().max(1) as i32;
    let total = TH_H + n * TR_H + 4;
    frame(c, x0, y, cwid, total, 10, card(), border());
    let inner = cwid - 16;
    let wsum: i32 = tb.cols.iter().map(|c| c.weight as i32).sum::<i32>().max(1);
    let mut xs = Vec::with_capacity(tb.cols.len());
    let mut cx = x0 + 8;
    for col in &tb.cols {
        let cw_ = inner * col.weight as i32 / wsum;
        xs.push((cx, cw_));
        cx += cw_;
    }
    let sort = app.sort.get(tb.id as usize).copied().flatten();
    for (k, col) in tb.cols.iter().enumerate() {
        let (cx, cw_) = xs[k];
        let active = sort.map_or(false, |(sc, _)| sc == k);
        let title = fit(c, &col.title, 12, cw_ - 22);
        let tw = c.measure_text_px(&title, 12);
        let tx = if col.right { cx + cw_ - 8 - tw } else { cx + 6 };
        t(c, tx, y + 8, &title, if active { ink() } else { muted() }, 12);
        if let Some((_, desc)) = sort.filter(|_| active) {
            // Sort caret on the title's trailing side (symmetric: no flip).
            let ax = if col.right { tx - 11 } else { tx + tw + 5 };
            let cy = y + 15;
            for q in 0..4 {
                let yy = if !desc { cy - 2 + q } else { cy + 2 - q };
                rect(c, ax + 3 - q, yy, 1 + 2 * q, 1, accent());
            }
        }
        app.hits.push(SortHit { r: Rect::new(cx, y, cw_ as u32, TH_H as u32), table: tb.id, col: k });
    }
    rect(c, x0 + 8, y + TH_H - 1, cwid - 16, 1, border());
    if tb.rows.is_empty() {
        tc(c, x0, cwid, y + TH_H + 7, &tb.empty, faint(), 12);
        return y + total;
    }
    let (vis_top, vis_bot) = (content_top(), content_bottom());
    for (r, row) in tb.rows.iter().enumerate() {
        let ry = y + TH_H + r as i32 * TR_H;
        if ry + TR_H < vis_top || ry > vis_bot {
            continue; // off-screen: skip the text work
        }
        if r % 2 == 1 {
            rect(c, x0 + 6, ry + 1, cwid - 12, TR_H - 2, mix(card(), border(), 70));
        }
        for (k, cell) in row.iter().enumerate().take(xs.len()) {
            let (cx, cw_) = xs[k];
            let s = fit(c, cell, 12, cw_ - 12);
            if tb.cols[k].right {
                t_end(c, cx + cw_ - 8, ry + 7, &s, ink(), 12);
            } else {
                t(c, cx + 6, ry + 7, &s, if k == 0 { ink() } else { mix(ink(), muted(), 60) }, 12);
            }
        }
    }
    y + total
}

// ── Input ────────────────────────────────────────────────────────────────────

fn on_mouse(app: &mut App, kind: u8, x: i32, y: i32, btn: u8) -> bool {
    // `x` is logical (unmirrored) here.
    if app.menu_open >= 0 {
        let card = card_rect(app);
        let title = (0..3).find(|&i| title_rect(app, i).contains(x, y));
        match kind {
            wsproto::MOUSE_MOVE => {
                if let Some(t_) = title {
                    if t_ as i32 != app.menu_open {
                        app.menu_open = t_ as i32;
                        app.menu_hover = -1;
                        return true;
                    }
                }
                let items = menu_items(app.menu_open as usize);
                let hv = menu_style::row_at_of(card, items.iter().map(|r| r.is_none()), x, y).map_or(-1, |i| i as i32);
                if hv != app.menu_hover {
                    app.menu_hover = hv;
                    return true;
                }
                return false;
            }
            wsproto::MOUSE_PRESS => {
                if let Some(t_) = title {
                    app.menu_open = if t_ as i32 == app.menu_open { -1 } else { t_ as i32 };
                    app.menu_hover = -1;
                    return true;
                }
                let items = menu_items(app.menu_open as usize);
                if let Some(i) = menu_style::row_at_of(card, items.iter().map(|r| r.is_none()), x, y) {
                    if let Some(Some((_, _, a))) = items.get(i) {
                        app.act(*a);
                    }
                } else {
                    app.menu_open = -1;
                    app.menu_hover = -1;
                }
                return true;
            }
            _ => return false,
        }
    }
    match kind {
        wsproto::MOUSE_MOVE => {
            let mut dirty = false;
            let th = (0..3).find(|&i| title_rect(app, i).contains(x, y)).map_or(-1, |i| i as i32);
            if th != app.title_hover {
                app.title_hover = th;
                dirty = true;
            }
            let bh = (0..3).find(|&i| btn_rect(app, i).contains(x, y)).map_or(-1, |i| i as i32);
            if bh != app.hover_btn {
                app.hover_btn = bh;
                dirty = true;
            }
            let nh = if x < side_w() && y >= MENU_H && y < h() - FOOTER_H {
                nav_rows(app).iter().position(|(ry, hh, n)| matches!(n, Nav::Item(_)) && y >= *ry && y < ry + hh).map_or(-1, |i| i as i32)
            } else {
                -1
            };
            if nh != app.hover_nav {
                app.hover_nav = nh;
                dirty = true;
            }
            dirty
        }
        wsproto::MOUSE_PRESS if btn & wsproto::MOUSE_LEFT != 0 => {
            if let Some(i) = (0..3).find(|&i| title_rect(app, i).contains(x, y)) {
                app.menu_open = i as i32;
                app.menu_hover = -1;
                return true;
            }
            if let Some(i) = (0..3).find(|&i| btn_rect(app, i).contains(x, y)) {
                app.act([Act::Refresh, Act::CopySection, Act::Save][i]);
                return true;
            }
            if x < side_w() && y >= MENU_H && y < h() - FOOTER_H {
                if let Some((_, _, Nav::Item(sec))) = nav_rows(app).into_iter().find(|(ry, hh, _)| y >= *ry && y < ry + hh) {
                    app.select(sec);
                    app.msg.clear();
                    return true;
                }
                return false;
            }
            if y >= content_top() && y < content_bottom() {
                if let Some(hit) = app.hits.iter().find(|hh| hh.r.contains(x, y)) {
                    let (id, col) = (hit.table as usize, hit.col);
                    app.sort[id] = match app.sort[id] {
                        Some((c_, d)) if c_ == col => Some((col, !d)),
                        _ => Some((col, false)),
                    };
                    app.rebuild();
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

fn on_key(app: &mut App, k: &sys::KeyEvent) -> bool {
    let ctrl = k.mods & sys::KMOD_CTRL != 0;
    let shift = k.mods & sys::KMOD_SHIFT != 0;
    let letter = |c: u8| k.code == sys::KEY_A + (c - b'a');
    if app.menu_open >= 0 {
        let items = menu_items(app.menu_open as usize);
        let flags: Vec<bool> = items.iter().map(|r| r.is_some()).collect();
        match k.code {
            sys::KEY_ESC => {
                app.menu_open = -1;
                app.menu_hover = -1;
            }
            sys::KEY_UP | sys::KEY_DOWN => {
                app.menu_hover = menu_style::step(&flags, app.menu_hover, if k.code == sys::KEY_UP { -1 } else { 1 });
            }
            sys::KEY_LEFT | sys::KEY_RIGHT => {
                // ← / → walk the bar in reading order (mirrored in RTL).
                let fwd = (k.code == sys::KEY_RIGHT) != is_rtl();
                app.menu_open = (app.menu_open + if fwd { 1 } else { 2 }) % 3;
                app.menu_hover = -1;
            }
            sys::KEY_ENTER => {
                if let Some(Some((_, _, a))) = items.get(app.menu_hover.max(0) as usize).filter(|_| app.menu_hover >= 0) {
                    app.act(*a);
                }
            }
            _ => return false,
        }
        return true;
    }
    let page = (content_bottom() - content_top() - 40).max(40);
    match k.code {
        sys::KEY_UP => app.step_section(-1),
        sys::KEY_DOWN => app.step_section(1),
        sys::KEY_PGUP => app.scroll_by(-page),
        sys::KEY_PGDN => app.scroll_by(page),
        sys::KEY_HOME => app.scroll = 0,
        sys::KEY_END => app.scroll = app.max_scroll(),
        c if c == sys::KEY_F1 + 4 => app.act(Act::Refresh),
        c if c == sys::KEY_F1 + 9 => {
            app.menu_open = 0;
            app.menu_hover = menu_style::step(&menu_items(0).iter().map(|r| r.is_some()).collect::<Vec<_>>(), -1, 1);
        }
        sys::KEY_ESC => app.msg.clear(),
        _ if ctrl && letter(b'c') => {
            if shift { app.act(Act::CopyAll) } else { app.act(Act::CopySection) }
        }
        _ if ctrl && letter(b's') => app.act(Act::Save),
        _ if ctrl && letter(b'r') => app.act(Act::Refresh),
        _ if ctrl && letter(b'w') => app.act(Act::Close),
        _ => return false,
    }
    true
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    sys::debug(b"[systeminfo] starting");
    apptheme::init();
    let (sw, sh) = match sys::fb_info() {
        Some(i) => (i.width.max(W), i.height.max(H)),
        None => (1024u32, 768u32),
    };
    let shm = sys::shm_create((sw * sh * 4) as usize);
    if shm <= 0 {
        return 1;
    }
    let Some(map) = sys::shm_attach(shm as u64) else { return 1 };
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
        wsproto::register_ex(iw as u16, ih as u16, sw as u16, shm as u64, b"System Information", wsproto::REG_KEY_EVENTS, 0).as_slice(),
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

    let mut app = App {
        data: Data::gather(),
        sec: Sec::Overview,
        blocks: Vec::new(),
        sort: [None; N_TABLES],
        scroll: 0,
        content_h: 0,
        side_scroll: 0,
        hover_nav: -1,
        hover_btn: -1,
        menu_open: -1,
        menu_hover: -1,
        title_hover: -1,
        title_w: [60; 3],
        card_w: [200; 3],
        btn_w: [90; 3],
        hits: Vec::new(),
        msg: String::new(),
        dialog: None,
        want_exit: false,
    };
    app.rebuild();

    let mut present = |canvas: &mut Canvas, app: &mut App| -> Option<(u32, u32)> {
        render(canvas, app);
        if let Some(d) = app.dialog.as_mut() {
            // The dialog scales itself: draw it on an unscaled canvas.
            let s = apptheme::ui_scale();
            canvas.set_scale(1);
            d.render(canvas, s, w(), h());
            canvas.set_scale(s);
        }
        canvas.resolve_downsample_diff(1, shm_px, sw)
    };
    // The first paint measures the layout (content height, hit rects).
    let _ = present(&mut canvas, &mut app);
    let _ = present(&mut canvas, &mut app);
    sys::display_send_to(server, wsproto::commit(window_id, 0, 0, iw as u16, ih as u16).as_slice());

    let mut locale = i18n::locale();
    let mut last_sec = model::now_ms() / 1000;
    let mut pointer = sys::PointerShape::new(); // I-beam over the save dialog's fields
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
                    let (px, y) = (ex as i32 / u, ey as i32 / u);
                    if kind == wsproto::MOUSE_MOVE || kind == wsproto::MOUSE_PRESS {
                        // The report has no editable text; only an open file
                        // dialog's name / new-folder fields get the I-beam.
                        let over_text = app.dialog.as_ref().is_some_and(|d| d.is_text_at(px, y, w(), h()));
                        pointer.text_if(server, window_id, over_text);
                    }
                    if let Some(d) = app.dialog.as_mut() {
                        let o = d.on_mouse(kind, px, y, w(), h());
                        if app.apply_outcome(o) {
                            dirty = true;
                        }
                        continue;
                    }
                    if on_mouse(&mut app, kind, logical_x(px), y, btn) {
                        dirty = true;
                    }
                }
                wsproto::SCROLL => {
                    let (_wid, sx, _sy, delta) = wsproto::parse_scroll(&buf[..n]);
                    if let Some(d) = app.dialog.as_mut() {
                        if d.on_scroll(delta) {
                            dirty = true;
                        }
                        continue;
                    }
                    let x = logical_x(sx as i32 / apptheme::ui_scale());
                    if x < side_w() {
                        app.side_scroll -= delta as i32 * 32;
                        app.clamp_side();
                    } else {
                        app.scroll_by(-(delta as i32) * 48);
                    }
                    dirty = true;
                }
                wsproto::KEYEV => {
                    let (_wid, k) = wsproto::parse_keyev(&buf[..n]);
                    if !k.down() {
                        continue;
                    }
                    if let Some(o) = app.dialog.as_mut().map(|d| d.key_event(&k)) {
                        if app.apply_outcome(o) {
                            dirty = true;
                        }
                        continue;
                    }
                    if on_key(&mut app, &k) {
                        dirty = true;
                    }
                }
                wsproto::RESIZE => {
                    let (_wid, rw, rh) = wsproto::parse_resize(&buf[..n]);
                    let (nw, nh) = wsproto::clamp_resize(rw, rh, sw, sh);
                    CUR_W.store(nw, Ordering::Relaxed);
                    CUR_H.store(nh, Ordering::Relaxed);
                    canvas.resize(nw, nh);
                    app.clamp_side();
                    let _ = present(&mut canvas, &mut app);
                    app.scroll = app.scroll.clamp(0, app.max_scroll());
                    let _ = present(&mut canvas, &mut app);
                    sys::display_send_to(server, wsproto::commit(window_id, 0, 0, nw as u16, nh as u16).as_slice());
                }
                wsproto::CLOSEREQ => app.want_exit = true,
                _ => {}
            }
        }
        if let Some(o) = app.dialog.as_mut().map(|d| d.tick()) {
            if app.apply_outcome(o) {
                dirty = true;
            }
        }
        if app.want_exit {
            sys::display_send_to(server, wsproto::close(window_id).as_slice());
            let _ = sys::shm_detach(shm as u64);
            sys::exit(0);
        }
        if apptheme::poll() {
            if i18n::locale() != locale {
                locale = i18n::locale();
                app.msg.clear();
            }
            canvas.set_scale(apptheme::ui_scale());
            app.rebuild();
            app.clamp_side();
            dirty = true;
        }
        // The uptime ticks on screen once a second (no syscalls: it is
        // extrapolated from the snapshot).
        let now_s = model::now_ms() / 1000;
        if now_s != last_sec {
            last_sec = now_s;
            if app.sec.live() && app.dialog.is_none() {
                if now_s % 60 == 0 {
                    app.data.tick(); // re-sync the extrapolated uptime
                }
                app.rebuild();
                dirty = true;
            }
        }
        if dirty {
            app.scroll = app.scroll.clamp(0, app.max_scroll());
            if let Some((y0, y1)) = present(&mut canvas, &mut app) {
                sys::display_send_to(server, wsproto::commit(window_id, 0, y0 as u16, CUR_W.load(Ordering::Relaxed) as u16, (y1 - y0) as u16).as_slice());
            }
        }
        sys::sleep(5);
    }
}
