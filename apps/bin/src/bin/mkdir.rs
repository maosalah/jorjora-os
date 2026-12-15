//! `mkdir` — create directories. Ring-3 MikroOS coreutil.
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
    if args.is_empty() {
        util::errln2("mkdir", "missing operand");
        return 1;
    }
    let mut status = 0;
    for a in args {
        let p = util::cstr(a);
        if sys::mkdir(&p, 0o755) < 0 {
            sys::write(sys::STDERR, b"mkdir: ");
            sys::write(sys::STDERR, a);
            sys::write(sys::STDERR, b": cannot create\r\n");
            status = 1;
        }
    }
    status
}
