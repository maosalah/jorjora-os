//! MikroOS Calendar — month / week / day views, an upcoming-events list and
//! an event editor (window-server client).
//!
//! Events live in the shared store [`mikro_gui::pim::events`]
//! (`~/.calendar/events`), which the desktop calendar widget and the desktop
//! agent (event alerts) read too; the app reloads it live whenever another
//! process changes it (`changed_since`).
//!
//! * **Month** (default): weeks start on the locale's first weekday, today is
//!   circled, up to as many event chips as fit per day plus "+k more".
//!   Click a day to select it, double-click it for a new event, click the day
//!   number or "+k more" for the day view.
//! * **Week / Day**: a time grid (hour lines, all-day strip, overlapping
//!   events side by side, the current-time line). Double-click an empty slot
//!   for a new event at that time; drag an event to move it (15-minute steps,
//!   across days in the week view; all-day chips move by days).
//! * **Upcoming**: the next 60 days as an agenda list.
//! * The editor sheet: title, location, all-day, start / end date + time,
//!   repeat (+ end date), alert, colour, notes; Save / Delete / Cancel, with
//!   validation (end ≥ start). Editing or dragging one occurrence of a
//!   repeating event changes the whole series (no per-occurrence exceptions).
//!
//! Keyboard: ←/→ previous / next day (mirrored in RTL), ↑/↓ a week (month
//! view) or scroll, PgUp / PgDn previous / next period, T (or Home) today,
//! N new event, 1 / 2 / 3 / 4 Day / Week / Month / Upcoming, Enter opens the
//! selected event, Delete deletes it (after a confirmation), Esc deselects.
//! In the editor: Tab / Shift+Tab between text fields, Enter (Ctrl+Enter in
//! the notes) saves, Esc cancels.
//!
//! Renders at 1× (× the system UI scale) and commits only changed rows; the
//! calendar behind an open editor is not repainted while typing. Painting
//! records every clickable rect, and hit-testing reads those, so the two
//! can't disagree (also in right-to-left layouts).

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

pub const GUI_HEAP_SIZE: usize = 32 * 1024 * 1024;

use mikro_gui::sys;
#[path = "../../src/rt.rs"]
mod rt;
use mikro_gui::apptheme::{self, pick};
use mikro_gui::canvas::Canvas;
use mikro_gui::design;
use mikro_gui::desktop_config::DesktopConfig;
use mikro_gui::i18n::{self, is_rtl, mirror_x, tr, trf, DateTime, Locale};
use mikro_gui::pim::events::{self as store, Event};
use mikro_gui::ttf;
use mikro_gui::widget::{self, menu_style, tpx, DatePicker, Dialog, DrawCtx, EventCtx, Rect, EditResult, Switch, TextArea, TextAreaStyle, TextInput, Widget, WidgetEvent};
use mikro_gui::wsproto;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI64, Ordering};

const W: u32 = 980;
const H: u32 = 700;
const DAY: i64 = 86_400;
/// Days the Upcoming list covers.
const UPCOMING_DAYS: i64 = 60;
/// Drag threshold (logical px) before a press on an event becomes a move.
const DRAG_SLOP: i32 = 5;

// ── Settings mirrored from desktop.conf ─────────────────────────────────────
static TZ: AtomicI64 = AtomicI64::new(0);
static H24: AtomicBool = AtomicBool::new(true);
static DBL_MS: AtomicI64 = AtomicI64::new(400);

fn tz() -> i64 {
    TZ.load(Ordering::Relaxed)
}
fn h24() -> bool {
    H24.load(Ordering::Relaxed)
}

// ── Palette ─────────────────────────────────────────────────────────────────
#[allow(non_snake_case)]
fn BG() -> u32 { pick(0xFFFFFF, 0x17191F) }
#[allow(non_snake_case)]
fn BAR_BG() -> u32 { pick(0xF5F6FA, 0x1B1E28) }
#[allow(non_snake_case)]
fn FG() -> u32 { pick(0x1B2230, 0xE3E6EE) }
#[allow(non_snake_case)]
fn MUTED() -> u32 { pick(0x6A7286, 0x9498A8) }
#[allow(non_snake_case)]
fn FAINT() -> u32 { pick(0xA6ACBA, 0x5C6070) }
#[allow(non_snake_case)]
fn DIVIDER() -> u32 { pick(0xE4E6EE, 0x2A2E3A) }
#[allow(non_snake_case)]
fn HOUR_LINE() -> u32 { pick(0xECEEF3, 0x252833) }
#[allow(non_snake_case)]
fn OTHER_BG() -> u32 { pick(0xF8F9FB, 0x1B1D24) }
#[allow(non_snake_case)]
fn BTN_BG() -> u32 { pick(0xE8EAF1, 0x2A2E3A) }
#[allow(non_snake_case)]
fn BTN_HOVER() -> u32 { pick(0xDCDFE8, 0x343949) }
#[allow(non_snake_case)]
fn SEG_ON() -> u32 { pick(0xFFFFFF, 0x434858) }
#[allow(non_snake_case)]
fn ACCENT() -> u32 { design::color::accent() }
#[allow(non_snake_case)]
fn SEL_BG() -> u32 { design::mix(BG(), ACCENT(), if apptheme::dark() { 46 } else { 28 }) }
#[allow(non_snake_case)]
fn TODAY_COL() -> u32 { design::mix(BG(), ACCENT(), if apptheme::dark() { 16 } else { 10 }) }
#[allow(non_snake_case)]
fn SHEET_BG() -> u32 { pick(0xFFFFFF, 0x22252E) }
#[allow(non_snake_case)]
fn FIELD_BG() -> u32 { pick(0xF1F3F8, 0x2A2D38) }
#[allow(non_snake_case)]
fn FIELD_RING() -> u32 { pick(0xD3D8E4, 0x3A3F4E) }
#[allow(non_snake_case)]
fn DANGER() -> u32 { pick(0xD33A3A, 0xF0716B) }
const NOW_RED: u32 = 0xE5484D;

/// System UI scale (1 or 2): logical px = window px ÷ scale.
fn us() -> i32 {
    apptheme::ui_scale()
}
/// Scaled text height for base size `px`.
fn th(px: i32) -> i32 {
    tpx(px as u32) as i32
}
fn tb_h() -> i32 {
    52.max(th(14) + 30)
}
fn chip_h() -> i32 {
    th(12) + 6
}
fn hour_h() -> i32 {
    44.max(th(12) * 3 + 8)
}

// ── Drawing pen (logical units → device pixels) ─────────────────────────────
struct Pen<'a> {
    c: &'a mut Canvas,
    s: i32,
}
impl<'a> Pen<'a> {
    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, col: u32) {
        if w > 0 && h > 0 {
            self.c.fill_rect(x * self.s, y * self.s, (w * self.s) as u32, (h * self.s) as u32, col);
        }
    }
    fn rr(&mut self, r: Rect, rad: i32, col: u32) {
        if r.w > 0 && r.h > 0 {
            self.c.fill_round_rect_aa(r.x * self.s, r.y * self.s, r.w * self.s as u32, r.h * self.s as u32, (rad * self.s) as u32, col);
        }
    }
    fn ring(&mut self, r: Rect, rad: i32, col: u32) {
        if r.w > 0 && r.h > 0 {
            self.c.stroke_round_rect_aa(r.x * self.s, r.y * self.s, r.w * self.s as u32, r.h * self.s as u32, (rad * self.s) as u32, col);
        }
    }
    fn circle(&mut self, cx: i32, cy: i32, r: i32, col: u32) {
        self.c.fill_circle_aa(cx * self.s, cy * self.s, (r * self.s).max(1) as u32, col);
    }
    fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, col: u32) {
        let s = self.s;
        self.c.stroke_line_aa(x0 * s, y0 * s, x1 * s, y1 * s, (s * 3 / 2).max(1) as u32, col);
    }
    fn measure(&mut self, t: &str, px: i32) -> i32 {
        self.c.measure_text_px(t, (th(px) * self.s).max(1) as u32) / self.s
    }
    fn text(&mut self, x: i32, y: i32, t: &str, col: u32, px: i32) {
        self.c.draw_text_px(x * self.s, y * self.s, t, col, (th(px) * self.s).max(1) as u32);
    }
    fn text_c(&mut self, cx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px);
        self.text(cx - w / 2, y, t, col, px);
    }
    /// Text in `[x, x+w)` from the leading edge, clipped (no ellipsis — cheap).
    fn text_lead(&mut self, x: i32, w: i32, y: i32, t: &str, col: u32, px: i32) {
        if w <= 0 || t.is_empty() {
            return;
        }
        let tw = self.measure(t, px);
        let s = self.s;
        let old = self.c.push_clip(x * s, y * s, (w * s) as u32, ((th(px) + 8) * s) as u32);
        let tx = if is_rtl() { x + w - tw } else { x };
        self.text(tx, y, t, col, px);
        self.c.restore_clip(old);
    }
    /// `t` shortened with "…" to fit `max_w` (binary search: few measures).
    fn elide(&mut self, t: &str, px: i32, max_w: i32) -> String {
        if self.measure(t, px) <= max_w {
            return String::from(t);
        }
        let chars: Vec<char> = t.chars().collect();
        let (mut lo, mut hi) = (0usize, chars.len());
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            let s: String = chars[..mid].iter().collect::<String>() + "…";
            if self.measure(&s, px) <= max_w {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        chars[..lo].iter().collect::<String>() + "…"
    }
    fn clip(&mut self, r: Rect) -> (i32, i32, i32, i32) {
        let s = self.s;
        self.c.push_clip(r.x * s, r.y * s, r.w * s as u32, r.h * s as u32)
    }
}

// ── Date helpers ────────────────────────────────────────────────────────────
fn now() -> i64 {
    sys::gettime()
}
fn now_ms() -> i64 {
    sys::vdso_uptime_ms()
}
fn today() -> i64 {
    store::local_day(now(), tz())
}
fn day_start(day: i64) -> i64 {
    store::day_start_utc(day, tz())
}
fn dt_of_day(day: i64) -> DateTime {
    let (y, m, d) = store::civil_from_days(day);
    DateTime { year: y, month: m as u8, day: d as u8, weekday: store::weekday_of_day(day) as u8, hour: 0, minute: 0, second: 0 }
}
/// (local day, minute of the day) of a UTC instant.
fn local_dm(utc: i64) -> (i64, i32) {
    let l = utc + tz();
    (l.div_euclid(DAY), (l.rem_euclid(DAY) / 60) as i32)
}
fn time_of_min(min: i32) -> String {
    let m = min.rem_euclid(1440);
    i18n::fmt().time((m / 60) as u8, (m % 60) as u8, h24())
}
fn time_of(utc: i64) -> String {
    time_of_min(local_dm(utc).1)
}
fn first_wd() -> i64 {
    i18n::fmt().first_weekday() as i64
}
fn week_start(day: i64) -> i64 {
    day - (store::weekday_of_day(day) as i64 + 7 - first_wd()) % 7
}
fn num(n: i64) -> String {
    i18n::fmt().digits(&alloc::format!("{}", n))
}
fn month_title(day: i64) -> String {
    let (y, m, _) = store::civil_from_days(day);
    alloc::format!("{} {}", i18n::fmt().month_name(m as u8), num(y))
}
fn week_title(ws: i64) -> String {
    let f = i18n::fmt();
    let we = ws + 6;
    let (y1, m1, d1) = store::civil_from_days(ws);
    let (y2, m2, d2) = store::civil_from_days(we);
    let en = f.loc == Locale::En;
    if y1 != y2 {
        alloc::format!("{} – {}", f.date_medium(&dt_of_day(ws)), f.date_medium(&dt_of_day(we)))
    } else if m1 == m2 {
        if en {
            alloc::format!("{} {} – {}, {}", f.month_short(m1 as u8), num(d1 as i64), num(d2 as i64), num(y1))
        } else {
            alloc::format!("{} – {} {} {}", num(d1 as i64), num(d2 as i64), f.month_short(m1 as u8), num(y1))
        }
    } else if en {
        alloc::format!("{} {} – {} {}, {}", f.month_short(m1 as u8), num(d1 as i64), f.month_short(m2 as u8), num(d2 as i64), num(y1))
    } else {
        alloc::format!("{} {} – {} {} {}", num(d1 as i64), f.month_short(m1 as u8), num(d2 as i64), f.month_short(m2 as u8), num(y1))
    }
}
/// Same day-of-month `months` away (clamped to the month's length).
fn add_months(day: i64, months: i64) -> i64 {
    let (y, m, d) = store::civil_from_days(day);
    let m0 = y * 12 + m as i64 - 1 + months;
    let (ny, nm) = (m0.div_euclid(12), (m0.rem_euclid(12) + 1) as u32);
    store::days_from_civil(ny, nm, d.min(store::days_in_month(ny, nm)))
}

