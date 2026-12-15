//! The Usage page — "what is using space": an incremental scan of a folder
//! (Home, the whole system, or a mounted volume), a squarified treemap of
//! the current folder and the biggest items with sizes and percentages.

use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::canvas::Canvas;
use mikro_gui::i18n::tr;
use mikro_gui::sys;
use mikro_gui::widget::Rect;

use crate::model::{self, permille, ROOT};
use crate::scan::Scanner;
use crate::sheet::Sheet;
use crate::ui::*;
use crate::{bytes, bytes_short, count, cpath, fill, now_ms, pct, App, Hit, FOOTER_H, HEADER_H};

const LIST_ROW_H: i32 = 30;
/// Treemap cells drawn at most (the rest are summed into one grey cell).
const MAP_MAX: usize = 48;

pub struct UsagePage {
    pub scanner: Option<Scanner>,
    pub cur: u32,
    pub sel: Option<u32>,
    pub scroll: usize,
    /// (label, path) of the scan targets.
    pub locs: Vec<(String, String)>,
    pub loc: usize,
    started_ms: i64,
}

impl UsagePage {
    pub fn new() -> UsagePage {
        UsagePage { scanner: None, cur: ROOT, sel: None, scroll: 0, locs: Vec::new(), loc: 0, started_ms: 0 }
    }
    pub fn scanning(&self) -> bool {
        self.scanner.as_ref().map_or(false, |s| !s.done)
    }
    pub fn step(&mut self) -> bool {
        match self.scanner.as_mut() {
            Some(s) if !s.done => s.step(96, now_ms() + 10),
            _ => false,
        }
    }
    pub fn ensure_started(&mut self, home: &str) {
        if self.locs.is_empty() {
            self.rebuild_locs(home);
        }
        if self.scanner.is_none() {
            self.start(0);
        }
    }
    fn rebuild_locs(&mut self, home: &str) {
        self.locs.clear();
        self.locs.push((String::from(tr("disk.loc.home")), String::from(home)));
        self.locs.push((String::from(tr("disk.loc.system")), String::from("/")));
        for e in sys::disk_list() {
            let mp = crate::cstr_field(&e.mounted_on);
            if mp.starts_with("/Volumes/") && e.flags & sys::DISK_F_SYSTEM == 0 {
                self.locs.push((String::from(model::base_name(mp)), String::from(mp)));
            }
        }
    }
    fn start(&mut self, loc: usize) {
        self.loc = loc.min(self.locs.len().saturating_sub(1));
        let path = self.locs.get(self.loc).map(|l| l.1.clone()).unwrap_or_else(|| String::from("/"));
        self.scanner = Some(Scanner::new(&path));
        self.cur = ROOT;
        self.sel = None;
        self.scroll = 0;
        self.started_ms = now_ms();
    }
}

/// Make sure the page has its targets and a scan (called when shown).
pub fn ensure_started(app: &mut App) {
    let home = app.home.clone();
    app.usage.ensure_started(&home);
}

/// Label of scan target `i` (the first two are translated live).
fn loc_label(app: &App, i: usize) -> String {
    match i {
        0 => String::from(tr("disk.loc.home")),
        1 => String::from(tr("disk.loc.system")),
        _ => app.usage.locs.get(i).map(|l| l.0.clone()).unwrap_or_default(),
    }
}

// ── Layout ──────────────────────────────────────────────────────────────────

fn body_top() -> i32 {
    HEADER_H + 96
}
fn body_bottom() -> i32 {
    h() - FOOTER_H - 12
}
fn map_rect() -> (i32, i32, i32, i32) {
    let mw = (w() - 32) * 55 / 100;
    (16, body_top(), mw, body_bottom() - body_top())
}
fn list_rect() -> (i32, i32, i32, i32) {
    let (mx_, _, mw, _) = map_rect();
    let x = mx_ + mw + 14;
    (x, body_top(), w() - 16 - x, body_bottom() - body_top())
}
fn list_rows_visible() -> usize {
    let (_, _, _, lh) = list_rect();
    ((lh - 30 - 52) / LIST_ROW_H).max(1) as usize
}

fn folder_color(i: usize) -> u32 {
    series(i)
}
fn file_color() -> u32 {
    mix(muted(), bg(), 60)
}

// ── Rendering ───────────────────────────────────────────────────────────────

