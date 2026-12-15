//! `ping` — ICMP echo to a host. Ring-3 MikroOS network util.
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

use util::{ip_str, out, outln, u64_str};

fn usage() {
    outln("Usage: ping [-c count] <host>");
    outln("       ping 10.0.2.2");
    outln("       ping -c 4 gateway");
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    if args.is_empty() {
        usage();
        return 1;
    }

    // Parse: [-c count] [-t ttl(ignored)] <host>
    let mut count: usize = 4;
    let mut host: Option<&[u8]> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            b"-c" => {
                i += 1;
                count = args.get(i).and_then(|s| util::parse_usize(s)).unwrap_or(4);
            }
            b"-t" | b"--ttl" => {
                i += 1; // ttl accepted but not used
            }
            h => host = Some(h),
        }
        i += 1;
    }

    let host = match host {
        Some(h) => h,
        None => {
            util::errln2("ping", "missing host");
            return 1;
        }
    };

    // Resolve the destination.
    let host_c = util::cstr(host);
    let ip = match sys::net_resolve(&host_c) {
        Some(ip) => ip,
        None => {
            util::err("ping: ");
            sys::write(sys::STDERR, host);
            sys::write(sys::STDERR, b": Name or service not known\r\n");
            return 1;
        }
    };

    out("PING ");
    sys::write(sys::STDOUT, host);
    out(" (");
    out(&ip_str(ip));
    outln(") 56(84) bytes of data.");

    let timeout_ms = 1000u64; // 1s wait budget per probe (kernel converts to ticks)
    let mut sent = 0usize;
    let mut received = 0usize;

    for seq in 1..=count {
        sent += 1;
        let r = sys::net_ping(ip, seq as u16, timeout_ms);
        if r >= 0 {
            received += 1;
            out("64 bytes from ");
            out(&ip_str(ip));
            out(": icmp_seq=");
            out(&u64_str(seq as u64));
            out(" ttl=64 time");
            if r == 0 {
                outln("<1 ms");
            } else {
                out("=");
                out(&u64_str(r as u64));
                outln(" ms");
            }
        } else if r == -4 {
            // EINTR
            outln("^C");
            break;
        } else if r == -11 {
            // EAGAIN -> timeout
            out("icmp_seq=");
            out(&u64_str(seq as u64));
            outln(" Request timed out.");
        } else {
            out("icmp_seq=");
            out(&u64_str(seq as u64));
            outln(" Destination unreachable.");
        }
    }

    let loss = if sent > 0 { (sent - received) * 100 / sent } else { 100 };
    outln("");
    out("--- ");
    sys::write(sys::STDOUT, host);
    outln(" ping statistics ---");
    out(&u64_str(sent as u64));
    out(" packets transmitted, ");
    out(&u64_str(received as u64));
    out(" received, ");
    out(&u64_str(loss as u64));
    outln("% packet loss");

    if received == 0 {
        1
    } else {
        0
    }
}
