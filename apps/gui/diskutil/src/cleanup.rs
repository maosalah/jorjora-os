//! The Cleanup page: reclaimable space by category — the Trash, caches, the
//! user's own temporary files, rotated logs and large files — each scanned
//! incrementally, with checkboxes and a confirmed, incremental delete.
//! Only items the user owns (temp / logs) and never a protected path
//! (`model::cleanup_protected`) are offered; the kernel's permission checks
//! still apply to every unlink.

use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::canvas::Canvas;
use mikro_gui::i18n::tr;
use mikro_gui::sys;
use mikro_gui::widget::Rect;

use crate::model::{self, ROOT};
use crate::scan::Scanner;
use crate::sheet::Sheet;
use crate::ui::*;
use crate::{bytes, count, cpath, fill, now_ms, App, DelRun, Hit, FOOTER_H, HEADER_H};

const CAT_H: i32 = 64;
const BIG_ROW_H: i32 = 30;
const BAR_H: i32 = 56;
const BIG_MAX: usize = 40;
const THRESHOLDS_MB: [u64; 3] = [10, 50, 100];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Trash,
    Caches,
    Temp,
    Logs,
    Large,
}

pub struct Cat {
    pub kind: Kind,
    roots: Vec<String>,
    scans: Vec<Scanner>,
    pub done: bool,
    /// (scan index, node) of each deletable item.
    cands: Vec<(usize, u32)>,
    pub size: u64,
    pub checked: bool,
}

impl Cat {
    fn new(kind: Kind, roots: Vec<String>, checked: bool) -> Cat {
        Cat { kind, roots, scans: Vec::new(), done: false, cands: Vec::new(), size: 0, checked }
    }
}

pub struct CleanPage {
    pub cats: Vec<Cat>,
    pub started: bool,
    /// Something changed on disk (a clean, a trash): re-scan when shown.
    pub stale: bool,
    pub threshold: usize,
    pub big_checked: Vec<bool>,
    pub scroll: i32,
    started_ms: i64,
    home: String,
}

fn title_key(k: Kind) -> &'static str {
    match k {
        Kind::Trash => "disk.cat.trash",
        Kind::Caches => "disk.cat.caches",
        Kind::Temp => "disk.cat.temp",
        Kind::Logs => "disk.cat.logs",
        Kind::Large => "disk.cat.large",
    }
}
fn desc_key(k: Kind) -> &'static str {
    match k {
        Kind::Trash => "disk.cat.trash_desc",
        Kind::Caches => "disk.cat.caches_desc",
        Kind::Temp => "disk.cat.temp_desc",
        Kind::Logs => "disk.cat.logs_desc",
        Kind::Large => "disk.cat.large_desc",
    }
}

impl CleanPage {
    pub fn new(home: &str) -> CleanPage {
        CleanPage { cats: Vec::new(), started: false, stale: false, threshold: 1, big_checked: Vec::new(), scroll: 0, started_ms: 0, home: String::from(home) }
    }

    fn restart(&mut self) {
        let h = self.home.clone();
        let j = |s: &str| model::join(&h, s);
        let checked = |k: Kind| self.cats.iter().find(|c| c.kind == k).map(|c| c.checked);
        self.cats = alloc::vec![
            Cat::new(Kind::Trash, alloc::vec![j(".Trash")], checked(Kind::Trash).unwrap_or(true)),
            Cat::new(Kind::Caches, alloc::vec![j(".cache"), j("Library/Caches")], checked(Kind::Caches).unwrap_or(true)),
            Cat::new(Kind::Temp, alloc::vec![String::from("/tmp")], checked(Kind::Temp).unwrap_or(true)),
            Cat::new(Kind::Logs, alloc::vec![String::from("/var/log")], checked(Kind::Logs).unwrap_or(true)),
            Cat::new(Kind::Large, alloc::vec![h.clone()], false),
        ];
        self.big_checked.clear();
        self.started = true;
        self.stale = false;
        self.started_ms = now_ms();
    }

    pub fn scanning(&self) -> bool {
        self.started && self.cats.iter().any(|c| !c.done)
    }

    /// One frame of scanning. True if anything changed.
    pub fn step(&mut self, uid: u32, home: &str) -> bool {
        if !self.started || (self.stale && !self.scanning()) {
            self.restart();
            return true;
        }
        let deadline = now_ms() + 10;
        let Some(cat) = self.cats.iter_mut().find(|c| !c.done) else { return false };
        if cat.scans.len() < cat.roots.len() && cat.scans.last().map_or(true, |s| s.done) {
            let root = cat.roots[cat.scans.len()].clone();
            cat.scans.push(Scanner::new(&root));
        }
        if let Some(s) = cat.scans.last_mut() {
            if !s.done {
                s.step(96, deadline);
            }
        }
        if cat.scans.len() == cat.roots.len() && cat.scans.iter().all(|s| s.done) {
            collect(cat, uid, home, THRESHOLDS_MB[self.threshold] * 1024 * 1024);
            cat.done = true;
            if cat.kind == Kind::Large {
                self.big_checked = alloc::vec![false; cat.cands.len()];
            }
        }
        true
    }

