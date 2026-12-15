//! MikroOS Notes — plain-text notes shared with the desktop notes widget
//! (window-server client).
//!
//! Two panes: a sidebar (search field, the notes list with a "Pinned"
//! section — title, date, snippet, colour label, pin mark — and the note
//! count) and the editor (the toolkit [`TextArea`] with soft wrap and
//! per-paragraph RTL, the note's date above, word / character / to-do counts
//! below). Notes live in `~/Notes` through `mikro_gui::pim::notes` (one
//! `.txt` per note, first line = title), so they are ordinary files too.
//!
//! * Autosave ~1 s after typing stops, and on switching notes / closing.
//! * New, delete (confirmed), pin, colour label (the sticky-note palette the
//!   desktop widget uses), sort by date edited / title, search across title
//!   and body.
//! * Checklists: `[ ] ` / `[x] ` lines show as □ / ✓ boxes that toggle on a
//!   click (or Ctrl+Enter); typing `[ ] ` or `- ` at a line start turns into a
//!   box / bullet, Enter continues a list and an empty item ends it.
//! * Import a text file (dialog or drag-and-drop onto the window), export the
//!   current note through the file dialog.
//! * Live refresh: the store is polled (`notes::changed_since`) so edits made
//!   by the desktop widget, Notepad or Files show up.
//! * Follows the system theme, accent, UI scale and language (EN/FR/AR);
//!   right-to-left locales mirror the layout (the sidebar moves right).
//!
//! Shortcuts: Ctrl+N new, Ctrl+F search, Ctrl+P pin, Ctrl+Delete delete,
//! Ctrl+L checklist, Ctrl+Shift+L bulleted list, Ctrl+Enter check / uncheck,
//! Ctrl+↑ / Ctrl+↓ previous / next note, Ctrl+O import, Ctrl+E export,
//! Esc (editor) → list, plus the TextArea's editing keys.

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

// The 2× supersampled canvas is reserved at the full surface size (≤ ~22 MiB),
// plus three fonts and the notes.
pub const GUI_HEAP_SIZE: usize = 40 * 1024 * 1024;

#[path = "../../src/rt.rs"]
mod rt;

use mikro_gui::canvas;
use mikro_gui::filedialog::{self, FileDialog, Outcome};
use mikro_gui::i18n::{self, is_rtl, mirror_x, tr, trf, DateTime};
use mikro_gui::pim::notes::{self, Note};
use mikro_gui::sys;
use mikro_gui::ttf;
use mikro_gui::widget::{self, menu_style, tpx, Dialog, DrawCtx, EventCtx, Rect, EditResult, TextArea, TextAreaStyle, TextInput, Widget, WidgetEvent};
use mikro_gui::wsproto;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use canvas::Canvas;

const W: u32 = 980;
const H: u32 = 640;
const SS_CANVAS_BUDGET: u64 = 22 * 1024 * 1024;
static SS_FACTOR: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(2);
fn ss() -> i32 { SS_FACTOR.load(core::sync::atomic::Ordering::Relaxed) }
fn us() -> i32 { mikro_gui::apptheme::ui_scale() }
fn ds() -> i32 { ss() * us() }

/// Save this long after the last edit (ms).
const AUTOSAVE_MS: i64 = 1000;
/// Look for changes made elsewhere this often (ms).
const POLL_MS: i64 = 2000;
/// A status message shows this long (ms).
const STATUS_MS: i64 = 4000;

const TEXT_EXTS: &[&str] = &["txt", "md", "text", "log"];
/// List titles (the alternate face; staged with the OS image).
const TITLE_FONT: &[u8] = b"/etc/system/assets/fonts/NotoSans-Bold.ttf\0";
/// Has the □ / ✓ glyphs the UI face lacks (added to the fallback chain).
const SYMBOL_FONT: &[u8] = b"/etc/system/assets/fonts/JetBrainsMono-Regular.ttf\0";

// Editor glyphs for the text conventions (files keep `[ ] ` / `[x] ` / `- `).
use notes::{GLYPH_BULLET as BULLET, GLYPH_DONE as CHECK, GLYPH_TODO as BOX};

// ── Palette (follows the system appearance) ──────────────────────────────────
use mikro_gui::apptheme::pick;
#[allow(non_snake_case)]
fn BG() -> u32 { pick(0xFFFFFF, 0x16181F) }
#[allow(non_snake_case)]
fn SIDEBAR() -> u32 { pick(0xF4F5F8, 0x1C1E26) }
#[allow(non_snake_case)]
fn FG() -> u32 { pick(0x1B2230, 0xD7DAE4) }
#[allow(non_snake_case)]
fn MUTED() -> u32 { pick(0x6A7286, 0x9498A8) }
#[allow(non_snake_case)]
fn FAINT() -> u32 { pick(0x9CA2B1, 0x5E6272) }
#[allow(non_snake_case)]
fn ACCENT() -> u32 { mikro_gui::design::color::accent() }
#[allow(non_snake_case)]
fn DIVIDER() -> u32 { pick(0xE2E4EB, 0x2A2E3A) }
#[allow(non_snake_case)]
fn HOVER() -> u32 { pick(0xE8EAF0, 0x2A2D39) }
#[allow(non_snake_case)]
fn SEL() -> u32 { mikro_gui::design::mix(SIDEBAR(), ACCENT(), if mikro_gui::apptheme::dark() { 110 } else { 64 }) }
#[allow(non_snake_case)]
fn SEL_SOFT() -> u32 { pick(0xE1E4EB, 0x2C303C) }
#[allow(non_snake_case)]
fn DANGER() -> u32 { pick(0xC93636, 0xF0716B) }

fn toolbar_h() -> i32 { 46.max(th(14) + 30) }
fn status_h() -> i32 { 28.max(th(12) + 14) }
fn header_h() -> i32 { 34.max(th(12) + 20) }
fn search_h() -> i32 { 32.max(th(13) + 16) }
fn row_h() -> i32 { 14 + th(14) + 5 + th(12) + 14 }
fn section_h() -> i32 { 30.max(th(11) + 18) }
fn th(px: i32) -> i32 { tpx(px as u32) as i32 }
const BTN_W: i32 = 34;
const BTN_H: i32 = 30;

// ── Editor text ⇄ file text ──────────────────────────────────────────────────

fn indent_len(l: &str) -> usize {
    l.len() - l.trim_start_matches([' ', '\t']).len()
}

use notes::{disp_marker, from_display, to_display};

/// Select `len` chars from (row, col): the TextArea has no selection setter,
/// so the caret is placed and Shift+→ fed (Shift+← on a right-to-left line).
fn select_range(area: &mut TextArea, row: usize, col: usize, len: usize) {
    area.set_caret(row, col);
    let rtl = widget::para_is_rtl(&area.lines()[row]);
    let seq: &[u8] = if rtl { b"\x1b[1;2D" } else { b"\x1b[1;2C" };
    let was = area.has_focus();
    area.set_focus(true);
    for _ in 0..len {
        for &b in seq {
            area.on_key(b);
        }
    }
    area.set_focus(was);
}

/// Replace `len` chars at (row, col) with `with` (one undo step), then put
/// the caret at (row, caret_col).
fn replace_at(area: &mut TextArea, row: usize, col: usize, len: usize, with: &str, caret_col: usize) {
    if len > 0 {
        select_range(area, row, col, len);
    } else {
        area.set_caret(row, col);
    }
    area.insert_text(with);
    area.set_caret(row, caret_col);
}

// ── Preferences ──────────────────────────────────────────────────────────────

fn prefs_path() -> Vec<u8> {
    let mut p = filedialog::home_dir();
    while p.ends_with('/') {
        p.pop();
    }
    cstr(&(p + "/.notes.conf"))
}

fn cstr(p: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(p.len() + 1);
    v.extend_from_slice(p.as_bytes());
    v.push(0);
    v
}

