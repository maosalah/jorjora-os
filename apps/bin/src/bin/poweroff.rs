//! `poweroff` — orderly power-off. MikroOS coreutil.
//!
//! Calls `SYS_POWER` (0): the kernel SIGTERMs user processes, stops services
//! in reverse dependency order, waits up to `shutdown.timeout` seconds
//! (boot.conf), SIGKILLs the rest, syncs the disks, then powers off via ACPI S5.
//! Needs the SYS_SHUTDOWN capability (root).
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
    let r = unsafe { sys::syscall3(sys::SYS_POWER, 0, 0, 0) };
    // Only returns on failure.
    util::errln2("poweroff", if r == -1 || r == -13 { "permission denied (needs root)" } else { "request failed" });
    1
}
