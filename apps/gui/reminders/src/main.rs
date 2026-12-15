//! MikroOS Reminders — to-do lists with due-date alerts (window-server
//! client), in the spirit of Apple Reminders / Microsoft To Do.
//!
//! * Sidebar: smart lists (Today, Scheduled, All, Completed) as count tiles,
//!   then the user's lists ("Reminders" is the default list) with open
//!   counts; Add List at the bottom; right-click a list to rename / delete.
//! * Main pane: the reminders of the selected view — a round checkbox,
//!   priority marks (! / !! / !!!), the title, a due chip (red when overdue)
//!   and a notes preview. Scheduled groups by day, All by list. Completing a
//!   reminder fills the checkbox, strikes the title through and lets the row
//!   linger a moment before it moves to Completed.
//! * Quick add: the "New Reminder" field at the bottom (Enter adds to the
//!   current list; in Today / Scheduled it gets a due time).
//! * Detail sheet (click a reminder): title, notes, due date + time (the
//!   toolkit DatePicker / TimePicker), priority, list, Delete.
//! * Keyboard: ↑/↓ select, Space complete, Delete remove, Enter details,
//!   typing (or Ctrl+N / Tab) goes to the quick-add field, Ctrl+↑/↓ switch
//!   lists, Esc backs out.
//!
//! Data: the shared store `mikro_gui::pim::reminders` (`~/.reminders`). The
//! desktop agent raises the due alerts and the desktop widget can complete
//! reminders, so the app re-reads the store when it changes on disk
//! (`changed_since`, checked about once a second).
//!
//! Follows the system theme (light / dark, accent, UI + text scale), the UI
//! language (live) and mirrors for right-to-left locales: everything is laid
//! out in left-to-right coordinates and mirrored by the drawing pen and the
//! hit-tester together (see `view.rs`).

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

pub const GUI_HEAP_SIZE: usize = 32 * 1024 * 1024;

use mikro_gui::sys;
#[path = "../../src/rt.rs"]
mod rt;
mod sheet;
mod view;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::canvas::Canvas;
use mikro_gui::desktop_config::DesktopConfig;
use mikro_gui::i18n::{self, is_rtl, tr, trf, DateTime};
use mikro_gui::pim::reminders::{self as store, Reminder};
use mikro_gui::ttf;
use mikro_gui::widget::{menu_style, Dialog, EditResult, EventCtx, Rect, TextInput, Widget, WidgetEvent};
use mikro_gui::wsproto;

use sheet::Sheet;
use view::Hit;

const W: u32 = 900;
const H: u32 = 600;
const SS_CANVAS_BUDGET: u64 = 22 * 1024 * 1024;
static SS_FACTOR: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(2);
/// Supersample factor (2, or 1 on very large screens).
pub fn ss() -> i32 {
    SS_FACTOR.load(core::sync::atomic::Ordering::Relaxed)
}
/// System UI scale (1 or 2).
pub fn us() -> i32 {
    mikro_gui::apptheme::ui_scale()
}
/// Logical → canvas pixels.
pub fn ds() -> i32 {
    ss() * us()
}

/// How long a just-completed reminder stays in its list (ms).
const LINGER_MS: i64 = 1100;
/// Store change poll interval (ms).
const POLL_MS: i64 = 1000;

pub fn now_ms() -> i64 {
    sys::vdso_uptime_ms()
}

// ── Views ────────────────────────────────────────────────────────────────────
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum View {
    Today,
    Scheduled,
    All,
    Completed,
    /// A user list ("" = the default list).
    List(String),
}

/// One line of the main pane.
#[derive(Clone)]
pub enum Row {
    /// Section header (Scheduled days, All lists); `alert` = red (Overdue).
    Header(String, bool, u32),
    /// Index into `State::items`.
    Item(usize),
}

/// Local time helpers (time-zone offset + 12/24 h from Settings).
#[derive(Clone, Copy)]
pub struct Clock {
    pub tz: i64,
    pub h24: bool,
}

