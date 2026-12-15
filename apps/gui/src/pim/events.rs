//! Calendar events store (`~/.calendar/events`). Owned by the Calendar app;
//! the desktop calendar widget and the desktop agent (event alerts) read it.
//!
//! # Times
//! Every time is UTC Unix seconds. Display code adds the Settings time zone
//! ([`tz_offset_secs`]). An all-day event starts at LOCAL midnight of its
//! first day (as UTC seconds) and ends at local midnight after its last day
//! (exclusive), so a range query treats it like any other event.
//!
//! # Repeats
//! A repeating event is stored once (the "series"); [`list_range`] expands it
//! into occurrences that overlap the range. Each occurrence is a copy of the
//! series with `start` / `end` moved, and keeps the series `id`. Repeats are
//! computed on the local calendar (monthly on the 31st skips short months,
//! yearly on Feb 29 only lands in leap years). `repeat_until` (0 = forever)
//! stops the series: only occurrences starting before it are produced.
//!
//! # File format (UTF-8 text, one record per line, tab-separated)
//! ```text
//! MIKROCAL	1
//! N	<next id>
//! E	id	start	end	all_day	color	alert_min	repeat	repeat_until	title	location	notes
//! ```
//! Text fields escape `\` `TAB` `LF` `CR` as `\\` `\t` `\n` `\r`. Parsing is
//! tolerant: unknown or malformed lines are skipped, missing trailing fields
//! take defaults, extra trailing fields are ignored (room to grow). Writes go
//! to `events.tmp` and are renamed over `events` (the FS refuses to rename
//! over an existing file, so the old file is unlinked first; a reader that
//! finds no `events` falls back to `events.tmp`). If rename fails the file is
//! rewritten in place. Every write bumps `~/.calendar/stamp`, which
//! [`changed_since`] compares (cheap: one small read + one stat).

use alloc::string::String;
use alloc::vec::Vec;

/// Event colour palette (index = `Event::color`): blue, green, red, orange,
/// purple, teal, pink, yellow. Reused by the desktop calendar widget.
pub const EVENT_COLORS: [u32; 8] = [0x3B82F6, 0x22A55B, 0xE5484D, 0xF08C2B, 0x8B5CF6, 0x14A3B8, 0xE6559A, 0xD9A400];

/// Alert choices the Calendar editor offers (minutes before start; -1 = none).
pub const ALERT_CHOICES: [i32; 7] = [-1, 0, 5, 15, 30, 60, 1440];

pub const REPEAT_NONE: u8 = 0;
pub const REPEAT_DAILY: u8 = 1;
pub const REPEAT_WEEKLY: u8 = 2;
pub const REPEAT_MONTHLY: u8 = 3;
pub const REPEAT_YEARLY: u8 = 4;

const DAY: i64 = 86_400;

#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Event {
    /// 0 for an event not saved yet.
    pub id: u32,
    pub title: String,
    /// UTC Unix seconds; `end >= start`. All-day events span whole local days.
    pub start: i64,
    pub end: i64,
    pub all_day: bool,
    /// Index into [`EVENT_COLORS`].
    pub color: u8,
    pub location: String,
    pub notes: String,
    /// Alert this many minutes before `start` (-1 = none).
    pub alert_min: i32,
    /// Repeat: 0 none, 1 daily, 2 weekly, 3 monthly, 4 yearly.
    pub repeat: u8,
    /// Last moment of a repeating series (UTC; occurrences must start before
    /// it). 0 = repeats forever.
    pub repeat_until: i64,
}

impl Event {
    /// Duration in seconds (never negative).
    pub fn duration(&self) -> i64 {
        (self.end - self.start).max(0)
    }
    /// Does `[start, end)` overlap `[from, to)`? Zero-length events count
    /// when their instant falls inside the range.
    pub fn overlaps(&self, from: i64, to: i64) -> bool {
        if self.end <= self.start {
            self.start >= from && self.start < to
        } else {
            self.start < to && self.end > from
        }
    }
}

/// RGB of an event colour index (out-of-range indices wrap).
pub fn color_of(idx: u8) -> u32 {
    EVENT_COLORS[idx as usize % EVENT_COLORS.len()]
}

// ── Civil-date math (pure) ───────────────────────────────────────────────────

