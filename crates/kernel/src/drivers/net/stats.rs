//! Protocol statistics (`netstat -s`): one relaxed atomic counter per
//! `mikro_abi::NET_STAT_NAMES` entry, bumped from the IPv4 / ICMP / UDP / TCP
//! paths and copied out by `net_stats(0, ..)`.

use core::sync::atomic::{AtomicU64, Ordering};

pub const IP_IN_RECEIVES: usize = 0;
pub const IP_IN_HDR_ERRORS: usize = 1;
pub const IP_IN_DELIVERS: usize = 2;
pub const IP_OUT_REQUESTS: usize = 3;
pub const IP_FRAG_CREATES: usize = 4;
pub const IP_FRAG_OKS: usize = 5;
pub const IP_FRAG_FAILS: usize = 6;
pub const IP_REASM_REQDS: usize = 7;
pub const IP_REASM_OKS: usize = 8;
pub const IP_REASM_FAILS: usize = 9;
pub const IP_REASM_TIMEOUT: usize = 10;
pub const IP_IN_UNKNOWN_PROTOS: usize = 11;
pub const ICMP_IN_MSGS: usize = 12;
pub const ICMP_IN_DEST_UNREACHS: usize = 13;
pub const ICMP_IN_TIME_EXCDS: usize = 14;
pub const ICMP_IN_ECHOS: usize = 15;
pub const ICMP_IN_ECHO_REPS: usize = 16;
pub const ICMP_OUT_MSGS: usize = 17;
pub const ICMP_OUT_DEST_UNREACHS: usize = 18;
pub const ICMP_OUT_TIME_EXCDS: usize = 19;
pub const ICMP_OUT_ECHO_REPS: usize = 20;
pub const UDP_IN_DATAGRAMS: usize = 21;
pub const UDP_NO_PORTS: usize = 22;
pub const UDP_IN_ERRORS: usize = 23;
pub const UDP_OUT_DATAGRAMS: usize = 24;
pub const UDP_RCVBUF_ERRORS: usize = 25;
pub const TCP_ACTIVE_OPENS: usize = 26;
pub const TCP_PASSIVE_OPENS: usize = 27;
pub const TCP_ATTEMPT_FAILS: usize = 28;
pub const TCP_ESTAB_RESETS: usize = 29;
pub const TCP_IN_SEGS: usize = 30;
pub const TCP_OUT_SEGS: usize = 31;
pub const TCP_RETRANS_SEGS: usize = 32;
pub const TCP_OUT_RSTS: usize = 33;
pub const TCP_KEEPALIVE_PROBES: usize = 34;
pub const TCP_KEEPALIVE_DROPS: usize = 35;

const N: usize = mikro_abi::NET_STAT_COUNT;
// The kernel's indices must cover exactly the ABI's name table.
const _: () = assert!(TCP_KEEPALIVE_DROPS + 1 == N);

#[allow(clippy::declare_interior_mutable_const)]
const ZERO: AtomicU64 = AtomicU64::new(0);
static COUNTERS: [AtomicU64; N] = [ZERO; N];

#[inline]
pub fn inc(i: usize) {
    add(i, 1);
}

#[inline]
pub fn add(i: usize, n: u64) {
    if let Some(c) = COUNTERS.get(i) {
        c.fetch_add(n, Ordering::Relaxed);
    }
}

/// Snapshot of every counter, in `NET_STAT_NAMES` order.
pub fn snapshot() -> [u64; N] {
    core::array::from_fn(|i| COUNTERS[i].load(Ordering::Relaxed))
}
