//! `htop` — colorful live process monitor. Ring-3 MikroOS coreutil.
//!
//! Like `top`, but with a colored header, a task-activity meter, and per-state
//! coloring. Refreshes ~1s; press `q` (or Ctrl-C) to quit.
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

/// (label, SGR color) for a process state code.
fn state_style(code: u32) -> (&'static str, &'static str) {
    match code {
        1 => ("ready", "\x1b[36m"),  // cyan
        2 => ("run", "\x1b[1;32m"),  // bold green
        3 => ("wait", "\x1b[33m"),   // yellow
        4 => ("sleep", "\x1b[34m"),  // blue
        5 => ("block", "\x1b[35m"),  // magenta
        6 => ("zombie", "\x1b[31m"), // red
        _ => ("?", ""),
    }
}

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

/// A `[|||   ]` meter: `filled` of `width` cells, green fill on a dim track.
fn meter(filled: usize, width: usize) -> String {
    let mut s = String::from("\x1b[32m[");
    for i in 0..width {
        s.push(if i < filled { '|' } else { ' ' });
    }
    s.push_str("]\x1b[0m");
    s
}

fn draw(rows: &[sys::ProcInfo]) {
    let total = rows.len().max(1);
    let running = rows.iter().filter(|p| p.state == 2).count();

    // Session/role banner.
    let mut si = sys::SessionInfo::zeroed();
    let role = if sys::session_info(&mut si) == 0 && si.has_session != 0 {
        match si.privilege { 0 => "guest", 1 => "user", 2 => "admin", 3 => "root", _ => "?" }
    } else {
        "-"
    };

    let mut out = String::new();
    out.push_str("\x1b[2J\x1b[H");
    out.push_str("\x1b[1;7m htop — MikroOS process monitor                       press q to quit \x1b[0m\r\n\r\n");
    // Activity meter (running / total scaled to 20 cells).
    let cells = (running * 20) / total;
    out.push_str("  Tasks ");
    out.push_str(&meter(cells, 20));
    out.push(' ');
    out.push_str(&util::u64_str(running as u64));
    out.push('/');
    out.push_str(&util::u64_str(rows.len() as u64));
    out.push_str(" running   role: ");
    out.push_str(role);
    out.push_str("\r\n\r\n");
    out.push_str("\x1b[1m   PID  PPID  USER       STATE   PRI  NAME\x1b[0m\r\n");
    sys::write(sys::STDOUT, out.as_bytes());

    for p in rows {
        let name_len = p.name.iter().position(|&b| b == 0).unwrap_or(p.name.len());
        let (label, color) = state_style(p.state);
        let mut line = String::new();
        line.push_str("\x1b[1;33m");
        line.push_str(&util::pad_left(&util::u64_str(p.pid), 6));
        line.push_str("\x1b[0m  ");
        line.push_str(&util::pad_left(&util::u64_str(p.ppid), 4));
        line.push_str("  ");
        line.push_str(&util::pad_right(&util::uid_name(p.uid), 9));
        line.push_str("  ");
        line.push_str(color);
        line.push_str(&util::pad_right(label, 6));
        line.push_str("\x1b[0m  ");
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
        for _ in 0..10 {
            if want_quit() {
                sys::write(sys::STDOUT, b"\x1b[2J\x1b[H");
                return 0;
            }
            sys::sleep(10);
        }
    }
}
