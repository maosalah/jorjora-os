//! The desktop surface: file/folder icons from `~/Desktop` (plus the pinned
//! Home and Trash), laid out on a grid, with selection (click, Ctrl+click,
//! rubber band, Ctrl+A), double-click to open, drag to rearrange, drop onto a
//! folder / Home / Trash to move, inline rename (F2), a context menu and
//! keyboard shortcuts. Widgets live in `widgets.rs`.
//!
//! The compositor's service uid may not touch the user's files, so every file
//! operation (and the listing itself) goes through the per-session desktop
//! agent (`/Applications/desktop`, running as the user) over `wsproto::DESK_*`.

use alloc::string::String;
use alloc::vec::Vec;

use crate::canvas::Canvas;
use crate::design::color as dc;
use crate::widget::line_edit::{Align, EditColors, EditResult, LineEdit};
use crate::widget::{EventCtx, Rect};
use crate::wsproto as ws;
use crate::sys::{KeyEvent, KEY_A, KEY_DELETE, KEY_DOWN, KEY_END, KEY_ENTER, KEY_ESC, KEY_F1, KEY_HOME, KEY_LEFT, KEY_RIGHT, KEY_UP, KMOD_ALT, KMOD_CTRL, KMOD_SUPER};

use super::widgets::DeskWidget;
use super::*;

/// Grid cell (logical px; scaled by the UI scale).
const CELL_W: i32 = 96;
const CELL_H: i32 = 102;
const MARGIN: i32 = 12;
const ICON: i32 = 52;
const LABEL_PX: u32 = 13;
/// Pointer travel (physical px) before a press on an icon becomes a drag.
const DRAG_SLOP: i32 = 5;
/// `MenuAction::DeskCmd` codes handled here (widgets.rs uses 30+).
const CMD_SORT_MENU: u8 = 1;
const CMD_SORT_KIND: u8 = 2;
const CMD_SORT_DATE: u8 = 3;
const CMD_CLEAN_UP: u8 = 4;

const LABEL_FG: u32 = 0xFFFFFF;
const LABEL_SHADOW: u32 = 0x1A1C26;
const FOLDER_BACK: u32 = 0x3D8BE0;
const FOLDER_FRONT: u32 = 0x62AAF2;
const FOLDER_TOP: u32 = 0x86C1F7;

pub(super) struct DeskItem {
    pub name: String,
    pub kind: u8,
    /// Cell the agent remembered (-1 = none) and the resolved one.
    want: (i16, i16),
    pub col: i32,
    pub row: i32,
}

pub(super) enum DeskDrag {
    /// Button down, not yet past the slop: on an item (`Some`) or empty desktop.
    Pending { sx: i32, sy: i32, item: Option<usize> },
    /// Moving the selection; `(dx, dy)` = pointer travel since the press.
    Icons { sx: i32, sy: i32, dx: i32, dy: i32, item: usize },
    /// Rubber-band selection from (x0, y0) to (x1, y1).
    Band { x0: i32, y0: i32, x1: i32, y1: i32 },
    /// Moving widget `idx`; `(ox, oy)` = pointer offset inside it.
    Widget { idx: usize, ox: i32, oy: i32 },
    /// A text selection drag in the rename box / a widget's text editor.
    Text,
}

#[derive(Default)]
pub(super) struct Desktop {
    /// Pid of the desktop agent of this session (0 = none).
    pub agent: u64,
    pub items: Vec<DeskItem>,
    incoming: Vec<DeskItem>,
    incoming_gen: u32,
    /// Selected item names (stable across re-listings).
    pub sel: Vec<String>,
    /// The desktop has keyboard focus (last click landed on it).
    pub focus: bool,
    pub drag: Option<DeskDrag>,
    /// Inline rename: (item name, editor).
    pub rename: Option<(String, LineEdit)>,
    /// The rename box as last drawn (physical px).
    rename_box: Option<Rect>,
    /// A New Folder / New Document was requested: rename it once it appears.
    expect_new: Option<String>,
    last_click: (i64, String),
    /// Item a drag currently hovers as a drop target.
    pub drop_target: Option<usize>,
    /// Where the context menu was opened: cell (col, row) / widget index / item.
    pub menu_cell: (i32, i32),
    pub menu_widget: Option<usize>,
    /// Logical position the desktop menu opened at (the Widgets menu reopens there).
    pub menu_pos: (i32, i32),
    pub widgets: Vec<DeskWidget>,
    /// Widget settings have arrived from the agent (until then: none shown).
    pub widgets_loaded: bool,
    /// Widget runtime state: agent feed, edits, photo, hit zones.
    pub w: super::widgets::WState,
    /// Live system numbers for the System widget.
    pub stats: super::widgets::Stats,
    /// Where the pointer went down on a widget (click vs drag).
    pub wpress: (i32, i32),
    /// Items whose label was drawn cut short (they get a full-name tooltip).
    cut_labels: Vec<String>,
}

impl Default for DeskDrag {
    fn default() -> Self {
        DeskDrag::Pending { sx: 0, sy: 0, item: None }
    }
}

/// Up to `max` label lines that fit `maxw`; the last is ellipsized.
fn wrap_label(canvas: &mut Canvas, text: &str, px: u32, maxw: i32, max: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut rest = text;
    for line_no in 0..max {
        if rest.is_empty() {
            break;
        }
        if canvas.measure_text_px(rest, px) <= maxw {
            lines.push(String::from(rest));
            break;
        }
        if line_no == max - 1 {
            // Ellipsize what's left.
            let mut s = String::new();
            for ch in rest.chars() {
                s.push(ch);
                let mut t = s.clone();
                t.push('…');
                if canvas.measure_text_px(&t, px) > maxw {
                    s.pop();
                    break;
                }
            }
            s.push('…');
            lines.push(s);
            break;
        }
        // Longest prefix that fits, preferring a break after a space / - / _ / .
        let mut fit = 0;
        let mut brk = 0;
        for (i, ch) in rest.char_indices() {
            let end = i + ch.len_utf8();
            if canvas.measure_text_px(&rest[..end], px) > maxw {
                break;
            }
            fit = end;
            if matches!(ch, ' ' | '-' | '_' | '.') {
                brk = end;
            }
        }
        let cut = if brk > 0 && fit < rest.len() { brk } else { fit.max(rest.chars().next().map_or(1, |c| c.len_utf8())) };
        lines.push(String::from(rest[..cut].trim_end()));
        rest = rest[cut..].trim_start();
    }
    lines
}