impl Clock {
    pub fn load() -> Clock {
        let c = DesktopConfig::load();
        Clock { tz: c.tz_offset_min as i64 * 60, h24: c.clock_24h }
    }
    pub fn now(&self) -> i64 {
        sys::gettime()
    }
    pub fn day(&self, t: i64) -> i64 {
        (t + self.tz).div_euclid(86_400)
    }
    pub fn local(&self, t: i64) -> DateTime {
        DateTime::from_unix(t + self.tz)
    }
    /// UTC seconds of a local civil date + time.
    pub fn to_utc(&self, y: i64, m: u32, d: u32, h: i32, mi: i32) -> i64 {
        days_from_civil(y, m, d) * 86_400 + h as i64 * 3600 + mi as i64 * 60 - self.tz
    }
    pub fn time(&self, t: i64) -> String {
        let d = self.local(t);
        i18n::fmt().time(d.hour, d.minute, self.h24)
    }
    /// The day part of a due label: Today / Tomorrow / Yesterday / weekday
    /// (within a week ahead) / medium date.
    pub fn day_name(&self, t: i64) -> String {
        let (d, today) = (self.day(t), self.day(self.now()));
        let dt = self.local(t);
        let f = i18n::fmt();
        match d - today {
            0 => String::from(tr("rem.today")),
            1 => String::from(tr("rem.tomorrow")),
            -1 => String::from(tr("rem.yesterday")),
            2..=6 => String::from(f.weekday_name(dt.weekday)),
            _ => f.date_medium(&dt),
        }
    }
    /// "Today, 2:05 PM".
    pub fn due_label(&self, t: i64) -> String {
        tr("rem.day_time").replacen("{}", &self.day_name(t), 1).replacen("{}", &self.time(t), 1)
    }
}

pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mi = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mi + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Pending modal prompt.
#[derive(Clone, PartialEq, Eq)]
pub enum Prompt {
    None,
    AddList,
    RenameList(String),
    DeleteList(String),
    Info,
}

/// Context menu target.
#[derive(Clone, PartialEq, Eq)]
pub enum MenuFor {
    List(String),
    Item(u32),
}

pub struct Menu {
    pub target: MenuFor,
    /// Anchor (window coordinates, not mirrored).
    pub at: (i32, i32),
    pub hot: i32,
    pub w: i32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MAct {
    Rename,
    DeleteList,
    Details,
    Toggle,
    Delete,
}

// ── State ────────────────────────────────────────────────────────────────────
pub struct State {
    /// The store, sorted (open first by due date).
    pub items: Vec<Reminder>,
    pub lists: Vec<String>,
    pub view: View,
    pub rows: Vec<Row>,
    /// Selected reminder (keyboard focus row).
    pub sel: Option<u32>,
    pub scroll: i32,
    pub sb_scroll: i32,
    pub hover: Hit,
    pub quick: Box<TextInput>,
    pub quick_focus: bool,
    /// Just-completed reminders still shown in place: (id, since ms).
    pub completing: Vec<(u32, i64)>,
    pub sheet: Option<Sheet>,
    pub menu: Option<Menu>,
    pub dialog: Box<Dialog>,
    pub prompt: Prompt,
    pub gen: u64,
    pub clock: Clock,
    pub vw: i32,
    pub vh: i32,
    /// Local minute last drawn (overdue chips / Today follow the clock).
    pub minute: i64,
    /// Modifiers from the last key event (Shift+click extends a selection).
    pub mods: u8,
}

impl State {
    pub fn rtl_x(&self, x: i32) -> i32 {
        if is_rtl() { self.vw - 1 - x } else { x }
    }

    pub fn find(&self, id: u32) -> Option<&Reminder> {
        self.items.iter().find(|r| r.id == id)
    }

    /// Re-read the store (keeps the selection when it still exists).
    pub fn reload(&mut self) {
        let s = store::load();
        self.lists = s.lists.clone();
        self.items = s.sorted();
        if let View::List(l) = &self.view {
            if !l.is_empty() && !self.lists.iter().any(|x| x == l) {
                self.view = View::List(String::new());
            }
        }
        self.rebuild();
    }

    fn lingering(&self, id: u32) -> bool {
        self.completing.iter().any(|(i, _)| *i == id)
    }

    /// Is `r` part of `view` (ignoring lingering)?
    pub fn in_view(&self, r: &Reminder, view: &View) -> bool {
        let today = self.clock.day(self.clock.now());
        match view {
            View::Today => !r.done && r.due != 0 && self.clock.day(r.due) <= today,
            View::Scheduled => !r.done && r.due != 0,
            View::All => !r.done,
            View::Completed => r.done,
            View::List(l) => !r.done && r.list == *l,
        }
    }

    pub fn count(&self, view: &View) -> usize {
        self.items.iter().filter(|r| self.in_view(r, view)).count()
    }

    fn shown(&self, r: &Reminder) -> bool {
        if self.view != View::Completed && r.done && self.lingering(r.id) {
            let mut open = r.clone();
            open.done = false;
            return self.in_view(&open, &self.view);
        }
        self.in_view(r, &self.view)
    }