// ── State ───────────────────────────────────────────────────────────────────
#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Day,
    Week,
    Month,
    Upcoming,
}
const VIEWS: [View; 4] = [View::Day, View::Week, View::Month, View::Upcoming];
fn view_label(v: View) -> &'static str {
    match v {
        View::Day => tr("calendar.view_day"),
        View::Week => tr("calendar.view_week"),
        View::Month => tr("calendar.view_month"),
        View::Upcoming => tr("calendar.upcoming"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    None,
    Today,
    Prev,
    Next,
    Tab(View),
    New,
    /// A month-view day cell (local day).
    Cell(i64),
    /// A day's number / column header → day view.
    DayNum(i64),
    More(i64),
    /// An event chip / block / row: (series id, occurrence start, day drawn on).
    Ev(u32, i64, i64),
    /// The time-grid background (week / day).
    Grid,
    /// The all-day strip background (week / day).
    Strip,
    // Editor controls.
    EdStartTime,
    EdEndTime,
    EdRepeat,
    EdEndRepeat,
    EdAlert,
    EdColor(u8),
    EdSave,
    EdCancel,
    EdDelete,
}
impl Hit {
    /// Hits drawn with a hover state (repaint when the pointer enters / leaves).
    fn hoverable(self) -> bool {
        matches!(self, Hit::Today | Hit::Prev | Hit::Next | Hit::Tab(_) | Hit::New | Hit::EdSave | Hit::EdCancel | Hit::EdDelete | Hit::More(_))
    }
}

/// Time-grid geometry of the last paint (week / day), shared with hit-testing.
#[derive(Clone, Copy)]
struct Grid {
    first_day: i64,
    ncols: i32,
    gutter_w: i32,
    /// Timed area viewport.
    body: Rect,
    strip: Rect,
    hour_h: i32,
    scroll: i32,
}
impl Grid {
    const fn empty() -> Grid {
        Grid { first_day: 0, ncols: 0, gutter_w: 0, body: Rect::new(0, 0, 0, 0), strip: Rect::new(0, 0, 0, 0), hour_h: 44, scroll: 0 }
    }
    /// Column `i` (0 = first day) spanning `y`..`y+h`, mirrored in RTL.
    fn col(&self, i: i32, ww: i32, y: i32, h: i32) -> Rect {
        let avail = ww - self.gutter_w;
        let cw = avail / self.ncols.max(1);
        let lx = self.gutter_w + i * cw;
        let w = if i == self.ncols - 1 { ww - lx } else { cw };
        Rect::new(mirror_x(lx, w, 0, ww), y, w.max(0) as u32, h.max(0) as u32)
    }
    fn day_at(&self, x: i32, ww: i32) -> Option<i64> {
        (0..self.ncols).find(|&i| {
            let r = self.col(i, ww, 0, 1);
            x >= r.x && x < r.x + r.w as i32
        })
        .map(|i| self.first_day + i as i64)
    }
    fn y_of_min(&self, m: i64) -> i32 {
        self.body.y + (m * self.hour_h as i64 / 60) as i32 - self.scroll
    }
    fn min_at(&self, y: i32) -> i64 {
        ((y - self.body.y + self.scroll) as i64 * 60 / self.hour_h.max(1) as i64).clamp(0, 1439)
    }
}

struct Press {
    hit: Hit,
    x: i32,
    y: i32,
    dragging: bool,
    /// Current move (seconds) while dragging.
    delta: i64,
    /// Pressed in the time grid (minute steps) vs. day steps.
    timed: bool,
}

struct State {
    view: View,
    sel_day: i64,
    today: i64,
    series: Vec<Event>,
    gen: u64,
    /// Bumped whenever `series` or the time zone changes (occurrence cache key).
    version: u64,
    occ: Vec<Event>,
    occ_key: (i64, i64, u64),
    ww: i32,
    wh: i32,
    hits: Vec<(Rect, Hit)>,
    hover: Hit,
    grid: Grid,
    scroll: i32,
    /// Scroll the grid to the working day / now on the next paint.
    scroll_pending: bool,
    agenda_scroll: i32,
    sel_ev: Option<(u32, i64)>,
    press: Option<Press>,
    last_press: (i64, i32, i32),
    editor: Option<Box<Editor>>,
    confirm: Box<Dialog>,
    del_id: u32,
    /// The calendar behind an open editor must be repainted.
    bg_dirty: bool,
    minute: i64,
    /// Modifiers from the last key event (Shift+click extends a selection).
    mods: u8,
}

impl State {
    fn reload(&mut self) {
        self.series = store::load_all();
        self.version += 1;
        if let Some((id, _)) = self.sel_ev {
            if !self.series.iter().any(|e| e.id == id) {
                self.sel_ev = None;
            }
        }
        self.bg_dirty = true;
    }

    /// Visible day range `[from, to)` of the current view.
    fn range(&self) -> (i64, i64) {
        match self.view {
            View::Day => (self.sel_day, self.sel_day + 1),
            View::Week => {
                let ws = week_start(self.sel_day);
                (ws, ws + 7)
            }
            View::Month => {
                let (gs, rows) = month_grid(self.sel_day);
                (gs, gs + rows * 7)
            }
            View::Upcoming => (self.today, self.today + UPCOMING_DAYS),
        }
    }

    fn ensure_occ(&mut self) {
        let (a, b) = self.range();
        let key = (a, b, self.version);
        if key != self.occ_key {
            self.occ = store::expand(&self.series, day_start(a), day_start(b), tz());
            self.occ_key = key;
        }
    }

    fn set_view(&mut self, v: View) {
        if self.view != v {
            self.view = v;
            self.scroll_pending = true;
            self.agenda_scroll = 0;
        }
    }

    fn step_period(&mut self, dir: i64) {
        self.sel_day = match self.view {
            View::Month => add_months(self.sel_day, dir),
            View::Week => self.sel_day + 7 * dir,
            View::Day => self.sel_day + dir,
            View::Upcoming => self.sel_day,
        };
        self.sel_ev = None;
    }

    fn go_today(&mut self) {
        self.today = today();
        self.sel_day = self.today;
        self.scroll_pending = true;
        self.agenda_scroll = 0;
    }

    fn series_of(&self, id: u32) -> Option<Event> {
        self.series.iter().find(|e| e.id == id).cloned()
    }

    fn hit_at(&self, x: i32, y: i32) -> Hit {
        self.hits.iter().rev().find(|(r, _)| r.contains(x, y)).map_or(Hit::None, |(_, h)| *h)
    }
}

/// Month grid of the month containing `day`: (first grid day, number of weeks).
fn month_grid(day: i64) -> (i64, i64) {
    let (y, m, _) = store::civil_from_days(day);
    let d1 = store::days_from_civil(y, m, 1);
    let lead = (store::weekday_of_day(d1) as i64 + 7 - first_wd()) % 7;
    let dim = store::days_in_month(y, m) as i64;
    (d1 - lead, (lead + dim + 6) / 7)
}

// ── Editor ──────────────────────────────────────────────────────────────────
#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    None,
    Title,
    Loc,
    Notes,
}

struct Popup {
    kind: Hit,
    /// Card rect (set at paint).
    card: Rect,
    anchor: Rect,
    hot: i32,
    /// First visible row.
    top: i32,
}

struct Editor {
    id: u32,
    /// Start of the occurrence being edited (0 for a new event).
    occ_start: i64,
    title: Box<TextInput>,
    loc: Box<TextInput>,
    notes: Box<TextArea>,
    all_day: Box<Switch>,
    sd: Box<DatePicker>,
    ed: Box<DatePicker>,
    ud: Box<DatePicker>,
    st_min: i32,
    en_min: i32,
    color: u8,
    alert: usize,
    repeat: u8,
    until_on: bool,
    popup: Option<Popup>,
    card: Rect,
    hits: Vec<(Rect, Hit)>,
    hover: Hit,
    err: Option<&'static str>,
    /// Field rects (set by `layout`).
    r_start_time: Rect,
    r_end_time: Rect,
    r_repeat: Rect,
    r_end_repeat: Rect,
    r_alert: Rect,
    labels: Vec<(Rect, &'static str)>,
    swatches: Rect,
    buttons_y: i32,
    title_y: i32,
    err_y: i32,
}

fn picker_day(p: &DatePicker) -> i64 {
    store::days_from_civil(p.year, p.month, p.day)
}
fn set_picker(p: &mut DatePicker, day: i64) {
    let (y, m, d) = store::civil_from_days(day);
    p.year = y;
    p.month = m;
    p.day = d;
}

impl Editor {
    fn new(e: &Event, occ_start: i64) -> Box<Editor> {
        let (sd, sm) = local_dm(e.start);
        let (mut edd, mut em) = local_dm(e.end);
        if e.all_day {
            edd = store::local_day(e.end.max(e.start + 1) - 1, tz());
            em = sm;
        }
        let mut title = TextInput::new(tr("calendar.title"));
        title.set_text(&e.title);
        title.set_focus(true);
        let mut loc = TextInput::new(tr("calendar.location"));
        loc.set_text(&e.location);
        let mut notes = TextArea::new().with_style(TextAreaStyle::from_theme(&apptheme::theme()));
        notes.wrap = true;
        notes.placeholder = String::from(tr("calendar.notes"));
        notes.set_text(&e.notes);
        let mk = |day: i64| {
            let (y, m, d) = store::civil_from_days(day);
            DatePicker::new(y, m, d)
        };
        let until_day = if e.repeat_until > 0 { store::local_day(e.repeat_until - 1, tz()) } else { sd + 30 };
        let alert = store::ALERT_CHOICES.iter().position(|&a| a == e.alert_min).unwrap_or(0);
        let mut ed = Box::new(Editor {
            id: e.id,
            occ_start,
            title,
            loc,
            notes,
            all_day: Switch::new(tr("calendar.all_day"), e.all_day),
            sd: mk(sd),
            ed: mk(edd),
            ud: mk(until_day),
            st_min: sm,
            en_min: em,
            color: e.color,
            alert,
            repeat: e.repeat,
            until_on: e.repeat_until > 0,
            popup: None,
            card: Rect::new(0, 0, 0, 0),
            hits: Vec::new(),
            hover: Hit::None,
            err: None,
            r_start_time: Rect::new(0, 0, 0, 0),
            r_end_time: Rect::new(0, 0, 0, 0),
            r_repeat: Rect::new(0, 0, 0, 0),
            r_end_repeat: Rect::new(0, 0, 0, 0),
            r_alert: Rect::new(0, 0, 0, 0),
            labels: Vec::new(),
            swatches: Rect::new(0, 0, 0, 0),
            buttons_y: 0,
            title_y: 0,
            err_y: 0,
        });
        ed.validate();
        ed
    }

    /// Rebuild the widgets whose labels are fixed at construction (language change).
    fn relocalize(&mut self) {
        self.title.set_placeholder(tr("calendar.title"));
        self.loc.set_placeholder(tr("calendar.location"));
        let on = self.all_day.on;
        self.all_day = Switch::new(tr("calendar.all_day"), on);
        self.notes.placeholder = String::from(tr("calendar.notes"));
        self.notes.style = TextAreaStyle::from_theme(&apptheme::theme());
    }

    fn focus(&self) -> Focus {
        if self.title.has_focus() {
            Focus::Title
        } else if self.loc.has_focus() {
            Focus::Loc
        } else if self.notes.has_focus() {
            Focus::Notes
        } else {
            Focus::None
        }
    }
    fn set_focus(&mut self, f: Focus) {
        self.title.set_focus(f == Focus::Title);
        self.loc.set_focus(f == Focus::Loc);
        self.notes.set_focus(f == Focus::Notes);
    }

    fn start_abs(&self) -> i64 {
        picker_day(&self.sd) * 1440 + self.st_min as i64
    }
    fn end_abs(&self) -> i64 {
        picker_day(&self.ed) * 1440 + self.en_min as i64
    }
    fn set_end_abs(&mut self, abs: i64) {
        set_picker(&mut self.ed, abs.div_euclid(1440));
        self.en_min = abs.rem_euclid(1440) as i32;
    }

    /// (start, end) UTC of the edited values, or the validation message.
    fn times(&self) -> Result<(i64, i64), &'static str> {
        let (sd, edd) = (picker_day(&self.sd), picker_day(&self.ed));
        if self.all_day.on {
            if edd < sd {
                return Err("calendar.err_end");
            }
            return Ok((day_start(sd), day_start(edd + 1)));
        }
        let s = day_start(sd) + self.st_min as i64 * 60;
        let e = day_start(edd) + self.en_min as i64 * 60;
        if e < s {
            return Err("calendar.err_end");
        }
        Ok((s, e))
    }
    fn validate(&mut self) {
        self.err = self.times().err();
    }

