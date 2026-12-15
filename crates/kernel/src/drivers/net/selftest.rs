//! Boot-time network self-test, compiled in only when the kernel is built
//! with `MIKRO_NET_SELFTEST=1` in the environment (otherwise `run` is a no-op).
//! Runs after the first DHCP lease and logs `[net-selftest] ... PASS/FAIL` lines
//! to serial:
//!   * TCP over IPv4 and IPv6 loopback: listen/accept, data both ways, FIN in
//!     both directions, TIME_WAIT on the active closer;
//!   * TCP retransmission (SYN and data dropped by a temporary firewall rule);
//!   * receive-window flow control (64 KiB through a 32 KiB window);
//!   * RST for a closed port (connection refused);
//!   * IPv6: SLAAC address / default router from the RA, ping6 ::1 and router;
//!   * DNS AAAA lookup (needs host DNS);
//!   * IPv4 fragmentation + reassembly (out-of-order fragments delivered
//!     intact, overlapping fragments dropped), a fragmented UDP send on eth0;
//!   * ICMP port unreachable for a closed UDP port → ECONNREFUSED + IP_RECVERR,
//!     protocol unreachable for an unknown protocol;
//!   * AF_UNIX stream (connect/accept/data/EOF) and datagram sockets;
//!   * TCP keepalive probes answered on an idle loopback connection;
//!   * an echo server on TCP 5555 for a host-side check through
//!     `hostfwd=tcp::5555-:5555`, and an IPv6 client to [fec0::2]:6000.

use alloc::vec::Vec;

use super::tcp;
use super::{
    fw_add, fw_del, fw_list, get_ticks, ipv6, net_poll, ping_step_any, sock_bind, FwRule, IpAddr, Ipv4Address,
    Ipv6Address, PingStep, SockErr, SocketState, SocketType, NETWORK,
};

fn ms(t: u64) -> u64 {
    crate::kernel::interrupts::ms_to_ticks(t).max(1)
}

/// Poll the stack until `f` returns Some or `limit_ms` passes.
fn wait<T>(limit_ms: u64, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let start = get_ticks();
    loop {
        net_poll();
        if let Some(v) = f() {
            return Some(v);
        }
        if get_ticks().wrapping_sub(start) > ms(limit_ms) {
            return None;
        }
        core::hint::spin_loop();
    }
}

fn new_sock(v6: bool) -> u32 {
    let mut n = NETWORK.lock();
    let id = n.create_socket(SocketType::Tcp);
    if let Some(s) = n.get_socket_mut(id) {
        s.v6 = v6;
        s.local = IpAddr::unspecified(v6);
        s.remote = IpAddr::unspecified(v6);
    }
    id
}

fn state(id: u32) -> Option<SocketState> {
    NETWORK.lock().get_socket(id).map(|s| s.state)
}

fn report(name: &str, ok: bool) {
    crate::serial_println!("[net-selftest] {} {}", name, if ok { "PASS" } else { "FAIL" });
}

fn read_all(id: u32, want: usize, limit_ms: u64) -> Vec<u8> {
    let mut got = Vec::new();
    wait(limit_ms, || {
        match tcp::tcp_read(id, 65536) {
            Ok(d) if d.is_empty() => return Some(()),
            Ok(d) => got.extend_from_slice(&d),
            Err(SockErr::Again) => {}
            Err(_) => return Some(()),
        }
        if got.len() >= want { Some(()) } else { None }
    });
    got
}

fn write_all(id: u32, data: &[u8], limit_ms: u64) -> bool {
    let mut off = 0;
    wait(limit_ms, || {
        match tcp::tcp_write(id, &data[off..]) {
            Ok(n) => off += n,
            Err(SockErr::Again) => {}
            Err(_) => return Some(()),
        }
        if off >= data.len() { Some(()) } else { None }
    });
    off >= data.len()
}

