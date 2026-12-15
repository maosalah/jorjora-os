//! IPv4 fragmentation (RFC 791 §3.2) and reassembly.
//!
//! Outbound: `ip_send` hands any packet larger than the link MTU (1500 on
//! eth0; loopback never fragments) to `fragment`, which splits the payload on
//! 8-byte boundaries. We only fragment datagrams we originate (no forwarding).
//!
//! Inbound: `ipv4_input` passes every fragment addressed to this host to
//! `reassemble`. Reassembly is bounded:
//!   * at most `MAX_DATAGRAMS` datagrams in progress (the oldest is evicted),
//!     `MAX_FRAGS` fragments each, `MAX_TOTAL_BYTES` buffered overall;
//!   * a datagram not completed within `TIMEOUT_MS` is discarded (with an ICMP
//!     time-exceeded "fragment reassembly time exceeded" if we hold its first
//!     fragment, RFC 792/1122);
//!   * overlapping fragments are never merged: any overlap other than an exact
//!     duplicate discards the whole datagram (the RFC 5722 policy, applied to
//!     IPv4 to defeat overlap-based filter evasion / Teardrop-style attacks);
//!   * the reassembled size may not exceed 65535 bytes.

use alloc::vec::Vec;
use spin::Mutex;

use super::{get_ticks, icmp, stats, IcmpHeader, Ipv4Address, Ipv4Header};

/// Link MTU of eth0 (Ethernet).
pub const ETH_MTU: usize = 1500;
const TIMEOUT_MS: u64 = 30_000;
const MAX_DATAGRAMS: usize = 16;
const MAX_FRAGS: usize = 64;
const MAX_TOTAL_BYTES: usize = 256 * 1024;
const MAX_DATAGRAM: usize = 65535;

struct Reasm {
    src: Ipv4Address,
    dst: Ipv4Address,
    proto: u8,
    id: u16,
    /// Ethernet header of the first fragment to arrive (reused for the
    /// synthesized frame).
    eth: [u8; 14],
    /// Header + first 8 payload bytes of the offset-0 fragment.
    first: Option<Vec<u8>>,
    /// IHL of the offset-0 fragment.
    ihl: usize,
    /// (payload offset, payload), kept sorted by offset.
    frags: Vec<(usize, Vec<u8>)>,
    /// Payload length, known once the last fragment (MF = 0) arrived.
    total: Option<usize>,
    bytes: usize,
    start: u64,
}

static REASM: Mutex<Vec<Reasm>> = Mutex::new(Vec::new());

/// Split `pkt` (a complete IPv4 header + payload) into fragments of at most
/// `mtu` bytes. Returns None when the packet has DF set or the MTU is too
/// small to make progress.
pub fn fragment(pkt: &[u8], mtu: usize) -> Option<Vec<Vec<u8>>> {
    let ihl = ((pkt.first()? & 0x0f) as usize) * 4;
    if ihl < Ipv4Header::HEADER_SIZE || pkt.len() < ihl {
        return None;
    }
    let ff = u16::from_be_bytes([pkt[6], pkt[7]]);
    if ff & 0x4000 != 0 {
        return None; // DF
    }
    let chunk = ((mtu.saturating_sub(ihl)) / 8) * 8;
    if chunk == 0 {
        return None;
    }
    let base_off = (ff & 0x1fff) as usize; // in 8-byte units (re-fragmenting a fragment)
    let orig_mf = ff & 0x2000 != 0;
    let payload = &pkt[ihl..];
    let mut out = Vec::with_capacity(payload.len() / chunk + 1);
    let mut off = 0;
    while off < payload.len() {
        let n = chunk.min(payload.len() - off);
        let last = off + n == payload.len();
        let mut f = Vec::with_capacity(ihl + n);
        f.extend_from_slice(&pkt[..ihl]);
        f.extend_from_slice(&payload[off..off + n]);
        let total = (ihl + n) as u16;
        f[2..4].copy_from_slice(&total.to_be_bytes());
        let mut nff = (base_off + off / 8) as u16 & 0x1fff;
        if !last || orig_mf {
            nff |= 0x2000;
        }
        f[6..8].copy_from_slice(&nff.to_be_bytes());
        f[10] = 0;
        f[11] = 0;
        let c = IcmpHeader::calculate_checksum(&f[..ihl]);
        f[10] = (c >> 8) as u8;
        f[11] = c as u8;
        out.push(f);
        off += n;
    }
    Some(out)
}

fn total_bytes(t: &[Reasm]) -> usize {
    t.iter().map(|r| r.bytes).sum()
}