    /// Rebuild the pane's rows for the current view.
    pub fn rebuild(&mut self) {
        let mut rows = Vec::new();
        let idx: Vec<usize> = (0..self.items.len()).filter(|&i| self.shown(&self.items[i])).collect();
        match &self.view {
            View::Scheduled => {
                let today = self.clock.day(self.clock.now());
                let mut last: Option<i64> = None;
                for i in idx {
                    let d = self.clock.day(self.items[i].due);
                    let key = if d < today { i64::MIN } else { d };
                    if last != Some(key) {
                        last = Some(key);
                        let (title, alert) = if key == i64::MIN {
                            (String::from(tr("rem.overdue")), true)
                        } else {
                            let t = self.items[i].due;
                            let name = self.clock.day_name(t);
                            let f = i18n::fmt();
                            let date = f.date_medium(&self.clock.local(t));
                            (if d - today <= 6 && d - today >= 2 { alloc::format!("{} · {}", name, date) } else { name }, false)
                        };
                        rows.push(Row::Header(title, alert, 0));
                    }
                    rows.push(Row::Item(i));
                }
            }
            View::All => {
                let mut names: Vec<String> = alloc::vec![String::new()];
                names.extend(self.lists.iter().cloned());
                for (li, l) in names.iter().enumerate() {
                    let mine: Vec<usize> = idx.iter().copied().filter(|&i| self.items[i].list == *l).collect();
                    if mine.is_empty() {
                        continue;
                    }
                    rows.push(Row::Header(list_title(l), false, view::list_color(li)));
                    rows.extend(mine.into_iter().map(Row::Item));
                }
            }
            _ => rows.extend(idx.into_iter().map(Row::Item)),
        }
        self.rows = rows;
        if let Some(id) = self.sel {
            if !self.rows.iter().any(|r| matches!(r, Row::Item(i) if self.items[*i].id == id)) {
                self.sel = None;
            }
        }
        let max = view::max_scroll(self);
        self.scroll = self.scroll.clamp(0, max);
    }

    pub fn set_view(&mut self, v: View) {
        if self.view != v {
            self.view = v;
            self.scroll = 0;
            self.sel = None;
            self.completing.clear();
            self.rebuild();
        }
    }

    /// Ordered sidebar views (for Ctrl+↑/↓).
    pub fn all_views(&self) -> Vec<View> {
        let mut v = alloc::vec![View::Today, View::Scheduled, View::All, View::Completed, View::List(String::new())];
        v.extend(self.lists.iter().cloned().map(View::List));
        v
    }

    pub fn save_failed(&mut self) {
        self.prompt = Prompt::Info;
        self.dialog.set_input(None);
        self.dialog.destructive = false;
        self.dialog.open_tagged(0, tr("app.reminders"), tr("rem.save_failed"), &[tr("rem.ok")]);
    }

    /// Complete / reopen one reminder (animated when completing in place).
    pub fn toggle(&mut self, id: u32) {
        let Some(r) = self.find(id) else { return };
        let done = !r.done;
        if !store::set_done(id, done) {
            self.save_failed();
            return;
        }
        self.completing.retain(|(i, _)| *i != id);
        if done && self.view != View::Completed {
            self.completing.push((id, now_ms()));
        }
        self.reload();
    }

    pub fn delete(&mut self, id: u32) {
        // Keep the keyboard position: select the neighbour.
        let ids = self.visible_ids();
        let pos = ids.iter().position(|&i| i == id);
        if !store::delete(id) {
            self.save_failed();
            return;
        }
        self.completing.retain(|(i, _)| *i != id);
        self.reload();
        if self.sel.is_none() || self.sel == Some(id) {
            let ids = self.visible_ids();
            self.sel = pos.and_then(|p| ids.get(p.min(ids.len().saturating_sub(1))).copied());
        }
    }

    pub fn visible_ids(&self) -> Vec<u32> {
        self.rows.iter().filter_map(|r| if let Row::Item(i) = r { Some(self.items[*i].id) } else { None }).collect()
    }

