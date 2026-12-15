//! Due-time alerts for reminders and calendar events.
//!
//! The agent runs for the whole session as the logged-in user, so it can
//! read the user's stores. Every `CHECK_MS` it:
//!
//! * posts a notification for each open reminder whose due time has passed
//!   and whose alert wasn't shown (`pim::reminders::due_unnotified`), then
//!   marks it notified in the store (so neither a restart nor another
//!   session re-alerts). More than `MAX_INDIVIDUAL` at once (e.g. after
//!   being logged out for a while) collapse into one summary notification;
//! * posts one notification per calendar event occurrence whose alert time
//!   (`start - alert_min` minutes) fell within the last `LOOKBACK_S`
//!   seconds. Occurrences already alerted are remembered by
//!   (event id, occurrence start) in memory and in `~/.config/event-alerts`,
//!   so a restarted agent doesn't repeat them; the lookback also catches
//!   alerts that fell due while the agent was briefly not running.
//!
//! Notifications go through `sys::notify` (wsproto NOTIFY). The compositor
//! applies Do Not Disturb (history only, no banner / sound) and per-app
//! muting there, so nothing extra is needed here.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::desktop_config::DesktopConfig;
use mikro_gui::i18n::{self, tr, trf, DateTime};
use mikro_gui::pim::{events, reminders};
use mikro_gui::sys;

/// How often the stores are checked (ms of uptime).
const CHECK_MS: i64 = 20_000;
/// First check this long after the agent starts (login stays snappy).
const FIRST_CHECK_MS: i64 = 4_000;
/// Event alerts that fell due up to this long ago still fire.
const LOOKBACK_S: i64 = 10 * 60;
/// Longest event alert lead time considered (one week).
const MAX_LEAD_S: i64 = 7 * 86_400;
/// More due reminders than this at once → one summary notification.
const MAX_INDIVIDUAL: usize = 3;
/// Forget alerted occurrences that started this long ago.
const KEEP_S: i64 = 3 * 86_400;
/// The RTC isn't set (or is nonsense) before this: don't alert.
const SANE_EPOCH: i64 = 1_600_000_000;

pub struct Alerts {
    next_check: i64,
    state_path: String,
    /// (event id, occurrence start) already alerted.
    alerted: Vec<(u32, i64)>,
    loaded: bool,
    /// Reminders notified but whose `notified` flag couldn't be written
    /// (read-only home…): never re-alert them in this session.
    rem_fallback: Vec<u32>,
}

impl Alerts {
    pub fn new(home: &str) -> Alerts {
        Alerts {
            next_check: sys::vdso_uptime_ms() + FIRST_CHECK_MS,
            state_path: format!("{}/.config/event-alerts", home.trim_end_matches('/')),
            alerted: Vec::new(),
            loaded: false,
            rem_fallback: Vec::new(),
        }
    }

    /// Call from the main loop; does work only every `CHECK_MS`.
    pub fn tick(&mut self, uptime_ms: i64) {
        if uptime_ms < self.next_check {
            return;
        }
        self.next_check = uptime_ms + CHECK_MS;
        let now = sys::gettime();
        if now < SANE_EPOCH {
            return;
        }
        // Texts follow the current UI language and clock settings.
        i18n::reload();
        let cfg = DesktopConfig::load();
        let clock = Clock { tz: cfg.tz_offset_min as i64 * 60, h24: cfg.clock_24h, now };
        self.check_reminders(&clock);
        self.check_events(&clock);
    }

    fn check_reminders(&mut self, c: &Clock) {
        let due: Vec<reminders::Reminder> =
            reminders::due_unnotified(c.now).into_iter().filter(|r| !self.rem_fallback.contains(&r.id)).collect();
        if due.is_empty() {
            return;
        }
        let ids: Vec<u32> = due.iter().map(|r| r.id).collect();
        // Mark first: if the write fails we still alert once (fallback set),
        // never every 20 s.
        if reminders::mark_notified_many(&ids) == 0 {
            self.rem_fallback.extend_from_slice(&ids);
        }
        if due.len() > MAX_INDIVIDUAL {
            let n = i18n::fmt().int(due.len() as i64);
            notify(&trf("deskd.reminders_overdue", &n), tr("deskd.reminders_overdue_body"));
            return;
        }
        for r in &due {
            let title = if r.title.trim().is_empty() { String::from(tr("deskd.reminder")) } else { String::from(r.title.trim()) };
            let mut body = trf("deskd.reminder_due", &c.when(r.due));
            if let Some(first) = r.notes.lines().map(str::trim).find(|l| !l.is_empty()) {
                body.push_str(" · ");
                body.push_str(first);
            }
            notify(&title, &body);
        }
    }

