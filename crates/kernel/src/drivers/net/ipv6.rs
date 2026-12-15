//! IPv6 (RFC 8200), ICMPv6 (RFC 4443), Neighbor Discovery (RFC 4861) and
//! stateless address autoconfiguration (RFC 4862).
//!
//! eth0 gets a link-local address from its MAC (modified EUI-64) as soon as the
//! NIC is up, sends Router Solicitations, and from the first Router
//! Advertisement learns the default router, the on-link prefixes, RDNSS DNS
//! servers and a SLAAC global address (prefix + EUI-64). Under QEMU user
//! networking with `ipv6=on` that is fec0::/64, router fe80::2, DNS fec0::3.
//! `lo` carries ::1. Neighbor resolution uses NS/NA with solicited-node
//! multicast; frames waiting for a neighbor are parked in the shared
//! neighbor-wait queue (`network::neigh_park`) and flushed by the NA.
//! Not implemented: DAD, MLD reports, extension headers beyond skipping
//! hop-by-hop / routing / destination options (fragments are dropped), PMTUD,
//! privacy addresses, router preference / route information options.

use alloc::vec::Vec;
use spin::Mutex;

use super::{
    firewall_accept6, get_ticks, icmp_reply_allowed, ip_send, l4_checksum, mailbox_put, neigh_resolved,
    nic_tx, rtl8139_up, udp_deliver, IpAddr, Ipv6Address, MacAddress,
};

pub const NH_TCP: u8 = 6;
pub const NH_UDP: u8 = 17;
pub const NH_ICMPV6: u8 = 58;
pub const ETHERTYPE_IPV6: u16 = 0x86DD;

const ICMP6_ECHO_REQUEST: u8 = 128;
const ICMP6_ECHO_REPLY: u8 = 129;
const ND_ROUTER_SOLICIT: u8 = 133;
const ND_ROUTER_ADVERT: u8 = 134;
const ND_NEIGHBOR_SOLICIT: u8 = 135;
const ND_NEIGHBOR_ADVERT: u8 = 136;

const NEIGH_CAP: usize = 32;
const RS_MAX: u8 = 3;

pub struct Addr6 {
    pub iface: &'static str,
    pub addr: Ipv6Address,
    pub prefix_len: u8,
    pub autoconf: bool,
    /// Tick at which the address expires (0 = never).
    pub valid_until: u64,
}

struct Prefix6 {
    prefix: Ipv6Address,
    len: u8,
    valid_until: u64,
}

#[derive(Clone, Copy)]
pub struct Router6 {
    pub addr: Ipv6Address,
    pub mac: MacAddress,
    pub until: u64,
}

struct Neigh6 {
    addr: Ipv6Address,
    mac: MacAddress,
    ts: u64,
}

struct Ip6State {
    mac: MacAddress,
    eth_up: bool,
    addrs: Vec<Addr6>,
    prefixes: Vec<Prefix6>,
    router: Option<Router6>,
    neigh: Vec<Neigh6>,
    /// Outstanding neighbor solicitations: (target, tick sent).
    ns_pending: Vec<(Ipv6Address, u64)>,
    dns: Vec<(Ipv6Address, u64)>,
    rs_count: u8,
    rs_last: u64,
    last_timer: u64,
}

static IP6: Mutex<Ip6State> = Mutex::new(Ip6State {
    mac: MacAddress([0; 6]),
    eth_up: false,
    addrs: Vec::new(),
    prefixes: Vec::new(),
    router: None,
    neigh: Vec::new(),
    ns_pending: Vec::new(),
    dns: Vec::new(),
    rs_count: 0,
    rs_last: 0,
    last_timer: 0,
});

fn secs(s: u64) -> u64 {
    crate::kernel::interrupts::ms_to_ticks(s.saturating_mul(1000)).max(1)
}

fn expired(until: u64, now: u64) -> bool {
    until != 0 && now.wrapping_sub(until) < (1 << 62)
}

