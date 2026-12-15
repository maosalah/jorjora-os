//! `dmesg` — print the structured kernel log ring. MikroOS coreutil.
//!
//! Reads `SYS_KLOG_READ` (240). Needs the SYS_AUDIT capability (admin role).
//!
//! Usage: `dmesg [-e] [-n N]`
//!   -e    only error/warning/emergency records
//!   -n N  only the last N lines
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

use alloc::vec::Vec;

const BUF_LEN: usize = 96 * 1024;

fn parse_usize(b: &[u8]) -> Option<usize> {
    if b.is_empty() {
        return None;
    }
    let mut n = 0usize;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        n = n.checked_mul(10)?.checked_add((c - b'0') as usize)?;
    }
    Some(n)
}

fn is_important(line: &[u8]) -> bool {
    // Line format: "[      ms] LEVL subsys   msg"
    match line.iter().position(|&b| b == b']') {
        Some(i) if line.len() >= i + 6 => {
            let lvl = &line[i + 2..i + 6];
            lvl == b"ERR " || lvl == b"WARN" || lvl == b"EMRG"
        }
        _ => false,
    }
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut only_important = false;
    let mut last_n: Option<usize> = None;
    let args = util::argv_rest(argc, argv);
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            b"-e" => only_important = true,
            b"-n" => {
                i += 1;
                match args.get(i).and_then(|a| parse_usize(a)) {
                    Some(n) => last_n = Some(n),
                    None => {
                        util::errln2("dmesg", "-n needs a number");
                        return 2;
                    }
                }
            }
            b"-h" | b"--help" => {
                util::outln("usage: dmesg [-e] [-n N]");
                return 0;
            }
            _ => {
                util::errln2("dmesg", "unknown option (try -h)");
                return 2;
            }
        }
        i += 1;
    }

    let mut buf: Vec<u8> = Vec::new();
    buf.resize(BUF_LEN, 0);
    let n = unsafe {
        sys::syscall3(sys::SYS_KLOG_READ, buf.as_mut_ptr() as u64, BUF_LEN as u64, 0)
    };
    if n < 0 {
        util::errln2(
            "dmesg",
            if n == -1 || n == -13 { "permission denied (needs admin / SYS_AUDIT)" } else { "klog_read failed" },
        );
        return 1;
    }
    let text = &buf[..n as usize];

    let mut lines: Vec<&[u8]> = text
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .filter(|l| !only_important || is_important(l))
        .collect();
    if let Some(k) = last_n {
        if lines.len() > k {
            lines.drain(..lines.len() - k);
        }
    }
    for l in lines {
        util::outb(l);
        util::outb(b"\r\n");
    }
    0
}