impl WindowManager {
    // ── Geometry ────────────────────────────────────────────────────────────
    fn desk_area(&self) -> Rect {
        Self::work_area(self.screen_w, self.screen_h)
    }

    /// Grid size (cols, rows) for the current screen.
    fn desk_grid(&self) -> (i32, i32) {
        let u = ui() as i32;
        let a = self.desk_area();
        let cols = ((a.w as i32 - 2 * MARGIN * u) / (CELL_W * u)).max(1);
        let rows = ((a.h as i32 - 2 * MARGIN * u) / (CELL_H * u)).max(1);
        (cols, rows)
    }

    /// Column 0 is the leading edge: the grid fills from the top-left, or
    /// from the top-RIGHT in RTL (cells are mirrored across the work area).
    pub(super) fn desk_cell_rect(&self, col: i32, row: i32) -> Rect {
        let u = ui() as i32;
        let a = self.desk_area();
        let r = Rect::new(a.x + (MARGIN + col * CELL_W) * u, a.y + (MARGIN + row * CELL_H) * u, (CELL_W * u) as u32, (CELL_H * u) as u32);
        mirror_rect(r, a)
    }

    /// Cell under a physical point (clamped to the grid).
    fn desk_cell_at(&self, x: i32, y: i32) -> (i32, i32) {
        let u = ui() as i32;
        let a = self.desk_area();
        let (cols, rows) = self.desk_grid();
        // Undo the RTL mirroring of `desk_cell_rect`.
        let x = mirror_x(x, 1, a.x, a.w as i32);
        let col = ((x - a.x - MARGIN * u).div_euclid(CELL_W * u)).clamp(0, cols - 1);
        let row = ((y - a.y - MARGIN * u).div_euclid(CELL_H * u)).clamp(0, rows - 1);
        (col, row)
    }

    /// The icon + label box of item `i` (what highlights and hit-tests).
    fn desk_item_rect(&self, i: usize) -> Rect {
        let u = ui() as i32;
        let c = self.desk_cell_rect(self.desk.items[i].col, self.desk.items[i].row);
        Rect::new(c.x + 4 * u, c.y + 2 * u, (c.w as i32 - 8 * u) as u32, (c.h as i32 - 4 * u) as u32)
    }

    pub(super) fn desk_item_at(&self, x: i32, y: i32) -> Option<usize> {
        (0..self.desk.items.len()).find(|&i| self.desk_item_rect(i).contains(x, y))
    }

    /// Tooltip for an icon whose label is cut short: (index, full name, anchor).
    pub(super) fn desk_tip_at(&self, x: i32, y: i32) -> Option<(usize, String, Rect)> {
        if !self.logged_in || self.desk.agent == 0 || self.desk.drag.is_some() || self.desk.rename.is_some() || self.widget_at(x, y).is_some() {
            return None;
        }
        let i = self.desk_item_at(x, y)?;
        let name = &self.desk.items[i].name;
        if !self.desk.cut_labels.contains(name) || (self.desk.sel.len() == 1 && self.desk.sel[0] == *name) {
            return None;
        }
        Some((i, name.clone(), self.desk_item_rect(i)))
    }

    /// Give every item a cell: its remembered one when valid and free, else
    /// the first free cell in column-major order.
    fn desk_resolve(&mut self) {
        let (cols, rows) = self.desk_grid();
        let mut taken: Vec<(i32, i32)> = Vec::new();
        let mut unplaced = Vec::new();
        for i in 0..self.desk.items.len() {
            let (c, r) = (self.desk.items[i].want.0 as i32, self.desk.items[i].want.1 as i32);
            if c >= 0 && r >= 0 && c < cols && r < rows && !taken.contains(&(c, r)) {
                taken.push((c, r));
                self.desk.items[i].col = c;
                self.desk.items[i].row = r;
            } else {
                unplaced.push(i);
            }
        }
        let mut next = 0;
        for i in unplaced {
            loop {
                let (c, r) = (next / rows, next % rows);
                next += 1;
                if c >= cols {
                    // Grid full: stack on the last cell.
                    self.desk.items[i].col = cols - 1;
                    self.desk.items[i].row = rows - 1;
                    break;
                }
                if !taken.contains(&(c, r)) {
                    taken.push((c, r));
                    self.desk.items[i].col = c;
                    self.desk.items[i].row = r;
                    break;
                }
            }
        }
    }

    /// First free cell at/after (col, row) (column-major), for new items.
    fn desk_free_cell_near(&self, col: i32, row: i32) -> (i32, i32) {
        let (cols, rows) = self.desk_grid();
        let start = col * rows + row;
        for k in 0..cols * rows {
            let n = (start + k) % (cols * rows);
            let (c, r) = (n / rows, n % rows);
            if !self.desk.items.iter().any(|it| it.col == c && it.row == r) {
                return (c, r);
            }
        }
        (col, row)
    }

    pub(super) fn on_desktop_resized(&mut self) {
        self.desk_resolve();
        self.widgets_clamp();
    }

    // ── Session / agent ─────────────────────────────────────────────────────
    /// Start (or, after a compositor restart, adopt) the session's desktop agent.
    pub fn start_desktop_agent(&mut self) {
        let mut pid = sys::find_pid_by_name(b"/Applications/desktop");
        if pid == 0 {
            let r = sys::spawn(b"/Applications/desktop");
            pid = if r > 0 { r as u64 } else { 0 };
            if r <= 0 {
                sys::debug(alloc::format!("[compositor] desktop agent failed to start ({})", r).as_bytes());
            }
        }
        self.desk = Desktop { agent: pid, ..Desktop::default() };
    }

    /// Session over: forget the user's desktop (the agent exits by itself).
    pub fn end_desktop_session(&mut self) {
        self.desk = Desktop::default();
    }

    pub(super) fn desk_send(&self, m: &ws::Msg) {
        if self.desk.agent != 0 {
            let _ = sys::msgsend(self.desk.agent, m.as_slice());
        }
    }

    fn desk_op(&self, op: u8, col: i32, row: i32, a: &str, b: &str) {
        self.desk_send(&ws::desk_op(op, col as i16, row as i16, a.as_bytes(), b.as_bytes()));
    }

    /// Move (or copy) absolute path `src` into desktop folder `folder` (""
    /// = ~/Desktop) — a drop onto the desktop.
    pub(super) fn desk_import(&self, src: &str, folder: &str, copy: bool) {
        self.desk_op(ws::DOP_IMPORT, copy as i32, -1, src, folder);
    }