pub fn render(c: &mut Canvas, app: &mut App) {
    let cw = w();
    let y0 = HEADER_H;
    // Targets.
    let mut x = 16;
    let n_locs = app.usage.locs.len();
    let rl = tr("disk.rescan");
    let rw = button_w(c, rl).max(84);
    for i in 0..n_locs {
        let label = loc_label(app, i);
        let bw = (c.measure_text_px(&label, 13) + 26).min(180);
        if x + bw > cw - 16 - rw - 12 {
            break;
        }
        let r = Rect::new(x, y0 + 12, bw as u32, 30);
        let on = app.usage.loc == i;
        if on {
            rrect(c, x, y0 + 12, bw, 30, 15, accent());
        } else {
            frame(c, x, y0 + 12, bw, 30, 15, if app.hovered(Hit::Loc(i)) { hover_bg() } else { card() }, border());
        }
        let l = fit(c, &label, 13, bw - 16);
        t_mid(c, x, bw, y0 + 19, &l, if on { 0xFFFFFF } else { ink() }, 13);
        app.region(r, Hit::Loc(i));
        x += bw + 8;
    }
    let r = Rect::new(cw - 16 - rw, y0 + 11, rw as u32, 32);
    button(c, r, rl, Btn::Normal, true, app.hovered(Hit::Rescan));
    app.region(r, Hit::Rescan);

    let Some(sc) = app.usage.scanner.as_ref() else { return };
    // Breadcrumbs.
    let mut chain: Vec<u32> = Vec::new();
    let mut i = app.usage.cur;
    while i != model::NONE && chain.len() < 64 {
        chain.push(i);
        if i == ROOT {
            break;
        }
        i = sc.tree.nodes[i as usize].parent;
    }
    chain.reverse();
    let mut cx = 16;
    let cy = y0 + 54;
    let root_label = loc_label(app, app.usage.loc);
    let crumbs: Vec<(u32, String)> =
        chain.iter().map(|&n| (n, if n == ROOT { root_label.clone() } else { sc.tree.nodes[n as usize].name.clone() })).collect();
    let status = status_line(app);
    let sw_ = c.measure_text_px(&status, 12).min(cw / 2);
    let crumb_max = cw - 32 - sw_ - 16;
    // Drop leading crumbs that do not fit.
    let mut first = 0;
    loop {
        let total: i32 = crumbs[first..].iter().map(|(_, s)| c.measure_text_px(s, 13).min(160) + 22).sum();
        if total <= crumb_max || first + 1 >= crumbs.len() {
            break;
        }
        first += 1;
    }
    if first > 0 {
        cx += t(c, cx, cy + 4, "… › ", muted(), 13);
    }
    for (k, (node, s)) in crumbs.iter().enumerate().skip(first) {
        let last = k + 1 == crumbs.len();
        let s = fit(c, s, 13, 160);
        let tw = c.measure_text_px(&s, 13);
        let r = Rect::new(cx - 4, cy, (tw + 8) as u32, 24);
        if !last && app.hovered(Hit::Crumb(*node)) {
            rrect(c, cx - 4, cy, tw + 8, 24, 6, hover_bg());
        }
        t(c, cx, cy + 4, &s, if last { ink() } else { accent() }, 13);
        if !last {
            app.region(r, Hit::Crumb(*node));
            cx += tw + 6;
            cx += t(c, cx, cy + 4, "›", faint(), 13) + 8;
        }
    }
    let st = fit(c, &status, 12, sw_);
    t_end(c, cw - 16, cy + 5, &st, muted(), 12);
    if app.usage.scanning() {
        busy_bar(c, 16, y0 + 84, cw - 32, 4, now_ms() - app.usage.started_ms);
    }
    render_map(c, app);
    render_list(c, app);
}

fn status_line(app: &App) -> String {
    let Some(sc) = app.usage.scanner.as_ref() else { return String::new() };
    let root = &sc.tree.nodes[ROOT as usize];
    let n = count(root.files as u64);
    let size = bytes(root.size);
    if !sc.done {
        return fill(tr("disk.scan.progress"), &[&n, &size]);
    }
    let mut s = fill(tr("disk.scan.done"), &[&n, &size]);
    if sc.partial {
        s = fill("{} · {}", &[&s, tr("disk.scan.partial")]);
    } else if sc.unreadable > 0 {
        s = fill("{} · {}", &[&s, &fill(tr("disk.scan.unreadable"), &[&count(sc.unreadable as u64)])]);
    }
    s
}