/// Lifetime (seconds, 0xffffffff = infinite) → expiry tick (0 = never).
fn until_from(now: u64, lifetime: u32) -> u64 {
    if lifetime == u32::MAX {
        0
    } else {
        now.wrapping_add(secs(lifetime as u64)).max(1)
    }
}

/// Modified EUI-64 interface identifier (RFC 4291 App. A).
pub fn eui64(mac: MacAddress) -> [u8; 8] {
    let m = mac.0;
    [m[0] ^ 0x02, m[1], m[2], 0xff, 0xfe, m[3], m[4], m[5]]
}

pub fn link_local(mac: MacAddress) -> Ipv6Address {
    let mut a = [0u8; 16];
    a[0] = 0xfe;
    a[1] = 0x80;
    a[8..].copy_from_slice(&eui64(mac));
    Ipv6Address(a)
}

/// Ethernet multicast MAC for an IPv6 multicast group (33:33 + low 32 bits).
pub fn multicast_mac(a: Ipv6Address) -> MacAddress {
    MacAddress([0x33, 0x33, a.0[12], a.0[13], a.0[14], a.0[15]])
}

/// Solicited-node multicast address ff02::1:ffXX:XXXX of `a`.
pub fn solicited_node(a: Ipv6Address) -> Ipv6Address {
    let mut m = [0u8; 16];
    m[0] = 0xff;
    m[1] = 0x02;
    m[11] = 0x01;
    m[12] = 0xff;
    m[13..].copy_from_slice(&a.0[13..]);
    Ipv6Address(m)
}

