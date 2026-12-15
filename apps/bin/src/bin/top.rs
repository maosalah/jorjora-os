//! `top` — live process monitor. Ring-3 MikroOS coreutil.
//!
//! Refreshes a full-screen process table about once a second; press `q` (or
//! Ctrl-C) to quit. Shows the caller-visible processes (RBAC filters the view for
//! a non-root session). Columns: PID, PPID, USER, STATE, PRI, NAME.
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

#[path = "../sys.rs"]
mod sys;
#[path = "../rt.rs"]
mod rt;
#[path = "../util.rs"]
mod util;

fn state_name(code: u32) -> &'static str {
    match code {
        1 => "ready",
        2 => "run",
        3 => "wait",
        4 => "sleep",
        5 => "block",
        6 => "zombie",
        _ => "?",
    }
}

/// Collect the caller-visible process table.
fn snapshot() -> Vec<sys::ProcInfo> {
    let mut rows: Vec<sys::ProcInfo> = Vec::new();
    let mut i: u64 = 0;
    let mut info = sys::ProcInfo::zeroed();
    while sys::procinfo(i, &mut info) > 0 {
        rows.push(info);
        i += 1;
    }
    rows
}

/// Poll stdin (non-blocking) for a quit key. True if `q`/`Q`/Ctrl-C seen.
fn want_quit() -> bool {
    let mut buf = [0u8; 16];
    let n = sys::read(sys::STDIN, &mut buf);
    if n > 0 {
        for &b in &buf[..n as usize] {
            if b == b'q' || b == b'Q' || b == 0x03 {
                return true;
            }
        }
    }
    false
}

fn draw(rows: &[sys::ProcInfo]) {
    // Count by state for the summary line.
    let (mut running, mut sleeping, mut other) = (0u32, 0u32, 0u32);
    for p in rows {
        match p.state {
            2 => running += 1,
            3 | 4 | 5 => sleeping += 1,
            _ => other += 1,
        }
    }

    let mut out = String::new();
    out.push_str("\x1b[2J\x1b[H"); // clear + home
    // Header bar.
    out.push_str("\x1b[1;7m top - ");
    out.push_str(&util::u64_str(rows.len() as u64));
    out.push_str(" tasks: ");
    out.push_str(&util::u64_str(running as u64));
    out.push_str(" running, ");
    out.push_str(&util::u64_str(sleeping as u64));
    out.push_str(" sleeping, ");
    out.push_str(&util::u64_str(other as u64));
    out.push_str(" other   (press q to quit) \x1b[0m\r\n\r\n");
    sys::write(sys::STDOUT, out.as_bytes());

    // Column header.
    sys::write(sys::STDOUT, b"\x1b[1m");
    sys::write(sys::STDOUT, b"  PID  PPID  USER       STATE   PRI  NAME\x1b[0m\r\n");

    for p in rows {
        let name_len = p.name.iter().position(|&b| b == 0).unwrap_or(p.name.len());
        let mut line = String::new();
        line.push_str(&util::pad_left(&util::u64_str(p.pid), 5));
        line.push_str("  ");
        line.push_str(&util::pad_left(&util::u64_str(p.ppid), 4));
        line.push_str("  ");
        line.push_str(&util::pad_right(&util::uid_name(p.uid), 9));
        line.push_str("  ");
        line.push_str(&util::pad_right(state_name(p.state), 6));
        line.push_str("  ");
        line.push_str(&util::pad_left(&util::u64_str(p.priority as u64), 3));
        line.push_str("  ");
        sys::write(sys::STDOUT, line.as_bytes());
        sys::write(sys::STDOUT, &p.name[..name_len]);
        sys::write(sys::STDOUT, b"\r\n");
    }
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    loop {
        draw(&snapshot());
        // ~1s refresh in short slices so `q` is responsive (100 Hz timer).
        for _ in 0..10 {
            if want_quit() {
                sys::write(sys::STDOUT, b"\x1b[2J\x1b[H");
                return 0;
            }
            sys::sleep(10);
        }
    }
}
