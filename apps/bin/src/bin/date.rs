//! `date` — print the current date and time (UTC). Ring-3 MikroOS coreutil.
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
    let secs = sys::gettime();
    if secs <= 0 {
        util::out("date: clock unavailable\r\n");
        return 1;
    }
    util::out(&util::unix_to_date(secs as u32));
    util::out(" UTC\r\n");
    0
}
