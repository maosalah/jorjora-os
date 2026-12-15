//! `wc` — count lines, words, and bytes. Ring-3 MikroOS coreutil.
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

fn is_ws(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn counts(data: &[u8]) -> (u64, u64, u64) {
    let mut lines = 0u64;
    let mut words = 0u64;
    let bytes = data.len() as u64;
    let mut in_word = false;
    for &c in data {
        if c == b'\n' {
            lines += 1;
        }
        if is_ws(c) {
            in_word = false;
        } else if !in_word {
            in_word = true;
            words += 1;
        }
    }
    (lines, words, bytes)
}

fn emit(only_l: bool, only_w: bool, only_c: bool, l: u64, w: u64, c: u64, name: Option<&[u8]>) {
    let single = only_l || only_w || only_c;
    if single {
        if only_l {
            util::out("  ");
            util::out(&util::u64_str(l));
        } else if only_w {
            util::out("  ");
            util::out(&util::u64_str(w));
        } else {
            util::out("  ");
            util::out(&util::u64_str(c));
        }
    } else {
        util::out("  ");
        util::out(&util::u64_str(l));
        util::out("  ");
        util::out(&util::u64_str(w));
        util::out("  ");
        util::out(&util::u64_str(c));
    }
    if let Some(n) = name {
        util::out(" ");
        util::outb(n);
    }
    util::out("\r\n");
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut only_l = false;
    let mut only_w = false;
    let mut only_c = false;
    let mut files: Vec<&[u8]> = Vec::new();

    for a in util::argv_rest(argc, argv) {
        if a.len() >= 2 && a[0] == b'-' {
            for &ch in &a[1..] {
                match ch {
                    b'l' => only_l = true,
                    b'w' => only_w = true,
                    b'c' => only_c = true,
                    _ => {}
                }
            }
        } else {
            files.push(a);
        }
    }

    if files.is_empty() {
        let data = util::read_all(sys::STDIN);
        let (l, w, c) = counts(&data);
        emit(only_l, only_w, only_c, l, w, c, None);
        return 0;
    }

    let mut status = 0;
    for f in files {
        match util::read_file(f) {
            Ok(data) => {
                let (l, w, c) = counts(&data);
                emit(only_l, only_w, only_c, l, w, c, Some(f));
            }
            Err(_) => {
                sys::write(sys::STDERR, b"wc: ");
                sys::write(sys::STDERR, f);
                sys::write(sys::STDERR, b": cannot open\r\n");
                status = 1;
            }
        }
    }
    status
}
