//! `mv` — rename/move a file. Ring-3 MikroOS coreutil.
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

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut args: Vec<&[u8]> = Vec::new();
    for a in util::argv_rest(argc, argv) {
        if a.len() >= 2 && a[0] == b'-' {
            continue;
        }
        args.push(a);
    }

    if args.len() < 2 {
        util::errln2("mv", "usage: mv SRC DST");
        return 1;
    }

    let src = args[0];
    let dst = args[1];
    let s = util::cstr(src);
    let d = util::cstr(dst);
    if sys::rename(&s, &d) < 0 {
        sys::write(sys::STDERR, b"mv: cannot move '");
        sys::write(sys::STDERR, src);
        sys::write(sys::STDERR, b"' to '");
        sys::write(sys::STDERR, dst);
        sys::write(sys::STDERR, b"'\r\n");
        return 1;
    }
    0
}
