//! Modal sheets: Erase / Format, Partition, Info, the Move-to-Trash and
//! Clean confirmations, and the progress sheet shown while a format job or
//! a delete runs. Destructive sheets need the device name typed before the
//! confirm button enables.

use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::canvas::Canvas;
use mikro_gui::i18n::tr;
use mikro_gui::sys;
use mikro_gui::widget::line_edit::LineEdit;
use mikro_gui::widget::{EditColors, Rect};

use mikro_gui::sys::{DiskEntry, DISK_FS_FAT16, DISK_FS_FAT32, DISK_F_HAS_PARTS, DISK_KIND_DISK};

use crate::disks;
use crate::model::{self, permille};
use crate::ui::*;
use crate::{bytes, count, fill, now_ms, pct, App, Hit};

pub struct EraseSheet {
    pub dev: String,
    pub display: String,
    pub whole: bool,
    pub has_parts: bool,
    pub size: u64,
    pub name: LineEdit,
    /// 0 = by size, DISK_FS_FAT32, DISK_FS_FAT16.
    pub fs: u32,
    /// Whole disk: GPT with one partition (true) or one unpartitioned volume.
    pub gpt: bool,
    pub confirm: LineEdit,
    pub focus: u8,
}

impl EraseSheet {
    pub fn new(e: &DiskEntry) -> EraseSheet {
        let lbl = disks::label(e);
        let name = model::clean_label(lbl).unwrap_or_else(|| String::from("UNTITLED"));
        let dev = String::from(disks::name(e));
        EraseSheet {
            confirm: confirm_field(&dev),
            dev,
            display: disks::display_name(e),
            whole: e.kind == DISK_KIND_DISK,
            has_parts: e.flags & DISK_F_HAS_PARTS != 0,
            size: e.sectors.saturating_mul(e.sector_size as u64),
            name: label_field(&name),
            fs: 0,
            gpt: true,
            focus: 0,
        }
    }
    fn valid(&self) -> bool {
        model::clean_label(self.name.value()).is_some() && self.confirm.value().trim() == self.dev
    }
}

/// The volume-label field: label characters only (uppercased), ≤ 11.
fn label_field(text: &str) -> LineEdit {
    let mut e = LineEdit::with_text(text).max_bytes(11).filter(|c| if model::label_char_ok(c) { Some(c.to_ascii_uppercase()) } else { None }).placeholder("UNTITLED");
    e.select_all();
    e
}

/// The type-the-device-name confirmation field.
fn confirm_field(dev: &str) -> LineEdit {
    LineEdit::new().max_bytes(32).filter(|c| if c.is_ascii_graphic() { Some(c) } else { None }).placeholder(dev)
}

pub struct PartSheet {
    pub dev: String,
    pub display: String,
    pub size: u64,
    pub count: u8,
    pub format: bool,
    pub name: LineEdit,
    pub fs: u32,
    pub confirm: LineEdit,
    pub focus: u8,
}

impl PartSheet {
    pub fn new(e: &DiskEntry) -> PartSheet {
        let dev = String::from(disks::name(e));
        PartSheet {
            confirm: confirm_field(&dev),
            dev,
            display: disks::display_name(e),
            size: e.sectors.saturating_mul(e.sector_size as u64),
            count: 1,
            format: true,
            name: label_field("UNTITLED"),
            fs: 0,
            focus: 0,
        }
    }
    fn valid(&self) -> bool {
        (!self.format || model::clean_label(self.name.value()).is_some()) && self.confirm.value().trim() == self.dev
    }
}

pub enum Sheet {
    None,
    Erase(EraseSheet),
    Partition(PartSheet),
    Info,
    /// Move one item of the usage tree to the Trash.
    Trash { node: u32, path: String, size: u64 },
    /// Delete the selected Cleanup items.
    Clean { items: usize, bytes: u64 },
    /// A format job or a delete is running (not dismissable).
    Progress,
}

const SHEET_W: i32 = 470;

fn sheet_rect(ht: i32) -> (i32, i32) {
    ((w() - SHEET_W) / 2, ((h() - ht) / 2).max(12))
}

/// A text field (logical rect `r`): the editor draws its text clipped and
/// scrolled, with the caret / selection while focused.
fn field_box(c: &mut Canvas, app: &mut App, r: Rect, ed: &mut LineEdit, focused: bool, hit: Hit) {
    frame(c, r.x, r.y, r.w as i32, r.h as i32, 8, bg(), if focused { accent() } else { border() });
    let inner = Rect::new(mx(r.x + 8, r.w as i32 - 16), r.y + 4, (r.w as i32 - 16).max(1) as u32, r.h - 8);
    ed.draw(c, inner, 13, &EditColors::new(ink(), faint(), accent()), focused);
    app.region(r, hit);
}