/// Days since 1970-01-01 of the proleptic Gregorian date `y-m-d`.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = ((m + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// (year, month 1..=12, day 1..=31) of a day number.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

/// 0 = Sunday … 6 = Saturday.
pub fn weekday_of_day(days: i64) -> u32 {
    (days + 4).rem_euclid(7) as u32
}

pub fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// The Settings time zone as seconds east of UTC.
pub fn tz_offset_secs() -> i64 {
    crate::desktop_config::DesktopConfig::load().tz_offset_min as i64 * 60
}

/// Local day number (days since 1970-01-01 in local time) of a UTC instant.
pub fn local_day(utc: i64, tz_secs: i64) -> i64 {
    (utc + tz_secs).div_euclid(DAY)
}

/// UTC seconds of local midnight starting local day `day`.
pub fn day_start_utc(day: i64, tz_secs: i64) -> i64 {
    day * DAY - tz_secs
}

/// Move a local wall time by whole months, keeping the time of day. `None`
/// when the day doesn't exist in the target month (Jan 31 + 1 month).
fn add_months_local(local: i64, months: i64) -> Option<i64> {
    let days = local.div_euclid(DAY);
    let sod = local.rem_euclid(DAY);
    let (y, m, d) = civil_from_days(days);
    let m0 = y * 12 + (m as i64 - 1) + months;
    let (ny, nm) = (m0.div_euclid(12), (m0.rem_euclid(12) + 1) as u32);
    if d > days_in_month(ny, nm) {
        return None;
    }
    Some(days_from_civil(ny, nm, d) * DAY + sod)
}

/// Expand `series` into the occurrences overlapping `[from, to)`, sorted by
/// start (all-day first on ties). Pure: `tz_secs` is the local offset used
/// for month / year arithmetic.
pub fn expand(series: &[Event], from: i64, to: i64, tz_secs: i64) -> Vec<Event> {
    let mut out = Vec::new();
    for ev in series {
        expand_one(ev, from, to, tz_secs, &mut out);
    }
    out.sort_by(|a, b| a.start.cmp(&b.start).then(b.all_day.cmp(&a.all_day)).then(a.end.cmp(&b.end)).then(a.id.cmp(&b.id)));
    out
}

/// Hard cap on occurrences one series produces per query (a daily event over
/// a decade-long range must not exhaust the heap).
const MAX_OCC: usize = 2000;

fn expand_one(ev: &Event, from: i64, to: i64, tz: i64, out: &mut Vec<Event>) {
    let dur = ev.duration();
    let until = if ev.repeat_until > 0 { ev.repeat_until } else { i64::MAX };
    let push = |out: &mut Vec<Event>, s: i64| {
        let mut o = ev.clone();
        o.start = s;
        o.end = s + dur;
        out.push(o);
    };
    match ev.repeat {
        REPEAT_DAILY | REPEAT_WEEKLY => {
            let step = if ev.repeat == REPEAT_DAILY { DAY } else { 7 * DAY };
            // First k whose occurrence may still end after `from`.
            let mut k = if from - dur > ev.start { (from - dur - ev.start) / step } else { 0 };
            let mut n = 0;
            loop {
                let s = ev.start + k * step;
                if s >= to || s >= until || n >= MAX_OCC {
                    break;
                }
                let o = Event { start: s, end: s + dur, ..Event::default() };
                if o.overlaps(from, to) {
                    push(out, s);
                    n += 1;
                }
                k += 1;
            }
        }
        REPEAT_MONTHLY | REPEAT_YEARLY => {
            let step = if ev.repeat == REPEAT_MONTHLY { 1 } else { 12 };
            let local0 = ev.start + tz;
            // Jump close to the range: months between the series start and `from`.
            let (y0, m0, _) = civil_from_days(local0.div_euclid(DAY));
            let (yf, mf, _) = civil_from_days((from - dur + tz).div_euclid(DAY));
            let diff = (yf * 12 + mf as i64) - (y0 * 12 + m0 as i64);
            let mut k = if diff > 1 { (diff - 1) / step } else { 0 };
            let mut n = 0;
            let mut misses = 0;
            loop {
                let Some(local) = add_months_local(local0, k * step) else {
                    k += 1;
                    misses += 1;
                    if misses > 48 {
                        break;
                    }
                    continue;
                };
                let s = local - tz;
                if s >= to || s >= until || n >= MAX_OCC {
                    break;
                }
                let o = Event { start: s, end: s + dur, ..Event::default() };
                if o.overlaps(from, to) {
                    push(out, s);
                    n += 1;
                }
                k += 1;
            }
        }
        _ => {
            if ev.overlaps(from, to) {
                out.push(ev.clone());
            }
        }
    }
}

