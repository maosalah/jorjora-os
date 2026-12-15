//! `cp` — copy a file. Ring-3 MikroOS coreutil.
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
        util::errln2("cp", "usage: cp SRC DST");
        return 1;
    }

    let src = args[0];
    let dst = args[1];

    let data = match util::read_file(src) {
        Ok(d) => d,
        Err(_) => {
            sys::write(sys::STDERR, b"cp: ");
            sys::write(sys::STDERR, src);
            sys::write(sys::STDERR, b": cannot read\r\n");
            return 1;
        }
    };

    let d = util::cstr(dst);
    let fd = sys::open(&d, sys::O_WRONLY | sys::O_CREAT | sys::O_TRUNC, 0o644);
    if fd < 0 {
        sys::write(sys::STDERR, b"cp: ");
        sys::write(sys::STDERR, dst);
        sys::write(sys::STDERR, b": cannot create\r\n");
        return 1;
    }
    let n = sys::write(fd, &data);
    sys::close(fd);
    if n < data.len() as i64 {
        sys::write(sys::STDERR, b"cp: ");
        sys::write(sys::STDERR, dst);
        sys::write(sys::STDERR, b": write error\r\n");
        return 1;
    }
    0
}