    fn large_cat(&self) -> Option<&Cat> {
        self.cats.iter().find(|c| c.kind == Kind::Large)
    }

    /// (items, bytes) currently selected for deletion.
    pub fn selection(&self) -> (usize, u64) {
        let mut n = 0;
        let mut b = 0;
        for c in self.cats.iter().filter(|c| c.done) {
            if c.kind == Kind::Large {
                for (i, &(si, node)) in c.cands.iter().enumerate() {
                    if self.big_checked.get(i).copied().unwrap_or(false) {
                        n += 1;
                        b += c.scans[si].tree.nodes[node as usize].size;
                    }
                }
            } else if c.checked {
                n += c.cands.len();
                b += c.size;
            }
        }
        (n, b)
    }
}

/// Fill a finished category's deletable items.
fn collect(cat: &mut Cat, uid: u32, home: &str, threshold: u64) {
    cat.cands.clear();
    for (si, s) in cat.scans.iter().enumerate() {
        let t = &s.tree;
        match cat.kind {
            Kind::Trash | Kind::Caches => {
                for &c in t.nodes[ROOT as usize].children.iter() {
                    cat.cands.push((si, c));
                }
            }
            Kind::Temp => {
                for &c in t.nodes[ROOT as usize].children.iter() {
                    let n = &t.nodes[c as usize];
                    if n.uid == uid && !n.name.starts_with('.') {
                        cat.cands.push((si, c));
                    }
                }
            }
            Kind::Logs => {
                for i in 1..t.len() as u32 {
                    let n = &t.nodes[i as usize];
                    if !n.is_dir && n.parent != model::NONE && n.uid == uid && model::is_rotated_log(&n.name) {
                        cat.cands.push((si, i));
                    }
                }
            }
            Kind::Large => {
                let trash = model::join(home, ".Trash");
                for f in t.largest_files(ROOT, BIG_MAX * 2, threshold) {
                    let p = t.path(f);
                    if !model::is_under(&p, &trash) && !model::cleanup_protected(&p, home) {
                        cat.cands.push((si, f));
                    }
                    if cat.cands.len() >= BIG_MAX {
                        break;
                    }
                }
            }
        }
    }
    // Never offer a protected path, whatever the scan found.
    cat.cands.retain(|&(si, n)| !model::cleanup_protected(&cat.scans[si].tree.path(n), home));
    cat.size = cat.cands.iter().map(|&(si, n)| cat.scans[si].tree.nodes[n as usize].size).sum();
}

// ── Layout / rendering ──────────────────────────────────────────────────────

fn content_top() -> i32 {
    HEADER_H + 64
}
fn content_bottom() -> i32 {
    h() - FOOTER_H - BAR_H
}

fn display_path(p: &str, home: &str) -> String {
    match p.strip_prefix(home) {
        Some(rest) if rest.starts_with('/') => String::from("~") + rest,
        _ => String::from(p),
    }
}