    fn popup_labels(&self, kind: Hit) -> Vec<String> {
        match kind {
            Hit::EdStartTime | Hit::EdEndTime => (0..96).map(|i| time_of_min(i * 15)).collect(),
            Hit::EdRepeat => ["calendar.repeat_never", "calendar.repeat_daily", "calendar.repeat_weekly", "calendar.repeat_monthly", "calendar.repeat_yearly"]
                .iter()
                .map(|k| String::from(tr(k)))
                .collect(),
            Hit::EdEndRepeat => alloc::vec![String::from(tr("calendar.end_never")), String::from(tr("calendar.end_on"))],
            Hit::EdAlert => store::ALERT_CHOICES.iter().map(|&a| alert_label(a)).collect(),
            _ => Vec::new(),
        }
    }
    fn popup_selected(&self, kind: Hit) -> i32 {
        match kind {
            Hit::EdStartTime => (self.st_min + 7) / 15,
            Hit::EdEndTime => (self.en_min + 7) / 15,
            Hit::EdRepeat => self.repeat as i32,
            Hit::EdEndRepeat => self.until_on as i32,
            Hit::EdAlert => self.alert as i32,
            _ => -1,
        }
        .min(95)
    }
    fn open_popup(&mut self, kind: Hit, anchor: Rect) {
        let sel = self.popup_selected(kind);
        let n = self.popup_labels(kind).len() as i32;
        let vis = popup_rows(n);
        let top = (sel - vis / 2).clamp(0, (n - vis).max(0));
        self.popup = Some(Popup { kind, card: Rect::new(0, 0, 0, 0), anchor, hot: sel, top });
    }
    fn pick(&mut self, kind: Hit, i: i32) {
        match kind {
            Hit::EdStartTime => {
                let dur = self.end_abs() - self.start_abs();
                self.st_min = (i * 15).clamp(0, 1439);
                let s = self.start_abs();
                self.set_end_abs(s + dur.max(0));
            }
            Hit::EdEndTime => self.en_min = (i * 15).clamp(0, 1439),
            Hit::EdRepeat => self.repeat = i.clamp(0, 4) as u8,
            Hit::EdEndRepeat => self.until_on = i == 1,
            Hit::EdAlert => self.alert = (i.max(0) as usize).min(store::ALERT_CHOICES.len() - 1),
            _ => {}
        }
        self.validate();
    }

    fn any_overlay(&self) -> bool {
        self.popup.is_some() || self.sd.overlay_active() || self.ed.overlay_active() || self.ud.overlay_active()
    }
    /// Close any open date-picker calendar (a press far outside closes it).
    fn close_pickers(&mut self) {
        let away = EventCtx::from_ws_mouse(wsproto::MOUSE_PRESS, -10_000, -10_000, wsproto::MOUSE_LEFT);
        for p in [&mut self.sd, &mut self.ed, &mut self.ud] {
            if p.overlay_active() {
                p.on_event(&away);
            }
        }
    }

    /// Lay the sheet out in a `ww`×`wh` window (positions every widget).
    fn layout(&mut self, p: &mut Pen, ww: i32, wh: i32) {
        let cw = 540.min(ww - 24).max(280);
        let pad = 20;
        let row = 36.max(th(14) + 18);
        let gap = 10;
        let inner = cw - 2 * pad;
        let label_keys = ["calendar.starts", "calendar.ends", "calendar.repeat", "calendar.end_repeat", "calendar.alert", "calendar.color"];
        let lw = label_keys.iter().map(|k| p.measure(tr(k), 13)).max().unwrap_or(60) + 18;
        let lw = lw.clamp(80, inner / 2);
        // First pass at y = 0, then centre vertically.
        let mut y = pad;
        self.title_y = y;
        y += th(17) + 16;
        let title_r = Rect::new(pad, y, inner as u32, row as u32);
        y += row + gap;
        let loc_r = Rect::new(pad, y, inner as u32, row as u32);
        y += row + gap;
        let allday_r = Rect::new(pad, y, inner as u32, row as u32);
        y += row + gap;
        let ctl_x = pad + lw;
        let ctl_w = inner - lw;
        let date_w = 170.min(ctl_w * 3 / 5);
        let time_w = (ctl_w - date_w - 10).min(130);
        let mut labels: Vec<(Rect, &'static str)> = Vec::new();
        labels.push((Rect::new(pad, y, lw as u32, row as u32), "calendar.starts"));
        let sd_r = Rect::new(ctl_x, y, date_w as u32, row as u32);
        let st_r = Rect::new(ctl_x + date_w + 10, y, time_w.max(0) as u32, row as u32);
        y += row + gap;
        labels.push((Rect::new(pad, y, lw as u32, row as u32), "calendar.ends"));
        let ed_r = Rect::new(ctl_x, y, date_w as u32, row as u32);
        let et_r = Rect::new(ctl_x + date_w + 10, y, time_w.max(0) as u32, row as u32);
        y += row + gap;
        labels.push((Rect::new(pad, y, lw as u32, row as u32), "calendar.repeat"));
        let rep_r = Rect::new(ctl_x, y, (ctl_w.min(240)) as u32, row as u32);
        y += row + gap;
        let mut endrep_r = Rect::new(0, 0, 0, 0);
        let mut ud_r = Rect::new(0, 0, 0, 0);
        if self.repeat != 0 {
            labels.push((Rect::new(pad, y, lw as u32, row as u32), "calendar.end_repeat"));
            let w1 = (ctl_w - date_w - 10).clamp(90, 160).min(ctl_w);
            endrep_r = Rect::new(ctl_x, y, w1 as u32, row as u32);
            ud_r = Rect::new(ctl_x + w1 + 10, y, date_w.min(ctl_w - w1 - 10).max(0) as u32, row as u32);
            y += row + gap;
        }
        labels.push((Rect::new(pad, y, lw as u32, row as u32), "calendar.alert"));
        let alert_r = Rect::new(ctl_x, y, (ctl_w.min(260)) as u32, row as u32);
        y += row + gap;
        labels.push((Rect::new(pad, y, lw as u32, row as u32), "calendar.color"));
        let sw_r = Rect::new(ctl_x, y, ctl_w as u32, row as u32);
        y += row + gap;
        let notes_h = 22 * 3 + 12;
        let notes_r = Rect::new(pad, y, inner as u32, notes_h as u32);
        y += notes_h + 6;
        self.err_y = y;
        y += th(12) + 8;
        self.buttons_y = y;
        y += 34 + pad;
        let ch = y;
        let cx = (ww - cw) / 2;
        let cy = ((wh - ch) / 2).max(8);
        self.card = Rect::new(cx, cy, cw as u32, ch as u32);
        let card = self.card;
        // Shift to the card and mirror inside it for RTL.
        let place = |r: Rect| i18n::mirror_rect(Rect::new(r.x + cx, r.y + cy, r.w, r.h), card);
        self.title.bounds = place(title_r);
        self.loc.bounds = place(loc_r);
        self.all_day.bounds = place(allday_r);
        self.sd.bounds = place(sd_r);
        self.ed.bounds = place(ed_r);
        self.ud.bounds = place(ud_r);
        self.r_start_time = place(st_r);
        self.r_end_time = place(et_r);
        self.r_repeat = place(rep_r);
        self.r_end_repeat = place(endrep_r);
        self.r_alert = place(alert_r);
        self.swatches = place(sw_r);
        self.notes.bounds = place(notes_r);
        self.labels = labels.into_iter().map(|(r, k)| (place(r), k)).collect();
        self.title_y += cy;
        self.err_y += cy;
        self.buttons_y += cy;
    }
}

fn alert_label(a: i32) -> String {
    match a {
        -1 => String::from(tr("calendar.alert_none")),
        0 => String::from(tr("calendar.alert_0")),
        60 => String::from(tr("calendar.alert_1h")),
        1440 => String::from(tr("calendar.alert_1d")),
        m => trf("calendar.alert_minutes", &i18n::fmt().int(m as i64)),
    }
}
fn repeat_label(r: u8) -> &'static str {
    tr(match r {
        1 => "calendar.repeat_daily",
        2 => "calendar.repeat_weekly",
        3 => "calendar.repeat_monthly",
        4 => "calendar.repeat_yearly",
        _ => "calendar.repeat_never",
    })
}
fn popup_rows(n: i32) -> i32 {
    n.min(8)
}

// ── Rendering: toolbar ──────────────────────────────────────────────────────
fn button(p: &mut Pen, r: Rect, label: &str, hot: bool) {
    p.rr(r, 8, if hot { BTN_HOVER() } else { BTN_BG() });
    p.text_c(r.x + r.w as i32 / 2, r.y + (r.h as i32 - th(13)) / 2, label, FG(), 13);
}

/// A chevron centred in `r`, pointing left (`left`) or right.
fn chevron(p: &mut Pen, r: Rect, left: bool, col: u32) {
    let (cx, cy) = (r.x + r.w as i32 / 2, r.y + r.h as i32 / 2);
    let d = if left { 1 } else { -1 };
    p.line(cx + 2 * d, cy - 5, cx - 3 * d, cy, col);
    p.line(cx - 3 * d, cy, cx + 2 * d, cy + 5, col);
}

fn render_toolbar(p: &mut Pen, st: &mut State) {
    let ww = st.ww;
    let tb = tb_h();
    p.rect(0, 0, ww, tb, BAR_BG());
    p.rect(0, tb - 1, ww, 1, DIVIDER());
    let bh = 30.max(th(13) + 14);
    let by = (tb - bh) / 2;
    let rtl = is_rtl();
    // Leading: Today, ‹ ›, title.
    let mut x = 12;
    let tw = p.measure(tr("calendar.today"), 13) + 28;
    let r = Rect::new(mirror_x(x, tw, 0, ww), by, tw as u32, bh as u32);
    button(p, r, tr("calendar.today"), st.hover == Hit::Today);
    st.hits.push((r, Hit::Today));
    x += tw + 8;
    if st.view != View::Upcoming {
        for (hit, left_ltr) in [(Hit::Prev, true), (Hit::Next, false)] {
            let r = Rect::new(mirror_x(x, bh, 0, ww), by, bh as u32, bh as u32);
            if st.hover == hit {
                p.rr(r, 8, BTN_HOVER());
            }
            // Previous points to the leading edge: left in LTR, right in RTL.
            chevron(p, r, left_ltr != rtl, FG());
            st.hits.push((r, hit));
            x += bh + 2;
        }
        x += 8;
    }
    // Trailing: New Event, then the view switcher.
    let mut tx = 12;
    let nlabel = tr("calendar.new_event");
    let nw_full = p.measure(nlabel, 13) + 44;
    let seg_w: Vec<i32> = VIEWS.iter().map(|v| p.measure(view_label(*v), 13) + 26).collect();
    let segs: i32 = seg_w.iter().sum::<i32>() + 6;
    let title = match st.view {
        View::Month => month_title(st.sel_day),
        View::Week => week_title(week_start(st.sel_day)),
        View::Day => i18n::fmt().date_long(&dt_of_day(st.sel_day)),
        View::Upcoming => String::from(tr("calendar.upcoming")),
    };
    let compact = ww - x - nw_full - segs - 48 < 140;
    let nw = if compact { bh } else { nw_full };
    let r = Rect::new(mirror_x(ww - tx - nw, nw, 0, ww), by, nw as u32, bh as u32);
    let acc = if st.hover == Hit::New { design::mix(ACCENT(), 0xFFFFFF, 36) } else { ACCENT() };
    p.rr(r, 8, acc);
    let plus_x = if compact { r.x + nw / 2 } else if rtl { r.x + nw - 20 } else { r.x + 20 };
    let cy = r.y + bh / 2;
    p.rect(plus_x - 6, cy - 1, 12, 2, 0xFFFFFF);
    p.rect(plus_x - 1, cy - 6, 2, 12, 0xFFFFFF);
    if !compact {
        let lw = p.measure(nlabel, 13);
        let lx = if rtl { r.x + nw - 32 - lw } else { r.x + 32 };
        p.text(lx, r.y + (bh - th(13)) / 2, nlabel, 0xFFFFFF, 13);
    }
    st.hits.push((r, Hit::New));
    tx += nw + 12;
    // Segmented view switcher.
    let seg_x = ww - tx - segs;
    let outer = Rect::new(mirror_x(seg_x, segs, 0, ww), by, segs as u32, bh as u32);
    p.rr(outer, 9, BTN_BG());
    let mut sx = seg_x + 3;
    for (i, v) in VIEWS.iter().enumerate() {
        let w = seg_w[i];
        let r = Rect::new(mirror_x(sx, w, 0, ww), by + 3, w as u32, (bh - 6) as u32);
        let on = st.view == *v;
        if on {
            p.rr(r, 7, SEG_ON());
        } else if st.hover == Hit::Tab(*v) {
            p.rr(r, 7, BTN_HOVER());
        }
        p.text_c(r.x + w / 2, r.y + (r.h as i32 - th(13)) / 2, view_label(*v), if on { FG() } else { MUTED() }, 13);
        st.hits.push((r, Hit::Tab(*v)));
        sx += w;
    }
    tx += segs + 16;
    // Title in what's left between the two groups.
    let room = ww - x - tx;
    if room > 40 {
        let t = p.elide(&title, 18, room);
        let w = p.measure(&t, 18);
        p.text(mirror_x(x, w, 0, ww), (tb - th(18)) / 2, &t, FG(), 18);
    }
}