    fn load_state(&mut self, now: i64) {
        self.loaded = true;
        let Some(b) = sys::read_file(&cpath(&self.state_path)) else { return };
        let s = String::from_utf8_lossy(&b);
        for line in s.lines() {
            let mut it = line.split_whitespace();
            if let (Some(Ok(id)), Some(Ok(start))) = (it.next().map(str::parse::<u32>), it.next().map(str::parse::<i64>)) {
                if start >= now - KEEP_S && !self.alerted.contains(&(id, start)) {
                    self.alerted.push((id, start));
                }
            }
        }
    }

    fn save_state(&self) {
        let mut s = String::new();
        for (id, start) in &self.alerted {
            s.push_str(&format!("{} {}\n", id, start));
        }
        let dir = self.state_path.rsplit_once('/').map_or("", |(d, _)| d);
        if !dir.is_empty() {
            let _ = sys::mkdir(&cpath(dir), 0o755);
        }
        let _ = sys::write_file(&cpath(&self.state_path), s.as_bytes());
    }

    fn check_events(&mut self, c: &Clock) {
        if !self.loaded {
            self.load_state(c.now);
        }
        let now = c.now;
        let before = self.alerted.len();
        self.alerted.retain(|&(_, start)| start >= now - KEEP_S);
        let mut dirty = self.alerted.len() != before;
        // Occurrences whose alert time t = start - lead lies in
        // (now - LOOKBACK, now]  ⇒  start ∈ (now - LOOKBACK, now + MAX_LEAD].
        for ev in events::list_range(now - LOOKBACK_S, now + MAX_LEAD_S + 1) {
            if ev.alert_min < 0 || ev.start <= now - LOOKBACK_S {
                continue;
            }
            let lead = (ev.alert_min as i64 * 60).min(MAX_LEAD_S);
            let t = ev.start - lead;
            if t > now || t <= now - LOOKBACK_S {
                continue;
            }
            let key = (ev.id, ev.start);
            if self.alerted.contains(&key) {
                continue;
            }
            self.alerted.push(key);
            dirty = true;
            let title = if ev.title.trim().is_empty() { String::from(tr("deskd.event")) } else { String::from(ev.title.trim()) };
            let mut body = c.event_when(&ev);
            if !ev.location.trim().is_empty() {
                body.push_str(" · ");
                body.push_str(ev.location.trim());
            }
            notify(&title, &body);
        }
        if dirty {
            self.save_state();
        }
    }
}

struct Clock {
    /// Time-zone offset (seconds).
    tz: i64,
    h24: bool,
    /// UTC now.
    now: i64,
}

impl Clock {
    fn day(&self, t: i64) -> i64 {
        (t + self.tz).div_euclid(86_400)
    }
    fn time(&self, t: i64) -> String {
        let d = DateTime::from_unix(t + self.tz);
        i18n::fmt().time(d.hour, d.minute, self.h24)
    }
    /// "2:05 PM" today, "Tomorrow at 9:00 AM", else "Oct 14, 2026 2:05 PM".
    fn when(&self, t: i64) -> String {
        let (d, today) = (self.day(t), self.day(self.now));
        if d == today {
            self.time(t)
        } else if d == today + 1 {
            trf("deskd.tomorrow_at", &self.time(t))
        } else {
            let f = i18n::fmt();
            format!("{} {}", f.date_medium(&DateTime::from_unix(t + self.tz)), self.time(t))
        }
    }
    fn event_when(&self, ev: &events::Event) -> String {
        if ev.all_day {
            let (d, today) = (self.day(ev.start), self.day(self.now));
            return if d <= today {
                String::from(tr("deskd.event_all_day_today"))
            } else if d == today + 1 {
                String::from(tr("deskd.event_all_day_tomorrow"))
            } else {
                i18n::fmt().date_medium(&DateTime::from_unix(ev.start + self.tz))
            };
        }
        let dt = ev.start - self.now;
        if dt <= -60 {
            trf("deskd.event_started", &self.time(ev.start))
        } else if dt < 60 {
            String::from(tr("deskd.event_now"))
        } else if dt <= 3600 {
            trf("deskd.event_in_min", &i18n::fmt().int((dt + 59) / 60))
        } else {
            trf("deskd.event_at", &self.when(ev.start))
        }
    }
}

fn cpath(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

/// `s` cut to at most `max` bytes on a char boundary (NOTIFY's fixed fields
/// would otherwise split a UTF-8 sequence), with an ellipsis when cut.
fn fit(s: &str, max: usize) -> String {
    if s.len() <= max {
        return String::from(s);
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut o = String::from(&s[..end]);
    o.push('…');
    o
}

fn notify(title: &str, body: &str) {
    sys::notify(&fit(title, 47), &fit(body, 159));
}
