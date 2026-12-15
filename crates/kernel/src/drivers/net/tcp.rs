//! TCP (RFC 793 / 1122 / 5681 / 6298 / 5961 subset) over IPv4 and IPv6.
//!
//! Event-driven: `tcp_input` is called for every received segment by the
//! central demultiplexer (`network::net_poll`), and `tcp_timers` runs the
//! retransmission / TIME_WAIT clocks. The socket syscalls only move bytes in and
//! out of the per-connection buffers (`tcp_read` / `tcp_write`) and never spin;
//! callers block through the restartable-syscall path (`SYS_RETRY`).
//!
//! What is implemented:
//!   * active open (SYN_SENT) and passive open (LISTEN → SYN_RCVD → ESTABLISHED)
//!     with a bounded accept backlog; simultaneous open;
//!   * MSS option (sent and honoured), a 32 KiB receive buffer advertised as the
//!     window, out-of-order reassembly (bounded), window updates on read;
//!   * a 64 KiB send buffer, sliding-window transmission limited by the peer's
//!     window and a congestion window (slow start / congestion avoidance,
//!     fast retransmit on 3 duplicate ACKs), zero-window probing;
//!   * retransmission timer with RTT estimation (Jacobson/Karels, Karn's rule)
//!     and exponential back-off; connection abort after too many retries;
//!   * FIN handshake in both directions (FIN_WAIT_1/2, CLOSING, TIME_WAIT,
//!     CLOSE_WAIT, LAST_ACK), half-close (`shutdown`), TIME_WAIT = 2×MSL;
//!   * RST generation for segments to closed ports / bad ACKs, strict RST and
//!     SYN acceptance with challenge ACKs (RFC 5961);
//!   * close() hands the connection to the kernel ("orphan") so the FIN
//!     exchange completes after the owning fd/process is gone.
//!   * keepalive (SO_KEEPALIVE; TCP_KEEPIDLE / KEEPINTVL / KEEPCNT, defaults
//!     7200 s / 75 s / 9): an idle connection is probed with an empty segment
//!     at snd_una - 1 and dropped (ETIMEDOUT) after KEEPCNT unanswered probes;
//!   * Nagle's algorithm when TCP_NODELAY is cleared (MikroOS defaults to
//!     TCP_NODELAY = 1: small writes go out immediately).
//! Not implemented: window scaling, SACK, timestamps, urgent data.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use super::{
    get_ticks, ip_send, l4_checksum, net_random64, stats, IpAddr, SockErr, Socket, SocketState, SocketType,
    TcpHeader, NETWORK,
};

/// Receive buffer (and thus maximum advertised window).
pub const RCV_BUF_CAP: usize = 32 * 1024;
/// Send buffer.
pub const SND_BUF_CAP: usize = 64 * 1024;
/// Our MSS (Ethernet MTU 1500 - 20 IP - 20 TCP; IPv6 has a 40-byte header).
const MSS_V4: u16 = 1460;
const MSS_V6: u16 = 1440;
/// Default peer MSS when the SYN carries no option (RFC 1122 / RFC 8200).
const DEFAULT_MSS_V4: u16 = 536;
const DEFAULT_MSS_V6: u16 = 1220;
/// Out-of-order segments kept for reassembly.
const OOO_MAX: usize = 16;
/// Retransmission limits.
const SYN_RETRIES: u8 = 5;
const SYNACK_RETRIES: u8 = 4;
const DATA_RETRIES: u8 = 10;
/// Default / max accept backlog.
const BACKLOG_DEFAULT: u8 = 8;
const BACKLOG_MAX: u8 = 32;

fn ms(t: u64) -> u64 {
    crate::kernel::interrupts::ms_to_ticks(t).max(1)
}
fn rto_initial() -> u64 {
    ms(1000)
}
fn rto_min() -> u64 {
    ms(200)
}
fn rto_max() -> u64 {
    ms(30_000)
}
/// 2 × MSL (MSL = 15 s).
fn time_wait_ticks() -> u64 {
    ms(30_000)
}
/// How long an orphaned connection may sit in FIN_WAIT_2 (Linux tcp_fin_timeout).
fn fin_wait2_ticks() -> u64 {
    ms(60_000)
}

#[inline]
fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}
#[inline]
fn seq_le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}
#[inline]
fn seq_gt(a: u32, b: u32) -> bool {
    seq_lt(b, a)
}
#[inline]
fn seq_ge(a: u32, b: u32) -> bool {
    seq_le(b, a)
}

/// Per-connection TCP state (the "TCB"), embedded in `Socket`.
pub struct Tcb {
    pub iss: u32,
    pub snd_una: u32,
    pub snd_nxt: u32,
    /// Highest sequence number sent so far (snd_nxt can be rolled back on RTO).
    pub snd_max: u32,
    pub snd_wnd: u32,
    pub snd_wl1: u32,
    pub snd_wl2: u32,
    pub irs: u32,
    pub rcv_nxt: u32,
    /// Unacknowledged + unsent bytes; `snd_buf[0]` has sequence number `snd_una`.
    pub snd_buf: VecDeque<u8>,
    pub rcv_buf: VecDeque<u8>,
    /// Out-of-order segments: (seq, data, carries FIN).
    pub ooo: Vec<(u32, Vec<u8>, bool)>,
    /// The application shut down its write side: a FIN follows the data.
    pub fin_queued: bool,
    pub fin_acked: bool,
    /// The peer's FIN has been received in order.
    pub peer_fin: bool,
    pub rd_shut: bool,
    /// Effective send MSS.
    pub mss: u16,
    pub rto: u64,
    pub srtt: u64,   // ticks × 8
    pub rttvar: u64, // ticks × 4
    /// RTT measurement in progress: (sequence that must be ACKed, tick sent).
    pub rtt_probe: Option<(u32, u64)>,
    pub rtx_deadline: u64,
    pub rtx_count: u8,
    pub cwnd: u32,
    pub ssthresh: u32,
    pub dup_acks: u8,
    /// TIME_WAIT expiry, or the orphaned FIN_WAIT_2 timeout.
    pub tw_deadline: u64,
    /// Sticky error reported to the application (refused / reset / timed out).
    pub error: Option<SockErr>,
    /// Listener that created this (not yet accepted) connection; 0 = none.
    pub parent: u32,
    /// Listener: established connections waiting for accept().
    pub accept_q: VecDeque<u32>,
    pub backlog: u8,
    /// Closed by its owner; the kernel finishes the teardown and reaps it.
    pub orphan: bool,
    /// The connection reached ESTABLISHED at some point.
    pub was_connected: bool,
    /// Last window we advertised (to send window updates after reads).
    pub last_wnd: u32,
    /// TCP_NODELAY (true = no Nagle; the MikroOS default).
    pub nodelay: bool,
    /// SO_KEEPALIVE and its parameters (seconds / probe count).
    pub keepalive: bool,
    pub ka_idle_s: u32,
    pub ka_intvl_s: u32,
    pub ka_cnt: u8,
    /// Tick of the last segment received (keepalive idle clock; 0 = unset).
    pub last_rx: u64,
    /// Unanswered keepalive probes, and when the next one is due.
    pub ka_sent: u8,
    pub ka_next: u64,
}

