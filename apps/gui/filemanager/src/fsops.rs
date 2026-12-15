//! Filesystem helpers for Files: NUL-terminated path plumbing, directory
//! listing, recursive copy / delete, the per-user Trash (`<home>/.Trash` with an
//! `.info/` sidecar recording each item's original path), and errno → message.
//!
//! Everything here returns `Result<_, i64>` carrying the kernel's negative
//! errno so callers can surface "Rename failed: permission denied" style status
//! messages; nothing panics. Recursion is depth-capped and directory listings
//! are entry-capped so a pathological tree can't exhaust the 24 MiB heap.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use mikro_gui::i18n::{tr, trf};
use mikro_gui::sys;

// Kernel errno values (crates/kernel/src/kernel/syscall/abi.rs).
pub const EEXIST: i64 = -17;
pub const EINVAL: i64 = -22;

/// Max directory nesting followed by recursive copy / delete / size.
const MAX_DEPTH: u32 = 32;
/// Max entries read from one directory.
const MAX_DIR_ENTRIES: u64 = 4096;
/// Copy buffer size (the kernel's MAX_IO_SIZE).
pub const COPY_CHUNK: usize = 64 * 1024;

/// `p` as a NUL-terminated byte path for the kernel.
pub fn cpath(p: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(p.len() + 1);
    v.extend_from_slice(p.as_bytes());
    v.push(0);
    v
}

/// Human-readable (localized) text for a negative errno.
pub fn errstr(e: i64) -> String {
    let k = match e {
        -1 => "files.err.eperm",
        -2 => "files.err.enoent",
        -5 => "files.err.eio",
        -12 => "files.err.enomem",
        -13 => "files.err.eacces",
        -16 => "files.err.ebusy",
        -17 => "files.err.eexist",
        -20 => "files.err.enotdir",
        -21 => "files.err.eisdir",
        -22 => "files.err.einval",
        -24 => "files.err.emfile",
        -36 => "files.err.enametoolong",
        -38 => "files.err.enosys",
        -39 => "files.err.enotempty",
        -122 => "files.err.edquot",
        _ => return trf("files.err.code", &mikro_gui::i18n::fmt().int(e)),
    };
    String::from(tr(k))
}

/// Symbolic errno name (`EPERM`, …) for a negative errno.
pub fn errname(e: i64) -> String {
    String::from(match e {
        -1 => "EPERM",
        -2 => "ENOENT",
        -5 => "EIO",
        -12 => "ENOMEM",
        -13 => "EACCES",
        -16 => "EBUSY",
        -17 => "EEXIST",
        -20 => "ENOTDIR",
        -21 => "EISDIR",
        -22 => "EINVAL",
        -24 => "EMFILE",
        -36 => "ENAMETOOLONG",
        -38 => "ENOSYS",
        -39 => "ENOTEMPTY",
        -122 => "EDQUOT",
        _ => return format!("{}", e),
    })
}

// ── Paths ────────────────────────────────────────────────────────────────────
pub fn join_path(dir: &str, name: &str) -> String {
    let mut p = String::from(dir);
    if !p.ends_with('/') { p.push('/'); }
    p.push_str(name);
    p
}

pub fn parent_path(p: &str) -> String {
    if p == "/" { return String::from("/"); }
    let t = p.trim_end_matches('/');
    match t.rfind('/') {
        Some(0) => String::from("/"),
        Some(i) => String::from(&t[..i]),
        None => String::from("/"),
    }
}

pub fn base_name(p: &str) -> &str {
    if p == "/" { return "/"; }
    let t = p.trim_end_matches('/');
    match t.rfind('/') { Some(i) => &t[i + 1..], None => t }
}

/// True when `p` is `root` itself or lies inside it.
pub fn is_within(p: &str, root: &str) -> bool {
    if p == root { return true; }
    let r = root.trim_end_matches('/');
    p.len() > r.len() && p.starts_with(r) && p.as_bytes()[r.len()] == b'/'
}

pub fn ext_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => &name[i + 1..],
        _ => "",
    }
}

/// Validate a user-typed file name. Returns an error message when unusable.
pub fn check_name(n: &str) -> Result<(), &'static str> {
    if n.trim().is_empty() { return Err(tr("files.name.empty")); }
    if n == "." || n == ".." { return Err(tr("files.name.reserved")); }
    if n.contains('/') { return Err(tr("files.name.slash")); }
    if n.len() > 120 { return Err(tr("files.name.long")); }
    Ok(())
}

