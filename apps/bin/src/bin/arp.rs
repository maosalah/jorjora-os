//! `arp` — show the ARP cache. Ring-3 MikroOS network util.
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
use util::{ip_str, mac_str, out, outln};

fn pad(s: &str, width: usize) -> String {
    let mut o = String::from(s);
    while o.len() < width {
        o.push(' ');
    }
    o
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut entries = [sys::NetArp::zeroed(); 32];
    let n = sys::net_arp(&mut entries);
    if n < 0 {
        util::errln2("arp", "failed to query ARP cache");
        return 1;
    }

    outln("");
    out(&pad("Address", 21));
    out(&pad("HWtype", 8));
    out(&pad("HWaddress", 20));
    outln("Flags Iface");

    if n == 0 {
        outln("(arp cache empty)");
    }
    for e in &entries[..n as usize] {
        out(&pad(&ip_str(e.ip), 21));
        out(&pad("ether", 8));
        out(&pad(&mac_str(e.mac), 20));
        outln("C     eth0");
    }
    outln("");
    0
}
