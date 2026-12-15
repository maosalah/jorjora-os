//! Reminders store (`~/.reminders`). Owned by the Reminders app; the desktop
//! agent uses `due_unnotified` / `mark_notified` to raise alerts and the
//! desktop widget lists / toggles reminders.
//!
//! The format and the pure model live in `reminders_codec.rs` (host-tested).
//! Every mutation is a fresh read-modify-write of the file, so the app, the
//! widget and the agent can all write without clobbering each other's
//! changes (last writer wins per reminder, not per file). Writes go to
//! `~/.reminders.tmp` first and are swapped in by rename (the old file is
//! kept as `.reminders.bak` until the swap completes), so a crash never
//! leaves a half-written store; loading falls back to the temp / backup copy
//! if the main file is missing.

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::sys;

#[path = "reminders_codec.rs"]
mod codec;

pub use codec::{local_day, Reminder, Store};

/// `~/.reminders`.
pub fn path() -> String {
    alloc::format!("{}/.reminders", super::home())
}

fn cpath(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

fn now() -> i64 {
    sys::gettime()
}

/// Whole file (≤ 1 MiB) through a stack buffer; `None` if it can't be opened.
fn read_all(p: &str) -> Option<Vec<u8>> {
    let fd = sys::open(&cpath(p), sys::O_RDONLY, 0);
    if fd < 0 {
        return None;
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = sys::read(fd, &mut buf);
        if n <= 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
        if out.len() >= 1 << 20 {
            break;
        }
    }
    sys::close(fd);
    Some(out)
}

fn write_all(p: &str, data: &[u8]) -> bool {
    let fd = sys::open(&cpath(p), sys::O_WRONLY | sys::O_CREAT | sys::O_TRUNC, 0o600);
    if fd < 0 {
        return false;
    }
    let mut off = 0usize;
    while off < data.len() {
        let n = sys::write(fd, &data[off..]);
        if n <= 0 {
            break;
        }
        off += n as usize;
    }
    sys::close(fd);
    off == data.len()
}

fn exists(p: &str) -> bool {
    let mut st = sys::Stat::zeroed();
    sys::stat(&cpath(p), &mut st) >= 0
}

/// The store as on disk (empty if there is none yet).
pub fn load() -> Store {
    let p = path();
    for cand in [p.clone(), p.clone() + ".tmp", p + ".bak"] {
        if let Some(b) = read_all(&cand) {
            return Store::parse(&String::from_utf8_lossy(&b));
        }
    }
    Store::default()
}

/// Write the store safely (temp file + rename swap).
pub fn store(s: &Store) -> bool {
    let text = s.serialize();
    let p = path();
    let (tmp, bak) = (p.clone() + ".tmp", p.clone() + ".bak");
    if !write_all(&tmp, text.as_bytes()) {
        let _ = sys::unlink(&cpath(&tmp));
        return false;
    }
    let _ = sys::unlink(&cpath(&bak));
    if exists(&p) && sys::rename(&cpath(&p), &cpath(&bak)) < 0 {
        // No rename on this file system: overwrite in place.
        let _ = sys::unlink(&cpath(&tmp));
        return write_all(&p, text.as_bytes());
    }
    if sys::rename(&cpath(&tmp), &cpath(&p)) < 0 {
        let _ = sys::rename(&cpath(&bak), &cpath(&p));
        let _ = sys::unlink(&cpath(&tmp));
        return false;
    }
    let _ = sys::unlink(&cpath(&bak));
    true
}

/// Read-modify-write helper.
fn update<R>(f: impl FnOnce(&mut Store) -> Option<R>) -> Option<R> {
    let mut s = load();
    let r = f(&mut s)?;
    if store(&s) { Some(r) } else { None }
}

/// All reminders (open ones first, by due date).
pub fn list() -> Vec<Reminder> {
    load().sorted()
}

/// One reminder by id.
pub fn get(id: u32) -> Option<Reminder> {
    load().items.into_iter().find(|r| r.id == id)
}

/// Create (`id == 0`) or update; sets `id`. A due time changed to the
/// future re-arms its alert; one set in the past doesn't alert.
pub fn save(r: &mut Reminder) -> bool {
    let t = now();
    let mut out = r.clone();
    let ok = update(|s| {
        s.upsert(&mut out, t);
        Some(())
    })
    .is_some();
    if ok {
        *r = out;
    }
    ok
}

pub fn delete(id: u32) -> bool {
    update(|s| if s.remove(id) { Some(()) } else { None }).is_some()
}

/// Complete / reopen one reminder (for the widget and the app's checkbox).
pub fn set_done(id: u32, done: bool) -> bool {
    update(|s| {
        let r = s.items.iter_mut().find(|r| r.id == id)?;
        r.done = done;
        Some(())
    })
    .is_some()
}

/// Open reminders whose due time has passed and whose alert wasn't shown.
pub fn due_unnotified(now: i64) -> Vec<Reminder> {
    let mut v: Vec<Reminder> = load().items.into_iter().filter(|r| !r.done && !r.notified && r.due != 0 && r.due <= now).collect();
    codec::sort(&mut v);
    v
}

pub fn mark_notified(id: u32) -> bool {
    mark_notified_many(&[id]) > 0
}

/// Mark several reminders notified in one write; returns how many changed.
pub fn mark_notified_many(ids: &[u32]) -> usize {
    update(|s| {
        let mut n = 0;
        for r in s.items.iter_mut().filter(|r| ids.contains(&r.id) && !r.notified) {
            r.notified = true;
            n += 1;
        }
        if n > 0 { Some(n) } else { None }
    })
    .unwrap_or(0)
}

/// User lists in sidebar order (the default list "" is not included).
pub fn lists() -> Vec<String> {
    load().lists
}

/// Add an (empty) user list. False if the name is empty or taken.
pub fn add_list(name: &str) -> bool {
    update(|s| if s.add_list(name) { Some(()) } else { None }).is_some()
}

/// Rename a user list; its reminders follow.
pub fn rename_list(old: &str, new: &str) -> bool {
    update(|s| if s.rename_list(old, new) { Some(()) } else { None }).is_some()
}

/// Delete a user list together with its reminders.
pub fn delete_list(name: &str) -> bool {
    update(|s| if s.delete_list(name) { Some(()) } else { None }).is_some()
}

/// Delete completed reminders (of list `only`, or all when `None`).
pub fn clear_completed(only: Option<&str>) -> usize {
    update(|s| {
        let n = s.items.len();
        s.items.retain(|r| !(r.done && only.map_or(true, |l| r.list == l)));
        let k = n - s.items.len();
        if k > 0 { Some(k) } else { None }
    })
    .unwrap_or(0)
}

// Change detection cache (process-wide): the last stat signature and the
// content hash it corresponded to.
static STAT_SIG: AtomicU64 = AtomicU64::new(u64::MAX);
static CONTENT: AtomicU64 = AtomicU64::new(0);

/// True when the store changed since `*gen` (updates it). Cheap: one `stat`
/// per call; the file is only read (and hashed) when its size / mtime moved
/// or it was modified within the last few seconds (mtime has 1 s grain).
pub fn changed_since(gen: &mut u64) -> bool {
    let p = path();
    let mut st = sys::Stat::zeroed();
    let ok = sys::stat(&cpath(&p), &mut st) >= 0;
    let sig = if ok { ((st.mtime as u64) << 32) ^ st.size } else { u64::MAX - 1 };
    let recent = !ok || st.mtime == 0 || now() - (st.mtime as i64) <= 3;
    if sig != STAT_SIG.load(Ordering::Relaxed) || recent {
        let h = if ok { read_all(&p).map_or(1, |b| codec::fnv(&b)) } else { 1 };
        STAT_SIG.store(sig, Ordering::Relaxed);
        CONTENT.store(h, Ordering::Relaxed);
    }
    let h = CONTENT.load(Ordering::Relaxed);
    if h != *gen {
        *gen = h;
        true
    } else {
        false
    }
}
