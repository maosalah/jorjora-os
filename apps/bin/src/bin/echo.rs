//! `echo` — write arguments to stdout. Ring-3 MikroOS coreutil.
//!
//! Flags: `-n` suppress the trailing newline. Arguments are joined by single
//! spaces.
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
    let mut start = 0;
    let mut newline = true;
    if let Some(first) = args.first() {
        if *first == b"-n" {
            newline = false;
            start = 1;
        }
    }

    let mut first = true;
    for a in &args[start..] {
        if !first {
            util::out(" ");
        }
        util::outb(a);
        first = false;
    }
    if newline {
        util::out("\r\n");
    }
    0
}