    pub(super) fn desk_set_conf(&self, key: u8, text: &str) {
        self.desk_send(&ws::desk_setconf(key, text.as_bytes()));
    }

    /// A DESK_* message from the agent. Returns true if the desktop changed.
    pub(super) fn desk_ipc(&mut self, sender: u64, m: &[u8]) -> bool {
        if sender == 0 || sender != self.desk.agent {
            return false;
        }
        match ws::tag(m) {
            ws::DESK_ENTRY => {
                let (gen, kind, col, row, name) = ws::parse_desk_entry(m);
                if gen != self.desk.incoming_gen {
                    self.desk.incoming.clear();
                    self.desk.incoming_gen = gen;
                }
                let name = String::from(core::str::from_utf8(name).unwrap_or(""));
                if !name.is_empty() {
                    self.desk.incoming.push(DeskItem { name, kind, want: (col, row), col: 0, row: 0 });
                }
                false
            }
            ws::DESK_END => {
                let (gen, _) = ws::parse_desk_end(m);
                if gen != self.desk.incoming_gen {
                    self.desk.incoming.clear();
                    self.desk.incoming_gen = gen;
                }
                let old: Vec<String> = self.desk.items.iter().map(|i| i.name.clone()).collect();
                self.desk.items = core::mem::take(&mut self.desk.incoming);
                let names: Vec<String> = self.desk.items.iter().map(|i| i.name.clone()).collect();
                if let Some(stem) = self.desk.expect_new.take() {
                    if let Some(n) = names.iter().find(|n| n.starts_with(&stem) && !old.contains(n)) {
                        self.desk.sel = alloc::vec![n.clone()];
                        self.desk.rename = Some((n.clone(), rename_editor(n)));
                        self.desk.focus = true;
                    }
                }
                self.desk.sel.retain(|s| names.contains(s));
                if self.desk.rename.as_ref().map_or(false, |(n, _)| !names.contains(n)) {
                    self.desk.rename = None;
                }
                self.desk.drag = None;
                self.desk_resolve();
                true
            }
            ws::DESK_CONF => {
                let (key, data) = ws::parse_desk_conf(m);
                match key {
                    ws::DCONF_WIDGETS => {
                        self.widgets_load(core::str::from_utf8(data).unwrap_or(""));
                        true
                    }
                    // (DCONF_NOTE: the old sticky note — the agent migrates it
                    // into the Notes store.)
                    ws::DCONF_NOTE => false,
                    _ => self.widgets_conf(key, data),
                }
            }
            ws::DESK_RESULT => {
                let (_, text) = ws::parse_desk_result(m);
                let text = String::from(core::str::from_utf8(text).unwrap_or(tr("desk.op_failed")));
                self.post_notification(String::from("Desktop"), String::from(tr("desk.title")), text);
                true
            }
            _ => false,
        }
    }

    // ── Drawing ─────────────────────────────────────────────────────────────
    /// Icons + widgets, drawn over the wallpaper and under every window.
    pub(super) fn draw_desktop(&mut self, canvas: &mut Canvas) {
        if !self.logged_in || self.desk.agent == 0 {
            return;
        }
        let dragging = matches!(self.desk.drag, Some(DeskDrag::Icons { .. }));
        // Selected items last: their full-length labels may overlap the
        // icon below.
        for pass in 0..2 {
            for i in 0..self.desk.items.len() {
                let selected = self.desk.sel.iter().any(|s| *s == self.desk.items[i].name);
                if selected != (pass == 1) {
                    continue;
                }
                let r = self.desk_item_rect(i);
                let extra = if selected { 4 * CELL_H * ui() as i32 / 3 } else { 0 };
                if !canvas.clip_intersects(r.x - 8, r.y - 8, r.w + 16, r.h + 16 + extra as u32) {
                    continue;
                }
                let ghosted = dragging && selected;
                self.draw_desk_item(canvas, i, r.x, r.y, selected, ghosted);
            }
        }
        // The dragged selection follows the pointer.
        if let Some(DeskDrag::Icons { dx, dy, .. }) = self.desk.drag {
            for i in 0..self.desk.items.len() {
                if self.desk.sel.iter().any(|s| *s == self.desk.items[i].name) {
                    let r = self.desk_item_rect(i);
                    self.draw_desk_item(canvas, i, r.x + dx, r.y + dy, true, false);
                }
            }
        }
        if let Some(DeskDrag::Band { x0, y0, x1, y1 }) = self.desk.drag {
            let (x, y) = (x0.min(x1), y0.min(y1));
            let (w, h) = ((x1 - x0).unsigned_abs(), (y1 - y0).unsigned_abs());
            if w > 0 && h > 0 {
                let a = dc::accent() & 0xFF_FFFF;
                canvas.fill_round_rect_blend(x, y, w, h, 3, 0x30 << 24 | a);
                canvas.stroke_rect(x, y, w, h, a);
            }
        }
        self.draw_widgets(canvas);
    }

