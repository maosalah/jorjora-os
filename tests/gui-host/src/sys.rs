//! Host shim for `crate::sys` (the GUI's syscall layer).
//!
//! Signatures mirror `libmikro` / `apps/gui/src/sys.rs` exactly, so the real
//! GUI sources compile unchanged. Behaviour:
//!
//! * `mem_commit` zeroes the range — `Canvas::new` trusts the kernel to have
//!   zero-filled the pages and calls `Vec::set_len` on fresh capacity.
//! * Guest paths under `/etc/system/assets/` map to `apps/gui/assets/`; any
//!   other path fails like a missing file.
//! * The clipboard (current clip + history) lives in memory.
//! * `fb_present` captures the presented pixels (see [`last_present`]);
//!   `fb_map` / `shm_attach` report "unavailable" (no shared memory here).

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Mutex;

pub use mikro_abi::*;

// ── memory ───────────────────────────────────────────────────────────────────

/// Commit (here: zero-fill) `[ptr, ptr+len)`. The caller owns that capacity.
pub fn mem_commit(ptr: *const u8, len: usize) -> i64 {
    if !ptr.is_null() && len > 0 {
        // SAFETY: callers pass the spare capacity of a Vec they own.
        unsafe { core::ptr::write_bytes(ptr as *mut u8, 0, len) };
    }
    ((len + 4095) / 4096) as i64
}

// ── framebuffer ──────────────────────────────────────────────────────────────

/// Last `fb_present` call: (x, y, w, h, pixels).
static PRESENTED: Mutex<Option<(u32, u32, u32, u32, Vec<u32>)>> = Mutex::new(None);
static FLUSHES: Mutex<Vec<(u32, u32, u32, u32)>> = Mutex::new(Vec::new());

pub fn fb_present(pixels: &[u32], x: u32, y: u32, w: u32, h: u32) {
    let n = ((w as usize) * (h as usize)).min(pixels.len());
    *PRESENTED.lock().unwrap_or_else(|e| e.into_inner()) = Some((x, y, w, h, pixels[..n].to_vec()));
}

/// The most recent `fb_present` (x, y, w, h, pixels), if any.
pub fn last_present() -> Option<(u32, u32, u32, u32, Vec<u32>)> {
    PRESENTED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn fb_flush(x: u32, y: u32, w: u32, h: u32) {
    FLUSHES.lock().unwrap_or_else(|e| e.into_inner()).push((x, y, w, h));
}

/// Drain the recorded `fb_flush` rects.
pub fn take_flushes() -> Vec<(u32, u32, u32, u32)> {
    core::mem::take(&mut *FLUSHES.lock().unwrap_or_else(|e| e.into_inner()))
}

pub fn fb_map() -> Option<FbMap> {
    None
}

pub fn shm_attach(_id: u64) -> Option<ShmMap> {
    None
}

// ── files ────────────────────────────────────────────────────────────────────

const ASSET_PREFIX: &str = "/etc/system/assets/";

/// Map a NUL-terminated guest path to a host path (assets only).
pub fn host_path(path: &[u8]) -> Option<PathBuf> {
    let end = path.iter().position(|&b| b == 0).unwrap_or(path.len());
    let p = core::str::from_utf8(&path[..end]).ok()?;
    let assets = crate::repo_root().join("apps/gui/assets");
    if p == ASSET_PREFIX.trim_end_matches('/') {
        return Some(assets);
    }
    let rel = p.strip_prefix(ASSET_PREFIX)?;
    if rel.split('/').any(|c| c == "..") {
        return None;
    }
    Some(assets.join(rel))
}

static FILES: Mutex<Option<HashMap<i64, std::fs::File>>> = Mutex::new(None);
static NEXT_FD: Mutex<i64> = Mutex::new(3);

const ENOENT: i64 = -2;
const EBADF: i64 = -9;
const EIO: i64 = -5;

pub fn open(path: &[u8], flags: i32, _mode: u32) -> i64 {
    if flags & O_ACCMODE != O_RDONLY {
        return -30; // EROFS: the host shim is read-only
    }
    let Some(p) = host_path(path) else { return ENOENT };
    let Ok(f) = std::fs::File::open(&p) else { return ENOENT };
    let mut next = NEXT_FD.lock().unwrap_or_else(|e| e.into_inner());
    let fd = *next;
    *next += 1;
    FILES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(fd, f);
    fd
}

pub fn close(fd: i64) -> i64 {
    match FILES.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|m| m.remove(&fd)) {
        Some(_) => 0,
        None => EBADF,
    }
}

