//! `ls` — list directory contents. Ring-3 MikroOS coreutil.
//!
//! Flags:
//!   `-a`  include hidden entries (names starting with `.` / the hidden flag)
//!   `-l`  long format: type+permissions, owner, group, size, mtime, name
//!   `-h`  human-readable sizes in long format (default; `-l` already humanizes)
//!
//! The long format is two-pass: entries are collected so columns can be aligned,
//! then printed. Names are colored by type (dirs blue, exec green, …).
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

#[path = "../sys.rs"]
mod sys;
#[path = "../rt.rs"]
mod rt;
#[path = "../util.rs"]
mod util;

/// A collected entry plus its mtime (fetched via `stat`, since `readdir` omits it).
struct Row {
    ent: sys::DirEntry,
    mtime: u32,
}

fn mode_string(file_type: u32, mode: u32) -> String {
    let mut s = String::new();
    s.push(if file_type == sys::FT_DIRECTORY || file_type == sys::FT_MOUNTPOINT {
        'd'
    } else if file_type == sys::FT_SYMLINK {
        'l'
    } else if file_type == sys::FT_BLOCKDEV {
        'b'
    } else if file_type == sys::FT_CHARDEV {
        'c'
    } else {
        '-'
    });
    let bits = [
        (0o400, 'r'), (0o200, 'w'), (0o100, 'x'),
        (0o040, 'r'), (0o020, 'w'), (0o010, 'x'),
        (0o004, 'r'), (0o002, 'w'), (0o001, 'x'),
    ];
    for (bit, ch) in bits {
        s.push(if mode & bit != 0 { ch } else { '-' });
    }
    s
}

/// The SGR color escape for an entry, by file type (and exec bit), mirroring the
/// common `ls` color convention. Returns `""` for plain files (no coloring).
fn color_for(file_type: u32, mode: u32) -> &'static str {
    if file_type == sys::FT_DIRECTORY || file_type == sys::FT_MOUNTPOINT {
        "\x1b[1;34m" // bold blue — directories
    } else if file_type == sys::FT_SYMLINK {
        "\x1b[1;36m" // bold cyan — symlinks
    } else if file_type == sys::FT_CHARDEV || file_type == sys::FT_BLOCKDEV {
        "\x1b[1;33m" // bold yellow — device nodes
    } else if mode & 0o111 != 0 {
        "\x1b[1;32m" // bold green — executables
    } else {
        ""
    }
}

/// The trailing type indicator (`/` dir, `*` exec, `@` symlink) like `ls -F`.
fn suffix_for(file_type: u32, mode: u32) -> &'static str {
    if file_type == sys::FT_DIRECTORY || file_type == sys::FT_MOUNTPOINT {
        "/"
    } else if file_type == sys::FT_SYMLINK {
        "@"
    } else if mode & 0o111 != 0 {
        "*"
    } else {
        ""
    }
}

/// Print one entry's colored name + type suffix.
fn print_name(ent: &sys::DirEntry) {
    // Plain names when piped or redirected (no escapes in files / for grep).
    let color = if util::stdout_is_tty() { color_for(ent.file_type, ent.mode) } else { "" };
    if !color.is_empty() {
        util::out(color);
    }
    util::outb(ent.name_bytes());
    if !color.is_empty() {
        util::out("\x1b[0m");
    }
    util::out(suffix_for(ent.file_type, ent.mode));
}

