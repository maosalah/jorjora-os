//! Desktop widgets, drawn on the desktop under every window: Clock (analog /
//! digital), Calendar (month + agenda), Notes (a note from the shared Notes
//! store, editable in place), Reminders (tick / quick add), Photo frame
//! (slideshow of ~/Pictures + the system pictures), System (CPU / memory /
//! uptime) and Disk (system-disk usage).
//!
//! * Added / removed from the desktop menu's "Widgets ›" submenu; each has its
//!   own menu (size, style, open the app, remove). Dragged by their body with
//!   snapping to a grid, to the screen edges and to the other widgets.
//! * Placement (logical px), size, style and the featured note are stored by
//!   the desktop agent (`DCONF_WIDGETS`, one "kind x y size style [note-id]"
//!   line per widget).
//! * The compositor may not read the user's files, so PIM data comes from the
//!   agent (`desktop/src/widgetfeed.rs`): a text feed (`DCONF_FEED_*`) that it
//!   republishes only when a store changed (cheap generation polls), and the
//!   photo-frame picture decoded at widget size in the agent's shared memory
//!   (`DCONF_PHOTO`). Edits go back as `DOP_NOTE_EDIT` / `DOP_REMINDER_*`.
//! * Repaints are per widget and only on change: a second for the analog
//!   clock's seconds hand, a minute for everything time-based, on a new feed,
//!   every 2 s for System and 30 s for Disk.

use alloc::string::String;
use alloc::vec::Vec;

use crate::canvas::Canvas;
use crate::design::color as dc;
use crate::pim;
use crate::sys::KeyEvent;
use crate::widget::line_edit::{EditColors, EditResult, LineEdit};
use crate::widget::Rect;
use crate::wsproto as ws;

use super::clock::{civil_from_days, days_in_month, icos, isin, line, weekday};
use super::desktop::DeskDrag;
use super::render::{num, text_px_at};
use super::shell_ext::ellipsize_px;
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WKind {
    Clock,
    Calendar,
    System,
    Notes,
    Reminders,
    Photo,
    Disk,
}

/// Menu order.
const KINDS: [WKind; 7] = [WKind::Clock, WKind::Calendar, WKind::Notes, WKind::Reminders, WKind::Photo, WKind::System, WKind::Disk];

/// Snapping: grid step, edge margin and the gap kept between widgets (logical px).
const SNAP_GRID: i32 = 8;
const SNAP_DIST: i32 = 12;
const EDGE: i32 = 18;
const GAP: i32 = 14;
/// Text a widget edit may hold (bytes); longer notes open in the Notes app.
const NOTE_EDIT_MAX: usize = 1500;
const REMINDER_MAX: usize = 110;
/// A ticked reminder is committed to the store after this delay (ms) — the
/// strike-through plays meanwhile and a second click undoes the tick.
const REM_COMMIT_MS: i64 = 900;
/// Strike-through animation length (ms).
const STRIKE_MS: i64 = 260;
/// Reminders widget style bit: list completed reminders too.
const REM_SHOW_DONE: u8 = 1;
/// Slideshow intervals offered (minutes).
const PHOTO_EVERY: [u8; 4] = [1, 5, 15, 60];

impl WKind {
    fn key(self) -> &'static str {
        match self {
            WKind::Clock => "clock",
            WKind::Calendar => "calendar",
            WKind::System => "system",
            WKind::Notes => "notes",
            WKind::Reminders => "reminders",
            WKind::Photo => "photo",
            WKind::Disk => "disk",
        }
    }
    fn from_key(k: &str) -> Option<WKind> {
        if k == "note" {
            return Some(WKind::Notes); // the old sticky note
        }
        KINDS.iter().copied().find(|w| w.key() == k)
    }
    fn label(self) -> &'static str {
        tr(match self {
            WKind::Clock => "widget.kind_clock",
            WKind::Calendar => "widget.kind_calendar",
            WKind::System => "widget.kind_system",
            WKind::Notes => "widget.kind_notes",
            WKind::Reminders => "widget.kind_reminders",
            WKind::Photo => "widget.kind_photo",
            WKind::Disk => "widget.kind_disk",
        })
    }
    /// Sizes offered (0 small, 1 medium, 2 large).
    fn sizes(self) -> &'static [u8] {
        match self {
            WKind::Clock | WKind::System | WKind::Disk => &[0, 1],
            _ => &[0, 1, 2],
        }
    }
    /// Logical size.
    fn dim(self, size: u8) -> (i32, i32) {
        let s = size.min(2) as usize;
        let t: [(i32, i32); 3] = match self {
            WKind::Clock => [(150, 150), (200, 214), (200, 214)],
            WKind::Calendar => [(170, 170), (236, 330), (480, 240)],
            WKind::System => [(170, 124), (236, 164), (236, 164)],
            WKind::Notes => [(170, 170), (216, 216), (290, 300)],
            WKind::Reminders => [(170, 170), (236, 236), (236, 330)],
            WKind::Photo => [(170, 170), (300, 200), (400, 280)],
            WKind::Disk => [(170, 124), (236, 140), (236, 140)],
        };
        t[s]
    }
    /// The app a click opens.
    fn app(self) -> Option<AppKind> {
        match self {
            WKind::Clock => None,
            WKind::Calendar => Some(AppKind::Calendar),
            WKind::System => Some(AppKind::TaskManager),
            WKind::Notes => Some(AppKind::Notes),
            WKind::Reminders => Some(AppKind::Reminders),
            WKind::Photo => Some(AppKind::Photos),
            WKind::Disk => Some(AppKind::DiskUtility),
        }
    }
}

/// One placed widget; `x`, `y` in logical px (scale-independent on disk).
pub(super) struct DeskWidget {
    pub kind: WKind,
    pub x: i32,
    pub y: i32,
    /// 0 small, 1 medium, 2 large (clamped to `kind.sizes()`).
    pub size: u8,
    /// Clock: 0 analog, 1 digital. Photo: slideshow interval (minutes).
    pub style: u8,
    /// Notes: the featured note id ("" = most recent pinned / modified).
    pub note: String,
}

impl DeskWidget {
    fn new(kind: WKind, x: i32, y: i32) -> DeskWidget {
        let style = if kind == WKind::Photo { 5 } else { 0 };
        DeskWidget { kind, x, y, size: 1, style, note: String::new() }
    }
    fn dim(&self) -> (i32, i32) {
        self.kind.dim(self.size)
    }
}

#[derive(Default)]
pub(super) struct Stats {
    prev_uptime: u64,
    prev_busy: u64,
    pub cpu_pct: u32,
    pub mem_used: u64,
    pub mem_total: u64,
    pub procs: u32,
    pub uptime_s: u64,
    last_ms: i64,
    last_sec: i64,
    last_min: i64,
    last_day: i64,
}

struct NoteView {
    id: String,
    color: u8,
    pinned: bool,
    idx: usize,
    count: usize,
    /// The body was cut for the feed: edit it in the app.
    truncated: bool,
    title: String,
    body: String,
}

struct EvView {
    start: i64,
    end: i64,
    all_day: bool,
    color: u8,
    title: String,
}

struct RemView {
    id: u32,
    due: i64,
    priority: u8,
    done: bool,
    title: String,
}

/// A note in the Notes widget's list mode.
struct NoteRef {
    id: String,
    title: String,
    pinned: bool,
    color: u8,
}

enum WEdit {
    /// Editing note `id` ("" = a new note): its whole text, title line first.
    Note { id: String, ed: LineEdit },
    /// Quick-adding a reminder.
    Reminder { ed: LineEdit },
    /// Renaming reminder `id` in place.
    RemTitle { id: u32, ed: LineEdit },
}