pub fn read(fd: i64, buf: &mut [u8]) -> i64 {
    let mut g = FILES.lock().unwrap_or_else(|e| e.into_inner());
    match g.as_mut().and_then(|m| m.get_mut(&fd)) {
        Some(f) => f.read(buf).map(|n| n as i64).unwrap_or(EIO),
        None => EBADF,
    }
}

pub fn seek(fd: i64, offset: i64, whence: i32) -> i64 {
    let mut g = FILES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(f) = g.as_mut().and_then(|m| m.get_mut(&fd)) else { return EBADF };
    let pos = match whence {
        0 if offset >= 0 => SeekFrom::Start(offset as u64),
        1 => SeekFrom::Current(offset),
        2 => SeekFrom::End(offset),
        _ => return -22,
    };
    f.seek(pos).map(|p| p as i64).unwrap_or(-22)
}

/// Entry `index` of a directory (sorted by name for determinism): 1 = filled,
/// 0 = end, negative = error.
pub fn readdir(path: &[u8], index: u64, out: &mut DirEntry) -> i64 {
    let Some(p) = host_path(path) else { return ENOENT };
    let Ok(rd) = std::fs::read_dir(&p) else { return ENOENT };
    let mut names: Vec<(String, std::fs::Metadata)> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.metadata().ok()?)))
        .collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));
    let Some((name, md)) = names.get(index as usize) else { return 0 };
    *out = DirEntry::zeroed();
    let n = name.len().min(out.name.len() - 1);
    out.name[..n].copy_from_slice(&name.as_bytes()[..n]);
    out.file_type = if md.is_dir() { 2 } else { 1 };
    out.size = md.len();
    1
}

/// Read an entire file (`read_file_all` in apps/gui/src/sys.rs).
pub fn read_file_all(path: &[u8]) -> Option<Vec<u8>> {
    let v = std::fs::read(host_path(path)?).ok()?;
    if v.is_empty() { None } else { Some(v) }
}

pub fn read_file(path: &[u8]) -> Option<Vec<u8>> {
    read_file_all(path)
}

// ── clipboard ────────────────────────────────────────────────────────────────

struct Clip {
    cur: Vec<u8>,
    /// Previous clips, most recent first.
    hist: Vec<Vec<u8>>,
    /// The current clip when it is an image: (PNG bytes, width, height).
    image: Option<(Vec<u8>, u32, u32)>,
    serial: u64,
}

static CLIP: Mutex<Clip> = Mutex::new(Clip { cur: Vec::new(), hist: Vec::new(), image: None, serial: 0 });
const CLIP_CAP: usize = 64 * 1024;
const HIST_CAP: usize = 16;

pub fn clip_set(bytes: &[u8]) -> i64 {
    let mut c = CLIP.lock().unwrap_or_else(|e| e.into_inner());
    let b = &bytes[..bytes.len().min(CLIP_CAP)];
    // Typed clipboard (kernel semantics): text replaces a current image.
    c.image = None;
    c.serial += 1;
    if !c.cur.is_empty() && c.cur != b {
        let old = core::mem::take(&mut c.cur);
        c.hist.retain(|h| *h != old);
        c.hist.insert(0, old);
        c.hist.truncate(HIST_CAP);
    }
    c.cur = b.to_vec();
    b.len() as i64
}

pub fn clip_get(out: &mut [u8]) -> i64 {
    let c = CLIP.lock().unwrap_or_else(|e| e.into_inner());
    let n = c.cur.len().min(out.len());
    out[..n].copy_from_slice(&c.cur[..n]);
    c.cur.len() as i64
}