    fn draw_desk_item(&mut self, canvas: &mut Canvas, i: usize, x: i32, y: i32, selected: bool, ghosted: bool) {
        let u = ui() as i32;
        let box_w = (CELL_W - 8) * u;
        let target = self.desk.drop_target == Some(i);
        let s = ICON * u;
        let ix = x + (box_w - s) / 2;
        let iy = y + 6 * u;
        // Selection: a soft tile behind the icon (the label gets a pill
        // below); a drop target glows in the accent.
        if selected || target {
            let a = dc::accent() & 0xFF_FFFF;
            let col = if target { 0x70 << 24 | a } else { 0x38FF_FFFF };
            canvas.fill_round_rect_blend(ix - 6 * u, iy - 5 * u, (s + 12 * u) as u32, (s + 10 * u) as u32, (10 * u) as u32, col);
        }
        let kind = self.desk.items[i].kind;
        let name = self.desk.items[i].name.clone();
        if ghosted {
            // Leave a faint placeholder where the dragged item came from.
            canvas.fill_round_rect_blend(ix, iy, s as u32, s as u32, (10 * u) as u32, 0x30FF_FFFF);
        } else {
            self.draw_desk_icon(canvas, kind, &name, ix, iy, s);
        }

        // Label: up to two centred lines (the rename box replaces it).
        let px = LABEL_PX * u as u32;
        let ly = iy + s + 6 * u;
        let maxw = box_w - 6 * u;
        if self.desk.rename.as_ref().map_or(false, |(rn, _)| *rn == name) {
            let dark = palette::is_dark();
            let (bg, fg, ph) = if dark { (0x2A2D37, 0xF0F1F6, 0x9A9FB2) } else { (0xFFFFFF, 0x1E2030, 0x8A8FA0) };
            let tw = match &self.desk.rename {
                Some((_, ed)) => canvas.measure_text_px(ed.value(), px),
                None => 0,
            };
            let bw = (tw + 16 * u).max(56 * u).min(box_w + 24 * u);
            let bh = px as i32 + 10 * u;
            let bx = x + (box_w - bw) / 2;
            let by = ly - 3 * u;
            canvas.fill_round_rect(bx, by, bw as u32, bh as u32, (5 * u) as u32, bg);
            canvas.stroke_round_rect_aa(bx, by, bw as u32, bh as u32, (5 * u) as u32, dc::accent());
            let inner = Rect::new(bx + 5 * u, by, (bw - 10 * u).max(1) as u32, bh as u32);
            self.desk.rename_box = Some(Rect::new(bx, by, bw as u32, bh as u32));
            if let Some((_, ed)) = &mut self.desk.rename {
                ed.draw(canvas, inner, px, &EditColors::new(fg, ph, dc::accent()), true);
            }
            return;
        }
        let label = match kind {
            ws::DK_HOME => String::from(tr("desk.home")),
            ws::DK_TRASH => String::from(tr("desk.trash")),
            _ => name.clone(),
        };
        // A single selected item shows its whole name (up to 6 lines);
        // otherwise two lines, ellipsized — hovering shows the full name.
        let full = selected && !ghosted && self.desk.sel.len() == 1;
        let lines = wrap_label(canvas, &label, px, maxw, if full { 6 } else { 2 });
        let cut = lines.last().map_or(false, |l| l.ends_with('…') && !label.ends_with('…'));
        let listed = self.desk.cut_labels.iter().position(|n| *n == name);
        match (cut && !full, listed) {
            (true, None) => self.desk.cut_labels.push(name.clone()),
            (false, Some(p)) if !full => {
                self.desk.cut_labels.remove(p);
            }
            _ => {}
        }
        let lh = px as i32 + 3 * u;
        if selected && !ghosted {
            // Label pill: accent while the desktop has focus, grey otherwise.
            let wmax = lines.iter().map(|l| canvas.measure_text_px(l, px)).max().unwrap_or(0);
            let (pw, ph) = (wmax + 10 * u, lines.len() as i32 * lh + 3 * u);
            let a = dc::accent() & 0xFF_FFFF;
            let col = if self.desk.focus { 0xE6 << 24 | a } else { 0x80_5A6072 };
            canvas.fill_round_rect_blend(x + (box_w - pw) / 2, ly - 2 * u, pw as u32, ph as u32, (6 * u) as u32, col);
        }
        for (k, line) in lines.iter().enumerate() {
            let tw = canvas.measure_text_px(line, px);
            let tx = x + (box_w - tw) / 2;
            let ty = ly + k as i32 * lh;
            if !selected || ghosted {
                // Soft shadow keeps white labels legible on any wallpaper.
                canvas.draw_text_px(tx + 1, ty + 1, line, LABEL_SHADOW, px);
            }
            canvas.draw_text_px(tx, ty, line, LABEL_FG, px);
        }
    }

    /// The `s`×`s` icon for an item.
    fn draw_desk_icon(&mut self, canvas: &mut Canvas, kind: u8, name: &str, x: i32, y: i32, s: i32) {
        let u = ui() as i32;
        let folder = |canvas: &mut Canvas, back: u32, front: u32, top: u32| {
            canvas.fill_round_rect_aa(x + s / 16, y + s * 12 / 100, (s * 44 / 100) as u32, (s * 20 / 100) as u32, (4 * u) as u32, back);
            canvas.fill_round_rect_aa(x, y + s * 20 / 100, s as u32, (s * 70 / 100) as u32, (7 * u) as u32, back);
            canvas.fill_round_rect_aa(x, y + s * 32 / 100, s as u32, (s * 58 / 100) as u32, (7 * u) as u32, front);
            canvas.fill_rect(x + 4 * u, y + s * 32 / 100 + u, (s - 8 * u) as u32, u.max(1) as u32, top);
        };
        let glyph = |wm: &Self, canvas: &mut Canvas, which: u8, gx: i32, gy: i32, gs: i32, tint: u32| {
            if let Some(ic) = &wm.icons {
                let img = match which {
                    0 => &ic.home,
                    1 => &ic.trash,
                    2 => &ic.picture,
                    _ => &ic.document,
                };
                canvas.blit_image_fit(gx, gy, gs as u32, gs as u32, &img.px, img.w, img.h, Some(tint));
            }
        };
        match kind {
            ws::DK_FOLDER => folder(canvas, FOLDER_BACK, FOLDER_FRONT, FOLDER_TOP),
            ws::DK_HOME => {
                folder(canvas, 0x2E9C8A, 0x47C2AC, 0x7ADBC9);
                let g = s * 38 / 100;
                glyph(self, canvas, 0, x + (s - g) / 2, y + s * 42 / 100, g, 0xFFFFFF);
            }
            ws::DK_TRASH => {
                // A frosted tile with the trash glyph.
                canvas.fill_round_rect_aa(x + s / 10, y + s / 10, (s * 8 / 10) as u32, (s * 8 / 10) as u32, (12 * u) as u32, 0xF2F3F8);
                let g = s * 52 / 100;
                glyph(self, canvas, 1, x + (s - g) / 2, y + (s - g) / 2, g, 0x5A6072);
            }
            _ => {
                // A page with a folded corner and a type glyph.
                let lower = name.to_lowercase();
                let ext = lower.rsplit_once('.').map_or("", |(_, e)| e);
                let (tint, which) = match ext {
                    "png" | "jpg" | "jpeg" | "bmp" | "svg" | "ico" | "gif" => (0xE0763C, 2u8),
                    "" => (0x6E7186, 3),
                    _ => (dc::accent(), 3),
                };
                let pw = s * 74 / 100;
                let px = x + (s - pw) / 2;
                canvas.fill_round_rect_aa(px, y, pw as u32, s as u32, (6 * u) as u32, 0xFDFDFE);
                canvas.stroke_round_rect_aa(px, y, pw as u32, s as u32, (6 * u) as u32, 0xD5D8E3);
                let fold = 12 * u;
                canvas.fill_rect(px + pw - fold, y, fold as u32, fold as u32, 0xE9EBF2);
                let g = s * 40 / 100;
                glyph(self, canvas, which, px + (pw - g) / 2, y + s * 34 / 100, g, tint);
                if !ext.is_empty() && ext.len() <= 4 {
                    let tag = ext.to_uppercase();
                    let tp = (9 * u) as u32;
                    let tw = canvas.measure_text_px(&tag, tp);
                    canvas.draw_text_px(px + (pw - tw) / 2, y + s - tp as i32 - 5 * u, &tag, tint, tp);
                }
            }
        }
    }