/// Resolve a typed location against `cwd`: absolute paths, `~` / `~/…` (the
/// user's home), relative paths, `.` and `..` segments. Always absolute and
/// normalized (no trailing slash except the root).
pub fn resolve_path(cwd: &str, home: &str, input: &str) -> String {
    let t = input.trim();
    let full = if t.is_empty() {
        String::from(cwd)
    } else if t == "~" {
        String::from(home)
    } else if let Some(rest) = t.strip_prefix("~/") {
        join_path(home, rest)
    } else if t.starts_with('/') {
        String::from(t)
    } else {
        join_path(cwd, t)
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in full.split('/') {
        match seg {
            "" | "." => {}
            ".." => { parts.pop(); }
            s => parts.push(s),
        }
    }
    if parts.is_empty() { return String::from("/"); }
    let mut out = String::new();
    for s in parts { out.push('/'); out.push_str(s); }
    out
}

// ── Stat / existence ─────────────────────────────────────────────────────────
pub fn stat_path(p: &str) -> Result<sys::Stat, i64> {
    let mut st = sys::Stat::zeroed();
    let r = sys::stat(&cpath(p), &mut st);
    if r < 0 { Err(r) } else { Ok(st) }
}

pub fn exists(p: &str) -> bool { stat_path(p).is_ok() }

pub fn is_dir(p: &str) -> bool {
    matches!(stat_path(p), Ok(st) if st.file_type == 2)
}

/// True if the file starts with the ELF magic.
pub fn is_elf(p: &str) -> bool {
    let fd = sys::open(&cpath(p), sys::O_RDONLY, 0);
    if fd < 0 { return false; }
    let mut m = [0u8; 4];
    let n = sys::read(fd, &mut m);
    sys::close(fd);
    n == 4 && m == [0x7F, b'E', b'L', b'F']
}

// ── Directory listing ────────────────────────────────────────────────────────
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mode: u32,
    pub mtime: u32,
}

/// Read a directory into a Vec<Entry> sorted dirs-first then by name.
/// Errors only when the directory itself can't be read.
pub fn load_dir(dir: &str) -> Result<Vec<Entry>, i64> {
    let c = cpath(dir);
    let mut out: Vec<Entry> = Vec::new();
    let mut idx = 0u64;
    loop {
        let mut de = sys::DirEntry::zeroed();
        let r = sys::readdir(&c, idx, &mut de);
        if r < 0 && idx == 0 { return Err(r); }
        if r <= 0 { break; }
        idx += 1;
        let name = String::from(de.name_str());
        if name.is_empty() || name == "." || name == ".." { continue; }
        // stat for mtime (size/type/mode already in the dirent).
        let mtime = stat_path(&join_path(dir, &name)).map(|s| s.mtime).unwrap_or(0);
        out.push(Entry { name, is_dir: de.is_dir(), size: de.size, mode: de.mode, mtime });
        if idx > MAX_DIR_ENTRIES { break; }
    }
    out.sort_by(|a, b| match (a.is_dir, b.is_dir) {
        (true, false) => core::cmp::Ordering::Less,
        (false, true) => core::cmp::Ordering::Greater,
        _ => cmp_ci(&a.name, &b.name),
    });
    Ok(out)
}

/// Case-insensitive (ASCII) name order, allocation-free.
fn cmp_ci(a: &str, b: &str) -> core::cmp::Ordering {
    let ai = a.bytes().map(|c| c.to_ascii_lowercase());
    let bi = b.bytes().map(|c| c.to_ascii_lowercase());
    ai.cmp(bi).then_with(|| a.cmp(b))
}

/// Case-insensitive (ASCII) substring test for the search filter.
pub fn contains_ci(hay: &str, needle: &str) -> bool {
    let (h, n) = (hay.as_bytes(), needle.as_bytes());
    if n.is_empty() { return true; }
    if n.len() > h.len() { return false; }
    (0..=h.len() - n.len()).any(|i| h[i..i + n.len()].iter().zip(n).all(|(x, y)| x.eq_ignore_ascii_case(y)))
}

/// Just the child names of `dir` (no stat) — collected up front so recursive
/// copy/delete never iterate a directory while mutating it.
pub fn list_names(dir: &str) -> Result<Vec<String>, i64> {
    let c = cpath(dir);
    let mut out = Vec::new();
    let mut idx = 0u64;
    loop {
        let mut de = sys::DirEntry::zeroed();
        let r = sys::readdir(&c, idx, &mut de);
        if r < 0 && idx == 0 { return Err(r); }
        if r <= 0 { break; }
        idx += 1;
        let n = de.name_str();
        if n.is_empty() || n == "." || n == ".." { continue; }
        out.push(String::from(n));
        if idx > MAX_DIR_ENTRIES { break; }
    }
    Ok(out)
}