// ── Rendering: month view ───────────────────────────────────────────────────
/// Occurrences overlapping local `day` (indices into `st.occ`).
fn occ_on(st: &State, day: i64) -> Vec<usize> {
    let (a, b) = (day_start(day), day_start(day + 1));
    st.occ.iter().enumerate().filter(|(_, e)| e.overlaps(a, b)).map(|(i, _)| i).collect()
}
fn is_sel(st: &State, e: &Event) -> bool {
    st.sel_ev == Some((e.id, e.start))
}
/// Spans whole days (all-day, or a timed event ≥ 24 h).
fn is_banner(e: &Event) -> bool {
    e.all_day || e.duration() >= DAY
}

/// One event chip in `r`: banners filled with the event colour, timed events
/// as a dot + time + title.
fn chip(p: &mut Pen, r: Rect, e: &Event, sel: bool) {
    let col = store::color_of(e.color);
    let (x, w) = (r.x, r.w as i32);
    let ty = r.y + (r.h as i32 - th(12)) / 2;
    if is_banner(e) {
        p.rr(r, 5, if sel { design::mix(col, 0x000000, 40) } else { col });
        p.text_lead(x + 6, w - 12, ty, &e.title, 0xFFFFFF, 12);
        return;
    }
    if sel {
        p.rr(r, 5, design::mix(BG(), col, 60));
    }
    let dx = mirror_x(x + 4, 8, x, w);
    p.circle(dx + 4, r.y + r.h as i32 / 2, 4, col);
    let t = time_of(e.start);
    let tw = p.measure(&t, 11);
    let room = w - 18;
    let show_time = room > tw + 30;
    let mut lead = 16;
    if show_time {
        p.text(mirror_x(x + lead, tw, x, w), ty + 1, &t, MUTED(), 11);
        lead += tw + 5;
    }
    let (lx, lw) = (if is_rtl() { x + 2 } else { x + lead }, w - lead - 2);
    p.text_lead(lx, lw, ty, &e.title, FG(), 12);
}

fn render_month(p: &mut Pen, st: &mut State) {
    let (ww, wh) = (st.ww, st.wh);
    let top = tb_h();
    let hh = th(12) + 14;
    let f = i18n::fmt();
    let (gs, rows) = month_grid(st.sel_day);
    let (_, cur_m, _) = store::civil_from_days(st.sel_day);
    let cw = ww / 7;
    let ch = ((wh - top - hh) / rows as i32).max(20);
    let col_rect = |c: i32, y: i32, h: i32| {
        let lx = c * cw;
        let w = if c == 6 { ww - lx } else { cw };
        Rect::new(mirror_x(lx, w, 0, ww), y, w as u32, h as u32)
    };
    // Weekday header.
    p.rect(0, top, ww, hh, BG());
    for c in 0..7 {
        let wd = ((first_wd() + c as i64) % 7) as u8;
        let r = col_rect(c, top, hh);
        let mut name = f.weekday_short(wd);
        if p.measure(name, 12) > r.w as i32 - 8 {
            name = f.weekday_narrow(wd);
        }
        p.text_c(r.x + r.w as i32 / 2, top + (hh - th(12)) / 2, name, MUTED(), 12);
    }
    p.rect(0, top + hh - 1, ww, 1, DIVIDER());
    let gy = top + hh;
    let num_h = th(13) + 12;
    let chh = chip_h();
    let drag_target = drag_target_day(st);
    for row in 0..rows as i32 {
        for c in 0..7 {
            let day = gs + (row * 7 + c) as i64;
            let y = gy + row * ch;
            let h = if row == rows as i32 - 1 { wh - y } else { ch };
            let r = col_rect(c, y, h);
            let (_, m, d) = store::civil_from_days(day);
            let bg = if day == st.sel_day {
                SEL_BG()
            } else if m != cur_m {
                OTHER_BG()
            } else {
                BG()
            };
            p.rect(r.x, r.y, r.w as i32, r.h as i32, bg);
            // Hairlines: trailing edge + bottom.
            let ex = if is_rtl() { r.x } else { r.x + r.w as i32 - 1 };
            p.rect(ex, r.y, 1, r.h as i32, DIVIDER());
            p.rect(r.x, r.y + r.h as i32 - 1, r.w as i32, 1, DIVIDER());
            if drag_target == Some(day) {
                p.ring(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), 4, ACCENT());
            }
            st.hits.push((r, Hit::Cell(day)));
            // Day number (leading top), today circled; the 1st shows the month.
            let label = if d == 1 { alloc::format!("{} {}", num(d as i64), f.month_short(m as u8)) } else { num(d as i64) };
            let lw = p.measure(&label, 13);
            let nx = mirror_x(r.x + 8, lw, r.x, r.w as i32);
            let ny = r.y + 6;
            let numr = Rect::new(nx - 6, r.y + 2, (lw + 12) as u32, num_h as u32 - 2);
            if day == st.today {
                let rad = (th(13) + 8) / 2;
                if d == 1 {
                    p.rr(Rect::new(nx - 5, ny - 4, (lw + 10) as u32, (th(13) + 8) as u32), rad, ACCENT());
                } else {
                    p.circle(nx + lw / 2, ny + th(13) / 2, rad.max(lw / 2 + 4), ACCENT());
                }
                p.text(nx, ny, &label, 0xFFFFFF, 13);
            } else {
                p.text(nx, ny, &label, if m != cur_m { FAINT() } else { FG() }, 13);
            }
            st.hits.push((numr, Hit::DayNum(day)));
            // Chips.
            let list = occ_on(st, day);
            if list.is_empty() {
                continue;
            }
            let avail = r.h as i32 - num_h - 6;
            let fit = (avail / (chh + 2)).max(0) as usize;
            if fit == 0 {
                // No room for chips: a dot under the number.
                p.circle(r.x + r.w as i32 / 2, r.y + r.h as i32 - 6, 2, MUTED());
                continue;
            }
            let shown = if list.len() > fit { fit - 1 } else { list.len() };
            let mut cy = r.y + num_h + 2;
            for &i in list.iter().take(shown) {
                let cr = Rect::new(r.x + 3, cy, (r.w as i32 - 6).max(0) as u32, chh as u32);
                let e = st.occ[i].clone();
                chip(p, cr, &e, is_sel(st, &e));
                st.hits.push((cr, Hit::Ev(e.id, e.start, day)));
                cy += chh + 2;
            }
            if list.len() > shown {
                let more = trf("calendar.more", &i18n::fmt().int((list.len() - shown) as i64));
                let mr = Rect::new(r.x + 3, cy, (r.w as i32 - 6).max(0) as u32, chh as u32);
                if st.hover == Hit::More(day) {
                    p.rr(mr, 5, BTN_HOVER());
                }
                p.text_lead(mr.x + 6, mr.w as i32 - 12, mr.y + (chh - th(11)) / 2, &more, MUTED(), 11);
                st.hits.push((mr, Hit::More(day)));
            }
        }
    }
}

// ── Rendering: week / day time grid ─────────────────────────────────────────
struct Block {
    idx: usize,
    top: i64,
    bot: i64,
    col: i32,
    ncols: i32,
}

/// Timed (non-banner) occurrences on `day`, laid out side by side where they
/// overlap: greedy columns per cluster of transitively overlapping events.
fn layout_day(occ: &[Event], day: i64) -> Vec<Block> {
    let (ds, de) = (day_start(day), day_start(day + 1));
    let mut items: Vec<(i64, i64, usize)> = occ
        .iter()
        .enumerate()
        .filter(|(_, e)| !is_banner(e) && e.overlaps(ds, de))
        .map(|(i, e)| {
            let a = (e.start.max(ds) - ds) / 60;
            let b = ((e.end.min(de) - ds) / 60).max(a + 30).min(1440);
            (a.min(1410), b, i)
        })
        .collect();
    items.sort_by(|x, y| x.0.cmp(&y.0).then(y.1.cmp(&x.1)));
    let mut out: Vec<Block> = Vec::new();
    let mut cols_end: Vec<i64> = Vec::new();
    let mut cluster_start = 0usize;
    let mut cluster_end = i64::MIN;
    for (a, b, i) in items {
        if a >= cluster_end && !cols_end.is_empty() {
            let n = cols_end.len() as i32;
            for bl in &mut out[cluster_start..] {
                bl.ncols = n;
            }
            cols_end.clear();
            cluster_start = out.len();
            cluster_end = i64::MIN;
        }
        let c = match cols_end.iter().position(|&e| e <= a) {
            Some(c) => c,
            None => {
                cols_end.push(0);
                cols_end.len() - 1
            }
        };
        cols_end[c] = b;
        cluster_end = cluster_end.max(b);
        out.push(Block { idx: i, top: a, bot: b, col: c as i32, ncols: 1 });
    }
    let n = cols_end.len().max(1) as i32;
    for bl in &mut out[cluster_start..] {
        bl.ncols = n;
    }
    out
}

fn intersect(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.w as i32).min(b.x + b.w as i32);
    let y1 = (a.y + a.h as i32).min(b.y + b.h as i32);
    Rect::new(x0, y0, (x1 - x0).max(0) as u32, (y1 - y0).max(0) as u32)
}

/// An event block in the time grid.
fn block(p: &mut Pen, r: Rect, e: &Event, sel: bool, ghost: bool) {
    let col = store::color_of(e.color);
    let dark = apptheme::dark();
    let fill = if ghost {
        design::mix(BG(), col, 120)
    } else if sel {
        col
    } else {
        design::mix(BG(), col, if dark { 70 } else { 48 })
    };
    p.rr(r, 5, fill);
    let w = r.w as i32;
    let bar_x = mirror_x(r.x, 3, r.x, w);
    if !sel {
        p.rect(bar_x, r.y + 2, 3, r.h as i32 - 4, col);
    }
    let fg = if sel || ghost { 0xFFFFFF } else if dark { 0xF0F2F7 } else { design::mix(col, 0x000000, 150) };
    let (tx, tw) = (r.x + 7, w - 11);
    let mut y = r.y + 3;
    p.text_lead(tx, tw, y, &e.title, fg, 12);
    y += th(12) + 2;
    if y + th(11) <= r.y + r.h as i32 - 2 {
        let t = alloc::format!("{} – {}", time_of(e.start), time_of(e.end));
        p.text_lead(tx, tw, y, &t, fg, 11);
        y += th(11) + 2;
        if !e.location.is_empty() && y + th(11) <= r.y + r.h as i32 - 2 {
            p.text_lead(tx, tw, y, &e.location, fg, 11);
        }
    }
}

