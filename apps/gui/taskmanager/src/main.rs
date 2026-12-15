//! MikroOS System Monitor — a Ring-3 window-server client with three pages:
//!
//! * **Processes** — summary cards (CPU, memory, processes, uptime), a filter
//!   box, and every process with live CPU% (cpu_ticks deltas over wall-clock
//!   ticks) and a usage bar, memory, disk and network I/O, status and owner.
//!   Click a header to sort (again to reverse), type to filter, **End Process**
//!   (Delete) with a confirm step.
//! * **Performance** — CPU and memory history graphs (60 s) and live totals.
//! * **Services** — the service registry with start / stop.
//!
//! Follows the system appearance (light / dark, accent) live via
//! `apptheme`. Polls `procinfo` + `sysinfo` + `svc_list` once a second,
//! renders at 1× and diff-commits only the rows that changed.
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

// Room for a full-screen canvas after a maximize plus the font.
pub const GUI_HEAP_SIZE: usize = 24 * 1024 * 1024;

use mikro_gui::sys;
#[path = "../../src/rt.rs"]
mod rt;
use mikro_gui::apptheme::{self, pick};
use mikro_gui::canvas;
use mikro_gui::design::color as dcolor;
use mikro_gui::i18n::{self, fmt, is_rtl, tr};
use mikro_gui::ttf;
use mikro_gui::widget;
use mikro_gui::wsproto;

use alloc::string::String;
use alloc::vec::Vec;
use canvas::Canvas;
use core::sync::atomic::{AtomicU32, Ordering};
use sys::{ProcInfo, SvcInfo};
use widget::Rect;

const W: u32 = 820;
const H: u32 = 580;
const MIN_W: u32 = 300;
const MIN_H: u32 = 200;

// Window size in physical pixels; the UI works in logical units (÷ UI scale).
static CUR_W: AtomicU32 = AtomicU32::new(W);
static CUR_H: AtomicU32 = AtomicU32::new(H);
fn w() -> i32 {
    (CUR_W.load(Ordering::Relaxed) as i32 / apptheme::ui_scale()).max(MIN_W as i32)
}
fn h() -> i32 {
    (CUR_H.load(Ordering::Relaxed) as i32 / apptheme::ui_scale()).max(MIN_H as i32)
}

// ── Palette (light / dark, following the system) ────────────────────────────
fn bg() -> u32 { pick(0xFFFFFF, 0x1C1F27) }
fn panel() -> u32 { pick(0xF5F6FA, 0x232631) }
fn card() -> u32 { pick(0xF5F6FA, 0x262A35) }
fn row_alt() -> u32 { pick(0xFAFBFD, 0x20232C) }
fn border() -> u32 { pick(0xE4E6EE, 0x343846) }
fn ink() -> u32 { pick(0x1B2230, 0xE8EAF1) }
fn muted() -> u32 { pick(0x6A7286, 0x9599AB) }
fn faint() -> u32 { pick(0x9AA1B2, 0x6B7083) }
fn field() -> u32 { pick(0xF1F2F6, 0x2A2E3A) }
fn accent() -> u32 { dcolor::accent() }
fn sel_bg() -> u32 { mix(bg(), accent(), if apptheme::dark() { 70 } else { 40 }) }
const GREEN: u32 = 0x2FA86A;
const RED: u32 = 0xE0584F;
const AMBER: u32 = 0xD99A1E;
const VIOLET: u32 = 0x9B6FE8;

const HEADER_H: i32 = 56;
const CARDS_H: i32 = 86;
const TOOL_H: i32 = 46;
const COLHDR_H: i32 = 28;
const ROW_H: i32 = 30;
const FOOTER_H: i32 = 34;

/// Samples kept for the graphs (one per second → a 60 s window).
const HIST: usize = 60;
/// Samples kept per process for its CPU sparkline.
const PROC_HIST: usize = 20;
/// How long the End Process button waits for the confirming second click.
const CONFIRM_MS: i64 = 5000;
/// `sel_pid` when no process is selected (pid 0 is the idle task).
const NO_SEL: u64 = u64::MAX;

fn now_ms() -> i64 {
    let t = sys::vdso_uptime_ms();
    if t >= 0 { t } else { sys::gettime() * 1000 }
}

// ── small draw helpers ───────────────────────────────────────────────────────
// Layout is written in logical (LTR) coordinates; these helpers mirror
// horizontally across the window when the locale is RTL. Input x is mirrored
// the same way (`logical_x`), so painting and hit-testing share one geometry.

/// Physical x of the logical span `[x, x+wd)`.
fn mx(x: i32, wd: i32) -> i32 {
    i18n::mirror_x(x, wd, 0, w())
}
/// Physical x of a logical point (circle centres, line ends).
fn mp(x: i32) -> i32 {
    mx(x, 0)
}
/// Logical x of a physical pointer column.
fn logical_x(x: i32) -> i32 {
    mx(x, 1)
}
/// Text whose leading edge is at logical `x`; returns its width.
fn t(c: &mut Canvas, x: i32, y: i32, s: &str, col: u32, px: i32) -> i32 {
    let px = px.max(1) as u32;
    if is_rtl() {
        let tw = c.measure_text_px(s, px);
        c.draw_text_px(mx(x, tw), y, s, col, px);
        tw
    } else {
        c.draw_text_px(x, y, s, col, px)
    }
}
/// Text whose trailing edge is at logical `rx`.
fn tr_(c: &mut Canvas, rx: i32, y: i32, s: &str, col: u32, px: i32) {
    let tw = c.measure_text_px(s, px as u32);
    c.draw_text_px(mx(rx - tw, tw), y, s, col, px as u32);
}
/// Text centred in the logical span `[x, x+wd)`.
fn tc(c: &mut Canvas, x: i32, wd: i32, y: i32, s: &str, col: u32, px: i32) {
    let tw = c.measure_text_px(s, px as u32);
    c.draw_text_px(mx(x + (wd - tw) / 2, tw), y, s, col, px as u32);
}
fn prect(c: &mut Canvas, x: i32, y: i32, w: i32, h: i32, col: u32) {
    c.fill_rect(x, y, w.max(0) as u32, h.max(0) as u32, col);
}
fn prrect(c: &mut Canvas, x: i32, y: i32, w: i32, h: i32, r: i32, col: u32) {
    c.fill_round_rect_aa(x, y, w.max(0) as u32, h.max(0) as u32, r.max(0) as u32, col);
}
fn pframe(c: &mut Canvas, x: i32, y: i32, w: i32, h: i32, r: i32, fill: u32, line: u32) {
    prrect(c, x, y, w, h, r, line);
    prrect(c, x + 1, y + 1, w - 2, h - 2, r - 1, fill);
}
fn rect(c: &mut Canvas, x: i32, y: i32, w: i32, h: i32, col: u32) {
    prect(c, mx(x, w.max(0)), y, w, h, col);
}
fn rrect(c: &mut Canvas, x: i32, y: i32, w: i32, h: i32, r: i32, col: u32) {
    prrect(c, mx(x, w.max(0)), y, w, h, r, col);
}
fn frame(c: &mut Canvas, x: i32, y: i32, w: i32, h: i32, r: i32, fill: u32, line: u32) {
    pframe(c, mx(x, w.max(0)), y, w, h, r, fill, line);
}
fn dot(c: &mut Canvas, cx: i32, cy: i32, r: u32, col: u32) {
    c.fill_circle_aa(mp(cx), cy, r, col);
}
/// Physical rect of a logical one.
fn prect_of(r: Rect) -> Rect {
    Rect::new(mx(r.x, r.w as i32), r.y, r.w, r.h)
}
fn mix(a: u32, b: u32, t: u32) -> u32 {
    let ch = |s: u32| {
        let (x, y) = ((a >> s) & 0xFF, (b >> s) & 0xFF);
        ((x * (255 - t) + y * t) / 255) << s
    };
    ch(16) | ch(8) | ch(0)
}