impl Tcb {
    pub fn new() -> Self {
        Tcb {
            iss: 0,
            snd_una: 0,
            snd_nxt: 0,
            snd_max: 0,
            snd_wnd: 0,
            snd_wl1: 0,
            snd_wl2: 0,
            irs: 0,
            rcv_nxt: 0,
            snd_buf: VecDeque::new(),
            rcv_buf: VecDeque::new(),
            ooo: Vec::new(),
            fin_queued: false,
            fin_acked: false,
            peer_fin: false,
            rd_shut: false,
            mss: DEFAULT_MSS_V4,
            rto: 0,
            srtt: 0,
            rttvar: 0,
            rtt_probe: None,
            rtx_deadline: 0,
            rtx_count: 0,
            cwnd: 0,
            ssthresh: 0,
            dup_acks: 0,
            tw_deadline: 0,
            error: None,
            parent: 0,
            accept_q: VecDeque::new(),
            backlog: BACKLOG_DEFAULT,
            orphan: false,
            was_connected: false,
            last_wnd: 0,
            nodelay: true,
            keepalive: false,
            ka_idle_s: 7200,
            ka_intvl_s: 75,
            ka_cnt: 9,
            last_rx: 0,
            ka_sent: 0,
            ka_next: 0,
        }
    }

    fn ooo_bytes(&self) -> usize {
        self.ooo.iter().map(|(_, d, _)| d.len()).sum()
    }

    /// Receive window we can currently offer.
    pub fn rcv_wnd(&self) -> u32 {
        RCV_BUF_CAP.saturating_sub(self.rcv_buf.len() + self.ooo_bytes()).min(65535) as u32
    }

    /// Reset the per-connection send machinery for a fresh ISS.
    fn init_send(&mut self, iss: u32, v6: bool) {
        self.iss = iss;
        self.snd_una = iss;
        self.snd_nxt = iss.wrapping_add(1);
        self.snd_max = self.snd_nxt;
        self.rto = rto_initial();
        self.srtt = 0;
        self.rttvar = 0;
        self.rtx_count = 0;
        self.mss = if v6 { DEFAULT_MSS_V6 } else { DEFAULT_MSS_V4 };
        self.ssthresh = 65535;
        self.dup_acks = 0;
        self.rtt_probe = None;
    }

    fn arm_rtx(&mut self, now: u64) {
        self.rtx_deadline = now.wrapping_add(self.rto).max(1);
    }

    /// Sequence number of our FIN (valid while `fin_queued && !fin_acked`).
    fn fin_seq(&self) -> u32 {
        self.snd_una.wrapping_add(self.snd_buf.len() as u32)
    }

    fn fin_sent(&self) -> bool {
        self.fin_queued && !self.fin_acked && seq_gt(self.snd_max, self.fin_seq())
    }

    /// RFC 6298 RTT sample (in ticks).
    fn rtt_sample(&mut self, r: u64) {
        let r = r.max(1);
        if self.srtt == 0 {
            self.srtt = r * 8;
            self.rttvar = r * 2; // (r/2) × 4
        } else {
            let srtt = self.srtt / 8;
            let delta = if srtt > r { srtt - r } else { r - srtt };
            self.rttvar = self.rttvar - self.rttvar / 4 + delta; // ×4 scale: 3/4 var + 1/4 delta×4
            self.srtt = self.srtt - self.srtt / 8 + r; // ×8 scale
        }
        let rto = self.srtt / 8 + (self.rttvar).max(1);
        self.rto = rto.clamp(rto_min(), rto_max());
    }
}

/// One segment to transmit (built under the NETWORK lock, sent after it is
/// released because the output path takes the lock itself).
pub struct OutSeg {
    pub src: IpAddr,
    pub dst: IpAddr,
    pub sport: u16,
    pub dport: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u16,
    pub wnd: u16,
    pub mss: Option<u16>,
    pub data: Vec<u8>,
}

const F_FIN: u16 = TcpHeader::FLAG_FIN;
const F_SYN: u16 = TcpHeader::FLAG_SYN;
const F_RST: u16 = TcpHeader::FLAG_RST;
const F_PSH: u16 = TcpHeader::FLAG_PSH;
const F_ACK: u16 = TcpHeader::FLAG_ACK;

/// Build a segment from socket `s` (uses its current ack / window).
fn mkseg(s: &mut Socket, flags: u16, seq: u32, data: Vec<u8>) -> OutSeg {
    let wnd = s.tcb.rcv_wnd();
    s.tcb.last_wnd = wnd;
    OutSeg {
        src: s.local,
        dst: s.remote,
        sport: s.local_port,
        dport: s.remote_port,
        seq,
        ack: if flags & F_ACK != 0 { s.tcb.rcv_nxt } else { 0 },
        flags,
        wnd: wnd as u16,
        mss: if flags & F_SYN != 0 { Some(if s.local.is_v6() { MSS_V6 } else { MSS_V4 }) } else { None },
        data,
    }
}

fn ack_seg(s: &mut Socket) -> OutSeg {
    let seq = s.tcb.snd_nxt;
    mkseg(s, F_ACK, seq, Vec::new())
}

/// Serialize and transmit segments (call without the NETWORK lock held).
pub fn emit(segs: Vec<OutSeg>) {
    for o in segs {
        stats::inc(stats::TCP_OUT_SEGS);
        if o.flags & F_RST != 0 {
            stats::inc(stats::TCP_OUT_RSTS);
        }
        let hlen = if o.mss.is_some() { 24 } else { 20 };
        let mut t = Vec::with_capacity(hlen + o.data.len());
        t.extend_from_slice(&o.sport.to_be_bytes());
        t.extend_from_slice(&o.dport.to_be_bytes());
        t.extend_from_slice(&o.seq.to_be_bytes());
        t.extend_from_slice(&o.ack.to_be_bytes());
        let off_flags: u16 = (((hlen / 4) as u16) << 12) | (o.flags & 0x01ff);
        t.extend_from_slice(&off_flags.to_be_bytes());
        t.extend_from_slice(&o.wnd.to_be_bytes());
        t.extend_from_slice(&[0, 0, 0, 0]); // checksum, urgent
        if let Some(m) = o.mss {
            t.extend_from_slice(&[2, 4]);
            t.extend_from_slice(&m.to_be_bytes());
        }
        t.extend_from_slice(&o.data);
        let c = l4_checksum(o.src, o.dst, 6, &t);
        t[16] = (c >> 8) as u8;
        t[17] = c as u8;
        let _ = ip_send(o.src, o.dst, 6, &t);
    }
}

/// RST in answer to a segment that matches no connection (RFC 793 "CLOSED").
fn reset_for(src: IpAddr, dst: IpAddr, th: &TcpHeader, seg_len: u32, out: &mut Vec<OutSeg>) {
    let flags = th.data_offset_flags & 0x01ff;
    if flags & F_RST != 0 {
        return;
    }
    let (seq, ack, f) = if flags & F_ACK != 0 {
        (th.ack_num, 0, F_RST)
    } else {
        (0, th.seq_num.wrapping_add(seg_len), F_RST | F_ACK)
    };
    out.push(OutSeg {
        src: dst,
        dst: src,
        sport: th.dest_port,
        dport: th.src_port,
        seq,
        ack,
        flags: f,
        wnd: 0,
        mss: None,
        data: Vec::new(),
    });
}