fn render_map(c: &mut Canvas, app: &mut App) {
    let (x, y, mw, mh) = map_rect();
    if mw < 40 || mh < 40 {
        return;
    }
    frame(c, x, y, mw, mh, 10, card(), border());
    let Some(sc) = app.usage.scanner.as_ref() else { return };
    let cur = app.usage.cur;
    let kids = sc.tree.sorted_children(cur);
    let total = sc.tree.nodes[cur as usize].size;
    if total == 0 {
        let msg = if app.usage.scanning() { tr("disk.scan.wait") } else { tr("disk.empty_folder") };
        t_mid(c, x, mw, y + mh / 2 - 8, msg, muted(), 13);
        return;
    }
    let shown: Vec<u32> = kids.iter().copied().filter(|&k| sc.tree.nodes[k as usize].size > 0).take(MAP_MAX).collect();
    let rest: u64 = total.saturating_sub(shown.iter().map(|&k| sc.tree.nodes[k as usize].size).sum());
    let mut sizes: Vec<u64> = shown.iter().map(|&k| sc.tree.nodes[k as usize].size).collect();
    if rest > 0 {
        sizes.push(rest);
    }
    let rects = model::squarify(&sizes, x + 4, y + 4, mw - 8, mh - 8);
    let mut cells: Vec<(Rect, Hit)> = Vec::new();
    let mut dir_i = 0usize;
    for (k, r) in rects.iter().enumerate() {
        let (rx, ry, rw, rh) = *r;
        if rw < 2 || rh < 2 {
            continue;
        }
        let (col, name, size, hit) = if k < shown.len() {
            let node = &sc.tree.nodes[shown[k] as usize];
            let col = if node.is_dir {
                dir_i += 1;
                folder_color(dir_i - 1)
            } else {
                file_color()
            };
            (col, node.name.clone(), node.size, Some(Hit::Cell(shown[k])))
        } else {
            (track(), String::from(tr("disk.other_items")), rest, None)
        };
        let selected = hit.map_or(false, |h| matches!(h, Hit::Cell(n) if Some(n) == app.usage.sel));
        let hover = hit.map_or(false, |h| app.hover == Some(h));
        let fillc = if hover { mix(col, 0xFFFFFF, 50) } else { col };
        rrect(c, rx + 1, ry + 1, rw - 2, rh - 2, 4, if selected { ink() } else { fillc });
        if selected {
            rrect(c, rx + 3, ry + 3, rw - 6, rh - 6, 3, fillc);
        }
        if rw > 54 && rh > 34 {
            let fg = if k < shown.len() && sc.tree.nodes[shown[k] as usize].is_dir { 0xFFFFFF } else { ink() };
            let nm = fit(c, &name, 12, rw - 12);
            t(c, rx + 6, ry + 5, &nm, fg, 12);
            let sz = fit(c, &bytes_short(size), 11, rw - 12);
            t(c, rx + 6, ry + 21, &sz, fg, 11);
        }
        if let Some(hh) = hit {
            cells.push((Rect::new(rx, ry, rw as u32, rh as u32), hh));
        }
    }
    for (r, hh) in cells {
        app.region(r, hh);
    }
}

fn icon_for(c: &mut Canvas, x: i32, y: i32, is_dir: bool) {
    if is_dir {
        rrect(c, x, y + 2, 8, 4, 2, AMBER);
        rrect(c, x, y + 4, 16, 11, 3, AMBER);
    } else {
        frame(c, x + 2, y, 12, 16, 3, bg(), faint());
    }
}