    // ── Pointer ─────────────────────────────────────────────────────────────
    /// A click elsewhere (a window, the shelf): the desktop loses focus;
    /// a pending rename / note edit is committed.
    pub(super) fn desk_blur(&mut self) {
        if self.desk.focus || self.desk.rename.is_some() || self.widget_editing() || !self.desk.sel.is_empty() {
            self.full_redraw = true;
        }
        self.desk.focus = false;
        self.desk_commit_rename();
        self.widget_commit();
    }

    /// Left press on the desktop (no window under the pointer).
    pub(super) fn desk_press(&mut self, ev: &EventCtx) -> bool {
        if !self.logged_in || self.desk.agent == 0 {
            return false;
        }
        // The main loop only repaints the focused window for pointer events;
        // desktop state lives outside any window, so ask for a full frame.
        self.full_redraw = true;
        self.desk.focus = true;
        if self.widget_press(ev.mx, ev.my) {
            self.desk_commit_rename();
            return true;
        }
        self.widget_commit();
        let hit = self.desk_item_at(ev.mx, ev.my);
        // Clicking into the rename box keeps editing: place the caret there
        // (Shift extends, double click selects a word) and arm a drag.
        if self.desk.rename.is_some() && self.desk.rename_box.map_or(false, |r| r.contains(ev.mx, ev.my)) {
            let shift = self.kmods & crate::sys::KMOD_SHIFT != 0;
            let now = sys::vdso_uptime_ms();
            if let Some((_, ed)) = &mut self.desk.rename {
                ed.press(ev.mx, ev.my, shift, now);
                self.desk.drag = Some(DeskDrag::Text);
            }
            return true;
        }
        if let (Some(i), Some((rn, _))) = (hit, &self.desk.rename) {
            if self.desk.items[i].name == *rn {
                return true;
            }
        }
        self.desk_commit_rename();
        let ctrl = self.kmods & KMOD_CTRL != 0;
        match hit {
            Some(i) => {
                let name = self.desk.items[i].name.clone();
                let now = sys::vdso_uptime_ms();
                let dbl = crate::desktop_config::DesktopConfig::load().double_click_ms as i64;
                let double = self.desk.last_click.1 == name && now >= 0 && now - self.desk.last_click.0 <= dbl;
                self.desk.last_click = (if double { -1 } else { now }, name.clone());
                if ctrl {
                    if let Some(k) = self.desk.sel.iter().position(|s| *s == name) {
                        self.desk.sel.remove(k);
                    } else {
                        self.desk.sel.push(name);
                    }
                } else if !self.desk.sel.contains(&name) {
                    self.desk.sel = alloc::vec![name];
                }
                if double {
                    self.desk_open_selection();
                } else {
                    self.desk.drag = Some(DeskDrag::Pending { sx: ev.mx, sy: ev.my, item: Some(i) });
                }
            }
            None => {
                if !ctrl {
                    self.desk.sel.clear();
                }
                self.desk.drag = Some(DeskDrag::Pending { sx: ev.mx, sy: ev.my, item: None });
            }
        }
        true
    }

    /// Pointer move / release while a desktop drag is active.
    pub(super) fn desk_drag_event(&mut self, ev: &EventCtx) -> bool {
        let Some(drag) = self.desk.drag.take() else { return false };
        if let DeskDrag::Text = drag {
            self.full_redraw = true;
            let Some(ed) = self.desk_text_editor() else { return true };
            if ev.released || !ev.left_down {
                ed.release();
            } else {
                ed.drag(ev.mx, ev.my);
                self.desk.drag = Some(DeskDrag::Text);
            }
            self.widget_text_dirty();
            return true;
        }
        if ev.released || !ev.left_down {
            self.full_redraw = true;
            // A quick drag can end before any intermediate frame was seen.
            let drag = match drag {
                DeskDrag::Pending { sx, sy, item: Some(i) } if (ev.mx - sx).abs() >= DRAG_SLOP || (ev.my - sy).abs() >= DRAG_SLOP => {
                    DeskDrag::Icons { sx, sy, dx: ev.mx - sx, dy: ev.my - sy, item: i }
                }
                d => d,
            };
            return self.desk_drop(drag, ev.mx, ev.my);
        }
        self.full_redraw = true;
        self.desk.drag = Some(match drag {
            DeskDrag::Pending { sx, sy, item } => {
                if (ev.mx - sx).abs() < DRAG_SLOP && (ev.my - sy).abs() < DRAG_SLOP {
                    self.desk.drag = Some(DeskDrag::Pending { sx, sy, item });
                    return false;
                }
                match item {
                    Some(i) => DeskDrag::Icons { sx, sy, dx: ev.mx - sx, dy: ev.my - sy, item: i },
                    None => DeskDrag::Band { x0: sx, y0: sy, x1: ev.mx, y1: ev.my },
                }
            }
            DeskDrag::Icons { sx, sy, item, .. } => {
                // Highlight the folder / Home / Trash under the pointer.
                let t = self.desk_item_at(ev.mx, ev.my).filter(|&k| {
                    let it = &self.desk.items[k];
                    it.kind != ws::DK_FILE && !self.desk.sel.contains(&it.name)
                });
                self.desk.drop_target = t;
                DeskDrag::Icons { sx, sy, dx: ev.mx - sx, dy: ev.my - sy, item }
            }
            DeskDrag::Band { x0, y0, .. } => {
                let band = Rect::new(x0.min(ev.mx), y0.min(ev.my), (ev.mx - x0).unsigned_abs(), (ev.my - y0).unsigned_abs());
                self.desk.sel = (0..self.desk.items.len())
                    .filter(|&i| {
                        let r = self.desk_item_rect(i);
                        r.x < band.x + band.w as i32 && band.x < r.x + r.w as i32 && r.y < band.y + band.h as i32 && band.y < r.y + r.h as i32
                    })
                    .map(|i| self.desk.items[i].name.clone())
                    .collect();
                DeskDrag::Band { x0, y0, x1: ev.mx, y1: ev.my }
            }
            DeskDrag::Widget { idx, ox, oy } => {
                self.widget_move(idx, ev.mx - ox, ev.my - oy);
                DeskDrag::Widget { idx, ox, oy }
            }
            DeskDrag::Text => DeskDrag::Text,
        });
        true
    }