fn base(p: &str) -> &str {
    match p.rfind('/') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

fn tr2(key: &'static str, a: &str, b: &str) -> String {
    tr(key).replacen("{}", a, 1).replacen("{}", b, 1)
}

fn now_ms() -> i64 { sys::vdso_uptime_ms() }

// ── State ────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus { Editor, Search, List }

#[derive(Clone, Copy, PartialEq, Eq)]
enum Btn { New, Delete, Checklist, Pin, Color, Export, More }
const LEAD_BTNS: [Btn; 2] = [Btn::New, Btn::Delete];
/// From the trailing edge inwards.
const TRAIL_BTNS: [Btn; 5] = [Btn::More, Btn::Export, Btn::Color, Btn::Pin, Btn::Checklist];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Popup { None, More, Color }

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit { None, Btn(Btn), Search, Row(usize), Editor, Swatch(u8), Menu(i32) }

#[derive(Clone, Copy, PartialEq, Eq)]
enum Act { New, Delete, Pin, Checklist, Bullets, ToggleDone, SortDate, SortTitle, Import, Export }

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowKind { Header(&'static str), Note(usize), Draft }

#[derive(Clone, Copy)]
struct RowGeo { kind: RowKind, y: i32, h: i32 }

/// Repaint scope.
const DMG_NONE: u8 = 0;
const DMG_EDITOR: u8 = 1;
const DMG_ALL: u8 = 2;

struct State {
    notes: Vec<Note>,
    /// Indices into `notes` matching the search.
    view: Vec<usize>,
    query: String,
    /// The note in the editor (`id` "" = a draft not saved yet). Its text
    /// lives in `area` (display form) while it is open.
    cur: Note,
    area: Box<TextArea>,
    search: Box<TextInput>,
    focus: Focus,
    list_scroll: i32,
    by_title: bool,
    gen: u64,
    last_poll: i64,
    /// Uptime of the last edit not yet saved (0 = none).
    edit_at: i64,
    popup: Popup,
    popup_hover: i32,
    more_w: i32,
    confirm: Box<Dialog>,
    dialog: Option<FileDialog>,
    hover: Hit,
    /// A click landed on a checkbox glyph: toggle it on release.
    press_box: Option<(usize, usize)>,
    status: Option<(&'static str, Option<String>)>,
    status_until: i64,
    vw: i32,
    vh: i32,
    tz_min: i32,
    h24: bool,
    want_exit: bool,
    /// Modifiers from the last key event (Shift+click extends a selection).
    mods: u8,
}

impl State {
    // ── Geometry (logical px; computed LTR, mirrored for RTL) ──
    fn sb_w(&self) -> i32 {
        if self.vw < 600 { self.vw * 2 / 5 } else { (self.vw * 30 / 100).clamp(240, 330) }
    }
    fn mirror(&self, r: Rect) -> Rect {
        Rect::new(mirror_x(r.x, r.w as i32, 0, self.vw), r.y, r.w, r.h)
    }
    fn sidebar(&self) -> Rect {
        self.mirror(Rect::new(0, 0, self.sb_w() as u32, self.vh as u32))
    }
    fn pane(&self) -> Rect {
        let sb = self.sb_w();
        self.mirror(Rect::new(sb, 0, (self.vw - sb).max(1) as u32, self.vh as u32))
    }
    fn search_rect(&self) -> Rect {
        let sb = self.sb_w();
        self.mirror(Rect::new(12, toolbar_h() + 2, (sb - 24).max(20) as u32, search_h() as u32))
    }
    fn list_rect(&self) -> Rect {
        let s = self.search_rect();
        let top = s.y + s.h as i32 + 8;
        let sb = self.sidebar();
        Rect::new(sb.x, top, sb.w, (self.vh - status_h() - top).max(1) as u32)
    }
    fn area_rect(&self) -> Rect {
        let p = self.pane();
        let top = toolbar_h() + header_h();
        Rect::new(p.x + 14, top, (p.w as i32 - 28).max(1) as u32, (self.vh - top - status_h()).max(1) as u32)
    }
    fn btn_rect(&self, b: Btn) -> Rect {
        let y = (toolbar_h() - BTN_H) / 2;
        let x = if let Some(i) = LEAD_BTNS.iter().position(|&x| x == b) {
            12 + i as i32 * (BTN_W + 4)
        } else {
            let i = TRAIL_BTNS.iter().position(|&x| x == b).unwrap_or(0) as i32;
            self.vw - 12 - BTN_W - i * (BTN_W + 4)
        };
        self.mirror(Rect::new(x, y, BTN_W as u32, BTN_H as u32))
    }
    /// A popup card under button `b`, aligned to its trailing edge.
    fn popup_at(&self, b: Btn, w: i32, h: i32) -> Rect {
        let br = self.btn_rect(b);
        let x = if is_rtl() { br.x } else { br.x + br.w as i32 - w };
        Rect::new(x.clamp(4, (self.vw - w - 4).max(4)), br.y + br.h as i32 + 4, w as u32, h as u32)
    }
    fn more_rect(&self) -> Rect {
        let n = more_items(self);
        let h = menu_style::height_of(n.iter().map(|r| r.is_none()));
        self.popup_at(Btn::More, self.more_w, h)
    }
    fn color_rect(&self) -> Rect {
        self.popup_at(Btn::Color, 16 + notes::NOTE_COLORS.len() as i32 * 32, 48)
    }
    fn swatch_rect(&self, i: usize) -> Rect {
        let c = self.color_rect();
        let x = 8 + i as i32 * 32;
        Rect::new(mirror_x(c.x + x, 32, c.x, c.w as i32), c.y + 8, 32, 32)
    }

    /// The sidebar rows (content coordinates; the list scrolls them).
    fn rows(&self) -> Vec<RowGeo> {
        let mut v = Vec::new();
        let (rh, hh) = (row_h(), section_h());
        let mut y = 0;
        let mut push = |v: &mut Vec<RowGeo>, kind: RowKind, h: i32| {
            v.push(RowGeo { kind, y, h });
            y += h;
        };
        let pinned: Vec<usize> = self.view.iter().copied().filter(|&i| self.notes[i].pinned).collect();
        let others: Vec<usize> = self.view.iter().copied().filter(|&i| !self.notes[i].pinned).collect();
        let draft = self.cur.id.is_empty() && self.query.is_empty();
        if !pinned.is_empty() {
            push(&mut v, RowKind::Header("notes.pinned"), hh);
            for i in pinned {
                push(&mut v, RowKind::Note(i), rh);
            }
            if !others.is_empty() || draft {
                push(&mut v, RowKind::Header("notes.section_notes"), hh);
            }
        }
        if draft {
            push(&mut v, RowKind::Draft, rh);
        }
        for i in others {
            push(&mut v, RowKind::Note(i), rh);
        }
        v
    }
    fn content_h(&self) -> i32 {
        self.rows().last().map_or(0, |r| r.y + r.h) + 8
    }
    fn clamp_scroll(&mut self) {
        let max = (self.content_h() - self.list_rect().h as i32).max(0);
        self.list_scroll = self.list_scroll.clamp(0, max);
    }
    fn is_selected(&self, k: RowKind) -> bool {
        match k {
            RowKind::Note(i) => !self.cur.id.is_empty() && self.notes[i].id == self.cur.id,
            RowKind::Draft => self.cur.id.is_empty(),
            RowKind::Header(_) => false,
        }
    }
    fn ensure_selected_visible(&mut self) {
        let lr = self.list_rect();
        if let Some(r) = self.rows().into_iter().find(|r| self.is_selected(r.kind)) {
            if r.y < self.list_scroll {
                self.list_scroll = r.y;
            } else if r.y + r.h > self.list_scroll + lr.h as i32 - 8 {
                self.list_scroll = r.y + r.h - lr.h as i32 + 8;
            }
        }
        self.clamp_scroll();
    }

    fn hit(&self, mx: i32, my: i32) -> Hit {
        match self.popup {
            Popup::More => {
                let r = self.more_rect();
                if r.contains(mx, my) {
                    let items = more_items(self);
                    return Hit::Menu(menu_style::row_at_of(r, items.iter().map(|r| r.is_none()), mx, my).map_or(-1, |i| i as i32));
                }
            }
            Popup::Color => {
                for i in 0..notes::NOTE_COLORS.len() {
                    if self.swatch_rect(i).contains(mx, my) {
                        return Hit::Swatch(i as u8);
                    }
                }
                if self.color_rect().contains(mx, my) {
                    return Hit::Menu(-1);
                }
            }
            Popup::None => {}
        }
        if my < toolbar_h() {
            for b in LEAD_BTNS.iter().chain(TRAIL_BTNS.iter()) {
                if self.btn_rect(*b).contains(mx, my) {
                    return Hit::Btn(*b);
                }
            }
            return Hit::None;
        }
        if self.search_rect().contains(mx, my) {
            return Hit::Search;
        }
        let lr = self.list_rect();
        if lr.contains(mx, my) {
            let cy = my - lr.y - 4 + self.list_scroll;
            for (i, r) in self.rows().iter().enumerate() {
                if cy >= r.y && cy < r.y + r.h && !matches!(r.kind, RowKind::Header(_)) {
                    return Hit::Row(i);
                }
            }
            return Hit::None;
        }
        if self.pane().contains(mx, my) && my >= toolbar_h() + header_h() && my < self.vh - status_h() {
            return Hit::Editor;
        }
        Hit::None
    }

    // ── Status ──
    fn say(&mut self, key: &'static str, arg: Option<&str>) {
        self.status = Some((key, arg.map(String::from)));
        self.status_until = now_ms() + STATUS_MS;
    }

    // ── Dates ──
    fn local(&self, t: i64) -> DateTime {
        DateTime::from_unix(t + self.tz_min as i64 * 60)
    }
    /// List date: the time today, "Yesterday", the weekday this week, else the date.
    fn short_date(&self, t: i64) -> String {
        if t <= 0 {
            return String::new();
        }
        let off = self.tz_min as i64 * 60;
        let days = (sys::gettime() + off).div_euclid(86_400) - (t + off).div_euclid(86_400);
        let d = self.local(t);
        let f = i18n::fmt();
        match days {
            i64::MIN..=0 => f.time(d.hour, d.minute, self.h24),
            1 => String::from(tr("notes.yesterday")),
            2..=6 => String::from(f.weekday_name(d.weekday)),
            _ => f.date_short(&d),
        }
    }
    fn long_date(&self, t: i64) -> String {
        let d = self.local(if t > 0 { t } else { sys::gettime() });
        let f = i18n::fmt();
        tr2("notes.edited_at", &f.date_long(&d), &f.time(d.hour, d.minute, self.h24))
    }
    fn load_clock(&mut self) {
        let cfg = mikro_gui::desktop_config::DesktopConfig::load();
        self.tz_min = cfg.tz_offset_min;
        self.h24 = cfg.clock_24h;
    }

    // ── Store ⇄ editor ──
    fn refilter(&mut self) {
        self.query = String::from(self.search.value().trim());
        let q = self.query.clone();
        self.view = (0..self.notes.len()).filter(|&i| q.is_empty() || self.notes[i].matches(&q)).collect();
        self.clamp_scroll();
    }
    fn resort(&mut self) {
        notes::sort_notes(&mut self.notes, self.by_title);
        self.refilter();
    }
    fn editor_text(&self) -> String {
        from_display(&self.area.text())
    }
    /// The note as currently edited.
    fn current(&self) -> Note {
        let mut n = self.cur.clone();
        n.set_text(&self.editor_text());
        n
    }
    fn absorb_own_change(&mut self) {
        notes::changed_since(&mut self.gen);
        self.last_poll = now_ms();
    }
    /// Save the editor's pending changes. True when something was written.
    fn commit(&mut self) -> bool {
        self.edit_at = 0;
        if !self.area.modified {
            return false;
        }
        let mut n = self.current();
        if n.id.is_empty() && n.is_blank() {
            self.area.mark_saved();
            return false;
        }
        let old = self.cur.id.clone();
        if !notes::save(&mut n) {
            self.say("notes.save_failed", None);
            return false;
        }
        self.area.mark_saved();
        match self.notes.iter().position(|x| !old.is_empty() && x.id == old) {
            Some(i) => self.notes[i] = n.clone(),
            None => self.notes.push(n.clone()),
        }
        self.cur = n;
        self.resort();
        self.absorb_own_change();
        true
    }
    /// Leaving the current note: a saved note emptied by the user is removed.
    fn drop_if_blank(&mut self) {
        if !self.cur.id.is_empty() && self.cur.is_blank() && !self.area.modified {
            let id = self.cur.id.clone();
            notes::delete(&id);
            self.notes.retain(|n| n.id != id);
            self.cur = Note::default();
            self.refilter();
            self.absorb_own_change();
        }
    }
    /// Show note `id` (None = a new draft) without saving the current one.
    fn show(&mut self, id: Option<&str>) {
        let found = id.and_then(|id| self.notes.iter().find(|n| n.id == id).cloned());
        match found {
            Some(n) => {
                self.area.set_text(&to_display(&n.text()));
                self.cur = n;
            }
            None => {
                self.cur = Note::default();
                self.area.set_text("");
            }
        }
        self.edit_at = 0;
        self.press_box = None;
        self.ensure_selected_visible();
        save_prefs(self);
    }
    /// Switch to note `id` (None = new draft), saving the current one first.
    fn select(&mut self, id: Option<String>) {
        if id.is_some() && id.as_deref() == Some(self.cur.id.as_str()) {
            return;
        }
        self.commit();
        self.drop_if_blank();
        self.show(id.as_deref());
    }
    fn new_note(&mut self) {
        self.commit();
        self.drop_if_blank();
        if !self.query.is_empty() {
            self.search.set_text("");
            self.refilter();
        }
        self.show(None);
        self.focus_editor();
    }
    /// The store changed elsewhere: reload the list (and the open note when
    /// it has no local edits).
    fn reload(&mut self) {
        self.notes = notes::list_sorted(self.by_title);
        if !self.cur.id.is_empty() {
            match self.notes.iter().find(|n| n.id == self.cur.id).cloned() {
                Some(n) => {
                    if !self.area.modified && self.edit_at == 0 {
                        let disp = to_display(&n.text());
                        if disp != self.area.text() {
                            let (r, c) = self.area.caret();
                            self.area.set_text(&disp);
                            self.area.set_caret(r, c);
                        }
                        self.cur = n;
                    } else {
                        self.cur.pinned = n.pinned;
                        self.cur.color = n.color;
                    }
                }
                None => {
                    if self.area.modified {
                        // Deleted elsewhere while being edited: keep it as a draft.
                        self.cur.id.clear();
                    } else {
                        self.refilter();
                        let next = self.view.first().map(|&i| self.notes[i].id.clone());
                        self.show(next.as_deref());
                    }
                }
            }
        }
        self.refilter();
    }

    // ── Focus ──
    fn focus_editor(&mut self) {
        self.focus = Focus::Editor;
        self.search.set_focus(false);
        self.area.set_focus(true);
    }
    fn focus_search(&mut self) {
        self.focus = Focus::Search;
        self.area.set_focus(false);
        self.search.set_focus(true);
    }
    fn focus_list(&mut self) {
        self.focus = Focus::List;
        self.area.set_focus(false);
        self.search.set_focus(false);
    }

    /// Selectable rows in visual order.
    fn order(&self) -> Vec<Option<String>> {
        self.rows()
            .iter()
            .filter_map(|r| match r.kind {
                RowKind::Note(i) => Some(Some(self.notes[i].id.clone())),
                RowKind::Draft => Some(None),
                RowKind::Header(_) => None,
            })
            .collect()
    }
    fn step(&mut self, d: i32) {
        let order = self.order();
        if order.is_empty() {
            return;
        }
        let cur = if self.cur.id.is_empty() { None } else { Some(self.cur.id.clone()) };
        let pos = order.iter().position(|o| *o == cur);
        let next = match pos {
            Some(p) => (p as i32 + d).clamp(0, order.len() as i32 - 1) as usize,
            None => 0,
        };
        let target = order[next].clone();
        if target == cur {
            return;
        }
        self.select(target);
    }

    // ── Actions ──
    fn request_delete(&mut self) {
        if self.cur.id.is_empty() && self.current().is_blank() {
            return;
        }
        let name = match self.current().display_title() {
            t if t.is_empty() => String::from(tr("notes.new_note")),
            t => t,
        };
        self.confirm.destructive = true;
        self.confirm.open_tagged(1, &trf("notes.delete_title", &name), tr("notes.delete_body"), &[tr("notes.delete"), tr("common.cancel")]);
    }
    fn delete_current(&mut self) {
        let order = self.order();
        let me = if self.cur.id.is_empty() { None } else { Some(self.cur.id.clone()) };
        let pos = order.iter().position(|o| *o == me).unwrap_or(0);
        let next = order.get(pos + 1).or_else(|| if pos > 0 { order.get(pos - 1) } else { None }).cloned().flatten();
        if let Some(id) = me {
            notes::delete(&id);
            self.notes.retain(|n| n.id != id);
        }
        self.area.mark_saved();
        self.cur = Note::default();
        self.refilter();
        self.show(next.as_deref());
        self.absorb_own_change();
        self.say("notes.deleted", None);
    }
    fn toggle_pin(&mut self) {
        self.cur.pinned = !self.cur.pinned;
        if !self.cur.id.is_empty() {
            notes::set_pinned(&self.cur.id, self.cur.pinned);
            let (id, p) = (self.cur.id.clone(), self.cur.pinned);
            for n in self.notes.iter_mut().filter(|n| n.id == id) {
                n.pinned = p;
            }
            self.absorb_own_change();
        }
        self.resort();
        self.ensure_selected_visible();
    }
    fn set_color(&mut self, c: u8) {
        self.cur.color = c;
        if !self.cur.id.is_empty() {
            notes::set_color(&self.cur.id, c);
            let id = self.cur.id.clone();
            for n in self.notes.iter_mut().filter(|n| n.id == id) {
                n.color = c;
            }
            self.absorb_own_change();
        }
    }
    fn set_sort(&mut self, by_title: bool) {
        self.by_title = by_title;
        self.resort();
        self.ensure_selected_visible();
        save_prefs(self);
    }
    fn open_import(&mut self) {
        let mut d = FileDialog::open(&filedialog::home_dir(), TEXT_EXTS);
        d.set_title(tr("notes.import_title"));
        self.dialog = Some(d);
    }
    fn open_export(&mut self) {
        self.commit();
        let t = self.current().display_title();
        let name = notes::slug(if t.is_empty() { tr("notes.new_note") } else { t.as_str() }) + ".txt";
        let mut d = FileDialog::save("", &name, TEXT_EXTS);
        d.set_title(tr("notes.export_title"));
        self.dialog = Some(d);
    }
    fn export_to(&mut self, path: &str) {
        let mut text = self.editor_text();
        text.push('\n');
        if sys::write_file(&cstr(path), text.as_bytes()) {
            self.say("notes.exported", Some(base(path)));
        } else {
            self.say("notes.export_failed", Some(path));
        }
    }
    /// Import text files as new notes (a file already in ~/Notes is just opened).
    fn import(&mut self, paths: &[String]) {
        let dir = notes::dir() + "/";
        let mut last: Option<String> = None;
        let mut count = 0;
        for p in paths.iter().take(32) {
            if let Some(rest) = p.strip_prefix(&dir) {
                if let Some(id) = notes::id_of_file(rest) {
                    last = Some(String::from(id));
                    continue;
                }
            }
            let mut st = sys::Stat::zeroed();
            if sys::stat(&cstr(p), &mut st) < 0 || st.is_dir() || st.size > notes::MAX_NOTE_BYTES {
                self.say("notes.import_failed", Some(base(p)));
                continue;
            }
            let bytes = sys::read_file_all(&cstr(p)).unwrap_or_default();
            if bytes.iter().take(4096).any(|&b| b == 0) {
                self.say("notes.import_failed", Some(base(p)));
                continue;
            }
            let mut text = String::from_utf8_lossy(&bytes).into_owned();
            if Note::from_text(&text).is_blank() {
                let name = base(p);
                text = String::from(name.rsplit_once('.').map_or(name, |(s, _)| s));
            }
            match notes::create(&text) {
                Some(n) => {
                    last = Some(n.id.clone());
                    count += 1;
                }
                None => self.say("notes.import_failed", Some(base(p))),
            }
        }
        self.commit();
        self.drop_if_blank();
        self.notes = notes::list_sorted(self.by_title);
        self.refilter();
        self.absorb_own_change();
        if let Some(id) = last {
            if !self.query.is_empty() {
                self.search.set_text("");
                self.refilter();
            }
            self.show(Some(&id));
        }
        if count > 0 {
            self.say("notes.imported", Some(&i18n::fmt().int(count)));
        }
    }

    // ── List formatting in the editor ──
    fn edited(&mut self) {
        if self.area.modified {
            self.edit_at = now_ms();
        }
    }
    /// Ctrl+L / Ctrl+Shift+L: make the caret line a to-do item / bullet, or
    /// back to plain text.
    fn toggle_list(&mut self, todo: bool) {
        let (r, c) = self.area.caret();
        let line = self.area.lines()[r].clone();
        let want = if todo { BOX } else { BULLET };
        match disp_marker(&line) {
            Some((i, g)) => {
                let is_todo = g == BOX || g == CHECK;
                let len = if line.chars().nth(i + 1) == Some(' ') { 2 } else { 1 };
                if is_todo == todo {
                    replace_at(&mut self.area, r, i, len, "", c.saturating_sub(len).max(i));
                } else {
                    let mut s = String::new();
                    s.push(want);
                    s.push(' ');
                    replace_at(&mut self.area, r, i, len, &s, c.max(i + len) - len + 2);
                }
            }
            None => {
                let i = line[..indent_len(&line)].chars().count();
                let mut s = String::new();
                s.push(want);
                s.push(' ');
                replace_at(&mut self.area, r, i, 0, &s, c.max(i) + 2);
            }
        }
        self.edited();
    }
    /// Check / uncheck the to-do item on `row`.
    fn toggle_done(&mut self, row: usize) -> bool {
        let Some(line) = self.area.lines().get(row).cloned() else { return false };
        let Some((i, g)) = disp_marker(&line) else { return false };
        let ng = match g {
            BOX => CHECK,
            CHECK => BOX,
            _ => return false,
        };
        let (cr, cc) = self.area.caret();
        let mut b = [0u8; 4];
        replace_at(&mut self.area, row, i, 1, ng.encode_utf8(&mut b), 0);
        self.area.set_caret(cr, cc);
        self.edited();
        true
    }
    /// Enter in the editor: continue a checklist / bulleted list; an empty
    /// item ends the list. False → a plain newline.
    fn list_enter(&mut self) -> bool {
        if self.area.has_selection() {
            return false;
        }
        let (r, c) = self.area.caret();
        let line = self.area.lines()[r].clone();
        let Some((i, g)) = disp_marker(&line) else { return false };
        if c < i + 1 {
            return false;
        }
        let rest: String = line.chars().skip(i + 1).collect();
        if rest.trim().is_empty() {
            // Empty item: end the list.
            let n = line.chars().count();
            replace_at(&mut self.area, r, 0, n, "", 0);
        } else {
            let mut s = String::from("\n");
            s.push_str(&line[..indent_len(&line)]);
            s.push(if g == BULLET { BULLET } else { BOX });
            s.push(' ');
            self.area.insert_text(&s);
        }
        self.edited();
        true
    }
    /// After a typed space: `[ ] ` / `[x] ` / `- ` / `* ` at a line start
    /// become □ / ✓ / •.
    fn autoformat(&mut self) {
        let (r, c) = self.area.caret();
        let line = &self.area.lines()[r];
        let ind = line[..indent_len(line)].chars().count();
        if c <= ind {
            return;
        }
        let typed: String = line.chars().skip(ind).take(c - ind).collect();
        let g = match typed.as_str() {
            "[ ] " | "[] " => BOX,
            "[x] " | "[X] " => CHECK,
            "- " | "* " => BULLET,
            _ => return,
        };
        let mut s = String::new();
        s.push(g);
        s.push(' ');
        let n = typed.chars().count();
        replace_at(&mut self.area, r, ind, n, &s, ind + 2);
    }

    fn run(&mut self, a: Act) {
        self.popup = Popup::None;
        match a {
            Act::New => self.new_note(),
            Act::Delete => self.request_delete(),
            Act::Pin => self.toggle_pin(),
            Act::Checklist | Act::Bullets => {
                self.focus_editor();
                self.toggle_list(a == Act::Checklist);
            }
            Act::ToggleDone => {
                let r = self.area.caret().0;
                self.toggle_done(r);
            }
            Act::SortDate => self.set_sort(false),
            Act::SortTitle => self.set_sort(true),
            Act::Import => self.open_import(),
            Act::Export => self.open_export(),
        }
    }
    fn press_btn(&mut self, b: Btn) {
        match b {
            Btn::New => self.run(Act::New),
            Btn::Delete => self.run(Act::Delete),
            Btn::Checklist => self.run(Act::Checklist),
            Btn::Pin => self.run(Act::Pin),
            Btn::Export => self.run(Act::Export),
            Btn::Color => {
                self.popup = if self.popup == Popup::Color { Popup::None } else { Popup::Color };
                self.popup_hover = self.cur.color as i32;
            }
            Btn::More => {
                self.popup = if self.popup == Popup::More { Popup::None } else { Popup::More };
                self.popup_hover = -1;
            }
        }
    }
}

fn btn_label(st: &State, b: Btn) -> &'static str {
    match b {
        Btn::New => "notes.new_note",
        Btn::Delete => "notes.delete_note",
        Btn::Checklist => "notes.checklist",
        Btn::Pin => if st.cur.pinned { "notes.unpin" } else { "notes.pin" },
        Btn::Color => "notes.color",
        Btn::Export => "notes.export",
        Btn::More => "notes.more",
    }
}

// ── The "More" menu ──────────────────────────────────────────────────────────

struct MItem {
    act: Act,
    key: &'static str,
    hint: &'static str,
    check: Option<bool>,
}

fn more_items(st: &State) -> Vec<Option<MItem>> {
    let it = |act, key, hint| Some(MItem { act, key, hint, check: None });
    alloc::vec![
        Some(MItem { act: Act::SortDate, key: "notes.sort_date", hint: "", check: Some(!st.by_title) }),
        Some(MItem { act: Act::SortTitle, key: "notes.sort_title", hint: "", check: Some(st.by_title) }),
        None,
        it(Act::Checklist, "notes.checklist", "Ctrl+L"),
        it(Act::Bullets, "notes.bullets", "Ctrl+Shift+L"),
        it(Act::ToggleDone, "notes.toggle_done", "Ctrl+Enter"),
        None,
        it(Act::Pin, if st.cur.pinned { "notes.unpin" } else { "notes.pin" }, "Ctrl+P"),
        it(Act::Import, "notes.import", "Ctrl+O"),
        it(Act::Export, "notes.export", "Ctrl+E"),
        None,
        it(Act::Delete, "notes.delete_note", "Ctrl+Del"),
    ]
}

fn act_enabled(st: &State, a: Act) -> bool {
    match a {
        Act::ToggleDone => {
            let r = st.area.caret().0;
            matches!(disp_marker(&st.area.lines()[r]), Some((_, BOX | CHECK)))
        }
        Act::Delete | Act::Export => !(st.cur.id.is_empty() && st.current().is_blank()),
        _ => true,
    }
}

fn more_rows<'a>(st: &State, items: &'a [Option<MItem>]) -> Vec<menu_style::Row<'a>> {
    items
        .iter()
        .map(|r| r.as_ref().map(|m| menu_style::Item { label: tr(m.key), hint: m.hint, enabled: act_enabled(st, m.act), check: m.check }))
        .collect()
}

fn activate_menu(st: &mut State, row: i32) -> bool {
    let items = more_items(st);
    let Some(Some(m)) = usize::try_from(row).ok().and_then(|r| items.get(r)) else { return false };
    if !act_enabled(st, m.act) {
        return false;
    }
    let a = m.act;
    st.run(a);
    true
}

// ── Preferences ──────────────────────────────────────────────────────────────

fn load_prefs() -> (bool, String) {
    let mut by_title = false;
    let mut last = String::new();
    if let Some(b) = sys::read_file(&prefs_path()) {
        for line in String::from_utf8_lossy(&b).lines() {
            match line.split_once('=') {
                Some(("sort", v)) => by_title = v.trim() == "title",
                Some(("last", v)) => last = String::from(v),
                _ => {}
            }
        }
    }
    (by_title, last)
}

fn save_prefs(st: &State) {
    let s = alloc::format!("sort={}\nlast={}\n", if st.by_title { "title" } else { "date" }, st.cur.id);
    sys::write_file(&prefs_path(), s.as_bytes());
}

// ── Pen ──────────────────────────────────────────────────────────────────────

/// Scaled drawing helper; text sizes are base px, scaled by the system text size.
struct Pen<'a> { c: &'a mut Canvas, s: i32 }
impl<'a> Pen<'a> {
    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, col: u32) {
        self.c.fill_rect(x * self.s, y * self.s, (w * self.s).max(0) as u32, (h * self.s).max(0) as u32, col);
    }
    fn rr(&mut self, r: Rect, rad: i32, col: u32) {
        let s = self.s;
        self.c.fill_round_rect_aa(r.x * s, r.y * s, (r.w as i32 * s).max(0) as u32, (r.h as i32 * s).max(0) as u32, (rad * s).max(0) as u32, col);
    }
    fn circle(&mut self, cx: i32, cy: i32, r: i32, col: u32) {
        self.c.fill_circle_aa(cx * self.s, cy * self.s, (r * self.s).max(1) as u32, col);
    }
    fn dev_px(&self, px: i32) -> u32 { (tpx(px as u32) as i32 * self.s).max(1) as u32 }
    fn measure(&mut self, t: &str, px: i32) -> i32 {
        let d = self.dev_px(px);
        self.c.measure_text_px(t, d) / self.s
    }
    fn text(&mut self, x: i32, y: i32, t: &str, col: u32, px: i32) {
        let d = self.dev_px(px);
        self.c.draw_text_px(x * self.s, y * self.s, t, col, d);
    }
    /// `t` shortened with … to fit `w`.
    fn fit(&mut self, t: &str, px: i32, w: i32) -> String {
        let d = self.dev_px(px);
        widget::fit_px(self.c, t, d, w.max(0) * self.s)
    }
    /// Text at logical offset `off` from the leading edge of `[x, x+w)`
    /// (mirrored in RTL). Returns its width.
    fn lead(&mut self, x: i32, w: i32, off: i32, y: i32, t: &str, col: u32, px: i32) -> i32 {
        let tw = self.measure(t, px);
        self.text(mirror_x(x + off, tw, x, w), y, t, col, px);
        tw
    }
    fn text_c(&mut self, cx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px);
        self.text(cx - w / 2, y, t, col, px);
    }
    fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, col: u32) {
        let s = self.s;
        self.c.stroke_line_aa(x0 * s, y0 * s, x1 * s, y1 * s, (s * 3 / 2).max(1) as u32, col);
    }
}