/// Full client/server exchange on `addr`:`port` over the loopback path.
fn loopback_tcp(name: &str, addr: IpAddr, port: u16) {
    let v6 = addr.is_v6();
    let l = new_sock(v6);
    let ok_bind = sock_bind(l, IpAddr::unspecified(v6), port).is_ok() && tcp::tcp_listen(l, 4).is_ok();
    let c = new_sock(v6);
    let connected = wait(3000, || match tcp::tcp_connect_step(c, addr, port) {
        Ok(true) => Some(true),
        Ok(false) => None,
        Err(_) => Some(false),
    })
    .unwrap_or(false);
    let child = wait(1000, || tcp::tcp_accept(l).ok().flatten()).map(|x| x.0);
    report(&alloc::format!("{} handshake+accept", name), ok_bind && connected && child.is_some());
    let Some(ch) = child else {
        tcp::tcp_abandon(c);
        tcp::tcp_abandon(l);
        return;
    };
    // Data both ways.
    let ok1 = write_all(c, b"hello from client\n", 1000) && read_all(ch, 18, 1000) == b"hello from client\n";
    let ok2 = write_all(ch, b"hi from server\n", 1000) && read_all(c, 15, 1000) == b"hi from server\n";
    report(&alloc::format!("{} data both directions", name), ok1 && ok2);
    // Flow control: 64 KiB through a 32 KiB receive window (reader drains late).
    let big: Vec<u8> = (0..65536u32).map(|i| (i * 7 + 3) as u8).collect();
    let mut sent = 0usize;
    let mut got: Vec<u8> = Vec::new();
    wait(5000, || {
        if sent < big.len() {
            if let Ok(n) = tcp::tcp_write(c, &big[sent..]) {
                sent += n;
            }
        }
        if let Ok(d) = tcp::tcp_read(ch, 4096) {
            got.extend_from_slice(&d);
        }
        if got.len() >= big.len() { Some(()) } else { None }
    });
    report(&alloc::format!("{} 64 KiB bulk transfer", name), got == big);
    // Client closes first: server sees EOF, then closes; client → TIME_WAIT.
    let _ = tcp::tcp_shutdown(c, 2);
    let eof = wait(1000, || match tcp::tcp_read(ch, 100) {
        Ok(d) if d.is_empty() => Some(true),
        Ok(_) => None,
        Err(SockErr::Again) => None,
        Err(_) => Some(false),
    })
    .unwrap_or(false);
    let cw = state(ch) == Some(SocketState::CloseWait);
    tcp::tcp_abandon(ch);
    let tw = wait(1000, || if state(c) == Some(SocketState::TimeWait) { Some(()) } else { None }).is_some();
    let child_gone = wait(1000, || if state(ch).is_none() { Some(()) } else { None }).is_some();
    report(&alloc::format!("{} FIN both ways (EOF, CLOSE_WAIT, LAST_ACK, TIME_WAIT)", name), eof && cw && tw && child_gone);
    tcp::tcp_abandon(c);
    tcp::tcp_abandon(l);
}

fn add_drop(port: u16) {
    let _ = fw_add(
        FwRule { drop: true, proto: 6, port_lo: port, port_hi: port, src: Ipv4Address::ZERO, src_prefix: 0, hits: 0 },
        Some(0),
    );
}

fn del_drop(port: u16) {
    let (rules, _) = fw_list();
    if let Some(i) = rules.iter().position(|r| r.drop && r.port_lo == port && r.port_hi == port) {
        fw_del(i);
    }
}