impl WEdit {
    fn kind(&self) -> WKind {
        match self {
            WEdit::Note { .. } => WKind::Notes,
            _ => WKind::Reminders,
        }
    }
    fn ed(&mut self) -> &mut LineEdit {
        match self {
            WEdit::Note { ed, .. } | WEdit::Reminder { ed } | WEdit::RemTitle { ed, .. } => ed,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Open,
    NoteBody,
    NotePrev,
    NoteNext,
    NoteAdd,
    /// Toggle the note list.
    NoteList,
    /// Feature note `k` of the list.
    NotePick(usize),
    /// Toggle the colour swatches.
    NoteColors,
    NoteColor(u8),
    /// Toggle the checklist item on body line `k`.
    NoteCheck(usize),
    NoteDone,
    RemCheck(u32),
    RemAdd,
    RemTitle(u32),
    RemShowDone,
}

/// Runtime widget state (feed data, edits, photo, hit zones).
#[derive(Default)]
pub(super) struct WState {
    feed_buf: Vec<u8>,
    /// A feed arrived (until then: no "empty" placeholders).
    feed_ok: bool,
    note: Option<NoteView>,
    notes: Vec<NoteRef>,
    /// Notes widget: the list of notes / the colour swatches are shown.
    note_list: bool,
    note_colors: bool,
    /// Note list: first visible row, the keyboard-highlighted row, the
    /// number of rows that fit (as last drawn) and "scroll the highlighted
    /// row into view on the next draw".
    note_scroll: usize,
    note_hot: Option<usize>,
    note_rows: usize,
    note_reveal: bool,
    events: Vec<EvView>,
    rems: Vec<RemView>,
    rem_open: u32,
    /// Reminders (un)ticked here: (id, done, when) — committed to the store
    /// after `REM_COMMIT_MS` (a second click within it undoes the tick).
    pending: Vec<(u32, bool, i64)>,
    edit: Option<WEdit>,
    /// The active editor's text rect as last drawn (physical px).
    edit_rect: Option<Rect>,
    /// A click that opened the editor: place the caret there once laid out.
    edit_click: Option<(i32, i32)>,
    /// The photo-frame picture (w, h, pixels with rounded-corner alpha).
    photo: Option<(u32, u32, Vec<u32>)>,
    photo_none: bool,
    /// System disk (total, used) bytes.
    disk: Option<(u64, u64)>,
    disk_ms: i64,
    /// Clickable zones, physical px, recorded while drawing.
    hits: Vec<(WKind, Rect, Hit)>,
    /// The last DOP_FEED_CONF sent (to send only changes).
    conf_sent: String,
    /// Widgets to repaint on the next tick (typing).
    dirty: Option<Rect>,
}

fn card_colors() -> (u32, u32, u32) {
    // (card ARGB, ink, muted)
    if palette::is_dark() {
        (0xD8_23262F, 0xF0F1F6, 0xA3A7BA)
    } else {
        (0xDC_FFFFFF, 0x1E2030, 0x6B6F84)
    }
}

/// Note paper / ink / muted ink for colour `c`.
fn note_colors(c: u8) -> (u32, u32, u32) {
    let dark = palette::is_dark();
    let paper = pim::notes::paper(c, dark);
    if dark {
        (paper, 0xF3EEDC, 0xB9B29A)
    } else {
        (paper, 0x3A3320, 0x8A7F5C)
    }
}

/// Greedy word wrap (long words break anywhere); at most `max` lines, the
/// last one ellipsized when text remains. `tail` keeps the LAST lines instead
/// (an editor showing its end).
fn wrap(canvas: &mut Canvas, text: &str, px: u32, maxw: i32, max: usize, tail: bool) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for para in text.split('\n') {
        let mut cur = String::new();
        for word in para.split(' ') {
            let cand = if cur.is_empty() { String::from(word) } else { alloc::format!("{} {}", cur, word) };
            if canvas.measure_text_px(&cand, px) <= maxw {
                cur = cand;
                continue;
            }
            if !cur.is_empty() {
                lines.push(core::mem::take(&mut cur));
            }
            // The word alone may still be too wide: hard-break it.
            for ch in word.chars() {
                cur.push(ch);
                if canvas.measure_text_px(&cur, px) > maxw && cur.chars().count() > 1 {
                    cur.pop();
                    lines.push(core::mem::take(&mut cur));
                    cur.push(ch);
                }
            }
        }
        lines.push(cur);
        if !tail && lines.len() > max {
            break;
        }
    }
    if tail {
        let start = lines.len().saturating_sub(max);
        return lines.split_off(start);
    }
    if lines.len() > max {
        lines.truncate(max);
        if let Some(l) = lines.last_mut() {
            let mut s = l.clone();
            s.push_str(" …");
            *l = ellipsize_px(canvas, &s, px, maxw);
        }
    }
    lines
}

/// A chevron pointing right (`dir` = 1) or left (-1), centred on (cx, cy).
fn chevron(canvas: &mut Canvas, cx: i32, cy: i32, s: i32, dir: i32, col: u32, th: i32) {
    line(canvas, cx - dir * s / 2, cy - s, cx + dir * s / 2, cy, col, th);
    line(canvas, cx + dir * s / 2, cy, cx - dir * s / 2, cy + s, col, th);
}

fn plus(canvas: &mut Canvas, cx: i32, cy: i32, s: i32, col: u32, th: i32) {
    line(canvas, cx - s, cy, cx + s, cy, col, th);
    line(canvas, cx, cy - s, cx, cy + s, col, th);
}

/// Physical rect of a `w`×`h` box at LTR offset (`dx`, `dy`) inside `r`,
/// mirrored in RTL.
fn sub(r: Rect, dx: i32, dy: i32, w: i32, h: i32) -> Rect {
    mirror_rect(Rect::new(r.x + dx, r.y + dy, w.max(0) as u32, h.max(0) as u32), r)
}

/// Longest prefix of `s` that fits in `max` bytes (on a char boundary).
fn clip_bytes(s: &str, max: usize) -> &str {
    let mut n = s.len().min(max);
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

impl WindowManager {
    fn widget_rect(&self, i: usize) -> Rect {
        let u = ui() as i32;
        let w = &self.desk.widgets[i];
        let (ww, wh) = w.dim();
        Rect::new(w.x * u, w.y * u, (ww * u) as u32, (wh * u) as u32)
    }

    fn widget_of(&self, kind: WKind) -> Option<usize> {
        self.desk.widgets.iter().position(|w| w.kind == kind)
    }

    pub(super) fn widget_at(&self, x: i32, y: i32) -> Option<usize> {
        (0..self.desk.widgets.len()).rev().find(|&i| self.widget_rect(i).contains(x, y))
    }

    /// Damage covering widget `kind` (if shown).
    fn widget_damage(&self, kind: WKind) -> Option<Rect> {
        self.widget_of(kind).map(|i| self.widget_rect(i).expand(8 * ui() as i32))
    }

    // ── Layout / persistence ────────────────────────────────────────────────
    /// Flow `kinds` down columns from the trailing screen edge (the top right;
    /// the top LEFT in RTL, opposite the desktop icons), wrapping to a new
    /// column when one is full.
    fn widgets_flow(&mut self, kinds: &[(WKind, u8)]) {
        let u = ui() as i32;
        let lw = self.screen_w as i32 / u;
        let lh = (self.screen_h.saturating_sub(dock_band())) as i32 / u;
        let mut right = lw - EDGE;
        let mut y = EDGE;
        let mut col_w = 0;
        let old = core::mem::take(&mut self.desk.widgets);
        for &(k, size) in kinds {
            let (ww, wh) = k.dim(size);
            if y > EDGE && y + wh > lh - 8 {
                right -= col_w + GAP;
                y = EDGE;
                col_w = 0;
            }
            let mut w = old.iter().find(|w| w.kind == k).map_or_else(|| DeskWidget::new(k, 0, 0), |w| DeskWidget { note: w.note.clone(), ..DeskWidget::new(k, 0, 0) });
            if let Some(o) = old.iter().find(|o| o.kind == k) {
                w.style = o.style;
            }
            w.size = size;
            w.x = mirror_x(right - ww, ww, 0, lw);
            w.y = y;
            self.desk.widgets.push(w);
            y += wh + GAP;
            col_w = col_w.max(ww);
        }
    }

    /// Default set for a user who never configured widgets.
    fn widgets_default(&mut self) {
        self.widgets_flow(&[(WKind::Clock, 1), (WKind::Calendar, 1), (WKind::Notes, 0), (WKind::Reminders, 0)]);
    }

    /// The layout direction flipped (LTR ↔ RTL): mirror the widgets across the
    /// screen so they stay on the side opposite the desktop icons (persisted).
    pub(super) fn on_direction_changed(&mut self) {
        if self.screen_w == 0 || self.desk.widgets.is_empty() {
            return;
        }
        let lw = (self.screen_w / ui()) as i32;
        for w in self.desk.widgets.iter_mut() {
            let (ww, _) = w.kind.dim(w.size);
            w.x = lw - ww - w.x;
        }
        self.widgets_clamp();
        self.widgets_save();
    }

    pub(super) fn widgets_load(&mut self, text: &str) {
        self.desk.widgets_loaded = true;
        if text == "\0" {
            self.widgets_default();
            self.widgets_clamp();
            self.widgets_feed_conf();
            return;
        }
        self.desk.widgets.clear();
        for l in text.lines() {
            let mut it = l.splitn(6, ' ');
            let (Some(k), Some(x), Some(y)) = (it.next(), it.next(), it.next()) else { continue };
            let (Some(kind), Ok(x), Ok(y)) = (WKind::from_key(k), x.parse::<i32>(), y.parse::<i32>()) else { continue };
            if self.desk.widgets.iter().any(|w| w.kind == kind) {
                continue;
            }
            let mut w = DeskWidget::new(kind, x, y);
            if let Some(s) = it.next().and_then(|s| s.parse::<u8>().ok()) {
                w.size = if kind.sizes().contains(&s) { s } else { 1 };
            } else if k == "note" {
                w.size = 0; // the old sticky note was small
            }
            if let Some(s) = it.next().and_then(|s| s.parse::<u8>().ok()) {
                w.style = s;
            }
            w.note = String::from(it.next().unwrap_or("").trim());
            self.desk.widgets.push(w);
        }
        self.widgets_clamp();
        self.widgets_feed_conf();
    }

    pub(super) fn widgets_save(&mut self) {
        let mut s = String::new();
        for w in &self.desk.widgets {
            s.push_str(&alloc::format!("{} {} {} {} {}", w.kind.key(), w.x, w.y, w.size, w.style));
            if w.kind == WKind::Notes && !w.note.is_empty() {
                s.push(' ');
                s.push_str(&w.note);
            }
            s.push('\n');
        }
        self.desk_set_conf(ws::DCONF_WIDGETS, &s);
        self.widgets_feed_conf();
    }

    /// Keep every widget fully on screen (after a mode change / bad config).
    pub(super) fn widgets_clamp(&mut self) {
        let u = ui() as i32;
        let (lw, lh) = (self.screen_w as i32 / u, self.screen_h.saturating_sub(dock_band()) as i32 / u);
        for w in self.desk.widgets.iter_mut() {
            let (ww, wh) = w.kind.dim(w.size);
            w.x = w.x.clamp(0, (lw - ww).max(0));
            w.y = w.y.clamp(MENU_H as i32, (lh - wh).max(MENU_H as i32));
        }
    }

    /// Tell the agent which feeds the shown widgets need (only on change).
    fn widgets_feed_conf(&mut self) {
        if self.desk.agent == 0 || !self.desk.widgets_loaded {
            return;
        }
        let mut flags = String::new();
        let mut note = String::new();
        let (mut pw, mut ph, mut every) = (0i32, 0i32, 5u8);
        for (i, w) in self.desk.widgets.iter().enumerate() {
            match w.kind {
                WKind::Notes => {
                    flags.push('n');
                    note = w.note.clone();
                }
                WKind::Calendar => flags.push('c'),
                WKind::Reminders => {
                    flags.push('r');
                    if w.style & REM_SHOW_DONE != 0 {
                        flags.push('d');
                    }
                }
                WKind::Photo => {
                    let r = self.widget_rect(i);
                    (pw, ph) = (r.w as i32, r.h as i32);
                    every = w.style.max(1);
                }
                _ => {}
            }
        }
        let b = alloc::format!("{} p{}", flags, every);
        let sig = alloc::format!("{} {} {}|{}", pw, ph, b, note);
        if sig == self.desk.w.conf_sent {
            return;
        }
        self.desk.w.conf_sent = sig;
        if pw == 0 {
            self.desk.w.photo = None;
        }
        let note = String::from(clip_bytes(&note, 120));
        self.desk_send(&ws::desk_op(ws::DOP_FEED_CONF, pw as i16, ph as i16, note.as_bytes(), b.as_bytes()));
    }

    /// Move widget `i` so its top-left lands at physical (`px`, `py`),
    /// snapping to the grid, the screen edges and the other widgets' edges.
    pub(super) fn widget_move(&mut self, i: usize, px: i32, py: i32) {
        let u = ui() as i32;
        let Some(w) = self.desk.widgets.get(i) else { return };
        let (ww, wh) = w.dim();
        let (lw, lh) = (self.screen_w as i32 / u, self.screen_h.saturating_sub(dock_band()) as i32 / u);
        let (mut x, mut y) = (px / u, py / u);
        // Candidate lines: screen margins + the gap-separated edges of others.
        let mut xs = alloc::vec![EDGE, lw - EDGE - ww];
        let mut ys = alloc::vec![EDGE, lh - EDGE - wh];
        for (k, o) in self.desk.widgets.iter().enumerate() {
            if k == i {
                continue;
            }
            let (ow, oh) = o.dim();
            xs.extend_from_slice(&[o.x, o.x + ow - ww, o.x + ow + GAP, o.x - GAP - ww]);
            ys.extend_from_slice(&[o.y, o.y + oh - wh, o.y + oh + GAP, o.y - GAP - wh]);
        }
        let snap = |v: i32, c: &[i32]| -> i32 {
            match c.iter().copied().filter(|t| (t - v).abs() <= SNAP_DIST).min_by_key(|t| (t - v).abs()) {
                Some(t) => t,
                None => (v + SNAP_GRID / 2).div_euclid(SNAP_GRID) * SNAP_GRID,
            }
        };
        x = snap(x, &xs);
        y = snap(y, &ys);
        if let Some(w) = self.desk.widgets.get_mut(i) {
            w.x = x;
            w.y = y;
        }
        self.widgets_clamp();
    }

    // ── Pointer ─────────────────────────────────────────────────────────────
    /// Left press on a widget: start dragging it (a click acts on release).
    /// A press in the field being edited places the caret / selects instead.
    pub(super) fn widget_press(&mut self, mx: i32, my: i32) -> bool {
        let Some(i) = self.widget_at(mx, my) else { return false };
        if self.widget_text_at(mx, my) {
            let shift = self.kmods & sys::KMOD_SHIFT != 0;
            let now = sys::vdso_uptime_ms();
            if let Some(ed) = self.widget_editor() {
                ed.press(mx, my, shift, now);
            }
            self.desk.drag = Some(DeskDrag::Text);
            self.widget_text_dirty();
            return true;
        }
        // Bring it to the front.
        let w = self.desk.widgets.remove(i);
        self.desk.widgets.push(w);
        let i = self.desk.widgets.len() - 1;
        let r = self.widget_rect(i);
        self.desk.wpress = (mx, my);
        self.desk.drag = Some(DeskDrag::Widget { idx: i, ox: mx - r.x, oy: my - r.y });
        true
    }

    /// Widget drag ended: a click (no travel) acts on what's under the pointer.
    pub(super) fn widget_released(&mut self, i: usize, mx: i32, my: i32) {
        let (sx, sy) = self.desk.wpress;
        let clicked = (mx - sx).abs() < 5 && (my - sy).abs() < 5;
        if !clicked {
            self.widget_commit();
            self.widgets_save();
            return;
        }
        let Some(kind) = self.desk.widgets.get(i).map(|w| w.kind) else { return };
        let hit = self.desk.w.hits.iter().rev().find(|(k, r, _)| *k == kind && r.contains(sx, sy)).map(|(_, _, h)| *h);
        // Clicking an empty part of the widget being edited keeps editing.
        if self.desk.w.edit.as_ref().map(|e| e.kind()) == Some(kind) && hit.is_none() {
            return;
        }
        self.widget_commit();
        self.widget_click(kind, hit, sx, sy);
    }

    fn widget_click(&mut self, kind: WKind, hit: Option<Hit>, x: i32, y: i32) {
        self.full_redraw = true;
        if !matches!(hit, Some(Hit::NoteColors) | Some(Hit::NoteColor(_))) {
            self.desk.w.note_colors = false;
        }
        match hit {
            Some(Hit::NoteBody) => {
                self.note_begin_edit(false);
                self.desk.w.edit_click = Some((x, y));
            }
            Some(Hit::NoteAdd) => {
                self.desk.w.note_list = false;
                self.note_begin_edit(true);
            }
            Some(Hit::NotePrev) => self.note_cycle(-1),
            Some(Hit::NoteNext) => self.note_cycle(1),
            Some(Hit::NoteList) => {
                if self.desk.w.note_list {
                    self.desk.w.note_list = false;
                } else {
                    self.note_list_open();
                }
                self.play_click();
            }
            Some(Hit::NotePick(k)) => {
                self.desk.w.note_list = false;
                if let Some(id) = self.desk.w.notes.get(k).map(|n| n.id.clone()) {
                    self.note_feature(id);
                }
                self.play_click();
            }
            Some(Hit::NoteColors) => self.desk.w.note_colors = !self.desk.w.note_colors,
            Some(Hit::NoteColor(c)) => {
                self.desk.w.note_colors = false;
                self.note_set_color(c);
            }
            Some(Hit::NoteCheck(line)) => self.note_toggle_line(line),
            Some(Hit::NoteDone) => {}
            Some(Hit::RemAdd) => self.rem_begin_add(),
            Some(Hit::RemCheck(id)) => self.rem_toggle(id),
            Some(Hit::RemTitle(id)) => {
                let title = self.desk.w.rems.iter().find(|r| r.id == id).map(|r| r.title.clone());
                if let Some(t) = title {
                    self.desk.w.edit = Some(WEdit::RemTitle { id, ed: LineEdit::with_text(&t).max_bytes(REMINDER_MAX) });
                    self.desk.w.edit_rect = None;
                    self.desk.w.edit_click = Some((x, y));
                    self.desk.focus = true;
                }
            }
            Some(Hit::RemShowDone) => self.rem_toggle_show_done(),
            Some(Hit::Open) => self.widget_open(kind),
            None => {
                // Anywhere else on a widget with an app: open it (the clock
                // opens Date & Time settings).
                if kind == WKind::Clock {
                    let (w, h) = (self.screen_w, self.screen_h);
                    self.open_settings_at(settings_panel::Tab::DateTime, w, h);
                } else if kind != WKind::Notes && kind != WKind::Reminders {
                    self.widget_open(kind);
                } else if kind == WKind::Notes && !self.desk.w.note_list {
                    self.note_begin_edit(false);
                }
            }
        }
    }

    /// Open the widget's app (the Notes app on the featured note).
    fn widget_open(&mut self, kind: WKind) {
        let Some(app) = kind.app() else { return };
        let idx = Self::app_index(app);
        if kind == WKind::Notes {
            if let Some(n) = &self.desk.w.note {
                let argv = alloc::format!("/Applications/notes\0{}\0", n.id);
                self.note_launch(idx);
                if sys::spawn_ex(argv.as_bytes(), None) < 0 {
                    sys::debug(b"[compositor] failed to spawn /Applications/notes");
                }
                self.play_click();
                return;
            }
        }
        let (w, h) = (self.screen_w, self.screen_h);
        self.spawn_window_for(idx, w, h);
        self.play_click();
    }

    fn note_begin_edit(&mut self, new: bool) {
        let st = &mut self.desk.w;
        let edit = match (&st.note, new) {
            (Some(n), false) => {
                if n.truncated || n.id.len() > 120 {
                    // Too long to edit here: the Notes app takes over.
                    self.widget_open(WKind::Notes);
                    return;
                }
                let mut buf = n.title.clone();
                if !n.body.is_empty() {
                    buf.push('\n');
                    buf.push_str(&n.body);
                }
                WEdit::Note { id: n.id.clone(), ed: LineEdit::multiline(&buf).max_bytes(NOTE_EDIT_MAX) }
            }
            _ => WEdit::Note { id: String::new(), ed: LineEdit::multiline("").max_bytes(NOTE_EDIT_MAX).placeholder(tr("widget.note_edit_placeholder")) },
        };
        st.edit = Some(edit);
        st.edit_rect = None;
        st.edit_click = None;
        st.note_list = false;
        st.note_colors = false;
        self.desk.focus = true;
    }

    /// Feature the previous / next note (persisted).
    fn note_cycle(&mut self, d: i32) {
        let st = &self.desk.w;
        let n = st.notes.len();
        if n < 2 {
            return;
        }
        let cur = st.note.as_ref().and_then(|v| st.notes.iter().position(|r| r.id == v.id)).unwrap_or(0);
        let next = (cur as i32 + d).rem_euclid(n as i32) as usize;
        let id = st.notes[next].id.clone();
        self.note_feature(id);
    }

    /// Show note `id` in the Notes widget (persisted; the agent re-feeds).
    fn note_feature(&mut self, id: String) {
        if let Some(i) = self.widget_of(WKind::Notes) {
            self.desk.widgets[i].note = id;
        }
        self.widgets_save();
    }

    /// Recolour the featured note.
    fn note_set_color(&mut self, c: u8) {
        let Some(n) = &mut self.desk.w.note else { return };
        if n.id.is_empty() || n.id.len() > 120 {
            return;
        }
        n.color = c;
        let id = n.id.clone();
        if let Some(r) = self.desk.w.notes.iter_mut().find(|r| r.id == id) {
            r.color = c;
        }
        self.desk_send(&ws::desk_op(ws::DOP_NOTE_COLOR, c as i16, 0, id.as_bytes(), b""));
        self.play_click();
    }

    /// Pin / unpin the featured note.
    fn note_toggle_pin(&mut self) {
        let Some(n) = &mut self.desk.w.note else { return };
        if n.id.is_empty() || n.id.len() > 120 {
            return;
        }
        n.pinned = !n.pinned;
        let (id, pinned) = (n.id.clone(), n.pinned);
        if let Some(r) = self.desk.w.notes.iter_mut().find(|r| r.id == id) {
            r.pinned = pinned;
        }
        self.desk_send(&ws::desk_op(ws::DOP_NOTE_PIN, pinned as i16, 0, id.as_bytes(), b""));
    }

    /// Tick / untick the checklist item on body line `line` of the featured
    /// note (shown at once; the agent saves it).
    fn note_toggle_line(&mut self, line: usize) {
        let Some(n) = &mut self.desk.w.note else { return };
        if n.id.is_empty() || n.id.len() > 120 {
            return;
        }
        let mut lines: Vec<String> = n.body.split('\n').map(String::from).collect();
        let Some(l) = lines.get_mut(line) else { return };
        let Some(t) = pim::notes::toggle_todo_line(l) else { return };
        *l = t;
        n.body = lines.join("\n");
        let id = n.id.clone();
        self.desk_send(&ws::desk_op(ws::DOP_NOTE_TOGGLE, line as i16, 0, id.as_bytes(), b""));
        self.play_click();
    }

    fn rem_begin_add(&mut self) {
        self.desk.w.edit = Some(WEdit::Reminder { ed: LineEdit::new().max_bytes(REMINDER_MAX).placeholder(tr("widget.new_reminder_placeholder")) });
        self.desk.w.edit_rect = None;
        self.desk.w.edit_click = None;
        self.desk.focus = true;
    }

    /// Is reminder `id` shown as done: (done, tick time when animating).
    fn rem_state(&self, id: u32, stored: bool) -> (bool, Option<i64>) {
        match self.desk.w.pending.iter().find(|p| p.0 == id) {
            Some(&(_, d, t)) => (d, Some(t)),
            None => (stored, None),
        }
    }

    /// Click on a reminder's ring: (un)tick it. The store is written after
    /// `REM_COMMIT_MS`, so a second click in the meantime just undoes it.
    fn rem_toggle(&mut self, id: u32) {
        if id == 0 {
            return;
        }
        if let Some(p) = self.desk.w.pending.iter().position(|p| p.0 == id) {
            self.desk.w.pending.remove(p);
        } else {
            let stored = self.desk.w.rems.iter().find(|r| r.id == id).map_or(false, |r| r.done);
            self.desk.w.pending.push((id, !stored, sys::vdso_uptime_ms()));
        }
        self.play_click();
    }

    fn rem_show_done(&self) -> bool {
        self.widget_of(WKind::Reminders).map_or(false, |i| self.desk.widgets[i].style & REM_SHOW_DONE != 0)
    }

    fn rem_toggle_show_done(&mut self) {
        if let Some(i) = self.widget_of(WKind::Reminders) {
            self.desk.widgets[i].style ^= REM_SHOW_DONE;
            if self.desk.widgets[i].style & REM_SHOW_DONE == 0 {
                self.desk.w.rems.retain(|r| !r.done);
            }
            self.widgets_save();
        }
    }

    /// Commit the ticks whose grace period ran out. Returns true while any
    /// tick is still animating / pending (the widget repaints).
    fn rem_flush_pending(&mut self, now: i64) -> bool {
        if self.desk.w.pending.is_empty() {
            return false;
        }
        let mut due: Vec<(u32, bool)> = Vec::new();
        self.desk.w.pending.retain(|&(id, d, t)| {
            if now - t >= REM_COMMIT_MS {
                due.push((id, d));
                false
            } else {
                true
            }
        });
        let show_done = self.rem_show_done();
        for (id, d) in due {
            self.desk_send(&ws::desk_op(ws::DOP_REMINDER_DONE, d as i16, 0, alloc::format!("{}", id).as_bytes(), b""));
            // Optimistic until the agent's feed confirms.
            if let Some(r) = self.desk.w.rems.iter_mut().find(|r| r.id == id) {
                r.done = d;
            }
            if d && !show_done {
                self.desk.w.rems.retain(|r| r.id != id);
                self.desk.w.rem_open = self.desk.w.rem_open.saturating_sub(1);
            } else if !d {
                self.desk.w.rem_open += 1;
            }
        }
        true
    }

    /// The text editor of the widget being edited.
    pub(super) fn widget_editor(&mut self) -> Option<&mut LineEdit> {
        self.desk.w.edit.as_mut().map(|e| e.ed())
    }

    /// Is (`x`, `y`) over the text field of the widget being edited?
    pub(super) fn widget_text_at(&self, x: i32, y: i32) -> bool {
        self.desk.w.edit.is_some() && self.desk.w.edit_rect.map_or(false, |r| r.contains(x, y))
    }

    /// Repaint the widget being edited on the next tick.
    pub(super) fn widget_text_dirty(&mut self) {
        let Some(kind) = self.desk.w.edit.as_ref().map(|e| e.kind()) else { return };
        if let Some(r) = self.widget_damage(kind) {
            self.desk.w.dirty = Some(self.desk.w.dirty.map_or(r, |d| d.union(r)));
        } else {
            self.full_redraw = true;
        }
    }

    // ── Menus ───────────────────────────────────────────────────────────────
    /// The "Widgets ›" submenu: every kind with a check mark when shown.
    pub(super) fn widget_toggle_items(&self) -> Vec<MenuItem> {
        let mut v: Vec<MenuItem> = KINDS
            .iter()
            .enumerate()
            .map(|(k, kind)| {
                let on = self.desk.widgets.iter().any(|w| w.kind == *kind);
                let it = MenuItem::new(kind.label(), MenuAction::DeskWidget(k as u8));
                if on { it.hint("✓") } else { it }
            })
            .collect();
        v.push(MenuItem::sep());
        v.push(MenuItem::new(tr("widget.reset_layout"), MenuAction::DeskCmd(CMD_RESET_LAYOUT)));
        v
    }

    pub(super) fn widget_menu_items(&self, i: usize) -> Vec<MenuItem> {
        let mut v = Vec::new();
        let Some(w) = self.desk.widgets.get(i) else { return v };
        let check = |it: MenuItem, on: bool| if on { it.hint("✓") } else { it };
        if let Some(app) = w.kind.app() {
            let name = DOCK[Self::app_index(app)].name();
            v.push(MenuItem::new(&trf("widget.open_app", name), MenuAction::DeskCmd(CMD_OPEN)));
        }
        match w.kind {
            WKind::Notes => {
                v.push(MenuItem::new(tr("widget.edit_note"), MenuAction::DeskCmd(CMD_EDIT_NOTE)));
                v.push(MenuItem::new(tr("widget.new_note"), MenuAction::DeskCmd(CMD_NEW_NOTE)));
                if self.desk.w.notes.len() > 1 {
                    v.push(MenuItem::new(tr("widget.next_note"), MenuAction::DeskCmd(CMD_NEXT_NOTE)));
                    v.push(MenuItem::new(tr("widget.all_notes"), MenuAction::DeskCmd(CMD_NOTE_LIST)));
                }
                if let Some(n) = &self.desk.w.note {
                    v.push(MenuItem::new(tr(if n.pinned { "widget.unpin_note" } else { "widget.pin_note" }), MenuAction::DeskCmd(CMD_PIN_NOTE)));
                }
            }
            WKind::Reminders => {
                v.push(MenuItem::new(tr("widget.new_reminder"), MenuAction::DeskCmd(CMD_NEW_REMINDER)));
                v.push(check(MenuItem::new(tr("widget.show_completed"), MenuAction::DeskCmd(CMD_SHOW_DONE)), w.style & REM_SHOW_DONE != 0));
            }
            WKind::Clock => {
                v.push(MenuItem::sep());
                v.push(check(MenuItem::new(tr("widget.clock_analog"), MenuAction::DeskCmd(CMD_CLOCK_ANALOG)), w.style == 0));
                v.push(check(MenuItem::new(tr("widget.clock_digital"), MenuAction::DeskCmd(CMD_CLOCK_DIGITAL)), w.style == 1));
            }
            WKind::Photo => {
                v.push(MenuItem::new(tr("widget.next_photo"), MenuAction::DeskCmd(CMD_NEXT_PHOTO)));
                v.push(MenuItem::sep());
                for (k, m) in PHOTO_EVERY.iter().enumerate() {
                    let it = MenuItem::new(&trf("widget.every_n_min", &num(*m as i64)), MenuAction::DeskCmd(CMD_PHOTO_EVERY + k as u8));
                    v.push(check(it, w.style == *m));
                }
            }
            _ => {}
        }
        if w.kind.sizes().len() > 1 {
            v.push(MenuItem::sep());
            for &s in w.kind.sizes() {
                let key = ["widget.size_small", "widget.size_medium", "widget.size_large"][s as usize];
                v.push(check(MenuItem::new(tr(key), MenuAction::DeskCmd(CMD_SIZE + s)), w.size == s));
            }
        }
        v.push(MenuItem::sep());
        v.push(MenuItem::new(tr("widget.remove"), MenuAction::DeskRemoveWidget));
        v
    }

    pub(super) fn widget_menu_action(&mut self, action: MenuAction) {
        match action {
            MenuAction::DeskWidget(k) => {
                let Some(&kind) = KINDS.get(k as usize) else { return };
                if let Some(p) = self.widget_of(kind) {
                    self.desk.widgets.remove(p);
                    if self.desk.w.edit.as_ref().map(|e| e.kind()) == Some(kind) {
                        self.desk.w.edit = None;
                    }
                } else {
                    // Where the menu was opened.
                    let u = ui() as i32;
                    let c = self.desk_cell_rect(self.desk.menu_cell.0, self.desk.menu_cell.1);
                    self.desk.widgets.push(DeskWidget::new(kind, c.x / u, c.y / u));
                    self.widgets_clamp();
                }
                self.widgets_save();
            }
            MenuAction::DeskRemoveWidget => {
                if let Some(i) = self.desk.menu_widget.take() {
                    if i < self.desk.widgets.len() {
                        self.desk.widgets.remove(i);
                        self.desk.w.edit = None;
                        self.widgets_save();
                    }
                }
            }
            MenuAction::DeskCmd(c) => self.widget_cmd(c),
            _ => {}
        }
    }

    fn widget_cmd(&mut self, c: u8) {
        if c == CMD_RESET_LAYOUT {
            let kinds: Vec<(WKind, u8)> = KINDS.iter().filter_map(|k| self.desk.widgets.iter().find(|w| w.kind == *k).map(|w| (w.kind, w.size))).collect();
            self.widgets_flow(&kinds);
            self.widgets_clamp();
            self.widgets_save();
            return;
        }
        let Some(i) = self.desk.menu_widget.filter(|&i| i < self.desk.widgets.len()) else { return };
        let kind = self.desk.widgets[i].kind;
        match c {
            CMD_OPEN => self.widget_open(kind),
            CMD_EDIT_NOTE => self.note_begin_edit(false),
            CMD_NEW_NOTE => self.note_begin_edit(true),
            CMD_NEXT_NOTE => self.note_cycle(1),
            CMD_NEW_REMINDER => self.rem_begin_add(),
            CMD_SHOW_DONE => self.rem_toggle_show_done(),
            CMD_PIN_NOTE => self.note_toggle_pin(),
            CMD_NOTE_LIST => {
                self.widget_commit();
                self.note_list_open();
            }
            CMD_CLOCK_ANALOG | CMD_CLOCK_DIGITAL => {
                self.desk.widgets[i].style = (c == CMD_CLOCK_DIGITAL) as u8;
                self.widgets_save();
            }
            CMD_NEXT_PHOTO => self.desk_send(&ws::desk_op(ws::DOP_PHOTO_NEXT, 0, 0, b"", b"")),
            c if (CMD_PHOTO_EVERY..CMD_PHOTO_EVERY + PHOTO_EVERY.len() as u8).contains(&c) => {
                self.desk.widgets[i].style = PHOTO_EVERY[(c - CMD_PHOTO_EVERY) as usize];
                self.widgets_save();
            }
            c if (CMD_SIZE..CMD_SIZE + 3).contains(&c) => {
                let s = c - CMD_SIZE;
                if kind.sizes().contains(&s) {
                    // Grow away from the screen edge it hugs (RTL: the left).
                    let (ow, _) = self.desk.widgets[i].dim();
                    let (nw, _) = kind.dim(s);
                    let lw = self.screen_w as i32 / ui() as i32;
                    let w = &mut self.desk.widgets[i];
                    if w.x + ow / 2 > lw / 2 {
                        w.x -= nw - ow;
                    }
                    w.size = s;
                    self.widgets_clamp();
                    self.widgets_save();
                }
            }
            _ => {}
        }
    }

    // ── Note list (scrolling) ───────────────────────────────────────────────
    /// Show the Notes widget's list, highlighting (and scrolled to) the
    /// featured note.
    fn note_list_open(&mut self) {
        let st = &mut self.desk.w;
        st.note_list = true;
        st.note_colors = false;
        st.note_hot = st.note.as_ref().and_then(|v| st.notes.iter().position(|r| r.id == v.id)).or(if st.notes.is_empty() { None } else { Some(0) });
        st.note_reveal = true;
        self.desk.focus = true;
        self.full_redraw = true;
    }

    /// Largest first-row index of the note list.
    fn note_scroll_max(&self) -> usize {
        let st = &self.desk.w;
        st.notes.len().saturating_sub(st.note_rows.max(1))
    }

    /// Mouse wheel over the desktop at (`mx`, `my`) (physical px; `delta` >
    /// 0 = up): scrolls the Notes widget's list. True if consumed.
    pub(super) fn widget_wheel(&mut self, mx: i32, my: i32, delta: i32) -> bool {
        if !self.logged_in || !self.desk.w.note_list {
            return false;
        }
        let Some(i) = self.widget_at(mx, my) else { return false };
        if self.desk.widgets[i].kind != WKind::Notes || !self.desk.w.note_list || self.desk.w.edit.is_some() {
            return false;
        }
        let max = self.note_scroll_max() as i32;
        let ns = (self.desk.w.note_scroll as i32 - delta).clamp(0, max) as usize;
        if ns != self.desk.w.note_scroll {
            self.desk.w.note_scroll = ns;
            self.full_redraw = true;
        }
        true
    }

    /// Keys while the note list is shown: ↑/↓, PgUp/PgDn, Home/End move the
    /// highlight (scrolling it into view), Enter features it, Esc closes.
    fn note_list_key(&mut self, ev: &KeyEvent) -> bool {
        use crate::sys::{KEY_DOWN, KEY_END, KEY_ENTER, KEY_ESC, KEY_HOME, KEY_PGDN, KEY_PGUP, KEY_UP};
        let n = self.desk.w.notes.len();
        let page = self.desk.w.note_rows.max(2) as i32 - 1;
        let cur = self.desk.w.note_hot.map(|h| h as i32);
        let to = match ev.code {
            KEY_UP => cur.map_or(0, |h| h - 1),
            KEY_DOWN => cur.map_or(0, |h| h + 1),
            KEY_PGUP => cur.map_or(0, |h| h - page),
            KEY_PGDN => cur.map_or(0, |h| h + page),
            KEY_HOME => 0,
            KEY_END => n as i32 - 1,
            KEY_ENTER => {
                let id = self.desk.w.note_hot.and_then(|h| self.desk.w.notes.get(h)).map(|r| r.id.clone());
                self.desk.w.note_list = false;
                if let Some(id) = id {
                    self.note_feature(id);
                }
                self.full_redraw = true;
                return true;
            }
            KEY_ESC => {
                self.desk.w.note_list = false;
                self.full_redraw = true;
                return true;
            }
            _ => return false,
        };
        if n > 0 {
            self.desk.w.note_hot = Some(to.clamp(0, n as i32 - 1) as usize);
            self.desk.w.note_reveal = true;
            self.full_redraw = true;
        }
        true
    }

    // ── Keyboard / edits ────────────────────────────────────────────────────
    /// Typing into a note / a reminder field. Returns true if consumed.
    pub(super) fn widget_key(&mut self, ev: &KeyEvent) -> bool {
        if self.desk.w.edit.is_none() && self.desk.w.note_list && ev.down() && self.widget_of(WKind::Notes).is_some() && self.note_list_key(ev) {
            return true;
        }
        let Some(edit) = &mut self.desk.w.edit else { return false };
        let is_note = matches!(edit, WEdit::Note { .. });
        let is_add = matches!(edit, WEdit::Reminder { .. });
        match edit.ed().key_event(ev) {
            // Esc keeps a note (like clicking away) but drops a reminder edit.
            EditResult::Cancel if is_note => self.widget_commit(),
            EditResult::Cancel => {
                self.desk.w.edit = None;
                self.full_redraw = true;
            }
            EditResult::Submit => {
                self.widget_commit();
                // Quick add stays open for the next one.
                if is_add {
                    self.rem_begin_add();
                }
            }
            _ => {}
        }
        if self.desk.w.edit.is_some() {
            self.widget_text_dirty();
        } else {
            self.full_redraw = true;
        }
        true
    }

    /// Save a note being edited / add the typed reminder / rename one.
    pub(super) fn widget_commit(&mut self) {
        let Some(edit) = self.desk.w.edit.take() else { return };
        self.desk.w.edit_rect = None;
        self.desk.w.edit_click = None;
        self.full_redraw = true;
        match edit {
            WEdit::Note { id, ed } => {
                let buf = String::from(ed.value());
                let unchanged = self.desk.w.note.as_ref().map_or(false, |n| {
                    n.id == id && {
                        let mut t = n.title.clone();
                        if !n.body.is_empty() {
                            t.push('\n');
                            t.push_str(&n.body);
                        }
                        t == buf
                    }
                });
                if unchanged || (id.is_empty() && buf.trim().is_empty()) {
                    return;
                }
                // Show it right away; the agent's feed confirms.
                let (t, b) = buf.split_once('\n').unwrap_or((&buf, ""));
                if !id.is_empty() {
                    if let Some(n) = &mut self.desk.w.note {
                        n.title = String::from(t);
                        n.body = String::from(b);
                    }
                }
                // Chunks on char boundaries (DESK_OP carries ≤ 120 bytes).
                let bytes = buf.as_bytes();
                let mut off = 0;
                let mut k = 0i16;
                loop {
                    let mut end = (off + 110).min(bytes.len());
                    while !buf.is_char_boundary(end) {
                        end -= 1;
                    }
                    let last = end >= bytes.len();
                    self.desk_send(&ws::desk_op(ws::DOP_NOTE_EDIT, k, last as i16, id.as_bytes(), &bytes[off..end]));
                    if last {
                        break;
                    }
                    off = end;
                    k += 1;
                }
            }
            WEdit::Reminder { ed } => {
                let t = ed.value().trim();
                if !t.is_empty() {
                    let t = String::from(clip_bytes(t, 120));
                    self.desk.w.rems.insert(0, RemView { id: 0, due: 0, priority: 0, done: false, title: t.clone() });
                    self.desk_send(&ws::desk_op(ws::DOP_REMINDER_ADD, 0, 0, t.as_bytes(), b""));
                }
            }
            WEdit::RemTitle { id, ed } => {
                let t = String::from(clip_bytes(ed.value().trim(), 110));
                let Some(r) = self.desk.w.rems.iter_mut().find(|r| r.id == id) else { return };
                if t.is_empty() || t == r.title {
                    return;
                }
                r.title = t.clone();
                self.desk_send(&ws::desk_op(ws::DOP_REMINDER_TITLE, 0, 0, alloc::format!("{}", id).as_bytes(), t.as_bytes()));
            }
        }
    }

    pub(super) fn widget_editing(&self) -> bool {
        self.desk.w.edit.is_some()
    }

    // ── Agent data ──────────────────────────────────────────────────────────
    /// A widget DESK_CONF from the agent (feed chunks, photo). Returns true
    /// when the desktop needs repainting.
    pub(super) fn widgets_conf(&mut self, key: u8, data: &[u8]) -> bool {
        match key {
            ws::DCONF_FEED_PART => {
                if self.desk.w.feed_buf.len() < 64 * 1024 {
                    self.desk.w.feed_buf.extend_from_slice(data);
                }
                false
            }
            ws::DCONF_FEED_END => {
                let mut buf = core::mem::take(&mut self.desk.w.feed_buf);
                buf.extend_from_slice(data);
                let text = String::from_utf8_lossy(&buf).into_owned();
                self.feed_parse(&text);
                true
            }
            ws::DCONF_PHOTO => {
                self.photo_receive(core::str::from_utf8(data).unwrap_or(""));
                true
            }
            _ => false,
        }
    }

    fn feed_parse(&mut self, text: &str) {
        let st = &mut self.desk.w;
        st.feed_ok = true;
        st.note = None;
        st.notes.clear();
        st.events.clear();
        st.rems.clear();
        st.rem_open = 0;
        let mut first_body = true;
        let int = |s: Option<&&str>| s.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        for l in text.lines() {
            let f: Vec<&str> = l.split('\u{1f}').collect();
            let s = |i: usize| String::from(f.get(i).copied().unwrap_or(""));
            match f[0] {
                "N" => {
                    st.note = Some(NoteView {
                        id: s(1),
                        color: int(f.get(2)) as u8,
                        pinned: f.get(3) == Some(&"1"),
                        idx: int(f.get(4)) as usize,
                        count: int(f.get(5)) as usize,
                        truncated: f.get(6) == Some(&"1"),
                        title: String::new(),
                        body: String::new(),
                    });
                    first_body = true;
                }
                "T" => {
                    if let Some(n) = &mut st.note {
                        n.title = s(1);
                    }
                }
                "B" => {
                    if let Some(n) = &mut st.note {
                        if !first_body {
                            n.body.push('\n');
                        }
                        first_body = false;
                        n.body.push_str(f.get(1).copied().unwrap_or(""));
                    }
                }
                "I" => st.notes.push(NoteRef { id: s(1), title: s(2), pinned: f.get(3) == Some(&"1"), color: int(f.get(4)) as u8 }),
                "E" => st.events.push(EvView { start: int(f.get(1)), end: int(f.get(2)), all_day: f.get(3) == Some(&"1"), color: int(f.get(4)) as u8, title: s(5) }),
                "R" => st.rems.push(RemView { id: int(f.get(1)) as u32, due: int(f.get(2)), done: f.get(3) == Some(&"1"), priority: int(f.get(4)) as u8, title: s(5) }),
                "O" => st.rem_open = int(f.get(1)) as u32,
                _ => {}
            }
        }
        // A reminder being renamed that vanished: drop the edit.
        if let Some(WEdit::RemTitle { id, .. }) = &st.edit {
            let id = *id;
            if !st.rems.iter().any(|r| r.id == id) {
                st.edit = None;
                st.edit_rect = None;
            }
        }
        // The agent resolved which note is featured (default / renamed by a
        // title change): remember it without another round trip.
        let feat = st.note.as_ref().map(|n| n.id.clone());
        if let (Some(id), Some(i)) = (feat, self.widget_of(WKind::Notes)) {
            if self.desk.widgets[i].note != id {
                self.desk.widgets[i].note = id;
                let mut s = String::new();
                for w in &self.desk.widgets {
                    s.push_str(&alloc::format!("{} {} {} {} {}", w.kind.key(), w.x, w.y, w.size, w.style));
                    if w.kind == WKind::Notes && !w.note.is_empty() {
                        s.push(' ');
                        s.push_str(&w.note);
                    }
                    s.push('\n');
                }
                self.desk_set_conf(ws::DCONF_WIDGETS, &s);
                // Matches what the agent already has: don't echo it back.
                let old = core::mem::take(&mut self.desk.w.conf_sent);
                if let Some((head, _)) = old.split_once('|') {
                    self.desk.w.conf_sent = alloc::format!("{}|{}", head, self.desk.widgets[i].note);
                }
            }
        }
    }

    /// DCONF_PHOTO "shm_id w h seq": copy the picture out of the agent's
    /// shared buffer, rounding its corners into the alpha channel.
    fn photo_receive(&mut self, text: &str) {
        let v: Vec<u64> = text.split(' ').filter_map(|t| t.parse::<u64>().ok()).collect();
        let (id, w, h) = (v.first().copied().unwrap_or(0), v.get(1).copied().unwrap_or(0) as u32, v.get(2).copied().unwrap_or(0) as u32);
        if id == 0 || w == 0 || h == 0 {
            self.desk.w.photo = None;
            self.desk.w.photo_none = true;
            return;
        }
        let n = (w * h) as usize;
        let Some(m) = sys::shm_attach_for(id, self.desk.agent) else { return };
        if (m.size as usize) < n * 4 {
            let _ = sys::shm_detach(id);
            return;
        }
        let mut px = alloc::vec![0u32; n];
        // SAFETY: the segment maps at least `n` pixels (checked above).
        unsafe { core::ptr::copy_nonoverlapping(m.ptr as *const u32, px.as_mut_ptr(), n) };
        let _ = sys::shm_detach(id);
        // Rounded corners (anti-aliased) matching the widget card.
        let rad = (18 * ui()) as i32;
        let (wi, hi) = (w as i32, h as i32);
        for cy in 0..rad.min(hi) {
            for cx in 0..rad.min(wi) {
                let (dx, dy) = ((rad - cx) * 4 - 2, (rad - cy) * 4 - 2);
                let d2 = dx * dx + dy * dy;
                let r4 = rad * 4;
                let a = if d2 <= (r4 - 4) * (r4 - 4) {
                    255
                } else if d2 >= (r4 + 4) * (r4 + 4) {
                    0
                } else {
                    // Linear ramp across the ±1 px band around the arc.
                    let d = isqrt(d2 as u32) as i32;
                    ((r4 + 4 - d) * 255 / 8).clamp(0, 255)
                } as u32;
                for (x, y) in [(cx, cy), (wi - 1 - cx, cy), (cx, hi - 1 - cy), (wi - 1 - cx, hi - 1 - cy)] {
                    let p = &mut px[(y * wi + x) as usize];
                    *p = (*p & 0xFF_FFFF) | (a.min(*p >> 24)) << 24;
                }
            }
        }
        self.desk.w.photo = Some((w, h, px));
        self.desk.w.photo_none = false;
    }

    // ── Ticking ─────────────────────────────────────────────────────────────
    /// Per-frame: report the widgets whose content changed — the analog
    /// clock each second, time-based widgets each minute, System every 2 s,
    /// Disk every 30 s — plus keystroke repaints.
    pub(super) fn widgets_tick(&mut self) -> Option<Rect> {
        let mut dmg: Option<Rect> = self.desk.w.dirty.take();
        if !self.logged_in || self.desk.widgets.is_empty() {
            return dmg;
        }
        let now = sys::vdso_uptime_ms();
        let add = |r: Option<Rect>, d: &mut Option<Rect>| {
            if let Some(r) = r {
                *d = Some(d.map_or(r, |x| x.union(r)));
            }
        };
        // Ticked reminders: the strike-through animates, then commits.
        if self.rem_flush_pending(now) {
            add(self.widget_damage(WKind::Reminders), &mut dmg);
            add(self.widget_damage(WKind::Calendar), &mut dmg);
        }
        let sec = self.now_secs;
        if sec != self.desk.stats.last_sec {
            self.desk.stats.last_sec = sec;
            let min = sec.div_euclid(60);
            let new_min = min != self.desk.stats.last_min;
            self.desk.stats.last_min = min;
            let day = sec.div_euclid(86400);
            self.desk.stats.last_day = day;
            for i in 0..self.desk.widgets.len() {
                let w = &self.desk.widgets[i];
                let seconds_hand = w.kind == WKind::Clock && w.style == 0 && w.size >= 1;
                if seconds_hand || (new_min && matches!(w.kind, WKind::Clock | WKind::Calendar | WKind::Reminders)) {
                    add(Some(self.widget_rect(i)), &mut dmg);
                }
            }
            // UI scale / mode changes resize the photo frame: re-request.
            self.widgets_feed_conf();
        }
        if now - self.desk.stats.last_ms >= 2000 {
            if self.widget_of(WKind::System).is_some() {
                self.desk.stats.last_ms = now;
                self.refresh_stats();
                add(self.widget_damage(WKind::System), &mut dmg);
            }
        }
        if self.widget_of(WKind::Disk).is_some() && (self.desk.w.disk_ms == 0 || now - self.desk.w.disk_ms >= 30_000) {
            self.desk.w.disk_ms = now.max(1);
            let mut st = sys::StatFs::zeroed();
            let r = unsafe { sys::syscall3(sys::SYS_STATFS, &mut st as *mut sys::StatFs as u64, 0, 0) };
            let v = if r >= 0 && st.total_bytes > 0 { Some((st.total_bytes, st.used_bytes)) } else { None };
            if v != self.desk.w.disk {
                self.desk.w.disk = v;
                add(self.widget_damage(WKind::Disk), &mut dmg);
            }
        }
        dmg
    }

    fn refresh_stats(&mut self) {
        let mut si = sys::SysInfo::zeroed();
        sys::sysinfo(&mut si);
        let mut busy = 0u64;
        let mut n = 0u32;
        let mut idx = 0u64;
        loop {
            let mut p = sys::ProcInfo::zeroed();
            if sys::procinfo(idx, &mut p) <= 0 || idx > 512 {
                break;
            }
            idx += 1;
            n += 1;
            let end = p.name.iter().position(|&c| c == 0).unwrap_or(p.name.len());
            if !core::str::from_utf8(&p.name[..end]).unwrap_or("").contains("idle") {
                busy += p.cpu_ticks;
            }
        }
        let st = &mut self.desk.stats;
        let dt = si.uptime_ticks.saturating_sub(st.prev_uptime);
        if st.prev_uptime != 0 && dt > 0 {
            st.cpu_pct = ((busy.saturating_sub(st.prev_busy) * 100 / dt) as u32).min(100);
        }
        st.prev_uptime = si.uptime_ticks;
        st.prev_busy = busy;
        st.procs = n;
        st.uptime_s = si.uptime_ticks / 100;
        let mut mi = sys::MemInfo::zeroed();
        if sys::meminfo(&mut mi) >= 0 && mi.total_ram > 0 {
            st.mem_total = mi.usable.max(1);
            st.mem_used = mi.usable.saturating_sub(mi.free);
        }
    }

    // ── Drawing ─────────────────────────────────────────────────────────────
    pub(super) fn draw_widgets(&mut self, canvas: &mut Canvas) {
        for i in 0..self.desk.widgets.len() {
            let r = self.widget_rect(i);
            if !canvas.clip_intersects(r.x - 16, r.y - 16, r.w + 32, r.h + 40) {
                continue;
            }
            let u = ui() as i32;
            let kind = self.desk.widgets[i].kind;
            self.desk.w.hits.retain(|(k, _, _)| *k != kind);
            let radius = (18 * u) as u32;
            canvas.soft_shadow_round(r.x, r.y, r.w, r.h, radius, 6 * u, 14 * u, 0x30);
            let (card, _, _) = card_colors();
            match kind {
                WKind::Notes => {
                    let c = self.desk.w.note.as_ref().map_or(0, |n| n.color);
                    canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, radius, note_colors(c).0);
                }
                WKind::Photo if self.desk.w.photo.is_some() => {}
                _ => canvas.fill_round_rect_blend(r.x, r.y, r.w, r.h, radius, card),
            }
            let (size, style) = (self.desk.widgets[i].size, self.desk.widgets[i].style);
            match kind {
                WKind::Clock => self.draw_clock_widget(canvas, r, size, style),
                WKind::Calendar => self.draw_calendar_widget(canvas, r, size),
                WKind::System => self.draw_system_widget(canvas, r, size),
                WKind::Notes => self.draw_notes_widget(canvas, r, size),
                WKind::Reminders => self.draw_reminders_widget(canvas, r, size),
                WKind::Photo => self.draw_photo_widget(canvas, r),
                WKind::Disk => self.draw_disk_widget(canvas, r, size),
            }
        }
    }

    fn hit(&mut self, kind: WKind, r: Rect, h: Hit) {
        self.desk.w.hits.push((kind, r, h));
    }

    fn draw_clock_widget(&mut self, canvas: &mut Canvas, r: Rect, size: u8, style: u8) {
        let u = ui() as i32;
        let (_, ink, muted) = card_colors();
        let rem = self.now_secs.rem_euclid(86400);
        let (h, m, s) = ((rem / 3600) as i32, ((rem % 3600) / 60) as i32, (rem % 60) as i32);
        let (y, mo, d) = civil_from_days(self.now_secs.div_euclid(86400));
        let f = crate::i18n::fmt();
        let wd = f.weekday_name(weekday(y, mo, d) as u8);
        let dm = f.digits(&alloc::format!("{}", d));
        let ms = f.month_short(mo as u8);
        let date = match f.loc {
            crate::i18n::Locale::En => alloc::format!("{}, {} {}", wd, ms, dm),
            crate::i18n::Locale::Fr => alloc::format!("{} {} {}", wd, dm, ms),
            crate::i18n::Locale::Ar => alloc::format!("{}، {} {}", wd, dm, ms),
        };
        let cx = r.x + r.w as i32 / 2;
        if style == 1 {
            // Digital: the time large, the date under it.
            let t = f.time(h as u8, m as u8, self.clock_24h);
            let mut px = (if size == 0 { 34 } else { 46 } * u) as u32;
            while px > 12 && canvas.measure_text_px(&t, px) > r.w as i32 - 20 * u {
                px -= 2;
            }
            let tw = canvas.measure_text_px(&t, px);
            let ty = r.y + r.h as i32 / 2 - px as i32 * 3 / 4;
            canvas.draw_text_px(cx - tw / 2, ty, &t, ink, px);
            let dpx = (if size == 0 { 12 } else { 14 } * u) as u32;
            let date = ellipsize_px(canvas, &date, dpx, r.w as i32 - 16 * u);
            let dw = canvas.measure_text_px(&date, dpx);
            canvas.draw_text_px(cx - dw / 2, ty + px as i32 + 8 * u, &date, dc::accent(), dpx);
            return;
        }
        let small = size == 0;
        let rad = if small { (r.h as i32 / 2) - 12 * u } else { 74 * u };
        let cy = if small { r.y + r.h as i32 / 2 } else { r.y + 18 * u + rad };
        let face = if palette::is_dark() { 0x2E3240 } else { 0xFFFFFF };
        canvas.fill_circle_aa(cx, cy, rad as u32, if palette::is_dark() { 0x3A3F50 } else { 0xE3E5EE });
        canvas.fill_circle_aa(cx, cy, (rad - 2 * u) as u32, face);
        for t in 0..60 {
            let major = t % 5 == 0;
            if small && !major {
                continue;
            }
            let a = t * 6;
            let (r0, r1) = (rad - if major { 12 * u } else { 7 * u }, rad - 4 * u);
            let col = if major { ink } else { muted };
            if major {
                line(canvas, cx + r0 * isin(a) / 1000, cy - r0 * icos(a) / 1000, cx + r1 * isin(a) / 1000, cy - r1 * icos(a) / 1000, col, 2 * u);
            } else {
                canvas.line_aa(cx + r0 * isin(a) / 1000, cy - r0 * icos(a) / 1000, cx + r1 * isin(a) / 1000, cy - r1 * icos(a) / 1000, col);
            }
        }
        let ha = (h % 12) * 30 + m / 2;
        let ma = m * 6 + if small { 0 } else { s / 10 };
        line(canvas, cx, cy, cx + rad * 50 / 100 * isin(ha) / 1000, cy - rad * 50 / 100 * icos(ha) / 1000, ink, 5 * u);
        line(canvas, cx, cy, cx + rad * 76 / 100 * isin(ma) / 1000, cy - rad * 76 / 100 * icos(ma) / 1000, ink, 3 * u);
        let acc = dc::accent();
        if !small {
            let sa = s * 6;
            line(canvas, cx - rad * 14 / 100 * isin(sa) / 1000, cy + rad * 14 / 100 * icos(sa) / 1000, cx + rad * 84 / 100 * isin(sa) / 1000, cy - rad * 84 / 100 * icos(sa) / 1000, acc, u.max(1));
        }
        canvas.fill_circle_aa(cx, cy, (4 * u) as u32, acc);
        canvas.fill_circle_aa(cx, cy, (2 * u) as u32, face);
        if !small {
            let px = (13 * u) as u32;
            let tw = canvas.measure_text_px(&date, px);
            canvas.draw_text_px(cx - tw / 2, cy + rad + 8 * u, &date, muted, px);
        }
    }

    /// Agenda rows for the calendar widget: today's remaining and upcoming
    /// events, then reminders due today or overdue.
    fn agenda(&self) -> Vec<(String, String, u32, bool)> {
        // (when, title, colour, is_reminder)
        let tz = self.tz_offset_min as i64 * 60;
        let now = self.now_secs; // local
        let today = now.div_euclid(86400);
        let f = crate::i18n::fmt();
        let hm = |t: i64| {
            let r = t.rem_euclid(86400);
            f.time((r / 3600) as u8, ((r % 3600) / 60) as u8, self.clock_24h)
        };
        let mut v = Vec::new();
        for e in &self.desk.w.events {
            let (ls, le) = (e.start + tz, e.end + tz);
            if le <= now && !(e.all_day && ls.div_euclid(86400) == today) {
                continue;
            }
            let day = ls.div_euclid(86400).max(today);
            let time = if e.all_day { String::from(tr("widget.all_day")) } else if ls < now { String::from(tr("widget.now")) } else { hm(ls) };
            let when = if day == today {
                time
            } else if day == today + 1 {
                alloc::format!("{} {}", tr("widget.tomorrow"), time)
            } else {
                let (y, mo, d) = civil_from_days(day);
                alloc::format!("{} {}", f.weekday_short(weekday(y, mo, d) as u8), time)
            };
            v.push((when, e.title.clone(), pim::events::color_of(e.color), false));
        }
        for rm in &self.desk.w.rems {
            if rm.due == 0 || rm.done || self.rem_state(rm.id, false).0 {
                continue;
            }
            let l = rm.due + tz;
            if l.div_euclid(86400) > today {
                continue;
            }
            let (when, col) = if l < now { (String::from(tr("widget.overdue")), 0xE5484D) } else { (hm(l), 0xF08C2B) };
            v.push((when, rm.title.clone(), col, true));
        }
        v
    }

    /// Agenda rows in `area` (row height 22 px logical); returns rows drawn.
    fn draw_agenda(&mut self, canvas: &mut Canvas, area: Rect, rows: i32) {
        let u = ui() as i32;
        let (_, ink, muted) = card_colors();
        let items = self.agenda();
        let px = (12 * u) as u32;
        let rh = 22 * u;
        if items.is_empty() {
            if self.desk.w.feed_ok {
                text_px_at(canvas, area, area.x, area.y + 3 * u, tr("widget.no_events"), muted, px);
            }
            return;
        }
        let shown = (items.len() as i32).min(rows);
        for (k, (when, title, col, rem)) in items.iter().take(shown as usize).enumerate() {
            let y = area.y + k as i32 * rh;
            let last_more = k as i32 == rows - 1 && items.len() as i32 > rows;
            if last_more {
                let more = trf("widget.n_more", &num(items.len() as i64 - rows as i64 + 1));
                text_px_at(canvas, area, area.x, y + 3 * u, &more, muted, px);
                break;
            }
            // Colour bar (events) or ring (reminders) at the leading edge.
            let dy = y - area.y;
            let b = sub(area, 0, dy + 2 * u, 4 * u, rh - 6 * u);
            if *rem {
                let c = sub(area, 0, dy + 4 * u, 10 * u, 10 * u);
                canvas.fill_circle_aa(c.x + 5 * u, c.y + 5 * u, (5 * u) as u32, *col);
                canvas.fill_circle_aa(c.x + 5 * u, c.y + 5 * u, (3 * u) as u32, if palette::is_dark() { 0x23262F } else { 0xFFFFFF });
            } else {
                canvas.fill_round_rect_aa(b.x, b.y, b.w, b.h, (2 * u) as u32, *col);
            }
            let ww = canvas.measure_text_px(when, px).min(area.w as i32 / 2);
            let when_s = ellipsize_px(canvas, when, px, ww);
            text_px_at(canvas, area, area.x + 14 * u, y + 3 * u, &when_s, muted, px);
            let tx = 14 * u + ww + 8 * u;
            let t = ellipsize_px(canvas, title, px, area.w as i32 - tx);
            text_px_at(canvas, area, area.x + tx, y + 3 * u, &t, ink, px);
        }
    }

    fn draw_calendar_widget(&mut self, canvas: &mut Canvas, r: Rect, size: u8) {
        let u = ui() as i32;
        let (_, ink, muted) = card_colors();
        let (y, mo, today) = civil_from_days(self.now_secs.div_euclid(86400));
        let pad = 16 * u;
        let f = crate::i18n::fmt();
        self.hit(WKind::Calendar, r, Hit::Open);
        if size == 0 {
            // "Today" card: weekday, big day number, then the agenda.
            let wd = f.weekday_name(weekday(y, mo, today) as u8);
            text_px_at(canvas, r, r.x + pad, r.y + 14 * u, &wd.to_uppercase(), 0xE5484D, (12 * u) as u32);
            let big = num(today as i64);
            let bpx = (40 * u) as u32;
            text_px_at(canvas, r, r.x + pad, r.y + 30 * u, &big, ink, bpx);
            let area = Rect::new(r.x + pad, r.y + 82 * u, (r.w as i32 - 2 * pad) as u32, (r.h as i32 - 90 * u) as u32);
            self.draw_agenda(canvas, area, 3);
            return;
        }
        // Month grid: left half when large (agenda on the right), else on top.
        let gw = if size == 2 { 236 * u } else { r.w as i32 };
        let g = mirror_rect(Rect::new(r.x, r.y, gw as u32, (232 * u) as u32), r);
        let title = alloc::format!("{} {}", f.month_name(mo as u8), num(y));
        text_px_at(canvas, g, g.x + pad, g.y + 14 * u, &title, ink, (16 * u) as u32);
        // Weeks start on the locale's first weekday; columns run right-to-left in RTL.
        let cell = (g.w as i32 - 2 * pad) / 7;
        let rtl = is_rtl();
        let col_x = |c: i32| g.x + pad + if rtl { 6 - c } else { c } * cell;
        let top = g.y + 46 * u;
        let px = (12 * u) as u32;
        let first_wd = f.first_weekday() as i32;
        // One style for the whole row: short names only if they ALL fit.
        let narrow = (0..7u8).any(|wd| canvas.measure_text_px(f.weekday_short(wd), px) > cell - 4);
        for k in 0..7 {
            let wd = ((first_wd + k) % 7) as u8;
            let s = if narrow { f.weekday_narrow(wd) } else { f.weekday_short(wd) };
            let tw = canvas.measure_text_px(s, px);
            canvas.draw_text_px(col_x(k) + (cell - tw) / 2, top, s, muted, px);
        }
        // Days with events get a dot.
        let tz = self.tz_offset_min as i64 * 60;
        let month_start = self.now_secs.div_euclid(86400) - (today as i64 - 1);
        let mut has_ev = [false; 32];
        for e in &self.desk.w.events {
            let d = (e.start + tz).div_euclid(86400) - month_start;
            if (0..31).contains(&d) {
                has_ev[d as usize + 1] = true;
            }
        }
        // Weekend days are dimmed (Friday + Saturday in Arabic locales).
        let weekend = |wd: i32| if f.loc == crate::i18n::Locale::Ar { wd == 5 || wd == 6 } else { wd == 0 || wd == 6 };
        let first = (weekday(y, mo, 1) as i32 - first_wd).rem_euclid(7);
        let days = days_in_month(y, mo) as i32;
        let row_h = 26 * u;
        for d in 1..=days {
            let slot = first + d - 1;
            let (c, rw) = (slot % 7, slot / 7);
            let cx = col_x(c) + cell / 2;
            let cy = top + 22 * u + rw * row_h + row_h / 2;
            let s = num(d as i64);
            let tw = canvas.measure_text_px(&s, px);
            let col = if d as u32 == today {
                canvas.fill_circle_aa(cx, cy, (11 * u) as u32, dc::accent());
                0xFFFFFF
            } else if weekend((first_wd + c) % 7) {
                muted
            } else {
                ink
            };
            canvas.draw_text_px(cx - tw / 2, cy - px as i32 / 2 - u, &s, col, px);
            if has_ev[d as usize] && d as u32 != today {
                canvas.fill_circle_aa(cx, cy + 8 * u, (u + u / 2).max(1) as u32, dc::accent());
            }
        }
        // Agenda: under the grid (medium) or beside it (large).
        let area = if size == 2 {
            let a = Rect::new(r.x + gw, r.y + 16 * u, (r.w as i32 - gw - pad) as u32, (r.h as i32 - 28 * u) as u32);
            mirror_rect(a, r)
        } else {
            let a = Rect::new(r.x + pad, r.y + 232 * u, (r.w as i32 - 2 * pad) as u32, (r.h as i32 - 240 * u) as u32);
            let dv = if palette::is_dark() { 0x30FF_FFFF } else { 0x20_1E2030 };
            canvas.fill_round_rect_blend(a.x, a.y - 8 * u, a.w, u.max(1) as u32, 0, dv);
            a
        };
        if size == 2 {
            text_px_at(canvas, area, area.x, area.y, tr("widget.up_next"), ink, (14 * u) as u32);
            let a2 = Rect::new(area.x, area.y + 28 * u, area.w, area.h.saturating_sub((28 * u) as u32));
            let rows = (a2.h as i32 / (22 * u)).max(1);
            self.draw_agenda(canvas, a2, rows);
        } else {
            let rows = (area.h as i32 / (22 * u)).max(1);
            self.draw_agenda(canvas, area, rows);
        }
    }

    fn draw_system_widget(&mut self, canvas: &mut Canvas, r: Rect, size: u8) {
        let u = ui() as i32;
        let (_, ink, muted) = card_colors();
        let pad = 16 * u;
        self.hit(WKind::System, r, Hit::Open);
        text_px_at(canvas, r, r.x + pad, r.y + 14 * u, tr("widget.system"), ink, (15 * u) as u32);
        let st = &self.desk.stats;
        let (cpu, used, total, procs, up) = (st.cpu_pct, st.mem_used, st.mem_total.max(1), st.procs, st.uptime_s);
        let px = (12 * u) as u32;
        let f = crate::i18n::fmt();
        let mem = alloc::format!("{} / {}", f.bytes(used), f.bytes(total));
        let gap = if size == 0 { 36 } else { 40 } * u;
        meter(canvas, r, pad, r.y + 44 * u, tr("widget.cpu"), &f.percent(cpu as i64), cpu as u64 * 10, cpu_color(cpu));
        meter(canvas, r, pad, r.y + 44 * u + gap, tr("settings.memory"), &mem, used * 1000 / total, 0x2EAD8C);
        if size == 0 {
            return;
        }
        let dur = if up >= 3600 {
            alloc::format!("{} {}", trf("clock.dur_h", &num((up / 3600) as i64)), trf("clock.dur_m", &num(((up % 3600) / 60) as i64)))
        } else {
            alloc::format!("{} {}", trf("clock.dur_m", &num((up / 60) as i64)), trf("clock.dur_s", &num((up % 60) as i64)))
        };
        let line = alloc::format!("{} · {}", trf("widget.up_for", &dur), trf("about.n_processes", &f.int(procs as i64)));
        let line = ellipsize_px(canvas, &line, px, r.w as i32 - 2 * pad);
        text_px_at(canvas, r, r.x + pad, r.y + 128 * u, &line, muted, px);
    }

    fn draw_disk_widget(&mut self, canvas: &mut Canvas, r: Rect, size: u8) {
        let u = ui() as i32;
        let (_, ink, muted) = card_colors();
        let pad = 16 * u;
        self.hit(WKind::Disk, r, Hit::Open);
        // Drive glyph + title.
        let g = sub(r, pad, 14 * u, 22 * u, 22 * u);
        crate::icon::draw(crate::icon::Icon::Disk, canvas, g.x, g.y, g.w as i32, 0x6B7A90);
        text_px_at(canvas, r, r.x + pad + 30 * u, r.y + 16 * u, tr("widget.disk_title"), ink, (15 * u) as u32);
        let px = (12 * u) as u32;
        let f = crate::i18n::fmt();
        let Some((total, used)) = self.desk.w.disk else {
            text_px_at(canvas, r, r.x + pad, r.y + 54 * u, tr("widget.disk_unavailable"), muted, px);
            return;
        };
        let free = total.saturating_sub(used);
        let frac = used.saturating_mul(1000) / total.max(1);
        let col = if frac > 900 { 0xE5484D } else if frac > 750 { 0xF08C2B } else { dc::accent() };
        let big = trf("widget.disk_free", &f.bytes(free));
        let bpx = (if size == 0 { 15 } else { 18 } * u) as u32;
        let big = ellipsize_px(canvas, &big, bpx, r.w as i32 - 2 * pad);
        text_px_at(canvas, r, r.x + pad, r.y + 46 * u, &big, ink, bpx);
        let by = r.y + 46 * u + bpx as i32 + 10 * u;
        bar(canvas, r, pad, by, frac, col, 8 * u);
        let detail = tr("widget.disk_used_of").replacen("{}", &f.bytes(used), 1).replacen("{}", &f.bytes(total), 1);
        let detail = ellipsize_px(canvas, &detail, px, r.w as i32 - 2 * pad);
        text_px_at(canvas, r, r.x + pad, by + 16 * u, &detail, muted, px);
    }

    fn draw_notes_widget(&mut self, canvas: &mut Canvas, r: Rect, size: u8) {
        let u = ui() as i32;
        let pad = 14 * u;
        let color = self.desk.w.note.as_ref().map_or(0, |n| n.color);
        let (_, ink, muted) = note_colors(color);
        let inkc = pim::notes::NOTE_INKS[(color as usize).min(pim::notes::NOTE_INKS.len() - 1)];
        // A strip of translucent "tape" holding the note up.
        let tw = 46 * u;
        canvas.fill_round_rect_blend(r.x + (r.w as i32 - tw) / 2, r.y - 5 * u, tw as u32, (12 * u) as u32, (2 * u) as u32, 0x50_FFFFFF);
        let tpx = (if size == 0 { 14 } else { 15 } * u) as u32;
        let bpx = (if size == 2 { 14 } else { 13 } * u) as u32;
        let btn = 22 * u;
        // Header buttons from the trailing edge: "+", the note list, the colour.
        let hb = |k: i32| sub(r, r.w as i32 - pad - btn * (k + 1) + 4 * u, 9 * u, btn, btn);
        let (add, list, colr) = (hb(0), hb(1), hb(2));
        let maxw = r.w as i32 - 2 * pad;
        let body_top = r.y + 40 * u;
        let footer = 22 * u;
        let th = (2 * u).max(1);

        // ── Editing ──
        if matches!(&self.desk.w.edit, Some(WEdit::Note { .. })) {
            let hint = ellipsize_px(canvas, tr("widget.editing"), (12 * u) as u32, maxw - btn);
            text_px_at(canvas, r, r.x + pad, r.y + 14 * u, &hint, muted, (12 * u) as u32);
            // ✓ (done) where the "+" is.
            let (cx, cy) = (add.x + btn / 2, add.y + btn / 2);
            line(canvas, cx - 5 * u, cy, cx - u, cy + 4 * u, inkc, th);
            line(canvas, cx - u, cy + 4 * u, cx + 6 * u, cy - 4 * u, inkc, th);
            let body = Rect::new(r.x + pad, body_top, maxw.max(1) as u32, (r.h as i32 - 40 * u - 12 * u).max(1) as u32);
            let click = self.desk.w.edit_click.take();
            if let Some(WEdit::Note { ed, .. }) = &mut self.desk.w.edit {
                ed.layout(canvas, body, bpx);
                if let Some((x, y)) = click {
                    ed.press_n(x, y, false, 1);
                    ed.release();
                }
                ed.draw(canvas, body, bpx, &EditColors::new(ink, muted, inkc), true);
            }
            self.desk.w.edit_rect = Some(body);
            canvas.stroke_round_rect_aa(r.x, r.y, r.w, r.h, (18 * u) as u32, dc::accent());
            self.hit(WKind::Notes, add, Hit::NoteDone);
            return;
        }

        // ── Header buttons ──
        plus(canvas, add.x + btn / 2, add.y + btn / 2, 6 * u, inkc, th);
        if self.desk.w.notes.len() > 1 || self.desk.w.note_list {
            // ≡ (list) — highlighted while the list is open.
            if self.desk.w.note_list {
                canvas.fill_round_rect_blend(list.x + 2 * u, list.y + 2 * u, (btn - 4 * u) as u32, (btn - 4 * u) as u32, (6 * u) as u32, 0x30_000000 | (inkc & 0xFF_FFFF));
            }
            for k in -1..=1 {
                let y = list.y + btn / 2 + k * 4 * u;
                canvas.fill_round_rect_aa(list.x + 6 * u, y - u / 2, (btn - 12 * u) as u32, th as u32, u as u32, inkc);
            }
            self.hit(WKind::Notes, list, Hit::NoteList);
        }
        let has_note = self.desk.w.note.is_some();
        if has_note && !self.desk.w.note_list {
            // ● (colour) — the paper colour in an ink ring.
            let (cx, cy) = (colr.x + btn / 2, colr.y + btn / 2);
            canvas.fill_circle_aa(cx, cy, (7 * u) as u32, inkc);
            canvas.fill_circle_aa(cx, cy, (5 * u) as u32, note_colors(color).0);
            self.hit(WKind::Notes, colr, Hit::NoteColors);
        }

        // ── List of notes ──
        if self.desk.w.note_list {
            self.draw_note_list(canvas, r, ink, muted, inkc);
            self.hit(WKind::Notes, add, Hit::NoteAdd);
            self.hit(WKind::Notes, list, Hit::NoteList);
            return;
        }

        let Some(n) = &self.desk.w.note else {
            if self.desk.w.feed_ok {
                let lines = wrap(canvas, tr("widget.note_placeholder"), bpx, maxw, 3, false);
                for (k, l) in lines.iter().enumerate() {
                    text_px_at(canvas, r, r.x + pad, r.y + 44 * u + k as i32 * (bpx as i32 + 5 * u), l, muted, bpx);
                }
                self.hit(WKind::Notes, r, Hit::NoteAdd);
            }
            return;
        };
        let (title, body, idx, count, pinned) = (n.title.clone(), n.body.clone(), n.idx, n.count, n.pinned);
        // Title (opens the Notes app on this note); a pin when pinned.
        let mut tx = pad;
        if pinned {
            let p = sub(r, pad, 13 * u, 12 * u, 14 * u);
            draw_pin(canvas, p.x + 6 * u, p.y + 5 * u, u, inkc);
            tx += 16 * u;
        }
        let title = if title.trim().is_empty() { String::from(tr("widget.untitled")) } else { title };
        let t = ellipsize_px(canvas, &title, tpx, r.w as i32 - tx - pad - 3 * btn);
        let tw = text_px_at(canvas, r, r.x + tx, r.y + 12 * u, &t, ink, tpx);
        // Body: paragraphs, word-wrapped; checklist items get a clickable box.
        let lh = bpx as i32 + 5 * u;
        let has_footer = count > 1;
        let avail = r.h as i32 - 40 * u - if has_footer { footer } else { 8 * u };
        let max_lines = (avail / lh).max(1) as usize;
        self.hit(WKind::Notes, Rect::new(r.x, body_top - 4 * u, r.w, avail as u32), Hit::NoteBody);
        let mut y = body_top;
        let mut used = 0usize;
        let bs = bpx as i32 - 2 * u;
        for (pi, para) in body.split('\n').enumerate() {
            if used >= max_lines {
                break;
            }
            let (kind, mlen) = pim::notes::line_kind(para);
            let indent = (para.len() - para.trim_start_matches([' ', '\t']).len()) as i32 * 4 * u;
            let (todo, bullet, text) = match kind {
                pim::notes::LineKind::Todo(d) => (Some(d), false, &para[mlen.min(para.len())..]),
                pim::notes::LineKind::Bullet => (None, true, &para[mlen.min(para.len())..]),
                pim::notes::LineKind::Plain => (None, false, para),
            };
            let lead = if todo.is_some() || bullet { bpx as i32 + 4 * u } else { 0 } + indent.min(maxw / 3);
            let wl = wrap(canvas, text, bpx, maxw - lead, max_lines - used, false);
            for (k, l) in wl.iter().enumerate() {
                if k == 0 {
                    if let Some(done) = todo {
                        let b = sub(r, pad + lead - bpx as i32 - 4 * u, y + 2 * u - r.y, bs, bs);
                        if done {
                            canvas.fill_round_rect_aa(b.x, b.y, b.w, b.h, (3 * u) as u32, inkc);
                            let (cx, cy) = (b.x + bs / 2, b.y + bs / 2);
                            line(canvas, cx - bs / 4, cy, cx - bs / 12, cy + bs / 4, 0xFFFFFF, th);
                            line(canvas, cx - bs / 12, cy + bs / 4, cx + bs / 4, cy - bs / 4, 0xFFFFFF, th);
                        } else {
                            canvas.stroke_round_rect_aa(b.x, b.y, b.w, b.h, (3 * u) as u32, muted);
                        }
                        self.hit(WKind::Notes, b.expand(4 * u), Hit::NoteCheck(pi));
                    } else if bullet {
                        let b = sub(r, pad + lead - bpx as i32 - 4 * u, y - r.y, bs, bpx as i32);
                        canvas.fill_circle_aa(b.x + bs / 2, b.y + bpx as i32 / 2 + u, (2 * u).max(1) as u32, inkc);
                    }
                }
                let col = if todo == Some(true) { muted } else { ink };
                let w = text_px_at(canvas, r, r.x + pad + lead, y, l, col, bpx);
                if todo == Some(true) && w > 0 {
                    let sx = if is_rtl() { r.x + r.w as i32 - pad - lead - w } else { r.x + pad + lead };
                    canvas.fill_rect(sx, y + bpx as i32 / 2 + u, w as u32, u.max(1) as u32, muted);
                }
                y += lh;
                used += 1;
            }
        }
        // Footer: ‹ 2/5 › to cycle notes.
        if has_footer {
            let fy = r.y + r.h as i32 - footer - 2 * u;
            let label = alloc::format!("{}/{}", num(idx as i64 + 1), num(count as i64));
            let fpx = (11 * u) as u32;
            let lw = canvas.measure_text_px(&label, fpx);
            let cx = r.x + r.w as i32 / 2;
            canvas.draw_text_px(cx - lw / 2, fy + 4 * u, &label, muted, fpx);
            let fwd = if is_rtl() { -1 } else { 1 };
            let (pr, nx) = (cx - fwd * (lw / 2 + 16 * u), cx + fwd * (lw / 2 + 16 * u));
            chevron(canvas, pr, fy + 10 * u, 4 * u, -fwd, ink, th);
            chevron(canvas, nx, fy + 10 * u, 4 * u, fwd, ink, th);
            let bw = 26 * u;
            self.hit(WKind::Notes, Rect::new(pr - bw / 2, fy - 2 * u, bw as u32, (footer + 2 * u) as u32), Hit::NotePrev);
            self.hit(WKind::Notes, Rect::new(nx - bw / 2, fy - 2 * u, bw as u32, (footer + 2 * u) as u32), Hit::NoteNext);
        }
        // The title opens the app; the header hits win over the body zone.
        self.hit(WKind::Notes, sub(r, tx - 4 * u, 6 * u, tw + 8 * u, 28 * u), Hit::Open);
        self.hit(WKind::Notes, add, Hit::NoteAdd);
        if self.desk.w.notes.len() > 1 {
            self.hit(WKind::Notes, list, Hit::NoteList);
        }
        self.hit(WKind::Notes, colr, Hit::NoteColors);
        // Colour swatches under the header, over the body.
        if self.desk.w.note_colors {
            let n = pim::notes::NOTE_COLORS.len() as i32;
            let sw = 22 * u;
            let pw = n * sw + 8 * u;
            let pop = sub(r, (r.w as i32 - pw) / 2, 34 * u, pw, sw + 8 * u);
            let (card, _, _) = card_colors();
            canvas.soft_shadow_round(pop.x, pop.y, pop.w, pop.h, (10 * u) as u32, 2 * u, 8 * u, 0x30);
            canvas.fill_round_rect_aa(pop.x, pop.y, pop.w, pop.h, (10 * u) as u32, card & 0xFF_FFFF);
            let dark = palette::is_dark();
            for c in 0..n {
                let k = if is_rtl() { n - 1 - c } else { c };
                let cx = pop.x + 4 * u + k * sw + sw / 2;
                let cy = pop.y + pop.h as i32 / 2;
                let ink_c = pim::notes::NOTE_INKS[c as usize];
                canvas.fill_circle_aa(cx, cy, (8 * u) as u32, ink_c);
                canvas.fill_circle_aa(cx, cy, (6 * u) as u32, pim::notes::paper(c as u8, dark));
                if c as u8 == color {
                    canvas.fill_circle_aa(cx, cy, (3 * u) as u32, ink_c);
                }
                self.hit(WKind::Notes, Rect::new(cx - sw / 2, pop.y, sw as u32, pop.h), Hit::NoteColor(c as u8));
            }
        }
    }

    /// The Notes widget's list mode: every note (colour, pin, title); a
    /// click features it.
    fn draw_note_list(&mut self, canvas: &mut Canvas, r: Rect, ink: u32, muted: u32, inkc: u32) {
        let u = ui() as i32;
        let pad = 14 * u;
        let tpx = (14 * u) as u32;
        text_px_at(canvas, r, r.x + pad, r.y + 12 * u, tr("widget.all_notes"), ink, tpx);
        let px = (13 * u) as u32;
        let rh = 26 * u;
        let top = r.y + 40 * u;
        let rows = ((r.h as i32 - 40 * u - 8 * u) / rh).max(1) as usize;
        let cur = self.desk.w.note.as_ref().map(|n| n.id.clone()).unwrap_or_default();
        let n = self.desk.w.notes.len();
        // Scroll (wheel / keyboard): keep the highlighted row in view.
        {
            let st = &mut self.desk.w;
            st.note_rows = rows;
            if let Some(h) = st.note_hot.filter(|&h| h >= n) {
                st.note_hot = if n == 0 { None } else { Some(h.min(n - 1)) };
            }
            if st.note_reveal {
                st.note_reveal = false;
                if let Some(h) = st.note_hot {
                    if h < st.note_scroll {
                        st.note_scroll = h;
                    } else if h >= st.note_scroll + rows {
                        st.note_scroll = h + 1 - rows;
                    }
                }
            }
            st.note_scroll = st.note_scroll.min(n.saturating_sub(rows));
        }
        let first = self.desk.w.note_scroll;
        let hot = self.desk.w.note_hot;
        let last = (first + rows).min(n);
        let dark = palette::is_dark();
        // A thin scroll indicator on the trailing edge when not all fit.
        let bar_w = if n > rows { 4 * u } else { 0 };
        if n > rows {
            let track_h = rows as i32 * rh - 2 * u;
            let thumb_h = (track_h * rows as i32 / n as i32).max(12 * u);
            let max = (n - rows) as i32;
            let ty = top + (track_h - thumb_h) * first as i32 / max.max(1);
            let bx = sub(r, r.w as i32 - 5 * u - bar_w, 0, bar_w, 1).x;
            canvas.fill_round_rect_blend(bx, top, bar_w as u32, track_h as u32, (2 * u) as u32, 0x18_000000 | (muted & 0xFF_FFFF));
            canvas.fill_round_rect_blend(bx, ty, bar_w as u32, thumb_h as u32, (2 * u) as u32, 0x90_000000 | (muted & 0xFF_FFFF));
        }
        for k in first..last {
            let (id, title, pinned, color) = {
                let e = &self.desk.w.notes[k];
                (e.id.clone(), e.title.clone(), e.pinned, e.color)
            };
            let y = top + (k - first) as i32 * rh;
            let row = sub(r, 6 * u, y - r.y, r.w as i32 - 12 * u - bar_w, rh - 2 * u);
            if id == cur {
                canvas.fill_round_rect_blend(row.x, row.y, row.w, row.h, (7 * u) as u32, 0x28_000000 | (inkc & 0xFF_FFFF));
            }
            if hot == Some(k) && id != cur {
                canvas.fill_round_rect_blend(row.x, row.y, row.w, row.h, (7 * u) as u32, 0x14_000000 | (inkc & 0xFF_FFFF));
            }
            if hot == Some(k) {
                canvas.stroke_round_rect_aa(row.x, row.y, row.w, row.h, (7 * u) as u32, inkc);
            }
            let d = sub(r, pad, y + rh / 2 - 5 * u - r.y, 10 * u, 10 * u);
            canvas.fill_circle_aa(d.x + 5 * u, d.y + 5 * u, (5 * u) as u32, pim::notes::NOTE_INKS[(color as usize).min(6)]);
            canvas.fill_circle_aa(d.x + 5 * u, d.y + 5 * u, (3 * u) as u32, pim::notes::paper(color, dark));
            let pin_w = if pinned { 14 * u } else { 0 };
            let title = if title.trim().is_empty() { String::from(tr("widget.untitled")) } else { title };
            let t = ellipsize_px(canvas, &title, px, r.w as i32 - 2 * pad - 18 * u - pin_w - bar_w);
            text_px_at(canvas, r, r.x + pad + 18 * u, y + (rh - px as i32) / 2 - u, &t, ink, px);
            if pinned {
                let p = sub(r, r.w as i32 - pad - 10 * u - bar_w, y + rh / 2 - 7 * u - r.y, 10 * u, 14 * u);
                draw_pin(canvas, p.x + 5 * u, p.y + 4 * u, u, muted);
            }
            self.hit(WKind::Notes, row, Hit::NotePick(k));
        }
    }

    fn draw_reminders_widget(&mut self, canvas: &mut Canvas, r: Rect, size: u8) {
        let u = ui() as i32;
        let (_, ink, muted) = card_colors();
        let pad = 14 * u;
        let acc = 0x3B82F6;
        let th = (2 * u).max(1);
        let tpx = (15 * u) as u32;
        let btn = 22 * u;
        let show_done = self.rem_show_done();
        let head = ellipsize_px(canvas, tr("app.reminders"), tpx, r.w as i32 - 2 * pad - 3 * btn);
        let tw = text_px_at(canvas, r, r.x + pad, r.y + 12 * u, &head, acc, tpx);
        self.hit(WKind::Reminders, sub(r, pad - 4 * u, 6 * u, tw + 8 * u, 28 * u), Hit::Open);
        // Trailing: "+", the show-completed toggle, the open count.
        let add = sub(r, r.w as i32 - pad - btn + 4 * u, 10 * u, btn, btn);
        plus(canvas, add.x + btn / 2, add.y + btn / 2, 6 * u, acc, th);
        let tog = sub(r, r.w as i32 - pad - 2 * btn + 4 * u, 10 * u, btn, btn);
        {
            let (cx, cy) = (tog.x + btn / 2, tog.y + btn / 2);
            let rr = (7 * u) as u32;
            if show_done {
                canvas.fill_circle_aa(cx, cy, rr, muted);
                line(canvas, cx - 3 * u, cy, cx - u, cy + 3 * u, 0xFFFFFF, th);
                line(canvas, cx - u, cy + 3 * u, cx + 3 * u, cy - 3 * u, 0xFFFFFF, th);
            } else {
                canvas.fill_circle_aa(cx, cy, rr, muted);
                canvas.fill_circle_aa(cx, cy, rr - (3 * u / 2).max(1) as u32, if palette::is_dark() { 0x2A2D37 } else { 0xFFFFFF });
                line(canvas, cx - 3 * u, cy, cx - u, cy + 3 * u, muted, u.max(1));
                line(canvas, cx - u, cy + 3 * u, cx + 3 * u, cy - 3 * u, muted, u.max(1));
            }
        }
        self.hit(WKind::Reminders, tog, Hit::RemShowDone);
        let open = self.desk.w.rem_open;
        if open > 0 {
            let c = num(open as i64);
            let cpx = (13 * u) as u32;
            let cw = canvas.measure_text_px(&c, cpx);
            let cr = sub(r, r.w as i32 - pad - 2 * btn - cw - 4 * u, 15 * u, cw, cpx as i32);
            canvas.draw_text_px(cr.x, cr.y, &c, muted, cpx);
        }
        let px = (if size == 0 { 12 } else { 13 } * u) as u32;
        let rh = if size == 0 { 24 } else { 28 } * u;
        let top = r.y + 44 * u;
        let rows = ((r.h as i32 - 44 * u - 8 * u) / rh).max(1) as usize;
        let tz = self.tz_offset_min as i64 * 60;
        let today = (self.now_secs).div_euclid(86400);
        let f = crate::i18n::fmt();
        let ring = (7 * u) as u32;
        let now_ms = sys::vdso_uptime_ms();
        let field_bg = if palette::is_dark() { 0x2A2D37 } else { 0xFFFFFF };
        let title_x = pad + 24 * u;
        let mut y = top;
        let mut used = 0usize;
        // The quick-add field.
        if matches!(&self.desk.w.edit, Some(WEdit::Reminder { .. })) {
            let c = sub(r, pad, y + rh / 2 - r.y - ring as i32, 2 * ring as i32, 2 * ring as i32);
            canvas.fill_circle_aa(c.x + ring as i32, c.y + ring as i32, ring, muted);
            canvas.fill_circle_aa(c.x + ring as i32, c.y + ring as i32, ring - u.max(1) as u32 - u as u32 / 2, field_bg);
            let fr = sub(r, title_x, y - r.y + 2 * u, r.w as i32 - title_x - pad, rh - 4 * u);
            let click = self.desk.w.edit_click.take();
            if let Some(WEdit::Reminder { ed }) = &mut self.desk.w.edit {
                ed.layout(canvas, fr, px);
                if let Some((x, yy)) = click {
                    ed.press_n(x, yy, false, 1);
                    ed.release();
                }
                ed.draw(canvas, fr, px, &EditColors::new(ink, muted, dc::accent()), true);
            }
            self.desk.w.edit_rect = Some(fr);
            canvas.fill_rect(fr.x, y + rh - 2 * u, fr.w, u.max(1) as u32, dc::accent());
            y += rh;
            used += 1;
        }
        self.hit(WKind::Reminders, add, Hit::RemAdd);
        let items: Vec<(u32, i64, u8, bool, String)> = self.desk.w.rems.iter().map(|x| (x.id, x.due, x.priority, x.done, x.title.clone())).collect();
        if items.is_empty() && used == 0 {
            if self.desk.w.feed_ok {
                let t = tr("widget.no_reminders");
                let tw = canvas.measure_text_px(t, px);
                canvas.draw_text_px(r.x + (r.w as i32 - tw) / 2, r.y + r.h as i32 / 2, t, muted, px);
            }
            return;
        }
        let editing_id = match &self.desk.w.edit {
            Some(WEdit::RemTitle { id, .. }) => Some(*id),
            _ => None,
        };
        for (id, due, prio, stored_done, title) in items.iter() {
            if used >= rows {
                break;
            }
            let (done, anim) = self.rem_state(*id, *stored_done);
            // Checkbox ring (priority colour), filled + ticked when done.
            let rc = match prio {
                3 => 0xE5484D,
                2 => 0xF08C2B,
                1 => 0x3B82F6,
                _ => muted,
            };
            let c = sub(r, pad, y + rh / 2 - r.y - ring as i32, 2 * ring as i32, 2 * ring as i32);
            let (ccx, ccy) = (c.x + ring as i32, c.y + ring as i32);
            if done {
                canvas.fill_circle_aa(ccx, ccy, ring, acc);
                line(canvas, ccx - 3 * u, ccy, ccx - u, ccy + 3 * u, 0xFFFFFF, th);
                line(canvas, ccx - u, ccy + 3 * u, ccx + 4 * u, ccy - 3 * u, 0xFFFFFF, th);
            } else {
                canvas.fill_circle_aa(ccx, ccy, ring, rc);
                canvas.fill_circle_aa(ccx, ccy, ring - (3 * u / 2).max(1) as u32, if palette::is_dark() { 0x2A2D37 } else { 0xFFFFFF });
            }
            if *id != 0 {
                self.hit(WKind::Reminders, Rect::new(c.x - 6 * u, y, (2 * ring as i32 + 12 * u) as u32, rh as u32), Hit::RemCheck(*id));
            }
            // Due chip (trailing), then the title.
            let mut chip_w = 0;
            if *due != 0 && size > 0 {
                let l = due + tz;
                let d = l.div_euclid(86400);
                let rem = l.rem_euclid(86400);
                let tm = f.time((rem / 3600) as u8, ((rem % 3600) / 60) as u8, self.clock_24h);
                let label = if d == today {
                    tm
                } else if d == today + 1 {
                    String::from(tr("widget.tomorrow"))
                } else {
                    let (_, mo, dd) = civil_from_days(d);
                    alloc::format!("{} {}", num(dd as i64), f.month_short(mo as u8))
                };
                let overdue = l < self.now_secs && !done;
                let spx = (11 * u) as u32;
                let lw = canvas.measure_text_px(&label, spx);
                let cw = lw + 12 * u;
                let ch = spx as i32 + 6 * u;
                let cr = sub(r, r.w as i32 - pad - cw, y + (rh - ch) / 2 - r.y, cw, ch);
                let tint = if done { muted } else if overdue { 0xE5484D } else if d == today { 0xF08C2B } else { acc };
                canvas.fill_round_rect_blend(cr.x, cr.y, cr.w, cr.h, (ch / 2) as u32, 0x30_000000 | tint);
                canvas.draw_text_px(cr.x + 6 * u, cr.y + 3 * u, &label, tint, spx);
                chip_w = cw + 6 * u;
            }
            let maxw = r.w as i32 - title_x - pad - chip_w;
            if editing_id == Some(*id) {
                let fr = sub(r, title_x - 3 * u, y - r.y + 2 * u, maxw + 3 * u, rh - 4 * u);
                let click = self.desk.w.edit_click.take();
                if let Some(WEdit::RemTitle { ed, .. }) = &mut self.desk.w.edit {
                    ed.layout(canvas, fr, px);
                    if let Some((x, yy)) = click {
                        ed.press_n(x, yy, false, 1);
                        ed.release();
                    }
                    ed.draw(canvas, fr, px, &EditColors::new(ink, muted, dc::accent()), true);
                }
                self.desk.w.edit_rect = Some(fr);
                canvas.fill_rect(fr.x, y + rh - 2 * u, fr.w, u.max(1) as u32, dc::accent());
            } else {
                let t = ellipsize_px(canvas, title, px, maxw);
                let tw = text_px_at(canvas, r, r.x + title_x, y + (rh - px as i32) / 2, &t, if done { muted } else { ink }, px);
                if done && tw > 0 {
                    // Strike-through, drawn growing from the leading edge right after a tick.
                    let p = anim.map_or(1000, |t0| ((now_ms - t0) * 1000 / STRIKE_MS).clamp(0, 1000));
                    let sw = (tw as i64 * p / 1000) as i32;
                    let sx = if is_rtl() { r.x + r.w as i32 - title_x - sw } else { r.x + title_x };
                    canvas.fill_rect(sx, y + rh / 2, sw.max(0) as u32, u.max(1) as u32, muted);
                }
                if *id != 0 {
                    self.hit(WKind::Reminders, sub(r, title_x - 2 * u, y - r.y, tw.max(24 * u) + 4 * u, rh), Hit::RemTitle(*id));
                }
            }
            y += rh;
            used += 1;
        }
    }

    fn draw_photo_widget(&mut self, canvas: &mut Canvas, r: Rect) {
        let u = ui() as i32;
        let (_, _, muted) = card_colors();
        self.hit(WKind::Photo, r, Hit::Open);
        if let Some((w, h, px)) = &self.desk.w.photo {
            if *w == r.w && *h == r.h {
                canvas.blit_image(r.x, r.y, *w, *h, px);
                return;
            }
            // Wrong size (being re-rendered for a new size): scale meanwhile.
            canvas.fill_round_rect_blend(r.x, r.y, r.w, r.h, (18 * u) as u32, card_colors().0);
            canvas.blit_image_fit(r.x, r.y, r.w, r.h, px, *w, *h, None);
            return;
        }
        let g = 40 * u;
        crate::icon::draw(crate::icon::Icon::Photos, canvas, r.x + (r.w as i32 - g) / 2, r.y + r.h as i32 / 2 - g, g, 0xFFFFFF);
        if self.desk.w.photo_none {
            let px = (12 * u) as u32;
            let lines = wrap(canvas, tr("widget.no_photos"), px, r.w as i32 - 28 * u, 3, false);
            for (k, l) in lines.iter().enumerate() {
                let tw = canvas.measure_text_px(l, px);
                canvas.draw_text_px(r.x + (r.w as i32 - tw) / 2, r.y + r.h as i32 / 2 + 10 * u + k as i32 * (px as i32 + 4 * u), l, muted, px);
            }
        }
    }
}

/// Menu command codes (`MenuAction::DeskCmd`) handled here.
pub(super) const CMD_OPEN: u8 = 30;
const CMD_EDIT_NOTE: u8 = 31;
const CMD_NEW_NOTE: u8 = 32;
const CMD_NEXT_NOTE: u8 = 33;
const CMD_NEW_REMINDER: u8 = 34;
const CMD_CLOCK_ANALOG: u8 = 35;
const CMD_CLOCK_DIGITAL: u8 = 36;
const CMD_NEXT_PHOTO: u8 = 37;
const CMD_RESET_LAYOUT: u8 = 38;
const CMD_SHOW_DONE: u8 = 39;
const CMD_PIN_NOTE: u8 = 47;
const CMD_NOTE_LIST: u8 = 48;
const CMD_SIZE: u8 = 40; // + 0..=2
const CMD_PHOTO_EVERY: u8 = 44; // + index into PHOTO_EVERY

fn cpu_color(p: u32) -> u32 {
    if p >= 85 {
        0xE5484D
    } else if p >= 60 {
        0xF08C2B
    } else {
        dc::accent()
    }
}

/// A progress bar across the card (fills from the leading edge).
fn bar(canvas: &mut Canvas, r: Rect, pad: i32, y: i32, frac: u64, col: u32, h: i32) {
    let u = ui() as i32;
    let bar_w = r.w as i32 - 2 * pad;
    let track = if palette::is_dark() { 0x40FF_FFFF } else { 0x26_1E2030 };
    canvas.fill_round_rect_blend(r.x + pad, y, bar_w as u32, h as u32, (h / 2) as u32, track);
    let fw = (bar_w as u64 * frac.min(1000) / 1000) as u32;
    if fw > 0 {
        let fw = fw.max(h as u32).max((6 * u) as u32);
        let fx = if is_rtl() { r.x + pad + bar_w - fw as i32 } else { r.x + pad };
        canvas.fill_round_rect_aa(fx, y, fw, h as u32, (h / 2) as u32, col);
    }
}

/// Label on the leading side, value on the trailing side, bar under them.
fn meter(canvas: &mut Canvas, r: Rect, pad: i32, y: i32, label: &str, value: &str, frac: u64, col: u32) {
    let u = ui() as i32;
    let (_, ink, muted) = card_colors();
    let px = (12 * u) as u32;
    text_px_at(canvas, r, r.x + pad, y, label, muted, px);
    let vw = canvas.measure_text_px(value, px);
    canvas.draw_text_px(mirror_x(r.x + r.w as i32 - pad - vw, vw, r.x, r.w as i32), y, value, ink, px);
    bar(canvas, r, pad, y + px as i32 + 6 * u, frac, col, 6 * u);
}

fn isqrt(n: u32) -> u32 {
    if n < 2 {
        return n;
    }
    let mut x = n;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

/// A push-pin glyph centred at (`cx`, `cy`) (head + needle), `u` = UI scale.
fn draw_pin(canvas: &mut Canvas, cx: i32, cy: i32, u: i32, col: u32) {
    canvas.fill_circle_aa(cx, cy, (4 * u) as u32, col);
    line(canvas, cx, cy + 3 * u, cx, cy + 9 * u, col, u.max(1));
}