fn render_list(c: &mut Canvas, app: &mut App) {
    let (x, y, lw, lh) = list_rect();
    if lw < 120 {
        return;
    }
    frame(c, x, y, lw, lh, 10, bg(), border());
    let Some(sc) = app.usage.scanner.as_ref() else { return };
    let cur = app.usage.cur;
    let total = sc.tree.nodes[cur as usize].size;
    let kids = sc.tree.sorted_children(cur);
    // Header.
    t(c, x + 14, y + 9, tr("disk.col.name"), muted(), 11);
    t_end(c, x + lw - 66, y + 9, tr("disk.col.size"), muted(), 11);
    t_end(c, x + lw - 14, y + 9, "%", muted(), 11);
    rect(c, x + 1, y + 29, lw - 2, 1, border());
    let rows = list_rows_visible();
    let max_scroll = kids.len().saturating_sub(rows);
    if app.usage.scroll > max_scroll {
        app.usage.scroll = max_scroll;
    }
    let mut regs: Vec<(Rect, Hit)> = Vec::new();
    for (k, &node_i) in kids.iter().enumerate().skip(app.usage.scroll).take(rows) {
        let ry = y + 30 + (k - app.usage.scroll) as i32 * LIST_ROW_H;
        let node = &sc.tree.nodes[node_i as usize];
        let sel = app.usage.sel == Some(node_i);
        if sel {
            rect(c, x + 1, ry, lw - 2, LIST_ROW_H, sel_bg());
        } else if app.hover == Some(Hit::Row(node_i)) {
            rect(c, x + 1, ry, lw - 2, LIST_ROW_H, hover_bg());
        }
        icon_for(c, x + 12, ry + 7, node.is_dir);
        let pm = permille(node.size, total);
        let name = fit(c, &node.name, 13, lw - 34 - 150);
        t(c, x + 36, ry + 7, &name, ink(), 13);
        t_end(c, x + lw - 66, ry + 8, &bytes_short(node.size), muted(), 12);
        // A small share bar under the percentage.
        t_end(c, x + lw - 14, ry + 5, &pct(pm), muted(), 11);
        meter(c, x + lw - 52, ry + 21, 38, 3, pm, accent());
        regs.push((Rect::new(x + 1, ry, (lw - 2) as u32, LIST_ROW_H as u32), Hit::Row(node_i)));
    }
    if kids.is_empty() {
        let msg = if app.usage.scanning() { tr("disk.scan.wait") } else { tr("disk.empty_folder") };
        t_mid(c, x, lw, y + 60, msg, muted(), 13);
    }
    for (r, hh) in regs {
        app.region(r, hh);
    }
    // Actions.
    let by = y + lh - 44;
    rect(c, x + 1, by - 8, lw - 2, 1, border());
    let target = app.usage.sel;
    let l1 = tr("disk.show_in_files");
    let b1 = button_w(c, l1).min((lw - 36) / 2);
    let r1 = Rect::new(x + 12, by, b1 as u32, 32);
    button(c, r1, l1, Btn::Normal, true, app.hovered(Hit::ShowInFiles));
    app.region(r1, Hit::ShowInFiles);
    let l2 = tr("disk.move_to_trash");
    let b2 = button_w(c, l2).min((lw - 36) / 2);
    let r2 = Rect::new(x + lw - 12 - b2, by, b2 as u32, 32);
    let can = target.map_or(false, |n| trash_allowed(app, n).is_ok());
    button(c, r2, l2, Btn::Normal, can, app.hovered(Hit::Trash));
    app.region(r2, Hit::Trash);
}

// ── Actions ─────────────────────────────────────────────────────────────────

fn trash_dir(app: &App) -> String {
    model::join(&app.home, ".Trash")
}

pub fn trash_allowed(app: &App, node: u32) -> Result<String, &'static str> {
    let Some(sc) = app.usage.scanner.as_ref() else { return Err(tr("disk.why.no_selection")) };
    if node == ROOT || node as usize >= sc.tree.len() {
        return Err(tr("disk.why.no_selection"));
    }
    let path = sc.tree.path(node);
    if !model::is_under(&path, &app.home) || model::cleanup_protected(&path, &app.home) {
        return Err(tr("disk.why.trash_home_only"));
    }
    if model::is_under(&path, &trash_dir(app)) {
        return Err(tr("disk.why.in_trash"));
    }
    Ok(path)
}

fn exists(path: &str) -> bool {
    let mut st = sys::Stat::zeroed();
    sys::stat(&cpath(path), &mut st) == 0
}

/// Move `path` (tree node `node`) into ~/.Trash, recording where it came
/// from (the same layout the file manager's Restore reads).
pub fn move_to_trash(app: &mut App, node: u32, path: &str) {
    app.sheet = Sheet::None;
    let trash = trash_dir(app);
    let info = model::join(&trash, ".info");
    let _ = sys::mkdir(&cpath(&trash), 0o700);
    let _ = sys::mkdir(&cpath(&info), 0o700);
    let base = String::from(model::base_name(path));
    let mut name = base.clone();
    let mut k = 2;
    while exists(&model::join(&trash, &name)) && k < 1000 {
        name = alloc::format!("{} {}", base, k);
        k += 1;
    }
    let dest = model::join(&trash, &name);
    let r = sys::rename(&cpath(path), &cpath(&dest));
    if r < 0 {
        app.say(fill(tr("disk.trash_failed"), &[crate::err_text(r)]), true);
        return;
    }
    let _ = sys::write_file(&cpath(&model::join(&info, &name)), path.as_bytes());
    if let Some(sc) = app.usage.scanner.as_mut() {
        sc.tree.detach(node);
    }
    app.usage.sel = None;
    app.clean.stale = true;
    app.say(fill(tr("disk.trashed"), &[&base]), false);
}

