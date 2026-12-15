//! MikroOS desktop agent — the file side of the desktop.
//!
//! The compositor draws the desktop (icons, widgets) and handles the pointer,
//! but it runs under its own service uid, which may not read or write a user's
//! files. This agent is installed as `/Applications/desktop`, so the compositor
//! launching it at login makes it run AS the logged-in user. It:
//!
//! * lists `~/Desktop` (plus the pinned Home and Trash items) and sends the
//!   listing — with each item's remembered grid cell — to the compositor
//!   whenever it changes;
//! * performs the desktop's file operations (new folder / file, rename, move
//!   into a folder, Trash, open with the right app);
//! * stores the icon layout (`~/Desktop/.layout`) and the widget and sticky-note
//!   settings (`~/.config/desktop-widgets`, `~/.config/desktop-note`);
//! * raises due-time alerts for reminders and calendar events (`alerts.rs`);
//! * feeds the desktop widgets from the notes / events / reminders stores and
//!   applies their edits, and renders the photo frame (`widgetfeed.rs`).
//!
//! It talks only to the display server (sender pid checked by the client
//! library) and exits when the session ends.
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

/// Heap size for this lightweight GUI binary (see rt.rs).
// Room to decode one photo-frame picture (see widgetfeed.rs limits).
pub const GUI_HEAP_SIZE: usize = 20 * 1024 * 1024;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::i18n::{tr, trf};
use mikro_gui::sys;
use mikro_gui::wsproto::{self as ws, Msg};
#[path = "../../src/rt.rs"]
mod rt;
mod alerts;
mod widgetfeed;

const GUEST_UID: u32 = 65534; // users::GUEST_UID
const EEXIST: i64 = -17;
/// Rescan interval for changes made by other apps (ms).
const SCAN_MS: i64 = 1500;
const MAX_ENTRIES: usize = 200;

fn cpath(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{}{}", dir, name) } else { format!("{}/{}", dir, name) }
}

fn stat(p: &str) -> Option<sys::Stat> {
    let mut st = sys::Stat::zeroed();
    if sys::stat(&cpath(p), &mut st) < 0 { None } else { Some(st) }
}

fn exists(p: &str) -> bool {
    stat(p).is_some()
}

fn is_dir(p: &str) -> bool {
    matches!(stat(p), Some(st) if st.file_type == 2)
}

fn list(dir: &str) -> Vec<(String, bool, u32)> {
    let c = cpath(dir);
    let mut out = Vec::new();
    let mut idx = 0u64;
    loop {
        let mut de = sys::DirEntry::zeroed();
        if sys::readdir(&c, idx, &mut de) <= 0 {
            break;
        }
        idx += 1;
        let n = de.name_str();
        if n.is_empty() || n == "." || n == ".." {
            continue;
        }
        out.push((String::from(n), de.file_type == 2, de.mode));
        if out.len() >= MAX_ENTRIES {
            break;
        }
    }
    out
}