    /// Add the quick-add field's text as a reminder in the current view.
    pub fn quick_add(&mut self) {
        let title = String::from(self.quick.value().trim());
        if title.is_empty() {
            return;
        }
        let mut r = Reminder { title, ..Default::default() };
        let now = self.clock.now();
        match &self.view {
            View::List(l) => r.list = l.clone(),
            View::Today => {
                // The next full hour today (end of the day after 23:00).
                let today_end = (self.clock.day(now) + 1) * 86_400 - self.clock.tz - 60;
                r.due = ((now / 3600) + 1) * 3600;
                if r.due > today_end {
                    r.due = today_end;
                }
            }
            View::Scheduled => {
                let d = self.clock.local(now + 86_400);
                r.due = self.clock.to_utc(d.year, d.month as u32, d.day as u32, 9, 0);
            }
            _ => {}
        }
        if store::save(&mut r) {
            self.quick.set_text("");
            self.reload();
            self.sel = Some(r.id);
            view::reveal(self);
        } else {
            self.save_failed();
        }
    }

    pub fn open_sheet(&mut self, id: u32) {
        if let Some(r) = self.find(id).cloned() {
            self.sel = Some(id);
            self.quick_focus = false;
            self.quick.set_focus(false);
            self.menu = None;
            self.sheet = Some(Sheet::new(&r, &self.lists, &self.clock));
        }
    }

    pub fn open_prompt(&mut self, p: Prompt) {
        self.menu = None;
        self.dialog.destructive = false;
        match &p {
            Prompt::AddList => {
                self.dialog.set_input(Some(tr("rem.new_list")));
                self.dialog.open_tagged(0, tr("rem.new_list"), tr("rem.list_name"), &[tr("rem.create"), tr("rem.cancel")]);
            }
            Prompt::RenameList(old) => {
                self.dialog.set_input(Some(old));
                self.dialog.open_tagged(0, tr("rem.rename"), tr("rem.list_name"), &[tr("rem.rename"), tr("rem.cancel")]);
            }
            Prompt::DeleteList(name) => {
                self.dialog.set_input(None);
                self.dialog.destructive = true;
                self.dialog.open_tagged(0, tr("rem.delete_list_title"), &trf("rem.delete_list_body", name), &[tr("rem.delete"), tr("rem.cancel")]);
            }
            _ => {}
        }
        self.prompt = p;
    }

    /// A prompt button was chosen (`0` = the primary action).
    pub fn on_prompt(&mut self, choice: usize) {
        let p = core::mem::replace(&mut self.prompt, Prompt::None);
        if choice != 0 {
            return;
        }
        let name = String::from(self.dialog.input_value().trim());
        match p {
            Prompt::AddList => {
                if name.is_empty() {
                    return;
                }
                if self.lists.iter().any(|l| *l == name) {
                    self.info(tr("rem.name_taken"));
                } else if store::add_list(&name) {
                    self.reload();
                    self.set_view(View::List(name));
                } else {
                    self.save_failed();
                }
            }
            Prompt::RenameList(old) => {
                if name.is_empty() || name == old {
                    return;
                }
                if self.lists.iter().any(|l| *l == name) {
                    self.info(tr("rem.name_taken"));
                } else if store::rename_list(&old, &name) {
                    if self.view == View::List(old) {
                        self.view = View::List(name);
                    }
                    self.reload();
                } else {
                    self.save_failed();
                }
            }
            Prompt::DeleteList(name) => {
                if store::delete_list(&name) {
                    if self.view == View::List(name) {
                        self.view = View::List(String::new());
                    }
                    self.reload();
                } else {
                    self.save_failed();
                }
            }
            _ => {}
        }
    }

    fn info(&mut self, msg: &str) {
        self.prompt = Prompt::Info;
        self.dialog.set_input(None);
        self.dialog.destructive = false;
        self.dialog.open_tagged(0, tr("app.reminders"), msg, &[tr("rem.ok")]);
    }

    pub fn menu_items(&self, target: &MenuFor) -> Vec<Option<(&'static str, MAct)>> {
        match target {
            MenuFor::List(_) => alloc::vec![Some(("rem.rename_list", MAct::Rename)), None, Some(("rem.delete_list", MAct::DeleteList))],
            MenuFor::Item(id) => {
                let done = self.find(*id).map_or(false, |r| r.done);
                alloc::vec![
                    Some(("rem.show_details", MAct::Details)),
                    Some((if done { "rem.mark_undone" } else { "rem.mark_done" }, MAct::Toggle)),
                    None,
                    Some(("rem.delete", MAct::Delete)),
                ]
            }
        }
    }

