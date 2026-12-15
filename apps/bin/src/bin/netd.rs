//! `netd` — Ring-3 network daemon (R2, skeleton).
//!
//! First step of moving the network stack out of the kernel, mirroring `fsd`: this
//! process is granted the `HW_NET` capability and reaches the NIC's frame transport
//! directly via `SYS_NET_*`. R2-P0 validates that path end-to-end — it reads the
//! card's MAC + link state and transmits a raw ethernet frame from Ring-3 — then
//! parks. IP/DHCP/ICMP/TCP move here in later R2 steps (the kernel keeps only the
//! thin NIC driver).
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

use alloc::format;

#[path = "../sys.rs"]
mod sys;
#[path = "../rt.rs"]
mod rt;

/// NIC RX IRQ→message line (matches the RTL8139 IRQ; raised from the kernel RX path).
const NIC_RX_LINE: u32 = 11;

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    // Subscribe to the NIC RX event line *first* so we catch boot traffic (DHCP) even
    // while running our self-tests below.
    let rx_base = sys::irq_subscribe(NIC_RX_LINE);
    let mut rx_last = if rx_base >= 0 { rx_base as u64 } else { 0 };

    // R2-P0 self-test: query the NIC via the HW_NET-gated transport.
    let mut info = [0u8; 23];
    let info_len = sys::net_dev_info(&mut info);
    if info_len >= 7 {
        let m = &info[..6];
        let up = info[6] == 1;
        sys::write(
            sys::STDOUT,
            format!(
                "\x1b[1;34m[netd]\x1b[0m Ring-3 network daemon up: NIC MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} link={}\n",
                m[0], m[1], m[2], m[3], m[4], m[5], if up { "up" } else { "down" }
            )
            .as_bytes(),
        );

        // R6 stack-in-netd, slice 2: learn our L3 (IPv4) config from the kernel —
        // the prerequisite for building IP/ICMP packets in Ring-3 (with the ARP
        // cache from slice 1 providing L2). The kernel obtained these via DHCP.
        if info_len >= 19 {
            let ip = &info[7..11];
            let mask = &info[11..15];
            let gw = &info[15..19];
            sys::write(
                sys::STDOUT,
                format!(
                    "[netd] L3 config (Ring-3): ip={}.{}.{}.{} mask={}.{}.{}.{} gw={}.{}.{}.{}\n",
                    ip[0], ip[1], ip[2], ip[3], mask[0], mask[1], mask[2], mask[3],
                    gw[0], gw[1], gw[2], gw[3],
                )
                .as_bytes(),
            );
        }

        // Transmit a raw ethernet frame straight from Ring-3 (proves SYS_NET_TX).
        let mut frame = [0u8; 60];
        frame[0..6].copy_from_slice(&[0xff; 6]); // dst = broadcast
        frame[6..12].copy_from_slice(m); // src = our MAC
        frame[12] = 0x88; // ethertype 0x88B5 (IEEE local experimental)
        frame[13] = 0xb5;
        frame[14..18].copy_from_slice(b"NETD");
        if sys::net_tx(&frame) >= 0 {
            sys::write(sys::STDOUT, b"[netd] transmitted a raw test frame via SYS_NET_TX (HW_NET)\n");
        } else {
            sys::write(sys::STDERR, b"[netd] SYS_NET_TX failed\n");
        }
    } else {
        sys::write(sys::STDERR, b"[netd] SYS_NET_DEV_INFO failed\n");
    }

    // R6-P0: discover our NIC by enumerating PCI config space from Ring-3 (via the
    // HW_IO_PORT-gated port-I/O syscalls) — a real user-space-driver action.
    let mut found = 0u32;
    'scan: for bus in 0u8..=8 {
        for dev in 0u8..32 {
            let id = sys::pci_cfg_read(bus, dev, 0, 0x00);
            if id == 0xFFFF_FFFF || id == 0 {
                continue;
            }
            let vendor = (id & 0xFFFF) as u16;
            let device = (id >> 16) as u16;
            let class = sys::pci_cfg_read(bus, dev, 0, 0x08) >> 24; // class code
            sys::write(
                sys::STDOUT,
                format!("[netd] PCI {:02x}:{:02x}.0 {:04x}:{:04x} class={:02x}\n", bus, dev, vendor, device, class)
                    .as_bytes(),
            );
            // RTL8139 = 10ec:8139 (our NIC).
            if vendor == 0x10ec && device == 0x8139 {
                sys::write(sys::STDOUT, b"[netd] discovered NIC RTL8139 (10ec:8139) via Ring-3 PCI enumeration\n");
                found += 1;
                // BAR0 (0x10) = I/O base (bit0=1); BAR1 (0x14) = MMIO base (bit0=0).
                let bar0 = sys::pci_cfg_read(bus, dev, 0, 0x10);
                let bar1 = sys::pci_cfg_read(bus, dev, 0, 0x14);
                let io_base = (bar0 & 0xFFFC) as u16;
                let mmio_base = (bar1 & 0xFFFF_FFF0) as u64;

                // R6-P7: grant ourselves the NIC's own I/O window and read its MAC
                // (IDR0..5 at offset 0x00) directly via per-device port I/O — beyond
                // the PCI-config allowlist. Compare to the kernel-reported MAC.
                if sys::io_grant(io_base, 256) >= 0 {
                    let mut pmac = [0u8; 6];
                    for i in 0..6u16 {
                        pmac[i as usize] = sys::io_in(io_base + i, 1) as u8;
                    }
                    sys::write(
                        sys::STDOUT,
                        format!(
                            "[netd] R6-P7 port-I/O: NIC MAC via granted ports {:04x}: {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\n",
                            io_base, pmac[0], pmac[1], pmac[2], pmac[3], pmac[4], pmac[5],
                        )
                        .as_bytes(),
                    );
                }

                // R6-P8: map the NIC's MMIO BAR into our address space and read the
                // same MAC via MMIO (the RTL8139 mirrors its registers in memory space).
                if mmio_base != 0 {
                    let va = sys::mmio_map(mmio_base, 256);
                    if va >= 0 {
                        let p = va as usize as *const u8;
                        let mut mmac = [0u8; 6];
                        for i in 0..6usize {
                            mmac[i] = unsafe { core::ptr::read_volatile(p.add(i)) };
                        }
                        sys::write(
                            sys::STDOUT,
                            format!(
                                "[netd] R6-P8 MMIO: NIC MAC via mapped BAR1 @{:#x}: {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\n",
                                mmio_base, mmac[0], mmac[1], mmac[2], mmac[3], mmac[4], mmac[5],
                            )
                            .as_bytes(),
                        );
                    }
                }
                break 'scan;
            }
        }
    }
    if found == 0 {
        sys::write(sys::STDOUT, b"[netd] PCI enumeration complete (NIC not matched)\n");
    }

    // R3-P0: publish ourselves in the service registry ("net") so clients resolve the
    // network daemon by name instead of a hardcoded pid.
    if sys::svc_register("net") == 0 {
        sys::write(sys::STDOUT, b"[netd] registered service \"net\" in the kernel registry\n");
    }

    // R6-P5: take ownership of the NIC RX ring. From here netd is the *sole* drainer
    // (SYS_NET_RX pulls straight from the ring); the kernel stops draining and gets
    // its frames from our SYS_NET_INJECT. A kernel watchdog reclaims RX if we stall.
    sys::net_own_rx();
    sys::write(sys::STDOUT, b"[netd] took ownership of NIC RX (sole drainer; kernel fed via injection)\n");

    // Our L2/L3 identity (from net_dev_info, R6-P10 extended to include DNS).
    let mut my_mac = [0u8; 6];
    let mut my_ip = [0u8; 4];
    let mut dns_ip = [10u8, 0, 2, 3];
    if info_len >= 7 {
        my_mac.copy_from_slice(&info[..6]);
    }
    if info_len >= 23 {
        my_ip.copy_from_slice(&info[7..11]);
        dns_ip.copy_from_slice(&info[19..23]);
    }

    // Resolve, in Ring-3, the MACs we need: the gateway (10.0.2.2 — exercises RX
    // ownership, P6) and the DNS resolver (so we can send it a query, P11). Both are
    // on-link in the QEMU 10.0.2.0/24, so we ARP each directly.
    send_arp(&my_mac, &my_ip, &[10, 0, 2, 2]);
    sys::write(sys::STDOUT, b"[netd] sent ARP request for the gateway (eliciting idle RX)\n");
    send_arp(&my_mac, &my_ip, &dns_ip);
    sys::write(
        sys::STDOUT,
        format!("[netd] sent ARP request for the DNS resolver {}.{}.{}.{}\n",
            dns_ip[0], dns_ip[1], dns_ip[2], dns_ip[3]).as_bytes(),
    );

    // R6-P5: netd is now the RX driver. Block on the NIC RX event line; when woken,
    // drain the ring (SYS_NET_RX, we own it) and **inject every frame back into the
    // in-kernel stack** (SYS_NET_INJECT) so kernel networking keeps working. This is
    // the netd RX cutover: NIC → netd → (inject) → kernel stack, hardware-interrupt
    // driven, descheduled at idle.
    let mut frame = [0u8; 2048];
    let mut total: u32 = 0;
    let mut arp: u32 = 0;
    let mut ipv4: u32 = 0;
    // R6 stack-in-netd, slice 1: a small ARP cache built in Ring-3 from the replies
    // netd drains. This is netd's first *protocol* handling (parsing, not just
    // counting) — the seed of moving the network stack out of the kernel. Frames are
    // still injected to the in-kernel stack, so kernel networking is unaffected.
    let mut arp_cache: [([u8; 4], [u8; 6]); 8] = [([0u8; 4], [0u8; 6]); 8];
    let mut arp_entries: usize = 0;
    // R6-P11 — full Ethernet+IPv4+UDP+DNS resolver built in Ring-3. Once we have the
    // DNS resolver's MAC (from ARP above), netd crafts a DNS A-query for a hostname,
    // sends it via SYS_NET_TX, and parses the response it drains as RX owner — proving
    // a real L3/L4 protocol stack running in user space (not the kernel).
    let dns_txid: u16 = 0x7A11;
    let dns_query_host = "example.com";
    let mut dns_sent = false;
    let mut dns_done = false;
    // R6-P13 — a minimal TCP client built in Ring-3 (the capstone of the netd stack
    // move). After DNS resolves the host, netd does a real TCP handshake to :80 via
    // the gateway, sends an HTTP GET, and reads the response — SYN/SYN-ACK/ACK, seq/ack
    // tracking, and the TCP checksum (with pseudo-header) all in user space.
    let mut resolved_ip = [0u8; 4];
    let tcp_sport: u16 = 0xD00D;
    let tcp_dport: u16 = 80;
    let tcp_isn: u32 = 0x1000_0000;
    let mut our_seq: u32 = tcp_isn;     // next sequence number we will send
    let mut our_ack: u32;               // next sequence number we expect from them
    // 0=idle 1=syn-sent 2=established(GET sent) 3=done
    let mut tcp_state: u8 = 0;
    let mut http_bytes: u32 = 0;
    loop {
        let mut drained = 0u32;
        loop {
            let n = sys::net_rx(&mut frame);
            if n < 14 {
                break;
            }
            let n = n as usize;
            drained += 1;
            total += 1;
            // Frames belonging to netd's *own* Ring-3 conversations (its DNS query, its
            // TCP connection) are consumed here and NOT injected to the in-kernel stack —
            // otherwise the kernel, having no matching socket, would answer netd's TCP
            // with a RST and tear the connection down. Everything else is injected.
            let mut consumed = false;
            match (frame[12], frame[13]) {
                (0x08, 0x06) => {
                    arp += 1;
                    // Parse an ARP reply (OPER=2): sender HW (22..28) is-at sender IP
                    // (28..32). Cache the mapping and report newly-learned entries.
                    if n >= 42 && frame[20] == 0x00 && frame[21] == 0x02 {
                        let mut ip = [0u8; 4];
                        ip.copy_from_slice(&frame[28..32]);
                        let mut mac = [0u8; 6];
                        mac.copy_from_slice(&frame[22..28]);
                        let known = arp_cache[..arp_entries].iter().any(|(i, _)| *i == ip);
                        if !known && arp_entries < arp_cache.len() {
                            arp_cache[arp_entries] = (ip, mac);
                            arp_entries += 1;
                            sys::write(
                                sys::STDOUT,
                                format!(
                                    "[netd] ARP (Ring-3): learned {}.{}.{}.{} is-at {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} (cache={})\n",
                                    ip[0], ip[1], ip[2], ip[3],
                                    mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], arp_entries,
                                )
                                .as_bytes(),
                            );
                        }
                    }
                }
                (0x08, 0x00) => {
                    ipv4 += 1;
                    // A DNS response is UDP (proto 17) from source port 53 whose DNS
                    // transaction id matches ours. Parse it in Ring-3.
                    if !dns_done {
                        if let Some((rcode, ancount, answer)) = parse_dns_response(&frame[..n], dns_txid) {
                            dns_done = true;
                            consumed = true;
                            match answer {
                                Some(a) => {
                                    resolved_ip = a;
                                    sys::write(sys::STDOUT, format!(
                                        "[netd] R6-P11 DNS (Ring-3): resolved {} -> {}.{}.{}.{} (rcode={} answers={})\n",
                                        dns_query_host, a[0], a[1], a[2], a[3], rcode, ancount).as_bytes());
                                }
                                None => { sys::write(sys::STDOUT, format!(
                                    "[netd] R6-P11 DNS (Ring-3): got response for {} (rcode={} answers={})\n",
                                    dns_query_host, rcode, ancount).as_bytes()); }
                            };
                        }
                    } else if tcp_state != 0 && tcp_state != 3 && frame[14 + 9] == 6 {
                        // TCP segment (proto 6). Drive our Ring-3 TCP state machine.
                        if let Some((flags, seg_seq, _seg_ack, payload_off, payload_len)) =
                            parse_tcp(&frame[..n], &resolved_ip, tcp_sport, tcp_dport)
                        {
                            consumed = true; // our connection — don't let the kernel RST it
                            let gw_mac = arp_cache[..arp_entries].iter()
                                .find(|(i, _)| *i == [10, 0, 2, 2]).map(|(_, m)| *m);
                            if let Some(dmac) = gw_mac {
                                if tcp_state == 1 && (flags & 0x12) == 0x12 {
                                    // SYN-ACK → finish the handshake, then send the GET.
                                    our_ack = seg_seq.wrapping_add(1);
                                    our_seq = tcp_isn.wrapping_add(1);
                                    let mut s = [0u8; 128];
                                    let l = build_tcp(&mut s, &my_mac, &dmac, &my_ip, &resolved_ip,
                                        tcp_sport, tcp_dport, our_seq, our_ack, 0x10, &[]); // ACK
                                    sys::net_tx(&s[..l]);
                                    let req = b"GET / HTTP/1.0\r\nHost: example.com\r\n\r\n";
                                    let mut g = [0u8; 256];
                                    let gl = build_tcp(&mut g, &my_mac, &dmac, &my_ip, &resolved_ip,
                                        tcp_sport, tcp_dport, our_seq, our_ack, 0x18, req); // PSH|ACK
                                    sys::net_tx(&g[..gl]);
                                    our_seq = our_seq.wrapping_add(req.len() as u32);
                                    tcp_state = 2;
                                    sys::write(sys::STDOUT, b"[netd] R6-P13 TCP (Ring-3): handshake complete, sent HTTP GET\n");
                                } else if tcp_state == 2 && payload_len > 0 {
                                    // Response data: ACK it and report the first bytes.
                                    our_ack = seg_seq.wrapping_add(payload_len as u32);
                                    http_bytes += payload_len as u32;
                                    let mut a = [0u8; 64];
                                    let al = build_tcp(&mut a, &my_mac, &dmac, &my_ip, &resolved_ip,
                                        tcp_sport, tcp_dport, our_seq, our_ack, 0x10, &[]); // ACK
                                    sys::net_tx(&a[..al]);
                                    // Show the HTTP status line from the first segment.
                                    let body = &frame[payload_off..payload_off + payload_len.min(48)];
                                    let mut line = [0u8; 48];
                                    let mut k = 0;
                                    for &b in body { if b == b'\r' || b == b'\n' { break; } line[k] = b; k += 1; }
                                    sys::write(sys::STDOUT, b"[netd] R6-P13 TCP (Ring-3): HTTP response \"");
                                    sys::write(sys::STDOUT, &line[..k]);
                                    sys::write(sys::STDOUT, format!("\" ({} bytes so far)\n", http_bytes).as_bytes());
                                    // Tear the connection down (FIN|ACK) and finish.
                                    let mut f = [0u8; 64];
                                    let fl = build_tcp(&mut f, &my_mac, &dmac, &my_ip, &resolved_ip,
                                        tcp_sport, tcp_dport, our_seq, our_ack, 0x11, &[]); // FIN|ACK
                                    sys::net_tx(&f[..fl]);
                                    tcp_state = 3;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            if !consumed {
                sys::net_inject(&frame[..n]); // hand it to the in-kernel stack
            }
        }
        if drained > 0 {
            sys::write(
                sys::STDOUT,
                format!("[netd] RX owner: drained {} frame(s) from the ring + injected to kernel; total={} (arp={} ipv4={})\n",
                    drained, total, arp, ipv4)
                    .as_bytes(),
            );
        }

        // Once the DNS resolver's MAC is known, fire the query (once).
        if !dns_sent {
            if let Some((_, dmac)) = arp_cache[..arp_entries].iter().find(|(i, _)| *i == dns_ip) {
                let mut q = [0u8; 256];
                let qlen = build_dns_query(&mut q, &my_mac, dmac, &my_ip, &dns_ip, dns_txid, dns_query_host);
                sys::net_tx(&q[..qlen]);
                dns_sent = true;
                sys::write(
                    sys::STDOUT,
                    format!("[netd] R6-P11 DNS (Ring-3): sent A-query for {} to {}.{}.{}.{}:53\n",
                        dns_query_host, dns_ip[0], dns_ip[1], dns_ip[2], dns_ip[3]).as_bytes(),
                );
            }
        }

        // Once DNS has resolved the host and the gateway's MAC is known, open a TCP
        // connection (SYN) to it on :80 — all assembled and tracked in Ring-3 (R6-P13).
        if dns_done && tcp_state == 0 && resolved_ip != [0u8; 4] {
            if let Some((_, gw_mac)) = arp_cache[..arp_entries].iter().find(|(i, _)| *i == [10, 0, 2, 2]) {
                let mut syn = [0u8; 64];
                let l = build_tcp(&mut syn, &my_mac, gw_mac, &my_ip, &resolved_ip,
                    tcp_sport, tcp_dport, tcp_isn, 0, 0x02, &[]); // SYN
                sys::net_tx(&syn[..l]);
                tcp_state = 1;
                sys::write(
                    sys::STDOUT,
                    format!("[netd] R6-P13 TCP (Ring-3): SYN -> {}.{}.{}.{}:80\n",
                        resolved_ip[0], resolved_ip[1], resolved_ip[2], resolved_ip[3]).as_bytes(),
                );
            }
        }

        // Sleep (descheduled) until the NIC RX line's event count advances.
        let c = sys::irq_wait(NIC_RX_LINE, rx_last);
        if c >= 0 {
            rx_last = c as u64;
        } else {
            sys::sleep(5);
        }
    }
}

/// Broadcast an ARP request for `target_ip` from (`src_mac`, `src_ip`).
fn send_arp(src_mac: &[u8; 6], src_ip: &[u8; 4], target_ip: &[u8; 4]) {
    let mut arp = [0u8; 60];
    arp[0..6].copy_from_slice(&[0xff; 6]); // dst broadcast
    arp[6..12].copy_from_slice(src_mac);
    arp[12] = 0x08; arp[13] = 0x06; // ethertype ARP
    arp[14] = 0x00; arp[15] = 0x01; // HTYPE Ethernet
    arp[16] = 0x08; arp[17] = 0x00; // PTYPE IPv4
    arp[18] = 6; arp[19] = 4; // HLEN/PLEN
    arp[20] = 0x00; arp[21] = 0x01; // OPER request
    arp[22..28].copy_from_slice(src_mac); // sender HW
    arp[28..32].copy_from_slice(src_ip); // sender IP
    // target HW 0 (32..38)
    arp[38..42].copy_from_slice(target_ip); // target IP
    sys::net_tx(&arp);
}

/// Ones-complement checksum over a header (used for the IPv4 header checksum).
fn ones_complement(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut i = 0;
    while i + 1 < data.len() {
        sum += ((data[i] as u32) << 8) | (data[i + 1] as u32);
        i += 2;
    }
    if i < data.len() {
        sum += (data[i] as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Build an Ethernet+IPv4+UDP+DNS A-query for `host` into `buf`; returns the frame
/// length. The UDP checksum is left 0 (optional for IPv4); the IPv4 header checksum
/// is computed. This is a complete L2/L3/L4 packet assembled in Ring-3.
fn build_dns_query(
    buf: &mut [u8], src_mac: &[u8; 6], dst_mac: &[u8; 6],
    src_ip: &[u8; 4], dst_ip: &[u8; 4], txid: u16, host: &str,
) -> usize {
    // DNS message: 12-byte header + question.
    let mut dns = [0u8; 128];
    dns[0] = (txid >> 8) as u8; dns[1] = txid as u8;
    dns[2] = 0x01; dns[3] = 0x00; // flags: standard query, recursion desired
    dns[4] = 0x00; dns[5] = 0x01; // QDCOUNT = 1
    let mut d = 12;
    for label in host.split('.') {
        dns[d] = label.len() as u8; d += 1;
        for &b in label.as_bytes() { dns[d] = b; d += 1; }
    }
    dns[d] = 0; d += 1;                 // root label
    dns[d] = 0; dns[d + 1] = 1; d += 2; // QTYPE = A
    dns[d] = 0; dns[d + 1] = 1; d += 2; // QCLASS = IN
    let dns_len = d;

    let udp_len = 8 + dns_len;
    let ip_total = 20 + udp_len;
    // Ethernet
    buf[0..6].copy_from_slice(dst_mac);
    buf[6..12].copy_from_slice(src_mac);
    buf[12] = 0x08; buf[13] = 0x00; // IPv4
    // IPv4 header (offset 14)
    let ip = 14;
    buf[ip] = 0x45;                  // version 4, IHL 5
    buf[ip + 1] = 0x00;
    buf[ip + 2] = (ip_total >> 8) as u8; buf[ip + 3] = ip_total as u8;
    buf[ip + 4] = (txid >> 8) as u8; buf[ip + 5] = txid as u8; // identification
    buf[ip + 6] = 0x40; buf[ip + 7] = 0x00; // flags: DF
    buf[ip + 8] = 64;                // TTL
    buf[ip + 9] = 17;                // protocol UDP
    buf[ip + 10] = 0; buf[ip + 11] = 0; // checksum (filled below)
    buf[ip + 12..ip + 16].copy_from_slice(src_ip);
    buf[ip + 16..ip + 20].copy_from_slice(dst_ip);
    let csum = ones_complement(&buf[ip..ip + 20]);
    buf[ip + 10] = (csum >> 8) as u8; buf[ip + 11] = csum as u8;
    // UDP header (offset 34)
    let udp = 34;
    let sport: u16 = 0xC000 | (txid & 0x0FFF);
    buf[udp] = (sport >> 8) as u8; buf[udp + 1] = sport as u8;
    buf[udp + 2] = 0; buf[udp + 3] = 53; // dst port 53
    buf[udp + 4] = (udp_len >> 8) as u8; buf[udp + 5] = udp_len as u8;
    buf[udp + 6] = 0; buf[udp + 7] = 0;  // UDP checksum 0 (optional for IPv4)
    // DNS payload (offset 42)
    buf[42..42 + dns_len].copy_from_slice(&dns[..dns_len]);
    14 + ip_total
}

/// Parse a DNS response from an Ethernet/IPv4/UDP frame. Returns
/// `(rcode, answer_count, first_A_record_ip)` if it is a UDP/53 datagram whose DNS
/// transaction id matches `txid`. The answer IP is `None` if no A record is present.
fn parse_dns_response(frame: &[u8], txid: u16) -> Option<(u8, u16, Option<[u8; 4]>)> {
    if frame.len() < 14 + 20 + 8 + 12 { return None; }
    if frame[12] != 0x08 || frame[13] != 0x00 { return None; } // IPv4
    let ihl = ((frame[14] & 0x0F) as usize) * 4;
    if frame[14 + 9] != 17 { return None; }                    // UDP
    let udp = 14 + ihl;
    if frame.len() < udp + 8 { return None; }
    let sport = ((frame[udp] as u16) << 8) | frame[udp + 1] as u16;
    if sport != 53 { return None; }
    let dns = udp + 8;
    if frame.len() < dns + 12 { return None; }
    let rid = ((frame[dns] as u16) << 8) | frame[dns + 1] as u16;
    if rid != txid { return None; }
    let rcode = frame[dns + 3] & 0x0F;
    let qd = ((frame[dns + 4] as u16) << 8) | frame[dns + 5] as u16;
    let an = ((frame[dns + 6] as u16) << 8) | frame[dns + 7] as u16;
    // Walk past the questions to the answer section.
    let mut p = dns + 12;
    for _ in 0..qd {
        p = skip_dns_name(frame, p)?;
        p = p.checked_add(4)?; // qtype + qclass
    }
    // Scan answers for the first A record (type 1, class IN, rdlength 4).
    let mut found: Option<[u8; 4]> = None;
    for _ in 0..an {
        p = skip_dns_name(frame, p)?;
        if p + 10 > frame.len() { break; }
        let rtype = ((frame[p] as u16) << 8) | frame[p + 1] as u16;
        let rdlen = ((frame[p + 8] as u16) << 8) | frame[p + 9] as u16;
        let rdata = p + 10;
        if rtype == 1 && rdlen == 4 && rdata + 4 <= frame.len() {
            found = Some([frame[rdata], frame[rdata + 1], frame[rdata + 2], frame[rdata + 3]]);
            break;
        }
        p = rdata + rdlen as usize;
    }
    Some((rcode, an, found))
}

/// Advance past a DNS name (label sequence or compression pointer); returns the
/// offset just after it.
fn skip_dns_name(frame: &[u8], mut p: usize) -> Option<usize> {
    loop {
        if p >= frame.len() { return None; }
        let len = frame[p];
        if len == 0 { return Some(p + 1); }
        if len & 0xC0 == 0xC0 { return Some(p + 2); } // compression pointer
        p += 1 + len as usize;
    }
}

/// Build an Ethernet+IPv4+TCP segment into `buf` (R6-P13). `flags` is the TCP flag
/// byte (SYN=0x02, ACK=0x10, PSH=0x08, FIN=0x01). Computes both the IPv4 header
/// checksum and the TCP checksum (over the pseudo-header + segment). Returns the
/// frame length. A complete TCP segment assembled in Ring-3.
fn build_tcp(
    buf: &mut [u8], src_mac: &[u8; 6], dst_mac: &[u8; 6], src_ip: &[u8; 4], dst_ip: &[u8; 4],
    sport: u16, dport: u16, seq: u32, ack: u32, flags: u8, payload: &[u8],
) -> usize {
    let tcp_len = 20 + payload.len();
    let ip_total = 20 + tcp_len;
    // Ethernet
    buf[0..6].copy_from_slice(dst_mac);
    buf[6..12].copy_from_slice(src_mac);
    buf[12] = 0x08; buf[13] = 0x00;
    // IPv4 header (offset 14)
    let ip = 14;
    buf[ip] = 0x45;
    buf[ip + 1] = 0x00;
    buf[ip + 2] = (ip_total >> 8) as u8; buf[ip + 3] = ip_total as u8;
    buf[ip + 4] = 0x00; buf[ip + 5] = 0x00; // id
    buf[ip + 6] = 0x40; buf[ip + 7] = 0x00; // DF
    buf[ip + 8] = 64;                       // TTL
    buf[ip + 9] = 6;                        // protocol TCP
    buf[ip + 10] = 0; buf[ip + 11] = 0;
    buf[ip + 12..ip + 16].copy_from_slice(src_ip);
    buf[ip + 16..ip + 20].copy_from_slice(dst_ip);
    let ipc = ones_complement(&buf[ip..ip + 20]);
    buf[ip + 10] = (ipc >> 8) as u8; buf[ip + 11] = ipc as u8;
    // TCP header (offset 34)
    let t = 34;
    buf[t] = (sport >> 8) as u8; buf[t + 1] = sport as u8;
    buf[t + 2] = (dport >> 8) as u8; buf[t + 3] = dport as u8;
    buf[t + 4..t + 8].copy_from_slice(&seq.to_be_bytes());
    buf[t + 8..t + 12].copy_from_slice(&ack.to_be_bytes());
    buf[t + 12] = 0x50;  // data offset 5 (20 bytes), no options
    buf[t + 13] = flags;
    buf[t + 14] = 0xFF; buf[t + 15] = 0xFF; // window
    buf[t + 16] = 0; buf[t + 17] = 0;       // checksum (filled below)
    buf[t + 18] = 0; buf[t + 19] = 0;       // urgent ptr
    buf[t + 20..t + 20 + payload.len()].copy_from_slice(payload);
    // TCP checksum over pseudo-header (src,dst,zero,proto,tcp_len) + segment.
    let mut sum: u32 = 0;
    let add = |s: &mut u32, hi: u8, lo: u8| { *s += ((hi as u32) << 8) | lo as u32; };
    add(&mut sum, src_ip[0], src_ip[1]); add(&mut sum, src_ip[2], src_ip[3]);
    add(&mut sum, dst_ip[0], dst_ip[1]); add(&mut sum, dst_ip[2], dst_ip[3]);
    add(&mut sum, 0, 6);
    add(&mut sum, (tcp_len >> 8) as u8, tcp_len as u8);
    let seg = &buf[t..t + tcp_len];
    let mut i = 0;
    while i + 1 < seg.len() { add(&mut sum, seg[i], seg[i + 1]); i += 2; }
    if i < seg.len() { add(&mut sum, seg[i], 0); }
    while (sum >> 16) != 0 { sum = (sum & 0xffff) + (sum >> 16); }
    let csum = !(sum as u16);
    buf[t + 16] = (csum >> 8) as u8; buf[t + 17] = csum as u8;
    14 + ip_total
}

/// Parse a TCP segment of *our* connection from an Ethernet/IPv4 frame. Returns
/// `(flags, seq, ack, payload_offset, payload_len)` if it is a TCP segment from
/// `peer_ip:peer_port` to our `local_port`.
fn parse_tcp(frame: &[u8], peer_ip: &[u8; 4], local_port: u16, peer_port: u16)
    -> Option<(u8, u32, u32, usize, usize)>
{
    if frame.len() < 14 + 20 + 20 { return None; }
    if frame[12] != 0x08 || frame[13] != 0x00 { return None; }
    let ihl = ((frame[14] & 0x0F) as usize) * 4;
    if frame[14 + 9] != 6 { return None; }
    if &frame[14 + 12..14 + 16] != &peer_ip[..] { return None; }
    let total = ((frame[14 + 2] as usize) << 8) | frame[14 + 3] as usize;
    let t = 14 + ihl;
    if frame.len() < t + 20 { return None; }
    let sport = ((frame[t] as u16) << 8) | frame[t + 1] as u16;
    let dport = ((frame[t + 2] as u16) << 8) | frame[t + 3] as u16;
    if sport != peer_port || dport != local_port { return None; }
    let seq = u32::from_be_bytes([frame[t + 4], frame[t + 5], frame[t + 6], frame[t + 7]]);
    let ack = u32::from_be_bytes([frame[t + 8], frame[t + 9], frame[t + 10], frame[t + 11]]);
    let data_off = ((frame[t + 12] >> 4) as usize) * 4;
    let flags = frame[t + 13];
    let payload_off = t + data_off;
    let ip_end = 14 + total;
    let payload_len = if ip_end > payload_off { ip_end - payload_off } else { 0 };
    Some((flags, seq, ack, payload_off, payload_len))
}