pub fn render(c: &mut Canvas, app: &mut App) {
    let cw = w();
    let y0 = HEADER_H;
    t(c, 20, y0 + 14, tr("disk.clean.title"), ink(), 16);
    let sub = fit(c, tr("disk.clean.subtitle"), 12, cw - 200);
    t(c, 20, y0 + 38, &sub, muted(), 12);
    if app.clean.scanning() {
        busy_bar(c, 16, content_top() - 6, cw - 32, 3, now_ms() - app.clean.started_ms);
    }

    let old = clip(c, 0, content_top(), cw, content_bottom() - content_top());
    let mut y = content_top() + 4 - app.clean.scroll;
    let ncats = app.clean.cats.len();
    let mut regs: Vec<(Rect, Hit)> = Vec::new();
    for ci in 0..ncats {
        let (kind, done, checked, size, ncands) = {
            let cat = &app.clean.cats[ci];
            (cat.kind, cat.done, cat.checked, cat.size, cat.cands.len())
        };
        let x = 16;
        let cwid = cw - 32;
        frame(c, x, y, cwid, CAT_H - 8, 10, card(), border());
        let cy = y + (CAT_H - 8) / 2;
        let selectable = done && ncands > 0 && kind != Kind::Large;
        if kind != Kind::Large {
            checkbox(c, x + 14, cy - 8, checked && selectable, selectable);
        }
        let tx = if kind == Kind::Large { x + 16 } else { x + 42 };
        t(c, tx, y + 10, tr(title_key(kind)), ink(), 14);
        let desc = if kind == Kind::Large {
            fill(tr(desc_key(kind)), &[&bytes(THRESHOLDS_MB[app.clean.threshold] * 1024 * 1024)])
        } else {
            String::from(tr(desc_key(kind)))
        };
        let desc = fit(c, &desc, 12, cwid - (tx - x) - 260);
        t(c, tx, y + 31, &desc, muted(), 12);
        let right = if !done {
            String::from(tr("disk.scan.short"))
        } else if ncands == 0 {
            String::from(tr("disk.clean.nothing"))
        } else if kind == Kind::Large {
            fill(tr("disk.clean.n_files"), &[&count(ncands as u64)])
        } else {
            fill("{} · {}", &[&bytes(size), &fill(tr("disk.clean.n_items"), &[&count(ncands as u64)])])
        };
        t_end(c, x + cwid - 16, cy - 8, &right, if done && ncands > 0 { ink() } else { muted() }, 13);
        if kind == Kind::Large {
            // Threshold chips left of the summary.
            let mut chip_x = x + cwid - 16 - c.measure_text_px(&right, 13) - 16;
            for (ti, mb) in THRESHOLDS_MB.iter().enumerate().rev() {
                let l = bytes(*mb * 1024 * 1024);
                let bw = c.measure_text_px(&l, 12) + 18;
                chip_x -= bw;
                let on = app.clean.threshold == ti;
                if on {
                    rrect(c, chip_x, cy - 13, bw, 26, 13, accent());
                } else {
                    frame(c, chip_x, cy - 13, bw, 26, 13, if app.hovered(Hit::Threshold(ti as u8)) { hover_bg() } else { bg() }, border());
                }
                t_mid(c, chip_x, bw, cy - 6, &l, if on { 0xFFFFFF } else { ink() }, 12);
                regs.push((Rect::new(chip_x, cy - 13, bw as u32, 26), Hit::Threshold(ti as u8)));
                chip_x -= 6;
            }
        } else if selectable {
            regs.push((Rect::new(x, y, cwid as u32, (CAT_H - 8) as u32), Hit::Cat(ci)));
        }
        y += CAT_H;
        if kind == Kind::Large && done {
            let home = app.home.clone();
            for bi in 0..ncands {
                let (path, size) = {
                    let cat = &app.clean.cats[ci];
                    let (si, node) = cat.cands[bi];
                    (cat.scans[si].tree.path(node), cat.scans[si].tree.nodes[node as usize].size)
                };
                let on = app.clean.big_checked.get(bi).copied().unwrap_or(false);
                if app.hovered(Hit::Big(bi)) {
                    rrect(c, x + 8, y, cwid - 16, BIG_ROW_H, 6, hover_bg());
                }
                checkbox(c, x + 22, y + 7, on, true);
                let p = fit(c, &display_path(&path, &home), 13, cwid - 200);
                t(c, x + 50, y + 7, &p, ink(), 13);
                t_end(c, x + cwid - 16, y + 7, &bytes(size), muted(), 13);
                regs.push((Rect::new(x + 8, y, (cwid - 16) as u32, BIG_ROW_H as u32), Hit::Big(bi)));
                y += BIG_ROW_H;
            }
            y += 6;
        }
    }
    c.restore_clip(old);
    let (top, bot) = (content_top(), content_bottom());
    for (r, hh) in regs {
        // Only the visible part of a region is clickable.
        let y1 = (r.y + r.h as i32).min(bot);
        let ry = r.y.max(top);
        if y1 > ry {
            app.region(Rect::new(r.x, ry, r.w, (y1 - ry) as u32), hh);
        }
    }

    // Bottom bar: selection summary, Rescan, Clean….
    let by = content_bottom();
    rect(c, 0, by, cw, 1, border());
    let (n, b) = app.clean.selection();
    let summary = if n == 0 { String::from(tr("disk.clean.none_selected")) } else { fill(tr("disk.clean.selected"), &[&count(n as u64), &bytes(b)]) };
    let summary = fit(c, &summary, 13, cw - 360);
    t(c, 20, by + 19, &summary, ink(), 13);
    let l = tr("disk.clean.clean");
    let bw = button_w(c, l).max(110);
    let r = Rect::new(cw - 16 - bw, by + 11, bw as u32, 34);
    let can = n > 0 && !app.clean.scanning() && app.del.is_none();
    button(c, r, l, Btn::Danger, can, app.hovered(Hit::Clean));
    app.region(r, Hit::Clean);
    let l2 = tr("disk.rescan");
    let bw2 = button_w(c, l2).max(84);
    let r2 = Rect::new(r.x - 10 - bw2, by + 11, bw2 as u32, 34);
    button(c, r2, l2, Btn::Normal, !app.clean.scanning(), app.hovered(Hit::CleanRescan));
    app.region(r2, Hit::CleanRescan);
}

