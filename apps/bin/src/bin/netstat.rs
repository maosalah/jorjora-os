//! `netstat` — TCP/UDP sockets (IPv4 + IPv6) with their states, interface
//! statistics and the routing table. Ring-3 MikroOS util.
//!
//!   netstat          sockets, interfaces, routes
//!   netstat -t / -u  TCP / UDP sockets only     -l  listening only
//!   netstat -i       interfaces                 -r  routing table
//!   netstat -s       protocol statistics (IP / ICMP / UDP / TCP counters)
//!   netstat -e       sockets with per-socket packet/byte/drop/retransmit counters
//!   netstat -x       AF_UNIX sockets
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

/// Left-pad/truncate `s` to `width` columns (space-padded on the right).
fn pad(s: &str, width: usize) -> String {
    let mut o = String::from(s);
    while o.len() < width {
        o.push(' ');
    }
    o
}

fn print_routes() {
    let mut routes = [sys::NetRoute::zeroed(); 16];
    let n = sys::net_routes(&mut routes);
    if n < 0 {
        return;
    }
    outln("Kernel IP routing table");
    out(&pad("Destination", 18));
    out(&pad("Gateway", 18));
    out(&pad("Genmask", 18));
    out(&pad("Flags", 7));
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
        let iface = r.iface_bytes();
        sys::write(sys::STDOUT, iface);
        outln("");
    }
}

fn ep_str(addr: &[u8; 16], family: u8, port: u16) -> String {
    let mut s = String::new();
    if family == 6 {
        let mut b = [0u8; 40];
        let n = sys::fmt_ipv6(addr, &mut b);
        let a = core::str::from_utf8(&b[..n]).unwrap_or("?");
        s.push_str(if a == "::" { "*" } else { a });
        s.push('.');
    } else {
        let ip = [addr[0], addr[1], addr[2], addr[3]];
        if ip == [0, 0, 0, 0] {
            s.push('*');
        } else {
            s.push_str(&ip_str(ip));
        }
        s.push(':');
    }
    if port == 0 {
        s.push('*');
    } else {
        s.push_str(&u64_str(port as u64));
    }
    s
}

fn print_sockets(tcp: bool, udp: bool, listening_only: bool, extended: bool) {
    let mut socks = [sys::NetSockInfo::zeroed(); 64];
    let n = sys::net_sockets(&mut socks);
    if n < 0 {
        outln("netstat: cannot read the socket table (need NET_DIAG)");
        return;
    }
    outln("Active Internet connections (servers and established)");
    out(&pad("Proto", 7));
    out(&pad("Recv-Q", 8));
    out(&pad("Send-Q", 8));
    out(&pad("Local Address", 26));
    out(&pad("Foreign Address", 26));
    out(&pad("State", 13));
    if extended {
        out(&pad("PID", 8));
        outln("RX pkts/bytes  TX pkts/bytes  drops  retrans");
    } else {
        outln("PID");
    }
    let mut counters = [sys::NetSockStats::zeroed(); 64];
    let nc = if extended { sys::net_sock_stats(&mut counters).max(0) as usize } else { 0 };
    for s in &socks[..n as usize] {
        if s.family == 1 {
            continue; // AF_UNIX: see -x
        }
        let is_tcp = s.proto == 6;
        if (is_tcp && !tcp) || (!is_tcp && !udp) {
            continue;
        }
        if listening_only && !(s.state == sys::TCP_LISTEN || (!is_tcp && s.remote_port == 0)) {
            continue;
        }
        let mut proto = String::from(if is_tcp { "tcp" } else { "udp" });
        if s.family == 6 {
            proto.push('6');
        }
        out(&pad(&proto, 7));
        out(&pad(&u64_str(s.rx_queued as u64), 8));
        out(&pad(&u64_str(s.tx_queued as u64), 8));
        out(&pad(&ep_str(&s.local_addr, s.family, s.local_port), 26));
        out(&pad(&ep_str(&s.remote_addr, s.family, s.remote_port), 26));
        let state = if is_tcp {
            sys::tcp_state_name(s.state)
        } else if s.remote_port != 0 {
            "ESTABLISHED"
        } else {
            ""
        };
        out(&pad(state, 13));
        if s.pid != 0 {
            out(&u64_str(s.pid as u64));
        } else if s.flags & 1 != 0 {
            out("- (closing)");
        } else if s.flags & 2 != 0 {
            out("- (accept queue)");
        } else {
            out("-");
        }
        if extended {
            if let Some(c) = counters[..nc].iter().find(|c| c.id == s.id) {
                let pidw = if s.pid != 0 { u64_str(s.pid as u64).len() } else { 1 };
                for _ in pidw..8 {
                    out(" ");
                }
                let mut f = String::new();
                f.push_str(&u64_str(c.rx_packets));
                f.push('/');
                f.push_str(&u64_str(c.rx_bytes));
                out(&pad(&f, 15));
                let mut f = String::new();
                f.push_str(&u64_str(c.tx_packets));
                f.push('/');
                f.push_str(&u64_str(c.tx_bytes));
                out(&pad(&f, 15));
                out(&pad(&u64_str(c.drops), 7));
                out(&u64_str(c.retrans));
            }
        }
        outln("");
    }
}

