//! `which` — locate a program in /bin. Ring-3 MikroOS coreutil.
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
    let args = util::argv_rest(argc, argv);
    if args.is_empty() {
        util::errln2("which", "missing operand");
        return 1;
    }

    let mut status = 0;
    for a in args {
        let mut full: Vec<u8> = Vec::new();
        full.extend_from_slice(b"/bin/");
        full.extend_from_slice(a);
        let p = util::cstr(&full);
        let mut st = sys::Stat::zeroed();
        if sys::stat(&p, &mut st) == 0 {
            util::outb(&full);
            util::out("\r\n");
        } else {
            sys::write(sys::STDERR, a);
            sys::write(sys::STDERR, b": not found\r\n");
            status = 1;
        }
    }
    status
}
