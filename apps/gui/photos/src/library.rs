//! The picture library on disk: scanning `~/Pictures` (recursively, bounded)
//! plus the read-only system pictures, albums (= subfolders of
//! `~/Pictures`), favorites (`~/Pictures/.favorites`), the per-user Trash
//! shared with Files (`~/.Trash`, original paths in `~/.Trash/.info/<name>`),
//! and the file operations behind import / add to album / trash / restore.
//!
//! Every mutation returns `Result<_, i64>` with the kernel's negative errno.

use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::sys;

use crate::model::{self, base_name, is_photo_name, join, parent_dir};

/// System wallpapers and sample pictures (read-only).
pub const SYSTEM_DIR: &str = "/etc/system/assets/pictures";
/// Most photos the library lists (the scan stops there).
pub const MAX_PHOTOS: usize = 4000;
/// Deepest folder level scanned below `~/Pictures`.
const MAX_DEPTH: u32 = 6;
/// Most entries read from one folder.
const MAX_DIR_ENTRIES: u64 = 4096;
/// Copy buffer (the kernel's largest single I/O).
const COPY_CHUNK: usize = 64 * 1024;

pub const EEXIST: i64 = -17;
pub const EACCES: i64 = -13;

#[derive(Clone)]
pub struct Photo {
    pub path: String,
    pub size: u64,
    /// Modification time (Unix seconds, UTC).
    pub mtime: i64,
    /// Read-only system picture (can't be moved or trashed).
    pub system: bool,
    /// Where a trashed photo came from (Trash view only).
    pub orig: Option<String>,
    /// Thumbnail cache key (path + size + mtime).
    pub key: u64,
}

impl Photo {
    fn new(path: String, size: u64, mtime: i64, system: bool) -> Photo {
        let key = model::thumb_key(&path, size, mtime);
        Photo { path, size, mtime, system, orig: None, key }
    }
    /// A photo outside the library (opened by path).
    pub fn from_path(path: &str) -> Option<Photo> {
        let st = stat(path)?;
        if st.is_dir() {
            return None;
        }
        Some(Photo::new(String::from(path), st.size, st.mtime as i64, false))
    }
    pub fn name(&self) -> &str {
        base_name(&self.path)
    }
}

pub struct Album {
    pub name: String,
    pub path: String,
    pub count: usize,
}

pub struct Library {
    pub home: String,
    pub pictures: String,
    /// All photos, newest first.
    pub photos: Vec<Photo>,
    pub albums: Vec<Album>,
    pub favorites: Vec<String>,
    /// The scan hit `MAX_PHOTOS`.
    pub truncated: bool,
}

pub fn cpath(p: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(p.len() + 1);
    v.extend_from_slice(p.as_bytes());
    v.push(0);
    v
}

pub fn stat(p: &str) -> Option<sys::Stat> {
    let mut st = sys::Stat::zeroed();
    if sys::stat(&cpath(p), &mut st) < 0 { None } else { Some(st) }
}

pub fn exists(p: &str) -> bool {
    stat(p).is_some()
}

pub fn is_dir(p: &str) -> bool {
    stat(p).map_or(false, |s| s.is_dir())
}

/// Entries of `dir` as (name, is_dir, size).
fn list(dir: &str) -> Vec<(String, bool, u64)> {
    let c = cpath(dir);
    let mut out = Vec::new();
    let mut idx = 0u64;
    while idx < MAX_DIR_ENTRIES {
        let mut de = sys::DirEntry::zeroed();
        if sys::readdir(&c, idx, &mut de) <= 0 {
            break;
        }
        idx += 1;
        let name = de.name_str();
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        out.push((String::from(name), de.is_dir(), de.size));
    }
    out
}

fn scan(dir: &str, depth: u32, system: bool, out: &mut Vec<Photo>, truncated: &mut bool) {
    for (name, d, size) in list(dir) {
        if out.len() >= MAX_PHOTOS {
            *truncated = true;
            return;
        }
        if name.starts_with('.') {
            continue;
        }
        let path = join(dir, &name);
        if d {
            if depth < MAX_DEPTH && !system {
                scan(&path, depth + 1, system, out, truncated);
            }
        } else if is_photo_name(&name) {
            let st = stat(&path);
            let mtime = st.map_or(0, |s| s.mtime as i64);
            let size = st.map_or(size, |s| s.size);
            out.push(Photo::new(path, size, mtime, system));
        }
    }
}

/// Newest first; ties by path so the order is stable.
pub fn sort_photos(v: &mut [Photo]) {
    v.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.path.cmp(&b.path)));
}

