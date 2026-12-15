//! `fw` — inspect and edit the kernel's inbound packet filter.
//! Ring-3 MikroOS network util.
//!
//!   fw                                    list rules (first match wins; default accept)
//!   fw add <accept|drop> [proto icmp|tcp|udp|any] [port N[-M]] [from IP[/LEN]] [at INDEX]
//!   fw del <index>
//!   fw flush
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
use util::{ip_str, out, outln, pad_right, u64_str};

fn usage() {
    outln("Usage: fw");
    outln("       fw add <accept|drop> [proto icmp|tcp|udp|any] [port N[-M]] [from IP[/LEN]] [at INDEX]");
    outln("       fw del <index>");
    outln("       fw flush");
    outln("Rules filter inbound IPv4; first match wins, no match = accept.");
}

fn proto_name(p: u8) -> &'static str {
    match p {
        0 => "any",
        1 => "icmp",
        6 => "tcp",
        17 => "udp",
        _ => "?",
    }
}

fn fail(rc: i64) -> i32 {
    let msg = match rc {
        -1 | -13 => "permission denied (needs NET_ADMIN)",
        -2 => "no such rule",
        -12 => "rule table full",
        _ => "invalid rule",
    };
    util::errln2("fw", msg);
    1
}

fn list() -> i32 {
    let mut rules = [sys::FwRule::default(); 64];
    let n = sys::fw_list(&mut rules);
    if n < 0 {
        util::errln2("fw", "cannot read rules (needs NET_DIAG)");
        return 1;
    }
    outln(&(pad_right("#", 4) + &pad_right("Action", 8) + &pad_right("Proto", 7)
        + &pad_right("Port", 13) + &pad_right("Source", 20) + "Hits"));
    for (i, r) in rules[..n as usize].iter().enumerate() {
        let port = if r.port_lo == 0 && r.port_hi == 0 {
            String::from("*")
        } else if r.port_lo == r.port_hi {
            u64_str(r.port_lo as u64)
        } else {
            u64_str(r.port_lo as u64) + "-" + &u64_str(r.port_hi as u64)
        };
        let src = if r.src_prefix == 0 {
            String::from("*")
        } else {
            ip_str(r.src) + "/" + &u64_str(r.src_prefix as u64)
        };
        out(&pad_right(&u64_str(i as u64), 4));
        out(&pad_right(if r.drop { "drop" } else { "accept" }, 8));
        out(&pad_right(proto_name(r.proto), 7));
        out(&pad_right(&port, 13));
        out(&pad_right(&src, 20));
        outln(&u64_str(r.hits));
    }
    out("default: accept   dropped total: ");
    outln(&u64_str(sys::fw_drops().max(0) as u64));
    0
}

fn add(args: &[&[u8]]) -> i32 {
    let mut rule = sys::FwRule::default();
    rule.drop = match args.first().copied() {
        Some(b"drop") | Some(b"deny") => true,
        Some(b"accept") | Some(b"allow") => false,
        _ => {
            usage();
            return 1;
        }
    };
    let mut at: Option<u8> = None;
    let mut i = 1;
    while i < args.len() {
        let v = match args.get(i + 1) {
            Some(v) => *v,
            None => {
                usage();
                return 1;
            }
        };
        match args[i] {
            b"proto" => {
                rule.proto = match v {
                    b"any" => 0,
                    b"icmp" => 1,
                    b"tcp" => 6,
                    b"udp" => 17,
                    _ => {
                        util::errln2("fw", "proto must be icmp, tcp, udp or any");
                        return 1;
                    }
                }
            }
            b"port" => {
                let (lo, hi) = match v.iter().position(|&c| c == b'-') {
                    Some(d) => (util::parse_usize(&v[..d]), util::parse_usize(&v[d + 1..])),
                    None => (util::parse_usize(v), util::parse_usize(v)),
                };
                match (lo, hi) {
                    (Some(l), Some(h)) if l >= 1 && l <= h && h <= 65535 => {
                        rule.port_lo = l as u16;
                        rule.port_hi = h as u16;
                    }
                    _ => {
                        util::errln2("fw", "bad port or range");
                        return 1;
                    }
                }
            }
            b"from" => {
                let (ip, len) = match v.iter().position(|&c| c == b'/') {
                    Some(s) => (util::parse_ip(&v[..s]), util::parse_usize(&v[s + 1..])),
                    None => (util::parse_ip(v), Some(32)),
                };
                match (ip, len) {
                    (Some(ip), Some(l)) if l <= 32 => {
                        rule.src = ip;
                        rule.src_prefix = l as u8;
                    }
                    _ => {
                        util::errln2("fw", "bad source address");
                        return 1;
                    }
                }
            }
            b"at" => match util::parse_usize(v) {
                Some(n) if n < 255 => at = Some(n as u8),
                _ => {
                    util::errln2("fw", "bad index");
                    return 1;
                }
            },
            _ => {
                usage();
                return 1;
            }
        }
        i += 2;
    }
    if (rule.port_lo != 0) && rule.proto != 6 && rule.proto != 17 {
        util::errln2("fw", "port needs proto tcp or udp");
        return 1;
    }
    let rc = sys::fw_add(&rule, at);
    if rc < 0 { fail(rc) } else { 0 }
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    match args.first().copied() {
        None | Some(b"list") => list(),
        Some(b"add") => add(&args[1..]),
        Some(b"del") | Some(b"delete") => match args.get(1).and_then(|v| util::parse_usize(v)) {
            Some(n) => {
                let rc = sys::fw_del(n as u64);
                if rc < 0 { fail(rc) } else { 0 }
            }
            None => {
                usage();
                1
            }
        },
        Some(b"flush") => {
            let rc = sys::fw_flush();
            if rc < 0 { fail(rc) } else { 0 }
        }
        Some(b"-h") | Some(b"--help") => {
            usage();
            0
        }
        _ => {
            usage();
            1
        }
    }
}
