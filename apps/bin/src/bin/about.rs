//! `about` — a short blurb about MikroOS. MikroOS coreutil.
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
    let _ = sys::uname(&mut u);

    util::out("\x1b[1;36m");
    util::out("  MikroOS\r\n");
    util::out("\x1b[0m");
    util::out("  A small x86_64 microkernel OS written in Rust, with a Ring-3\r\n");
    util::out("  window server, RBAC security, and a signed userland.\r\n\r\n");
    util::out("  Release: ");
    util::outb(field(&u.release));
    util::out("  Arch: ");
    util::outb(field(&u.machine));
    util::out("\r\n");
    0
}