/// A name for `name` inside `dir` that doesn't collide: `name`, then
/// `stem (copy).ext`, `stem (copy 2).ext`, … — the word in the UI language,
/// the number always in ASCII digits.
pub fn unique_name(dir: &str, name: &str) -> String {
    if !exists(&join_path(dir, name)) { return String::from(name); }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let cand = |n: u32| -> String {
        let base = if n == 1 { trf("files.copy_name", stem) } else { tr("files.copy_name_n").replacen("{}", stem, 1).replacen("{}", &format!("{}", n), 1) };
        // A translation must never smuggle in a path separator.
        base.replace('/', "-") + ext
    };
    for n in 1..1000u32 {
        let c = cand(n);
        if !exists(&join_path(dir, &c)) { return c; }
    }
    cand(1000)
}

// ── Mutations ────────────────────────────────────────────────────────────────
pub fn make_dir(p: &str) -> Result<(), i64> {
    let r = sys::mkdir(&cpath(p), 0o755);
    if r < 0 { Err(r) } else { Ok(()) }
}

/// Create an empty file at `p` (which must not exist yet).
pub fn create_file(p: &str) -> Result<(), i64> {
    if exists(p) { return Err(EEXIST); }
    let fd = sys::open(&cpath(p), sys::O_WRONLY | sys::O_CREAT, 0o644);
    if fd < 0 { return Err(fd); }
    sys::close(fd);
    Ok(())
}

pub fn chmod(p: &str, mode: u32) -> Result<(), i64> {
    let r = sys::chmod(&cpath(p), mode);
    if r < 0 { Err(r) } else { Ok(()) }
}

pub fn chown(p: &str, uid: u32, gid: u32) -> Result<(), i64> {
    let r = sys::chown(&cpath(p), uid, gid);
    if r < 0 { Err(r) } else { Ok(()) }
}

pub fn rename(old: &str, new: &str) -> Result<(), i64> {
    let r = sys::rename(&cpath(old), &cpath(new));
    if r < 0 { Err(r) } else { Ok(()) }
}

/// Recursively copy `src` to `dst` (which must not exist). `buf` is the shared
/// 64 KiB transfer buffer, allocated once per paste.
pub fn copy_tree(src: &str, dst: &str, buf: &mut [u8]) -> Result<(), i64> {
    copy_tree_at(src, dst, buf, 0)
}

fn copy_tree_at(src: &str, dst: &str, buf: &mut [u8], depth: u32) -> Result<(), i64> {
    if depth > MAX_DEPTH { return Err(EINVAL); }
    let st = stat_path(src)?;
    if st.file_type == 2 {
        let mode = if st.mode & 0o777 != 0 { st.mode & 0o777 } else { 0o755 };
        let r = sys::mkdir(&cpath(dst), mode);
        if r < 0 && r != EEXIST { return Err(r); }
        for n in list_names(src)? {
            copy_tree_at(&join_path(src, &n), &join_path(dst, &n), buf, depth + 1)?;
        }
        Ok(())
    } else {
        copy_file(src, dst, st.mode & 0o777, buf)
    }
}

fn copy_file(src: &str, dst: &str, mode: u32, buf: &mut [u8]) -> Result<(), i64> {
    let fin = sys::open(&cpath(src), sys::O_RDONLY, 0);
    if fin < 0 { return Err(fin); }
    let mode = if mode != 0 { mode } else { 0o644 };
    let fout = sys::open(&cpath(dst), sys::O_WRONLY | sys::O_CREAT | sys::O_TRUNC, mode);
    if fout < 0 { sys::close(fin); return Err(fout); }
    let mut res = Ok(());
    'outer: loop {
        let n = sys::read(fin, buf);
        if n < 0 { res = Err(n); break; }
        if n == 0 { break; }
        let mut off = 0usize;
        while off < n as usize {
            let w = sys::write(fout, &buf[off..n as usize]);
            if w <= 0 { res = Err(if w < 0 { w } else { -5 }); break 'outer; }
            off += w as usize;
        }
    }
    sys::close(fin);
    sys::close(fout);
    res
}

/// Recursively delete `p` (file or folder tree).
pub fn remove_tree(p: &str) -> Result<(), i64> { remove_at(p, 0) }

fn remove_at(p: &str, depth: u32) -> Result<(), i64> {
    if depth > MAX_DEPTH { return Err(EINVAL); }
    let st = stat_path(p)?;
    if st.file_type == 2 {
        for n in list_names(p)? {
            remove_at(&join_path(p, &n), depth + 1)?;
        }
        let r = sys::rmdir(&cpath(p));
        if r < 0 { return Err(r); }
    } else {
        let r = sys::unlink(&cpath(p));
        if r < 0 { return Err(r); }
    }
    Ok(())
}

/// Total size / file count / folder count under `p`, visiting at most `budget`
/// nodes (returns `truncated = true` when the budget ran out).
pub struct TreeSize { pub bytes: u64, pub files: u32, pub dirs: u32, pub truncated: bool }