impl Library {
    pub fn load(home: &str) -> Library {
        let pictures = join(home, "Pictures");
        let _ = sys::mkdir(&cpath(&pictures), 0o755);
        let mut photos = Vec::new();
        let mut truncated = false;
        scan(&pictures, 0, false, &mut photos, &mut truncated);
        scan(SYSTEM_DIR, 0, true, &mut photos, &mut truncated);
        sort_photos(&mut photos);
        let mut albums: Vec<Album> = list(&pictures)
            .into_iter()
            .filter(|(n, d, _)| *d && !n.starts_with('.'))
            .map(|(n, _, _)| {
                let path = join(&pictures, &n);
                let count = photos.iter().filter(|p| model::is_within(&p.path, &path)).count();
                Album { name: n, path, count }
            })
            .collect();
        albums.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        let favorites = sys::read_file_all(&cpath(&favorites_path(&pictures)))
            .map(|b| model::parse_favorites(&String::from_utf8_lossy(&b)))
            .unwrap_or_default();
        Library { home: String::from(home), pictures, photos, albums, favorites, truncated }
    }

    pub fn is_favorite(&self, path: &str) -> bool {
        self.favorites.iter().any(|f| f == path)
    }

    /// Flip `path`'s favorite flag (persisted). Returns the new state.
    pub fn set_favorite(&mut self, path: &str, on: bool) {
        let had = self.is_favorite(path);
        if on && !had {
            self.favorites.push(String::from(path));
        } else if !on && had {
            self.favorites.retain(|f| f != path);
        } else {
            return;
        }
        self.save_favorites();
    }

    /// A favorite moved or was renamed.
    pub fn rename_favorite(&mut self, from: &str, to: &str) {
        let mut changed = false;
        for f in self.favorites.iter_mut() {
            if f == from {
                *f = String::from(to);
                changed = true;
            }
        }
        if changed {
            self.save_favorites();
        }
    }

    pub fn save_favorites(&self) {
        let text = model::serialize_favorites(&self.favorites);
        sys::write_file(&cpath(&favorites_path(&self.pictures)), text.as_bytes());
    }
}

fn favorites_path(pictures: &str) -> String {
    join(pictures, ".favorites")
}

// ── Trash (shared with Files) ────────────────────────────────────────────────

const INFO_DIR: &str = ".info";

fn trash_ensure(home: &str) -> Result<(String, String), i64> {
    let dir = join(home, ".Trash");
    let info = join(&dir, INFO_DIR);
    for d in [&dir, &info] {
        let r = sys::mkdir(&cpath(d), 0o700);
        if r < 0 && r != EEXIST {
            return Err(r);
        }
    }
    Ok((dir, info))
}

/// Pictures in the Trash (newest first), each with its original path.
pub fn trash_photos(home: &str) -> Vec<Photo> {
    let dir = join(home, ".Trash");
    let info = join(&dir, INFO_DIR);
    let mut out = Vec::new();
    for (name, d, size) in list(&dir) {
        if d || !is_photo_name(&name) || out.len() >= MAX_PHOTOS {
            continue;
        }
        let path = join(&dir, &name);
        let mtime = stat(&path).map_or(0, |s| s.mtime as i64);
        let mut p = Photo::new(path, size, mtime, false);
        p.orig = sys::read_file(&cpath(&join(&info, &name)))
            .and_then(|b| core::str::from_utf8(&b).ok().map(|s| String::from(s.trim())))
            .filter(|s| s.starts_with('/'));
        out.push(p);
    }
    sort_photos(&mut out);
    out
}

/// Move `path` to the Trash (recording where it came from).
pub fn move_to_trash(home: &str, path: &str) -> Result<(), i64> {
    let (dir, info) = trash_ensure(home)?;
    let name = unique_name(&dir, base_name(path));
    rename(path, &join(&dir, &name))?;
    let _ = sys::write_file(&cpath(&join(&info, &name)), path.as_bytes());
    Ok(())
}

/// Put a trashed photo back (into `fallback` when its folder is gone).
/// Returns the restored path.
pub fn restore(home: &str, trashed: &str, fallback: &str) -> Result<String, i64> {
    let info = join(&join(home, ".Trash"), INFO_DIR);
    let name = base_name(trashed);
    let rec = join(&info, name);
    let orig = sys::read_file(&cpath(&rec))
        .and_then(|b| core::str::from_utf8(&b).ok().map(|s| String::from(s.trim())))
        .filter(|s| s.starts_with('/'));
    let (mut dir, want) = match &orig {
        Some(o) => (String::from(parent_dir(o)), String::from(base_name(o))),
        None => (String::from(fallback), String::from(name)),
    };
    if !is_dir(&dir) {
        dir = String::from(fallback);
    }
    let dest = join(&dir, &unique_name(&dir, &want));
    rename(trashed, &dest)?;
    let _ = sys::unlink(&cpath(&rec));
    Ok(dest)
}

/// Permanently delete a trashed photo and its record.
pub fn delete_forever(home: &str, trashed: &str) -> Result<(), i64> {
    let r = sys::unlink(&cpath(trashed));
    if r < 0 {
        return Err(r);
    }
    let info = join(&join(home, ".Trash"), INFO_DIR);
    let _ = sys::unlink(&cpath(&join(&info, base_name(trashed))));
    Ok(())
}

// ── File operations ──────────────────────────────────────────────────────────

