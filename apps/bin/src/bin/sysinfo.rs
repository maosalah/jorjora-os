//! `sysinfo` — summarize the running system. MikroOS coreutil.
//!
//! Combines `uname` (OS identity) and `sysinfo` (uptime, memory, processes) into
//! a short report.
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

fn label(s: &str) {
    util::out("\x1b[1;36m");
    util::out(s);
    util::out("\x1b[0m");
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut u = sys::SysUname::zeroed();
    let mut info = sys::SysInfo::zeroed();
    let _ = sys::uname(&mut u);
    let _ = sys::sysinfo(&mut info);

    label("OS:       ");
    util::outb(field(&u.sysname));
    util::out(" ");
    util::outb(field(&u.release));
    util::out(" (");
    util::outb(field(&u.machine));
    util::out(")\r\n");

    let secs = info.uptime_ticks / 100;
    label("Uptime:   ");
    util::out(&util::u64_str(secs / 3600));
    util::out("h ");
    util::out(&util::u64_str((secs % 3600) / 60));
    util::out("m ");
    util::out(&util::u64_str(secs % 60));
    util::out("s\r\n");

    label("Processes:");
    util::out(" ");
    util::out(&util::u64_str(info.process_count as u64));
    util::out("\r\n");

    label("Heap:     ");
    util::out(&util::human_size(info.heap_allocated));
    util::out(" used, peak ");
    util::out(&util::human_size(info.heap_peak));
    util::out("\r\n");

    label("Memory:   ");
    util::out(&util::human_size(info.frames_allocated * info.mem_unit.max(1) as u64));
    util::out(" in ");
    util::out(&util::u64_str(info.frames_allocated));
    util::out(" frames\r\n");
    0
}