// ── Serialization (pure) ─────────────────────────────────────────────────────

const MAGIC: &str = "MIKROCAL";

fn escape_into(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some(o) => out.push(o),
            None => out.push('\\'),
        }
    }
    out
}

/// The store file's text for `events` (+ the next id to hand out).
pub fn serialize(events: &[Event], next_id: u32) -> String {
    let mut s = String::new();
    s.push_str(MAGIC);
    s.push_str("\t1\nN\t");
    s.push_str(&alloc::format!("{}\n", next_id));
    for e in events {
        s.push_str(&alloc::format!(
            "E\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t",
            e.id, e.start, e.end, e.all_day as u8, e.color, e.alert_min, e.repeat, e.repeat_until
        ));
        escape_into(&mut s, &e.title);
        s.push('\t');
        escape_into(&mut s, &e.location);
        s.push('\t');
        escape_into(&mut s, &e.notes);
        s.push('\n');
    }
    s
}

/// Parse store text → (events sorted by id, next id). Malformed lines are skipped.
pub fn parse(text: &str) -> (Vec<Event>, u32) {
    let mut evs: Vec<Event> = Vec::new();
    let mut next = 1u32;
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let f: Vec<&str> = line.split('\t').collect();
        match f[0] {
            "N" => {
                if let Some(n) = f.get(1).and_then(|v| v.trim().parse::<u32>().ok()) {
                    next = next.max(n);
                }
            }
            "E" => {
                if let Some(e) = parse_event(&f) {
                    next = next.max(e.id.saturating_add(1));
                    // A repeated id: the later line wins.
                    if let Some(old) = evs.iter_mut().find(|o| o.id == e.id) {
                        *old = e;
                    } else {
                        evs.push(e);
                    }
                }
            }
            _ => {}
        }
    }
    evs.sort_by_key(|e| e.id);
    (evs, next)
}

fn parse_event(f: &[&str]) -> Option<Event> {
    let num = |i: usize| f.get(i).and_then(|v| v.trim().parse::<i64>().ok());
    let id = num(1)?;
    let start = num(2)?;
    let end = num(3)?;
    if id <= 0 || id > u32::MAX as i64 {
        return None;
    }
    let text = |i: usize| f.get(i).map(|v| unescape(v)).unwrap_or_default();
    Some(Event {
        id: id as u32,
        start,
        end: end.max(start),
        all_day: num(4).unwrap_or(0) != 0,
        color: (num(5).unwrap_or(0).rem_euclid(EVENT_COLORS.len() as i64)) as u8,
        alert_min: num(6).unwrap_or(-1).clamp(-1, 60 * 24 * 28) as i32,
        repeat: num(7).filter(|r| (0..=4).contains(r)).unwrap_or(0) as u8,
        repeat_until: num(8).unwrap_or(0).max(0),
        title: text(9),
        location: text(10),
        notes: text(11),
    })
}

// ── Files ────────────────────────────────────────────────────────────────────

fn dir() -> String {
    alloc::format!("{}/.calendar", super::home())
}

