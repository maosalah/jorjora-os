//! `ping6` — ICMPv6 echo to a host. Ring-3 MikroOS network util.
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

use alloc::string::String;
use util::{out, outln, u64_str};

fn ip6(a: &[u8; 16]) -> String {
    let mut b = [0u8; 40];
    let n = sys::fmt_ipv6(a, &mut b);
    String::from(core::str::from_utf8(&b[..n]).unwrap_or("?"))
}

fn usage() {
    outln("Usage: ping6 [-c count] <host | IPv6 address>");
    outln("       ping6 ::1");
    outln("       ping6 fec0::2        (QEMU user-net router, needs ipv6=on)");
    outln("       ping6 fe80::2");
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    let mut count: usize = 4;
    let mut host: Option<&[u8]> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            b"-c" => {
                i += 1;
                count = args.get(i).and_then(|s| util::parse_usize(s)).unwrap_or(4);
            }
            b"-h" | b"--help" => {
                usage();
                return 0;
            }
            h => host = Some(h),
        }
        i += 1;
    }
    let Some(host) = host else {
        usage();
        return 1;
    };

    let addr = match sys::parse_ipv6(host) {
        Some(a) => a,
        None => {
            let mut sa = sys::SockAddr::zeroed();
            let host_c = util::cstr(host);
            if sys::resolve_addr(&host_c, sys::AF_INET6, &mut sa) < 0 {
                util::err("ping6: ");
                sys::write(sys::STDERR, host);
                sys::write(sys::STDERR, b": no IPv6 address (AAAA) found\r\n");
                return 1;
            }
            sa.addr
        }
    };

    out("PING ");
    sys::write(sys::STDOUT, host);
    out(" (");
    out(&ip6(&addr));
    outln(") 32 data bytes");

    let mut sent = 0usize;
    let mut received = 0usize;
    for seq in 1..=count {
        if sys::sig_pending() & ((1 << sys::SIGINT) | (1 << sys::SIGTERM)) != 0 {
            break;
        }
        sent += 1;
        let r = sys::net_ping6(&addr, seq as u16, 1000);
        if r >= 0 {
            received += 1;
            out("40 bytes from ");
            out(&ip6(&addr));
            out(": icmp_seq=");
            out(&u64_str(seq as u64));
            out(" hlim=64 time");
            if r == 0 {
                outln("<1 ms");
            } else {
                out("=");
                out(&u64_str(r as u64));
                outln(" ms");
            }
            if seq < count {
                sys::sleep(50);
            }
        } else if r == -11 {
            out("icmp_seq=");
            out(&u64_str(seq as u64));
            outln(" Request timed out.");
        } else {
            out("icmp_seq=");
            out(&u64_str(seq as u64));
            outln(" Network unreachable (no IPv6 route / router).");
            break;
        }
    }

    let loss = if sent > 0 { (sent - received) * 100 / sent } else { 100 };
    outln("");
    out("--- ");
    sys::write(sys::STDOUT, host);
    outln(" ping6 statistics ---");
    out(&u64_str(sent as u64));
    out(" packets transmitted, ");
    out(&u64_str(received as u64));
    out(" received, ");
    out(&u64_str(loss as u64));
    outln("% packet loss");
    if received == 0 { 1 } else { 0 }
}
