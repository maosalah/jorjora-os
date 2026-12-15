//! `kill` — terminate a process by PID. Ring-3 MikroOS coreutil.
//!
//! Usage: `kill <pid> [pid...]`. The kernel enforces permission (you can only
//! kill processes you are allowed to).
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
        util::errln2("kill", "usage: kill <pid> [pid...]");
        return 1;
    }

    let mut rc = 0;
    for a in &args {
        match util::parse_usize(a) {
            Some(pid) => {
                if sys::kill(pid as u64, 9) < 0 {
                    util::err("kill: ");
                    util::outb(a);
                    util::err(": no such process or not permitted\r\n");
                    rc = 1;
                }
            }
            None => {
                util::err("kill: ");
                util::outb(a);
                util::err(": invalid pid\r\n");
                rc = 1;
            }
        }
    }
    rc
}
