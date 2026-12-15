//! `nslookup` — resolve a hostname to its IPv4 (A) and IPv6 (AAAA) addresses.
//! Ring-3 MikroOS util. `-type=A` / `-type=AAAA` restricts the query.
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

use util::{ip_str, out, outln};

fn ip6(a: &[u8; 16]) -> alloc::string::String {
    let mut b = [0u8; 40];
    let n = sys::fmt_ipv6(a, &mut b);
    alloc::string::String::from(core::str::from_utf8(&b[..n]).unwrap_or("?"))
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    let mut want_a = true;
    let mut want_aaaa = true;
    let mut target: Option<&[u8]> = None;
    for a in args.iter() {
        let lower: alloc::vec::Vec<u8> = a.iter().map(|c| c.to_ascii_lowercase()).collect();
        match lower.as_slice() {
            b"-type=a" | b"-q=a" => want_aaaa = false,
            b"-type=aaaa" | b"-q=aaaa" => want_a = false,
            _ => target = Some(*a),
        }
    }
    let Some(target) = target else {
        outln("Usage: nslookup [-type=A|AAAA] <hostname>");
        return 1;
    };
    let target_c = util::cstr(target);
    let v4 = if want_a {
        let mut sa = sys::SockAddr::zeroed();
        if sys::resolve_addr(&target_c, sys::AF_INET, &mut sa) >= 0 { Some(sa.ip4()) } else { None }
    } else {
        None
    };
    let v6 = if want_aaaa {
        let mut sa = sys::SockAddr::zeroed();
        if sys::resolve_addr(&target_c, sys::AF_INET6, &mut sa) >= 0 { Some(sa.addr) } else { None }
    } else {
        None
    };
    if v4.is_none() && v6.is_none() {
        util::err("nslookup: ");
        sys::write(sys::STDERR, target);
        sys::write(sys::STDERR, b": NXDOMAIN / no address records\r\n");
        return 1;
    }
    outln("Non-authoritative answer:");
    out("Name:    ");
    sys::write(sys::STDOUT, target);
    outln("");
    if let Some(ip) = v4 {
        out("Address: ");
        outln(&ip_str(ip));
    }
    if let Some(a) = v6 {
        out("Address: ");
        outln(&ip6(&a));
    }
    0
}