fn print_unix() {
    let mut socks = [sys::NetSockInfo::zeroed(); 64];
    let n = sys::net_sockets(&mut socks);
    if n < 0 {
        outln("netstat: cannot read the socket table (need NET_DIAG)");
        return;
    }
    outln("Active UNIX domain sockets");
    out(&pad("Type", 8));
    out(&pad("State", 12));
    out(&pad("Recv-Q", 8));
    out(&pad("PID", 8));
    outln("Path");
    for s in &socks[..n as usize] {
        if s.family != 1 {
            continue;
        }
        out(&pad(if s.flags & 4 != 0 { "DGRAM" } else { "STREAM" }, 8));
        out(&pad(
            match s.state {
                1 => "LISTENING",
                4 => "CONNECTED",
                _ => "",
            },
            12,
        ));
        out(&pad(&u64_str(s.rx_queued as u64), 8));
        out(&pad(&if s.pid != 0 { u64_str(s.pid as u64) } else { String::from("-") }, 8));
        let len = s.local_addr.iter().position(|&b| b == 0).unwrap_or(16);
        let p = &s.local_addr[..len];
        if p.first().map_or(false, |&b| b < 0x20) {
            outln("");
        } else {
            sys::write(sys::STDOUT, p);
            outln("");
        }
    }
}

fn print_stats() {
    let mut v = [0u64; sys::NET_STAT_COUNT];
    let n = sys::net_proto_stats(&mut v);
    if n < 0 {
        outln("netstat: cannot read protocol statistics (need NET_DIAG)");
        return;
    }
    let mut section = "";
    for (i, name) in sys::NET_STAT_NAMES.iter().enumerate().take(n as usize) {
        let (sec, field) = name.split_once('.').unwrap_or(("", name));
        if sec != section {
            section = sec;
            out(sec);
            outln(":");
        }
        out("    ");
        out(&pad(field, 20));
        outln(&u64_str(v[i]));
    }
}

fn print_ifaces() {
    let mut ifaces = [sys::NetIface::zeroed(); 8];
    let n = sys::net_ifaces(&mut ifaces);
    if n < 0 {
        return;
    }
    outln("Kernel Interface table");
    out(&pad("Iface", 8));
    out(&pad("MTU", 8));
    out(&pad("RX-OK", 12));
    out(&pad("TX-OK", 12));
    outln("State");
    for iface in &ifaces[..n as usize] {
        let name = iface.name_bytes();
        let mut nm = String::new();
        for &b in name {
            nm.push(b as char);
        }
        out(&pad(&nm, 8));
        out(&pad(&u64_str(iface.mtu as u64), 8));
        out(&pad(&u64_str(iface.rx_packets), 12));
        out(&pad(&u64_str(iface.tx_packets), 12));
        outln(if iface.is_up() { "UP" } else { "DOWN" });
    }
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    let has = |f: &[u8]| args.iter().any(|a| *a == f);
    let route_only = has(b"-r") || has(b"--route");
    let iface_only = has(b"-i") || has(b"--interfaces");
    let tcp = has(b"-t") || has(b"--tcp");
    let udp = has(b"-u") || has(b"--udp");
    let listening = has(b"-l") || has(b"--listening");
    let extended = has(b"-e") || has(b"--extend");

    outln("");
    if has(b"-s") || has(b"--statistics") {
        print_stats();
    } else if has(b"-x") || has(b"--unix") {
        print_unix();
    } else if route_only {
        print_routes();
    } else if iface_only {
        print_ifaces();
    } else if tcp || udp || listening || extended {
        print_sockets(tcp || !udp, udp || !tcp, listening, extended);
    } else {
        print_sockets(true, true, false, extended);
        outln("");
        print_ifaces();
        outln("");
        print_routes();
    }
    outln("");
    0
}