pub fn clip_hist_count() -> i64 {
    CLIP.lock().unwrap_or_else(|e| e.into_inner()).hist.len() as i64
}

pub fn clip_hist_get(idx: usize, out: &mut [u8]) -> i64 {
    let c = CLIP.lock().unwrap_or_else(|e| e.into_inner());
    match c.hist.get(idx) {
        Some(h) => {
            let n = h.len().min(out.len());
            out[..n].copy_from_slice(&h[..n]);
            h.len() as i64
        }
        None => -1,
    }
}

/// Test hook: empty the clipboard and its history.
pub fn clip_reset() {
    let mut c = CLIP.lock().unwrap_or_else(|e| e.into_inner());
    c.cur.clear();
    c.hist.clear();
    c.image = None;
}

/// Image clip (kernel `clip_set_image` semantics: PNG only, the current text
/// moves to the history, an empty slice clears the clipboard).
pub fn clip_set_image(png: &[u8]) -> i64 {
    let mut c = CLIP.lock().unwrap_or_else(|e| e.into_inner());
    if png.is_empty() {
        c.cur.clear();
        c.image = None;
        c.serial += 1;
        return 0;
    }
    if png.len() > CLIP_IMAGE_MAX {
        return -7; // E2BIG
    }
    const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if png.len() < 33 || png[..8] != SIG || &png[12..16] != b"IHDR" {
        return -22; // EINVAL
    }
    let be = |o: usize| u32::from_be_bytes([png[o], png[o + 1], png[o + 2], png[o + 3]]);
    let (w, h) = (be(16), be(20));
    if w == 0 || h == 0 {
        return -22;
    }
    if !c.cur.is_empty() {
        let old = core::mem::take(&mut c.cur);
        c.hist.retain(|x| *x != old);
        c.hist.insert(0, old);
        c.hist.truncate(HIST_CAP);
    }
    c.image = Some((png.to_vec(), w, h));
    c.serial += 1;
    png.len() as i64
}

pub fn clip_get_image(out: &mut [u8]) -> i64 {
    let c = CLIP.lock().unwrap_or_else(|e| e.into_inner());
    match &c.image {
        Some((png, _, _)) => {
            if out.len() >= png.len() {
                out[..png.len()].copy_from_slice(png);
            }
            png.len() as i64
        }
        None => 0,
    }
}

pub fn clip_info(info: &mut ClipInfo) -> i64 {
    let c = CLIP.lock().unwrap_or_else(|e| e.into_inner());
    *info = ClipInfo::zeroed();
    info.serial = c.serial;
    if let Some((png, w, h)) = &c.image {
        info.format = CLIP_FMT_IMAGE;
        info.width = *w;
        info.height = *h;
        info.bytes = png.len() as u64;
    } else if !c.cur.is_empty() {
        info.format = CLIP_FMT_TEXT;
        info.bytes = c.cur.len() as u64;
    }
    info.format as i64
}

// ── settings side effects (used by desktop_config.rs; no-ops on the host) ───

/// Writes are refused: tests must never touch the real config.
pub fn write_file(_path: &[u8], _data: &[u8]) -> bool {
    false
}
pub fn debug(_buf: &[u8]) {}
pub fn set_volume(_percent: u8) {}
pub fn mouse_set_speed(_percent: i32) {}
pub fn mouse_set_buttons(_swap: bool, _ctrl_click_right: bool) {}
pub fn mouse_set_scroll(_percent: i32, _natural: bool) {}
pub fn kbd_set_typematic(_rate: u8, _delay: u8) {}
pub fn kbd_set_layout(_id: u8) -> bool {
    true
}
pub fn net_set_static(_cfg: &mikro_abi::NetConfig) -> bool {
    false
}

// ── time ─────────────────────────────────────────────────────────────────────

static UPTIME_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// Milliseconds since "boot": a fake clock tests advance with [`set_uptime_ms`]
/// (multi-click detection compares press times).
pub fn vdso_uptime_ms() -> i64 {
    UPTIME_MS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set the fake clock returned by [`vdso_uptime_ms`].
pub fn set_uptime_ms(ms: i64) {
    UPTIME_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}
