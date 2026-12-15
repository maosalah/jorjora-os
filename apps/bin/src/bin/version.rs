//! `version` — print the OS name and release. MikroOS coreutil.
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

fn field(arr: &[u8]) -> &[u8] {
    let len = arr.iter().position(|&b| b == 0).unwrap_or(arr.len());
    &arr[..len]
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut u = sys::SysUname::zeroed();
    if sys::uname(&mut u) != 0 {
        util::out("MikroOS\r\n");
        return 0;
    }
    util::outb(field(&u.sysname));
    util::out(" ");
    util::outb(field(&u.release));
    util::out(" (");
    util::outb(field(&u.machine));
    util::out(")\r\n");
    0
}