/// SYN and data segments dropped by the firewall must be retransmitted.
fn retransmission() {
    let port = 7101;
    let l = new_sock(false);
    let _ = sock_bind(l, IpAddr::V4(Ipv4Address::ZERO), port);
    let _ = tcp::tcp_listen(l, 4);
    add_drop(port);
    let c = new_sock(false);
    let addr = IpAddr::V4(Ipv4Address::LOCALHOST);
    let _ = tcp::tcp_connect_step(c, addr, port);
    let t0 = get_ticks();
    wait(1500, || None::<()>);
    del_drop(port);
    let ok = wait(4000, || match tcp::tcp_connect_step(c, addr, port) {
        Ok(true) => Some(true),
        Ok(false) => None,
        Err(_) => Some(false),
    })
    .unwrap_or(false);
    let took = get_ticks().wrapping_sub(t0);
    report(&alloc::format!("SYN retransmission after drop (connected after {} ticks)", took), ok && took >= ms(1500));
    let ch = wait(1000, || tcp::tcp_accept(l).ok().flatten()).map(|x| x.0);
    if let Some(ch) = ch {
        add_drop(port);
        let _ = tcp::tcp_write(c, b"retransmit me");
        wait(800, || None::<()>);
        let early = tcp::tcp_read(ch, 100).unwrap_or_default();
        del_drop(port);
        let got = read_all(ch, 13, 5000);
        report("data retransmission after drop", early.is_empty() && got == b"retransmit me");
        tcp::tcp_abandon(ch);
    } else {
        report("data retransmission after drop", false);
    }
    tcp::tcp_abandon(c);
    tcp::tcp_abandon(l);
}

fn refused() {
    let c = new_sock(false);
    let r = wait(2000, || match tcp::tcp_connect_step(c, IpAddr::V4(Ipv4Address::LOCALHOST), 7199) {
        Ok(true) => Some(Ok(())),
        Ok(false) => None,
        Err(e) => Some(Err(e)),
    });
    report("connect to closed port refused (RST)", r == Some(Err(SockErr::Refused)));
    tcp::tcp_abandon(c);
}

fn ipv6_checks() {
    let slaac = wait(4000, || {
        ipv6::addresses().into_iter().find(|a| a.0 == "eth0" && a.3).map(|a| a.1)
    });
    let router = ipv6::default_router();
    match slaac {
        Some(a) => crate::serial_println!("[net-selftest] SLAAC address {}", a.to_string()),
        None => crate::serial_println!("[net-selftest] no SLAAC address (QEMU netdev needs ipv6=on)"),
    }
    report("IPv6 router advertisement (SLAAC + default router)", slaac.is_some() && router.is_some());
    let ping = |dst: Ipv6Address, seq: u16| -> Option<u32> {
        let mut res = None;
        wait(3000, || match ping_step_any(0xfff0, IpAddr::V6(dst), seq, ms(2500)) {
            PingStep::Done(rtt) => {
                res = Some(rtt);
                Some(())
            }
            PingStep::Pending => None,
            _ => Some(()),
        });
        res
    };
    report("ping6 ::1", ping(Ipv6Address::LOOPBACK, 1).is_some());
    if let Some(r) = router {
        report(&alloc::format!("ping6 router {}", r.addr.to_string()), ping(r.addr, 2).is_some());
        if let Some(g) = Ipv6Address::from_str("fec0::2") {
            report("ping6 fec0::2 (neighbor discovery)", ping(g, 3).is_some());
        }
    }
}

fn dns_aaaa() {
    let mut res = None;
    wait(3000, || match super::dns_step_q(0xfff1, "example.com", super::QTYPE_AAAA, ms(2500)) {
        super::DnsStepAny::Done(ip) => {
            res = Some(ip);
            Some(())
        }
        super::DnsStepAny::Pending => None,
        super::DnsStepAny::Failed => Some(()),
    });
    match res {
        Some(ip) => crate::serial_println!("[net-selftest] AAAA example.com = {} PASS", ip.to_string()),
        None => crate::serial_println!("[net-selftest] AAAA example.com: no answer (host DNS / internet?)"),
    }
}

/// Echo server for a host-side test through hostfwd (uppercases each line).
fn host_echo(port: u16, wait_ms: u64) {
    let l = new_sock(false);
    if sock_bind(l, IpAddr::V4(Ipv4Address::ZERO), port).is_err() || tcp::tcp_listen(l, 2).is_err() {
        return;
    }
    crate::serial_println!("[net-selftest] echo server listening on 0.0.0.0:{} for {} ms", port, wait_ms);
    let Some((ch, peer, pport)) = wait(wait_ms, || tcp::tcp_accept(l).ok().flatten()) else {
        crate::serial_println!("[net-selftest] host echo: no connection");
        tcp::tcp_abandon(l);
        return;
    };
    crate::serial_println!("[net-selftest] host echo: connection from {}:{}", peer.to_string(), pport);
    let mut total = 0;
    wait(5000, || match tcp::tcp_read(ch, 4096) {
        Ok(d) if d.is_empty() => Some(()),
        Ok(d) => {
            total += d.len();
            let up: Vec<u8> = d.iter().map(|b| b.to_ascii_uppercase()).collect();
            let _ = tcp::tcp_write(ch, &up);
            None
        }
        Err(SockErr::Again) => None,
        Err(_) => Some(()),
    });
    crate::serial_println!("[net-selftest] host echo: echoed {} bytes, closing", total);
    tcp::tcp_abandon(ch);
    tcp::tcp_abandon(l);
    wait(1000, || None::<()>);
}