/// Join `dir` + `/` + `name` into a NUL-terminated path for `stat`.
fn join_path(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(dir.len() + name.len() + 2);
    v.extend_from_slice(dir);
    if !dir.ends_with(b"/") {
        v.push(b'/');
    }
    v.extend_from_slice(name);
    v.push(0);
    v
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut show_all = false;
    let mut long = false;
    let mut path_arg: Option<&[u8]> = None;

    for a in util::argv_rest(argc, argv) {
        if a.len() > 1 && a[0] == b'-' {
            for &c in &a[1..] {
                match c {
                    b'a' => show_all = true,
                    b'l' => long = true,
                    b'h' => {} // human sizes are the default in long format
                    _ => {}
                }
            }
        } else if !a.is_empty() {
            path_arg = Some(a);
        }
    }

    // Default to the current working directory.
    let mut cwd_buf = [0u8; 256];
    let path: &[u8] = match path_arg {
        Some(p) => p,
        None => {
            let n = sys::getcwd(&mut cwd_buf);
            if n <= 0 { b"/" } else { &cwd_buf[..n as usize] }
        }
    };

    // Collect entries first (so the long format can align columns).
    let p = util::cstr(path);
    let mut rows: Vec<Row> = Vec::new();
    let mut idx: u64 = 0;
    let mut ent = sys::DirEntry::zeroed();

    loop {
        let r = sys::readdir(&p, idx, &mut ent);
        if r < 0 {
            // Not a directory? Try to stat it as a single file and list just that.
            let mut st = sys::Stat::zeroed();
            if sys::stat(&p, &mut st) == 0 {
                let mut single = sys::DirEntry::zeroed();
                single.file_type = st.file_type;
                single.mode = st.mode;
                single.uid = st.uid;
                single.gid = st.gid;
                single.size = st.size;
                let name = if path_arg.is_some() { path } else { b"." as &[u8] };
                let n = name.len().min(127);
                single.name[..n].copy_from_slice(&name[..n]);
                rows.push(Row { ent: single, mtime: st.mtime });
                break;
            }
            util::errln2("ls", "cannot access");
            return 1;
        }
        if r == 0 {
            break;
        }
        idx += 1;

        let hidden = ent.flags & 1 != 0 || ent.name_bytes().first() == Some(&b'.');
        if hidden && !show_all {
            continue;
        }

        // mtime isn't in DirEntry; stat the full path for it (long format only).
        let mtime = if long {
            let mut st = sys::Stat::zeroed();
            let full = join_path(path, ent.name_bytes());
            if sys::stat(&full, &mut st) == 0 { st.mtime } else { 0 }
        } else {
            0
        };
        rows.push(Row { ent, mtime });
    }

    if !long {
        for row in &rows {
            print_name(&row.ent);
            util::out("\r\n");
        }
        return 0;
    }

    // ── Long format: compute column widths, then print aligned rows. ──
    let mut w_owner = 0usize;
    let mut w_group = 0usize;
    let mut w_size = 0usize;
    let mut sizes: Vec<String> = Vec::with_capacity(rows.len());
    let mut owners: Vec<String> = Vec::with_capacity(rows.len());
    let mut groups: Vec<String> = Vec::with_capacity(rows.len());
    let mut total: u64 = 0;
    for row in &rows {
        let o = util::uid_name(row.ent.uid);
        let g = util::uid_name(row.ent.gid);
        let s = util::human_size(row.ent.size);
        w_owner = w_owner.max(o.len());
        w_group = w_group.max(g.len());
        w_size = w_size.max(s.len());
        total += row.ent.size;
        owners.push(o);
        groups.push(g);
        sizes.push(s);
    }

    // Header summary line, like `ls -l`'s "total".
    util::out("total ");
    util::out(&util::human_size(total));
    util::out("\r\n");

    for (i, row) in rows.iter().enumerate() {
        util::out(&mode_string(row.ent.file_type, row.ent.mode));
        util::out("  ");
        util::out(&util::pad_right(&owners[i], w_owner));
        util::out("  ");
        util::out(&util::pad_right(&groups[i], w_group));
        util::out("  ");
        util::out(&util::pad_left(&sizes[i], w_size));
        util::out("  ");
        // Fixed-width date column (19 = "YYYY-MM-DD HH:MM:SS") so the name column
        // stays aligned whether or not an entry has a known mtime.
        util::out(&util::pad_right(&util::unix_to_date(row.mtime), 19));
        util::out("  ");
        print_name(&row.ent);
        util::out("\r\n");
    }
    0
}
