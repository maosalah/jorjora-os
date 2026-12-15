//! `ifconfig` — show and configure network interfaces. Ring-3 MikroOS util.
//!
//!   ifconfig [iface]                         show
//!   ifconfig eth0 up | down                  link state
//!   ifconfig eth0 dhcp                       (re)acquire a DHCP lease, DHCP mode
//!   ifconfig eth0 renew                      DHCP renew (mode unchanged)
//!   ifconfig eth0 <ip> [netmask <m>] [gw <g>] [dns <d>]   static IPv4
//!   ifconfig [eth0] dns <d>                  DNS server only
//!
//! Configuration changes are persisted (add `-n` / `--no-save` to apply for
//! this boot only) to the `net_*` keys of /etc/system/desktop.conf — the same
//! keys the Settings app's Network panel writes, re-applied at every boot by
//! the desktop shell (net_static=1 → static, 0 → DHCP).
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

use util::{ip_str, mac_str, out, outln, u64_str};

fn ip6(a: &[u8; 16]) -> alloc::string::String {
    let mut b = [0u8; 40];
    let n = sys::fmt_ipv6(a, &mut b);
    alloc::string::String::from(core::str::from_utf8(&b[..n]).unwrap_or("?"))
}

/// IPv6 lines for `name` (addresses with scope; for eth0 also the RA router
/// and DNS servers).
fn print_inet6(name: &[u8]) {
    let mut recs = [sys::NetAddr6::zeroed(); 16];
    let n = sys::net_addrs6(&mut recs);
    if n <= 0 {
        return;
    }
    for r in &recs[..n as usize] {
        if r.iface_bytes() != name {
            continue;
        }
        if r.flags & (sys::ADDR6_F_ROUTER | sys::ADDR6_F_DNS) != 0 {
            continue;
        }
        out("        inet6 ");
        out(&ip6(&r.addr));
        out("  prefixlen ");
        out(&u64_str(r.prefix_len as u64));
        out(match r.scope {
            sys::ADDR6_SCOPE_HOST => "  scopeid 0x10<host>",
            sys::ADDR6_SCOPE_LINK => "  scopeid 0x20<link>",
            _ => "  scopeid 0x0<global>",
        });
        if r.flags & sys::ADDR6_F_AUTOCONF != 0 {
            out("  autoconf valid ");
            if r.valid_secs == u32::MAX {
                out("forever");
            } else {
                out(&u64_str(r.valid_secs as u64));
                out("s");
            }
        }
        outln("");
    }
    for r in &recs[..n as usize] {
        if r.iface_bytes() != name {
            continue;
        }
        if r.flags & sys::ADDR6_F_ROUTER != 0 {
            out("        inet6 gateway ");
            out(&ip6(&r.addr));
            outln("  (router advertisement)");
        } else if r.flags & sys::ADDR6_F_DNS != 0 {
            out("        inet6 dns ");
            outln(&ip6(&r.addr));
        }
    }
}

fn print_iface(iface: &sys::NetIface) {
    let name = iface.name_bytes();
    let flags = if iface.is_up() {
        "UP,BROADCAST,RUNNING"
    } else {
        "BROADCAST"
    };
    sys::write(sys::STDOUT, name);
    out(": flags=<");
    out(flags);
    out(">  mtu ");
    outln(&u64_str(iface.mtu as u64));

    out("        inet ");
    out(&ip_str(iface.ip));
    out("  netmask ");
    outln(&ip_str(iface.netmask));

    if iface.gateway != [0, 0, 0, 0] {
        out("        gateway ");
        outln(&ip_str(iface.gateway));
    }

    print_inet6(iface.name_bytes());

    out("        ether ");
    outln(&mac_str(iface.mac));

    out("        RX packets ");
    out(&u64_str(iface.rx_packets));
    out("  bytes ");
    outln(&u64_str(iface.rx_bytes));

    out("        TX packets ");
    out(&u64_str(iface.tx_packets));
    out("  bytes ");
    outln(&u64_str(iface.tx_bytes));
    outln("");
}

/// Handle a `up`/`down`/`renew`/`dhcp` verb. Returns Some(exit_code) if
/// `args` contained one (the kernel acts on eth0). `ifconfig eth0 up` and the
/// bare `ifconfig up` both work.
fn link_verb(args: &[&[u8]], save: bool) -> Option<i32> {
    let verb: &[u8] = *args
        .iter()
        .find(|a| ***a == *b"up" || ***a == *b"down" || ***a == *b"renew" || ***a == *b"dhcp")?;
    let op = if verb == b"down" {
        0
    } else if verb == b"up" {
        1
    } else {
        2 // renew / dhcp
    };
    let r = sys::net_ifctl(op);
    if r < 0 {
        util::errln2("ifconfig", "permission denied (need NET_ADMIN)");
        return Some(1);
    }
    out("eth0 ");
    outln(match op {
        0 => "down",
        1 => "up",
        _ if r == 1 => "DHCP lease acquired",
        _ => "DHCP failed",
    });
    if verb == b"dhcp" && r == 1 && save {
        persist();
    }
    Some(if op == 2 && r != 1 { 1 } else { 0 })
}

