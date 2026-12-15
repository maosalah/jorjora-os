//! `pwd` — print the current working directory. Ring-3 MikroOS coreutil.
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
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut buf = [0u8; 256];
    let n = sys::getcwd(&mut buf);
    if n <= 0 {
        util::out("/\r\n");
        return 0;
    }
    util::outb(&buf[..n as usize]);
    util::out("\r\n");
    0
}