/// `name` if free in `dir`, else "name 2", "name 3", … (before the extension).
fn unique(dir: &str, name: &str) -> String {
    if !exists(&join(dir, name)) {
        return String::from(name);
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 2..1000u32 {
        let cand = format!("{} {}{}", stem, n, ext);
        if !exists(&join(dir, &cand)) {
            return cand;
        }
    }
    format!("{} {}{}", stem, 1000, ext)
}

fn remove_tree(p: &str, depth: u32) -> i64 {
    if depth > 32 {
        return -22;
    }
    if is_dir(p) {
        for (n, _, _) in list(p) {
            let r = remove_tree(&join(p, &n), depth + 1);
            if r < 0 {
                return r;
            }
        }
        sys::rmdir(&cpath(p))
    } else {
        sys::unlink(&cpath(p))
    }
}

/// Copy `src` (file or folder tree) to `dst`, which must not exist.
fn copy_tree(src: &str, dst: &str, depth: u32) -> i64 {
    if depth > 32 {
        return -22;
    }
    if is_dir(src) {
        let r = sys::mkdir(&cpath(dst), 0o755);
        if r < 0 {
            return r;
        }
        for (n, _, _) in list(src) {
            let r = copy_tree(&join(src, &n), &join(dst, &n), depth + 1);
            if r < 0 {
                return r;
            }
        }
        0
    } else {
        match sys::read_file_all(&cpath(src)) {
            Some(bytes) => if sys::write_file(&cpath(dst), &bytes) { 0 } else { -13 },
            None => if exists(src) { if sys::write_file(&cpath(dst), b"") { 0 } else { -13 } } else { -2 },
        }
    }
}

/// A user-facing name must be one path component.
fn valid_name(n: &str) -> bool {
    !n.is_empty() && n != "." && n != ".." && !n.contains('/') && !n.starts_with('\u{1}') && n.len() <= 120
}

fn home_dir(uid: u32, name: &str) -> String {
    if uid == GUEST_UID {
        return String::from("/tmp/guest");
    }
    if uid == 0 && is_dir("/root") {
        return String::from("/root");
    }
    if !name.is_empty() {
        let h = join("/Users", name);
        if is_dir(&h) {
            return h;
        }
    }
    String::from("/root")
}

struct Agent {
    home: String,
    desk: String,
    trash: String,
    conf_dir: String,
    /// Remembered cells: (name, col, row).
    layout: Vec<(String, i16, i16)>,
    gen: u32,
    sig: u64,
    server: u64,
}

impl Agent {
    fn new(home: String) -> Agent {
        let desk = join(&home, "Desktop");
        let trash = join(&home, ".Trash");
        let conf_dir = join(&home, ".config");
        let _ = sys::mkdir(&cpath(&desk), 0o755);
        let mut a = Agent { home, desk, trash, conf_dir, layout: Vec::new(), gen: 0, sig: 0, server: 0 };
        a.load_layout();
        a
    }

    fn layout_path(&self) -> String {
        join(&self.desk, ".layout")
    }

    fn load_layout(&mut self) {
        self.layout.clear();
        let Some(b) = sys::read_file(&cpath(&self.layout_path())) else { return };
        let Ok(s) = core::str::from_utf8(&b) else { return };
        for line in s.lines() {
            let mut it = line.splitn(3, ' ');
            let (Some(c), Some(r), Some(n)) = (it.next(), it.next(), it.next()) else { continue };
            if let (Ok(c), Ok(r)) = (c.parse::<i16>(), r.parse::<i16>()) {
                self.layout.push((String::from(n), c, r));
            }
        }
    }

    fn save_layout(&self) {
        let mut s = String::new();
        for (n, c, r) in &self.layout {
            s.push_str(&format!("{} {} {}\n", c, r, n));
        }
        let _ = sys::write_file(&cpath(&self.layout_path()), s.as_bytes());
    }

    fn place(&mut self, name: &str, col: i16, row: i16) {
        self.layout.retain(|(n, _, _)| n != name);
        if col >= 0 && row >= 0 {
            self.layout.push((String::from(name), col, row));
        }
    }

    fn cell_of(&self, name: &str) -> (i16, i16) {
        self.layout.iter().find(|(n, _, _)| n == name).map_or((-1, -1), |(_, c, r)| (*c, *r))
    }

    fn send(&self, m: &Msg) {
        if self.server != 0 {
            let _ = sys::msgsend(self.server, m.as_slice());
        }
    }

    fn fail(&self, what: &str, status: i64) {
        let text = match status {
            -1 | -13 => trf("deskd.err_permission", what),
            -2 => trf("deskd.err_not_found", what),
            -17 => trf("deskd.err_exists", what),
            -28 => trf("deskd.err_disk_full", what),
            _ => tr("deskd.err_failed").replacen("{}", what, 1).replacen("{}", &format!("{}", -status), 1),
        };
        self.send(&ws::desk_result(status as i32, text.as_bytes()));
    }

    /// Current listing: pinned items first, then the folder sorted by name
    /// (folders before files).
    fn entries(&self) -> Vec<(u8, String)> {
        let mut items: Vec<(String, bool, u32)> = list(&self.desk).into_iter().filter(|(n, _, _)| !n.starts_with('.')).collect();
        items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
        let mut out = alloc::vec![(ws::DK_HOME, String::from(ws::DESK_HOME_NAME)), (ws::DK_TRASH, String::from(ws::DESK_TRASH_NAME))];
        out.extend(items.into_iter().map(|(n, d, _)| (if d { ws::DK_FOLDER } else { ws::DK_FILE }, n)));
        out
    }

    /// Send the listing if it changed since the last one (or `force`).
    fn publish(&mut self, force: bool) {
        let entries = self.entries();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for (k, n) in &entries {
            let (c, r) = self.cell_of(n);
            for b in n.bytes().chain([*k, c as u8, r as u8, 0xFF]) {
                h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
            }
        }
        if !force && h == self.sig {
            return;
        }
        self.sig = h;
        self.gen = self.gen.wrapping_add(1);
        for (k, n) in &entries {
            let (c, r) = self.cell_of(n);
            self.send(&ws::desk_entry(self.gen, *k, c, r, n.as_bytes()));
        }
        self.send(&ws::desk_end(self.gen, entries.len() as u16));
        // Drop remembered cells of items that are gone.
        let before = self.layout.len();
        self.layout.retain(|(n, _, _)| entries.iter().any(|(_, e)| e == n));
        if self.layout.len() != before {
            self.save_layout();
        }
    }

    fn conf_path(&self, key: u8) -> Option<String> {
        match key {
            ws::DCONF_WIDGETS => Some(join(&self.conf_dir, "desktop-widgets")),
            ws::DCONF_NOTE => Some(join(&self.conf_dir, "desktop-note")),
            _ => None,
        }
    }

    fn send_conf(&self) {
        for key in [ws::DCONF_WIDGETS, ws::DCONF_NOTE] {
            let Some(p) = self.conf_path(key) else { continue };
            // A missing file is sent as "\u{0}" so the compositor can tell
            // "never configured" (default widgets) from "all removed" (empty).
            let text = sys::read_file(&cpath(&p)).unwrap_or_else(|| alloc::vec![0u8]);
            self.send(&ws::desk_conf(key, &text));
        }
    }

    fn save_conf(&self, key: u8, text: &[u8]) {
        if let Some(p) = self.conf_path(key) {
            let _ = sys::mkdir(&cpath(&self.conf_dir), 0o755);
            let _ = sys::write_file(&cpath(&p), text);
        }
    }

    /// Absolute path of a listing name (pinned names map to their folders).
    fn path_of(&self, name: &str) -> String {
        if name == ws::DESK_HOME_NAME {
            self.home.clone()
        } else if name == ws::DESK_TRASH_NAME {
            self.trash.clone()
        } else {
            join(&self.desk, name)
        }
    }

    fn open(&self, name: &str) {
        let path = self.path_of(name);
        if name == ws::DESK_TRASH_NAME {
            let _ = sys::mkdir(&cpath(&self.trash), 0o700);
        }
        let launch = |app: &str, arg: &str| {
            let argv = format!("{}\0{}\0", app, arg);
            let r = sys::spawn_ex(argv.as_bytes(), None);
            if r < 0 {
                self.fail(&trf("deskd.opening", base(arg)), r);
            }
        };
        if is_dir(&path) {
            launch("/Applications/filemanager", &path);
            return;
        }
        let lower = name.to_lowercase();
        let ext = lower.rsplit_once('.').map_or("", |(_, e)| e);
        match ext {
            "png" | "jpg" | "jpeg" | "bmp" | "svg" | "ico" | "gif" | "pdf" => launch("/Applications/preview", &path),
            "txt" | "md" | "conf" | "log" | "sh" | "json" | "toml" | "rs" | "html" | "htm" | "css" | "js" | "cfg" | "ini"
            | "csv" | "xml" | "c" | "h" | "py" | "" => {
                if ext.is_empty() && is_elf(&path) {
                    let r = sys::spawn(path.as_bytes());
                    if r < 0 {
                        self.fail(&trf("deskd.launching", name), r);
                    }
                } else {
                    launch("/Applications/notepad", &path);
                }
            }
            _ => {
                if is_elf(&path) {
                    let r = sys::spawn(path.as_bytes());
                    if r < 0 {
                        self.fail(&trf("deskd.launching", name), r);
                    }
                } else {
                    launch("/Applications/notepad", &path);
                }
            }
        }
    }

    /// A drop onto the desktop: move (or copy) absolute `src` into desktop
    /// folder `folder` ("" = ~/Desktop; the pinned Home / Trash work too).
    fn import(&self, src: &str, folder: &str, copy: bool) {
        if !src.starts_with('/') || src == "/" {
            return;
        }
        let name = base(src);
        if folder == ws::DESK_TRASH_NAME {
            if copy {
                return;
            }
            let r = self.trash_abs(src);
            if r < 0 {
                self.fail(&trf("deskd.moving_to_trash", name), r);
            }
            return;
        }
        let dir = if folder.is_empty() { self.desk.clone() } else { self.path_of(folder) };
        if !is_dir(&dir) {
            return;
        }
        // Dropping a file onto the folder it already lives in: nothing to do.
        let parent = src.rsplit_once('/').map_or("/", |(p, _)| if p.is_empty() { "/" } else { p });
        if parent == dir && !copy {
            return;
        }
        if dir == src || dir.starts_with(&format!("{}/", src)) {
            self.send(&ws::desk_result(-22, tr("deskd.into_itself").as_bytes()));
            return;
        }
        let dst = join(&dir, &unique(&dir, name));
        let r = if copy { copy_tree(src, &dst, 0) } else { sys::rename(&cpath(src), &cpath(&dst)) };
        if r < 0 {
            self.fail(&trf(if copy { "deskd.copying" } else { "deskd.moving" }, name), r);
        }
    }

    /// Move absolute `src` into the Trash (recording where it came from).
    fn trash_abs(&self, src: &str) -> i64 {
        let info = join(&self.trash, ".info");
        for d in [&self.trash, &info] {
            let r = sys::mkdir(&cpath(d), 0o700);
            if r < 0 && r != EEXIST {
                return r;
            }
        }
        let dst_name = unique(&self.trash, base(src));
        let r = sys::rename(&cpath(src), &cpath(&join(&self.trash, &dst_name)));
        if r >= 0 {
            let _ = sys::write_file(&cpath(&join(&info, &dst_name)), src.as_bytes());
        }
        r
    }

    fn trash_put(&self, name: &str) -> i64 {
        let info = join(&self.trash, ".info");
        for d in [&self.trash, &info] {
            let r = sys::mkdir(&cpath(d), 0o700);
            if r < 0 && r != EEXIST {
                return r;
            }
        }
        let src = join(&self.desk, name);
        let dst_name = unique(&self.trash, name);
        let r = sys::rename(&cpath(&src), &cpath(&join(&self.trash, &dst_name)));
        if r >= 0 {
            // Same record format as Files' Trash, so its Restore works.
            let _ = sys::write_file(&cpath(&join(&info, &dst_name)), src.as_bytes());
        }
        r
    }

    /// Lay the items out column-major in `rows`-high columns, pinned items
    /// first, then folders, then files by kind (extension) or by date.
    fn arrange(&mut self, mode: i16, rows: i16) {
        let mut items = self.entries();
        let key = |k: u8, n: &str| -> (u8, String, i64) {
            let rank = match k {
                ws::DK_HOME => 0,
                ws::DK_TRASH => 1,
                ws::DK_FOLDER => 2,
                _ => 3,
            };
            let ext = if k == ws::DK_FILE { n.rsplit_once('.').map_or(String::new(), |(_, e)| e.to_lowercase()) } else { String::new() };
            let mtime = if mode == 2 && rank >= 2 { stat(&join(&self.desk, n)).map_or(0, |st| st.mtime as i64) } else { 0 };
            (rank, ext, -mtime)
        };
        items.sort_by_cached_key(|(k, n)| {
            let (rank, ext, newest) = key(*k, n);
            if mode == 2 { (rank, String::new(), newest, n.to_lowercase()) } else { (rank, ext, 0, n.to_lowercase()) }
        });
        for (i, (_, n)) in items.iter().enumerate() {
            let i = i as i16;
            self.layout.push((n.clone(), i / rows, i % rows));
        }
    }

    fn op(&mut self, op: u8, col: i16, row: i16, a: &str, b: &str) {
        match op {
            ws::DOP_OPEN => self.open(a),
            ws::DOP_MKDIR | ws::DOP_MKFILE => {
                // Default names are localized file names (the extension stays).
                let base_name = if valid_name(a) {
                    a
                } else if op == ws::DOP_MKDIR {
                    tr("deskd.new_folder_name")
                } else {
                    tr("deskd.new_document_name")
                };
                let name = unique(&self.desk, base_name);
                let p = join(&self.desk, &name);
                let r = if op == ws::DOP_MKDIR {
                    sys::mkdir(&cpath(&p), 0o755)
                } else if sys::write_file(&cpath(&p), b"") {
                    0
                } else {
                    -13
                };
                if r < 0 {
                    self.fail(tr(if op == ws::DOP_MKDIR { "deskd.new_folder" } else { "deskd.new_document" }), r);
                } else {
                    self.place(&name, col, row);
                    self.save_layout();
                }
            }
            ws::DOP_RENAME => {
                if a == b || !valid_name(a) {
                    return;
                }
                if !valid_name(b) {
                    self.send(&ws::desk_result(-22, tr("deskd.rename_invalid").as_bytes()));
                    return;
                }
                if exists(&join(&self.desk, b)) {
                    self.fail(&trf("deskd.rename_to", b), EEXIST);
                    return;
                }
                let r = sys::rename(&cpath(&join(&self.desk, a)), &cpath(&join(&self.desk, b)));
                if r < 0 {
                    self.fail(tr("deskd.rename"), r);
                } else {
                    let (c, rw) = self.cell_of(a);
                    self.place(a, -1, -1);
                    self.place(b, c, rw);
                    self.save_layout();
                }
            }
            ws::DOP_TRASH => {
                if !valid_name(a) {
                    return;
                }
                let r = self.trash_put(a);
                if r < 0 {
                    self.fail(&trf("deskd.moving_to_trash", a), r);
                }
            }
            ws::DOP_MOVE_INTO => {
                if !valid_name(a) || a == b {
                    return;
                }
                if b == ws::DESK_TRASH_NAME {
                    let r = self.trash_put(a);
                    if r < 0 {
                        self.fail(&trf("deskd.moving_to_trash", a), r);
                    }
                    return;
                }
                let dir = self.path_of(b);
                if !is_dir(&dir) {
                    return;
                }
                let dst = join(&dir, &unique(&dir, a));
                let r = sys::rename(&cpath(&join(&self.desk, a)), &cpath(&dst));
                if r < 0 {
                    self.fail(&trf("deskd.moving", a), r);
                }
            }
            ws::DOP_PLACE => {
                self.place(a, col, row);
                self.save_layout();
            }
            ws::DOP_EMPTY_TRASH => {
                for (n, _, _) in list(&self.trash) {
                    let r = remove_tree(&join(&self.trash, &n), 0);
                    if r < 0 {
                        self.fail(tr("deskd.emptying_trash"), r);
                        break;
                    }
                }
            }
            ws::DOP_REVEAL => {
                let argv = format!("/Applications/filemanager\0{}\0", self.desk);
                let _ = sys::spawn_ex(argv.as_bytes(), None);
            }
            ws::DOP_IMPORT => self.import(a, b, col == 1),
            ws::DOP_SORT => {
                self.layout.clear();
                // col = 1 by kind, 2 by date (newest first); row = grid rows.
                if col > 0 && row > 0 {
                    self.arrange(col, row);
                }
                self.save_layout();
            }
            _ => {}
        }
    }
}

fn base(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

fn is_elf(p: &str) -> bool {
    let fd = sys::open(&cpath(p), sys::O_RDONLY, 0);
    if fd < 0 {
        return false;
    }
    let mut m = [0u8; 4];
    let n = sys::read(fd, &mut m);
    sys::close(fd);
    n == 4 && m == [0x7F, b'E', b'L', b'F']
}

fn session() -> (bool, u32, String) {
    let si = sys::session_info();
    let end = si.username.iter().position(|&b| b == 0).unwrap_or(si.username.len());
    let name = String::from(core::str::from_utf8(&si.username[..end]).unwrap_or(""));
    (si.has_session != 0, si.uid, name)
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let (live, uid, name) = session();
    if !live {
        sys::debug(b"[desktop] no session; exiting");
        return 0;
    }
    let mut a = Agent::new(home_dir(uid, &name));
    let mut alerts = alerts::Alerts::new(&a.home);
    let mut feed = widgetfeed::Feed::new(&a.home);
    sys::debug(format!("[desktop] agent up for uid={} ({})", uid, a.desk).as_bytes());

    let mut buf = [0u8; 256];
    let mut last_scan: i64 = 0;
    loop {
        // (Re)connect: a restarted compositor gets the full state again.
        let server = sys::svc_lookup("display").max(0) as u64;
        if server != a.server {
            sys::invalidate_display();
            a.server = server;
            if server != 0 {
                a.send_conf();
                a.publish(true);
                feed.reconnected();
            }
        }
        let mut changed = false;
        let (n, _from) = sys::msgrecv_from_server_timeout(&mut buf, 25);
        if n > 0 {
            let m = &buf[..n];
            match ws::tag(m) {
                ws::DESK_OP => {
                    // Messages and default names follow the CURRENT UI
                    // language (Settings may have changed it since the last op).
                    mikro_gui::i18n::reload();
                    let (op, col, row, x, y) = ws::parse_desk_op(m);
                    if feed.op(a.server, op, col, row, core::str::from_utf8(x).unwrap_or(""), y) {
                        continue;
                    }
                    let (x, y) = (String::from(core::str::from_utf8(x).unwrap_or("")), String::from(core::str::from_utf8(y).unwrap_or("")));
                    if op == ws::DOP_RESCAN {
                        a.load_layout();
                        a.publish(true);
                    } else {
                        a.op(op, col, row, &x, &y);
                    }
                    changed = true;
                }
                ws::DESK_SETCONF => {
                    let (key, text) = ws::parse_desk_conf(m);
                    a.save_conf(key, text);
                }
                _ => {}
            }
        }
        let now = sys::vdso_uptime_ms();
        if changed || now - last_scan >= SCAN_MS {
            last_scan = now;
            // The session ended (log out) or changed hands: this agent's job is done.
            let (live, u, _) = session();
            if !live || u != uid {
                sys::debug(b"[desktop] session ended; exiting");
                return 0;
            }
            a.publish(false);
        }
        alerts.tick(now);
        feed.tick(a.server, now);
    }
}