    fn desk_drop(&mut self, drag: DeskDrag, mx: i32, my: i32) -> bool {
        self.desk.drop_target = None;
        match drag {
            DeskDrag::Icons { dx, dy, item, .. } => {
                let sel: Vec<String> = self.desk.sel.clone();
                // Released over an app window: hand it the files.
                if self.window_at(mx, my).is_some() {
                    self.desk_drop_on_window(mx, my, &sel);
                    return true;
                }
                // Dropped on a folder / Home / Trash: move the selection into it.
                if let Some(t) = self.desk_item_at(mx, my) {
                    let target = &self.desk.items[t];
                    if target.kind != ws::DK_FILE && !sel.contains(&target.name) {
                        let tname = target.name.clone();
                        for name in &sel {
                            let k = self.desk.items.iter().find(|it| it.name == *name).map_or(ws::DK_FILE, |it| it.kind);
                            if k == ws::DK_FILE || k == ws::DK_FOLDER {
                                self.desk_op(ws::DOP_MOVE_INTO, -1, -1, name, &tname);
                            }
                        }
                        self.play_click();
                        return true;
                    }
                }
                // Otherwise: rearrange. The grabbed item lands on the cell under
                // the pointer; the rest keep their offsets from it.
                let (c0, r0) = (self.desk.items[item].col, self.desk.items[item].row);
                let base = self.desk_cell_rect(c0, r0);
                let (tc, tr) = self.desk_cell_at(base.x + base.w as i32 / 2 + dx, base.y + base.h as i32 / 2 + dy);
                let (dc_, dr) = (tc - c0, tr - r0);
                if dc_ == 0 && dr == 0 {
                    return true;
                }
                let (cols, rows) = self.desk_grid();
                let moving: Vec<usize> = (0..self.desk.items.len()).filter(|&i| sel.contains(&self.desk.items[i].name)).collect();
                // Cells held by items that stay put.
                let mut taken: Vec<(i32, i32)> = (0..self.desk.items.len())
                    .filter(|i| !moving.contains(i))
                    .map(|i| (self.desk.items[i].col, self.desk.items[i].row))
                    .collect();
                for &i in &moving {
                    let mut c = (self.desk.items[i].col + dc_).clamp(0, cols - 1);
                    let mut r = (self.desk.items[i].row + dr).clamp(0, rows - 1);
                    if taken.contains(&(c, r)) {
                        // Occupied: the nearest free cell after it.
                        let start = c * rows + r;
                        for k in 0..cols * rows {
                            let n = (start + k) % (cols * rows);
                            if !taken.contains(&(n / rows, n % rows)) {
                                c = n / rows;
                                r = n % rows;
                                break;
                            }
                        }
                    }
                    taken.push((c, r));
                    let it = &mut self.desk.items[i];
                    it.col = c;
                    it.row = r;
                    it.want = (c as i16, r as i16);
                    let name = it.name.clone();
                    self.desk_op(ws::DOP_PLACE, c, r, &name, "");
                }
                true
            }
            DeskDrag::Widget { idx, .. } => {
                self.widget_released(idx, mx, my);
                true
            }
            DeskDrag::Pending { .. } | DeskDrag::Band { .. } | DeskDrag::Text => true,
        }
    }

    // ── Actions ─────────────────────────────────────────────────────────────
    /// Clean Up: close the gaps — every icon moves to the next free cell in
    /// its current (column-major) order, keeping the arrangement otherwise.
    fn desk_clean_up(&mut self) {
        let (_, rows) = self.desk_grid();
        let mut order: Vec<usize> = (0..self.desk.items.len()).collect();
        order.sort_by_key(|&i| (self.desk.items[i].col, self.desk.items[i].row));
        for (n, i) in order.into_iter().enumerate() {
            let (c, r) = (n as i32 / rows, n as i32 % rows);
            let it = &mut self.desk.items[i];
            if (it.col, it.row) == (c, r) {
                continue;
            }
            it.col = c;
            it.row = r;
            it.want = (c as i16, r as i16);
            let name = it.name.clone();
            self.desk_op(ws::DOP_PLACE, c, r, &name, "");
        }
        self.desk_resolve();
    }

    fn desk_open_selection(&mut self) {
        let sel = self.desk.sel.clone();
        for name in sel.iter().take(8) {
            self.desk_op(ws::DOP_OPEN, -1, -1, name, "");
        }
        if !sel.is_empty() {
            self.play_click();
        }
    }

    fn desk_trash_selection(&mut self) {
        let sel = self.desk.sel.clone();
        for name in &sel {
            let k = self.desk.items.iter().find(|it| it.name == *name).map_or(0, |it| it.kind);
            if k == ws::DK_FILE || k == ws::DK_FOLDER {
                self.desk_op(ws::DOP_TRASH, -1, -1, name, "");
            }
        }
        self.desk.sel.clear();
    }

    fn desk_begin_rename(&mut self) {
        let Some(name) = self.desk.sel.first().cloned() else { return };
        let k = self.desk.items.iter().find(|it| it.name == name).map_or(0, |it| it.kind);
        if k == ws::DK_FILE || k == ws::DK_FOLDER {
            self.desk.rename = Some((name.clone(), rename_editor(&name)));
            self.desk.focus = true;
        }
    }

    fn desk_commit_rename(&mut self) {
        let Some((old, ed)) = self.desk.rename.take() else { return };
        self.desk.rename_box = None;
        let new = String::from(ed.value().trim());
        if new.is_empty() || new == old {
            return;
        }
        self.desk_op(ws::DOP_RENAME, -1, -1, &old, &new);
        // Optimistic: show the new name right away (the agent's re-listing
        // reverts it if the rename failed).
        if let Some(it) = self.desk.items.iter_mut().find(|it| it.name == old) {
            it.name = new.clone();
        }
        for s in self.desk.sel.iter_mut() {
            if *s == old {
                *s = new.clone();
            }
        }
    }