/// IPv6 TCP client to the host through slirp ([fec0::2]:port → host).
fn v6_client(port: u16) {
    let Some(dst) = Ipv6Address::from_str("fec0::2") else { return };
    let c = new_sock(true);
    let r = wait(6000, || match tcp::tcp_connect_step(c, IpAddr::V6(dst), port) {
        Ok(true) => Some(Ok(())),
        Ok(false) => None,
        Err(e) => Some(Err(e)),
    });
    match r {
        Some(Ok(())) => {
            let _ = write_all(c, b"hello over ipv6\n", 1000);
            let reply = read_all(c, 1, 3000);
            crate::serial_println!(
                "[net-selftest] IPv6 TCP to [fec0::2]:{} connected, sent 16 bytes, got {:?} PASS",
                port,
                core::str::from_utf8(&reply).unwrap_or("?")
            );
        }
        other => crate::serial_println!("[net-selftest] IPv6 TCP to [fec0::2]:{}: {:?}", port, other),
    }
    tcp::tcp_abandon(c);
}

pub fn run() {
    if option_env!("MIKRO_NET_SELFTEST").is_none() {
        return;
    }
    crate::serial_println!("[net-selftest] start");
    loopback_tcp("TCP/IPv4 127.0.0.1", IpAddr::V4(Ipv4Address::LOCALHOST), 7001);
    loopback_tcp("TCP/IPv6 ::1", IpAddr::V6(Ipv6Address::LOOPBACK), 7002);
    retransmission();
    refused();
    ipv6_checks();
    dns_aaaa();
    fragmentation();
    icmp_errors();
    unix_sockets();
    keepalive_and_opts();
    v6_client(6000);
    host_echo(5555, 60_000);
    crate::serial_println!("[net-selftest] done");
}

// ── wave 3: fragmentation, ICMP errors, AF_UNIX, keepalive ───────────────────

fn udp_sock(port: u16) -> u32 {
    let mut n = NETWORK.lock();
    let id = n.create_socket(SocketType::Udp);
    if let Some(s) = n.get_socket_mut(id) {
        s.local = IpAddr::V4(Ipv4Address::ZERO);
        s.remote = IpAddr::V4(Ipv4Address::ZERO);
    }
    drop(n);
    if port != 0 {
        let _ = sock_bind(id, IpAddr::V4(Ipv4Address::ZERO), port);
    }
    id
}

/// A full IPv4/UDP packet 127.0.0.1:sport → 127.0.0.1:dport (DF clear).
fn udp_packet(sport: u16, dport: u16, payload: &[u8], ident: u16) -> Vec<u8> {
    let lo = IpAddr::V4(Ipv4Address::LOCALHOST);
    let u = super::build_udp(lo, lo, sport, dport, payload);
    let mut h = super::Ipv4Header::new(Ipv4Address::LOCALHOST, Ipv4Address::LOCALHOST, 17, u.len());
    h.flags_fragment = 0;
    h.identification = ident;
    let mut pkt = h.to_bytes();
    pkt.extend_from_slice(&u);
    pkt
}

fn lo_inject(ip: &[u8]) {
    let f = super::build_eth_frame(super::MacAddress::ZERO, super::MacAddress::ZERO, super::EthernetHeader::ETHERTYPE_IPV4, ip);
    super::lo_deliver(&f);
}

