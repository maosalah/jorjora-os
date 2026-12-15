//! `route` — show or modify the kernel IP routing table. Ring-3 MikroOS network util.
//!
//!   route                                   show the table
//!   route add <net>[/len] [netmask <m>] [gw <ip>] [dev <if>] [metric <n>]
//!   route add default gw <ip>
//!   route del <net>[/len] [netmask <m>]     (route del default)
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
use util::{ip_str, out, outln, u64_str};

fn pad(s: &str, width: usize) -> String {
    let mut o = String::from(s);
    while o.len() < width {
        o.push(' ');
    }
    o
}

fn usage() {
    outln("Usage: route");
    outln("       route add <net>[/len] [netmask <mask>] [gw <ip>] [dev <iface>] [metric <n>]");
    outln("       route add default gw <ip>");
    outln("       route del <net>[/len] [netmask <mask>]");
    outln("       route del default");
}

fn prefix_mask(len: usize) -> [u8; 4] {
    let m: u32 = if len == 0 { 0 } else { u32::MAX << (32 - len.min(32) as u32) };
    m.to_be_bytes()
}

/// Parse `default`, `a.b.c.d` or `a.b.c.d/len`. Returns (dest, mask if given).
fn parse_target(t: &[u8]) -> Option<([u8; 4], Option<[u8; 4]>)> {
    if t == b"default" {
        return Some(([0; 4], Some([0; 4])));
    }
    match t.iter().position(|&c| c == b'/') {
        Some(i) => {
            let ip = util::parse_ip(&t[..i])?;
            let len = util::parse_usize(&t[i + 1..])?;
            if len > 32 {
                return None;
            }
            Some((ip, Some(prefix_mask(len))))
        }
        None => Some((util::parse_ip(t)?, None)),
    }
}

/// `route add|del ...`. Returns the process exit code.
fn modify(args: &[&[u8]]) -> i32 {
    let add = args[0] == b"add";
    let (dest, mut mask) = match args.get(1).and_then(|t| parse_target(t)) {
        Some(v) => v,
        None => {
            usage();
            return 1;
        }
    };
    let mut r = sys::NetRoute::zeroed();
    let mut i = 2;
    while i < args.len() {
        let val = args.get(i + 1).copied();
        match (args[i], val) {
            (b"netmask", Some(v)) => match util::parse_ip(v) {
                Some(m) => mask = Some(m),
                None => {
                    util::errln2("route", "bad netmask");
                    return 1;
                }
            },
            (b"gw", Some(v)) => match util::parse_ip(v) {
                Some(g) => r.gateway = g,
                None => {
                    util::errln2("route", "bad gateway");
                    return 1;
                }
            },
            (b"dev", Some(v)) => {
                let n = v.len().min(r.iface.len() - 1);
                r.iface[..n].copy_from_slice(&v[..n]);
            }
            (b"metric", Some(v)) => r.metric = util::parse_usize(v).unwrap_or(0) as u32,
            _ => {
                usage();
                return 1;
            }
        }
        i += 2;
    }
    r.destination = dest;
    // No mask given for a bare address: a host route.
    r.netmask = mask.unwrap_or([255, 255, 255, 255]);
    let rc = if add { sys::net_route_add(&r) } else { sys::net_route_del(&r) };
    if rc >= 0 {
        return 0;
    }
    let msg = match rc {
        -1 | -13 => "permission denied (needs NET_ADMIN)",
        -2 => "no such route",
        -6 => "no such interface",
        -17 => "route already exists",
        -101 => "gateway is not on a directly connected network",
        -12 => "routing table full",
        _ => "invalid route",
    };
    util::errln2("route", msg);
    1
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    if let Some(&cmd) = args.first() {
        match cmd {
            b"add" | b"del" | b"delete" if args.len() >= 2 => {
                let mut a = args.clone();
                if a[0] == b"delete" {
                    a[0] = b"del";
                }
                return modify(&a);
            }
            b"-n" => {}
            _ => {
                usage();
                return if cmd == b"-h" || cmd == b"--help" { 0 } else { 1 };
            }
        }
    }
    let mut routes = [sys::NetRoute::zeroed(); 64];
    let n = sys::net_routes(&mut routes);
    if n < 0 {
        util::errln2("route", "failed to query routes");
        return 1;
    }

    outln("");
    outln("Kernel IP routing table");
    out(&pad("Destination", 18));
    out(&pad("Gateway", 18));
    out(&pad("Genmask", 18));
    out(&pad("Flags", 7));
    out(&pad("Metric", 8));
    outln("Iface");

    for r in &routes[..n as usize] {
        let dest = if r.destination == [0, 0, 0, 0] {
            String::from("default")
        } else {
            ip_str(r.destination)
        };
        let gw = if r.gateway == [0, 0, 0, 0] {
            String::from("*")
        } else {
            ip_str(r.gateway)
        };
        let mut flags = String::new();
        if r.flags & 0x01 != 0 {
            flags.push('U');
        }
        if r.flags & 0x02 != 0 {
            flags.push('G');
        }
        if r.flags & 0x04 != 0 {
            flags.push('H');
        }
        out(&pad(&dest, 18));
        out(&pad(&gw, 18));
        out(&pad(&ip_str(r.netmask), 18));
        out(&pad(&flags, 7));
        out(&pad(&u64_str(r.metric as u64), 8));
        sys::write(sys::STDOUT, r.iface_bytes());
        outln("");
    }
    outln("");
    0
}