    /// New folder / document in the cell the menu was opened on, then rename it.
    fn desk_new(&mut self, folder: bool) {
        let (c, r) = self.desk_free_cell_near(self.desk.menu_cell.0, self.desk.menu_cell.1);
        // Default names in the UI language (the agent de-duplicates them).
        let stem = tr(if folder { "desk.new_folder_name" } else { "desk.new_document_name" });
        let name = if folder { String::from(stem) } else { alloc::format!("{}.txt", stem) };
        self.desk.expect_new = Some(String::from(stem));
        self.desk_op(if folder { ws::DOP_MKDIR } else { ws::DOP_MKFILE }, c, r, &name, "");
    }

    /// Right press on the desktop: an item, widget or the empty-desktop menu.
    pub(super) fn desk_context_menu(&mut self, mx: i32, my: i32, lx: i32, ly: i32) {
        self.desk.focus = true;
        self.full_redraw = true;
        self.desk.menu_pos = (lx, ly);
        self.desk.menu_cell = self.desk_cell_at(mx, my);
        self.desk.menu_widget = None;
        if self.logged_in && self.desk.agent != 0 {
            if let Some(w) = self.widget_at(mx, my) {
                self.desk.menu_widget = Some(w);
                let items = self.widget_menu_items(w);
                self.open_menu(lx, ly, items, None);
                return;
            }
            if let Some(i) = self.desk_item_at(mx, my) {
                let name = self.desk.items[i].name.clone();
                if !self.desk.sel.contains(&name) {
                    self.desk.sel = alloc::vec![name];
                }
                let kind = self.desk.items[i].kind;
                let multi = self.desk.sel.len() > 1;
                let mut items = alloc::vec![MenuItem::new(tr(if multi { "desk.open_all" } else { "common.open" }), MenuAction::DeskOpen).hint(tr("desk.key_enter"))];
                match kind {
                    ws::DK_TRASH => {
                        items.push(MenuItem::sep());
                        items.push(MenuItem::new(tr("desk.empty_trash"), MenuAction::DeskEmptyTrash));
                    }
                    ws::DK_HOME => {}
                    _ => {
                        if !multi {
                            items.push(MenuItem::new(tr("desk.rename"), MenuAction::DeskRename).hint("F2"));
                        }
                        items.push(MenuItem::new(tr("desk.show_in_files"), MenuAction::DeskReveal));
                        items.push(MenuItem::sep());
                        items.push(MenuItem::new(tr("desk.move_to_trash"), MenuAction::DeskTrash).hint(tr("desk.key_delete")));
                    }
                }
                self.open_menu(lx, ly, items, None);
                return;
            }
            self.desk.sel.clear();
        }
        self.open_desktop_menu(lx, ly);
    }

    /// Items the empty-desktop menu adds before the system entries.
    pub(super) fn desk_menu_items(&self) -> Vec<MenuItem> {
        if !self.logged_in || self.desk.agent == 0 {
            return Vec::new();
        }
        let v = alloc::vec![
            MenuItem::new(tr("desk.new_folder"), MenuAction::DeskNewFolder),
            MenuItem::new(tr("desk.new_text_document"), MenuAction::DeskNewFile),
            MenuItem::new(tr("desk.sort_by"), MenuAction::DeskCmd(CMD_SORT_MENU)).submenu(),
            MenuItem::new(tr("desk.clean_up"), MenuAction::DeskCmd(CMD_CLEAN_UP)),
            MenuItem::new(tr("desk.open_desktop_folder"), MenuAction::DeskOpenFolder),
            MenuItem::new(tr("app.widgets"), MenuAction::DeskWidgetsMenu).submenu(),
            MenuItem::sep(),
        ];
        v
    }

    pub(super) fn desk_menu_action(&mut self, action: MenuAction) {
        match action {
            MenuAction::DeskNewFolder => self.desk_new(true),
            MenuAction::DeskNewFile => self.desk_new(false),
            MenuAction::DeskCmd(CMD_SORT_MENU) => {
                let items = alloc::vec![
                    MenuItem::new(tr("desk.sort_name"), MenuAction::DeskSort),
                    MenuItem::new(tr("desk.sort_kind"), MenuAction::DeskCmd(CMD_SORT_KIND)),
                    MenuItem::new(tr("desk.sort_date"), MenuAction::DeskCmd(CMD_SORT_DATE)),
                ];
                let (x, y) = self.desk.menu_pos;
                self.open_menu(x, y, items, None);
            }
            MenuAction::DeskCmd(c @ (CMD_SORT_KIND | CMD_SORT_DATE)) => {
                // The agent orders (it can see dates) and places the items
                // column-major, then re-lists them with their new cells.
                let (_, rows) = self.desk_grid();
                self.desk_op(ws::DOP_SORT, if c == CMD_SORT_KIND { 1 } else { 2 }, rows, "", "");
            }
            MenuAction::DeskCmd(CMD_CLEAN_UP) => self.desk_clean_up(),
            MenuAction::DeskSort => {
                self.desk_op(ws::DOP_SORT, -1, -1, "", "");
                for it in self.desk.items.iter_mut() {
                    it.want = (-1, -1);
                }
                // Same order the agent lists in: pinned first, folders, files by name.
                self.desk.items.sort_by(|a, b| {
                    let rank = |k: u8| match k {
                        ws::DK_HOME => 0,
                        ws::DK_TRASH => 1,
                        ws::DK_FOLDER => 2,
                        _ => 3,
                    };
                    rank(a.kind).cmp(&rank(b.kind)).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                });
                self.desk_resolve();
            }
            MenuAction::DeskOpenFolder => self.desk_op(ws::DOP_REVEAL, -1, -1, "", ""),
            MenuAction::DeskWidgetsMenu => {
                let items = self.widget_toggle_items();
                let (x, y) = self.desk.menu_pos;
                self.open_menu(x, y, items, None);
            }
            MenuAction::DeskOpen => self.desk_open_selection(),
            MenuAction::DeskRename => self.desk_begin_rename(),
            MenuAction::DeskTrash => self.desk_trash_selection(),
            MenuAction::DeskReveal => self.desk_op(ws::DOP_REVEAL, -1, -1, "", ""),
            MenuAction::DeskEmptyTrash => self.desk_op(ws::DOP_EMPTY_TRASH, -1, -1, "", ""),
            other => self.widget_menu_action(other),
        }
        self.full_redraw = true;
    }

