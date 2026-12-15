//! `ntpdate` — set the system clock from an NTP server (SNTP over UDP/123).
//! Ring-3 MikroOS network util.
//!
//!   ntpdate              sync with pool.ntp.org and set the clock (admin)
//!   ntpdate <server>     sync with a specific server
//!   ntpdate -q [server]  query only: print the server time and the offset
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

use util::{out, outln, u64_str};

fn usage() {
    outln("Usage: ntpdate [-q] [server]");
    outln("       ntpdate                 set the clock from pool.ntp.org");
    outln("       ntpdate -q time.google.com");
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    let mut query_only = false;
    let mut server: Option<&[u8]> = None;
    for a in args.iter() {
        match *a {
            b"-q" => query_only = true,
            b"-h" | b"--help" => {
                usage();
                return 0;
            }
            s if s.first() == Some(&b'-') => {
                usage();
                return 1;
            }
            s => server = Some(s),
        }
    }
    let name: &[u8] = server.unwrap_or(b"pool.ntp.org");
    let name_c = util::cstr(name);

    let before = sys::gettime();
    let t = sys::ntp_sync(Some(&name_c), !query_only);
    if t < 0 {
        let msg = match t {
            -1 | -13 => "permission denied: setting the clock needs an admin session (try -q)",
            -2 => "cannot resolve server",
            -4 => "interrupted",
            -101 => "network unreachable",
            -110 => "no reply from server (timed out)",
            _ => "NTP request failed",
        };
        util::errln2("ntpdate", msg);
        return 1;
    }
    let offset = t - before;
    out(&util::unix_to_date(t as u32));
    out(" UTC  ");
    out(if query_only { "server " } else { "clock set from " });
    util::outb(name);
    out(", offset ");
    if offset < 0 {
        out("-");
    } else {
        out("+");
    }
    out(&u64_str(offset.unsigned_abs()));
    outln(" s");
    0
}
