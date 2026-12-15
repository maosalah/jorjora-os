//! `tree` — recursively list a directory as an indented tree. MikroOS coreutil.
//!
//! Usage: `tree [path] [-a]`. `-a` includes hidden entries. Depth is capped to
//! avoid runaway recursion; directories are colored.
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

use alloc::vec::Vec;

#[path = "../sys.rs"]
mod sys;
#[path = "../rt.rs"]
mod rt;
#[path = "../util.rs"]
mod util;

const MAX_DEPTH: usize = 16;

fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(dir.len() + name.len() + 2);
    v.extend_from_slice(dir);
    if !dir.ends_with(b"/") {
        v.push(b'/');
    }
    v.extend_from_slice(name);
    v
}

fn walk(path: &[u8], depth: usize, show_all: bool, counts: &mut (u64, u64)) {
    if depth >= MAX_DEPTH {
        return;
    }
    let p = util::cstr(path);
    let mut idx: u64 = 0;
    let mut ent = sys::DirEntry::zeroed();
    loop {
        let r = sys::readdir(&p, idx, &mut ent);
        if r <= 0 {
            break;
        }
        idx += 1;
        let hidden = ent.flags & 1 != 0 || ent.name_bytes().first() == Some(&b'.');
        if hidden && !show_all {
            continue;
        }
        for _ in 0..depth {
            util::out("│  ");
        }
        util::out("├─ ");
        let is_dir = ent.is_dir();
        if is_dir {
            util::out("\x1b[1;34m");
        }
        util::outb(ent.name_bytes());
        if is_dir {
            util::out("/\x1b[0m");
            counts.1 += 1;
        } else {
            counts.0 += 1;
        }
        util::out("\r\n");
        // Recurse into real directories only (not mountpoints, to avoid loops).
        if ent.file_type == sys::FT_DIRECTORY {
            let child = join(path, ent.name_bytes());
            walk(&child, depth + 1, show_all, counts);
        }
    }
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut show_all = false;
    let mut path_arg: Option<&[u8]> = None;
    for a in util::argv_rest(argc, argv) {
        if a == b"-a" {
            show_all = true;
        } else if !a.is_empty() && a[0] != b'-' {
            path_arg = Some(a);
        }
    }

    let mut cwd = [0u8; 256];
    let path: &[u8] = match path_arg {
        Some(p) => p,
        None => {
            let n = sys::getcwd(&mut cwd);
            if n <= 0 { b"/" } else { &cwd[..n as usize] }
        }
    };

    util::out("\x1b[1;34m");
    util::outb(path);
    util::out("\x1b[0m\r\n");

    let mut counts = (0u64, 0u64); // (files, dirs)
    walk(path, 0, show_all, &mut counts);

    util::out("\r\n");
    util::out(&util::u64_str(counts.1));
    util::out(" directories, ");
    util::out(&util::u64_str(counts.0));
    util::out(" files\r\n");
    0
}