fn render_grid(p: &mut Pen, st: &mut State) {
    let (ww, wh) = (st.ww, st.wh);
    let f = i18n::fmt();
    let ndays = if st.view == View::Week { 7 } else { 1 };
    let first = if st.view == View::Week { week_start(st.sel_day) } else { st.sel_day };
    let gw = p.measure(&time_of_min(12 * 60), 11).max(p.measure(&time_of_min(23 * 60), 11)) + 16;
    let mut g = Grid { first_day: first, ncols: ndays, gutter_w: gw.max(48), body: Rect::new(0, 0, 0, 0), strip: Rect::new(0, 0, 0, 0), hour_h: hour_h(), scroll: st.scroll };
    let top = tb_h();
    // Column headers.
    let hh = th(12) + th(20) + 16;
    p.rect(0, top, ww, hh, BG());
    for i in 0..ndays {
        let day = first + i as i64;
        let r = g.col(i, ww, top, hh);
        let dt = dt_of_day(day);
        let mut wd = f.weekday_short(dt.weekday);
        if ndays == 1 {
            wd = f.weekday_name(dt.weekday);
        } else if p.measure(wd, 12) > r.w as i32 - 6 {
            wd = f.weekday_narrow(dt.weekday);
        }
        let cx = r.x + r.w as i32 / 2;
        let is_today = day == st.today;
        p.text_c(cx, top + 6, wd, if is_today { ACCENT() } else { MUTED() }, 12);
        let n = num(dt.day as i64);
        let ny = top + 6 + th(12) + 3;
        if is_today {
            let nw = p.measure(&n, 18);
            p.circle(cx, ny + th(18) / 2, ((th(18) + 8) / 2).max(nw / 2 + 5), ACCENT());
            p.text_c(cx, ny, &n, 0xFFFFFF, 18);
        } else {
            p.text_c(cx, ny, &n, if day == st.sel_day && ndays > 1 { ACCENT() } else { FG() }, 18);
        }
        st.hits.push((r, Hit::DayNum(day)));
    }
    p.rect(0, top + hh - 1, ww, 1, DIVIDER());

    // All-day strip.
    let chh = chip_h();
    let sy = top + hh;
    let mut per_day: Vec<Vec<usize>> = Vec::new();
    let mut max_rows = 0;
    for i in 0..ndays {
        let day = first + i as i64;
        let v: Vec<usize> = occ_on(st, day).into_iter().filter(|&k| is_banner(&st.occ[k])).collect();
        max_rows = max_rows.max(v.len());
        per_day.push(v);
    }
    let rows = max_rows.clamp(1, 3) as i32;
    let sh = rows * (chh + 2) + 8;
    g.strip = Rect::new(0, sy, ww as u32, sh as u32);
    p.rect(0, sy, ww, sh, BG());
    let adl = tr("calendar.all_day");
    let adl = p.elide(adl, 11, g.gutter_w - 8);
    let aw = p.measure(&adl, 11);
    p.text(mirror_x(g.gutter_w - 6 - aw, aw, 0, ww), sy + 4 + (chh - th(11)) / 2, &adl, MUTED(), 11);
    st.hits.push((Rect::new(0, sy, ww as u32, sh as u32), Hit::Strip));
    let target = drag_target_day(st);
    for i in 0..ndays {
        let day = first + i as i64;
        let cr = g.col(i, ww, sy, sh);
        if day == st.today {
            p.rect(cr.x, cr.y, cr.w as i32, cr.h as i32, TODAY_COL());
        }
        if target == Some(day) {
            p.ring(Rect::new(cr.x + 1, cr.y + 1, cr.w - 2, cr.h - 2), 4, ACCENT());
        }
        let list = &per_day[i as usize];
        let fit = rows as usize;
        let shown = if list.len() > fit { fit - 1 } else { list.len() };
        let mut y = sy + 4;
        for &k in list.iter().take(shown) {
            let e = st.occ[k].clone();
            let r = Rect::new(cr.x + 2, y, (cr.w as i32 - 4).max(0) as u32, chh as u32);
            chip(p, r, &e, is_sel(st, &e));
            st.hits.push((r, Hit::Ev(e.id, e.start, day)));
            y += chh + 2;
        }
        if list.len() > shown {
            let more = trf("calendar.more", &f.int((list.len() - shown) as i64));
            let r = Rect::new(cr.x + 2, y, (cr.w as i32 - 4).max(0) as u32, chh as u32);
            if st.hover == Hit::More(day) {
                p.rr(r, 5, BTN_HOVER());
            }
            p.text_lead(r.x + 6, r.w as i32 - 12, y + (chh - th(11)) / 2, &more, MUTED(), 11);
            st.hits.push((r, Hit::More(day)));
        }
    }
    p.rect(0, sy + sh, ww, 1, DIVIDER());

    // Timed body.
    let by = sy + sh + 1;
    g.body = Rect::new(0, by, ww as u32, (wh - by).max(0) as u32);
    let total = 24 * g.hour_h;
    let max_scroll = (total - g.body.h as i32).max(0);
    if st.scroll_pending {
        st.scroll_pending = false;
        let n = local_dm(now());
        let shows_today = st.today >= first && st.today < first + ndays as i64;
        let m = if shows_today { (n.1 - 90).max(0) } else { 8 * 60 };
        st.scroll = m * g.hour_h / 60;
    }
    st.scroll = st.scroll.clamp(0, max_scroll);
    g.scroll = st.scroll;
    let body = g.body;
    p.rect(0, by, ww, body.h as i32, BG());
    let old = p.clip(body);
    for i in 0..ndays {
        let day = first + i as i64;
        if day == st.today && ndays > 1 {
            let cr = g.col(i, ww, by, body.h as i32);
            p.rect(cr.x, cr.y, cr.w as i32, cr.h as i32, TODAY_COL());
        }
    }
    let lines_x = if is_rtl() { 0 } else { g.gutter_w };
    for h in 0..24 {
        let y = g.y_of_min(h * 60);
        if y < by - g.hour_h || y > wh {
            continue;
        }
        p.rect(lines_x, y, ww - g.gutter_w, 1, HOUR_LINE());
        if h > 0 {
            let t = time_of_min(h as i32 * 60);
            let tw = p.measure(&t, 11);
            p.text(mirror_x(g.gutter_w - 8 - tw, tw, 0, ww), y - th(11) / 2, &t, MUTED(), 11);
        }
    }
    for i in 0..ndays {
        let cr = g.col(i, ww, by, body.h as i32);
        let lx = if is_rtl() { cr.x + cr.w as i32 - 1 } else { cr.x };
        p.rect(lx, by, 1, body.h as i32, DIVIDER());
    }
    st.hits.push((body, Hit::Grid));
    // Events.
    let dragging = st.press.as_ref().filter(|pr| pr.dragging && pr.timed).map(|pr| (pr.hit, pr.delta));
    for i in 0..ndays {
        let day = first + i as i64;
        let cr = g.col(i, ww, by, body.h as i32);
        let inner_x = cr.x + 2;
        let inner_w = cr.w as i32 - 6;
        for bl in layout_day(&st.occ, day) {
            let e = st.occ[bl.idx].clone();
            let sw = inner_w / bl.ncols.max(1);
            let lx = inner_x + bl.col * sw;
            let w = if bl.col == bl.ncols - 1 { inner_x + inner_w - lx } else { sw - 2 };
            let x = mirror_x(lx, w, inner_x, inner_w);
            let y0 = g.y_of_min(bl.top);
            let y1 = g.y_of_min(bl.bot);
            let r = Rect::new(x, y0 + 1, w.max(4) as u32, (y1 - y0 - 2).max(th(11) + 4) as u32);
            block(p, r, &e, is_sel(st, &e), false);
            st.hits.push((intersect(r, body), Hit::Ev(e.id, e.start, day)));
        }
    }
    // Drag ghost: the dragged occurrence at its new time.
    if let Some((Hit::Ev(id, start, _), delta)) = dragging {
        if let Some(e) = st.occ.iter().find(|e| e.id == id && e.start == start).cloned() {
            let mut moved = e.clone();
            moved.start += delta;
            moved.end += delta;
            let (d, m) = local_dm(moved.start);
            let i = (d - first) as i32;
            if (0..ndays).contains(&i) {
                let cr = g.col(i, ww, by, body.h as i32);
                let dur_min = (moved.duration() / 60).max(30);
                let y0 = g.y_of_min(m as i64);
                let y1 = g.y_of_min((m as i64 + dur_min).min(1440));
                let r = Rect::new(cr.x + 2, y0 + 1, (cr.w as i32 - 6).max(4) as u32, (y1 - y0 - 2).max(th(11) + 4) as u32);
                block(p, r, &moved, false, true);
            }
        }
    }
    // Current time.
    let n = now();
    let (nd, nm) = local_dm(n);
    let i = (nd - first) as i32;
    if (0..ndays).contains(&i) {
        let cr = g.col(i, ww, by, body.h as i32);
        let y = g.y_of_min(nm as i64);
        p.rect(cr.x, y - 1, cr.w as i32, 2, NOW_RED);
        let dot_x = if is_rtl() { cr.x + cr.w as i32 } else { cr.x };
        p.circle(dot_x, y, 5, NOW_RED);
    }
    p.c.restore_clip(old);
    st.grid = g;
}

// ── Rendering: upcoming ─────────────────────────────────────────────────────
fn agenda_rows(st: &State) -> Vec<(i64, Option<usize>)> {
    // (day, None) = day header; (day, Some(i)) = event row.
    let mut out = Vec::new();
    let mut last = i64::MIN;
    for (i, e) in st.occ.iter().enumerate() {
        let d = store::local_day(e.start.max(day_start(st.today)), tz());
        if d != last {
            out.push((d, None));
            last = d;
        }
        out.push((d, Some(i)));
    }
    out
}
fn agenda_head_h() -> i32 {
    th(13) + 22
}
fn agenda_row_h() -> i32 {
    th(14) + th(12) + 20
}

fn render_upcoming(p: &mut Pen, st: &mut State) {
    let (ww, wh) = (st.ww, st.wh);
    let top = tb_h();
    let area = Rect::new(0, top, ww as u32, (wh - top).max(0) as u32);
    p.rect(0, top, ww, wh - top, BG());
    let rows = agenda_rows(st);
    if rows.is_empty() {
        let cy = top + (wh - top) / 2;
        p.text_c(ww / 2, cy - th(17), tr("calendar.no_upcoming"), FG(), 17);
        p.text_c(ww / 2, cy + 6, &trf("calendar.no_upcoming_hint", &i18n::fmt().int(UPCOMING_DAYS)), MUTED(), 13);
        return;
    }
    let total: i32 = rows.iter().map(|r| if r.1.is_none() { agenda_head_h() } else { agenda_row_h() }).sum::<i32>() + 24;
    st.agenda_scroll = st.agenda_scroll.clamp(0, (total - area.h as i32).max(0));
    let f = i18n::fmt();
    let old = p.clip(area);
    let mx = 24.min(ww / 20 + 8);
    let cw = ww - 2 * mx;
    let mut y = top + 12 - st.agenda_scroll;
    let time_w = p.measure(&time_of_min(12 * 60 + 59), 13).max(p.measure(tr("calendar.all_day"), 13)) + 12;
    for (day, item) in rows {
        match item {
            None => {
                let h = agenda_head_h();
                if y + h >= top && y < wh {
                    let date = f.date_long(&dt_of_day(day));
                    let label = if day == st.today {
                        alloc::format!("{} · {}", tr("calendar.today"), date)
                    } else if day == st.today + 1 {
                        alloc::format!("{} · {}", tr("calendar.tomorrow"), date)
                    } else {
                        date
                    };
                    let col = if day == st.today { ACCENT() } else { FG() };
                    p.text_lead(mx, cw, y + 12, &label, col, 13);
                    p.rect(mx, y + h - 2, cw, 1, DIVIDER());
                }
                y += h;
            }
            Some(i) => {
                let h = agenda_row_h();
                if y + h >= top && y < wh {
                    let e = st.occ[i].clone();
                    let r = Rect::new(mx - 8, y + 2, (cw + 16) as u32, (h - 4) as u32);
                    if is_sel(st, &e) {
                        p.rr(r, 8, SEL_BG());
                    }
                    let col = store::color_of(e.color);
                    let cx = mirror_x(mx + 4, 10, 0, ww);
                    p.circle(cx + 5, y + 10 + th(14) / 2, 5, col);
                    let (t1, t2) = if e.all_day {
                        (String::from(tr("calendar.all_day")), String::new())
                    } else {
                        (time_of(e.start), time_of(e.end))
                    };
                    let tx = mx + 20;
                    p.text_lead(mirror_x(tx, time_w, 0, ww), time_w, y + 10, &t1, FG(), 13);
                    if !t2.is_empty() {
                        p.text_lead(mirror_x(tx, time_w, 0, ww), time_w, y + 12 + th(14), &t2, MUTED(), 12);
                    }
                    let bx = tx + time_w + 8;
                    let bw = mx + cw - bx;
                    p.text_lead(mirror_x(bx, bw, 0, ww), bw, y + 9, &e.title, FG(), 14);
                    if !e.location.is_empty() {
                        p.text_lead(mirror_x(bx, bw, 0, ww), bw, y + 12 + th(14), &e.location, MUTED(), 12);
                    }
                    st.hits.push((intersect(r, area), Hit::Ev(e.id, e.start, day)));
                }
                y += h;
            }
        }
    }
    p.c.restore_clip(old);
}

// ── Rendering: editor sheet ─────────────────────────────────────────────────
fn field(p: &mut Pen, r: Rect, text: &str, open: bool) {
    p.rr(r, 8, FIELD_BG());
    p.ring(r, 8, if open { ACCENT() } else { FIELD_RING() });
    let w = r.w as i32;
    p.text_lead(r.x + 10, w - 34, r.y + (r.h as i32 - th(14)) / 2, text, FG(), 14);
    // Chevron (down) on the trailing side.
    let cx = if is_rtl() { r.x + 14 } else { r.x + w - 14 };
    let cy = r.y + r.h as i32 / 2;
    p.line(cx - 4, cy - 2, cx, cy + 2, MUTED());
    p.line(cx, cy + 2, cx + 4, cy - 2, MUTED());
}