pub fn tree_size(p: &str) -> TreeSize {
    let mut t = TreeSize { bytes: 0, files: 0, dirs: 0, truncated: false };
    let mut budget = 3000u32;
    size_at(p, 0, &mut budget, &mut t);
    t
}

fn size_at(dir: &str, depth: u32, budget: &mut u32, t: &mut TreeSize) {
    if depth > 16 { t.truncated = true; return; }
    let c = cpath(dir);
    let mut idx = 0u64;
    let mut subdirs: Vec<String> = Vec::new();
    loop {
        if *budget == 0 { t.truncated = true; break; }
        let mut de = sys::DirEntry::zeroed();
        if sys::readdir(&c, idx, &mut de) <= 0 { break; }
        idx += 1;
        *budget -= 1;
        let n = de.name_str();
        if n.is_empty() || n == "." || n == ".." { continue; }
        if de.is_dir() { t.dirs += 1; subdirs.push(join_path(dir, n)); } else { t.files += 1; t.bytes += de.size; }
    }
    for s in subdirs { size_at(&s, depth + 1, budget, t); }
}

// ── User home ────────────────────────────────────────────────────────────────
/// The logged-in user's home folder, mirroring the kernel's account model
/// (crates/kernel/src/kernel/users.rs): root → `/root`, everyone else →
/// `/Users/<name>`. Falls back to `/root`, then `/`.
pub fn home_dir(uid: u32, username: &str) -> String {
    if uid == 0 && is_dir("/root") { return String::from("/root"); }
    if !username.is_empty() {
        let h = join_path("/Users", username);
        if is_dir(&h) { return h; }
    }
    if is_dir("/root") { return String::from("/root"); }
    String::from("/")
}

// ── Trash ────────────────────────────────────────────────────────────────────
/// The per-user Trash: items live in `<home>/.Trash/<name>`; the original
/// absolute path of each is recorded in `<home>/.Trash/.info/<name>` so Restore
/// can put it back.
pub struct Trash {
    pub dir: String,
    pub info: String,
}

pub const INFO_DIR: &str = ".info";

impl Trash {
    pub fn new(home: &str) -> Trash {
        let dir = join_path(home, ".Trash");
        let info = join_path(&dir, INFO_DIR);
        Trash { dir, info }
    }

    /// Create the Trash folders on demand.
    pub fn ensure(&self) -> Result<(), i64> {
        for d in [&self.dir, &self.info] {
            let r = sys::mkdir(&cpath(d), 0o700);
            if r < 0 && r != EEXIST { return Err(r); }
        }
        Ok(())
    }

    /// Move `src` into the Trash. Returns its name inside the Trash.
    pub fn put(&self, src: &str) -> Result<String, i64> {
        self.ensure()?;
        let name = unique_name(&self.dir, base_name(src));
        rename(src, &join_path(&self.dir, &name))?;
        // Best effort: without the record Restore falls back to the home folder.
        let _ = sys::write_file(&cpath(&join_path(&self.info, &name)), src.as_bytes());
        Ok(name)
    }

    /// Original location recorded for trashed item `name`.
    pub fn original(&self, name: &str) -> Option<String> {
        let b = sys::read_file(&cpath(&join_path(&self.info, name)))?;
        let s = core::str::from_utf8(&b).ok()?.trim();
        if s.starts_with('/') { Some(String::from(s)) } else { None }
    }

    /// Put trashed item `name` back where it came from (or into `home` when the
    /// original folder is gone). Returns the restored path.
    pub fn restore(&self, name: &str, home: &str) -> Result<String, i64> {
        let orig = self.original(name).unwrap_or_else(|| join_path(home, name));
        let mut parent = parent_path(&orig);
        if !is_dir(&parent) { parent = String::from(home); }
        let dest = join_path(&parent, &unique_name(&parent, base_name(&orig)));
        rename(&join_path(&self.dir, name), &dest)?;
        let _ = sys::unlink(&cpath(&join_path(&self.info, name)));
        Ok(dest)
    }

    /// Permanently delete trashed item `name` and its record.
    pub fn delete(&self, name: &str) -> Result<(), i64> {
        remove_tree(&join_path(&self.dir, name))?;
        let _ = sys::unlink(&cpath(&join_path(&self.info, name)));
        Ok(())
    }

    /// Permanently delete everything in the Trash. Returns the count removed.
    pub fn empty(&self) -> Result<u32, i64> {
        let mut n = 0;
        for name in list_names(&self.dir)? {
            if name == INFO_DIR { continue; }
            remove_tree(&join_path(&self.dir, &name))?;
            n += 1;
        }
        if let Ok(infos) = list_names(&self.info) {
            for i in infos { let _ = sys::unlink(&cpath(&join_path(&self.info, &i))); }
        }
        Ok(n)
    }
}