// ── Drawing ──────────────────────────────────────────────────────────────────

fn draw_icon(p: &mut Pen, b: Btn, r: Rect, col: u32, bg: u32, st: &State) {
    let (cx, cy) = (r.x + r.w as i32 / 2, r.y + r.h as i32 / 2);
    match b {
        Btn::New => {
            // A sheet with a pencil.
            p.line(cx - 7, cy - 5, cx - 7, cy + 7, col);
            p.line(cx - 7, cy + 7, cx + 5, cy + 7, col);
            p.line(cx + 5, cy + 7, cx + 5, cy + 1, col);
            p.line(cx - 7, cy - 5, cx - 1, cy - 5, col);
            p.line(cx - 2, cy + 2, cx + 7, cy - 7, col);
            p.line(cx - 2, cy + 2, cx - 3, cy + 3, col);
        }
        Btn::Delete => {
            p.line(cx - 7, cy - 5, cx + 7, cy - 5, col);
            p.line(cx - 2, cy - 8, cx + 2, cy - 8, col);
            p.line(cx - 5, cy - 4, cx - 4, cy + 8, col);
            p.line(cx + 5, cy - 4, cx + 4, cy + 8, col);
            p.line(cx - 4, cy + 8, cx + 4, cy + 8, col);
            p.line(cx - 1, cy - 2, cx - 1, cy + 5, col);
            p.line(cx + 1, cy - 2, cx + 1, cy + 5, col);
        }
        Btn::Checklist => {
            let (bx, tx) = if is_rtl() { (cx + 3, cx - 8) } else { (cx - 8, cx) };
            for dy in [-5, 4] {
                p.line(bx, cy + dy - 3, bx + 5, cy + dy - 3, col);
                p.line(bx + 5, cy + dy - 3, bx + 5, cy + dy + 2, col);
                p.line(bx + 5, cy + dy + 2, bx, cy + dy + 2, col);
                p.line(bx, cy + dy + 2, bx, cy + dy - 3, col);
                p.line(tx + 1, cy + dy, tx + 8, cy + dy, col);
            }
            p.line(bx + 1, cy - 6, bx + 2, cy - 4, col);
            p.line(bx + 2, cy - 4, bx + 6, cy - 9, col);
        }
        Btn::Pin => {
            let pinned = st.cur.pinned;
            let ink = if pinned { ACCENT() } else { col };
            p.line(cx - 6, cy + 7, cx - 1, cy + 2, ink);
            p.line(cx - 4, cy - 3, cx + 4, cy + 5, ink);
            p.circle(cx + 3, cy - 3, if pinned { 5 } else { 4 }, ink);
            if !pinned {
                p.circle(cx + 3, cy - 3, 2, bg);
            }
        }
        Btn::Color => {
            let c = st.cur.color as usize % notes::NOTE_INKS.len();
            p.circle(cx, cy, 8, col);
            p.circle(cx, cy, 7, notes::NOTE_INKS[c]);
        }
        Btn::Export => {
            p.line(cx - 7, cy - 1, cx - 7, cy + 7, col);
            p.line(cx - 7, cy + 7, cx + 7, cy + 7, col);
            p.line(cx + 7, cy + 7, cx + 7, cy - 1, col);
            p.line(cx, cy + 3, cx, cy - 8, col);
            p.line(cx - 4, cy - 4, cx, cy - 8, col);
            p.line(cx + 4, cy - 4, cx, cy - 8, col);
        }
        Btn::More => {
            for dx in [-6, 0, 6] {
                p.circle(cx + dx, cy, 2, col);
            }
        }
    }
}