fn show_in_files(app: &mut App) {
    let Some(sc) = app.usage.scanner.as_ref() else { return };
    let node = app.usage.sel.unwrap_or(app.usage.cur);
    let n = &sc.tree.nodes[node as usize];
    let path = sc.tree.path(node);
    let dir = if n.is_dir { path } else { model::parent(&path) };
    let argv = alloc::format!("/Applications/filemanager\0{}\0", dir);
    if sys::spawn_ex(argv.as_bytes(), None) < 0 {
        app.say(String::from(tr("disk.files_failed")), true);
    }
}

fn drill(app: &mut App, node: u32) {
    let Some(sc) = app.usage.scanner.as_ref() else { return };
    if (node as usize) < sc.tree.len() && sc.tree.nodes[node as usize].is_dir {
        app.usage.cur = node;
        app.usage.sel = None;
        app.usage.scroll = 0;
    }
}

fn go_up(app: &mut App) {
    let Some(sc) = app.usage.scanner.as_ref() else { return };
    if app.usage.cur != ROOT {
        let prev = app.usage.cur;
        app.usage.cur = sc.tree.nodes[prev as usize].parent;
        if app.usage.cur == model::NONE {
            app.usage.cur = ROOT;
        }
        app.usage.sel = Some(prev);
        app.usage.scroll = 0;
    }
}

fn ask_trash(app: &mut App) {
    let Some(node) = app.usage.sel else { return };
    match trash_allowed(app, node) {
        Ok(path) => {
            let size = app.usage.scanner.as_ref().map_or(0, |s| s.tree.nodes[node as usize].size);
            app.sheet = Sheet::Trash { node, path, size };
        }
        Err(why) => app.say(String::from(why), true),
    }
}

pub fn on_hit(app: &mut App, hit: Hit, double: bool) {
    match hit {
        Hit::Loc(i) => {
            if i < app.usage.locs.len() {
                app.usage.start(i);
            }
        }
        Hit::Rescan => {
            let home = app.home.clone();
            let loc = app.usage.loc;
            app.usage.rebuild_locs(&home);
            app.usage.start(loc);
        }
        Hit::Crumb(n) => drill(app, n),
        Hit::Cell(n) | Hit::Row(n) => {
            if double {
                drill(app, n);
            } else {
                app.usage.sel = Some(n);
            }
        }
        Hit::ShowInFiles => show_in_files(app),
        Hit::Trash => ask_trash(app),
        _ => {}
    }
}

pub fn on_key(app: &mut App, k: &sys::KeyEvent) {
    let Some(sc) = app.usage.scanner.as_ref() else { return };
    let kids = sc.tree.sorted_children(app.usage.cur);
    let pos = app.usage.sel.and_then(|s| kids.iter().position(|&x| x == s));
    match k.code {
        sys::KEY_UP | sys::KEY_DOWN => {
            if kids.is_empty() {
                return;
            }
            let i = match (pos, k.code) {
                (None, _) => 0,
                (Some(p), sys::KEY_UP) => p.saturating_sub(1),
                (Some(p), _) => (p + 1).min(kids.len() - 1),
            };
            app.usage.sel = Some(kids[i]);
            let rows = list_rows_visible();
            if i < app.usage.scroll {
                app.usage.scroll = i;
            } else if i >= app.usage.scroll + rows {
                app.usage.scroll = i + 1 - rows;
            }
        }
        sys::KEY_ENTER => {
            if let Some(s) = app.usage.sel {
                drill(app, s);
            }
        }
        sys::KEY_BACKSPACE => go_up(app),
        sys::KEY_DELETE => ask_trash(app),
        _ => {}
    }
}

pub fn on_scroll(app: &mut App, delta: i32) {
    let n = app.usage.scanner.as_ref().map_or(0, |s| s.tree.nodes[app.usage.cur as usize].children.len());
    let max = n.saturating_sub(list_rows_visible()) as i32;
    app.usage.scroll = (app.usage.scroll as i32 - delta * 3).clamp(0, max.max(0)) as usize;
}
