//! `traceroute` — print the route to a host. Ring-3 MikroOS network util.
//!
//!   traceroute [-m max_ttl] [-q queries] [-w wait_ms] [-p base_port] <host>
//!
//! Classic UDP probes: for TTL 1, 2, … send `queries` datagrams to
//! base_port + n (default 33434+) with `IP_TTL` set. A router where the TTL
//! runs out answers ICMP time exceeded (the socket's receive fails with
//! EHOSTUNREACH); the destination answers port unreachable (ECONNREFUSED). The
//! answering address, ICMP type and code come from `IP_RECVERR`. Stops at the
//! destination or after max_ttl hops. Flags after the time: !H host, !N
//! network, !P protocol unreachable, !X administratively prohibited.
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
    util::err("usage: traceroute [-m max_ttl] [-q queries] [-w wait_ms] [-p port] <host>\r\n");
}

fn interrupted() -> bool {
    sys::sig_pending() & ((1 << sys::SIGINT) | (1 << sys::SIGTERM) | (1 << sys::SIGHUP)) != 0
}

/// One probe: Some((responder, icmp type, icmp code, rtt ms)) or None (timeout).
fn probe(dst: [u8; 4], port: u16, ttl: u8, wait_ms: u64) -> Result<Option<([u8; 4], u8, u8, u64)>, i64> {
    let fd = sys::socket(sys::AF_INET, sys::SOCK_DGRAM, 0);
    if fd < 0 {
        return Err(fd);
    }
    sys::sock_setopt(fd, sys::IPPROTO_IP, sys::IP_TTL, ttl as u64);
    sys::sock_set_recv_timeout(fd, wait_ms);
    let to = sys::SockAddr::v4(dst, port);
    let payload = [0x40u8; 32];
    let t0 = sys::vdso_uptime_ms();
    let r = sys::sock_sendto(fd, &payload, 0, &to);
    if r < 0 {
        sys::close(fd);
        return Err(r);
    }
    let mut buf = [0u8; 64];
    let r = sys::sock_recvfrom(fd, &mut buf, 0, None);
    let rtt = (sys::vdso_uptime_ms() - t0).max(0) as u64;
    let res = if r == -113 || r == -111 {
        // ICMP error: who sent it, and what.
        let e = sys::sock_getopt(fd, sys::IPPROTO_IP, sys::IP_RECVERR);
        if e > 0 && e & (1 << 48) != 0 {
            let src = sys::ipv4_unpack((e as u64) & 0xffff_ffff);
            Ok(Some((src, ((e >> 32) & 0xff) as u8, ((e >> 40) & 0xff) as u8, rtt)))
        } else {
            Ok(Some((dst, if r == -111 { 3 } else { 11 }, if r == -111 { 3 } else { 0 }, rtt)))
        }
    } else if r >= 0 {
        // A UDP answer from the destination itself.
        Ok(Some((dst, 3, 3, rtt)))
    } else if r == -11 {
        Ok(None)
    } else {
        Err(r)
    };
    sys::close(fd);
    res
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    let mut max_ttl: u64 = 30;
    let mut queries: u64 = 3;
    let mut wait_ms: u64 = 3000;
    let mut base_port: u64 = 33434;
    let mut host: Option<&[u8]> = None;
    let mut i = 0;
    while i < args.len() {
        let num = |i: usize| args.get(i).and_then(|s| util::parse_usize(s)).map(|v| v as u64);
        match args[i] {
            b"-m" => {
                i += 1;
                max_ttl = num(i).unwrap_or(30).clamp(1, 255);
            }
            b"-q" => {
                i += 1;
                queries = num(i).unwrap_or(3).clamp(1, 10);
            }
            b"-w" => {
                i += 1;
                wait_ms = num(i).unwrap_or(3000).clamp(100, 60_000);
            }
            b"-p" => {
                i += 1;
                base_port = num(i).unwrap_or(33434).clamp(1, 65000);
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
    let host_c = util::cstr(host);
    let Some(dst) = sys::net_resolve(&host_c) else {
        util::err("traceroute: ");
        sys::write(sys::STDERR, host);
        sys::write(sys::STDERR, b": Name or service not known\r\n");
        return 1;
    };
    out("traceroute to ");
    sys::write(sys::STDOUT, host);
    out(" (");
    out(&ip_str(dst));
    out("), ");
    out(&u64_str(max_ttl));
    outln(" hops max, 60 byte packets");

    let mut seq: u64 = 0;
    for ttl in 1..=max_ttl {
        out(if ttl < 10 { " " } else { "" });
        out(&u64_str(ttl));
        let mut last: Option<[u8; 4]> = None;
        let mut reached = false;
        for _ in 0..queries {
            if interrupted() {
                outln("");
                return 130;
            }
            let port = (base_port + seq) as u16;
            seq += 1;
            match probe(dst, port, ttl as u8, wait_ms) {
                Ok(Some((from, t, code, rtt))) => {
                    if last != Some(from) {
                        out("  ");
                        out(&ip_str(from));
                        last = Some(from);
                    }
                    out("  ");
                    out(&u64_str(rtt));
                    out(" ms");
                    if t == 3 {
                        reached = true;
                        match code {
                            3 => {}
                            0 => out(" !N"),
                            1 => out(" !H"),
                            2 => out(" !P"),
                            9 | 10 | 13 => out(" !X"),
                            _ => out(" !"),
                        }
                    }
                }
                Ok(None) => out("  *"),
                Err(e) => {
                    outln("");
                    util::err("traceroute: send failed (");
                    if e == -101 {
                        util::err("network unreachable)\r\n");
                    } else {
                        util::err("errno ");
                        util::err(&u64_str((-e) as u64));
                        util::err(")\r\n");
                    }
                    return 1;
                }
            }
        }
        outln("");
        if reached {
            return 0;
        }
    }
    0
}