/// A row of option chips; returns the next y.
fn chips(c: &mut Canvas, app: &mut App, x: i32, y: i32, group: u8, labels: &[&str], active: usize, enabled: bool) -> i32 {
    let mut cx = x;
    for (i, l) in labels.iter().enumerate() {
        let bw = c.measure_text_px(l, 13) + 26;
        let r = Rect::new(cx, y, bw as u32, 30);
        let on = i == active;
        let hover = app.hovered(Hit::Opt(group, i as u8));
        if on {
            rrect(c, cx, y, bw, 30, 8, if enabled { accent() } else { faint() });
        } else {
            frame(c, cx, y, bw, 30, 8, if hover { hover_bg() } else { card() }, border());
        }
        t_mid(c, cx, bw, y + 7, l, if on { 0xFFFFFF } else if enabled { ink() } else { faint() }, 13);
        if enabled {
            app.region(r, Hit::Opt(group, i as u8));
        }
        cx += bw + 6;
    }
    y + 40
}

fn fs_index(fs: u32) -> usize {
    match fs {
        DISK_FS_FAT32 => 1,
        DISK_FS_FAT16 => 2,
        _ => 0,
    }
}

/// Wrap `text` into lines no wider than `maxw`.
fn wrap(c: &mut Canvas, text: &str, px: u32, maxw: i32) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        let cand = if line.is_empty() { String::from(word) } else { line.clone() + " " + word };
        if c.measure_text_px(&cand, px) > maxw && !line.is_empty() {
            out.push(core::mem::take(&mut line));
            line = String::from(word);
        } else {
            line = cand;
        }
    }
    if !line.is_empty() {
        out.push(line);
    }
    out
}

fn paragraph(c: &mut Canvas, x: i32, y: i32, text: &str, col: u32, maxw: i32) -> i32 {
    let mut yy = y;
    for l in wrap(c, text, 13, maxw) {
        t(c, x, yy, &l, col, 13);
        yy += 19;
    }
    yy
}

fn buttons(c: &mut Canvas, app: &mut App, x: i32, y: i32, ok_label: Option<&str>, ok_kind: Btn, ok_enabled: bool, cancel: bool) {
    let mut right = x + SHEET_W - 20;
    if let Some(l) = ok_label {
        let bw = button_w(c, l).max(96);
        let r = Rect::new(right - bw, y, bw as u32, 34);
        button(c, r, l, ok_kind, ok_enabled, app.hovered(Hit::Ok));
        app.region(r, Hit::Ok);
        right -= bw + 10;
    }
    if cancel {
        let l = tr("disk.cancel");
        let bw = button_w(c, l).max(96);
        let r = Rect::new(right - bw, y, bw as u32, 34);
        button(c, r, l, Btn::Normal, true, app.hovered(Hit::Cancel));
        app.region(r, Hit::Cancel);
    }
}

pub fn render(c: &mut Canvas, app: &mut App) {
    if matches!(app.sheet, Sheet::None) {
        return;
    }
    // Block the page underneath.
    app.regions.clear();
    app.region(Rect::new(0, 0, w() as u32, h() as u32), Hit::Backdrop);
    let (cw, ch) = (w(), h());
    c.fill_rect_alpha(0, 0, cw as u32, ch as u32, 0x66000000);
    let mut sheet = core::mem::replace(&mut app.sheet, Sheet::None);
    match &mut sheet {
        Sheet::Erase(s) => render_erase(c, app, s),
        Sheet::Partition(s) => render_partition(c, app, s),
        Sheet::Info => render_info(c, app),
        Sheet::Trash { path, size, .. } => {
            let (x, y) = sheet_rect(196);
            frame(c, x, y, SHEET_W, 196, 14, bg(), border());
            t(c, x + 20, y + 18, tr("disk.trash.title"), ink(), 16);
            let body = fill(tr("disk.trash.body"), &[model::base_name(path), &bytes(*size)]);
            paragraph(c, x + 20, y + 52, &body, muted(), SHEET_W - 40);
            buttons(c, app, x, y + 196 - 54, Some(tr("disk.trash.ok")), Btn::Primary, true, true);
        }
        Sheet::Clean { items, bytes: b } => {
            let (x, y) = sheet_rect(206);
            frame(c, x, y, SHEET_W, 206, 14, bg(), border());
            t(c, x + 20, y + 18, tr("disk.clean.confirm_title"), ink(), 16);
            let body = fill(tr("disk.clean.confirm_body"), &[&count(*items as u64), &bytes(*b)]);
            let yy = paragraph(c, x + 20, y + 52, &body, muted(), SHEET_W - 40);
            paragraph(c, x + 20, yy + 4, tr("disk.cannot_undo"), RED, SHEET_W - 40);
            buttons(c, app, x, y + 206 - 54, Some(tr("disk.clean.delete")), Btn::Danger, true, true);
        }
        Sheet::Progress => render_progress(c, app),
        Sheet::None => {}
    }
    app.sheet = sheet;
}