fn render_editor(canvas: &mut Canvas, ed: &mut Editor, ww: i32, wh: i32, shadow: bool) {
    let s = us();
    {
        let mut p = Pen { c: canvas, s };
        ed.layout(&mut p, ww, wh);
        let card = ed.card;
        if shadow {
            p.c.soft_shadow_round(card.x * s, card.y * s, card.w * s as u32, card.h * s as u32, (14 * s) as u32, 8 * s, 24 * s, 0x40);
        }
        p.rr(card, 14, SHEET_BG());
        p.ring(card, 14, DIVIDER());
        let head = if ed.id == 0 { tr("calendar.new_event") } else { tr("calendar.edit_event") };
        p.text_lead(card.x + 20, card.w as i32 - 40, ed.title_y, head, FG(), 17);
        for (r, k) in ed.labels.clone() {
            p.text_lead(r.x, r.w as i32 - 8, r.y + (r.h as i32 - th(13)) / 2, tr(k), MUTED(), 13);
        }
        ed.hits.clear();
        let open = ed.popup.as_ref().map(|pp| pp.kind);
        if !ed.all_day.on {
            let (a, b) = (ed.r_start_time, ed.r_end_time);
            field(&mut p, a, &time_of_min(ed.st_min), open == Some(Hit::EdStartTime));
            field(&mut p, b, &time_of_min(ed.en_min), open == Some(Hit::EdEndTime));
            ed.hits.push((a, Hit::EdStartTime));
            ed.hits.push((b, Hit::EdEndTime));
        }
        field(&mut p, ed.r_repeat, repeat_label(ed.repeat), open == Some(Hit::EdRepeat));
        ed.hits.push((ed.r_repeat, Hit::EdRepeat));
        if ed.repeat != 0 {
            let l = if ed.until_on { tr("calendar.end_on") } else { tr("calendar.end_never") };
            field(&mut p, ed.r_end_repeat, l, open == Some(Hit::EdEndRepeat));
            ed.hits.push((ed.r_end_repeat, Hit::EdEndRepeat));
        }
        field(&mut p, ed.r_alert, &alert_label(store::ALERT_CHOICES[ed.alert]), open == Some(Hit::EdAlert));
        ed.hits.push((ed.r_alert, Hit::EdAlert));
        // Colour swatches.
        let sw = ed.swatches;
        let d = 24;
        for i in 0..store::EVENT_COLORS.len() as i32 {
            let lx = sw.x + i * (d + 10);
            let x = mirror_x(lx, d, sw.x, sw.w as i32);
            if lx + d > sw.x + sw.w as i32 {
                break;
            }
            let cy = sw.y + sw.h as i32 / 2;
            let col = store::EVENT_COLORS[i as usize];
            if ed.color as i32 == i {
                p.circle(x + d / 2, cy, d / 2 + 3, col);
                p.circle(x + d / 2, cy, d / 2 + 1, SHEET_BG());
            }
            p.circle(x + d / 2, cy, d / 2 - 2, col);
            ed.hits.push((Rect::new(x - 2, cy - d / 2 - 2, (d + 4) as u32, (d + 4) as u32), Hit::EdColor(i as u8)));
        }
        if let Some(k) = ed.err {
            p.text_lead(card.x + 20, card.w as i32 - 40, ed.err_y, tr(k), DANGER(), 12);
        }
        // Buttons: Save (trailing, primary), Cancel; Delete on the leading side.
        let bh = 34;
        let by = ed.buttons_y;
        let save_l = tr("common.save");
        let cancel_l = tr("common.cancel");
        let sw_ = p.measure(save_l, 13) + 36;
        let cw_ = p.measure(cancel_l, 13) + 36;
        let right = card.x + card.w as i32 - 20;
        let save_r = Rect::new(mirror_x(right - sw_, sw_, card.x, card.w as i32), by, sw_ as u32, bh as u32);
        let cancel_r = Rect::new(mirror_x(right - sw_ - 10 - cw_, cw_, card.x, card.w as i32), by, cw_ as u32, bh as u32);
        let ok = ed.err.is_none();
        let save_bg = if !ok {
            design::mix(SHEET_BG(), ACCENT(), 90)
        } else if ed.hover == Hit::EdSave {
            design::mix(ACCENT(), 0xFFFFFF, 36)
        } else {
            ACCENT()
        };
        p.rr(save_r, 8, save_bg);
        p.text_c(save_r.x + sw_ / 2, by + (bh - th(13)) / 2, save_l, 0xFFFFFF, 13);
        button(&mut p, cancel_r, cancel_l, ed.hover == Hit::EdCancel);
        ed.hits.push((save_r, Hit::EdSave));
        ed.hits.push((cancel_r, Hit::EdCancel));
        if ed.id != 0 {
            let dl = tr("calendar.delete");
            let dw = p.measure(dl, 13) + 32;
            let r = Rect::new(mirror_x(card.x + 20, dw, card.x, card.w as i32), by, dw as u32, bh as u32);
            if ed.hover == Hit::EdDelete {
                p.rr(r, 8, design::mix(SHEET_BG(), DANGER(), 40));
            }
            p.text_c(r.x + dw / 2, by + (bh - th(13)) / 2, dl, DANGER(), 13);
            ed.hits.push((r, Hit::EdDelete));
        }
    }
    // Toolkit widgets.
    let theme = apptheme::theme();
    let repeat = ed.repeat;
    let until_on = ed.until_on;
    widget::with_scale(canvas, s, |c| {
        let mut ctx = DrawCtx { canvas: c, theme: &theme };
        ed.title.draw(&mut ctx);
        ed.loc.draw(&mut ctx);
        ed.all_day.draw(&mut ctx);
        ed.sd.draw(&mut ctx);
        ed.ed.draw(&mut ctx);
        if repeat != 0 && until_on {
            ed.ud.draw(&mut ctx);
        }
        ed.notes.draw(&mut ctx);
        // Overlays above everything.
        ed.sd.draw_overlay(&mut ctx);
        ed.ed.draw_overlay(&mut ctx);
        ed.ud.draw_overlay(&mut ctx);
    });
    // Choice popup (system menu card).
    if ed.popup.is_some() {
        let kind = ed.popup.as_ref().map(|pp| pp.kind).unwrap_or(Hit::None);
        let labels = ed.popup_labels(kind);
        let sel = ed.popup_selected(kind);
        let pal = menu_style::MenuPalette::system(apptheme::dark());
        let n = labels.len() as i32;
        let vis = popup_rows(n);
        let ih = menu_style::item_h();
        let pop = ed.popup.as_mut().unwrap();
        let checks = !matches!(kind, Hit::EdStartTime | Hit::EdEndTime);
        let w = widget::with_scale(canvas, s, |c| {
            labels.iter().map(|l| menu_style::item_width(c, l, "", checks)).fold(pop.anchor.w as i32, i32::max)
        });
        let h = vis * ih + 2 * menu_style::PAD_Y;
        let a = pop.anchor;
        let below = a.y + a.h as i32 + 4;
        let y = if below + h <= wh - 4 { below } else { (a.y - h - 4).max(4) };
        let x = if is_rtl() { a.x + a.w as i32 - w } else { a.x };
        let x = x.clamp(4, (ww - w - 4).max(4));
        pop.card = Rect::new(x, y, w as u32, h as u32);
        let card = pop.card;
        let (top, hot) = (pop.top, pop.hot);
        widget::with_scale(canvas, s, |c| {
            menu_style::draw_card(c, card, &pal);
            let clip = c.push_clip(card.x, card.y, card.w, card.h);
            for k in 0..vis {
                let i = top + k;
                if i >= n {
                    break;
                }
                let mut it = menu_style::Item::new(&labels[i as usize], "");
                if checks {
                    it.check = Some(i == sel);
                }
                menu_style::draw_item(c, card, card.y + menu_style::PAD_Y + k * ih, &it, i == hot, &pal);
            }
            c.restore_clip(clip);
        });
        // Scroll hint: a thin bar on the trailing edge.
        if n > vis {
            let mut p = Pen { c: canvas, s };
            let track = h - 16;
            let bar = (track * vis / n).max(12);
            let by = card.y + 8 + (track - bar) * top / (n - vis).max(1);
            let bx = if is_rtl() { card.x + 3 } else { card.x + w - 6 };
            p.rr(Rect::new(bx, by, 3, bar as u32), 2, FAINT());
        }
    }
}

// ── Full paint ──────────────────────────────────────────────────────────────
fn render(canvas: &mut Canvas, st: &mut State) {
    let (ww, wh) = (st.ww, st.wh);
    // Only the sheet changes while typing: repaint just the card unless its
    // size changed or a popup / picker (which spill outside it) is involved.
    if let Some(ed) = st.editor.as_mut() {
        let old = ed.card;
        let mut p = Pen { c: canvas, s: us() };
        ed.layout(&mut p, ww, wh);
        if ed.card != old || ed.any_overlay() {
            st.bg_dirty = true;
        }
    }
    // The confirmation dims the window: never stack that on a stale frame.
    if st.confirm.is_open() {
        st.bg_dirty = true;
    }
    let editor_only = st.editor.is_some() && !st.bg_dirty;
    if !editor_only {
        st.ensure_occ();
        st.hits.clear();
        let mut p = Pen { c: canvas, s: us() };
        p.rect(0, 0, st.ww, st.wh, BG());
        match st.view {
            View::Month => render_month(&mut p, st),
            View::Week | View::Day => render_grid(&mut p, st),
            View::Upcoming => render_upcoming(&mut p, st),
        }
        // The toolbar last: grid content scrolled under it is covered.
        render_toolbar(&mut p, st);
        st.bg_dirty = false;
    }
    if let Some(ed) = st.editor.as_mut() {
        render_editor(canvas, ed, ww, wh, !editor_only);
    }
    if st.confirm.is_open() {
        st.confirm.set_bounds(Rect::new(0, 0, ww as u32, wh as u32));
        let theme = apptheme::theme();
        widget::with_scale(canvas, us(), |c| {
            let mut ctx = DrawCtx { canvas: c, theme: &theme };
            st.confirm.draw_overlay(&mut ctx);
        });
    }
}

// ── Actions ─────────────────────────────────────────────────────────────────
/// A new event on `day` at `min` (minute of the day; `None` = all-day).
fn new_event(st: &mut State, day: i64, min: Option<i32>) {
    let mut e = Event { alert_min: -1, ..Event::default() };
    match min {
        Some(m) => {
            e.start = day_start(day) + m as i64 * 60;
            e.end = e.start + 3600;
        }
        None => {
            e.all_day = true;
            e.start = day_start(day);
            e.end = day_start(day + 1);
        }
    }
    st.press = None;
    st.editor = Some(Editor::new(&e, 0));
    st.bg_dirty = true;
}

/// New event on the selected day: the next full hour today, else 9:00.
fn new_on_selected(st: &mut State) {
    let min = if st.sel_day == st.today { ((local_dm(now()).1 / 60 + 1) * 60).min(23 * 60) } else { 9 * 60 };
    let d = st.sel_day;
    new_event(st, d, Some(min));
}

fn open_event(st: &mut State, id: u32, occ_start: i64) {
    let Some(series) = st.series_of(id) else { return };
    let mut occ = series.clone();
    occ.start = occ_start;
    occ.end = occ_start + series.duration();
    st.sel_ev = Some((id, occ_start));
    st.editor = Some(Editor::new(&occ, occ_start));
    st.bg_dirty = true;
}

fn save_editor(st: &mut State) {
    let Some(ed) = st.editor.as_mut() else { return };
    let Ok((s, e)) = ed.times() else {
        ed.validate();
        return;
    };
    let mut ev = if ed.id != 0 { st.series.iter().find(|x| x.id == ed.id).cloned().unwrap_or_default() } else { Event::default() };
    let title = ed.title.value().trim();
    ev.title = String::from(if title.is_empty() { tr("calendar.new_event") } else { title });
    ev.location = String::from(ed.loc.value().trim());
    ev.notes = ed.notes.text();
    ev.all_day = ed.all_day.on;
    ev.color = ed.color;
    ev.alert_min = store::ALERT_CHOICES[ed.alert];
    ev.repeat = ed.repeat;
    // Editing one occurrence of a series moves the whole series by the same amount.
    if ed.id != 0 && ev.repeat != 0 && ed.occ_start != 0 && ev.id != 0 {
        let delta = s - ed.occ_start;
        ev.start += delta;
        ev.end = ev.start + (e - s);
    } else {
        ev.start = s;
        ev.end = e;
    }
    ev.id = ed.id;
    ev.repeat_until = if ev.repeat != 0 && ed.until_on { day_start(picker_day(&ed.ud) + 1) } else { 0 };
    if store::save(&mut ev) {
        st.sel_ev = Some((ev.id, s));
        st.editor = None;
        st.reload();
        st.sel_day = store::local_day(s, tz());
    } else {
        ed.err = Some("calendar.err_save");
    }
    st.bg_dirty = true;
}