pub fn rename(old: &str, new: &str) -> Result<(), i64> {
    let r = sys::rename(&cpath(old), &cpath(new));
    if r < 0 { Err(r) } else { Ok(()) }
}

/// `name`, or `name 2.ext`, `name 3.ext`, … — whichever is free in `dir`.
pub fn unique_name(dir: &str, name: &str) -> String {
    if !exists(&join(dir, name)) {
        return String::from(name);
    }
    for n in 2..1000u32 {
        let c = model::numbered_name(name, n);
        if !exists(&join(dir, &c)) {
            return c;
        }
    }
    model::numbered_name(name, 1000)
}

/// Copy the file `src` to `dst` (which must not exist).
pub fn copy_file(src: &str, dst: &str) -> Result<(), i64> {
    let fin = sys::open(&cpath(src), sys::O_RDONLY, 0);
    if fin < 0 {
        return Err(fin);
    }
    let fout = sys::open(&cpath(dst), sys::O_WRONLY | sys::O_CREAT | sys::O_TRUNC, 0o644);
    if fout < 0 {
        sys::close(fin);
        return Err(fout);
    }
    let mut buf = alloc::vec![0u8; COPY_CHUNK];
    let mut res = Ok(());
    'outer: loop {
        let n = sys::read(fin, &mut buf);
        if n < 0 {
            res = Err(n);
            break;
        }
        if n == 0 {
            break;
        }
        let mut off = 0usize;
        while off < n as usize {
            let w = sys::write(fout, &buf[off..n as usize]);
            if w <= 0 {
                res = Err(if w < 0 { w } else { -5 });
                break 'outer;
            }
            off += w as usize;
        }
    }
    sys::close(fin);
    sys::close(fout);
    if res.is_err() {
        let _ = sys::unlink(&cpath(dst));
    }
    res
}

/// Copy `src` into the folder `dir` under a free name. Returns the new path.
pub fn copy_into(src: &str, dir: &str) -> Result<String, i64> {
    let dst = join(dir, &unique_name(dir, base_name(src)));
    copy_file(src, &dst)?;
    Ok(dst)
}

/// Move `src` into the folder `dir` under a free name. Returns the new path.
pub fn move_into(src: &str, dir: &str) -> Result<String, i64> {
    if parent_dir(src) == dir.trim_end_matches('/') {
        return Ok(String::from(src));
    }
    let dst = join(dir, &unique_name(dir, base_name(src)));
    rename(src, &dst)?;
    Ok(dst)
}

/// Create the album folder `name` inside `pictures`. Returns its path.
pub fn make_album(pictures: &str, name: &str) -> Result<String, i64> {
    let path = join(pictures, name);
    if exists(&path) {
        return Err(EEXIST);
    }
    let r = sys::mkdir(&cpath(&path), 0o755);
    if r < 0 { Err(r) } else { Ok(path) }
}

/// Write `data` to `path` (replacing it).
pub fn write_all(path: &str, data: &[u8]) -> Result<(), i64> {
    if sys::write_file(&cpath(path), data) { Ok(()) } else { Err(EACCES) }
}

/// Make `path` the desktop wallpaper: the shell persists it (Settings →
/// Wallpaper's setting) and reloads it at once.
pub fn set_wallpaper(path: &str) -> bool {
    if path.len() > 127 || path.contains('\n') {
        return false;
    }
    let server = sys::display_server_pid();
    if server == 0 {
        return false;
    }
    sys::display_send_to(server, mikro_gui::wsproto::set_wallpaper(path).as_slice());
    true
}

/// Open `path` in Paint.
pub fn open_in_paint(path: &str) -> i64 {
    let argv = alloc::format!("/Applications/paint\0{}\0", path);
    sys::spawn_ex(argv.as_bytes(), None)
}

/// Show `path`'s folder in Files.
pub fn reveal_in_files(path: &str) -> i64 {
    let argv = alloc::format!("/Applications/filemanager\0{}\0", parent_dir(path));
    sys::spawn_ex(argv.as_bytes(), None)
}

/// Read up to `max` bytes of a file (`None` if unreadable or larger).
/// The buffer is sized from `stat` up front, so a multi-MiB photo never
/// needs the 2× peak of a growing `Vec`.
pub fn read_limited(path: &str, max: u64) -> Option<Vec<u8>> {
    let st = stat(path)?;
    if st.size > max || st.size == 0 {
        return None;
    }
    let fd = sys::open(&cpath(path), sys::O_RDONLY, 0);
    if fd < 0 {
        return None;
    }
    let mut out = alloc::vec![0u8; st.size as usize];
    let mut off = 0usize;
    while off < out.len() {
        let end = (off + COPY_CHUNK).min(out.len());
        let n = sys::read(fd, &mut out[off..end]);
        if n <= 0 {
            break;
        }
        off += n as usize;
    }
    sys::close(fd);
    out.truncate(off);
    if out.is_empty() { None } else { Some(out) }
}
