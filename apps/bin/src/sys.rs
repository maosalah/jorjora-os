//! MikroOS userland syscall surface (Ring-3).
//!
//! The raw `int 0x80` stubs and the file/process/IPC wrappers that are common
//! with the GUI live in the shared [`libmikro`] crate (which re-exports
//! [`mikro_abi`]); both are re-exported here so existing `sys::open` / `sys::Stat`
//! / `sys::SYS_OPEN` call sites keep working. Only the userland-specific wrappers
//! — the BSD socket calls and the typed networking record helpers — live here.

// Each binary includes this module and uses a different subset of it.
#![allow(dead_code)]

pub use libmikro::*;

// ── IPC (userland-specific: optional sender-pid out param) ───────────────────

/// Receive one message into `buf` (non-blocking). If `from` is provided, the
/// sender pid is written to it. Returns bytes received, or -11 (EAGAIN) if the
/// mailbox is empty.
pub fn msgrecv(buf: &mut [u8], from: Option<&mut u64>) -> i64 {
    let from_ptr = match from {
        Some(r) => r as *mut u64 as u64,
        None => 0,
    };
    unsafe { syscall3(SYS_MSGRECV, buf.as_mut_ptr() as u64, buf.len() as u64, from_ptr) }
}

// ── Networking ─────────────────────────────────────────────────────────────────

/// Send one ICMP echo to `ip` and wait up to `timeout_ms` milliseconds.
/// Returns the round-trip time in ms (>= 0) or a negative errno
/// (-11 = timeout, -4 = interrupted).
///
/// NOTE: the kernel takes the wait budget in **milliseconds** (it converts to
/// timer ticks internally via `ms_to_ticks`). Passing a raw tick count here —
/// as older callers did — collapsed the timeout to ~10 ms and made every probe
/// time out on a real link.
pub fn net_ping(ip: [u8; 4], seq: u16, timeout_ms: u64) -> i64 {
    unsafe { syscall3(SYS_NET_PING, ipv4_pack(ip), seq as u64, timeout_ms) }
}

/// Resolve a NUL-terminated hostname (or dotted-quad) to an IPv4 address.
/// Returns Some(addr) or None if it cannot resolve.
pub fn net_resolve(host: &[u8]) -> Option<[u8; 4]> {
    let r = unsafe { syscall3(SYS_NET_RESOLVE, host.as_ptr() as u64, 0, 0) };
    if r < 0 {
        None
    } else {
        Some(ipv4_unpack(r as u64))
    }
}

/// Fill `out` with interface records; returns the number written (or negative).
pub fn net_ifaces(out: &mut [NetIface]) -> i64 {
    unsafe { syscall3(SYS_NET_IFACES, out.as_mut_ptr() as u64, out.len() as u64, 0) }
}

/// Fill `out` with ARP records; returns the number written (or negative).
pub fn net_arp(out: &mut [NetArp]) -> i64 {
    unsafe { syscall3(SYS_NET_ARP, out.as_mut_ptr() as u64, out.len() as u64, 0) }
}

/// Fill `out` with route records; returns the number written (or negative).
pub fn net_routes(out: &mut [NetRoute]) -> i64 {
    unsafe { syscall3(SYS_NET_ROUTES, out.as_mut_ptr() as u64, out.len() as u64, 0) }
}

/// Administer the link (requires NET_ADMIN). `op`: 0 = eth0 down, 1 = eth0 up,
/// 2 = DHCP renew. Returns 1 on success, 0 if no-op, or a negative errno.
pub fn net_ifctl(op: u64) -> i64 {
    unsafe { syscall3(SYS_NET_IFCTL, op, 0, 0) }
}

// ── BSD sockets ───────────────────────────────────────────────────────────────

/// Create a socket. `sock_type` is SOCK_STREAM (TCP) or SOCK_DGRAM (UDP).
/// Returns an fd (>= 0) or a negative errno.
pub fn socket(domain: u64, sock_type: u64, protocol: u64) -> i64 {
    unsafe { syscall3(SYS_SOCKET, domain, sock_type, protocol) }
}

/// Bind a socket to a local IPv4 address (`[0,0,0,0]` = any) and port.
pub fn bind(fd: i64, ip: [u8; 4], port: u16) -> i64 {
    unsafe { syscall3(SYS_BIND, fd as u64, ipv4_pack(ip), port as u64) }
}

/// Connect a socket to a remote IPv4 address and port. For TCP this performs
/// the 3-way handshake; for UDP it records the default peer.
pub fn connect(fd: i64, ip: [u8; 4], port: u16) -> i64 {
    unsafe { syscall3(SYS_CONNECT, fd as u64, ipv4_pack(ip), port as u64) }
}

/// Send bytes on a connected socket. Returns bytes sent or a negative errno.
pub fn send(fd: i64, buf: &[u8]) -> i64 {
    unsafe { syscall3(SYS_SEND, fd as u64, buf.as_ptr() as u64, buf.len() as u64) }
}

/// Receive bytes on a connected/bound socket (blocking). Returns bytes received
/// (0 = peer closed, for TCP) or a negative errno (-11 = timeout).
pub fn recv(fd: i64, buf: &mut [u8]) -> i64 {
    unsafe { syscall3(SYS_RECV, fd as u64, buf.as_mut_ptr() as u64, buf.len() as u64) }
}