fn ask_delete(st: &mut State, id: u32) {
    let Some(e) = st.series_of(id) else { return };
    st.del_id = id;
    let key = if e.repeat != 0 { "calendar.delete_body_repeat" } else { "calendar.delete_body" };
    st.confirm.open_tagged(1, tr("calendar.delete_title"), &trf(key, &e.title), &[tr("calendar.delete"), tr("common.cancel")]);
    st.confirm.destructive = true;
    st.bg_dirty = true;
}

fn on_confirm(st: &mut State, choice: usize) {
    if choice == 0 && st.del_id != 0 {
        store::delete(st.del_id);
        if st.editor.as_ref().map_or(false, |e| e.id == st.del_id) {
            st.editor = None;
        }
        st.sel_ev = None;
        st.del_id = 0;
        st.reload();
    }
    st.bg_dirty = true;
}

/// Move a series by `delta` seconds (a dragged occurrence).
fn move_event(st: &mut State, id: u32, occ_start: i64, delta: i64) {
    let Some(mut e) = st.series_of(id) else { return };
    e.start += delta;
    e.end += delta;
    if e.repeat_until > 0 {
        e.repeat_until += delta;
    }
    if store::save(&mut e) {
        st.sel_ev = Some((id, occ_start + delta));
        st.reload();
    }
}

/// The day a day-step drag (month view / all-day strip) currently targets.
fn drag_target_day(st: &State) -> Option<i64> {
    let pr = st.press.as_ref()?;
    if !pr.dragging || pr.timed {
        return None;
    }
    if let Hit::Ev(_, _, day) = pr.hit {
        return Some(day + pr.delta / DAY);
    }
    None
}

/// Recompute the drag delta at the pointer; true when it changed.
fn update_drag(st: &mut State, x: i32, y: i32) -> bool {
    let (ww, view) = (st.ww, st.view);
    let grid = st.grid;
    let hit_here = st.hit_at(x, y);
    let Some(pr) = st.press.as_mut() else { return false };
    let Hit::Ev(_, _, day0) = pr.hit else { return false };
    let delta = if pr.timed {
        let d0 = grid.day_at(pr.x, ww).unwrap_or(day0);
        let d1 = grid.day_at(x, ww).unwrap_or(d0);
        let dm = ((y - pr.y) as i64 * 60 / grid.hour_h.max(1) as i64) as f32;
        let q = ((dm / 15.0) + if dm >= 0.0 { 0.5 } else { -0.5 }) as i64 * 15;
        (d1 - d0) * DAY + q * 60
    } else {
        let target = match view {
            View::Month => match hit_here {
                Hit::Cell(d) | Hit::DayNum(d) | Hit::More(d) | Hit::Ev(_, _, d) => Some(d),
                _ => None,
            },
            _ => grid.day_at(x, ww),
        };
        target.map_or(pr.delta, |d| (d - day0) * DAY)
    };
    if delta != pr.delta {
        pr.delta = delta;
        true
    } else {
        false
    }
}

// ── Input: main view ────────────────────────────────────────────────────────
fn main_mouse(st: &mut State, kind: u8, x: i32, y: i32, btn: u8) -> bool {
    match kind {
        wsproto::MOUSE_MOVE => {
            let mut dirty = false;
            let upcoming = st.view == View::Upcoming;
            let mut drag = false;
            if let Some(pr) = st.press.as_mut() {
                if btn & wsproto::MOUSE_LEFT != 0 && matches!(pr.hit, Hit::Ev(..)) && !upcoming {
                    if !pr.dragging && ((x - pr.x).abs() > DRAG_SLOP || (y - pr.y).abs() > DRAG_SLOP) {
                        pr.dragging = true;
                        dirty = true;
                    }
                    drag = pr.dragging;
                }
            }
            if drag && update_drag(st, x, y) {
                dirty = true;
            }
            let h = st.hit_at(x, y);
            if h != st.hover {
                let was = st.hover;
                st.hover = h;
                if h.hoverable() || was.hoverable() {
                    dirty = true;
                }
            }
            dirty
        }
        wsproto::MOUSE_PRESS => {
            let t = now_ms();
            let (lt, lx, ly) = st.last_press;
            let double = t - lt <= DBL_MS.load(Ordering::Relaxed) && (x - lx).abs() <= 4 && (y - ly).abs() <= 4;
            st.last_press = if double { (0, 0, 0) } else { (t, x, y) };
            let hit = st.hit_at(x, y);
            match hit {
                Hit::Today => st.go_today(),
                Hit::Prev => st.step_period(-1),
                Hit::Next => st.step_period(1),
                Hit::Tab(v) => st.set_view(v),
                Hit::New => new_on_selected(st),
                Hit::Cell(d) => {
                    st.sel_day = d;
                    st.sel_ev = None;
                    if double {
                        new_event(st, d, Some(9 * 60));
                    }
                }
                Hit::DayNum(d) | Hit::More(d) => {
                    st.sel_day = d;
                    st.sel_ev = None;
                    st.set_view(View::Day);
                }
                Hit::Ev(id, s, _) => {
                    st.sel_ev = Some((id, s));
                    let timed = matches!(st.view, View::Week | View::Day) && st.grid.body.contains(x, y) && !st.grid.strip.contains(x, y);
                    st.press = Some(Press { hit, x, y, dragging: false, delta: 0, timed });
                }
                Hit::Grid => {
                    if let Some(d) = st.grid.day_at(x, st.ww) {
                        st.sel_day = d;
                        st.sel_ev = None;
                        if double {
                            let m = (st.grid.min_at(y) / 30 * 30) as i32;
                            new_event(st, d, Some(m.min(23 * 60)));
                        }
                    }
                }
                Hit::Strip => {
                    if let Some(d) = st.grid.day_at(x, st.ww) {
                        st.sel_day = d;
                        st.sel_ev = None;
                        if double {
                            new_event(st, d, None);
                        }
                    }
                }
                _ => {
                    st.sel_ev = None;
                }
            }
            true
        }
        wsproto::MOUSE_RELEASE => {
            let Some(pr) = st.press.take() else { return false };
            if let Hit::Ev(id, s, _) = pr.hit {
                if pr.dragging {
                    if pr.delta != 0 {
                        move_event(st, id, s, pr.delta);
                    }
                } else {
                    open_event(st, id, s);
                }
            }
            true
        }
        _ => false,
    }
}

fn main_scroll(st: &mut State, delta: i32) -> bool {
    match st.view {
        View::Week | View::Day => st.scroll -= delta * st.grid.hour_h,
        View::Upcoming => st.agenda_scroll -= delta * agenda_row_h(),
        View::Month => st.step_period(if delta > 0 { -1 } else { 1 }),
    }
    true
}

fn letter(k: &sys::KeyEvent, c: u8) -> bool {
    k.code == sys::KEY_A + (c - b'a')
}

fn main_key(st: &mut State, k: &sys::KeyEvent) -> bool {
    let ctrl = k.mods & (sys::KMOD_CTRL | sys::KMOD_ALT | sys::KMOD_SUPER) != 0;
    if ctrl {
        return false;
    }
    let rtl = is_rtl();
    match k.code {
        sys::KEY_LEFT | sys::KEY_RIGHT => {
            if st.view == View::Upcoming {
                return false;
            }
            let fwd = (k.code == sys::KEY_RIGHT) != rtl;
            st.sel_day += if fwd { 1 } else { -1 };
            st.sel_ev = None;
        }
        sys::KEY_UP | sys::KEY_DOWN => {
            let dir = if k.code == sys::KEY_UP { -1 } else { 1 };
            match st.view {
                View::Month => {
                    st.sel_day += 7 * dir as i64;
                    st.sel_ev = None;
                }
                View::Week | View::Day => st.scroll += dir * st.grid.hour_h,
                View::Upcoming => st.agenda_scroll += dir * agenda_row_h(),
            }
        }
        sys::KEY_PGUP => st.step_period(-1),
        sys::KEY_PGDN => st.step_period(1),
        sys::KEY_HOME => st.go_today(),
        sys::KEY_ENTER => match st.sel_ev {
            Some((id, s)) => open_event(st, id, s),
            None => {
                if st.view == View::Month {
                    st.set_view(View::Day);
                }
            }
        },
        sys::KEY_DELETE | sys::KEY_BACKSPACE => match st.sel_ev {
            Some((id, _)) => ask_delete(st, id),
            None => return false,
        },
        sys::KEY_ESC => {
            if st.sel_ev.is_none() {
                return false;
            }
            st.sel_ev = None;
        }
        c if (sys::KEY_1..sys::KEY_1 + 4).contains(&c) => st.set_view(VIEWS[(c - sys::KEY_1) as usize]),
        _ if letter(k, b't') => st.go_today(),
        _ if letter(k, b'n') => new_on_selected(st),
        _ => return false,
    }
    true
}

// ── Input: editor ───────────────────────────────────────────────────────────
fn popup_row_at(pop: &Popup, n: i32, x: i32, y: i32) -> i32 {
    let c = pop.card;
    if !c.contains(x, y) {
        return -1;
    }
    let r = (y - c.y - menu_style::PAD_Y) / menu_style::item_h();
    let i = pop.top + r;
    if r < 0 || r >= popup_rows(n) || i >= n {
        -1
    } else {
        i
    }
}

/// A pointer event while the editor is open. Returns (dirty, action).
fn editor_mouse(st: &mut State, kind: u8, x: i32, y: i32, btn: u8) -> bool {
    let Some(ed) = st.editor.as_mut() else { return false };
    if kind == wsproto::MOUSE_AUX_PRESS || kind == wsproto::MOUSE_AUX_RELEASE {
        return false;
    }
    let ev = EventCtx::from_ws_mouse(kind, x, y, btn);
    let overlay_before = ed.any_overlay();
    // Choice popup.
    if let Some(pop) = ed.popup.as_mut() {
        let n = match pop.kind {
            Hit::EdStartTime | Hit::EdEndTime => 96,
            Hit::EdRepeat => 5,
            Hit::EdEndRepeat => 2,
            Hit::EdAlert => store::ALERT_CHOICES.len() as i32,
            _ => 0,
        };
        let row = popup_row_at(pop, n, x, y);
        match kind {
            wsproto::MOUSE_MOVE => {
                if row >= 0 && row != pop.hot {
                    pop.hot = row;
                    return true;
                }
                return false;
            }
            wsproto::MOUSE_PRESS => {
                let k = pop.kind;
                ed.popup = None;
                if row >= 0 {
                    ed.pick(k, row);
                }
                st.bg_dirty = true;
                return true;
            }
            _ => return false,
        }
    }
    // An open date-picker calendar takes the pointer.
    let dur = ed.end_abs() - ed.start_abs();
    let active = [ed.sd.overlay_active(), ed.ed.overlay_active(), ed.ud.overlay_active()].iter().position(|&a| a);
    if let Some(i) = active {
        let p: &mut DatePicker = match i {
            0 => ed.sd.as_mut(),
            1 => ed.ed.as_mut(),
            _ => ed.ud.as_mut(),
        };
        let changed = p.on_event(&ev) == WidgetEvent::Changed;
        let still = p.overlay_active();
        if changed {
            if i == 0 {
                // The end follows the start (same duration).
                let s = ed.start_abs();
                ed.set_end_abs(s + dur.max(0));
            }
            ed.validate();
        }
        if changed || !still || kind == wsproto::MOUSE_PRESS {
            st.bg_dirty = true;
        }
        return kind == wsproto::MOUSE_PRESS || changed;
    }
    let hit = ed.hits.iter().rev().find(|(r, _)| r.contains(x, y)).map_or(Hit::None, |(_, h)| *h);
    let mut dirty = false;
    match kind {
        wsproto::MOUSE_MOVE => {
            let hv = if matches!(hit, Hit::EdSave | Hit::EdCancel | Hit::EdDelete) { hit } else { Hit::None };
            if hv != ed.hover {
                ed.hover = hv;
                dirty = true;
            }
            if btn & wsproto::MOUSE_LEFT != 0 {
                // Selection drags inside text fields.
                for w in [ed.title.as_mut() as &mut dyn Widget, ed.loc.as_mut(), ed.notes.as_mut()] {
                    if w.has_focus() {
                        w.on_event(&ev);
                        dirty = true;
                    }
                }
            }
        }
        wsproto::MOUSE_RELEASE => {
            ed.title.on_event(&ev);
            ed.loc.on_event(&ev);
            ed.notes.on_event(&ev);
            dirty = true;
        }
        wsproto::MOUSE_PRESS => {
            dirty = true;
            // Click places the caret (double = word, triple = all);
            // Shift+click extends the selection.
            let shift = st.mods & sys::KMOD_SHIFT != 0;
            ed.title.press_at(x, y, shift);
            ed.loc.press_at(x, y, shift);
            ed.notes.on_event(&ev);
            if let WidgetEvent::Toggled(on) = ed.all_day.on_event(&ev) {
                if !on && ed.st_min == ed.en_min && picker_day(&ed.sd) == picker_day(&ed.ed) {
                    ed.st_min = 9 * 60;
                    ed.en_min = 10 * 60;
                }
                ed.validate();
            }
            ed.sd.on_event(&ev);
            ed.ed.on_event(&ev);
            if ed.repeat != 0 && ed.until_on {
                ed.ud.on_event(&ev);
            }
            match hit {
                Hit::EdStartTime => ed.open_popup(hit, ed.r_start_time),
                Hit::EdEndTime => ed.open_popup(hit, ed.r_end_time),
                Hit::EdRepeat => ed.open_popup(hit, ed.r_repeat),
                Hit::EdEndRepeat => ed.open_popup(hit, ed.r_end_repeat),
                Hit::EdAlert => ed.open_popup(hit, ed.r_alert),
                Hit::EdColor(c) => ed.color = c,
                Hit::EdSave => {
                    save_editor(st);
                    return true;
                }
                Hit::EdCancel => {
                    st.editor = None;
                    st.bg_dirty = true;
                    return true;
                }
                Hit::EdDelete => {
                    let id = ed.id;
                    ask_delete(st, id);
                    return true;
                }
                _ => {}
            }
        }
        _ => {}
    }
    if let Some(ed) = st.editor.as_ref() {
        if overlay_before || ed.any_overlay() {
            st.bg_dirty = true;
        }
    }
    dirty
}