fn draw_toolbar(p: &mut Pen, st: &State) {
    let tb = toolbar_h();
    let pane = st.pane();
    p.rect(pane.x, tb - 1, pane.w as i32, 1, DIVIDER());
    for b in LEAD_BTNS.iter().chain(TRAIL_BTNS.iter()).copied() {
        let r = st.btn_rect(b);
        let enabled = match b {
            Btn::Delete => act_enabled(st, Act::Delete),
            Btn::Export => act_enabled(st, Act::Export),
            _ => true,
        };
        let open = (b == Btn::More && st.popup == Popup::More) || (b == Btn::Color && st.popup == Popup::Color);
        let hot = open || (enabled && st.hover == Hit::Btn(b));
        if hot {
            p.rr(r, 7, HOVER());
        }
        let bg = if hot { HOVER() } else if LEAD_BTNS.contains(&b) { SIDEBAR() } else { BG() };
        draw_icon(p, b, r, if enabled { MUTED() } else { FAINT() }, bg, st);
    }
}

fn draw_sidebar(p: &mut Pen, st: &mut State) {
    let sb = st.sidebar();
    p.rect(sb.x, 0, sb.w as i32, st.vh, SIDEBAR());
    // Divider between the panes.
    let dx = if is_rtl() { sb.x } else { sb.x + sb.w as i32 - 1 };
    p.rect(dx, 0, 1, st.vh, DIVIDER());

    let lr = st.list_rect();
    let rows = st.rows();
    let old = p.c.push_clip(lr.x * p.s, lr.y * p.s, lr.w * p.s as u32, lr.h * p.s as u32);
    // `push_clip` scales by the canvas scale (1 here): pass device px.
    let (x, w) = (lr.x + 8, lr.w as i32 - 16);
    let sel_col = if st.focus == Focus::Editor { SEL_SOFT() } else { SEL() };
    let dark = mikro_gui::apptheme::dark();
    for (ri, r) in rows.iter().enumerate() {
        let y = lr.y + 4 + r.y - st.list_scroll;
        if y + r.h < lr.y || y > lr.y + lr.h as i32 {
            continue;
        }
        match r.kind {
            RowKind::Header(key) => {
                p.lead(x, w, 8, y + r.h - th(11) - 6, tr(key), MUTED(), 11);
            }
            RowKind::Note(_) | RowKind::Draft => {
                let rr = Rect::new(x, y + 1, w as u32, (r.h - 2) as u32);
                let selected = st.is_selected(r.kind);
                if selected {
                    p.rr(rr, 9, sel_col);
                } else if st.hover == Hit::Row(ri) {
                    p.rr(rr, 9, HOVER());
                }
                // The open note shows its live text.
                let note = match r.kind {
                    RowKind::Note(i) if !selected => st.notes[i].clone(),
                    _ => st.current(),
                };
                let title = match note.display_title() {
                    t if t.is_empty() => String::from(tr("notes.new_note")),
                    t => t,
                };
                let pad = 12;
                let mut off = pad;
                if note.color > 0 {
                    let cx = mirror_x(x + pad, 8, x, w) + 4;
                    p.circle(cx, y + 12 + th(14) / 2 + 1, 4, notes::NOTE_INKS[note.color as usize % notes::NOTE_INKS.len()]);
                    off += 14;
                }
                let mut tw = w - off - pad;
                if note.pinned {
                    // Pin mark on the trailing side.
                    let px = mirror_x(x + w - pad - 8, 8, x, w);
                    let cy = y + 12 + th(14) / 2;
                    let ink = MUTED();
                    p.line(px, cy + 4, px + 3, cy + 1, ink);
                    p.circle(px + 5, cy - 1, 3, ink);
                    tw -= 14;
                }
                let bold = p.c.swap_alt_ttf();
                let t = p.fit(&title, 14, tw);
                p.lead(x, w, off, y + 12, &t, FG(), 14);
                if bold {
                    p.c.swap_alt_ttf();
                }
                let y2 = y + 12 + th(14) + 5;
                let date = st.short_date(if note.modified > 0 { note.modified } else { sys::gettime() });
                let dw = p.lead(x, w, pad, y2, &date, if selected && !dark { FG() } else { MUTED() }, 12);
                let snip = note.snippet(120);
                if !snip.is_empty() {
                    let room = w - pad * 2 - dw - 8;
                    let s = p.fit(&snip, 12, room);
                    p.lead(x, w, pad + dw + 8, y2, &s, if selected { MUTED() } else { FAINT() }, 12);
                }
            }
        }
    }
    // Empty states.
    let cx = lr.x + lr.w as i32 / 2;
    let ty = lr.y + rows.last().map_or(0, |r| r.y + r.h) + 40 - st.list_scroll;
    if st.view.is_empty() && !st.query.is_empty() {
        p.text_c(cx, lr.y + 40, tr("notes.no_results"), MUTED(), 15);
        let hint = trf("notes.no_results_hint", &st.query);
        let h = p.fit(&hint, 12, lr.w as i32 - 24);
        p.text_c(cx, lr.y + 40 + th(15) + 8, &h, FAINT(), 12);
    } else if st.notes.is_empty() {
        p.text_c(cx, ty, tr("notes.no_notes"), MUTED(), 14);
        let h = p.fit(tr("notes.no_notes_hint"), 12, lr.w as i32 - 24);
        p.text_c(cx, ty + th(14) + 6, &h, FAINT(), 12);
    }
    p.c.restore_clip(old);

    // Footer: the note count.
    let sh = status_h();
    let y = st.vh - sh;
    p.rect(sb.x, y, sb.w as i32 - 1, 1, DIVIDER());
    let n = st.notes.len();
    let count = if n == 1 { String::from(tr("notes.count_one")) } else { trf("notes.count", &i18n::fmt().int(n as i64)) };
    p.text_c(sb.x + sb.w as i32 / 2, y + (sh - th(11)) / 2, &count, MUTED(), 11);
}

