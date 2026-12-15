//! `uname` — print kernel/OS identification. MikroOS coreutil.
//!
//! Flags: `-a` all, `-s` sysname (default), `-n` nodename, `-r` release,
//! `-v` version, `-m` machine.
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
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let (mut s, mut n, mut r, mut v, mut m, mut any) = (false, false, false, false, false, false);
    for a in util::argv_rest(argc, argv) {
        if a.len() > 1 && a[0] == b'-' {
            for &c in &a[1..] {
                match c {
                    b'a' => { s = true; n = true; r = true; v = true; m = true; }
                    b's' => s = true,
                    b'n' => n = true,
                    b'r' => r = true,
                    b'v' => v = true,
                    b'm' => m = true,
                    _ => {}
                }
                any = true;
            }
        }
    }
    if !any {
        s = true; // default: sysname only
    }

    let mut u = sys::SysUname::zeroed();
    if sys::uname(&mut u) != 0 {
        util::errln2("uname", "unavailable");
        return 1;
    }

    let mut first = true;
    let mut emit = |bytes: &[u8]| {
        if !first {
            util::out(" ");
        }
        util::outb(bytes);
        first = false;
    };
    if s { emit(field(&u.sysname)); }
    if n { emit(field(&u.nodename)); }
    if r { emit(field(&u.release)); }
    if v { emit(field(&u.version)); }
    if m { emit(field(&u.machine)); }
    util::out("\r\n");
    0
}
