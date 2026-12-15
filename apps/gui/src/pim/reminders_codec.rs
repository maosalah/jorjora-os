//! Pure model + text (de)serialization of the reminders store — no I/O, no
//! crate dependencies beyond `alloc`, so the host test harness can include
//! this file directly (`tests/gui-host/tests/reminders_store.rs`).
//!
//! File format (UTF-8 text, one record per line, fields tab-separated):
//!
//! ```text
//! mikro-reminders 1
//! next 13
//! list Groceries
//! list Work
//! r 12	1760450400	0	2	0	Work	Call the bank	ask about the card
//! ```
//!
//! * `next N` — the next free reminder id.
//! * `list NAME` — a user list, in sidebar order (a list may be empty).
//! * `r ID DUE DONE PRIO NOTIFIED LIST TITLE NOTES` — one reminder. `DUE` is
//!   UTC Unix seconds (0 = none), `DONE` / `NOTIFIED` are 0/1, `PRIO` 0..3,
//!   `LIST` "" = the default list.
//!
//! Text fields escape `\` `\t` `\n` `\r` as `\\` `\t` `\n` `\r`. Parsing is
//! tolerant: unknown lines, bad numbers and missing trailing fields fall back
//! to defaults, records without a valid id get a fresh one, and a duplicate
//! id keeps its first record.

use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Reminder {
    /// 0 for a reminder not saved yet.
    pub id: u32,
    pub title: String,
    pub notes: String,
    /// Due time, UTC Unix seconds (0 = no due date).
    pub due: i64,
    pub done: bool,
    /// List name ("" = the default list).
    pub list: String,
    /// 0 none, 1 low, 2 medium, 3 high.
    pub priority: u8,
    /// The due alert was already shown.
    pub notified: bool,
}

/// The whole store as held in memory.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Store {
    pub next_id: u32,
    /// User lists in display order (the default list "" is implicit).
    pub lists: Vec<String>,
    pub items: Vec<Reminder>,
}

pub const MAGIC: &str = "mikro-reminders 1";
/// Longest list name / title kept (chars); longer input is cut.
pub const MAX_NAME: usize = 120;
pub const MAX_TITLE: usize = 500;
pub const MAX_NOTES: usize = 8000;

pub fn escape(s: &str, out: &mut String) {
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
}

pub fn unescape(s: &str) -> String {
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
            Some('\\') => out.push('\\'),
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// `s` cut to at most `n` chars.
pub fn clip(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => String::from(&s[..i]),
        None => String::from(s),
    }
}

/// A list name as stored: one line, trimmed, length-capped.
pub fn clean_list_name(s: &str) -> String {
    let one: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    clip(one.trim(), MAX_NAME)
}

impl Store {
    /// Parse a store file (never fails; garbage yields an empty store).
    pub fn parse(text: &str) -> Store {
        let mut st = Store::default();
        let mut max_id = 0u32;
        let mut orphans: Vec<Reminder> = Vec::new();
        for raw in text.split('\n') {
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            if let Some(v) = line.strip_prefix("next ") {
                st.next_id = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("list ") {
                let name = clean_list_name(&unescape(v));
                if !name.is_empty() && !st.lists.iter().any(|l| *l == name) {
                    st.lists.push(name);
                }
            } else if let Some(v) = line.strip_prefix("r ") {
                let f: Vec<&str> = v.split('\t').collect();
                let num = |i: usize| f.get(i).and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0);
                let txt = |i: usize| f.get(i).map(|s| unescape(s)).unwrap_or_default();
                let id = f.first().and_then(|s| s.trim().parse::<u32>().ok()).unwrap_or(0);
                let r = Reminder {
                    id,
                    due: num(1).max(0),
                    done: num(2) != 0,
                    priority: num(3).clamp(0, 3) as u8,
                    notified: num(4) != 0,
                    list: clean_list_name(&txt(5)),
                    title: clip(&txt(6), MAX_TITLE),
                    notes: clip(&txt(7), MAX_NOTES),
                };
                if id == 0 || st.items.iter().any(|o| o.id == id) {
                    if id == 0 {
                        orphans.push(r);
                    }
                    continue;
                }
                max_id = max_id.max(id);
                st.items.push(r);
            }
        }
        if st.next_id <= max_id {
            st.next_id = max_id.saturating_add(1);
        }
        st.next_id = st.next_id.max(1);
        for mut r in orphans {
            r.id = st.alloc_id();
            st.items.push(r);
        }
        // Lists that only appear on reminders become user lists too.
        let used: Vec<String> = st.items.iter().filter(|r| !r.list.is_empty()).map(|r| r.list.clone()).collect();
        for l in used {
            if !st.lists.iter().any(|x| *x == l) {
                st.lists.push(l);
            }
        }
        st
    }

