//! `ps` — report process status. Ring-3 MikroOS coreutil.
//!
//! Lists the caller-visible processes (RBAC may hide other users' processes — a
//! non-root session sees only its own processes plus system services). Columns:
//! PID, PPID, USER, STATE, NAME. A header line shows the current session/role.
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

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    // Session/role banner (so `ps` doubles as "who am I, what can I see").
    let mut si = sys::SessionInfo::zeroed();
    if sys::session_info(&mut si) == 0 && si.has_session != 0 {
        let uname_len = si.username.iter().position(|&b| b == 0).unwrap_or(si.username.len());
        let role = match si.privilege { 0 => "guest", 1 => "user", 2 => "admin", 3 => "root", _ => "?" };
        util::out("session: ");
        util::outb(&si.username[..uname_len]);
        util::out(" (uid=");
        util::out(&util::u64_str(si.uid as u64));
        util::out(", role=");
        util::out(role);
        util::out(")\r\n");
    }

    // Collect visible processes.
    let mut rows: Vec<sys::ProcInfo> = Vec::new();
    let mut i: u64 = 0;
    let mut info = sys::ProcInfo::zeroed();
    loop {
        let r = sys::procinfo(i, &mut info);
        if r <= 0 {
            break;
        }
        rows.push(info);
        i += 1;
    }

    // Column widths.
    let cols = ["PID", "PPID", "USER", "STATE", "NAME"];
    let mut w = [cols[0].len(), cols[1].len(), cols[2].len(), cols[3].len(), cols[4].len()];
    let mut cells: Vec<[String; 5]> = Vec::with_capacity(rows.len());
    for p in &rows {
        let name_len = p.name.iter().position(|&b| b == 0).unwrap_or(p.name.len());
        let row = [
            util::u64_str(p.pid),
            util::u64_str(p.ppid),
            util::uid_name(p.uid),
            String::from(state_name(p.state)),
            String::from(core::str::from_utf8(&p.name[..name_len]).unwrap_or("?")),
        ];
        for k in 0..5 {
            w[k] = w[k].max(row[k].len());
        }
        cells.push(row);
    }

    // Header (bold), then rows. PID/PPID right-aligned; the rest left-aligned.
    util::out("\x1b[1m");
    util::out(&util::pad_left(cols[0], w[0])); util::out("  ");
    util::out(&util::pad_left(cols[1], w[1])); util::out("  ");
    util::out(&util::pad_right(cols[2], w[2])); util::out("  ");
    util::out(&util::pad_right(cols[3], w[3])); util::out("  ");
    util::out(cols[4]);
    util::out("\x1b[0m\r\n");

    for row in &cells {
        util::out(&util::pad_left(&row[0], w[0])); util::out("  ");
        util::out(&util::pad_left(&row[1], w[1])); util::out("  ");
        util::out(&util::pad_right(&row[2], w[2])); util::out("  ");
        util::out(&util::pad_right(&row[3], w[3])); util::out("  ");
        util::out(&row[4]);
        util::out("\r\n");
    }
    0
}