/// Substitute `args` for the `{}` placeholders of `tpl`, in order (an argument
/// that itself contains `{}` is left alone).
fn fill(tpl: &str, args: &[&str]) -> String {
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
fn human(bytes: u64) -> String {
    fmt().bytes_short(bytes)
}
fn pct(p: u64) -> String {
    fmt().percent(p as i64)
}
fn count(n: u64) -> String {
    fmt().int(n as i64)
}
fn name_of(raw: &[u8]) -> &str {
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    let s = core::str::from_utf8(&raw[..end]).unwrap_or("?");
    match s.rfind('/') {
        Some(i) => &s[i + 1..],
        None => s,
    }
}
fn state_label(code: u32) -> (&'static str, u32) {
    match code {
        1 => (tr("sysmon.state.ready"), 0x7C8496),
        2 => (tr("sysmon.state.running"), GREEN),
        3 => (tr("sysmon.state.waiting"), AMBER),
        4 => (tr("sysmon.state.sleeping"), 0x5A86F2),
        5 => (tr("sysmon.state.blocked"), RED),
        6 => (tr("sysmon.state.zombie"), RED),
        _ => (tr("sysmon.state.idle"), 0x7C8496),
    }
}
fn svc_state_label(code: u32) -> (&'static str, u32) {
    match code {
        2 => (tr("sysmon.state.running"), GREEN),
        1 => (tr("sysmon.state.starting"), AMBER),
        3 => (tr("sysmon.state.stopping"), AMBER),
        4 => (tr("sysmon.state.failed"), RED),
        5 => (tr("sysmon.state.disabled"), 0x7C8496),
        _ => (tr("sysmon.state.stopped"), 0x7C8496),
    }
}
fn uptime_str(ticks: u64) -> String {
    let f = fmt();
    let s = ticks / 100;
    let n = |v: u64| f.digits(&alloc::format!("{}", v));
    let n2 = |v: u64| f.digits(&alloc::format!("{:02}", v));
    if s >= 86400 {
        fill(tr("sysmon.dur.dhm"), &[&n(s / 86400), &n((s / 3600) % 24), &n2((s / 60) % 60)])
    } else {
        fill(tr("sysmon.dur.hms"), &[&n(s / 3600), &n2((s / 60) % 60), &n2(s % 60)])
    }
}

fn fit_px(c: &mut Canvas, s: &str, px: u32, maxw: i32) -> String {
    if c.measure_text_px(s, px) <= maxw {
        return String::from(s);
    }
    let mut out = String::new();
    for ch in s.chars() {
        out.push(ch);
        if c.measure_text_px(&out, px) > maxw - 12 {
            out.pop();
            break;
        }
    }
    out.push('…');
    out
}

/// Line + soft fill graph of `vals` (0..=`max`) inside the logical rect `r`,
/// newest on the right. Only the placement mirrors in RTL: time keeps flowing
/// left → right, as is usual for charts.
fn graph(c: &mut Canvas, r: Rect, vals: &[u64], max: u64, col: u32) {
    let r = prect_of(r);
    pframe(c, r.x, r.y, r.w as i32, r.h as i32, 10, bg(), border());
    for k in 1..4 {
        prect(c, r.x + 8, r.y + r.h as i32 * k / 4, r.w as i32 - 16, 1, mix(bg(), border(), 160));
    }
    if vals.len() < 2 || max == 0 {
        return;
    }
    let (x0, y0, gw, gh) = (r.x + 8, r.y + 8, r.w as i32 - 16, r.h as i32 - 16);
    let n = HIST.max(2) as i64;
    let start = n - vals.len() as i64;
    let pt = |i: usize| -> (i32, i32) {
        let v = vals[i].min(max) as i64;
        let x = x0 + ((start + i as i64) * gw as i64 / (n - 1)) as i32;
        let y = y0 + gh - (v * gh as i64 / max as i64) as i32;
        (x, y)
    };
    let fill = mix(bg(), col, 55);
    for i in 1..vals.len() {
        let (ax, ay) = pt(i - 1);
        let (bx, by) = pt(i);
        let span = (bx - ax).max(1);
        for x in ax..bx.max(ax + 1) {
            let y = ay + (by - ay) * (x - ax) / span;
            prect(c, x, y, 1, y0 + gh - y, fill);
        }
    }
    for i in 1..vals.len() {
        let (ax, ay) = pt(i - 1);
        let (bx, by) = pt(i);
        c.stroke_line_aa(ax, ay, bx, by, 2, col);
    }
}

/// A tiny sparkline in the logical rect `r` (time left → right, like `graph`).
fn sparkline_u64(c: &mut Canvas, r: Rect, vals: &[u64], max: u64, col: u32) {
    if vals.len() < 2 || max == 0 {
        return;
    }
    let r = prect_of(r);
    let n = vals.len() as i32;
    let mut prev: Option<(i32, i32)> = None;
    for (i, v) in vals.iter().enumerate() {
        let x = r.x + i as i32 * (r.w as i32 - 1) / (n - 1).max(1);
        let y = r.y + r.h as i32 - 1 - ((*v).min(max) * (r.h as u64 - 1) / max) as i32;
        if let Some((px, py)) = prev {
            c.line_aa(px, py, x, y, col);
        }
        prev = Some((x, y));
    }
}

#[derive(Clone)]
struct Proc {
    pid: u64,
    name: String,
    state: u32,
    uid: u32,
    cpu_pct: u32,
    mem_kb: u64,
    disk: u64,
    net: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortKey {
    Name,
    Pid,
    User,
    State,
    Cpu,
    Mem,
    Disk,
    Net,
}

/// A process-table column: title, logical x, width, sort key, trailing-aligned.
struct Col {
    title: &'static str,
    x: i32,
    w: i32,
    key: SortKey,
    right: bool,
}

/// Columns laid out (logically, LTR) for the current width (Disk / Net drop
/// off when narrow). `right` = trailing-aligned (numbers).
fn columns() -> Vec<Col> {
    let width = w() - 32;
    let wide = width >= 700;
    let mid = width >= 520;
    let mut specs: Vec<(&'static str, i32, SortKey, bool)> = alloc::vec![
        (tr("sysmon.col.name"), 30, SortKey::Name, false),
        (tr("sysmon.col.pid"), 8, SortKey::Pid, true),
        (tr("sysmon.col.user"), 10, SortKey::User, false),
    ];
    if mid {
        specs.push((tr("sysmon.col.status"), 12, SortKey::State, false));
    }
    specs.push((tr("sysmon.col.cpu"), 16, SortKey::Cpu, false));
    specs.push((tr("settings.memory"), 12, SortKey::Mem, true));
    if wide {
        specs.push((tr("sysmon.col.disk"), 10, SortKey::Disk, true));
        specs.push((tr("sysmon.col.network"), 10, SortKey::Net, true));
    }
    let total: i32 = specs.iter().map(|s| s.1).sum();
    let mut x = 16;
    specs
        .into_iter()
        .map(|(title, pct, key, right)| {
            let cw = width * pct / total;
            let c = Col { title, x, w: cw, key, right };
            x += cw;
            c
        })
        .collect()
}

struct App {
    tab: u8, // 0 = processes, 1 = performance, 2 = services
    sel_pid: u64,
    sel_svc: usize,
    scroll: usize,
    sort: SortKey,
    desc: bool,
    filter: String,
    /// The filter field's editor (`filter` mirrors its text). A cell: the
    /// renderer takes `&App` and the editor caches its layout when drawn.
    filter_ed: core::cell::RefCell<widget::LineEdit>,
    procs: Vec<Proc>,
    svcs: Vec<SvcInfo>,
    prev_cpu: Vec<(u64, u64)>,
    prev_uptime: u64,
    proc_hist: Vec<(u64, Vec<u8>)>,
    cpu_hist: Vec<u64>,
    mem_hist: Vec<u64>,
    mem_total: u64,
    info: sys::SysInfo,
    users: Vec<(u32, String)>,
    confirm: i64,
    msg: String,
    hover: i32,
}

fn push_hist<T>(v: &mut Vec<T>, x: T, cap: usize) {
    v.push(x);
    if v.len() > cap {
        v.remove(0);
    }
}

impl App {
    fn list_top(&self) -> i32 {
        match self.tab {
            0 => HEADER_H + CARDS_H + TOOL_H + COLHDR_H,
            _ => HEADER_H + TOOL_H + COLHDR_H,
        }
    }
    fn rows_visible(&self) -> usize {
        ((h() - self.list_top() - FOOTER_H) / ROW_H).max(0) as usize
    }
    /// Processes shown (after the filter), in sort order.
    fn shown(&self) -> Vec<usize> {
        let f = self.filter.to_lowercase();
        // PIDs are shown with ASCII digits; accept Arabic-Indic ones typed too.
        let fd: String = f
            .chars()
            .map(|ch| match ch {
                '\u{0660}'..='\u{0669}' => char::from(b'0' + (ch as u32 - 0x0660) as u8),
                _ => ch,
            })
            .collect();
        (0..self.procs.len())
            .filter(|&i| {
                f.is_empty() || self.procs[i].name.to_lowercase().contains(&f) || alloc::format!("{}", self.procs[i].pid).starts_with(&fd)
            })
            .collect()
    }
    fn user_name(&self, uid: u32) -> String {
        match uid {
            0 => String::from("root"),
            65534 => String::from("guest"),
            1 => String::from("system"),
            u => self.users.iter().find(|(x, _)| *x == u).map_or_else(|| alloc::format!("{}", u), |(_, n)| n.clone()),
        }
    }

    fn sort_procs(&mut self) {
        let users: Vec<(u64, String)> = self.procs.iter().map(|p| (p.pid, self.user_name(p.uid))).collect();
        let uname = |pid: u64| users.iter().find(|(p, _)| *p == pid).map(|(_, n)| n.clone()).unwrap_or_default();
        let key = self.sort;
        self.procs.sort_by(|a, b| {
            let o = match key {
                SortKey::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                SortKey::Pid => a.pid.cmp(&b.pid),
                SortKey::User => uname(a.pid).cmp(&uname(b.pid)),
                SortKey::State => a.state.cmp(&b.state),
                // Busy / big first by default.
                SortKey::Cpu => b.cpu_pct.cmp(&a.cpu_pct),
                SortKey::Mem => b.mem_kb.cmp(&a.mem_kb),
                SortKey::Disk => b.disk.cmp(&a.disk),
                SortKey::Net => b.net.cmp(&a.net),
            }
            .then(a.pid.cmp(&b.pid));
            if self.desc { o.reverse() } else { o }
        });
    }

    fn refresh(&mut self) {
        let mut raw: Vec<ProcInfo> = Vec::new();
        let mut info = ProcInfo::zeroed();
        let mut i = 0u64;
        while sys::procinfo(i, &mut info) > 0 {
            raw.push(info);
            i += 1;
            if raw.len() >= 256 {
                break;
            }
        }
        let mut si = sys::SysInfo::zeroed();
        sys::sysinfo(&mut si);
        let elapsed = si.uptime_ticks.saturating_sub(self.prev_uptime).max(1);
        let first = self.prev_uptime == 0;
        self.prev_uptime = si.uptime_ticks;
        let mut procs = Vec::new();
        let mut snap = Vec::new();
        let mut busy: u64 = 0;
        let mut hist = Vec::new();
        for p in &raw {
            let prev = self.prev_cpu.iter().find(|(id, _)| *id == p.pid).map(|(_, c)| *c).unwrap_or(p.cpu_ticks);
            let d = p.cpu_ticks.saturating_sub(prev);
            let name = String::from(name_of(&p.name));
            if !name.contains("idle") {
                busy += d;
            }
            let pct = (((d * 100) / elapsed) as u32).min(100);
            let mut h = self.proc_hist.iter().find(|(id, _)| *id == p.pid).map(|(_, h)| h.clone()).unwrap_or_default();
            if !first {
                push_hist(&mut h, pct as u8, PROC_HIST);
            }
            hist.push((p.pid, h));
            procs.push(Proc { pid: p.pid, name, state: p.state, uid: p.uid, cpu_pct: pct, mem_kb: p.mem_kb, disk: p.disk_bytes, net: p.net_bytes });
            snap.push((p.pid, p.cpu_ticks));
        }
        self.procs = procs;
        self.prev_cpu = snap;
        self.proc_hist = hist;
        self.sort_procs();
        if !first {
            push_hist(&mut self.cpu_hist, ((busy * 100) / elapsed).min(100), HIST);
        }
        let mut mi = sys::MemInfo::zeroed();
        let used = if sys::meminfo(&mut mi) >= 0 && mi.usable > 0 {
            self.mem_total = mi.usable;
            mi.usable.saturating_sub(mi.free)
        } else {
            si.frames_allocated.saturating_mul(4096)
        };
        push_hist(&mut self.mem_hist, used, HIST);
        self.info = si;

        let mut buf = [SvcInfo::zeroed(); 64];
        let n = sys::svc_list(&mut buf);
        self.svcs = if n > 0 { buf[..n as usize].to_vec() } else { Vec::new() };
        if self.sel_svc >= self.svcs.len() && !self.svcs.is_empty() {
            self.sel_svc = self.svcs.len() - 1;
        }
        if !self.procs.iter().any(|p| p.pid == self.sel_pid) {
            self.sel_pid = NO_SEL;
            self.confirm = 0;
        }
        self.clamp_scroll();
    }

    fn list_len(&self) -> usize {
        if self.tab == 2 { self.svcs.len() } else { self.shown().len() }
    }

    fn clamp_scroll(&mut self) {
        let max = self.list_len().saturating_sub(self.rows_visible());
        self.scroll = self.scroll.min(max);
    }

    fn reveal(&mut self, idx: usize) {
        let vis = self.rows_visible().max(1);
        if idx < self.scroll {
            self.scroll = idx;
        } else if idx >= self.scroll + vis {
            self.scroll = idx + 1 - vis;
        }
    }

    fn move_sel(&mut self, delta: i32) {
        if self.tab == 2 {
            let len = self.svcs.len();
            if len == 0 {
                return;
            }
            self.sel_svc = (self.sel_svc as i32 + delta).clamp(0, len as i32 - 1) as usize;
            self.reveal(self.sel_svc);
        } else if self.tab == 0 {
            let shown = self.shown();
            if shown.is_empty() {
                return;
            }
            let cur = shown.iter().position(|&i| self.procs[i].pid == self.sel_pid).map_or(-1, |p| p as i32);
            let n = (cur + delta).clamp(0, shown.len() as i32 - 1) as usize;
            self.sel_pid = self.procs[shown[n]].pid;
            self.confirm = 0;
            self.msg.clear();
            self.reveal(n);
        }
    }

    fn set_sort(&mut self, key: SortKey) {
        if self.sort == key {
            self.desc = !self.desc;
        } else {
            self.sort = key;
            self.desc = false;
        }
        self.sort_procs();
    }

    fn action_label(&self) -> &'static str {
        match self.tab {
            0 => tr(if self.confirm > 0 { "sysmon.action.confirm_end" } else { "sysmon.action.end" }),
            2 => match self.svcs.get(self.sel_svc) {
                Some(s) if s.state == 2 || s.state == 1 => tr("sysmon.action.stop_svc"),
                _ => tr("sysmon.action.start_svc"),
            },
            _ => "",
        }
    }
    fn action_enabled(&self) -> bool {
        match self.tab {
            0 => self.sel_pid != NO_SEL,
            2 => !self.svcs.is_empty(),
            _ => false,
        }
    }

    fn do_action(&mut self) {
        match self.tab {
            0 => {
                let Some(p) = self.procs.iter().find(|p| p.pid == self.sel_pid).cloned() else { return };
                if p.pid <= 4 || p.name == "compositor" || p.name == "inputd" || p.name == "windowd" {
                    self.msg = fill(tr("sysmon.msg.core"), &[&p.name]);
                    self.confirm = 0;
                    return;
                }
                // PIDs are identifiers: kept in ASCII digits in every locale.
                let pid = alloc::format!("{}", p.pid);
                if self.confirm == 0 {
                    self.confirm = now_ms() + CONFIRM_MS;
                    self.msg = fill(tr("sysmon.msg.confirm"), &[&p.name, &pid]);
                    return;
                }
                self.confirm = 0;
                let rc = sys::kill(p.pid);
                self.msg = if rc >= 0 {
                    sys::notify(tr("sysmon.notify.title"), &fill(tr("sysmon.notify.body"), &[&p.name, &pid]));
                    fill(tr("sysmon.msg.ended"), &[&p.name, &pid])
                } else {
                    fill(tr("sysmon.msg.failed"), &[&p.name, &fmt().int(rc)])
                };
            }
            2 => {
                if let Some(s) = self.svcs.get(self.sel_svc) {
                    let running = s.state == 2 || s.state == 1;
                    sys::svc_ctl(if running { 0 } else { 1 }, s.name_bytes());
                }
            }
            _ => {}
        }
    }
}

// ── Geometry (logical: LTR; mirrored on paint / pointer input in RTL) ─────────
const TABS: [&str; 3] = ["sysmon.tab.processes", "sysmon.tab.performance", "sysmon.tab.services"];
/// Width of the toolbar action button: fits the longest label of the tab
/// (measured at paint time, so it follows the locale).
static ACTION_W: AtomicU32 = AtomicU32::new(150);
fn tab_rect(i: i32) -> Rect {
    let tw = 112;
    let x0 = w() - 16 - 3 * tw - 8;
    Rect::new(x0 + 4 + i * tw, 12, tw as u32, 32)
}
fn tool_y(app: &App) -> i32 {
    if app.tab == 0 { HEADER_H + CARDS_H } else { HEADER_H }
}
fn action_rect(app: &App) -> Rect {
    let aw = ACTION_W.load(Ordering::Relaxed) as i32;
    Rect::new(w() - 16 - aw, tool_y(app) + 7, aw as u32, 32)
}
fn filter_rect(app: &App) -> Rect {
    let aw = ACTION_W.load(Ordering::Relaxed) as i32;
    Rect::new(16, tool_y(app) + 7, (w() - 16 - aw - 16 - 16).clamp(60, 320) as u32, 32)
}
fn row_at(app: &App, y: i32) -> Option<usize> {
    let top = app.list_top();
    if y < top || y >= h() - FOOTER_H {
        return None;
    }
    Some(((y - top) / ROW_H) as usize + app.scroll)
}
fn measure_action_w(c: &mut Canvas, app: &App) {
    let labels: &[&str] = match app.tab {
        0 => &["sysmon.action.end", "sysmon.action.confirm_end"],
        2 => &["sysmon.action.start_svc", "sysmon.action.stop_svc"],
        _ => &[],
    };
    let tw = labels.iter().map(|k| c.measure_text_px(tr(k), 13)).max().unwrap_or(0);
    ACTION_W.store((tw + 32).clamp(150, 240) as u32, Ordering::Relaxed);
}

// ── Rendering ────────────────────────────────────────────────────────────────
fn render(c: &mut Canvas, app: &App) {
    measure_action_w(c, app);
    let (cw, ch) = (w(), h());
    prect(c, 0, 0, cw, ch, bg());
    // Header: app glyph + title at the leading edge, segmented tabs trailing.
    prect(c, 0, 0, cw, HEADER_H, panel());
    prect(c, 0, HEADER_H - 1, cw, 1, border());
    rrect(c, 16, 14, 28, 28, 8, accent());
    // The bar-chart glyph is a chart: it stays rising left → right.
    let gx = mx(16, 28);
    for k in 0..3 {
        prect(c, gx + 6 + k * 6, 34 - (k + 1) * 5, 4, (k + 1) * 5, 0xFFFFFF);
    }
    let seg = tab_rect(0);
    let title = fit_px(c, tr("sysmon.title"), 17, seg.x - 4 - 54 - 8);
    t(c, 54, 17, &title, ink(), 17);
    frame(c, seg.x - 4, seg.y - 4, 3 * seg.w as i32 + 8, seg.h as i32 + 8, 10, field(), border());
    for (i, key) in TABS.iter().enumerate() {
        let r = tab_rect(i as i32);
        let active = app.tab as usize == i;
        if active {
            rrect(c, r.x, r.y, r.w as i32, r.h as i32, 8, accent());
        }
        let label = fit_px(c, tr(key), 13, r.w as i32 - 8);
        tc(c, r.x, r.w as i32, r.y + 8, &label, if active { 0xFFFFFF } else { muted() }, 13);
    }

    match app.tab {
        0 => {
            render_cards(c, app);
            render_toolbar(c, app, tr("sysmon.filter"));
            render_procs(c, app);
        }
        1 => render_perf(c, app, cw, ch),
        _ => {
            render_toolbar(c, app, "");
            render_services(c, app);
        }
    }

    // Footer.
    prect(c, 0, ch - FOOTER_H, cw, FOOTER_H, panel());
    prect(c, 0, ch - FOOTER_H, cw, 1, border());
    let summ = if !app.msg.is_empty() {
        app.msg.clone()
    } else {
        match app.tab {
            0 => {
                let n = count(app.shown().len() as u64);
                if app.filter.is_empty() {
                    let cpu = pct(app.cpu_hist.last().copied().unwrap_or(0));
                    fill("{} · {} · {}", &[&fill(tr("sysmon.footer.procs"), &[&n]), &fill(tr("sysmon.footer.cpu"), &[&cpu]), tr("sysmon.footer.hint")])
                } else {
                    fill(tr("sysmon.footer.match"), &[&n, &count(app.procs.len() as u64), &app.filter])
                }
            }
            1 => fill(tr("sysmon.footer.sampled"), &[&count(app.cpu_hist.len() as u64)]),
            _ => fill(tr("sysmon.footer.services"), &[&count(app.svcs.len() as u64)]),
        }
    };
    let summ = fit_px(c, &summ, 12, cw - 32);
    t(c, 16, ch - FOOTER_H + 10, &summ, if app.confirm > 0 { AMBER } else { muted() }, 12);
}

fn render_cards(c: &mut Canvas, app: &App) {
    let (cw, y) = (w(), HEADER_H + 14);
    let n = if cw >= 640 { 4 } else { 2 };
    let gap = 12;
    let card_w = (cw - 32 - gap * (n - 1)) / n;
    let card_h = CARDS_H - 22;
    let cpu = app.cpu_hist.last().copied().unwrap_or(0);
    let mem = app.mem_hist.last().copied().unwrap_or(0);
    let total = app.mem_total.max(1);
    for k in 0..n {
        let x = 16 + k * (card_w + gap);
        frame(c, x, y, card_w, card_h, 12, card(), border());
        let (label, value, col) = match k {
            0 => (tr("sysmon.col.cpu"), pct(cpu), accent()),
            1 => (tr("settings.memory"), fill("{} / {}", &[&human(mem), &human(total)]), VIOLET),
            2 => (tr("sysmon.tab.processes"), count(app.procs.len() as u64), GREEN),
            _ => (tr("settings.uptime"), uptime_str(app.info.uptime_ticks), AMBER),
        };
        // Leave room for the CPU sparkline at the trailing edge.
        let room = if k == 0 { card_w - 28 - 84 } else { card_w - 28 };
        let l = fit_px(c, label, 12, room);
        t(c, x + 14, y + 10, &l, muted(), 12);
        let v = fit_px(c, &value, 17, room);
        t(c, x + 14, y + 30, &v, ink(), 17);
        match k {
            0 => sparkline_u64(c, Rect::new(x + card_w - 84, y + 14, 70, (card_h - 28) as u32), &app.cpu_hist, 100, col),
            1 => {
                // Usage meter: fills from the leading edge (right in RTL).
                let bw = card_w - 28;
                rrect(c, x + 14, y + card_h - 10, bw, 4, 2, mix(card(), border(), 200));
                let f = (bw as u64 * mem.min(total) / total) as i32;
                rrect(c, x + 14, y + card_h - 10, f.max(4), 4, 2, col);
            }
            _ => {}
        }
    }
}

fn render_toolbar(c: &mut Canvas, app: &App, placeholder: &str) {
    let y = tool_y(app);
    if !placeholder.is_empty() {
        let f = filter_rect(app);
        let focused = !app.filter.is_empty() || app.filter_ed.borrow().has_selection();
        frame(c, f.x, f.y, f.w as i32, f.h as i32, 9, field(), if focused { accent() } else { border() });
        // Magnifier (handle points away from the text, so it mirrors too).
        dot(c, f.x + 16, f.y + 14, 6, muted());
        dot(c, f.x + 16, f.y + 14, 4, field());
        c.stroke_line_aa(mp(f.x + 20), f.y + 18, mp(f.x + 24), f.y + 22, 2, muted());
        let room = f.w as i32 - 32 - 10;
        if app.filter.is_empty() {
            let ph = fit_px(c, placeholder, 13, room);
            t(c, f.x + 32, f.y + 8, &ph, faint(), 13);
        }
        // The editable filter (typing always goes to it on this tab):
        // caret, selection, scrolled to the caret, clipped to the field.
        let er = Rect::new(mx(f.x + 30, room + 4), f.y + 4, (room + 4) as u32, f.h - 8);
        let col = widget::EditColors::new(ink(), faint(), accent());
        app.filter_ed.borrow_mut().draw(c, er, 13, &col, true);
    } else {
        t(c, 16, y + 15, tr("sysmon.services_heading"), ink(), 14);
    }
    let a = action_rect(app);
    let enabled = app.action_enabled();
    let danger = app.tab == 0;
    let col = if !enabled { mix(bg(), border(), 255) } else if danger { RED } else { accent() };
    rrect(c, a.x, a.y, a.w as i32, a.h as i32, 9, col);
    let label = fit_px(c, app.action_label(), 13, a.w as i32 - 16);
    tc(c, a.x, a.w as i32, a.y + 8, &label, if enabled { 0xFFFFFF } else { faint() }, 13);
}

fn header_row(c: &mut Canvas, y: i32) {
    prect(c, 0, y, w(), COLHDR_H, bg());
    prect(c, 16, y + COLHDR_H - 1, w() - 32, 1, border());
}

fn render_procs(c: &mut Canvas, app: &App) {
    let cw = w();
    let hy = HEADER_H + CARDS_H + TOOL_H;
    header_row(c, hy);
    let cols = columns();
    for col in &cols {
        let active = col.key == app.sort;
        let fg = if active { ink() } else { muted() };
        let title = fit_px(c, col.title, 12, col.w - 24);
        let tw = c.measure_text_px(&title, 12);
        let tx = if col.right { col.x + col.w - 10 - tw } else { col.x + 4 };
        t(c, tx, hy + 7, &title, fg, 12);
        if active {
            // Sort caret on the title's trailing side (symmetric, so it needs
            // no flip): up = ascending in the column's natural order.
            let up = !app.desc ^ matches!(col.key, SortKey::Cpu | SortKey::Mem | SortKey::Disk | SortKey::Net);
            let ax = if col.right { tx - 10 } else { tx + tw + 6 };
            let cy = hy + 14;
            for k in 0..4 {
                let yy = if up { cy - 2 + k } else { cy + 2 - k };
                rect(c, ax + 3 - k, yy, 1 + 2 * k, 1, accent());
            }
        }
    }
    let top = app.list_top();
    let rows = app.rows_visible();
    let shown = app.shown();
    for (vis, &pi) in shown.iter().enumerate().skip(app.scroll).take(rows) {
        let p = &app.procs[pi];
        let y = top + (vis - app.scroll) as i32 * ROW_H;
        let selected = p.pid == app.sel_pid;
        let rowbg = if selected {
            if app.confirm > 0 { mix(bg(), RED, 60) } else { sel_bg() }
        } else if app.hover == vis as i32 {
            mix(bg(), border(), 130)
        } else if vis % 2 == 1 {
            row_alt()
        } else {
            bg()
        };
        prrect(c, 8, y + 1, cw - 16, ROW_H - 2, 6, rowbg);
        let ty = y + (ROW_H - 13) / 2 - 1;
        for col in &cols {
            match col.key {
                SortKey::Name => {
                    // App initial badge.
                    let hue = [0x5A86F2u32, 0x2FA86A, 0x9B6FE8, 0xE0763C, 0x2BB3C0, 0xD15B9E][(p.pid % 6) as usize];
                    rrect(c, col.x + 4, y + 7, 16, 16, 5, hue);
                    let ini = p.name.chars().next().map(|ch| ch.to_ascii_uppercase()).unwrap_or('?');
                    let mut b = [0u8; 4];
                    let s = ini.encode_utf8(&mut b);
                    tc(c, col.x + 4, 16, y + 9, s, 0xFFFFFF, 10);
                    let nm = fit_px(c, &p.name, 13, col.w - 34);
                    t(c, col.x + 28, ty, &nm, ink(), 13);
                }
                SortKey::Pid => tr_(c, col.x + col.w - 10, ty, &alloc::format!("{}", p.pid), muted(), 12),
                SortKey::User => {
                    let u = fit_px(c, &app.user_name(p.uid), 12, col.w - 8);
                    t(c, col.x + 4, ty, &u, muted(), 12);
                }
                SortKey::State => {
                    let (label, scol) = state_label(p.state);
                    dot(c, col.x + 9, y + ROW_H / 2, 3, scol);
                    let l = fit_px(c, label, 12, col.w - 22);
                    t(c, col.x + 18, ty, &l, muted(), 12);
                }
                SortKey::Cpu => {
                    let v = p.cpu_pct;
                    let col_c = if v >= 50 { RED } else if v >= 20 { AMBER } else { accent() };
                    t(c, col.x + 4, ty, &pct(v as u64), if v >= 50 { RED } else { ink() }, 12);
                    // Usage bar: fills from the leading edge (right in RTL).
                    let bx = col.x + 44;
                    let bw = col.w - 54;
                    if bw > 16 {
                        rrect(c, bx, y + ROW_H / 2 - 3, bw, 6, 3, mix(rowbg, border(), 200));
                        let f = bw * v.min(100) as i32 / 100;
                        if f > 0 {
                            rrect(c, bx, y + ROW_H / 2 - 3, f.max(6), 6, 3, col_c);
                        }
                    }
                }
                SortKey::Mem => {
                    let v = fit_px(c, &human(p.mem_kb * 1024), 12, col.w - 12);
                    tr_(c, col.x + col.w - 10, ty, &v, ink(), 12);
                }
                SortKey::Disk => {
                    let v = fit_px(c, &human(p.disk), 12, col.w - 12);
                    tr_(c, col.x + col.w - 10, ty, &v, muted(), 12);
                }
                SortKey::Net => {
                    let v = fit_px(c, &human(p.net), 12, col.w - 12);
                    tr_(c, col.x + col.w - 10, ty, &v, muted(), 12);
                }
            }
        }
    }
    if shown.is_empty() {
        let msg = tr(if app.filter.is_empty() { "sysmon.empty.none" } else { "sysmon.empty.filter" });
        tc(c, 0, cw, top + 40, msg, faint(), 13);
    }
    scrollbar(c, app, shown.len(), rows);
}

/// Scrollbar on the trailing edge (left in RTL).
fn scrollbar(c: &mut Canvas, app: &App, len: usize, rows: usize) {
    if len > rows && rows > 0 {
        let top = app.list_top();
        let track = (h() - top - FOOTER_H) as usize;
        let th = (track * rows / len).max(20);
        let ty = top + (track.saturating_sub(th) * app.scroll / (len - rows).max(1)) as i32;
        rrect(c, w() - 7, ty, 4, th as i32, 2, mix(bg(), muted(), 120));
    }
}

fn render_services(c: &mut Canvas, app: &App) {
    let cw = w();
    let hy = HEADER_H + TOOL_H;
    header_row(c, hy);
    let (sx, px_) = (cw * 55 / 100, cw * 80 / 100);
    t(c, 20, hy + 7, tr("sysmon.col.service"), muted(), 12);
    t(c, sx, hy + 7, tr("sysmon.col.status"), muted(), 12);
    t(c, px_, hy + 7, tr("sysmon.col.pid"), muted(), 12);
    let top = app.list_top();
    let rows = app.rows_visible();
    for (i, s) in app.svcs.iter().enumerate().skip(app.scroll).take(rows) {
        let y = top + (i - app.scroll) as i32 * ROW_H;
        let rowbg = if i == app.sel_svc { sel_bg() } else if i % 2 == 1 { row_alt() } else { bg() };
        prrect(c, 8, y + 1, cw - 16, ROW_H - 2, 6, rowbg);
        let (slab, scol) = svc_state_label(s.state);
        let nm = core::str::from_utf8(s.name_bytes()).unwrap_or("?");
        let ty = y + (ROW_H - 13) / 2 - 1;
        let nm = fit_px(c, nm, 13, sx - 20 - 12);
        t(c, 20, ty, &nm, ink(), 13);
        let pill_w = c.measure_text_px(slab, 11) + 22;
        rrect(c, sx, y + 6, pill_w, ROW_H - 12, (ROW_H - 12) / 2, mix(rowbg, scol, 50));
        dot(c, sx + 9, y + ROW_H / 2, 3, scol);
        t(c, sx + 16, y + 8, slab, scol, 11);
        if s.pid != 0 {
            t(c, px_, ty, &alloc::format!("{}", s.pid), muted(), 12);
        }
    }
    scrollbar(c, app, app.svcs.len(), rows);
}

fn render_perf(c: &mut Canvas, app: &App, cw: i32, ch: i32) {
    let pad = 16;
    let top = HEADER_H + pad;
    let stats_h = 72;
    let avail_h = ch - top - FOOTER_H - pad - stats_h - pad;
    let side = cw >= 760;
    let (gw, gh) = if side { ((cw - 3 * pad) / 2, avail_h) } else { (cw - 2 * pad, (avail_h - pad) / 2) };
    let cpu_now = app.cpu_hist.last().copied().unwrap_or(0);
    let mem_now = app.mem_hist.last().copied().unwrap_or(0);
    let peak = app.mem_total.max(app.mem_hist.iter().copied().max().unwrap_or(1)).max(1);
    let cards: [(&str, String, &[u64], u64, u32); 2] = [
        (tr("sysmon.col.cpu"), pct(cpu_now), &app.cpu_hist, 100, accent()),
        (tr("settings.memory"), fill(tr("sysmon.mem_of"), &[&human(mem_now), &human(app.mem_total.max(1))]), &app.mem_hist, peak, VIOLET),
    ];
    for (k, (label, value, vals, max, col)) in cards.iter().enumerate() {
        let (x, y) = if side { (pad + k as i32 * (gw + pad), top) } else { (pad, top + k as i32 * (gh + pad)) };
        let lw = t(c, x, y, label, ink(), 15);
        let v = fit_px(c, value, 15, gw - lw - 16);
        tr_(c, x + gw, y, &v, *col, 15);
        graph(c, Rect::new(x, y + 24, gw as u32, (gh - 24).max(40) as u32), vals, *max, *col);
    }
    let y2 = ch - FOOTER_H - pad - stats_h;
    let si = &app.info;
    let stats: [(&str, String); 4] = [
        (tr("sysmon.tab.processes"), count(si.process_count as u64)),
        (tr("settings.uptime"), uptime_str(si.uptime_ticks)),
        (
            tr("sysmon.heap"),
            if si.heap_allocated == 0 {
                String::from(tr("sysmon.not_reported"))
            } else {
                fill(tr("sysmon.heap_peak"), &[&human(si.heap_allocated), &human(si.heap_peak)])
            },
        ),
        (tr("sysmon.busiest"), app.procs.iter().max_by_key(|p| p.cpu_pct).map_or(String::from("—"), |p| fill("{} · {}", &[&p.name, &pct(p.cpu_pct as u64)]))),
    ];
    let colw = (cw - 2 * pad) / 4;
    for (k, (label, val)) in stats.iter().enumerate() {
        let x = pad + k as i32 * colw;
        frame(c, x, y2, colw - 8, stats_h, 12, card(), border());
        let l = fit_px(c, label, 12, colw - 32);
        t(c, x + 12, y2 + 12, &l, muted(), 12);
        let v = fit_px(c, val, 14, colw - 32);
        t(c, x + 12, y2 + 36, &v, ink(), 14);
    }
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    sys::debug(b"[sysmonitor] starting");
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
        wsproto::register_ex(iw as u16, ih as u16, sw as u16, shm as u64, b"System Monitor", wsproto::REG_KEY_EVENTS, 0).as_slice(),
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
        tab: 0,
        sel_pid: NO_SEL,
        sel_svc: 0,
        scroll: 0,
        sort: SortKey::Cpu,
        desc: false,
        filter: String::new(),
        filter_ed: core::cell::RefCell::new(widget::LineEdit::new().max_bytes(40)),
        procs: Vec::new(),
        svcs: Vec::new(),
        prev_cpu: Vec::new(),
        prev_uptime: 0,
        proc_hist: Vec::new(),
        cpu_hist: Vec::new(),
        mem_hist: Vec::new(),
        mem_total: 0,
        info: sys::SysInfo::zeroed(),
        users: sys::list_users(),
        confirm: 0,
        msg: String::new(),
        hover: -1,
    };
    app.refresh();
    let mut present = |canvas: &mut Canvas, app: &App| -> Option<(u32, u32)> {
        render(canvas, app);
        canvas.resolve_downsample_diff(1, shm_px, sw)
    };
    let _ = present(&mut canvas, &app);
    sys::display_send_to(server, wsproto::commit(window_id, 0, 0, iw as u16, ih as u16).as_slice());

    let mut last_refresh = now_ms();
    let mut locale = i18n::locale();
    let mut mods = 0u8;
    let mut pointer = sys::PointerShape::new();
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
                    // Hit-testing works in logical (LTR) coordinates.
                    let (x, y) = (logical_x(ex as i32 / u), ey as i32 / u);
                    if kind == wsproto::MOUSE_MOVE || kind == wsproto::MOUSE_PRESS {
                        // I-beam over the filter field, the arrow elsewhere.
                        pointer.text_if(server, window_id, app.tab == 0 && filter_rect(&app).contains(x, y));
                    }
                    if kind == wsproto::MOUSE_MOVE {
                        let hv = if app.tab == 0 { row_at(&app, y).map_or(-1, |r| r as i32) } else { -1 };
                        if hv != app.hover {
                            app.hover = hv;
                            dirty = true;
                        }
                    }
                    // The filter field: caret / selection by mouse (it hit-tests
                    // in window coordinates — it mirrors itself).
                    let wx = ex as i32 / u;
                    if app.filter_ed.get_mut().is_dragging() {
                        if kind == wsproto::MOUSE_RELEASE || btn & wsproto::MOUSE_LEFT == 0 {
                            app.filter_ed.get_mut().release();
                        } else if app.filter_ed.get_mut().drag(wx, y) {
                            dirty = true;
                        }
                    }
                    if kind == wsproto::MOUSE_PRESS && btn & wsproto::MOUSE_LEFT != 0 && app.tab == 0 && filter_rect(&app).contains(x, y) {
                        app.filter_ed.get_mut().press(wx, y, mods & sys::KMOD_SHIFT != 0, now_ms());
                        dirty = true;
                    } else if kind == wsproto::MOUSE_PRESS && btn & wsproto::MOUSE_LEFT != 0 {
                        dirty = true;
                        if let Some(i) = (0..3).find(|&i| tab_rect(i).contains(x, y)) {
                            app.tab = i as u8;
                            app.scroll = 0;
                            app.confirm = 0;
                            app.msg.clear();
                        } else if app.tab != 1 && action_rect(&app).contains(x, y) {
                            if app.action_enabled() {
                                app.do_action();
                                app.refresh();
                            }
                        } else if app.tab == 0 && y >= app.list_top() - COLHDR_H && y < app.list_top() {
                            if let Some(col) = columns().into_iter().find(|c| x >= c.x && x < c.x + c.w) {
                                app.set_sort(col.key);
                            }
                        } else if let (true, Some(idx)) = (app.tab != 1, row_at(&app, y)) {
                            if app.tab == 0 {
                                let shown = app.shown();
                                if let Some(&pi) = shown.get(idx) {
                                    let pid = app.procs[pi].pid;
                                    if pid != app.sel_pid {
                                        app.confirm = 0;
                                        app.msg.clear();
                                    }
                                    app.sel_pid = pid;
                                }
                            } else if idx < app.svcs.len() {
                                app.sel_svc = idx;
                            }
                        }
                    }
                }
                wsproto::SCROLL => {
                    let (_wid, _x, _y, delta) = wsproto::parse_scroll(&buf[..n]);
                    let max = app.list_len().saturating_sub(app.rows_visible());
                    app.scroll = (app.scroll as i32 - delta as i32 * 3).clamp(0, max as i32) as usize;
                    dirty = true;
                }
                wsproto::KEYEV => {
                    let (_wid, k) = wsproto::parse_keyev(&buf[..n]);
                    mods = k.mods;
                    if !k.down() {
                        continue;
                    }
                    dirty = true;
                    let ctrl = k.mods & sys::KMOD_CTRL != 0;
                    let page = app.rows_visible().max(1) as i32;
                    // Processes tab: the filter field edits (caret, selection,
                    // clipboard); the list keeps Up/Down/PgUp/PgDn, Tab, Esc,
                    // Enter — and Home/End/Delete while the filter is empty.
                    let list_key = matches!(k.code, sys::KEY_UP | sys::KEY_DOWN | sys::KEY_PGUP | sys::KEY_PGDN | sys::KEY_TAB | sys::KEY_ESC | sys::KEY_ENTER)
                        || (app.filter.is_empty() && matches!(k.code, sys::KEY_HOME | sys::KEY_END | sys::KEY_DELETE));
                    if app.tab == 0 && !list_key {
                        let r = app.filter_ed.get_mut().key_event(&k);
                        if r.changed() {
                            app.filter = String::from(app.filter_ed.get_mut().value());
                            app.scroll = 0;
                        }
                        if r.handled() {
                            continue;
                        }
                    }
                    match k.code {
                        sys::KEY_UP => app.move_sel(-1),
                        sys::KEY_DOWN => app.move_sel(1),
                        sys::KEY_PGUP => app.move_sel(-page),
                        sys::KEY_PGDN => app.move_sel(page),
                        sys::KEY_HOME => app.move_sel(-100_000),
                        sys::KEY_END => app.move_sel(100_000),
                        sys::KEY_TAB => {
                            app.tab = (app.tab + 1) % 3;
                            app.scroll = 0;
                            app.confirm = 0;
                            app.msg.clear();
                        }
                        sys::KEY_ESC => {
                            if app.confirm > 0 || !app.msg.is_empty() {
                                app.confirm = 0;
                                app.msg.clear();
                            } else {
                                app.filter.clear();
                                app.filter_ed.get_mut().clear();
                                app.scroll = 0;
                            }
                        }
                        sys::KEY_DELETE if app.tab == 0 => app.do_action(),
                        sys::KEY_ENTER => {
                            if app.action_enabled() && (app.tab == 2 || app.confirm > 0) {
                                app.do_action();
                                app.refresh();
                            }
                        }
                        c if ctrl && (sys::KEY_1..sys::KEY_1 + 3).contains(&c) => {
                            app.tab = c - sys::KEY_1;
                            app.scroll = 0;
                        }
                        _ => {}
                    }
                }
                wsproto::RESIZE => {
                    let (_wid, rw, rh) = wsproto::parse_resize(&buf[..n]);
                    let (nw, nh) = wsproto::clamp_resize(rw, rh, sw, sh);
                    CUR_W.store(nw, Ordering::Relaxed);
                    CUR_H.store(nh, Ordering::Relaxed);
                    canvas.resize(nw, nh);
                    app.clamp_scroll();
                    let _ = present(&mut canvas, &app);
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
        if app.confirm > 0 && now_ms() >= app.confirm {
            app.confirm = 0;
            app.msg.clear();
            dirty = true;
        }
        if apptheme::poll() {
            if i18n::locale() != locale {
                // Status messages were composed in the old language.
                locale = i18n::locale();
                app.confirm = 0;
                app.msg.clear();
            }
            canvas.set_scale(apptheme::ui_scale());
            app.clamp_scroll();
            dirty = true;
        }
        if now_ms() - last_refresh >= 1000 {
            last_refresh = now_ms();
            app.refresh();
            dirty = true;
        }
        if dirty {
            if let Some((y0, y1)) = present(&mut canvas, &app) {
                sys::display_send_to(server, wsproto::commit(window_id, 0, y0 as u16, CUR_W.load(Ordering::Relaxed) as u16, (y1 - y0) as u16).as_slice());
            }
        }
        sys::sleep(5);
    }
}