/// The editor pane chrome: date header and status bar (the TextArea draws itself).
fn draw_pane(p: &mut Pen, st: &State) {
    let pane = st.pane();
    let tb = toolbar_h();
    p.rect(pane.x, tb, pane.w as i32, st.vh - tb, BG());
    let date = st.long_date(st.cur.modified);
    let hh = header_h();
    let mut cx = pane.x + pane.w as i32 / 2;
    if st.cur.color > 0 {
        // A colour label chip before the date.
        let dw = p.measure(&date, 12);
        let chip = mirror_x(cx - dw / 2 - 14, 8, pane.x, pane.w as i32) + 4;
        p.circle(chip, tb + hh / 2 + 1, 4, notes::NOTE_INKS[st.cur.color as usize % notes::NOTE_INKS.len()]);
        cx += if is_rtl() { -6 } else { 6 };
    }
    p.text_c(cx, tb + (hh - th(12)) / 2 + 2, &date, FAINT(), 12);

    // Status bar.
    let sh = status_h();
    let y = st.vh - sh;
    let (x, w) = (pane.x, pane.w as i32);
    p.rect(x, y, w, 1, DIVIDER());
    let ty = y + (sh - th(12)) / 2;
    let text = st.editor_text();
    let f = i18n::fmt();
    let words = notes::word_count(&text);
    let chars = text.chars().filter(|c| *c != '\n').count();
    let lead = trf("notes.words", &f.int(words as i64)) + "  ·  " + &trf("notes.chars", &f.int(chars as i64));
    let lw = p.lead(x, w, 14, ty, &lead, MUTED(), 12);
    let trail: Option<(String, u32)> = if st.popup == Popup::Color && st.popup_hover >= 0 {
        let i = (st.popup_hover as usize).min(notes::COLOR_KEYS.len() - 1);
        Some((String::from(tr(notes::COLOR_KEYS[i])), MUTED()))
    } else if let Hit::Btn(b) = st.hover {
        Some((String::from(tr(btn_label(st, b))), MUTED()))
    } else if let Some((k, a)) = st.status.as_ref() {
        let s = match a { Some(a) => trf(k, a), None => String::from(tr(k)) };
        Some((s, if *k == "notes.save_failed" || *k == "notes.export_failed" || *k == "notes.import_failed" { DANGER() } else { FAINT() }))
    } else {
        let (done, total) = notes::todo_progress(&text);
        (total > 0).then(|| (tr2("notes.todo_progress", &f.int(done as i64), &f.int(total as i64)), MUTED()))
    };
    if let Some((s, col)) = trail {
        let s = p.fit(&s, 12, w - lw - 48);
        let tw = p.measure(&s, 12);
        p.text(mirror_x(x + w - 14 - tw, tw, x, w), ty, &s, col, 12);
    }
}