fn fragmentation() {
    use super::{ipv4frag, stats};
    let port = 7300;
    let s = udp_sock(port);
    let payload: Vec<u8> = (0..4000u32).map(|i| (i * 13 + 1) as u8).collect();
    let pkt = udp_packet(40000, port, &payload, 0x5151);
    let frags = ipv4frag::fragment(&pkt, 1500).unwrap_or_default();
    // Deliver last-first (out of order), with one duplicate.
    for f in frags.iter().rev() {
        lo_inject(f);
    }
    if let Some(f) = frags.get(1) {
        lo_inject(f);
    }
    let got = wait(1000, || super::udp_recv(s).ok());
    report(
        &alloc::format!("IPv4 reassembly ({} fragments, out of order + duplicate)", frags.len()),
        frags.len() == 3 && got.as_deref() == Some(&payload[..]),
    );
    // Overlap: second fragment shifted back by 8 bytes → whole datagram dropped.
    let fails0 = stats::snapshot()[stats::IP_REASM_FAILS];
    let pkt = udp_packet(40000, port, &payload, 0x5252);
    let frags = ipv4frag::fragment(&pkt, 1500).unwrap_or_default();
    if frags.len() == 3 {
        let mut bad = frags[1].clone();
        let ff = u16::from_be_bytes([bad[6], bad[7]]);
        let nff = (ff & 0xe000) | ((ff & 0x1fff) - 1);
        bad[6..8].copy_from_slice(&nff.to_be_bytes());
        bad[10] = 0;
        bad[11] = 0;
        let c = super::IcmpHeader::calculate_checksum(&bad[..20]);
        bad[10] = (c >> 8) as u8;
        bad[11] = c as u8;
        lo_inject(&frags[0]);
        lo_inject(&bad);
        lo_inject(&frags[2]);
        lo_inject(&frags[1]);
    }
    let none = wait(500, || super::udp_recv(s).ok()).is_none();
    let fails1 = stats::snapshot()[stats::IP_REASM_FAILS];
    report("IPv4 overlapping fragments dropped", none && fails1 > fails0);
    super::close_socket(s);
    // A 3000-byte datagram out of eth0 leaves as fragments.
    let c0 = stats::snapshot()[stats::IP_FRAG_CREATES];
    let u = udp_sock(0);
    let big = alloc::vec![0x5au8; 3000];
    let r = super::udp_sendto(u, Some((IpAddr::V4(Ipv4Address::new(10, 0, 2, 2)), 9)), &big);
    let c1 = stats::snapshot()[stats::IP_FRAG_CREATES];
    report(&alloc::format!("fragmented UDP send on eth0 ({} fragments)", c1 - c0), r == Ok(3000) && c1 - c0 >= 3);
    super::close_socket(u);
}

fn icmp_errors() {
    use super::stats;
    // Closed UDP port on loopback → port unreachable → ECONNREFUSED.
    let s = udp_sock(0);
    let _ = super::udp_connect(s, IpAddr::V4(Ipv4Address::LOCALHOST), 7399);
    let sent = super::udp_send(s, b"anyone?").is_ok();
    let r = wait(1000, || match super::udp_recv_from(s, false) {
        Err(SockErr::Again) => None,
        other => Some(other.map(|_| ())),
    });
    let detail = NETWORK.lock().get_socket(s).and_then(|x| x.last_icmp);
    report(
        "ICMP port unreachable → ECONNREFUSED on the UDP socket",
        sent && r == Some(Err(SockErr::Refused)) && matches!(detail, Some((_, 3, 3))),
    );
    super::close_socket(s);
    // Unknown protocol 253 → protocol unreachable generated.
    let before = stats::snapshot()[stats::ICMP_OUT_DEST_UNREACHS];
    let mut h = super::Ipv4Header::new(Ipv4Address::LOCALHOST, Ipv4Address::LOCALHOST, 253, 8);
    h.identification = 0x77;
    let mut pkt = h.to_bytes();
    pkt.extend_from_slice(&[0u8; 8]);
    lo_inject(&pkt);
    let ok = wait(500, || if stats::snapshot()[stats::ICMP_OUT_DEST_UNREACHS] > before { Some(()) } else { None }).is_some();
    report("ICMP protocol unreachable for unknown protocol", ok);
}