fn cpath(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

fn read_text(path: &str) -> Option<String> {
    let bytes = crate::sys::read_file_all(&cpath(path))?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Current store contents (series, not expanded) + next id.
fn load() -> (Vec<Event>, u32) {
    let d = dir();
    let text = read_text(&alloc::format!("{}/events", d)).or_else(|| read_text(&alloc::format!("{}/events.tmp", d)));
    match text {
        Some(t) => parse(&t),
        None => (Vec::new(), 1),
    }
}

fn read_stamp(d: &str) -> u64 {
    crate::sys::read_file(&cpath(&alloc::format!("{}/stamp", d)))
        .and_then(|b| core::str::from_utf8(&b).ok().and_then(|s| s.trim().parse::<u64>().ok()))
        .unwrap_or(0)
}

/// Write the whole store (temp + rename, falling back to an in-place write).
fn store(events: &[Event], next_id: u32) -> bool {
    let d = dir();
    let _ = crate::sys::mkdir(&cpath(&d), 0o700);
    let text = serialize(events, next_id);
    let main = cpath(&alloc::format!("{}/events", d));
    let tmp = cpath(&alloc::format!("{}/events.tmp", d));
    let ok = if crate::sys::write_file(&tmp, text.as_bytes()) {
        let _ = crate::sys::unlink(&main);
        if crate::sys::rename(&tmp, &main) == 0 {
            true
        } else {
            let ok = crate::sys::write_file(&main, text.as_bytes());
            if ok {
                let _ = crate::sys::unlink(&tmp);
            }
            ok
        }
    } else {
        crate::sys::write_file(&main, text.as_bytes())
    };
    if ok {
        let next = read_stamp(&d).wrapping_add(1).max(1);
        let _ = crate::sys::write_file(&cpath(&alloc::format!("{}/stamp", d)), alloc::format!("{}\n", next).as_bytes());
    }
    ok
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Every stored event (series, not expanded), by id.
pub fn load_all() -> Vec<Event> {
    load().0
}

/// One stored event (the series for a repeating event).
pub fn get(id: u32) -> Option<Event> {
    load().0.into_iter().find(|e| e.id == id)
}

/// Events (repeats expanded into occurrences) overlapping `[from, to)`,
/// sorted by start.
pub fn list_range(from: i64, to: i64) -> Vec<Event> {
    expand(&load().0, from, to, tz_offset_secs())
}

/// Occurrences on the local day starting at `day_start_utc` (UTC seconds of
/// local midnight, e.g. `day_start_utc(local_day(now, tz), tz)`).
pub fn occurrences_on_day(day_start_utc: i64) -> Vec<Event> {
    list_range(day_start_utc, day_start_utc + DAY)
}

/// Occurrences whose alert time (`start - alert_min` minutes) falls in
/// `[from, to)`, as `(alert_time, occurrence)` sorted by alert time — what
/// the desktop agent polls (keep `to` = now, `from` = last poll).
pub fn alerts_between(from: i64, to: i64) -> Vec<(i64, Event)> {
    // An alert fires at most 28 days before its event.
    let lead = 60 * 24 * 28 * 60;
    let mut v: Vec<(i64, Event)> = load()
        .0
        .iter()
        .filter(|e| e.alert_min >= 0)
        .flat_map(|e| expand(core::slice::from_ref(e), from, to + lead, tz_offset_secs()))
        .map(|o| (o.start - o.alert_min as i64 * 60, o))
        .filter(|(t, _)| *t >= from && *t < to)
        .collect();
    v.sort_by_key(|(t, _)| *t);
    v
}

/// Create (`id == 0`) or update an event; sets `id`. False if it couldn't
/// be written (or an update names an id that no longer exists).
pub fn save(ev: &mut Event) -> bool {
    if ev.end < ev.start {
        ev.end = ev.start;
    }
    let (mut evs, mut next) = load();
    if ev.id == 0 {
        ev.id = next.max(1);
        next = ev.id + 1;
        evs.push(ev.clone());
    } else if let Some(old) = evs.iter_mut().find(|e| e.id == ev.id) {
        *old = ev.clone();
    } else {
        // Deleted elsewhere meanwhile: re-create it under its id.
        next = next.max(ev.id + 1);
        evs.push(ev.clone());
    }
    store(&evs, next)
}

pub fn delete(id: u32) -> bool {
    let (mut evs, next) = load();
    let n = evs.len();
    evs.retain(|e| e.id != id);
    if evs.len() == n {
        return false;
    }
    store(&evs, next)
}

/// True when the store changed since `*gen` (updates it). Cheap: reads the
/// small stamp file and stats the store (catches hand edits too).
pub fn changed_since(gen: &mut u64) -> bool {
    let d = dir();
    let mut st = crate::sys::Stat::zeroed();
    let meta = if crate::sys::stat(&cpath(&alloc::format!("{}/events", d)), &mut st) == 0 {
        (st.size << 1) ^ ((st.mtime as u64) << 40) | 1
    } else {
        0
    };
    let v = read_stamp(&d).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ meta;
    if v != *gen {
        *gen = v;
        true
    } else {
        false
    }
}