    pub fn menu_act(&mut self, act: MAct) {
        let Some(m) = self.menu.take() else { return };
        match (m.target, act) {
            (MenuFor::List(l), MAct::Rename) => self.open_prompt(Prompt::RenameList(l)),
            (MenuFor::List(l), MAct::DeleteList) => self.open_prompt(Prompt::DeleteList(l)),
            (MenuFor::Item(id), MAct::Details) => self.open_sheet(id),
            (MenuFor::Item(id), MAct::Toggle) => self.toggle(id),
            (MenuFor::Item(id), MAct::Delete) => self.delete(id),
            _ => {}
        }
    }

    /// Selection step (↑/↓) through the visible reminders.
    pub fn step_sel(&mut self, dir: i32) {
        let ids = self.visible_ids();
        if ids.is_empty() {
            return;
        }
        let cur = self.sel.and_then(|s| ids.iter().position(|&i| i == s));
        let next = match cur {
            None => if dir > 0 { 0 } else { ids.len() - 1 },
            Some(p) => (p as i32 + dir).clamp(0, ids.len() as i32 - 1) as usize,
        };
        self.sel = Some(ids[next]);
        view::reveal(self);
    }

    pub fn step_view(&mut self, dir: i32) {
        let views = self.all_views();
        let cur = views.iter().position(|v| *v == self.view).unwrap_or(0) as i32;
        let n = views.len() as i32;
        let next = (cur + dir).rem_euclid(n) as usize;
        self.set_view(views[next].clone());
    }

    pub fn focus_quick(&mut self, on: bool) {
        let on = on && self.view != View::Completed;
        self.quick_focus = on;
        self.quick.set_focus(on);
    }

