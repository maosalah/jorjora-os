//! `readlink` — print the target of a symbolic link. MikroOS coreutil.
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

#[path = "../sys.rs"]
mod sys;
#[path = "../rt.rs"]
mod rt;
#[path = "../util.rs"]
mod util;

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    let Some(path) = args.first() else {
        util::errln2("readlink", "usage: readlink <path>");
        return 1;
    };

    let p = util::cstr(path);
    let mut buf = [0u8; 256];
    let n = sys::readlink(&p, &mut buf);
    if n <= 0 {
        util::errln2("readlink", "not a symlink or cannot read");
        return 1;
    }
    util::outb(&buf[..n as usize]);
    util::out("\r\n");
    0
}