fn editor_key(st: &mut State, k: &sys::KeyEvent) -> bool {
    let Some(ed) = st.editor.as_mut() else { return false };
    let ctrl = k.mods & sys::KMOD_CTRL != 0;
    let shift = k.mods & sys::KMOD_SHIFT != 0;
    // Choice popup keyboard.
    if let Some(pop) = ed.popup.as_mut() {
        let n = match pop.kind {
            Hit::EdStartTime | Hit::EdEndTime => 96,
            Hit::EdRepeat => 5,
            Hit::EdEndRepeat => 2,
            _ => store::ALERT_CHOICES.len() as i32,
        };
        let vis = popup_rows(n);
        match k.code {
            sys::KEY_UP | sys::KEY_DOWN => {
                let d = if k.code == sys::KEY_UP { -1 } else { 1 };
                pop.hot = (pop.hot + d).clamp(0, n - 1);
                if pop.hot < pop.top {
                    pop.top = pop.hot;
                } else if pop.hot >= pop.top + vis {
                    pop.top = pop.hot - vis + 1;
                }
            }
            sys::KEY_ENTER | sys::KEY_SPACE => {
                let (kd, i) = (pop.kind, pop.hot);
                ed.popup = None;
                ed.pick(kd, i);
                st.bg_dirty = true;
            }
            sys::KEY_ESC => {
                ed.popup = None;
                st.bg_dirty = true;
            }
            _ => return false,
        }
        return true;
    }
    if ed.sd.overlay_active() || ed.ed.overlay_active() || ed.ud.overlay_active() {
        if k.code == sys::KEY_ESC {
            ed.close_pickers();
            st.bg_dirty = true;
            return true;
        }
        return false;
    }
    let focus = ed.focus();
    match k.code {
        sys::KEY_ESC => {
            st.editor = None;
            st.bg_dirty = true;
            return true;
        }
        sys::KEY_TAB => {
            let order = [Focus::Title, Focus::Loc, Focus::Notes];
            let cur = order.iter().position(|f| *f == focus);
            let next = match cur {
                Some(i) => (i as i32 + if shift { -1 } else { 1 }).rem_euclid(3) as usize,
                None => 0,
            };
            ed.set_focus(order[next]);
            return true;
        }
        sys::KEY_ENTER if ctrl || focus != Focus::Notes => {
            save_editor(st);
            return true;
        }
        _ => {}
    }
    if ctrl && letter(k, b's') {
        save_editor(st);
        return true;
    }
    // Single-line fields: the shared line editor's key path (caret and
    // selection keys, word jumps, Home/End, clipboard, undo, typing).
    match focus {
        Focus::Title => return ed.title.key_event(k) != EditResult::Ignored,
        Focus::Loc => return ed.loc.key_event(k) != EditResult::Ignored,
        _ => {}
    }
    let bytes: Vec<u8> = k.text().to_vec();
    let mut dirty = false;
    for b in bytes {
        let r = match focus {
            Focus::Notes => ed.notes.on_key(b),
            _ => false,
        };
        dirty |= r;
    }
    dirty || focus != Focus::None
}

/// Is (x, y) over one of the open editor's text fields (I-beam pointer)?
fn editor_text_at(st: &State, x: i32, y: i32) -> bool {
    let Some(ed) = st.editor.as_ref() else { return false };
    if st.confirm.is_open() || ed.any_overlay() {
        return false;
    }
    ed.title.bounds.contains(x, y) || ed.loc.bounds.contains(x, y) || ed.notes.cursor_hint(x, y) == widget::CursorKind::Text
}

fn editor_scroll(st: &mut State, x: i32, y: i32, delta: i32) -> bool {
    let Some(ed) = st.editor.as_mut() else { return false };
    if let Some(pop) = ed.popup.as_mut() {
        let n = match pop.kind {
            Hit::EdStartTime | Hit::EdEndTime => 96,
            _ => return false,
        };
        let vis = popup_rows(n);
        let nt = (pop.top - delta * 2).clamp(0, n - vis);
        if nt != pop.top {
            pop.top = nt;
            return true;
        }
        return false;
    }
    if ed.notes.bounds.contains(x, y) {
        return ed.notes.on_event(&EventCtx::wheel_at(x, y, delta)) != WidgetEvent::None;
    }
    false
}

// ── Main ────────────────────────────────────────────────────────────────────
fn load_config() -> bool {
    let cfg = DesktopConfig::load();
    let tzs = cfg.tz_offset_min as i64 * 60;
    let changed = TZ.swap(tzs, Ordering::Relaxed) != tzs || H24.swap(cfg.clock_24h, Ordering::Relaxed) != cfg.clock_24h;
    DBL_MS.store(cfg.double_click_ms.clamp(150, 1500) as i64, Ordering::Relaxed);
    changed
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    apptheme::init();
    load_config();
    sys::debug(b"[calendar] starting");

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
    let mut phys = match sys::fb_info() {
        Some(i) => ((W * us() as u32).min(i.width), (H * us() as u32).min(i.height)),
        None => (W, H),
    };
    let reg = wsproto::register_ex(phys.0 as u16, phys.1 as u16, sw as u16, shm as u64, b"Calendar", wsproto::REG_KEY_EVENTS, 0);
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

    // Reserve the canvas at the full surface size, then shrink to the window
    // (`resize` keeps the capacity: a later maximize never reallocates).
    let mut canvas = Canvas::new(sw, sh);
    canvas.resize(phys.0, phys.1);
    if let Some(f) = sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0").and_then(|b| ttf::Ttf::load(&b)) {
        canvas.set_ttf(f);
    }
    canvas.load_fallback_fonts();

    let t = today();
    let mut st = State {
        view: View::Month,
        sel_day: t,
        today: t,
        series: Vec::new(),
        gen: 0,
        version: 0,
        occ: Vec::new(),
        occ_key: (0, 0, u64::MAX),
        ww: phys.0 as i32 / us(),
        wh: phys.1 as i32 / us(),
        hits: Vec::new(),
        hover: Hit::None,
        grid: Grid::empty(),
        scroll: 8 * hour_h(),
        scroll_pending: true,
        agenda_scroll: 0,
        sel_ev: None,
        press: None,
        last_press: (0, 0, 0),
        editor: None,
        confirm: Dialog::new("", "", &[tr("common.ok")]),
        del_id: 0,
        bg_dirty: true,
        minute: now() / 60,
        mods: 0,
    };
    store::changed_since(&mut st.gen);
    st.reload();

    let mut redraw = |canvas: &mut Canvas, st: &mut State, full: bool| {
        render(canvas, st);
        let (cw, ch) = ((st.ww * us()) as u16, (st.wh * us()) as u16);
        let diff = canvas.resolve_downsample_diff(1, shm_px, sw);
        if full {
            sys::display_send_to(server, wsproto::commit(window_id, 0, 0, cw, ch).as_slice());
        } else if let Some((y0, y1)) = diff {
            sys::display_send_to(server, wsproto::commit(window_id, 0, y0 as u16, cw, (y1 - y0) as u16).as_slice());
        }
    };
    redraw(&mut canvas, &mut st, true);

    let mut next_poll = now_ms() + 1000;
    let mut pointer = sys::PointerShape::new();
    loop {
        let mut dirty = false;
        let mut full = false;
        loop {
            let (n, _from) = sys::msgrecv_from_server(&mut buf);
            if n == 0 {
                break;
            }
            let msg = &buf[..n];
            match wsproto::tag(msg) {
                wsproto::KEYEV => {
                    let (_wid, k) = wsproto::parse_keyev(msg);
                    st.mods = k.mods;
                    if !k.down() {
                        continue;
                    }
                    if st.confirm.is_open() {
                        st.confirm.key_event(&k);
                        if let Some(i) = st.confirm.take_choice() {
                            on_confirm(&mut st, i);
                        }
                        st.bg_dirty = true;
                        dirty = true;
                    } else if st.editor.is_some() {
                        if editor_key(&mut st, &k) {
                            dirty = true;
                        }
                    } else if main_key(&mut st, &k) {
                        dirty = true;
                    }
                }
                wsproto::MOUSE => {
                    let (kind, _wid, mx, my, btn) = wsproto::parse_mouse(msg);
                    let (x, y) = (mx as i32 / us(), my as i32 / us());
                    if st.confirm.is_open() {
                        let ev = EventCtx::from_ws_mouse(kind, x, y, btn);
                        match st.confirm.on_event(&ev) {
                            WidgetEvent::Selected(i) => {
                                st.confirm.close();
                                on_confirm(&mut st, i);
                                dirty = true;
                            }
                            WidgetEvent::None => {}
                            _ => dirty = true,
                        }
                        if kind != wsproto::MOUSE_MOVE {
                            dirty = true;
                        }
                    } else if st.editor.is_some() {
                        if editor_mouse(&mut st, kind, x, y, btn) {
                            dirty = true;
                        }
                    } else if main_mouse(&mut st, kind, x, y, btn) {
                        dirty = true;
                    }
                    pointer.text_if(server, window_id, editor_text_at(&st, x, y));
                }
                wsproto::SCROLL => {
                    let (_wid, sx, sy, delta) = wsproto::parse_scroll(msg);
                    let (x, y) = (sx as i32 / us(), sy as i32 / us());
                    if st.confirm.is_open() {
                    } else if st.editor.is_some() {
                        if editor_scroll(&mut st, x, y, delta as i32) {
                            dirty = true;
                        }
                    } else if main_scroll(&mut st, delta as i32) {
                        dirty = true;
                    }
                }
                wsproto::RESIZE => {
                    let (_wid, rw, rh) = wsproto::parse_resize(msg);
                    let (nw, nh) = wsproto::clamp_resize(rw, rh, sw, sh);
                    if (nw, nh) != phys {
                        phys = (nw, nh);
                        canvas.resize(nw, nh);
                        st.ww = nw as i32 / us();
                        st.wh = nh as i32 / us();
                        st.bg_dirty = true;
                        dirty = true;
                        full = true;
                    }
                }
                wsproto::CLOSEREQ => {
                    sys::display_send_to(server, wsproto::close(window_id).as_slice());
                    let _ = sys::shm_detach(shm as u64);
                    sys::exit(0);
                }
                _ => {}
            }
        }
        // Theme / language / UI scale.
        if apptheme::poll() {
            st.ww = phys.0 as i32 / us();
            st.wh = phys.1 as i32 / us();
            if let Some(ed) = st.editor.as_mut() {
                ed.relocalize();
            }
            st.occ_key.2 = u64::MAX; // first weekday may have changed
            st.bg_dirty = true;
            dirty = true;
            full = true;
        }
        let t = now_ms();
        if t >= next_poll {
            next_poll = t + 1000;
            if load_config() {
                st.version += 1;
                st.bg_dirty = true;
                dirty = true;
            }
            if store::changed_since(&mut st.gen) {
                st.reload();
                dirty = true;
            }
            let td = today();
            if td != st.today {
                // Midnight: follow today if it was selected.
                if st.sel_day == st.today {
                    st.sel_day = td;
                }
                st.today = td;
                st.bg_dirty = true;
                dirty = true;
            }
            let m = now() / 60;
            if m != st.minute {
                st.minute = m;
                if matches!(st.view, View::Day | View::Week) && st.press.is_none() {
                    st.bg_dirty = true;
                    dirty = true;
                }
            }
        }
        if dirty {
            if st.editor.is_none() {
                st.bg_dirty = true;
            }
            redraw(&mut canvas, &mut st, full);
        }
        sys::sleep(1);
    }
}
