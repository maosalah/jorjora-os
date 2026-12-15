//! `find` — recursively list files under a directory. MikroOS coreutil.
//!
//! Usage: `find [path] [-name SUBSTR] [-type f|d]`. Prints the full path of every
//! entry; `-name` filters by substring match, `-type` by file/dir. Depth-capped.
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

const MAX_DEPTH: usize = 24;

fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(dir.len() + name.len() + 2);
    v.extend_from_slice(dir);
    if !dir.ends_with(b"/") {
        v.push(b'/');
    }
    v.extend_from_slice(name);
    v
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > hay.len() {
        return false;
    }
    (0..=hay.len() - needle.len()).any(|i| &hay[i..i + needle.len()] == needle)
}

fn walk(path: &[u8], depth: usize, name: Option<&[u8]>, type_dir: Option<bool>) {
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
        let nm = ent.name_bytes();
        if nm == b"." || nm == b".." {
            continue;
        }
        let full = join(path, nm);
        let is_dir = ent.is_dir();
        let type_ok = match type_dir {
            Some(want_dir) => want_dir == is_dir,
            None => true,
        };
        let name_ok = name.map(|n| contains(nm, n)).unwrap_or(true);
        if type_ok && name_ok {
            util::outb(&full);
            util::out("\r\n");
        }
        if ent.file_type == sys::FT_DIRECTORY {
            walk(&full, depth + 1, name, type_dir);
        }
    }
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    let mut path_arg: Option<&[u8]> = None;
    let mut name: Option<&[u8]> = None;
    let mut type_dir: Option<bool> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i] {
            b"-name" => { i += 1; if i < args.len() { name = Some(args[i]); } }
            b"-type" => {
                i += 1;
                if i < args.len() {
                    type_dir = match args[i] {
                        b"d" => Some(true),
                        b"f" => Some(false),
                        _ => None,
                    };
                }
            }
            a if !a.is_empty() && a[0] != b'-' => path_arg = Some(a),
            _ => {}
        }
        i += 1;
    }

    let mut cwd = [0u8; 256];
    let path: &[u8] = match path_arg {
        Some(p) => p,
        None => {
            let n = sys::getcwd(&mut cwd);
            if n <= 0 { b"/" } else { &cwd[..n as usize] }
        }
    };

    walk(path, 0, name, type_dir);
    0
}