fn draw_color_popup(p: &mut Pen, st: &State) {
    let r = st.color_rect();
    let dark = mikro_gui::apptheme::dark();
    let pal = menu_style::MenuPalette::system(dark);
    widget::with_scale(p.c, p.s, |c| menu_style::draw_card(c, r, &pal));
    for i in 0..notes::NOTE_COLORS.len() {
        let s = st.swatch_rect(i);
        let (cx, cy) = (s.x + 16, s.y + 16);
        if st.popup_hover == i as i32 {
            p.circle(cx, cy, 14, HOVER());
        }
        p.circle(cx, cy, 10, notes::NOTE_INKS[i]);
        p.circle(cx, cy, 9, notes::paper(i as u8, dark));
        if st.cur.color as usize == i {
            p.line(cx - 4, cy, cx - 1, cy + 3, notes::NOTE_INKS[i]);
            p.line(cx - 1, cy + 3, cx + 5, cy - 4, notes::NOTE_INKS[i]);
        }
    }
}

fn draw_more_popup(c: &mut Canvas, st: &mut State) {
    let items = more_items(st);
    let rows = more_rows(st, &items);
    st.more_w = widget::with_scale(c, ds(), |c| menu_style::width(c, &rows, 220));
    let card = st.more_rect();
    let pal = menu_style::MenuPalette::system(mikro_gui::apptheme::dark());
    let hot = st.popup_hover;
    widget::with_scale(c, ds(), |c| menu_style::draw(c, card, &rows, hot, &pal));
}

fn editor_style() -> TextAreaStyle {
    let t = mikro_gui::apptheme::theme();
    let mut s = TextAreaStyle::from_theme(&t);
    s.bg = BG();
    s.cur_line = BG();
    s.gutter_bg = BG();
    s.font_px = 15;
    s.line_h = 24;
    s
}

fn render(canvas: &mut Canvas, st: &mut State, mut dmg: u8) {
    let s = ds();
    if st.popup != Popup::None || st.confirm.is_open() || st.dialog.is_some() {
        dmg = DMG_ALL;
    }
    let theme = mikro_gui::apptheme::theme();
    // Only on a real change: `set_bounds` re-reveals the caret, which would
    // undo a wheel scroll on every repaint.
    let (ar, sr) = (st.area_rect(), st.search_rect());
    if st.area.bounds != ar {
        st.area.set_bounds(ar);
    }
    if st.search.bounds != sr {
        st.search.set_bounds(sr);
    }
    if dmg == DMG_EDITOR {
        // Only the editor column below the toolbar changes.
        let r = st.pane();
        let tb = toolbar_h();
        canvas.set_clip(r.x * s, tb * s, r.w * s as u32, ((st.vh - tb) * s) as u32);
        {
            let mut p = Pen { c: canvas, s };
            draw_pane(&mut p, st);
        }
        widget::with_scale(canvas, s, |c| {
            let mut ctx = DrawCtx { canvas: c, theme: &theme };
            st.area.draw(&mut ctx);
        });
        canvas.clear_clip();
        return;
    }
    {
        let mut p = Pen { c: canvas, s };
        p.rect(0, 0, st.vw, st.vh, BG());
        draw_sidebar(&mut p, st);
        draw_pane(&mut p, st);
        draw_toolbar(&mut p, st);
    }
    widget::with_scale(canvas, s, |c| {
        let mut ctx = DrawCtx { canvas: c, theme: &theme };
        st.search.draw(&mut ctx);
        st.area.draw(&mut ctx);
    });
    match st.popup {
        Popup::More => draw_more_popup(canvas, st),
        Popup::Color => {
            let mut p = Pen { c: canvas, s };
            draw_color_popup(&mut p, st);
        }
        Popup::None => {}
    }
    if st.confirm.is_open() {
        st.confirm.set_bounds(Rect::new(0, 0, st.vw as u32, st.vh as u32));
        widget::with_scale(canvas, s, |c| {
            let mut ctx = DrawCtx { canvas: c, theme: &theme };
            st.confirm.draw_overlay(&mut ctx);
        });
    }
    if let Some(d) = st.dialog.as_mut() {
        d.render(canvas, s, st.vw, st.vh);
    }
}

// ── Input ────────────────────────────────────────────────────────────────────

fn apply_outcome(st: &mut State, out: Outcome) -> u8 {
    match out {
        Outcome::Pending(repaint) => if repaint { DMG_ALL } else { DMG_NONE },
        Outcome::Cancel => {
            st.dialog = None;
            DMG_ALL
        }
        Outcome::Accept(path) => {
            let save = st.dialog.as_ref().map_or(false, |d| d.is_save());
            st.dialog = None;
            if save {
                st.export_to(&path);
            } else {
                st.import(&[path]);
            }
            DMG_ALL
        }
    }
}

fn on_confirm(st: &mut State, choice: usize) {
    if choice == 0 && st.confirm.tag == 1 {
        st.delete_current();
    }
}

/// Is (mx, my) over an editable field (the I-beam pointer shows there)?
fn over_text(st: &State, mx: i32, my: i32) -> bool {
    if let Some(d) = st.dialog.as_ref() {
        return d.is_text_at(mx, my, st.vw, st.vh);
    }
    if st.confirm.is_open() || st.popup != Popup::None {
        return false;
    }
    match st.hit(mx, my) {
        Hit::Search => true,
        Hit::Editor => st.area.cursor_hint(mx, my) == widget::CursorKind::Text,
        _ => false,
    }
}

/// The search text may have changed: refilter the list. Returns the repaint
/// scope (`changed` = the editor reported something to redraw).
fn search_edited(st: &mut State, changed: bool) -> u8 {
    if st.search.value().trim() != st.query {
        st.refilter();
        // Keep the open note when it still matches; else show the first hit.
        let visible = st.view.iter().any(|&i| st.notes[i].id == st.cur.id);
        if !visible {
            if let Some(&i) = st.view.first() {
                let id = st.notes[i].id.clone();
                st.select(Some(id));
            }
        }
        st.list_scroll = 0;
        st.ensure_selected_visible();
        return DMG_ALL;
    }
    if changed { DMG_ALL } else { DMG_NONE }
}