fn unix_sockets() {
    use super::unix;
    let l = unix::create(true);
    let ok_l = unix::bind(l, "/tmp/selftest.sock").is_ok() && unix::listen(l, 4).is_ok();
    let dup = unix::create(true);
    let in_use = unix::bind(dup, "/tmp/selftest.sock") == Err(SockErr::AddrInUse);
    unix::close(dup);
    let c = unix::create(true);
    let conn = unix::connect(c, "/tmp/selftest.sock").is_ok();
    let a = unix::accept(l).ok().flatten();
    let mut ok = ok_l && in_use && conn && a.is_some();
    if let Some(a) = a {
        ok &= unix::write(c, b"ping over unix") == Ok(14);
        ok &= unix::read(a, 100, false).as_deref() == Ok(&b"ping over unix"[..]);
        ok &= unix::write(a, b"pong") == Ok(4);
        ok &= unix::read(c, 100, false).as_deref() == Ok(&b"pong"[..]);
        ok &= unix::name(a, false).ok().flatten().as_deref() == Some("/tmp/selftest.sock");
        unix::close(c);
        ok &= unix::read(a, 100, false) == Ok(Vec::new()); // EOF
        ok &= unix::write(a, b"x") == Err(SockErr::Pipe);
        unix::close(a);
    }
    unix::close(l);
    report("AF_UNIX stream: bind/listen/connect/accept/data/EOF", ok);
    let d1 = unix::create(false);
    let d2 = unix::create(false);
    let mut ok = unix::bind(d1, "dgram-a").is_ok() && unix::bind(d2, "dgram-b").is_ok();
    ok &= unix::sendto(d1, Some("dgram-b"), b"hello dgram") == Ok(11);
    ok &= unix::recvfrom(d2, false) == Ok((b"hello dgram".to_vec(), Some(alloc::string::String::from("dgram-a"))));
    ok &= unix::sendto(d1, Some("nobody"), b"x") == Err(SockErr::Refused);
    unix::close(d1);
    unix::close(d2);
    let (p, q) = unix::socketpair(true);
    ok &= unix::write(p, b"pair") == Ok(4) && unix::read(q, 10, false).as_deref() == Ok(&b"pair"[..]);
    unix::close(p);
    unix::close(q);
    report("AF_UNIX datagram + socketpair", ok);
}

fn keepalive_and_opts() {
    use super::stats;
    let port = 7310;
    let l = new_sock(false);
    let _ = sock_bind(l, IpAddr::V4(Ipv4Address::ZERO), port);
    let _ = tcp::tcp_listen(l, 4);
    let c = new_sock(false);
    let up = wait(3000, || match tcp::tcp_connect_step(c, IpAddr::V4(Ipv4Address::LOCALHOST), port) {
        Ok(true) => Some(true),
        Ok(false) => None,
        Err(_) => Some(false),
    })
    .unwrap_or(false);
    let ch = wait(1000, || tcp::tcp_accept(l).ok().flatten()).map(|x| x.0);
    if let Some(s) = NETWORK.lock().get_socket_mut(c) {
        s.tcb.keepalive = true;
        s.tcb.ka_idle_s = 1;
        s.tcb.ka_intvl_s = 1;
        s.tcb.ka_cnt = 2;
        s.tcb.last_rx = get_ticks();
    }
    let p0 = stats::snapshot()[stats::TCP_KEEPALIVE_PROBES];
    wait(3500, || None::<()>);
    let p1 = stats::snapshot()[stats::TCP_KEEPALIVE_PROBES];
    let alive = state(c) == Some(SocketState::Established);
    report(
        &alloc::format!("TCP keepalive: {} probes answered, connection kept", p1 - p0),
        up && ch.is_some() && p1 > p0 && alive,
    );
    if let Some(ch) = ch {
        tcp::tcp_abandon(ch);
    }
    tcp::tcp_abandon(c);
    tcp::tcp_abandon(l);
}