/// Transmit whatever the windows allow (new data, then our FIN).
fn output(s: &mut Socket, now: u64, out: &mut Vec<OutSeg>) {
    if !matches!(
        s.state,
        SocketState::Established | SocketState::CloseWait | SocketState::FinWait1 | SocketState::LastAck | SocketState::Closing
    ) {
        return;
    }
    loop {
        let t = &s.tcb;
        if t.fin_acked {
            return;
        }
        let off = t.snd_nxt.wrapping_sub(t.snd_una) as usize;
        if off > t.snd_buf.len() {
            return; // FIN already sent (it sits one past the data)
        }
        let avail = t.snd_buf.len() - off;
        let wnd = t.snd_wnd.min(t.cwnd.max(t.mss as u32)) as usize;
        let room = wnd.saturating_sub(off);
        if avail > 0 && room > 0 {
            let n = avail.min(room).min(t.mss as usize);
            // Nagle (RFC 896, only with TCP_NODELAY cleared): hold a sub-MSS
            // segment while earlier data is unacknowledged.
            if !t.nodelay && n < t.mss as usize && off > 0 && !t.fin_queued {
                return;
            }
            let retrans = seq_lt(t.snd_nxt, t.snd_max);
            let data: Vec<u8> = t.snd_buf.range(off..off + n).copied().collect();
            if retrans {
                s.stats.retrans += 1;
                stats::inc(stats::TCP_RETRANS_SEGS);
            } else {
                s.stats.tx_packets += 1;
                s.stats.tx_bytes += n as u64;
            }
            let t = &s.tcb;
            let seq = t.snd_nxt;
            let last = off + n == t.snd_buf.len();
            let flags = F_ACK | if last { F_PSH } else { 0 };
            let seg = mkseg(s, flags, seq, data);
            out.push(seg);
            let t = &mut s.tcb;
            t.snd_nxt = seq.wrapping_add(n as u32);
            if seq_gt(t.snd_nxt, t.snd_max) {
                t.snd_max = t.snd_nxt;
            }
            if t.rtt_probe.is_none() {
                t.rtt_probe = Some((t.snd_nxt, now));
            }
            if t.rtx_deadline == 0 {
                t.arm_rtx(now);
            }
            continue;
        }
        if avail == 0 && t.fin_queued && off == t.snd_buf.len() {
            // All data is out: send our FIN.
            let seq = t.snd_nxt;
            let seg = mkseg(s, F_FIN | F_ACK, seq, Vec::new());
            out.push(seg);
            let t = &mut s.tcb;
            t.snd_nxt = seq.wrapping_add(1);
            if seq_gt(t.snd_nxt, t.snd_max) {
                t.snd_max = t.snd_nxt;
            }
            if t.rtx_deadline == 0 {
                t.arm_rtx(now);
            }
            s.state = match s.state {
                SocketState::Established => SocketState::FinWait1,
                SocketState::CloseWait => SocketState::LastAck,
                st => st,
            };
            return;
        }
        if avail > 0 && t.snd_wnd == 0 && off == 0 && t.rtx_deadline == 0 {
            // Zero window: arm the persist timer (the RTO path sends a probe).
            s.tcb.arm_rtx(now);
        }
        return;
    }
}

/// Retransmission timeout for socket `s`. Returns false if the connection must
/// be dropped silently (unanswered SYN-ACK of a not-yet-accepted connection).
fn on_rto(s: &mut Socket, now: u64, out: &mut Vec<OutSeg>) -> bool {
    s.tcb.rtx_deadline = 0;
    s.tcb.rtt_probe = None; // Karn: no samples from retransmitted data
    match s.state {
        SocketState::SynSent => {
            if s.tcb.rtx_count >= SYN_RETRIES {
                stats::inc(stats::TCP_ATTEMPT_FAILS);
                s.tcb.error = Some(SockErr::TimedOut);
                s.state = SocketState::Closed;
                return true;
            }
            s.tcb.rtx_count += 1;
            s.tcb.rto = (s.tcb.rto * 2).min(rto_max());
            s.stats.retrans += 1;
            stats::inc(stats::TCP_RETRANS_SEGS);
            let iss = s.tcb.iss;
            let seg = mkseg(s, F_SYN, iss, Vec::new());
            out.push(seg);
            s.tcb.arm_rtx(now);
        }
        SocketState::SynReceived => {
            if s.tcb.rtx_count >= SYNACK_RETRIES {
                if s.tcb.parent != 0 {
                    s.state = SocketState::Closed;
                    return false;
                }
                s.tcb.error = Some(SockErr::TimedOut);
                s.state = SocketState::Closed;
                return true;
            }
            s.tcb.rtx_count += 1;
            s.tcb.rto = (s.tcb.rto * 2).min(rto_max());
            let iss = s.tcb.iss;
            let seg = mkseg(s, F_SYN | F_ACK, iss, Vec::new());
            out.push(seg);
            s.tcb.arm_rtx(now);
        }
        SocketState::Established
        | SocketState::CloseWait
        | SocketState::FinWait1
        | SocketState::Closing
        | SocketState::LastAck => {
            let t = &mut s.tcb;
            let outstanding = t.snd_max != t.snd_una;
            let zero_wnd_probe = !outstanding && t.snd_wnd == 0 && !t.snd_buf.is_empty();
            if !outstanding && !zero_wnd_probe {
                return true;
            }
            if zero_wnd_probe {
                // Persist: send one byte beyond the closed window; not counted
                // as a retry, the back-off still applies.
                let b = t.snd_buf[0];
                let seq = t.snd_una;
                t.snd_nxt = seq.wrapping_add(1);
                if seq_gt(t.snd_nxt, t.snd_max) {
                    t.snd_max = t.snd_nxt;
                }
                t.rto = (t.rto * 2).min(rto_max());
                let seg = mkseg(s, F_ACK, seq, alloc::vec![b]);
                out.push(seg);
                s.tcb.arm_rtx(now);
                return true;
            }
            if t.rtx_count >= DATA_RETRIES {
                let seq = t.snd_nxt;
                let rst = mkseg(s, F_RST | F_ACK, seq, Vec::new());
                out.push(rst);
                s.tcb.error = Some(SockErr::TimedOut);
                s.state = SocketState::Closed;
                return true;
            }
            t.rtx_count += 1;
            t.rto = (t.rto * 2).min(rto_max());
            // Congestion response (RFC 5681 §3.1), then go back N.
            let flight = t.snd_max.wrapping_sub(t.snd_una);
            t.ssthresh = (flight / 2).max(2 * t.mss as u32);
            t.cwnd = t.mss as u32;
            t.dup_acks = 0;
            t.snd_nxt = t.snd_una;
            output(s, now, out);
            if s.tcb.rtx_deadline == 0 {
                s.tcb.arm_rtx(now);
            }
        }
        _ => {}
    }
    true
}