fn handle_mouse(st: &mut State, kind: u8, mx: i32, my: i32, btn: u8) -> u8 {
    if kind == wsproto::MOUSE_AUX_PRESS || kind == wsproto::MOUSE_AUX_RELEASE {
        return DMG_NONE;
    }
    if st.confirm.is_open() {
        let ev = EventCtx::from_ws_mouse(kind, mx, my, btn);
        return match st.confirm.on_event(&ev) {
            WidgetEvent::Selected(i) => {
                on_confirm(st, i);
                DMG_ALL
            }
            WidgetEvent::None => DMG_NONE,
            _ => DMG_ALL,
        };
    }
    if st.dialog.is_some() {
        let (vw, vh) = (st.vw, st.vh);
        let shift = st.mods & sys::KMOD_SHIFT != 0;
        let out = st.dialog.as_mut().map(|d| d.on_mouse_mods(kind, mx, my, vw, vh, shift));
        return out.map_or(DMG_NONE, |o| apply_outcome(st, o));
    }
    let hit = st.hit(mx, my);
    let ev = EventCtx::from_ws_mouse(kind, mx, my, btn);
    let mut dmg = DMG_NONE;
    if st.popup != Popup::None {
        match kind {
            wsproto::MOUSE_MOVE => {
                let h = match hit {
                    Hit::Menu(i) => i,
                    Hit::Swatch(i) => i as i32,
                    _ => -1,
                };
                if h != st.popup_hover {
                    st.popup_hover = h;
                    return DMG_ALL;
                }
                return DMG_NONE;
            }
            wsproto::MOUSE_PRESS => {
                match hit {
                    Hit::Menu(i) if st.popup == Popup::More => {
                        activate_menu(st, i);
                    }
                    Hit::Menu(_) => {}
                    Hit::Swatch(i) => {
                        st.set_color(i);
                        st.popup = Popup::None;
                    }
                    Hit::Btn(b @ (Btn::More | Btn::Color)) => st.press_btn(b),
                    _ => st.popup = Popup::None,
                }
                return DMG_ALL;
            }
            _ => return DMG_NONE,
        }
    }
    match kind {
        wsproto::MOUSE_MOVE => {
            if hit != st.hover {
                // Hover only shows on buttons and rows (the editor needs no repaint).
                let shows = |h: Hit| matches!(h, Hit::Btn(_) | Hit::Row(_));
                if shows(hit) || shows(st.hover) {
                    dmg = DMG_ALL;
                }
                st.hover = hit;
            }
            if ev.left_down {
                match st.focus {
                    Focus::Editor => {
                        if st.area.on_event(&ev) != WidgetEvent::None {
                            dmg = dmg.max(DMG_EDITOR);
                        }
                    }
                    Focus::Search => {
                        if st.search.on_event(&ev) != WidgetEvent::None {
                            dmg = DMG_ALL;
                        }
                    }
                    Focus::List => {}
                }
            }
        }
        wsproto::MOUSE_PRESS => {
            dmg = DMG_ALL;
            match hit {
                Hit::Btn(b) => st.press_btn(b),
                Hit::Search => {
                    if st.focus != Focus::Search {
                        st.focus_search();
                    }
                    // Click places the caret (double = word, triple = all);
                    // Shift+click extends the selection.
                    st.search.press_at(mx, my, st.mods & sys::KMOD_SHIFT != 0);
                }
                Hit::Row(i) => {
                    let rows = st.rows();
                    if let Some(r) = rows.get(i) {
                        let target = match r.kind {
                            RowKind::Note(n) => Some(st.notes[n].id.clone()),
                            _ => None,
                        };
                        if target.is_some() || !st.cur.id.is_empty() {
                            st.select(target);
                        }
                    }
                    st.focus_list();
                }
                Hit::Editor => {
                    let was = st.focus;
                    st.focus_editor();
                    st.area.on_event(&ev);
                    let (r, c) = st.area.caret();
                    st.press_box = match disp_marker(&st.area.lines()[r]) {
                        Some((i, BOX | CHECK)) if c == i || c == i + 1 => Some((r, c)),
                        _ => None,
                    };
                    if was == Focus::Editor {
                        dmg = DMG_EDITOR;
                    }
                }
                _ => {}
            }
        }
        wsproto::MOUSE_RELEASE => {
            match st.focus {
                Focus::Editor => {
                    if st.area.on_event(&ev) != WidgetEvent::None {
                        dmg = DMG_EDITOR;
                    }
                    if let Some((r, c)) = st.press_box.take() {
                        if !st.area.has_selection() && st.area.caret() == (r, c) && st.toggle_done(r) {
                            dmg = DMG_ALL;
                        }
                    }
                }
                Focus::Search => {
                    st.search.on_event(&ev);
                    dmg = DMG_ALL;
                }
                Focus::List => {}
            }
        }
        _ => {}
    }
    dmg
}

fn handle_scroll(st: &mut State, mx: i32, my: i32, delta: i32) -> u8 {
    if let Some(d) = st.dialog.as_mut() {
        return if d.on_scroll(delta as i16) { DMG_ALL } else { DMG_NONE };
    }
    if st.confirm.is_open() || st.popup != Popup::None {
        return DMG_NONE;
    }
    if st.sidebar().contains(mx, my) {
        let before = st.list_scroll;
        st.list_scroll -= delta * row_h() / 2;
        st.clamp_scroll();
        return if st.list_scroll != before { DMG_ALL } else { DMG_NONE };
    }
    let r = st.area.bounds;
    let ev = EventCtx::wheel_at(r.x + 1, r.y + 1, delta);
    if st.area.on_event(&ev) != WidgetEvent::None { DMG_EDITOR } else { DMG_NONE }
}

/// One byte for the focused input. Returns the repaint scope.
fn feed_byte(st: &mut State, b: u8) -> u8 {
    if let Some(o) = st.dialog.as_mut().map(|d| d.on_key(b)) {
        return apply_outcome(st, o);
    }
    if st.confirm.is_open() {
        st.confirm.on_key(b);
        if let Some(i) = st.confirm.take_choice() {
            on_confirm(st, i);
        }
        return DMG_ALL;
    }
    match st.focus {
        Focus::Search => {
            if b == b'\r' || b == b'\n' || b == b'\t' {
                return DMG_NONE;
            }
            let r = st.search.on_key(b);
            search_edited(st, r)
        }
        Focus::List => {
            // Typing in the list starts a search.
            if b >= 0x20 && b != 0x7f {
                st.focus_search();
                return feed_byte(st, b);
            }
            if b == 0x7f || b == 0x08 {
                st.request_delete();
                return DMG_ALL;
            }
            DMG_NONE
        }
        Focus::Editor => {
            st.area.set_focus(true);
            let titled = st.area.lines()[0].clone();
            let r = st.area.on_key(b);
            if !r {
                return DMG_NONE;
            }
            st.edited();
            if b == b' ' {
                st.autoformat();
            }
            st.area.note.take();
            // A changed first line (the title) or a new note shows in the list.
            if st.area.lines()[0] != titled || st.cur.id.is_empty() { DMG_ALL } else { DMG_EDITOR }
        }
    }
}

fn handle_keyev(st: &mut State, k: &sys::KeyEvent) -> u8 {
    let ctrl = k.mods & sys::KMOD_CTRL != 0;
    let shift = k.mods & sys::KMOD_SHIFT != 0;
    let letter = |c: u8| k.code == sys::KEY_A + (c - b'a');
    // The file dialog and the confirm prompt take the full key-event model
    // (field editing with Shift / Ctrl / Alt, word deletes, undo / redo).
    if let Some(o) = st.dialog.as_mut().map(|d| d.key_event(k)) {
        return apply_outcome(st, o);
    }
    if st.confirm.is_open() {
        st.confirm.key_event(k);
        if let Some(i) = st.confirm.take_choice() {
            on_confirm(st, i);
        }
        return DMG_ALL;
    }
    if st.popup == Popup::More {
        let items = more_items(st);
        let flags: Vec<bool> = items.iter().map(|r| r.as_ref().map_or(false, |m| act_enabled(st, m.act))).collect();
        match k.code {
            sys::KEY_ESC => st.popup = Popup::None,
            sys::KEY_UP | sys::KEY_DOWN => st.popup_hover = menu_style::step(&flags, st.popup_hover, if k.code == sys::KEY_UP { -1 } else { 1 }),
            sys::KEY_ENTER | sys::KEY_SPACE => {
                let h = st.popup_hover;
                activate_menu(st, h);
            }
            _ => {}
        }
        return DMG_ALL;
    }
    if st.popup == Popup::Color {
        let n = notes::NOTE_COLORS.len() as i32;
        match k.code {
            sys::KEY_ESC => st.popup = Popup::None,
            sys::KEY_LEFT | sys::KEY_RIGHT => {
                let fwd = (k.code == sys::KEY_RIGHT) != is_rtl();
                st.popup_hover = (st.popup_hover.max(0) + if fwd { 1 } else { n - 1 }) % n;
            }
            sys::KEY_ENTER | sys::KEY_SPACE => {
                let h = st.popup_hover.clamp(0, n - 1) as u8;
                st.set_color(h);
                st.popup = Popup::None;
            }
            c if c >= sys::KEY_1 && c < sys::KEY_1 + n as u8 => {
                st.set_color(c - sys::KEY_1);
                st.popup = Popup::None;
            }
            _ => {}
        }
        return DMG_ALL;
    }
    if ctrl {
        let act = if letter(b'n') {
            Some(Act::New)
        } else if letter(b'p') {
            Some(Act::Pin)
        } else if letter(b'l') {
            Some(if shift { Act::Bullets } else { Act::Checklist })
        } else if letter(b'e') {
            Some(Act::Export)
        } else if letter(b'o') {
            Some(Act::Import)
        } else if k.code == sys::KEY_DELETE && st.focus != Focus::Search {
            // (Ctrl+Delete in the search field deletes a word.)
            Some(Act::Delete)
        } else if k.code == sys::KEY_ENTER && st.focus == Focus::Editor {
            Some(Act::ToggleDone)
        } else {
            None
        };
        if let Some(a) = act {
            if act_enabled(st, a) {
                st.run(a);
            }
            return DMG_ALL;
        }
        if letter(b'f') {
            st.focus_search();
            return DMG_ALL;
        }
        if k.code == sys::KEY_UP || k.code == sys::KEY_DOWN {
            st.step(if k.code == sys::KEY_UP { -1 } else { 1 });
            return DMG_ALL;
        }
    }
    match st.focus {
        Focus::Search => match k.code {
            sys::KEY_ESC => {
                if !st.search.value().is_empty() {
                    st.search.set_text("");
                    st.refilter();
                    st.ensure_selected_visible();
                } else {
                    st.focus_editor();
                }
                return DMG_ALL;
            }
            sys::KEY_UP | sys::KEY_DOWN => {
                st.step(if k.code == sys::KEY_UP { -1 } else { 1 });
                return DMG_ALL;
            }
            sys::KEY_ENTER | sys::KEY_TAB => {
                st.focus_editor();
                return DMG_ALL;
            }
            _ => {
                // Caret/selection keys, word jumps, Home/End, clipboard,
                // undo and typing: the shared line editor.
                let r = st.search.key_event(k);
                if r != EditResult::Ignored {
                    return search_edited(st, true);
                }
            }
        },
        Focus::List => match k.code {
            sys::KEY_UP | sys::KEY_DOWN => {
                st.step(if k.code == sys::KEY_UP { -1 } else { 1 });
                return DMG_ALL;
            }
            sys::KEY_ENTER | sys::KEY_TAB | sys::KEY_RIGHT | sys::KEY_LEFT => {
                st.focus_editor();
                return DMG_ALL;
            }
            sys::KEY_DELETE => {
                st.request_delete();
                return DMG_ALL;
            }
            _ => {}
        },
        Focus::Editor => match k.code {
            sys::KEY_ESC => {
                st.commit();
                st.focus_list();
                return DMG_ALL;
            }
            sys::KEY_ENTER if !ctrl => {
                if st.list_enter() {
                    return DMG_EDITOR;
                }
                st.area.insert_text("\n");
                st.edited();
                return if st.cur.id.is_empty() || st.area.caret().0 <= 1 { DMG_ALL } else { DMG_EDITOR };
            }
            sys::KEY_TAB if !ctrl => {
                st.area.insert_text("    ");
                st.edited();
                return DMG_EDITOR;
            }
            _ => {}
        },
    }
    let mut dmg = DMG_NONE;
    for &b in k.text() {
        dmg = dmg.max(feed_byte(st, b));
    }
    dmg
}