fn render_erase(c: &mut Canvas, app: &mut App, s: &mut EraseSheet) {
    let ht = if s.whole { 470 } else { 410 };
    let (x, y) = sheet_rect(ht);
    frame(c, x, y, SHEET_W, ht, 14, bg(), border());
    let title = fill(if s.whole { tr("disk.erase.title_disk") } else { tr("disk.erase.title_part") }, &[&s.display]);
    let title = fit(c, &title, 16, SHEET_W - 40);
    t(c, x + 20, y + 18, &title, ink(), 16);
    let body = fill(tr("disk.erase.body"), &[&s.display, &bytes(s.size)]);
    let mut yy = paragraph(c, x + 20, y + 50, &body, muted(), SHEET_W - 40) + 8;
    t(c, x + 20, yy, tr("disk.erase.name"), ink(), 12);
    let f0 = s.focus == 0;
    field_box(c, app, Rect::new(x + 20, yy + 18, (SHEET_W - 40) as u32, 34), &mut s.name, f0, Hit::Field(0));
    yy += 62;
    t(c, x + 20, yy, tr("disk.erase.format"), ink(), 12);
    yy = chips(c, app, x + 20, yy + 18, 0, &[tr("disk.fmt.auto"), "FAT32", "FAT16"], fs_index(s.fs), true);
    if s.whole {
        t(c, x + 20, yy, tr("disk.erase.scheme"), ink(), 12);
        yy = chips(c, app, x + 20, yy + 18, 1, &[tr("disk.scheme.gpt"), tr("disk.scheme.whole")], if s.gpt { 0 } else { 1 }, true);
    }
    let prompt = fill(tr("disk.confirm_type"), &[&s.dev]);
    t(c, x + 20, yy, &prompt, RED, 12);
    let f1 = s.focus == 1;
    field_box(c, app, Rect::new(x + 20, yy + 18, (SHEET_W - 40) as u32, 34), &mut s.confirm, f1, Hit::Field(1));
    let ok = if s.whole { tr("disk.act.erase") } else { tr("disk.act.format") };
    buttons(c, app, x, y + ht - 54, Some(ok), Btn::Danger, s.valid(), true);
}

fn render_partition(c: &mut Canvas, app: &mut App, s: &mut PartSheet) {
    let ht = 470;
    let (x, y) = sheet_rect(ht);
    frame(c, x, y, SHEET_W, ht, 14, bg(), border());
    let title = fit(c, &fill(tr("disk.part.title"), &[&s.display]), 16, SHEET_W - 40);
    t(c, x + 20, y + 18, &title, ink(), 16);
    let body = fill(tr("disk.part.body"), &[&s.display, &bytes(s.size)]);
    let mut yy = paragraph(c, x + 20, y + 50, &body, muted(), SHEET_W - 40) + 8;
    t(c, x + 20, yy, tr("disk.part.count"), ink(), 12);
    let each = s.size / s.count.max(1) as u64;
    t_end(c, x + SHEET_W - 20, yy, &fill(tr("disk.part.each"), &[&bytes(each)]), muted(), 12);
    yy = chips(c, app, x + 20, yy + 18, 2, &["1", "2", "3", "4"], s.count as usize - 1, true);
    let cb = Rect::new(x + 20, yy, (SHEET_W - 40) as u32, 22);
    checkbox(c, x + 20, yy + 2, s.format, true);
    t(c, x + 46, yy + 2, tr("disk.part.format"), ink(), 13);
    app.region(cb, Hit::Check(0));
    yy += 32;
    t(c, x + 20, yy, tr("disk.erase.name"), if s.format { ink() } else { faint() }, 12);
    let nr = Rect::new(x + 20, yy + 18, (SHEET_W - 40) as u32 / 2 - 6, 34);
    let f0 = s.format && s.focus == 0;
    // Disabled (no format): not clickable, no I-beam.
    field_box(c, app, nr, &mut s.name, f0, if s.format { Hit::Field(0) } else { Hit::Backdrop });
    let cx = x + 20 + (SHEET_W - 40) / 2 + 6;
    t(c, cx, yy, tr("disk.erase.format"), if s.format { ink() } else { faint() }, 12);
    // Compact fs chips next to the name.
    let mut fx = cx;
    for (i, l) in [tr("disk.fmt.auto"), "FAT32", "FAT16"].iter().enumerate() {
        let bw = c.measure_text_px(l, 12) + 16;
        let on = fs_index(s.fs) == i;
        let r = Rect::new(fx, yy + 20, bw as u32, 30);
        if on {
            rrect(c, fx, yy + 20, bw, 30, 8, if s.format { accent() } else { faint() });
        } else {
            frame(c, fx, yy + 20, bw, 30, 8, card(), border());
        }
        t_mid(c, fx, bw, yy + 27, l, if on { 0xFFFFFF } else { ink() }, 12);
        if s.format {
            app.region(r, Hit::Opt(0, i as u8));
        }
        fx += bw + 4;
    }
    yy += 62;
    let prompt = fill(tr("disk.confirm_type"), &[&s.dev]);
    t(c, x + 20, yy, &prompt, RED, 12);
    let f1 = s.focus == 1;
    field_box(c, app, Rect::new(x + 20, yy + 18, (SHEET_W - 40) as u32, 34), &mut s.confirm, f1, Hit::Field(1));
    buttons(c, app, x, y + ht - 54, Some(tr("disk.act.partition")), Btn::Danger, s.valid(), true);
}