/// Fast retransmit of the oldest unacknowledged segment (3 duplicate ACKs).
fn fast_retransmit(s: &mut Socket, out: &mut Vec<OutSeg>) {
    s.stats.retrans += 1;
    stats::inc(stats::TCP_RETRANS_SEGS);
    let t = &mut s.tcb;
    let flight = t.snd_max.wrapping_sub(t.snd_una);
    t.ssthresh = (flight / 2).max(2 * t.mss as u32);
    t.cwnd = t.ssthresh + 3 * t.mss as u32;
    t.rtt_probe = None;
    let n = t.snd_buf.len().min(t.mss as usize);
    let seq = t.snd_una;
    if n > 0 {
        let data: Vec<u8> = t.snd_buf.range(..n).copied().collect();
        let seg = mkseg(s, F_ACK, seq, data);
        out.push(seg);
    } else if t.fin_sent() {
        let seg = mkseg(s, F_FIN | F_ACK, seq, Vec::new());
        out.push(seg);
    }
}

/// Parse the MSS option out of a SYN's option bytes.
fn parse_mss(opts: &[u8]) -> Option<u16> {
    let mut i = 0;
    while i < opts.len() {
        match opts[i] {
            0 => break,
            1 => i += 1,
            kind => {
                let len = *opts.get(i + 1)? as usize;
                if len < 2 || i + len > opts.len() {
                    break;
                }
                if kind == 2 && len == 4 {
                    return Some(u16::from_be_bytes([opts[i + 2], opts[i + 3]]));
                }
                i += len;
            }
        }
    }
    None
}

fn set_peer_mss(s: &mut Socket, opt: Option<u16>) {
    let ours = if s.local.is_v6() { MSS_V6 } else { MSS_V4 };
    let def = if s.local.is_v6() { DEFAULT_MSS_V6 } else { DEFAULT_MSS_V4 };
    s.tcb.mss = opt.unwrap_or(def).clamp(64, ours);
    s.tcb.cwnd = (s.tcb.mss as u32) * 10; // RFC 6928 initial window
}

/// Accept in-order data (and FIN) into the receive buffer, then drain any
/// out-of-order segments that became contiguous. Returns true if the FIN was
/// consumed.
fn accept_data(t: &mut Tcb, mut seq: u32, mut data: &[u8], mut fin: bool) -> bool {
    // Trim anything we already have.
    if seq_lt(seq, t.rcv_nxt) {
        let skip = t.rcv_nxt.wrapping_sub(seq) as usize;
        if skip > data.len() {
            return false; // pure duplicate (incl. an old FIN)
        }
        data = &data[skip..];
        seq = t.rcv_nxt;
    }
    // Trim to the window.
    let wnd = t.rcv_wnd() as usize;
    let off = seq.wrapping_sub(t.rcv_nxt) as usize;
    if off >= wnd && !data.is_empty() {
        return false;
    }
    if off + data.len() > wnd {
        data = &data[..wnd - off];
        fin = false;
    }
    if seq != t.rcv_nxt {
        // Out of order: keep it for later (bounded).
        if !data.is_empty() && t.ooo.len() < OOO_MAX && !t.ooo.iter().any(|(s, _, _)| *s == seq) {
            t.ooo.push((seq, data.to_vec(), fin));
        }
        return false;
    }
    if !t.rd_shut {
        t.rcv_buf.extend(data.iter().copied());
    }
    t.rcv_nxt = t.rcv_nxt.wrapping_add(data.len() as u32);
    if fin {
        t.rcv_nxt = t.rcv_nxt.wrapping_add(1);
        t.ooo.clear();
        return true;
    }
    // Reassembly.
    loop {
        let pos = t.ooo.iter().position(|(s, d, f)| {
            seq_le(*s, t.rcv_nxt) && (seq_gt(s.wrapping_add(d.len() as u32), t.rcv_nxt) || (*f && s.wrapping_add(d.len() as u32) == t.rcv_nxt))
        });
        let Some(i) = pos else { break };
        let (s, d, f) = t.ooo.swap_remove(i);
        let skip = t.rcv_nxt.wrapping_sub(s) as usize;
        let rest = &d[skip.min(d.len())..];
        if !t.rd_shut {
            t.rcv_buf.extend(rest.iter().copied());
        }
        t.rcv_nxt = t.rcv_nxt.wrapping_add(rest.len() as u32);
        if f {
            t.rcv_nxt = t.rcv_nxt.wrapping_add(1);
            t.ooo.clear();
            return true;
        }
    }
    // Drop stale fragments wholly below rcv_nxt.
    let rn = t.rcv_nxt;
    t.ooo.retain(|(s, d, _)| seq_gt(s.wrapping_add(d.len() as u32), rn));
    false
}

/// Entry point for every TCP segment addressed to this host. `seg` is the TCP
/// header + payload with an already verified checksum.
pub fn tcp_input(src: IpAddr, dst: IpAddr, seg: &[u8]) {
    let th = match TcpHeader::from_bytes(seg) {
        Some(t) => t,
        None => return,
    };
    let doff = (((th.data_offset_flags >> 12) & 0x0f) as usize) * 4;
    if doff < TcpHeader::HEADER_SIZE || doff > seg.len() {
        return;
    }
    let flags = th.data_offset_flags & 0x01ff;
    let payload = &seg[doff..];
    let opts = &seg[TcpHeader::HEADER_SIZE..doff];
    let seg_len = payload.len() as u32 + (flags & F_SYN != 0) as u32 + (flags & F_FIN != 0) as u32;
    let now = get_ticks();
    let mut out = Vec::new();
    stats::inc(stats::TCP_IN_SEGS);
    {
        let mut net = NETWORK.lock();
        let conn = net.sockets.iter().position(|s| {
            s.socket_type == SocketType::Tcp
                && !matches!(s.state, SocketState::Listen | SocketState::Closed)
                && s.local_port == th.dest_port
                && s.remote_port == th.src_port
                && s.remote == src
                && s.local == dst
        });
        match conn {
            Some(i) => {
                {
                    let s = &mut net.sockets[i];
                    s.stats.rx_packets += 1;
                    s.stats.rx_bytes += payload.len() as u64;
                    s.tcb.last_rx = now;
                    s.tcb.ka_sent = 0;
                    if flags & F_RST != 0 && matches!(s.state, SocketState::Established | SocketState::CloseWait) {
                        stats::inc(stats::TCP_ESTAB_RESETS);
                    }
                }
                let promote = segment_arrives(&mut net.sockets[i], &th, flags, opts, payload, seg_len, now, &mut out);
                if let Some(parent) = promote {
                    let child = net.sockets[i].id;
                    match net.sockets.iter_mut().find(|s| s.id == parent && s.state == SocketState::Listen) {
                        Some(l) => l.tcb.accept_q.push_back(child),
                        None => net.sockets[i].tcb.orphan = true,
                    }
                }
            }
            None => {
                let li = net.sockets.iter().position(|s| {
                    s.socket_type == SocketType::Tcp
                        && s.state == SocketState::Listen
                        && s.local_port == th.dest_port
                        && s.local.is_v6() == dst.is_v6()
                        && (s.local.is_unspecified() || s.local == dst)
                });
                match li {
                    Some(l) => listen_input(&mut net, l, src, dst, &th, flags, opts, seg_len, now, &mut out),
                    None => reset_for(src, dst, &th, seg_len, &mut out),
                }
            }
        }
    }
    emit(out);
}

