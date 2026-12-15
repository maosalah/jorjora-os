//! `rm` — remove files and directories. Ring-3 MikroOS coreutil.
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

fn err_path(prefix: &[u8], name: &[u8], suffix: &[u8]) {
    sys::write(sys::STDERR, prefix);
    sys::write(sys::STDERR, name);
    sys::write(sys::STDERR, suffix);
}

/// Remove `path` (raw, non-terminated bytes). Returns 0 on success, 1 on error.
fn remove(path: &[u8], recursive: bool, force: bool) -> i32 {
    let p = util::cstr(path);
    let mut st = sys::Stat::zeroed();
    if sys::stat(&p, &mut st) < 0 {
        if force {
            return 0;
        }
        err_path(b"rm: ", path, b": no such file\r\n");
        return 1;
    }

    if st.is_dir() {
        if !recursive {
            err_path(b"rm: ", path, b": is a directory\r\n");
            return 1;
        }
        // Re-read index 0 repeatedly: indices shift as children are deleted.
        let mut status = 0;
        let mut ent = sys::DirEntry::zeroed();
        loop {
            let r = sys::readdir(&p, 0, &mut ent);
            if r < 0 {
                err_path(b"rm: ", path, b": cannot read directory\r\n");
                return 1;
            }
            if r == 0 {
                break;
            }
            // Build "<path>/<name>".
            let mut child: Vec<u8> = Vec::new();
            child.extend_from_slice(path);
            if !path.is_empty() && path[path.len() - 1] != b'/' {
                child.push(b'/');
            }
            child.extend_from_slice(ent.name_bytes());
            if remove(&child, recursive, force) != 0 {
                status = 1;
            }
        }
        if sys::rmdir(&p) < 0 {
            err_path(b"rm: ", path, b": cannot remove directory\r\n");
            status = 1;
        }
        status
    } else {
        if sys::unlink(&p) < 0 {
            if force {
                return 0;
            }
            err_path(b"rm: ", path, b": cannot remove\r\n");
            return 1;
        }
        0
    }
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut recursive = false;
    let mut force = false;
    let mut paths: Vec<&[u8]> = Vec::new();

    for a in util::argv_rest(argc, argv) {
        if a.len() >= 2 && a[0] == b'-' {
            for &c in &a[1..] {
                match c {
                    b'r' | b'R' => recursive = true,
                    b'f' => force = true,
                    _ => {}
                }
            }
        } else {
            paths.push(a);
        }
    }

    if paths.is_empty() {
        if !force {
            util::errln2("rm", "missing operand");
            return 1;
        }
        return 0;
    }

    let mut status = 0;
    for path in paths {
        if remove(path, recursive, force) != 0 {
            status = 1;
        }
    }
    status
}