    pub fn serialize(&self) -> String {
        let mut s = String::from(MAGIC);
        s.push('\n');
        s.push_str(&alloc::format!("next {}\n", self.next_id.max(1)));
        for l in &self.lists {
            s.push_str("list ");
            escape(l, &mut s);
            s.push('\n');
        }
        for r in &self.items {
            s.push_str(&alloc::format!("r {}\t{}\t{}\t{}\t{}\t", r.id, r.due, r.done as u8, r.priority.min(3), r.notified as u8));
            escape(&r.list, &mut s);
            s.push('\t');
            escape(&r.title, &mut s);
            s.push('\t');
            escape(&r.notes, &mut s);
            s.push('\n');
        }
        s
    }

    pub fn alloc_id(&mut self) -> u32 {
        let max = self.items.iter().map(|r| r.id).max().unwrap_or(0);
        let id = self.next_id.max(max.saturating_add(1)).max(1);
        self.next_id = id.saturating_add(1);
        id
    }

    /// Insert (`id == 0` → new id) or replace by id. `now` decides the alert
    /// state of a new / re-dated reminder: a due time more than a minute in
    /// the past counts as already notified (no alert for a reminder entered
    /// late), a future one is armed again.
    pub fn upsert(&mut self, r: &mut Reminder, now: i64) {
        r.list = clean_list_name(&r.list);
        r.title = clip(&r.title, MAX_TITLE);
        r.notes = clip(&r.notes, MAX_NOTES);
        r.priority = r.priority.min(3);
        r.due = r.due.max(0);
        let arm = |r: &mut Reminder| r.notified = r.due != 0 && r.due < now - 60;
        if !r.list.is_empty() && !self.lists.iter().any(|l| *l == r.list) {
            self.lists.push(r.list.clone());
        }
        if r.id != 0 {
            if let Some(old) = self.items.iter_mut().find(|o| o.id == r.id) {
                if old.due != r.due {
                    arm(r);
                }
                *old = r.clone();
                return;
            }
        }
        r.id = if r.id != 0 && r.id >= self.next_id { r.id } else { self.alloc_id() };
        self.next_id = self.next_id.max(r.id.saturating_add(1));
        arm(r);
        self.items.push(r.clone());
    }

    pub fn remove(&mut self, id: u32) -> bool {
        let n = self.items.len();
        self.items.retain(|r| r.id != id);
        self.items.len() != n
    }

    pub fn add_list(&mut self, name: &str) -> bool {
        let name = clean_list_name(name);
        if name.is_empty() || self.lists.iter().any(|l| *l == name) {
            return false;
        }
        self.lists.push(name);
        true
    }

    /// Rename a user list (its reminders follow). False if `new` is empty or
    /// already taken, or `old` doesn't exist.
    pub fn rename_list(&mut self, old: &str, new: &str) -> bool {
        let new = clean_list_name(new);
        if new.is_empty() || old.is_empty() || self.lists.iter().any(|l| *l == new) {
            return false;
        }
        let Some(slot) = self.lists.iter_mut().find(|l| l.as_str() == old) else { return false };
        *slot = new.clone();
        for r in self.items.iter_mut().filter(|r| r.list == old) {
            r.list = new.clone();
        }
        true
    }

    /// Delete a user list and its reminders.
    pub fn delete_list(&mut self, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }
        let n = self.lists.len();
        self.lists.retain(|l| l != name);
        self.items.retain(|r| r.list != name);
        self.lists.len() != n
    }

    /// Reminders in display order: open ones first by due date (undated
    /// last), higher priority first on ties; then completed ones, most
    /// recently created first.
    pub fn sorted(&self) -> Vec<Reminder> {
        let mut v = self.items.clone();
        sort(&mut v);
        v
    }
}

pub fn sort(v: &mut [Reminder]) {
    v.sort_by(|a, b| {
        a.done.cmp(&b.done).then_with(|| {
            if a.done {
                b.id.cmp(&a.id)
            } else {
                let da = if a.due == 0 { i64::MAX } else { a.due };
                let db = if b.due == 0 { i64::MAX } else { b.due };
                da.cmp(&db).then(b.priority.cmp(&a.priority)).then(a.id.cmp(&b.id))
            }
        })
    });
}

/// FNV-1a of `bytes` (the store's change signature).
pub fn fnv(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Local day number (days since the epoch) of UTC `t` at `tz_min` offset.
pub fn local_day(t: i64, tz_min: i32) -> i64 {
    (t + tz_min as i64 * 60).div_euclid(86_400)
}