    /// Drop lingering completed rows whose time is up. True if any left.
    pub fn expire(&mut self) -> bool {
        let t = now_ms();
        let before = self.completing.len();
        self.completing.retain(|(_, s)| t - s < LINGER_MS);
        if self.completing.len() != before {
            self.rebuild();
            return true;
        }
        false
    }
}

/// Display name of a list ("" = the default list).
pub fn list_title(l: &str) -> String {
    if l.is_empty() { String::from(tr("rem.default_list")) } else { String::from(l) }
}

// ── Input ────────────────────────────────────────────────────────────────────
fn handle_mouse(st: &mut State, kind: u8, mx: i32, my: i32, btn: u8) -> bool {
    if kind == wsproto::MOUSE_AUX_RELEASE {
        return false;
    }
    if st.dialog.is_open() {
        st.dialog.set_bounds(Rect::new(0, 0, st.vw as u32, st.vh as u32));
        let r = if kind == wsproto::MOUSE_PRESS {
            // A Shift+press in the name field extends its selection.
            st.dialog.press_at(mx, my, st.mods & sys::KMOD_SHIFT != 0)
        } else {
            st.dialog.on_event(&EventCtx::from_ws_mouse(kind, mx, my, btn))
        };
        return match r {
            WidgetEvent::Selected(i) => {
                st.on_prompt(i);
                true
            }
            WidgetEvent::None => false,
            _ => true,
        };
    }
    if st.sheet.is_some() {
        if kind == wsproto::MOUSE_AUX_PRESS {
            return false;
        }
        let mut sh = st.sheet.take().unwrap();
        let out = sh.on_mouse(st, kind, mx, my, btn);
        match out {
            sheet::Out::Keep(d) => {
                st.sheet = Some(sh);
                return d;
            }
            sheet::Out::Close => {}
            sheet::Out::Save => sh.commit(st),
            sheet::Out::Delete => {
                let id = sh.id();
                st.delete(id);
            }
        }
        return true;
    }
    if st.menu.is_some() {
        let (card, items) = view::menu_card(st);
        let hot = menu_style::row_at_of(card, items.iter().map(|r| r.is_none()), mx, my).map_or(-1, |i| i as i32);
        match kind {
            wsproto::MOUSE_MOVE => {
                let m = st.menu.as_mut().unwrap();
                if m.hot != hot {
                    m.hot = hot;
                    return true;
                }
                return false;
            }
            wsproto::MOUSE_PRESS | wsproto::MOUSE_AUX_PRESS => {
                if hot >= 0 {
                    if let Some(Some((_, act))) = items.get(hot as usize) {
                        st.menu_act(*act);
                    }
                } else {
                    st.menu = None;
                }
                return true;
            }
            _ => return false,
        }
    }
    let hit = view::hit_test(st, mx, my);
    match kind {
        wsproto::MOUSE_MOVE => {
            let mut dirty = false;
            if st.quick_focus && btn & wsproto::MOUSE_LEFT != 0 {
                // Drag-selecting in the quick-add field.
                st.quick.on_event(&EventCtx::from_ws_mouse(kind, mx, my, btn));
                dirty = true;
            }
            if hit != st.hover {
                st.hover = hit;
                dirty = true;
            }
            dirty
        }
        wsproto::MOUSE_PRESS => {
            let mut dirty = true;
            if hit != Hit::Quick {
                st.focus_quick(false);
            }
            match hit {
                Hit::Smart(i) => {
                    let v = [View::Today, View::Scheduled, View::All, View::Completed][i as usize % 4].clone();
                    st.set_view(v);
                }
                Hit::List(i) => {
                    let l = if i == 0 { String::new() } else { st.lists.get(i - 1).cloned().unwrap_or_default() };
                    st.set_view(View::List(l));
                }
                Hit::AddList => st.open_prompt(Prompt::AddList),
                Hit::Check(id) => {
                    st.sel = Some(id);
                    st.toggle(id);
                }
                Hit::Row(id) => st.open_sheet(id),
                Hit::Clear => {
                    let only = if let View::List(l) = &st.view { Some(l.clone()) } else { None };
                    if store::clear_completed(only.as_deref()) > 0 {
                        st.reload();
                    }
                }
                Hit::Quick => {
                    st.focus_quick(true);
                    // Click places the caret (double = word, triple = all);
                    // Shift+click extends the selection. A click beside the
                    // field (the + glyph) just focuses it.
                    if st.quick.bounds.contains(mx, my) {
                        let shift = st.mods & sys::KMOD_SHIFT != 0;
                        st.quick.press_at(mx, my, shift);
                    }
                }
                Hit::None => {
                    dirty = st.sel.take().is_some() || dirty;
                }
            }
            dirty
        }
        wsproto::MOUSE_AUX_PRESS => {
            let target = match hit {
                Hit::List(i) if i > 0 => st.lists.get(i - 1).cloned().map(MenuFor::List),
                Hit::Row(id) | Hit::Check(id) => {
                    st.sel = Some(id);
                    Some(MenuFor::Item(id))
                }
                _ => None,
            };
            if let Some(t) = target {
                st.menu = Some(Menu { target: t, at: (mx, my), hot: -1, w: 220 });
                return true;
            }
            false
        }
        _ => {
            if st.quick_focus {
                let ev = EventCtx::from_ws_mouse(kind, mx, my, btn);
                st.quick.on_event(&ev);
                return true;
            }
            false
        }
    }
}

/// The pointer shape at (mx, my): the I-beam over an editable field.
fn pointer_shape(st: &State, mx: i32, my: i32) -> u8 {
    if st.dialog.is_open() {
        return sys::cursor_wire(st.dialog.cursor_hint(mx, my));
    }
    let text = if let Some(sh) = st.sheet.as_ref() {
        sh.text_at(mx, my)
    } else {
        st.menu.is_none() && view::hit_test(st, mx, my) == Hit::Quick && st.quick.bounds.contains(mx, my)
    };
    if text { wsproto::CURSOR_TEXT } else { wsproto::CURSOR_ARROW }
}

fn handle_scroll(st: &mut State, x: i32, y: i32, delta: i32) -> bool {
    if st.dialog.is_open() || st.menu.is_some() {
        return false;
    }
    if let Some(sh) = st.sheet.as_mut() {
        return sh.on_scroll(x, y, delta);
    }
    let lx = st.rtl_x(x);
    let step = delta * 48;
    if lx < view::SB_W {
        let max = view::max_sb_scroll(st);
        let n = (st.sb_scroll - step).clamp(0, max);
        let ch = n != st.sb_scroll;
        st.sb_scroll = n;
        return ch;
    }
    let _ = y;
    let max = view::max_scroll(st);
    let n = (st.scroll - step).clamp(0, max);
    let ch = n != st.scroll;
    st.scroll = n;
    ch
}

fn letter(k: &sys::KeyEvent, c: u8) -> bool {
    k.code == sys::KEY_A + (c - b'a')
}

fn handle_key(st: &mut State, k: &sys::KeyEvent) -> bool {
    let ctrl = k.mods & sys::KMOD_CTRL != 0;
    // Modal prompt.
    if st.dialog.is_open() {
        if k.code == sys::KEY_ESC {
            st.dialog.close();
            st.on_prompt(usize::MAX);
            return true;
        }
        // The field takes the full editing model; Enter chooses the first button.
        st.dialog.key_event(k);
        if let Some(i) = st.dialog.take_choice() {
            st.on_prompt(i);
        }
        return true;
    }
    if let Some(mut sh) = st.sheet.take() {
        match sh.on_key(st, k) {
            sheet::Out::Keep(d) => {
                st.sheet = Some(sh);
                return d;
            }
            sheet::Out::Close => {}
            sheet::Out::Save => sh.commit(st),
            sheet::Out::Delete => {
                let id = sh.id();
                st.delete(id);
            }
        }
        return true;
    }
    if let Some(target) = st.menu.as_ref().map(|m| m.target.clone()) {
        let items = st.menu_items(&target);
        let m = st.menu.as_mut().unwrap();
        match k.code {
            sys::KEY_ESC => st.menu = None,
            sys::KEY_UP | sys::KEY_DOWN => {
                let flags: Vec<bool> = items.iter().map(|r| r.is_some()).collect();
                m.hot = menu_style::step(&flags, m.hot, if k.code == sys::KEY_UP { -1 } else { 1 });
            }
            sys::KEY_ENTER | sys::KEY_SPACE => {
                if let Some(Some((_, act))) = usize::try_from(m.hot).ok().and_then(|h| items.get(h)) {
                    let act = *act;
                    st.menu_act(act);
                }
            }
            _ => return false,
        }
        return true;
    }
    // Global chords.
    if ctrl && letter(k, b'n') {
        st.focus_quick(true);
        return true;
    }
    if ctrl && (k.code == sys::KEY_UP || k.code == sys::KEY_DOWN) {
        st.step_view(if k.code == sys::KEY_UP { -1 } else { 1 });
        return true;
    }
    if st.quick_focus {
        match k.code {
            sys::KEY_ENTER => {
                st.quick_add();
                return true;
            }
            sys::KEY_ESC => {
                st.quick.set_text("");
                st.focus_quick(false);
                return true;
            }
            sys::KEY_TAB => {
                st.focus_quick(false);
                if st.sel.is_none() {
                    st.step_sel(1);
                }
                return true;
            }
            sys::KEY_UP if st.quick.value().is_empty() => {
                st.focus_quick(false);
                st.step_sel(-1);
                return true;
            }
            _ => {}
        }
        // Caret/selection keys, word jumps, Home/End, clipboard, undo and
        // typing: the shared line editor.
        return st.quick.key_event(k) != EditResult::Ignored;
    }
    match k.code {
        sys::KEY_UP => st.step_sel(-1),
        sys::KEY_DOWN => st.step_sel(1),
        sys::KEY_HOME => {
            st.sel = None;
            st.step_sel(1);
        }
        sys::KEY_END => {
            st.sel = None;
            st.step_sel(-1);
        }
        sys::KEY_SPACE => match st.sel {
            Some(id) => st.toggle(id),
            None => {
                st.focus_quick(true);
            }
        },
        sys::KEY_DELETE | sys::KEY_BACKSPACE => match st.sel {
            Some(id) => st.delete(id),
            None => return false,
        },
        sys::KEY_ENTER => match st.sel {
            Some(id) => st.open_sheet(id),
            None => st.focus_quick(true),
        },
        sys::KEY_TAB => st.focus_quick(true),
        sys::KEY_ESC => {
            if st.sel.take().is_none() {
                return false;
            }
        }
        _ => {
            // Typing starts a new reminder.
            let printable = !ctrl && k.ch >= 0x20 && k.ch != 0x7F && st.view != View::Completed;
            if !printable {
                return false;
            }
            st.focus_quick(true);
            for &b in k.text() {
                st.quick.on_key(b);
            }
        }
    }
    true
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    mikro_gui::apptheme::init();
    sys::debug(b"[reminders] starting");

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
    let mut phys = ((W * us() as u32).min(sw), (H * us() as u32).min(sh));
    let reg = wsproto::register_ex(phys.0 as u16, phys.1 as u16, sw as u16, shm as u64, b"Reminders", wsproto::REG_KEY_EVENTS, 0);
    sys::display_send_to(server, reg.as_slice());
    let mut window_id = 0u32;
    let mut buf = [0u8; 512];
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
    if let Some(f) = sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0").and_then(|b| ttf::Ttf::load(&b)) {
        canvas.set_ttf(f);
    }
    canvas.load_fallback_fonts();

