//! `tail` — print the last lines of files. Ring-3 MikroOS coreutil.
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

fn print_tail(data: &[u8], n: usize) {
    if n == 0 || data.is_empty() {
        return;
    }
    // Walk backwards counting newlines to find the start of the last N lines.
    // Ignore a single trailing newline so it does not count as an empty line.
    let mut newlines = 0usize;
    let mut start = 0usize;
    let mut idx = if data[data.len() - 1] == b'\n' { data.len() - 1 } else { data.len() };
    while idx > 0 {
        idx -= 1;
        if data[idx] == b'\n' {
            newlines += 1;
            if newlines == n {
                start = idx + 1;
                break;
            }
        }
    }
    util::outb(&data[start..]);
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut n: usize = 10;
    let mut files: Vec<&[u8]> = Vec::new();

    let args = util::argv_rest(argc, argv);
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if a.len() >= 2 && a[0] == b'-' {
            if a == b"-n" {
                if i + 1 < args.len() {
                    if let Some(v) = util::parse_usize(args[i + 1]) {
                        n = v;
                    }
                    i += 1;
                }
            } else if let Some(v) = util::parse_usize(&a[1..]) {
                n = v;
            }
        } else {
            files.push(a);
        }
        i += 1;
    }

    if files.is_empty() {
        let data = util::read_all(sys::STDIN);
        print_tail(&data, n);
        return 0;
    }

    let multi = files.len() > 1;
    let mut status = 0;
    let mut first = true;
    for f in files {
        match util::read_file(f) {
            Ok(data) => {
                if multi {
                    if !first {
                        util::out("\r\n");
                    }
                    util::out("==> ");
                    util::outb(f);
                    util::out(" <==\r\n");
                }
                print_tail(&data, n);
                first = false;
            }
            Err(_) => {
                sys::write(sys::STDERR, b"tail: ");
                sys::write(sys::STDERR, f);
                sys::write(sys::STDERR, b": cannot open\r\n");
                status = 1;
            }
        }
    }
    status
}
