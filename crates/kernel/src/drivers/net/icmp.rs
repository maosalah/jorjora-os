//! ICMPv4 error messages (RFC 792 / RFC 1122 §3.2.2).
//!
//! Generation (`send_error`): destination unreachable — port unreachable for
//! a UDP datagram to a closed port, protocol unreachable for an unknown IP
//! protocol — and time exceeded (fragment reassembly timeout). Never sent in
//! answer to an ICMP error, a non-first fragment, or a packet whose source or
//! destination is not a unicast address; rate-limited with the echo replies.
//!
//! Handling (`handle_error`): an inbound destination-unreachable or
//! time-exceeded is matched, through the quoted IP header + first 8 bytes of
//! the offending datagram, to the UDP socket / TCP connection that sent it:
//!   * UDP: the socket gets a pending error (`ECONNREFUSED` for port/protocol
//!     unreachable, `EHOSTUNREACH` otherwise) returned by its next receive, and
//!     the report (router, type, code) for `IP_RECVERR` (traceroute);
//!   * TCP: a connection still in SYN_SENT is aborted with that error; an
//!     established one only records it (soft error, RFC 1122 §4.2.3.9). The
//!     quoted sequence number must lie in snd_una..=snd_max (RFC 5927).

use alloc::vec::Vec;

use super::{
    icmp_reply_allowed, ip_send, is_local_addr, select_src, stats, IcmpHeader, IpAddr, Ipv4Address, Ipv4Header,
    SockErr, SocketState, SocketType, NETWORK,
};

pub const DEST_UNREACH: u8 = 3;
pub const TIME_EXCEEDED: u8 = 11;
pub const CODE_PROTO_UNREACH: u8 = 2;
pub const CODE_PORT_UNREACH: u8 = 3;

fn unicast(a: Ipv4Address) -> bool {
    a != Ipv4Address::ZERO && a != Ipv4Address::BROADCAST && a.0[0] < 224
}

/// Send an ICMP error of `icmp_type`/`code` about the received packet `orig`
/// (its IPv4 header + at least the first 8 payload bytes when present).
pub fn send_error(icmp_type: u8, code: u8, orig: &[u8]) {
    let Some(h) = Ipv4Header::from_bytes(orig) else { return };
    let ihl = ((h.version_ihl & 0x0f) as usize) * 4;
    if ihl < Ipv4Header::HEADER_SIZE || orig.len() < ihl {
        return;
    }
    // Only about the first fragment, unicast traffic, and never about an
    // ICMP error (no error storms).
    if h.flags_fragment & 0x1fff != 0 || !unicast(h.src_ip) || !unicast(h.dest_ip) {
        return;
    }
    if h.protocol == Ipv4Header::PROTOCOL_ICMP {
        match orig.get(ihl) {
            Some(&t) if matches!(t, 0 | 8 | 13 | 14 | 15 | 16 | 17 | 18) => {}
            _ => return,
        }
    }
    if !icmp_reply_allowed() {
        return;
    }
    let quote = &orig[..(ihl + 8).min(orig.len())];
    let mut m = Vec::with_capacity(8 + quote.len());
    m.extend_from_slice(&[icmp_type, code, 0, 0, 0, 0, 0, 0]);
    m.extend_from_slice(quote);
    let c = IcmpHeader::calculate_checksum(&m);
    m[2] = (c >> 8) as u8;
    m[3] = c as u8;
    // Reply from the address the packet was sent to when it is ours.
    let src = if is_local_addr(h.dest_ip) {
        IpAddr::V4(h.dest_ip)
    } else {
        match select_src(IpAddr::V4(h.src_ip)) {
            Some(s) => s,
            None => return,
        }
    };
    stats::inc(stats::ICMP_OUT_MSGS);
    stats::inc(if icmp_type == TIME_EXCEEDED { stats::ICMP_OUT_TIME_EXCDS } else { stats::ICMP_OUT_DEST_UNREACHS });
    let _ = ip_send(src, IpAddr::V4(h.src_ip), Ipv4Header::PROTOCOL_ICMP, &m);
}

/// The errno an ICMP error maps to.
pub fn error_for(icmp_type: u8, code: u8) -> SockErr {
    match (icmp_type, code) {
        (DEST_UNREACH, CODE_PROTO_UNREACH) | (DEST_UNREACH, CODE_PORT_UNREACH) => SockErr::Refused,
        (DEST_UNREACH, 4) => SockErr::MsgSize, // fragmentation needed and DF set
        _ => SockErr::HostUnreach,
    }
}

/// Inbound destination-unreachable / time-exceeded from `router`; `msg` is the
/// whole ICMP message (checksum already verified).
pub fn handle_error(router: Ipv4Address, msg: &[u8]) {
    let (t, code) = (msg[0], msg[1]);
    stats::inc(if t == TIME_EXCEEDED { stats::ICMP_IN_TIME_EXCDS } else { stats::ICMP_IN_DEST_UNREACHS });
    let q = &msg[8..];
    let Some(qh) = Ipv4Header::from_bytes(q) else { return };
    let qihl = ((qh.version_ihl & 0x0f) as usize) * 4;
    if qh.version_ihl >> 4 != 4 || qihl < Ipv4Header::HEADER_SIZE || q.len() < qihl + 8 {
        return;
    }
    // It must quote a packet *we* sent.
    if !is_local_addr(qh.src_ip) {
        return;
    }
    let l4 = &q[qihl..];
    let sport = u16::from_be_bytes([l4[0], l4[1]]);
    let dport = u16::from_be_bytes([l4[2], l4[3]]);
    let (src, dst) = (IpAddr::V4(qh.src_ip), IpAddr::V4(qh.dest_ip));
    let err = error_for(t, code);
    let mut net = NETWORK.lock();
    match qh.protocol {
        Ipv4Header::PROTOCOL_UDP => {
            // The socket bound to the quoted source port (connected to the
            // quoted destination, if connected at all).
            if let Some(s) = net.sockets.iter_mut().find(|s| {
                s.socket_type == SocketType::Udp
                    && !s.v6
                    && s.local_port == sport
                    && (s.local.is_unspecified() || s.local == src)
                    && (s.remote_port == 0 || (s.remote == dst && s.remote_port == dport))
            }) {
                if err != SockErr::MsgSize {
                    s.icmp_err = Some(err);
                }
                s.last_icmp = Some((router, t, code));
            }
        }
        Ipv4Header::PROTOCOL_TCP => {
            let seq = u32::from_be_bytes([l4[4], l4[5], l4[6], l4[7]]);
            if let Some(s) = net.sockets.iter_mut().find(|s| {
                s.socket_type == SocketType::Tcp
                    && s.local_port == sport
                    && s.remote_port == dport
                    && s.local == src
                    && s.remote == dst
            }) {
                let una = s.tcb.snd_una;
                let in_flight = seq.wrapping_sub(una) <= s.tcb.snd_max.wrapping_sub(una);
                if !in_flight {
                    return;
                }
                s.last_icmp = Some((router, t, code));
                if err == SockErr::MsgSize {
                    return;
                }
                if s.state == SocketState::SynSent {
                    s.tcb.error = Some(err);
                    s.tcb.rtx_deadline = 0;
                    s.state = SocketState::Closed;
                    stats::inc(stats::TCP_ATTEMPT_FAILS);
                } else {
                    s.icmp_err = Some(err);
                }
            }
        }
        _ => {}
    }
}