    let clock = Clock::load();
    let mut st = State {
        items: Vec::new(),
        lists: Vec::new(),
        view: View::Today,
        rows: Vec::new(),
        sel: None,
        scroll: 0,
        sb_scroll: 0,
        hover: Hit::None,
        quick: TextInput::new(tr("rem.new_reminder")),
        quick_focus: false,
        completing: Vec::new(),
        sheet: None,
        menu: None,
        dialog: Dialog::new("", "", &[tr("rem.ok")]),
        prompt: Prompt::None,
        gen: 0,
        clock,
        vw: phys.0 as i32 / us(),
        vh: phys.1 as i32 / us(),
        minute: clock.now() / 60,
        mods: 0,
    };
    store::changed_since(&mut st.gen);
    st.reload();
    // Start where there is something to see.
    if st.count(&View::Today) == 0 {
        st.set_view(View::List(String::new()));
    }

    let mut redraw = |canvas: &mut Canvas, st: &mut State| {
        view::render(canvas, st);
        if let Some((y0, y1)) = canvas.resolve_downsample_diff(ss() as u32, shm_px, sw) {
            sys::display_send_to(server, wsproto::commit(window_id, 0, y0 as u16, (st.vw * us()) as u16, (y1 - y0) as u16).as_slice());
        }
    };
    redraw(&mut canvas, &mut st);