fn content_height(app: &App) -> i32 {
    let big = app.clean.large_cat().map_or(0, |c| if c.done { c.cands.len() as i32 * BIG_ROW_H + 6 } else { 0 });
    app.clean.cats.len() as i32 * CAT_H + big + 8
}

// ── Input ───────────────────────────────────────────────────────────────────

pub fn on_hit(app: &mut App, hit: Hit) {
    match hit {
        Hit::Cat(i) => {
            if let Some(c) = app.clean.cats.get_mut(i) {
                c.checked = !c.checked;
            }
        }
        Hit::Big(i) => {
            if let Some(b) = app.clean.big_checked.get_mut(i) {
                *b = !*b;
            }
        }
        Hit::Threshold(t) => {
            if app.clean.threshold != t as usize {
                app.clean.threshold = t as usize;
                let home = app.home.clone();
                let thr = THRESHOLDS_MB[app.clean.threshold] * 1024 * 1024;
                let uid = app.uid;
                if let Some(c) = app.clean.cats.iter_mut().find(|c| c.kind == Kind::Large && c.done) {
                    collect(c, uid, &home, thr);
                    app.clean.big_checked = alloc::vec![false; c.cands.len()];
                }
            }
        }
        Hit::CleanRescan => {
            if !app.clean.scanning() {
                app.clean.restart();
            }
        }
        Hit::Clean => {
            let (n, b) = app.clean.selection();
            if n > 0 && !app.clean.scanning() && app.del.is_none() {
                app.sheet = Sheet::Clean { items: n, bytes: b };
            }
        }
        _ => {}
    }
}

pub fn on_key(app: &mut App, k: &sys::KeyEvent) {
    if k.code == sys::KEY_A + (b'R' - b'A') && k.mods & sys::KMOD_CTRL != 0 && !app.clean.scanning() {
        app.clean.restart();
    }
}

pub fn on_scroll(app: &mut App, delta: i32) {
    let view = content_bottom() - content_top();
    let max = (content_height(app) - view).max(0);
    app.clean.scroll = (app.clean.scroll - delta * 40).clamp(0, max);
}

/// Build the delete list from the selection and start deleting.
pub fn start_delete(app: &mut App) {
    let home = app.home.clone();
    let mut ops: Vec<(String, bool, u64)> = Vec::new();
    for c in app.clean.cats.iter().filter(|c| c.done) {
        for (i, &(si, node)) in c.cands.iter().enumerate() {
            let take = if c.kind == Kind::Large { app.clean.big_checked.get(i).copied().unwrap_or(false) } else { c.checked };
            if !take {
                continue;
            }
            let t = &c.scans[si].tree;
            for n in t.post_order(node) {
                let p = t.path(n);
                if model::cleanup_protected(&p, &home) {
                    continue;
                }
                let nd = &t.nodes[n as usize];
                ops.push((p, nd.is_dir, if nd.is_dir { 0 } else { nd.size }));
            }
        }
    }
    if ops.is_empty() {
        app.sheet = Sheet::None;
        return;
    }
    app.del = Some(DelRun { ops, i: 0, failed: 0, removed: 0, freed: 0 });
    app.sheet = Sheet::Progress;
}

/// One frame of deleting. True if the screen changed.
pub fn drive_delete(app: &mut App) -> bool {
    let deadline = now_ms() + 12;
    let Some(d) = app.del.as_mut() else { return false };
    while d.i < d.ops.len() && now_ms() < deadline {
        let (p, is_dir, size) = &d.ops[d.i];
        let r = if *is_dir { sys::rmdir(&cpath(p)) } else { sys::unlink(&cpath(p)) };
        if r < 0 {
            d.failed += 1;
        } else {
            d.removed += 1;
            d.freed += *size;
        }
        d.i += 1;
    }
    if d.i >= d.ops.len() {
        let (removed, failed, freed) = (d.removed, d.failed, d.freed);
        app.del = None;
        app.sheet = Sheet::None;
        app.clean.stale = true;
        if failed == 0 {
            app.say(fill(tr("disk.clean.done"), &[&bytes(freed), &count(removed as u64)]), false);
        } else {
            app.say(fill(tr("disk.clean.done_errors"), &[&bytes(freed), &count(failed as u64)]), true);
        }
        crate::disks::refresh(app);
    }
    true
}