// ── Main ─────────────────────────────────────────────────────────────────────

fn load_font(path: &[u8]) -> Option<ttf::Ttf> {
    sys::read_file_all(path).and_then(|b| ttf::Ttf::load(&b))
}

/// The note to open at launch: `argv[1]` is a note id (a file stem in
/// `~/Notes`); a path to a note file there is accepted too.
fn start_note(argc: usize, argv: *const *const u8) -> Option<String> {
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
    let s = s.trim();
    let id = if s.contains('/') {
        let dir = notes::dir() + "/";
        notes::id_of_file(s.strip_prefix(dir.as_str())?)?
    } else {
        s.strip_suffix(".txt").unwrap_or(s)
    };
    (!id.is_empty()).then(|| String::from(id))
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    mikro_gui::apptheme::init();
    sys::debug(b"[notes] starting");

    let (sw, sh) = match sys::fb_info() {
        Some(i) => (i.width.max(W), i.height.max(H)),
        None => (1024u32, 768u32),
    };
    if (sw as u64 * 2) * (sh as u64 * 2) * 4 > SS_CANVAS_BUDGET {
        SS_FACTOR.store(1, core::sync::atomic::Ordering::Relaxed);
    }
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
    // The title stays "Notes": the compositor matches it to the dock entry.
    let mut phys = ((W * us() as u32).min(sw), (H * us() as u32).min(sh));
    let reg = wsproto::register_ex(phys.0 as u16, phys.1 as u16, sw as u16, shm as u64, b"Notes", wsproto::REG_KEY_EVENTS, 0);
    sys::display_send_to(server, reg.as_slice());

    let mut window_id = 0u32;
    let mut buf = [0u8; 512];
    let mut dropped: Vec<u8> = Vec::new();
    for _ in 0..3000 {
        let (n, _from) = sys::msgrecv_from_server(&mut buf);
        if n > 0 && wsproto::tag(&buf[..n]) == wsproto::REGISTERED {
            window_id = wsproto::parse_window_id(&buf[..n]);
            break;
        }
        sys::sleep(1);
    }

    let mut canvas = Canvas::new(sw * ss() as u32, sh * ss() as u32);
    canvas.resize(phys.0 * ss() as u32, phys.1 * ss() as u32);
    if let Some(f) = load_font(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0") {
        canvas.set_ttf(f);
    }
    if let Some(f) = load_font(TITLE_FONT) {
        canvas.set_alt_ttf(f);
    }
    canvas.load_fallback_fonts();
    if let Some(f) = load_font(SYMBOL_FONT) {
        canvas.add_fallback_ttf(f);
    }

    let (by_title, last) = load_prefs();
    let mut area = TextArea::new();
    area.wrap = true;
    area.style = editor_style();
    area.placeholder = String::from(tr("notes.placeholder"));
    let mut st = State {
        notes: Vec::new(),
        view: Vec::new(),
        query: String::new(),
        cur: Note::default(),
        area,
        search: TextInput::new(tr("notes.search")),
        focus: Focus::Editor,
        list_scroll: 0,
        by_title,
        gen: 0,
        last_poll: now_ms(),
        edit_at: 0,
        popup: Popup::None,
        popup_hover: -1,
        more_w: 240,
        confirm: Dialog::new("", "", &[tr("common.ok")]),
        dialog: None,
        hover: Hit::None,
        press_box: None,
        status: None,
        status_until: 0,
        vw: phys.0 as i32 / us(),
        vh: phys.1 as i32 / us(),
        tz_min: 0,
        h24: true,
        want_exit: false,
        mods: 0,
    };
    st.load_clock();
    st.notes = notes::list_sorted(st.by_title);
    notes::changed_since(&mut st.gen);
    st.refilter();
    // `notes <id>` (the desktop widget) opens that note; else the last one.
    let wanted = start_note(argc, argv).filter(|id| st.notes.iter().any(|n| n.id == *id));
    let first = match wanted {
        Some(id) => Some(id),
        None if st.notes.iter().any(|n| n.id == last) => Some(last),
        None => st.notes.first().map(|n| n.id.clone()),
    };
    st.show(first.as_deref());
    st.focus_editor();

    let commit_frame = |canvas: &mut Canvas, st: &State, shm_px: &mut [u32]| {
        if let Some((y0, y1)) = canvas.resolve_downsample_diff(ss() as u32, shm_px, sw) {
            sys::display_send_to(server, wsproto::commit(window_id, 0, y0 as u16, (st.vw * us()) as u16, (y1 - y0) as u16).as_slice());
        }
    };
    render(&mut canvas, &mut st, DMG_ALL);
    commit_frame(&mut canvas, &st, shm_px);

    let mut pointer = sys::PointerShape::new();
    loop {
        let mut dmg = DMG_NONE;
        loop {
            let (n, _from) = sys::msgrecv_from_server(&mut buf);
            if n == 0 {
                break;
            }
            match wsproto::tag(&buf[..n]) {
                wsproto::KEY => {
                    let (_wid, bytes) = wsproto::parse_key(&buf[..n]);
                    for &b in bytes {
                        dmg = dmg.max(feed_byte(&mut st, b));
                    }
                }
                wsproto::KEYEV => {
                    let (_wid, k) = wsproto::parse_keyev(&buf[..n]);
                    st.mods = k.mods;
                    if k.down() {
                        dmg = dmg.max(handle_keyev(&mut st, &k));
                    }
                }
                wsproto::MOUSE => {
                    let (kind, _wid, mx, my, btn) = wsproto::parse_mouse(&buf[..n]);
                    let (mx, my) = (mx as i32 / us(), my as i32 / us());
                    dmg = dmg.max(handle_mouse(&mut st, kind, mx, my, btn));
                    pointer.text_if(server, window_id, over_text(&st, mx, my));
                }
                wsproto::SCROLL => {
                    let (_wid, x, y, delta) = wsproto::parse_scroll(&buf[..n]);
                    dmg = dmg.max(handle_scroll(&mut st, x as i32 / us(), y as i32 / us(), delta as i32));
                }
                wsproto::DND_PAYLOAD => {
                    if dropped.len() < wsproto::DND_MAX {
                        dropped.extend_from_slice(wsproto::parse_dnd_chunk(&buf[..n]));
                    }
                }
                wsproto::DND_DROP => {
                    let paths = wsproto::dnd_paths(&core::mem::take(&mut dropped));
                    if !paths.is_empty() && st.dialog.is_none() && !st.confirm.is_open() {
                        st.popup = Popup::None;
                        st.import(&paths);
                        dmg = DMG_ALL;
                    }
                }
                wsproto::RESIZE => {
                    let (_wid, rw, rh) = wsproto::parse_resize(&buf[..n]);
                    let (nw, nh) = wsproto::clamp_resize(rw, rh, sw, sh);
                    if (nw, nh) != phys {
                        phys = (nw, nh);
                        canvas.resize(nw * ss() as u32, nh * ss() as u32);
                        st.vw = nw as i32 / us();
                        st.vh = nh as i32 / us();
                        st.clamp_scroll();
                        render(&mut canvas, &mut st, DMG_ALL);
                        commit_frame(&mut canvas, &st, shm_px);
                        sys::display_send_to(server, wsproto::commit(window_id, 0, 0, nw as u16, nh as u16).as_slice());
                    }
                }
                wsproto::CLOSEREQ => st.want_exit = true,
                _ => {}
            }
        }
        if let Some(o) = st.dialog.as_mut().map(|d| d.tick()) {
            dmg = dmg.max(apply_outcome(&mut st, o));
        }
        if st.want_exit {
            st.commit();
            st.drop_if_blank();
            save_prefs(&st);
            sys::display_send_to(server, wsproto::close(window_id).as_slice());
            let _ = sys::shm_detach(shm as u64);
            sys::exit(0);
        }
        let now = now_ms();
        // Autosave once typing pauses.
        if st.edit_at > 0 && now - st.edit_at >= AUTOSAVE_MS && st.dialog.is_none() {
            if st.commit() {
                dmg = DMG_ALL;
            }
        }
        // Changes made elsewhere (desktop widget, Notepad, Files).
        if now - st.last_poll >= POLL_MS {
            st.last_poll = now;
            if notes::changed_since(&mut st.gen) {
                st.reload();
                dmg = DMG_ALL;
            }
        }
        if st.status.is_some() && now >= st.status_until {
            st.status = None;
            dmg = dmg.max(DMG_EDITOR);
        }
        if mikro_gui::apptheme::poll() {
            st.vw = phys.0 as i32 / us();
            st.vh = phys.1 as i32 / us();
            st.area.style = editor_style();
            st.area.placeholder = String::from(tr("notes.placeholder"));
            // The search placeholder follows the language.
            st.search.set_placeholder(tr("notes.search"));
            st.load_clock();
            st.clamp_scroll();
            dmg = DMG_ALL;
        }
        if dmg != DMG_NONE {
            render(&mut canvas, &mut st, dmg);
            commit_frame(&mut canvas, &st, shm_px);
        }
        sys::sleep(1);
    }
}