    let mut last_poll = now_ms();
    let mut pointer = sys::PointerShape::new();
    loop {
        let mut dirty = false;
        loop {
            let (n, _from) = sys::msgrecv_from_server(&mut buf);
            if n == 0 {
                break;
            }
            let m = &buf[..n];
            match wsproto::tag(m) {
                wsproto::KEYEV => {
                    let (_wid, k) = wsproto::parse_keyev(m);
                    st.mods = k.mods;
                    if k.down() && handle_key(&mut st, &k) {
                        dirty = true;
                    }
                }
                wsproto::KEY => {
                    // Not sent to a KEYEV client; typed text just in case.
                    let (_wid, bytes) = wsproto::parse_key(m);
                    if st.quick_focus {
                        for &b in bytes {
                            dirty |= st.quick.on_key(b);
                        }
                    }
                }
                wsproto::MOUSE => {
                    let (kind, _wid, mx, my, btn) = wsproto::parse_mouse(m);
                    let (mx, my) = (mx as i32 / us(), my as i32 / us());
                    if handle_mouse(&mut st, kind, mx, my, btn) {
                        dirty = true;
                    }
                    pointer.set(server, window_id, pointer_shape(&st, mx, my));
                }
                wsproto::SCROLL => {
                    let (_wid, x, y, delta) = wsproto::parse_scroll(m);
                    if handle_scroll(&mut st, x as i32 / us(), y as i32 / us(), delta as i32) {
                        dirty = true;
                    }
                }
                wsproto::RESIZE => {
                    let (_wid, rw, rh) = wsproto::parse_resize(m);
                    let (nw, nh) = wsproto::clamp_resize(rw, rh, sw, sh);
                    if (nw, nh) != phys {
                        phys = (nw, nh);
                        canvas.resize(nw * ss() as u32, nh * ss() as u32);
                        st.vw = nw as i32 / us();
                        st.vh = nh as i32 / us();
                        st.rebuild();
                        redraw(&mut canvas, &mut st);
                        sys::display_send_to(server, wsproto::commit(window_id, 0, 0, nw as u16, nh as u16).as_slice());
                    }
                }
                wsproto::CLOSEREQ => {
                    // Edits in an open sheet are kept, like closing it with Done.
                    if let Some(sh) = st.sheet.take() {
                        sh.commit(&mut st);
                    }
                    sys::display_send_to(server, wsproto::close(window_id).as_slice());
                    let _ = sys::shm_detach(shm as u64);
                    sys::exit(0);
                }
                _ => {}
            }
        }
        let t = now_ms();
        // Completion animation frames, then the row leaves.
        if !st.completing.is_empty() {
            st.expire();
            dirty = true;
        }
        if t - last_poll >= POLL_MS {
            last_poll = t;
            if store::changed_since(&mut st.gen) {
                st.reload();
                dirty = true;
            }
            let minute = st.clock.now() / 60;
            if minute != st.minute {
                st.minute = minute;
                st.clock = Clock::load();
                st.rebuild();
                dirty = true;
            }
        }
        if mikro_gui::apptheme::poll() {
            st.vw = phys.0 as i32 / us();
            st.vh = phys.1 as i32 / us();
            st.clock = Clock::load();
            st.rebuild();
            // The quick-add placeholder follows the language.
            st.quick.set_placeholder(tr("rem.new_reminder"));
            if let Some(sh) = st.sheet.as_mut() {
                sh.relabel(&st.lists);
            }
            dirty = true;
        }
        if dirty {
            redraw(&mut canvas, &mut st);
        }
        sys::sleep(1);
    }
}