fn render_info(c: &mut Canvas, app: &mut App) {
    let rows = disks::info_rows(app);
    let ht = (96 + rows.len() as i32 * 26 + 50).min(h() - 24);
    let (x, y) = sheet_rect(ht);
    frame(c, x, y, SHEET_W, ht, 14, bg(), border());
    let title = app.disks.selected().map(disks::display_name).unwrap_or_default();
    let title = fit(c, &title, 16, SHEET_W - 40);
    t(c, x + 20, y + 18, &title, ink(), 16);
    let mut yy = y + 54;
    for (k, v) in rows.iter() {
        if yy + 26 > y + ht - 60 {
            break;
        }
        let kk = fit(c, k, 12, 150);
        t(c, x + 20, yy, &kk, muted(), 12);
        let vv = fit(c, v, 12, SHEET_W - 200);
        t(c, x + 180, yy, &vv, ink(), 12);
        yy += 26;
    }
    buttons(c, app, x, y + ht - 54, Some(tr("disk.close")), Btn::Primary, true, false);
}

fn render_progress(c: &mut Canvas, app: &mut App) {
    let ht = 150;
    let (x, y) = sheet_rect(ht);
    frame(c, x, y, SHEET_W, ht, 14, bg(), border());
    let (title, done, total, detail) = if let Some(j) = app.job.as_ref() {
        (j.title.clone(), j.done, j.total, String::from(tr("disk.progress.keep_open")))
    } else if let Some(d) = app.del.as_ref() {
        (String::from(tr("disk.clean.deleting")), d.i as u64, d.ops.len().max(1) as u64, fill(tr("disk.clean.items_done"), &[&count(d.i as u64), &count(d.ops.len() as u64)]))
    } else {
        (String::new(), 0, 1, String::new())
    };
    let title = fit(c, &title, 16, SHEET_W - 40);
    t(c, x + 20, y + 20, &title, ink(), 16);
    let pm = permille(done, total);
    meter(c, x + 20, y + 62, SHEET_W - 40, 12, pm, accent());
    t_end(c, x + SHEET_W - 20, y + 84, &pct(pm), muted(), 12);
    let d = fit(c, &detail, 12, SHEET_W - 120);
    t(c, x + 20, y + 84, &d, muted(), 12);
}

// ── Input ───────────────────────────────────────────────────────────────────