/// Feed one fragment (`ip` = header + payload, trimmed to total_length) of a
/// datagram addressed to us. Returns the complete datagram as an Ethernet
/// frame once every fragment has arrived.
pub fn reassemble(eth: &[u8], ip: &[u8], ihl: usize) -> Option<Vec<u8>> {
    let iph = Ipv4Header::from_bytes(ip)?;
    let ff = iph.flags_fragment;
    let off = ((ff & 0x1fff) as usize) * 8;
    let mf = ff & 0x2000 != 0;
    let data = &ip[ihl..];
    let fail = |t: &mut Vec<Reasm>, i: Option<usize>| {
        if let Some(i) = i {
            t.remove(i);
        }
        stats::inc(stats::IP_REASM_FAILS);
        None
    };
    let mut t = REASM.lock();
    let idx = t
        .iter()
        .position(|r| r.src == iph.src_ip && r.dst == iph.dest_ip && r.proto == iph.protocol && r.id == iph.identification);
    // Malformed: empty, non-final fragment not a multiple of 8, or past 64 KiB.
    if data.is_empty() || (mf && data.len() % 8 != 0) || off + data.len() + ihl > MAX_DATAGRAM {
        return fail(&mut t, idx);
    }
    let i = match idx {
        Some(i) => i,
        None => {
            if t.len() >= MAX_DATAGRAMS {
                // Evict the oldest datagram in progress.
                if let Some(o) = (0..t.len()).min_by_key(|&k| t[k].start) {
                    t.remove(o);
                    stats::inc(stats::IP_REASM_FAILS);
                }
            }
            let mut e = [0u8; 14];
            e.copy_from_slice(&eth[..14]);
            t.push(Reasm {
                src: iph.src_ip,
                dst: iph.dest_ip,
                proto: iph.protocol,
                id: iph.identification,
                eth: e,
                first: None,
                ihl: 0,
                frags: Vec::new(),
                total: None,
                bytes: 0,
                start: get_ticks(),
            });
            t.len() - 1
        }
    };
    // Overlap check: exact duplicates are ignored, any other overlap kills
    // the datagram.
    let end = off + data.len();
    for (o, d) in t[i].frags.iter() {
        let oe = *o + d.len();
        if off < oe && *o < end {
            if *o == off && d.as_slice() == data {
                return None;
            }
            return fail(&mut t, Some(i));
        }
    }
    if !mf {
        if t[i].total.map_or(false, |tot| tot != end) || t[i].frags.iter().any(|(o, d)| o + d.len() > end) {
            return fail(&mut t, Some(i));
        }
        t[i].total = Some(end);
    } else if t[i].total.map_or(false, |tot| end > tot) {
        return fail(&mut t, Some(i));
    }
    if t[i].frags.len() >= MAX_FRAGS || total_bytes(&t) + data.len() > MAX_TOTAL_BYTES {
        return fail(&mut t, Some(i));
    }
    if off == 0 {
        let keep = (ihl + 8).min(ip.len());
        t[i].first = Some(ip[..keep].to_vec());
        t[i].ihl = ihl;
    }
    let pos = t[i].frags.iter().position(|(o, _)| *o > off).unwrap_or(t[i].frags.len());
    t[i].frags.insert(pos, (off, data.to_vec()));
    t[i].bytes += data.len();

    // Complete?
    let r = &t[i];
    let (Some(total), Some(first)) = (r.total, r.first.as_ref()) else { return None };
    let mut next = 0;
    for (o, d) in r.frags.iter() {
        if *o != next {
            return None;
        }
        next += d.len();
    }
    if next != total {
        return None;
    }
    let hl = r.ihl;
    let mut frame = Vec::with_capacity(14 + hl + total);
    frame.extend_from_slice(&r.eth);
    frame.extend_from_slice(&first[..hl]);
    for (_, d) in r.frags.iter() {
        frame.extend_from_slice(d);
    }
    let h = &mut frame[14..14 + hl];
    h[2..4].copy_from_slice(&((hl + total) as u16).to_be_bytes());
    h[6] = 0;
    h[7] = 0;
    h[10] = 0;
    h[11] = 0;
    let c = IcmpHeader::calculate_checksum(&frame[14..14 + hl]);
    frame[24] = (c >> 8) as u8;
    frame[25] = c as u8;
    t.remove(i);
    stats::inc(stats::IP_REASM_OKS);
    Some(frame)
}

/// Discard datagrams whose reassembly timer expired (from `net_poll`).
pub fn expire(now: u64) {
    let limit = crate::kernel::interrupts::ms_to_ticks(TIMEOUT_MS).max(1);
    let expired: Vec<Vec<u8>> = {
        let mut t = REASM.lock();
        if t.is_empty() {
            return;
        }
        let mut out = Vec::new();
        t.retain(|r| {
            if now.wrapping_sub(r.start) > limit {
                stats::inc(stats::IP_REASM_TIMEOUT);
                stats::inc(stats::IP_REASM_FAILS);
                if let Some(f) = &r.first {
                    out.push(f.clone());
                }
                false
            } else {
                true
            }
        });
        out
    };
    for first in expired {
        // Time exceeded, code 1 = fragment reassembly time exceeded. The quoted
        // header is the first fragment's (offset 0, so it is allowed).
        icmp::send_error(11, 1, &first);
    }
}

/// Datagrams currently being reassembled (diagnostics / self-test).
pub fn pending() -> usize {
    REASM.lock().len()
}