#[allow(clippy::too_many_arguments)]
fn listen_input(
    net: &mut super::NetworkStack,
    l: usize,
    src: IpAddr,
    dst: IpAddr,
    th: &TcpHeader,
    flags: u16,
    opts: &[u8],
    seg_len: u32,
    now: u64,
    out: &mut Vec<OutSeg>,
) {
    if flags & F_RST != 0 {
        return;
    }
    if flags & F_ACK != 0 {
        reset_for(src, dst, th, seg_len, out);
        return;
    }
    if flags & F_SYN == 0 {
        return;
    }
    let lid = net.sockets[l].id;
    let backlog = net.sockets[l].tcb.backlog as usize;
    let pending = net
        .sockets
        .iter()
        .filter(|s| s.tcb.parent == lid && s.state != SocketState::Closed)
        .count();
    if pending >= backlog {
        return; // queue full: drop the SYN, the client retries
    }
    let v6 = net.sockets[l].v6;
    let id = net.create_socket(SocketType::Tcp);
    let s = match net.get_socket_mut(id) {
        Some(s) => s,
        None => return,
    };
    s.v6 = v6;
    s.local = dst;
    s.local_port = th.dest_port;
    s.remote = src;
    s.remote_port = th.src_port;
    s.tcb.parent = lid;
    s.tcb.init_send(net_random64() as u32, dst.is_v6());
    s.tcb.irs = th.seq_num;
    s.tcb.rcv_nxt = th.seq_num.wrapping_add(1);
    s.tcb.snd_wnd = th.window as u32;
    s.tcb.snd_wl1 = th.seq_num;
    set_peer_mss(s, parse_mss(opts));
    s.state = SocketState::SynReceived;
    s.tcb.last_rx = now;
    // Inherit the listener's socket options.
    let lopts = net.sockets[l].tcb.nodelay;
    let lka = (net.sockets[l].tcb.keepalive, net.sockets[l].tcb.ka_idle_s, net.sockets[l].tcb.ka_intvl_s, net.sockets[l].tcb.ka_cnt);
    let Some(s) = net.get_socket_mut(id) else { return };
    s.tcb.nodelay = lopts;
    (s.tcb.keepalive, s.tcb.ka_idle_s, s.tcb.ka_intvl_s, s.tcb.ka_cnt) = lka;
    stats::inc(stats::TCP_PASSIVE_OPENS);
    let iss = s.tcb.iss;
    let seg = mkseg(s, F_SYN | F_ACK, iss, Vec::new());
    out.push(seg);
    s.tcb.arm_rtx(now);
}