pub fn on_hit(app: &mut App, hit: Hit) {
    let sheet = core::mem::replace(&mut app.sheet, Sheet::None);
    app.sheet = match sheet {
        Sheet::Progress => Sheet::Progress,
        Sheet::Info => match hit {
            Hit::Ok | Hit::Cancel => Sheet::None,
            _ => Sheet::Info,
        },
        Sheet::Erase(mut s) => match hit {
            Hit::Cancel => Sheet::None,
            Hit::Field(f) => {
                s.focus = f;
                field_press(app, if f == 0 { &mut s.name } else { &mut s.confirm });
                Sheet::Erase(s)
            }
            Hit::Opt(0, i) => {
                s.fs = [0, DISK_FS_FAT32, DISK_FS_FAT16][i as usize % 3];
                Sheet::Erase(s)
            }
            Hit::Opt(1, i) => {
                s.gpt = i == 0;
                Sheet::Erase(s)
            }
            Hit::Ok if s.valid() => {
                let lbl = model::clean_label(s.name.value()).unwrap_or_default();
                disks::start_erase(app, &s.dev, s.whole, s.gpt, &lbl, s.fs);
                return; // start_erase set the next sheet
            }
            _ => Sheet::Erase(s),
        },
        Sheet::Partition(mut s) => match hit {
            Hit::Cancel => Sheet::None,
            Hit::Field(f) => {
                s.focus = f;
                field_press(app, if f == 0 { &mut s.name } else { &mut s.confirm });
                Sheet::Partition(s)
            }
            Hit::Opt(0, i) => {
                s.fs = [0, DISK_FS_FAT32, DISK_FS_FAT16][i as usize % 3];
                Sheet::Partition(s)
            }
            Hit::Opt(2, i) => {
                s.count = (i + 1).clamp(1, 4);
                Sheet::Partition(s)
            }
            Hit::Check(0) => {
                s.format = !s.format;
                if !s.format && s.focus == 0 {
                    s.focus = 1;
                }
                Sheet::Partition(s)
            }
            Hit::Ok if s.valid() => {
                let lbl = model::clean_label(s.name.value()).unwrap_or_else(|| String::from("UNTITLED"));
                disks::start_partition(app, &s.dev, s.count, s.format, &lbl, s.fs);
                return;
            }
            _ => Sheet::Partition(s),
        },
        Sheet::Trash { node, path, size } => match hit {
            Hit::Cancel => Sheet::None,
            Hit::Ok => {
                crate::usage::move_to_trash(app, node, &path);
                return;
            }
            _ => Sheet::Trash { node, path, size },
        },
        Sheet::Clean { items, bytes } => match hit {
            Hit::Cancel => Sheet::None,
            Hit::Ok => {
                crate::cleanup::start_delete(app);
                return;
            }
            _ => Sheet::Clean { items, bytes },
        },
        Sheet::None => Sheet::None,
    };
}

/// A press in a field: caret at the pointer (Shift extends; double click
/// selects a word) and a drag selection armed.
fn field_press(app: &App, ed: &mut LineEdit) {
    // `app.mouse` is logical (mirrored in RTL); the editor works on screen.
    let (x, y) = app.mouse;
    ed.press(mx(x, 1), y, app.mods & sys::KMOD_SHIFT != 0, now_ms());
}

/// The focused field of the open sheet.
fn focused_field(app: &mut App) -> Option<&mut LineEdit> {
    match &mut app.sheet {
        Sheet::Erase(s) => Some(if s.focus == 0 { &mut s.name } else { &mut s.confirm }),
        Sheet::Partition(s) => Some(if s.focus == 0 && s.format { &mut s.name } else { &mut s.confirm }),
        _ => None,
    }
}

/// Pointer moved with the button held / released (`x` = screen x): extend
/// or end a field's drag selection. True when it needs a repaint.
pub fn on_drag(app: &mut App, x: i32, y: i32, released: bool) -> bool {
    let Some(ed) = focused_field(app) else { return false };
    if !ed.is_dragging() {
        return false;
    }
    if released {
        ed.release();
        true
    } else {
        ed.drag(x, y)
    }
}

pub fn on_key(app: &mut App, k: &sys::KeyEvent) {
    if matches!(app.sheet, Sheet::Progress) {
        return;
    }
    match k.code {
        sys::KEY_ESC => {
            app.sheet = Sheet::None;
            return;
        }
        sys::KEY_ENTER => {
            on_hit(app, Hit::Ok);
            return;
        }
        _ => {}
    }
    match &mut app.sheet {
        Sheet::Erase(s) => {
            if k.code == sys::KEY_TAB {
                s.focus ^= 1;
            } else if s.focus == 0 {
                s.name.key_event(k);
            } else {
                s.confirm.key_event(k);
            }
        }
        Sheet::Partition(s) => {
            if k.code == sys::KEY_TAB {
                s.focus = if s.format { s.focus ^ 1 } else { 1 };
            } else if s.focus == 0 && s.format {
                s.name.key_event(k);
            } else {
                s.confirm.key_event(k);
            }
        }
        _ => {}
    }
}