const ALL_NODES: Ipv6Address = Ipv6Address([0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
const ALL_ROUTERS: Ipv6Address = Ipv6Address([0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);

/// Configure `lo` (::1). Called from `network::init`.
pub fn init_lo() {
    let mut st = IP6.lock();
    if !st.addrs.iter().any(|a| a.addr == Ipv6Address::LOOPBACK) {
        st.addrs.push(Addr6 { iface: "lo", addr: Ipv6Address::LOOPBACK, prefix_len: 128, autoconf: false, valid_until: 0 });
    }
}

/// eth0 is up with hardware address `mac`: assign the link-local address and
/// start router discovery.
pub fn init_eth(mac: MacAddress) {
    let ll = link_local(mac);
    {
        let mut st = IP6.lock();
        st.mac = mac;
        st.eth_up = true;
        st.addrs.retain(|a| a.iface != "eth0" || a.autoconf);
        st.addrs.push(Addr6 { iface: "eth0", addr: ll, prefix_len: 64, autoconf: false, valid_until: 0 });
        st.rs_count = 0;
        st.rs_last = 0;
    }
    crate::serial_println!("[ipv6] eth0 link-local {}/64", ll.to_string());
    send_rs();
}

/// Is `a` one of this host's IPv6 addresses (including ::1)?
pub fn is_local6(a: Ipv6Address) -> bool {
    if a == Ipv6Address::LOOPBACK {
        return true;
    }
    IP6.lock().addrs.iter().any(|x| x.addr == a)
}

/// Destination addresses we receive: our unicast addresses, all-nodes, and
/// the solicited-node groups of our addresses.
fn accept_dst(a: Ipv6Address) -> bool {
    if a == ALL_NODES || is_local6(a) {
        return true;
    }
    if a.0[..13] == solicited_node(Ipv6Address::UNSPECIFIED).0[..13] {
        return IP6.lock().addrs.iter().any(|x| x.addr.0[13..] == a.0[13..]);
    }
    false
}

fn ll_addr(st: &Ip6State) -> Option<Ipv6Address> {
    st.addrs.iter().find(|a| a.iface == "eth0" && a.addr.is_link_local()).map(|a| a.addr)
}

fn global_addr(st: &Ip6State) -> Option<Ipv6Address> {
    st.addrs.iter().find(|a| a.iface == "eth0" && !a.addr.is_link_local()).map(|a| a.addr)
}

/// Source address selection (RFC 6724, simplified): ::1 for loopback, the
/// destination itself if it is ours, link-local for link-scope destinations,
/// else a global (SLAAC) address.
pub fn select_src(dst: Ipv6Address) -> Option<Ipv6Address> {
    if dst == Ipv6Address::LOOPBACK {
        return Some(dst);
    }
    let st = IP6.lock();
    if st.addrs.iter().any(|a| a.addr == dst) {
        return Some(dst);
    }
    if dst.is_link_local() || (dst.is_multicast() && dst.0[1] & 0x0f <= 2) {
        return ll_addr(&st);
    }
    global_addr(&st)
}

pub struct Route6 {
    pub local: bool,
    pub next_hop: Ipv6Address,
    pub src_mac: MacAddress,
}

/// Next hop for `dst`: local delivery, on-link (link-local, multicast, or an
/// RA on-link prefix), else the default router.
pub fn route6(dst: Ipv6Address) -> Option<Route6> {
    let st = IP6.lock();
    let mac = st.mac;
    if dst == Ipv6Address::LOOPBACK || st.addrs.iter().any(|a| a.addr == dst) {
        return Some(Route6 { local: true, next_hop: dst, src_mac: mac });
    }
    if !st.eth_up {
        return None;
    }
    if dst.is_link_local() || dst.is_multicast() {
        return Some(Route6 { local: false, next_hop: dst, src_mac: mac });
    }
    let onlink = st.prefixes.iter().any(|p| prefix_match(dst, p.prefix, p.len));
    if onlink {
        return Some(Route6 { local: false, next_hop: dst, src_mac: mac });
    }
    st.router.map(|r| Route6 { local: false, next_hop: r.addr, src_mac: mac })
}

fn prefix_match(a: Ipv6Address, p: Ipv6Address, len: u8) -> bool {
    let full = (len / 8) as usize;
    if a.0[..full] != p.0[..full] {
        return false;
    }
    let rem = len % 8;
    if rem == 0 {
        return true;
    }
    let m = 0xffu8 << (8 - rem);
    a.0[full] & m == p.0[full] & m
}

pub fn neigh_lookup(a: Ipv6Address) -> Option<MacAddress> {
    if a.is_multicast() {
        return Some(multicast_mac(a));
    }
    let st = IP6.lock();
    if let Some(r) = st.router {
        if r.addr == a {
            return Some(r.mac);
        }
    }
    st.neigh.iter().find(|n| n.addr == a).map(|n| n.mac)
}

fn neigh_add(st: &mut Ip6State, a: Ipv6Address, mac: MacAddress, now: u64) {
    if let Some(n) = st.neigh.iter_mut().find(|n| n.addr == a) {
        n.mac = mac;
        n.ts = now;
        return;
    }
    if st.neigh.len() >= NEIGH_CAP {
        if let Some(i) = (0..st.neigh.len()).min_by_key(|&i| st.neigh[i].ts) {
            st.neigh.remove(i);
        }
    }
    st.neigh.push(Neigh6 { addr: a, mac, ts: now });
}

/// Neighbor cache snapshot (for diagnostics).
pub fn neigh_entries() -> Vec<(Ipv6Address, MacAddress)> {
    IP6.lock().neigh.iter().map(|n| (n.addr, n.mac)).collect()
}

/// IPv6 header + payload.
pub fn build_packet(src: Ipv6Address, dst: Ipv6Address, nh: u8, hop: u8, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(40 + payload.len());
    p.extend_from_slice(&[0x60, 0, 0, 0]);
    p.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    p.push(nh);
    p.push(hop);
    p.extend_from_slice(&src.0);
    p.extend_from_slice(&dst.0);
    p.extend_from_slice(payload);
    p
}

fn eth_frame(dst: MacAddress, src: MacAddress, ip: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(14 + ip.len());
    f.extend_from_slice(&dst.0);
    f.extend_from_slice(&src.0);
    f.extend_from_slice(&ETHERTYPE_IPV6.to_be_bytes());
    f.extend_from_slice(ip);
    f
}

/// Build an ND message frame (hop limit 255, checksum filled in).
fn nd_frame(src: Ipv6Address, dst: Ipv6Address, dst_mac: MacAddress, src_mac: MacAddress, mut msg: Vec<u8>) -> Vec<u8> {
    msg[2] = 0;
    msg[3] = 0;
    let c = l4_checksum(IpAddr::V6(src), IpAddr::V6(dst), NH_ICMPV6, &msg);
    msg[2] = (c >> 8) as u8;
    msg[3] = c as u8;
    eth_frame(dst_mac, src_mac, &build_packet(src, dst, NH_ICMPV6, 255, &msg))
}

/// Send a Router Solicitation (counted for the retry timer).
fn send_rs() {
    let frame = {
        let mut st = IP6.lock();
        if !st.eth_up {
            return;
        }
        let Some(src) = ll_addr(&st) else { return };
        st.rs_count = st.rs_count.saturating_add(1);
        st.rs_last = get_ticks();
        let mac = st.mac;
        let mut m = alloc::vec![ND_ROUTER_SOLICIT, 0, 0, 0, 0, 0, 0, 0, 1, 1];
        m.extend_from_slice(&mac.0);
        nd_frame(src, ALL_ROUTERS, multicast_mac(ALL_ROUTERS), mac, m)
    };
    if rtl8139_up() {
        nic_tx(&frame);
    }
}

/// Multicast a Neighbor Solicitation for `target` (at most once a second).
pub fn solicit(target: Ipv6Address) {
    let frame = {
        let mut st = IP6.lock();
        if !st.eth_up {
            return;
        }
        let now = get_ticks();
        let window = secs(1);
        st.ns_pending.retain(|&(_, t)| now.wrapping_sub(t) <= secs(3));
        if st.ns_pending.iter().any(|&(a, t)| a == target && now.wrapping_sub(t) < window) {
            return;
        }
        if st.ns_pending.len() >= 16 {
            st.ns_pending.remove(0);
        }
        st.ns_pending.push((target, now));
        let src = if target.is_link_local() { ll_addr(&st) } else { global_addr(&st).or_else(|| ll_addr(&st)) };
        let Some(src) = src else { return };
        let mac = st.mac;
        let mut m = alloc::vec![ND_NEIGHBOR_SOLICIT, 0, 0, 0, 0, 0, 0, 0];
        m.extend_from_slice(&target.0);
        m.extend_from_slice(&[1, 1]);
        m.extend_from_slice(&mac.0);
        let group = solicited_node(target);
        nd_frame(src, group, multicast_mac(group), mac, m)
    };
    if rtl8139_up() {
        nic_tx(&frame);
    }
}

/// Find an ND option of `kind` (8-byte units) in `opts`.
fn nd_option(opts: &[u8], kind: u8) -> Option<&[u8]> {
    let mut i = 0;
    while i + 2 <= opts.len() {
        let len = opts[i + 1] as usize * 8;
        if len == 0 || i + len > opts.len() {
            return None;
        }
        if opts[i] == kind {
            return Some(&opts[i..i + len]);
        }
        i += len;
    }
    None
}

fn opt_mac(o: Option<&[u8]>) -> Option<MacAddress> {
    let o = o?;
    if o.len() < 8 {
        return None;
    }
    Some(MacAddress([o[2], o[3], o[4], o[5], o[6], o[7]]))
}

/// Receive path for an Ethernet/IPv6 frame (already past the NIC / loopback).
pub fn ipv6_input(frame: &[u8], from_lo: bool) {
    if frame.len() < 14 + 40 {
        return;
    }
    let ip = &frame[14..];
    if ip[0] >> 4 != 6 {
        return;
    }
    let end = 40 + u16::from_be_bytes([ip[4], ip[5]]) as usize;
    if end > ip.len() {
        return;
    }
    let mut nh = ip[6];
    let hop = ip[7];
    let mut s = [0u8; 16];
    s.copy_from_slice(&ip[8..24]);
    let mut d = [0u8; 16];
    d.copy_from_slice(&ip[24..40]);
    let (src, dst) = (Ipv6Address(s), Ipv6Address(d));
    if !from_lo && (src == Ipv6Address::LOOPBACK || dst == Ipv6Address::LOOPBACK) {
        return; // martian
    }
    if src.is_multicast() || !accept_dst(dst) {
        return;
    }
    // Skip hop-by-hop / routing / destination-options headers; drop fragments.
    let mut off = 40;
    loop {
        match nh {
            0 | 43 | 60 => {
                if off + 8 > end {
                    return;
                }
                let next = ip[off];
                off += (ip[off + 1] as usize + 1) * 8;
                nh = next;
                if off > end {
                    return;
                }
            }
            44 => return,
            _ => break,
        }
    }
    let l4 = &ip[off..end];
    let unicast_local = !dst.is_multicast();
    match nh {
        NH_ICMPV6 => icmp6_input(frame, src, dst, hop, l4),
        NH_TCP if unicast_local && l4.len() >= 20 => {
            if l4_checksum(IpAddr::V6(src), IpAddr::V6(dst), NH_TCP, l4) != 0 {
                return;
            }
            let dport = u16::from_be_bytes([l4[2], l4[3]]);
            if !firewall_accept6(NH_TCP, dport) {
                return;
            }
            super::tcp::tcp_input(IpAddr::V6(src), IpAddr::V6(dst), l4);
        }
        NH_UDP if l4.len() >= 8 => {
            let ulen = u16::from_be_bytes([l4[4], l4[5]]) as usize;
            if ulen < 8 || ulen > l4.len() {
                return;
            }
            let u = &l4[..ulen];
            // The UDP checksum is mandatory over IPv6.
            if u16::from_be_bytes([u[6], u[7]]) == 0 || l4_checksum(IpAddr::V6(src), IpAddr::V6(dst), NH_UDP, u) != 0 {
                return;
            }
            let sport = u16::from_be_bytes([u[0], u[1]]);
            let dport = u16::from_be_bytes([u[2], u[3]]);
            if !firewall_accept6(NH_UDP, dport) {
                return;
            }
            if !udp_deliver(IpAddr::V6(src), IpAddr::V6(dst), sport, dport, &u[8..]) {
                mailbox_put(frame);
            }
        }
        _ => {}
    }
}

fn icmp6_input(frame: &[u8], src: Ipv6Address, dst: Ipv6Address, hop: u8, msg: &[u8]) {
    if msg.len() < 8 || l4_checksum(IpAddr::V6(src), IpAddr::V6(dst), NH_ICMPV6, msg) != 0 {
        return;
    }
    let eth_src = MacAddress([frame[6], frame[7], frame[8], frame[9], frame[10], frame[11]]);
    let now = get_ticks();
    match msg[0] {
        ICMP6_ECHO_REQUEST if msg[1] == 0 && !dst.is_multicast() => {
            if !firewall_accept6(1, 0) || !icmp_reply_allowed() {
                return;
            }
            let mut r = msg.to_vec();
            r[0] = ICMP6_ECHO_REPLY;
            r[2] = 0;
            r[3] = 0;
            let c = l4_checksum(IpAddr::V6(dst), IpAddr::V6(src), NH_ICMPV6, &r);
            r[2] = (c >> 8) as u8;
            r[3] = c as u8;
            let _ = ip_send(IpAddr::V6(dst), IpAddr::V6(src), NH_ICMPV6, &r);
        }
        ICMP6_ECHO_REPLY => mailbox_put(frame),
        ND_ROUTER_ADVERT if hop == 255 && msg[1] == 0 && src.is_link_local() && msg.len() >= 16 => {
            handle_ra(src, eth_src, msg, now);
        }
        ND_NEIGHBOR_SOLICIT if hop == 255 && msg[1] == 0 && msg.len() >= 24 => {
            let mut t = [0u8; 16];
            t.copy_from_slice(&msg[8..24]);
            let target = Ipv6Address(t);
            if target == Ipv6Address::LOOPBACK || !is_local6(target) {
                return;
            }
            let slla = opt_mac(nd_option(&msg[24..], 1));
            let (our_mac, reply_dst, reply_mac) = {
                let mut st = IP6.lock();
                if !src.is_unspecified() {
                    if let Some(m) = slla {
                        neigh_add(&mut st, src, m, now);
                    }
                }
                let dst_ip = if src.is_unspecified() { ALL_NODES } else { src };
                let dmac = if src.is_unspecified() { multicast_mac(ALL_NODES) } else { slla.unwrap_or(eth_src) };
                (st.mac, dst_ip, dmac)
            };
            if let Some(m) = slla {
                if !src.is_unspecified() {
                    neigh_resolved(IpAddr::V6(src), m);
                }
            }
            let flags = if src.is_unspecified() { 0x20 } else { 0x60 }; // S|O
            let mut m = alloc::vec![ND_NEIGHBOR_ADVERT, 0, 0, 0, flags, 0, 0, 0];
            m.extend_from_slice(&target.0);
            m.extend_from_slice(&[2, 1]);
            m.extend_from_slice(&our_mac.0);
            let f = nd_frame(target, reply_dst, reply_mac, our_mac, m);
            if rtl8139_up() {
                nic_tx(&f);
            }
        }
        ND_NEIGHBOR_ADVERT if hop == 255 && msg[1] == 0 && msg.len() >= 24 => {
            let mut t = [0u8; 16];
            t.copy_from_slice(&msg[8..24]);
            let target = Ipv6Address(t);
            if target.is_multicast() {
                return;
            }
            let mac = opt_mac(nd_option(&msg[24..], 2)).unwrap_or(eth_src);
            let learned = {
                let mut st = IP6.lock();
                let solicited = st.ns_pending.iter().any(|&(a, _)| a == target);
                let known = st.neigh.iter().any(|n| n.addr == target);
                if solicited || known {
                    st.ns_pending.retain(|&(a, _)| a != target);
                    neigh_add(&mut st, target, mac, now);
                    true
                } else {
                    false
                }
            };
            if learned {
                neigh_resolved(IpAddr::V6(target), mac);
            }
        }
        1..=4 => mailbox_put(frame),
        _ => {}
    }
}

fn handle_ra(src: Ipv6Address, eth_src: MacAddress, msg: &[u8], now: u64) {
    let lifetime = u16::from_be_bytes([msg[6], msg[7]]);
    let opts = &msg[16..];
    let mac = opt_mac(nd_option(opts, 1)).unwrap_or(eth_src);
    let mut new_addrs: Vec<Ipv6Address> = Vec::new();
    {
        let mut st = IP6.lock();
        let our_mac = st.mac;
        let mut i = 0;
        while i + 2 <= opts.len() {
            let len = opts[i + 1] as usize * 8;
            if len == 0 || i + len > opts.len() {
                break;
            }
            let o = &opts[i..i + len];
            match o[0] {
                3 if len == 32 => {
                    let plen = o[2];
                    let flags = o[3];
                    let valid = u32::from_be_bytes([o[4], o[5], o[6], o[7]]);
                    let mut p = [0u8; 16];
                    p.copy_from_slice(&o[16..32]);
                    let prefix = Ipv6Address(p);
                    if prefix.is_link_local() || plen > 128 {
                        i += len;
                        continue;
                    }
                    let until = until_from(now, valid);
                    if flags & 0x80 != 0 {
                        st.prefixes.retain(|x| !(x.prefix == prefix && x.len == plen));
                        if valid > 0 && st.prefixes.len() < 8 {
                            st.prefixes.push(Prefix6 { prefix, len: plen, valid_until: until });
                        }
                    }
                    if flags & 0x40 != 0 && plen == 64 && valid > 0 {
                        let mut a = [0u8; 16];
                        a[..8].copy_from_slice(&p[..8]);
                        a[8..].copy_from_slice(&eui64(our_mac));
                        let addr = Ipv6Address(a);
                        match st.addrs.iter_mut().find(|x| x.addr == addr) {
                            Some(x) => x.valid_until = until,
                            None => {
                                if st.addrs.len() < 8 {
                                    st.addrs.push(Addr6 { iface: "eth0", addr, prefix_len: 64, autoconf: true, valid_until: until });
                                    new_addrs.push(addr);
                                }
                            }
                        }
                    }
                }
                25 if len >= 24 => {
                    let life = u32::from_be_bytes([o[4], o[5], o[6], o[7]]);
                    let mut j = 8;
                    while j + 16 <= len {
                        let mut a = [0u8; 16];
                        a.copy_from_slice(&o[j..j + 16]);
                        let ns = Ipv6Address(a);
                        st.dns.retain(|(x, _)| *x != ns);
                        if life > 0 && st.dns.len() < 4 {
                            st.dns.push((ns, until_from(now, life)));
                        }
                        j += 16;
                    }
                }
                _ => {}
            }
            i += len;
        }
        if lifetime > 0 {
            let first = st.router.is_none();
            st.router = Some(Router6 { addr: src, mac, until: now.wrapping_add(secs(lifetime as u64)).max(1) });
            if first {
                crate::serial_println!("[ipv6] default router {} ({})", src.to_string(), mac.to_string());
            }
        } else if st.router.map(|r| r.addr == src).unwrap_or(false) {
            st.router = None;
        }
        neigh_add(&mut st, src, mac, now);
    }
    neigh_resolved(IpAddr::V6(src), mac);
    for a in new_addrs {
        crate::serial_println!("[ipv6] SLAAC address {}/64", a.to_string());
    }
}

/// Periodic ND work (≤ once a second): RS retries, lifetime expiry.
pub fn nd_timers(now: u64) {
    let rs = {
        let mut st = IP6.lock();
        if now.wrapping_sub(st.last_timer) < secs(1) && st.last_timer != 0 {
            return;
        }
        st.last_timer = now;
        st.addrs.retain(|a| !expired(a.valid_until, now));
        st.prefixes.retain(|p| !expired(p.valid_until, now));
        st.dns.retain(|(_, u)| !expired(*u, now));
        if let Some(r) = st.router {
            if expired(r.until, now) {
                st.router = None;
            }
        }
        st.ns_pending.retain(|&(_, t)| now.wrapping_sub(t) <= secs(3));
        st.eth_up && st.router.is_none() && st.rs_count < RS_MAX && now.wrapping_sub(st.rs_last) >= secs(4)
    };
    if rs {
        send_rs();
    }
}

/// Address list for `net_addrs6`: (iface, addr, prefix_len, autoconf, valid_until).
pub fn addresses() -> Vec<(&'static str, Ipv6Address, u8, bool, u64)> {
    IP6.lock().addrs.iter().map(|a| (a.iface, a.addr, a.prefix_len, a.autoconf, a.valid_until)).collect()
}

pub fn default_router() -> Option<Router6> {
    IP6.lock().router
}

pub fn dns_servers() -> Vec<(Ipv6Address, u64)> {
    IP6.lock().dns.clone()
}

/// Ask for a fresh RA (e.g. after the link comes back up).
pub fn restart_router_discovery() {
    {
        let mut st = IP6.lock();
        st.rs_count = 0;
        st.rs_last = 0;
    }
    send_rs();
}