/// RFC 793 "SEGMENT ARRIVES" for a synchronized or SYN_SENT connection.
/// Returns Some(listener id) when a passive connection just became established
/// (the caller queues it for accept()).
#[allow(clippy::too_many_arguments)]
fn segment_arrives(
    s: &mut Socket,
    th: &TcpHeader,
    flags: u16,
    opts: &[u8],
    payload: &[u8],
    seg_len: u32,
    now: u64,
    out: &mut Vec<OutSeg>,
) -> Option<u32> {
    let seq = th.seq_num;
    let ack = th.ack_num;
    let has_ack = flags & F_ACK != 0;

    if s.state == SocketState::SynSent {
        let mut ack_ok = false;
        if has_ack {
            if seq_le(ack, s.tcb.iss) || seq_gt(ack, s.tcb.snd_max) {
                if flags & F_RST == 0 {
                    out.push(OutSeg {
                        src: s.local,
                        dst: s.remote,
                        sport: s.local_port,
                        dport: s.remote_port,
                        seq: ack,
                        ack: 0,
                        flags: F_RST,
                        wnd: 0,
                        mss: None,
                        data: Vec::new(),
                    });
                }
                return None;
            }
            ack_ok = true;
        }
        if flags & F_RST != 0 {
            if ack_ok {
                stats::inc(stats::TCP_ATTEMPT_FAILS);
                s.tcb.error = Some(SockErr::Refused);
                s.state = SocketState::Closed;
                s.tcb.rtx_deadline = 0;
            }
            return None;
        }
        if flags & F_SYN != 0 {
            s.tcb.irs = seq;
            s.tcb.rcv_nxt = seq.wrapping_add(1);
            s.tcb.snd_wnd = th.window as u32;
            s.tcb.snd_wl1 = seq;
            s.tcb.snd_wl2 = ack;
            set_peer_mss(s, parse_mss(opts));
            if ack_ok {
                if s.tcb.rtx_count == 0 {
                    if let Some((_, t0)) = s.tcb.rtt_probe {
                        s.tcb.rtt_sample(now.wrapping_sub(t0));
                    }
                }
                s.tcb.rtt_probe = None;
                if s.tcb.srtt == 0 {
                    // The SYN was retransmitted (no RTT sample): don't carry the
                    // backed-off RTO into the data phase (RFC 6298 §5.7).
                    s.tcb.rto = rto_initial();
                }
                s.tcb.snd_una = ack;
                s.tcb.rtx_deadline = 0;
                s.tcb.rtx_count = 0;
                s.state = SocketState::Established;
                s.tcb.was_connected = true;
                out.push(ack_seg(s));
                output(s, now, out);
            } else {
                // Simultaneous open.
                s.state = SocketState::SynReceived;
                let iss = s.tcb.iss;
                let seg = mkseg(s, F_SYN | F_ACK, iss, Vec::new());
                out.push(seg);
            }
        }
        return None;
    }

    // ── Sequence acceptability (RFC 793 p.69) ──
    let rcv_wnd = s.tcb.rcv_wnd();
    let rn = s.tcb.rcv_nxt;
    let in_wnd = |x: u32| seq_le(rn, x) && seq_lt(x, rn.wrapping_add(rcv_wnd));
    let mut payload = payload;
    let mut fin = flags & F_FIN != 0;
    let acceptable = if seg_len == 0 {
        if rcv_wnd == 0 { seq == rn } else { in_wnd(seq) }
    } else if rcv_wnd == 0 {
        // Closed window: still process the ACK/RST of a segment at rcv_nxt.
        if seq == rn {
            payload = &[];
            fin = false;
            true
        } else {
            false
        }
    } else {
        in_wnd(seq) || in_wnd(seq.wrapping_add(seg_len - 1))
    };
    if !acceptable {
        if flags & F_RST == 0 {
            if s.state == SocketState::TimeWait && fin {
                s.tcb.tw_deadline = now.wrapping_add(time_wait_ticks());
            }
            out.push(ack_seg(s));
        }
        return None;
    }

    // ── RST (RFC 5961 §3: exact match resets, in-window gets a challenge ACK) ──
    if flags & F_RST != 0 {
        if seq == rn {
            s.tcb.rtx_deadline = 0;
            if s.state == SocketState::SynReceived && s.tcb.parent != 0 {
                s.state = SocketState::Closed;
                return None;
            }
            if !matches!(s.state, SocketState::TimeWait | SocketState::LastAck | SocketState::Closing) {
                s.tcb.error = Some(if s.state == SocketState::SynReceived {
                    SockErr::Refused
                } else {
                    SockErr::Reset
                });
            }
            s.tcb.snd_buf.clear();
            s.state = SocketState::Closed;
        } else {
            out.push(ack_seg(s));
        }
        return None;
    }

    // ── SYN in a synchronized state: challenge ACK (RFC 5961 §4) ──
    if flags & F_SYN != 0 {
        out.push(ack_seg(s));
        return None;
    }
    if !has_ack {
        return None;
    }

    // ── ACK ──
    let mut promote = None;
    if s.state == SocketState::SynReceived {
        if seq_lt(s.tcb.snd_una, ack) && seq_le(ack, s.tcb.snd_max) {
            s.tcb.snd_una = s.tcb.iss.wrapping_add(1);
            s.tcb.snd_wnd = th.window as u32;
            s.tcb.snd_wl1 = seq;
            s.tcb.snd_wl2 = ack;
            s.tcb.rtx_deadline = 0;
            s.tcb.rtx_count = 0;
            s.tcb.rto = rto_initial();
            s.state = SocketState::Established;
            s.tcb.was_connected = true;
            if s.tcb.parent != 0 {
                promote = Some(s.tcb.parent);
            }
        } else {
            out.push(OutSeg {
                src: s.local,
                dst: s.remote,
                sport: s.local_port,
                dport: s.remote_port,
                seq: ack,
                ack: 0,
                flags: F_RST,
                wnd: 0,
                mss: None,
                data: Vec::new(),
            });
            return None;
        }
    }

    if seq_gt(ack, s.tcb.snd_max) {
        out.push(ack_seg(s)); // ACKs something we never sent
        return promote;
    }
    let old_wnd = s.tcb.snd_wnd;
    if seq_gt(ack, s.tcb.snd_una) {
        let t = &mut s.tcb;
        let acked = ack.wrapping_sub(t.snd_una) as usize;
        let data_acked = acked.min(t.snd_buf.len());
        t.snd_buf.drain(..data_acked);
        if acked > data_acked && t.fin_queued {
            t.fin_acked = true;
        }
        t.snd_una = ack;
        if seq_lt(t.snd_nxt, ack) {
            t.snd_nxt = ack;
        }
        if let Some((pseq, t0)) = t.rtt_probe {
            if seq_ge(ack, pseq) {
                t.rtt_sample(now.wrapping_sub(t0));
                t.rtt_probe = None;
            }
        }
        t.rtx_count = 0;
        // Congestion window growth.
        let mss = t.mss as u32;
        if t.dup_acks >= 3 {
            t.cwnd = t.ssthresh.max(mss); // leave fast recovery
        } else if t.cwnd < t.ssthresh {
            t.cwnd = t.cwnd.saturating_add(mss.min(acked as u32));
        } else {
            t.cwnd = t.cwnd.saturating_add((mss * mss / t.cwnd.max(1)).max(1));
        }
        t.cwnd = t.cwnd.min(SND_BUF_CAP as u32 * 2);
        t.dup_acks = 0;
        if t.snd_una == t.snd_max {
            t.rtx_deadline = 0;
        } else {
            t.arm_rtx(now);
        }
    } else if ack == s.tcb.snd_una
        && payload.is_empty()
        && !fin
        && th.window as u32 == old_wnd
        && s.tcb.snd_max != s.tcb.snd_una
    {
        s.tcb.dup_acks = s.tcb.dup_acks.saturating_add(1);
        if s.tcb.dup_acks == 3 {
            fast_retransmit(s, out);
        } else if s.tcb.dup_acks > 3 {
            s.tcb.cwnd = s.tcb.cwnd.saturating_add(s.tcb.mss as u32);
        }
    }
    // Window update (RFC 793 SND.WL1/WL2 rule).
    if seq_lt(s.tcb.snd_wl1, seq) || (s.tcb.snd_wl1 == seq && seq_le(s.tcb.snd_wl2, ack)) {
        s.tcb.snd_wnd = th.window as u32;
        s.tcb.snd_wl1 = seq;
        s.tcb.snd_wl2 = ack;
        if s.tcb.snd_wnd > 0 && old_wnd == 0 && s.tcb.snd_una == s.tcb.snd_max {
            s.tcb.rtx_deadline = 0; // window reopened: stop probing
        }
    }
    // Our FIN acknowledged?
    if s.tcb.fin_acked {
        match s.state {
            SocketState::FinWait1 => {
                s.state = SocketState::FinWait2;
                if s.tcb.orphan {
                    s.tcb.tw_deadline = now.wrapping_add(fin_wait2_ticks());
                }
            }
            SocketState::Closing => {
                s.state = SocketState::TimeWait;
                s.tcb.tw_deadline = now.wrapping_add(time_wait_ticks());
            }
            SocketState::LastAck => {
                s.state = SocketState::Closed;
                s.tcb.rtx_deadline = 0;
                return promote;
            }
            _ => {}
        }
    }

    // ── Data and FIN ──
    if matches!(s.state, SocketState::Established | SocketState::FinWait1 | SocketState::FinWait2)
        && (!payload.is_empty() || fin)
    {
        let got_fin = accept_data(&mut s.tcb, seq, payload, fin);
        if got_fin {
            s.tcb.peer_fin = true;
            s.state = match s.state {
                SocketState::Established => SocketState::CloseWait,
                SocketState::FinWait1 => {
                    if s.tcb.fin_acked {
                        s.tcb.tw_deadline = now.wrapping_add(time_wait_ticks());
                        SocketState::TimeWait
                    } else {
                        SocketState::Closing
                    }
                }
                SocketState::FinWait2 => {
                    s.tcb.tw_deadline = now.wrapping_add(time_wait_ticks());
                    SocketState::TimeWait
                }
                st => st,
            };
        }
        out.push(ack_seg(s));
    } else if fin && s.state == SocketState::TimeWait {
        s.tcb.tw_deadline = now.wrapping_add(time_wait_ticks());
        out.push(ack_seg(s));
    }

    output(s, now, out);
    promote
}

/// Run retransmission / TIME_WAIT timers and reap finished connections.
pub fn tcp_timers(now: u64) {
    let mut out = Vec::new();
    {
        let mut net = NETWORK.lock();
        let mut dead: Vec<u32> = Vec::new();
        for s in net.sockets.iter_mut() {
            if s.socket_type != SocketType::Tcp {
                continue;
            }
            let t = &s.tcb;
            if t.rtx_deadline != 0 && now.wrapping_sub(t.rtx_deadline) < (1 << 62) {
                if !on_rto(s, now, &mut out) {
                    dead.push(s.id);
                    continue;
                }
            }
            keepalive(s, now, &mut out);
            match s.state {
                SocketState::TimeWait if now.wrapping_sub(s.tcb.tw_deadline) < (1 << 62) => {
                    s.state = SocketState::Closed;
                }
                SocketState::FinWait2
                    if s.tcb.orphan && s.tcb.tw_deadline != 0 && now.wrapping_sub(s.tcb.tw_deadline) < (1 << 62) =>
                {
                    s.state = SocketState::Closed;
                }
                _ => {}
            }
            if s.state == SocketState::Closed && (s.tcb.orphan || s.tcb.parent != 0) {
                dead.push(s.id);
            }
        }
        if !dead.is_empty() {
            net.sockets.retain(|s| !dead.contains(&s.id));
            for s in net.sockets.iter_mut() {
                if s.state == SocketState::Listen {
                    s.tcb.accept_q.retain(|c| !dead.contains(c));
                }
            }
        }
    }
    emit(out);
}