fn persist() {
    if sys::net_save_config() < 0 {
        util::errln2("ifconfig", "warning: could not save /etc/system/desktop.conf (applied for this boot only)");
    } else {
        outln("saved to /etc/system/desktop.conf");
    }
}

fn bad_ip(what: &str) -> i32 {
    util::err("ifconfig: invalid ");
    util::err(what);
    util::err("\r\n");
    1
}

fn in_subnet(a: [u8; 4], b: [u8; 4], m: [u8; 4]) -> bool {
    (0..4).all(|i| a[i] & m[i] == b[i] & m[i])
}

/// `ifconfig [eth0] dns <ip>` and `ifconfig eth0 <ip> [netmask m] [gw g]
/// [dns d]`. Returns None if `args` is not a configuration command.
fn configure(args: &[&[u8]], save: bool) -> Option<i32> {
    let mut a = args;
    if a.first().map_or(false, |x| *x == b"eth0") {
        a = &a[1..];
    }
    if a.is_empty() {
        return None;
    }
    // DNS only.
    if a[0] == b"dns" {
        let Some(d) = a.get(1).and_then(|x| util::parse_ip(x)) else { return Some(bad_ip("DNS server")) };
        let r = sys::net_set_dns(d);
        if r < 0 {
            util::errln2("ifconfig", "permission denied (need NET_ADMIN)");
            return Some(1);
        }
        if r == 0 {
            return Some(bad_ip("DNS server"));
        }
        out("eth0 dns ");
        outln(&ip_str(d));
        if save {
            persist();
        }
        return Some(0);
    }
    let ip = util::parse_ip(a[0])?;
    let mut cur = sys::NetConfig::default();
    if sys::net_get_config(&mut cur) < 0 {
        util::errln2("ifconfig", "permission denied (need NET_ADMIN)");
        return Some(1);
    }
    let mut mask = cur.netmask;
    let mut gw: Option<[u8; 4]> = None;
    let mut dns = cur.dns;
    let mut i = 1;
    while i < a.len() {
        let v = a.get(i + 1).and_then(|x| util::parse_ip(x));
        match a[i] {
            b"netmask" => mask = match v { Some(m) => m, None => return Some(bad_ip("netmask")) },
            b"gw" | b"gateway" => gw = match v { Some(g) => Some(g), None => return Some(bad_ip("gateway")) },
            b"dns" => dns = match v { Some(d) => d, None => return Some(bad_ip("DNS server")) },
            _ => {
                util::errln2("ifconfig", "usage: ifconfig eth0 <ip> [netmask <m>] [gw <g>] [dns <d>]");
                return Some(1);
            }
        }
        i += 2;
    }
    // Keep the old gateway only if it is still on the new subnet.
    let gw = gw.unwrap_or(if in_subnet(cur.gateway, ip, mask) { cur.gateway } else { [0; 4] });
    if dns == [0; 4] {
        dns = gw;
    }
    let cfg = sys::NetConfig { ip, netmask: mask, gateway: gw, dns, dhcp: 0 };
    let r = sys::net_set_config(&cfg);
    if r < 0 {
        util::errln2("ifconfig", "permission denied (need NET_ADMIN)");
        return Some(1);
    }
    if r == 0 {
        util::errln2("ifconfig", "configuration rejected (address/netmask/gateway/DNS invalid)");
        return Some(1);
    }
    out("eth0 inet ");
    out(&ip_str(ip));
    out(" netmask ");
    out(&ip_str(mask));
    out(" gateway ");
    out(&ip_str(gw));
    out(" dns ");
    outln(&ip_str(dns));
    if save {
        persist();
    }
    Some(0)
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let all = util::argv_rest(argc, argv);
    let save = !all.iter().any(|a| *a == b"-n" || *a == b"--no-save");
    let args: alloc::vec::Vec<&[u8]> = all.into_iter().filter(|a| *a != b"-n" && *a != b"--no-save").collect();

    if args.iter().any(|a| *a == b"-h" || *a == b"--help") {
        outln("usage: ifconfig [iface]");
        outln("       ifconfig eth0 up|down|dhcp|renew");
        outln("       ifconfig eth0 <ip> [netmask <m>] [gw <g>] [dns <d>] [-n]");
        outln("       ifconfig [eth0] dns <ip> [-n]");
        return 0;
    }
    if let Some(code) = link_verb(&args, save) {
        return code;
    }
    if let Some(code) = configure(&args, save) {
        return code;
    }

    let mut ifaces = [sys::NetIface::zeroed(); 8];
    let n = sys::net_ifaces(&mut ifaces);
    if n < 0 {
        util::errln2("ifconfig", "failed to query interfaces");
        return 1;
    }
    let n = n as usize;

    outln("");
    if args.is_empty() {
        for iface in &ifaces[..n] {
            print_iface(iface);
        }
        return 0;
    }

    // Single named interface.
    let want = args[0];
    for iface in &ifaces[..n] {
        if iface.name_bytes() == want {
            print_iface(iface);
            return 0;
        }
    }
    util::err("ifconfig: ");
    sys::write(sys::STDERR, want);
    sys::write(sys::STDERR, b": no such interface\r\n");
    1
}
