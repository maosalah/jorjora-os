//! `uptime` — show how long the system has been running. MikroOS coreutil.
//!
//! Uptime comes from the 100 Hz timer tick count in `sysinfo`.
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
    let mut info = sys::SysInfo::zeroed();
    if sys::sysinfo(&mut info) != 0 {
        util::errln2("uptime", "unavailable");
        return 1;
    }
    let secs = info.uptime_ticks / 100; // 100 Hz timer
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    let s = secs % 60;

    util::out("up ");
    if days > 0 {
        util::out(&util::u64_str(days));
        util::out("d ");
    }
    if days > 0 || hours > 0 {
        util::out(&util::u64_str(hours));
        util::out("h ");
    }
    util::out(&util::u64_str(mins));
    util::out("m ");
    util::out(&util::u64_str(s));
    util::out("s, ");
    util::out(&util::u64_str(info.process_count as u64));
    util::out(" processes\r\n");
    0
}