/// Keepalive clock for one connection (RFC 1122 §4.2.3.6): after `ka_idle_s`
/// without any segment from the peer, send a probe every `ka_intvl_s`; give
/// up (ETIMEDOUT + RST) after `ka_cnt` unanswered probes. Only while idle —
/// outstanding data is covered by the retransmission timer.
fn keepalive(s: &mut Socket, now: u64, out: &mut Vec<OutSeg>) {
    if !s.tcb.keepalive || !matches!(s.state, SocketState::Established | SocketState::CloseWait) {
        return;
    }
    let t = &mut s.tcb;
    if t.snd_una != t.snd_max || !t.snd_buf.is_empty() {
        t.ka_sent = 0;
        return;
    }
    if t.last_rx == 0 {
        t.last_rx = now;
    }
    let due = if t.ka_sent == 0 {
        now.wrapping_sub(t.last_rx) >= ms(t.ka_idle_s as u64 * 1000)
    } else {
        now.wrapping_sub(t.ka_next) < (1 << 62)
    };
    if !due {
        return;
    }
    if t.ka_sent >= t.ka_cnt {
        stats::inc(stats::TCP_KEEPALIVE_DROPS);
        let seq = t.snd_nxt;
        let rst = mkseg(s, F_RST | F_ACK, seq, Vec::new());
        out.push(rst);
        s.tcb.error = Some(SockErr::TimedOut);
        s.tcb.rtx_deadline = 0;
        s.state = SocketState::Closed;
        return;
    }
    t.ka_sent += 1;
    t.ka_next = now.wrapping_add(ms(t.ka_intvl_s as u64 * 1000));
    stats::inc(stats::TCP_KEEPALIVE_PROBES);
    let seq = t.snd_una.wrapping_sub(1);
    let probe = mkseg(s, F_ACK, seq, Vec::new());
    out.push(probe);
}

/// Copy up to `max` buffered bytes without consuming them (MSG_PEEK).
pub fn tcp_peek(id: u32, max: usize) -> Result<Vec<u8>, SockErr> {
    let net = NETWORK.lock();
    let s = net.get_socket(id).ok_or(SockErr::BadSock)?;
    let t = &s.tcb;
    if !t.rcv_buf.is_empty() && max > 0 {
        let n = max.min(t.rcv_buf.len());
        return Ok(t.rcv_buf.range(..n).copied().collect());
    }
    if t.peer_fin || t.rd_shut || (s.state == SocketState::Closed && t.was_connected) {
        return Ok(Vec::new());
    }
    if let Some(e) = t.error {
        return Err(e);
    }
    match s.state {
        SocketState::Established | SocketState::FinWait1 | SocketState::FinWait2 | SocketState::SynSent | SocketState::SynReceived => {
            Err(SockErr::Again)
        }
        _ => Err(SockErr::NotConn),
    }
}

// ── Socket-call side (all non-blocking; the syscall layer turns Again into
//    SYS_RETRY) ────────────────────────────────────────────────────────────────

/// Start (first call) or check (re-runs) an active open to `dst:port`.
/// Ok(true) = established, Ok(false) = still in progress.
pub fn tcp_connect_step(id: u32, dst: IpAddr, port: u16) -> Result<bool, SockErr> {
    let now = get_ticks();
    let mut out = Vec::new();
    let res = {
        let src = {
            // Source address (route lookup takes the NETWORK lock: do it first).
            super::select_src(dst)
        };
        let mut net = NETWORK.lock();
        let need_port = match net.get_socket(id) {
            Some(s) => s.local_port == 0,
            None => return Err(SockErr::BadSock),
        };
        let eph = if need_port { net.alloc_ephemeral_port() } else { 0 };
        let s = net.get_socket_mut(id).ok_or(SockErr::BadSock)?;
        match s.state {
            SocketState::Established | SocketState::CloseWait => Ok(true),
            SocketState::SynSent | SocketState::SynReceived => Ok(false),
            SocketState::Closed => {
                if let Some(e) = s.tcb.error.take() {
                    Err(e)
                } else if s.tcb.was_connected {
                    Err(SockErr::NotConn)
                } else if s.v6 != dst.is_v6() {
                    Err(SockErr::Inval)
                } else {
                    match src {
                        None => Err(SockErr::NetUnreach),
                        Some(src) => {
                            if need_port {
                                s.local_port = eph;
                            }
                            if s.local.is_unspecified() || s.local.is_v6() != src.is_v6() {
                                s.local = src;
                            }
                            s.remote = dst;
                            s.remote_port = port;
                            s.tcb = Tcb::new();
                            s.tcb.init_send(net_random64() as u32, dst.is_v6());
                            s.state = SocketState::SynSent;
                            stats::inc(stats::TCP_ACTIVE_OPENS);
                            let iss = s.tcb.iss;
                            s.tcb.rtt_probe = Some((iss.wrapping_add(1), now));
                            let seg = mkseg(s, F_SYN, iss, Vec::new());
                            out.push(seg);
                            s.tcb.arm_rtx(now);
                            Ok(false)
                        }
                    }
                }
            }
            SocketState::Listen => Err(SockErr::Inval),
            _ => Err(SockErr::IsConn),
        }
    };
    emit(out);
    res
}

/// Put a bound TCP socket into LISTEN.
pub fn tcp_listen(id: u32, backlog: u64) -> Result<(), SockErr> {
    let mut net = NETWORK.lock();
    let s = net.get_socket_mut(id).ok_or(SockErr::BadSock)?;
    if s.socket_type != SocketType::Tcp {
        return Err(SockErr::Inval);
    }
    match s.state {
        SocketState::Listen => {}
        SocketState::Closed if !s.tcb.was_connected => {
            if s.local_port == 0 {
                return Err(SockErr::Inval);
            }
            s.state = SocketState::Listen;
        }
        _ => return Err(SockErr::IsConn),
    }
    s.tcb.backlog = if backlog == 0 { BACKLOG_DEFAULT } else { (backlog.min(BACKLOG_MAX as u64)) as u8 };
    Ok(())
}

/// Take one established connection off a listener's queue.
/// Ok(None) = nothing pending yet.
pub fn tcp_accept(id: u32) -> Result<Option<(u32, IpAddr, u16)>, SockErr> {
    let mut net = NETWORK.lock();
    let l = net.get_socket_mut(id).ok_or(SockErr::BadSock)?;
    if l.state != SocketState::Listen {
        return Err(SockErr::Inval);
    }
    loop {
        let child = match net.get_socket_mut(id).and_then(|l| l.tcb.accept_q.pop_front()) {
            Some(c) => c,
            None => return Ok(None),
        };
        if let Some(c) = net.get_socket_mut(child) {
            c.tcb.parent = 0;
            return Ok(Some((child, c.remote, c.remote_port)));
        }
    }
}