    // ── Keyboard ────────────────────────────────────────────────────────────
    /// Keys while the desktop has focus. Returns true if consumed.
    pub(super) fn desk_key(&mut self, ev: &KeyEvent) -> bool {
        if self.widget_key(ev) {
            return true;
        }
        let ctrl = ev.mods & KMOD_CTRL != 0;
        let alt = ev.mods & KMOD_ALT != 0;
        // Renaming: the editor takes every key (caret, selection, clipboard).
        if let Some((_, ed)) = &mut self.desk.rename {
            match ed.key_event(ev) {
                EditResult::Submit => self.desk_commit_rename(),
                EditResult::Cancel => {
                    self.desk.rename = None;
                    self.desk.rename_box = None;
                }
                _ => {}
            }
            self.full_redraw = true;
            return true;
        }
        if alt || ev.mods & KMOD_SUPER != 0 {
            return false;
        }
        let handled = match ev.code {
            KEY_ENTER if !self.desk.sel.is_empty() => {
                self.desk_open_selection();
                true
            }
            KEY_DELETE if !self.desk.sel.is_empty() => {
                self.desk_trash_selection();
                true
            }
            c if c == KEY_F1 + 1 && self.desk.sel.len() == 1 => {
                self.desk_begin_rename();
                true
            }
            KEY_ESC if !self.desk.sel.is_empty() => {
                self.desk.sel.clear();
                true
            }
            c if ctrl && c == KEY_A => {
                self.desk.sel = self.desk.items.iter().map(|i| i.name.clone()).collect();
                true
            }
            KEY_LEFT | KEY_RIGHT | KEY_UP | KEY_DOWN if !ctrl => {
                self.desk_arrow(ev.code);
                true
            }
            KEY_HOME | KEY_END if !self.desk.items.is_empty() => {
                // First / last icon in grid (column-major) order.
                let key = |it: &DeskItem| (it.col, it.row);
                let pick = if ev.code == KEY_HOME { self.desk.items.iter().min_by_key(|it| key(it)) } else { self.desk.items.iter().max_by_key(|it| key(it)) };
                if let Some(it) = pick {
                    self.desk.sel = alloc::vec![it.name.clone()];
                }
                true
            }
            _ if !ctrl && ev.ch > 0x20 && ev.ch != 0x7F => self.desk_type_select(ev.ch),
            _ => false,
        };
        if handled {
            self.full_redraw = true;
        }
        handled
    }

    /// Typing a letter selects the next icon whose label starts with it.
    fn desk_type_select(&mut self, ch: u32) -> bool {
        let Some(c) = char::from_u32(ch) else { return false };
        let lc: String = c.to_lowercase().collect();
        let label = |it: &DeskItem| -> String {
            match it.kind {
                ws::DK_HOME => String::from(tr("desk.home")),
                ws::DK_TRASH => String::from(tr("desk.trash")),
                _ => it.name.clone(),
            }
            .to_lowercase()
        };
        let mut order: Vec<usize> = (0..self.desk.items.len()).collect();
        order.sort_by_key(|&i| (self.desk.items[i].col, self.desk.items[i].row));
        let cur = self.desk.sel.last().and_then(|n| order.iter().position(|&i| self.desk.items[i].name == *n));
        let n = order.len();
        let start = cur.map_or(0, |p| p + 1);
        for k in 0..n {
            let i = order[(start + k) % n];
            if label(&self.desk.items[i]).starts_with(&lc) {
                self.desk.sel = alloc::vec![self.desk.items[i].name.clone()];
                return true;
            }
        }
        false
    }

    /// Arrow keys move the selection to the neighbouring icon.
    fn desk_arrow(&mut self, code: u8) {
        if self.desk.items.is_empty() {
            return;
        }
        let cur = self.desk.sel.last().and_then(|n| self.desk.items.iter().position(|it| it.name == *n));
        let Some(c) = cur else {
            self.desk.sel = alloc::vec![self.desk.items[0].name.clone()];
            return;
        };
        let (cc, cr) = (self.desk.items[c].col, self.desk.items[c].row);
        // Columns count from the leading edge, so ← / → swap in RTL.
        let fwd = if is_rtl() { -1 } else { 1 };
        let (dx, dy) = match code {
            KEY_LEFT => (-fwd, 0),
            KEY_RIGHT => (fwd, 0),
            KEY_UP => (0, -1),
            _ => (0, 1),
        };
        // Closest item in that direction (primary axis first).
        let best = (0..self.desk.items.len())
            .filter(|&i| {
                let (ic, ir) = (self.desk.items[i].col - cc, self.desk.items[i].row - cr);
                (dx != 0 && ic * dx > 0) || (dy != 0 && ir * dy > 0)
            })
            .min_by_key(|&i| {
                let (ic, ir) = ((self.desk.items[i].col - cc).abs(), (self.desk.items[i].row - cr).abs());
                if dx != 0 { ic * 100 + ir } else { ir * 100 + ic }
            });
        if let Some(b) = best {
            self.desk.sel = alloc::vec![self.desk.items[b].name.clone()];
        }
    }
}

/// The rename editor for `name`: the stem (before the extension) selected,
/// so typing replaces the name but keeps the type.
fn rename_editor(name: &str) -> LineEdit {
    let mut ed = LineEdit::with_text(name).max_bytes(120).filter(|c| if c == '/' { None } else { Some(c) }).align(Align::Center);
    let n = ed.char_count();
    match name.rfind('.') {
        Some(dot) if dot > 0 => ed.select_range(0, name[..dot].chars().count()),
        _ => ed.select_range(0, n),
    }
    ed
}

impl WindowManager {
    /// The desktop text editor taking pointer input: the rename box, else
    /// the widget being edited.
    pub(super) fn desk_text_editor(&mut self) -> Option<&mut LineEdit> {
        if self.desk.rename.is_some() {
            return self.desk.rename.as_mut().map(|(_, ed)| ed);
        }
        self.widget_editor()
    }

    /// Is (`x`, `y`) over a desktop text field (I-beam cursor)?
    pub(super) fn desk_text_at(&self, x: i32, y: i32) -> bool {
        if self.desk.rename.is_some() && self.desk.rename_box.map_or(false, |r| r.contains(x, y)) {
            return true;
        }
        self.widget_text_at(x, y)
    }
}