/// Queue bytes for transmission. Returns how many were accepted (Again when
/// the send buffer is full).
pub fn tcp_write(id: u32, data: &[u8]) -> Result<usize, SockErr> {
    if data.is_empty() {
        return Ok(0);
    }
    let now = get_ticks();
    let mut out = Vec::new();
    let r = {
        let mut net = NETWORK.lock();
        let s = net.get_socket_mut(id).ok_or(SockErr::BadSock)?;
        if let Some(e) = s.tcb.error {
            Err(e)
        } else if s.tcb.fin_queued {
            Err(SockErr::Pipe)
        } else {
            match s.state {
                SocketState::Established | SocketState::CloseWait => {
                    let room = SND_BUF_CAP.saturating_sub(s.tcb.snd_buf.len());
                    if room == 0 {
                        Err(SockErr::Again)
                    } else {
                        let n = room.min(data.len());
                        s.tcb.snd_buf.extend(data[..n].iter().copied());
                        output(s, now, &mut out);
                        Ok(n)
                    }
                }
                SocketState::SynSent | SocketState::SynReceived => Err(SockErr::Again),
                SocketState::Closed if s.tcb.was_connected => Err(SockErr::Pipe),
                _ => Err(SockErr::NotConn),
            }
        }
    };
    emit(out);
    r
}

/// Read up to `max` buffered bytes. Ok(empty) = end of stream.
pub fn tcp_read(id: u32, max: usize) -> Result<Vec<u8>, SockErr> {
    let mut out = Vec::new();
    let r = {
        let mut net = NETWORK.lock();
        let s = net.get_socket_mut(id).ok_or(SockErr::BadSock)?;
        if !s.tcb.rcv_buf.is_empty() && max > 0 {
            let n = max.min(s.tcb.rcv_buf.len());
            let data: Vec<u8> = s.tcb.rcv_buf.drain(..n).collect();
            // Window update once the window re-opens by at least one MSS / half
            // the buffer (avoids silly-window updates).
            let wnd = s.tcb.rcv_wnd();
            let mss = s.tcb.mss as u32;
            let opened = wnd.saturating_sub(s.tcb.last_wnd);
            if matches!(s.state, SocketState::Established | SocketState::FinWait1 | SocketState::FinWait2)
                && ((s.tcb.last_wnd < mss && wnd >= mss) || opened >= (RCV_BUF_CAP / 2) as u32)
            {
                out.push(ack_seg(s));
            }
            Ok(data)
        } else if s.tcb.peer_fin || s.tcb.rd_shut {
            Ok(Vec::new())
        } else if let Some(e) = s.tcb.error {
            Err(e)
        } else {
            match s.state {
                SocketState::Established
                | SocketState::FinWait1
                | SocketState::FinWait2
                | SocketState::SynSent
                | SocketState::SynReceived => Err(SockErr::Again),
                SocketState::Closed if s.tcb.was_connected => Ok(Vec::new()),
                _ => Err(SockErr::NotConn),
            }
        }
    };
    emit(out);
    r
}

/// shutdown(): bit0 = no more reads, bit1 = no more writes (send FIN).
pub fn tcp_shutdown(id: u32, how: u64) -> Result<(), SockErr> {
    let now = get_ticks();
    let mut out = Vec::new();
    {
        let mut net = NETWORK.lock();
        let s = net.get_socket_mut(id).ok_or(SockErr::BadSock)?;
        if !s.tcb.was_connected && !matches!(s.state, SocketState::SynSent | SocketState::SynReceived) {
            return Err(SockErr::NotConn);
        }
        if how & 1 != 0 {
            s.tcb.rd_shut = true;
            s.tcb.rcv_buf.clear();
        }
        if how & 2 != 0 && !s.tcb.fin_queued {
            s.tcb.fin_queued = true;
            output(s, now, &mut out);
        }
    }
    emit(out);
    Ok(())
}

/// Readiness bits (`mikro_abi::SOCK_POLL_*`).
pub fn tcp_poll(id: u32) -> Result<i64, SockErr> {
    let net = NETWORK.lock();
    let s = net.get_socket(id).ok_or(SockErr::BadSock)?;
    let t = &s.tcb;
    let mut r = 0i64;
    let eof = t.peer_fin || t.rd_shut || (s.state == SocketState::Closed && t.was_connected);
    if !t.rcv_buf.is_empty() || eof || t.error.is_some() || (s.state == SocketState::Listen && !t.accept_q.is_empty()) {
        r |= 1;
    }
    if matches!(s.state, SocketState::Established | SocketState::CloseWait)
        && !t.fin_queued
        && t.snd_buf.len() < SND_BUF_CAP
    {
        r |= 2;
    }
    if eof {
        r |= 4;
    }
    if t.error.is_some() {
        r |= 8;
    }
    Ok(r)
}

/// The owner closed its descriptor: hand the connection to the kernel to finish
/// (graceful FIN), or drop it outright where nothing is left to say.
pub fn tcp_abandon(id: u32) {
    let now = get_ticks();
    let mut out = Vec::new();
    {
        let mut net = NETWORK.lock();
        let Some(i) = net.sockets.iter().position(|s| s.id == id) else { return };
        if net.sockets[i].socket_type != SocketType::Tcp || net.sockets[i].tcb.orphan {
            return;
        }
        let state = net.sockets[i].state;
        match state {
            SocketState::Closed | SocketState::SynSent => {
                net.sockets.remove(i);
            }
            SocketState::Listen => {
                // Abort every connection still queued on the listener.
                let lid = net.sockets[i].id;
                for c in net.sockets.iter_mut().filter(|c| c.tcb.parent == lid) {
                    if c.state != SocketState::Closed {
                        let seq = c.tcb.snd_nxt;
                        let rst = mkseg(c, F_RST | F_ACK, seq, Vec::new());
                        out.push(rst);
                    }
                }
                net.sockets.retain(|c| c.id != lid && c.tcb.parent != lid);
            }
            SocketState::SynReceived | SocketState::Established | SocketState::CloseWait => {
                let s = &mut net.sockets[i];
                if !s.tcb.rcv_buf.is_empty() {
                    // Unread data: abort with RST (RFC 2525 §2.17), like Linux.
                    let seq = s.tcb.snd_nxt;
                    let rst = mkseg(s, F_RST | F_ACK, seq, Vec::new());
                    out.push(rst);
                    net.sockets.remove(i);
                } else {
                    s.tcb.orphan = true;
                    s.tcb.fin_queued = true;
                    output(s, now, &mut out);
                }
            }
            _ => {
                let s = &mut net.sockets[i];
                s.tcb.orphan = true;
                if s.state == SocketState::FinWait2 {
                    s.tcb.tw_deadline = now.wrapping_add(fin_wait2_ticks());
                }
            }
        }
    }
    emit(out);
}
