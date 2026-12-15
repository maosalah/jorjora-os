//! Network syscalls: BSD-style sockets + diagnostics.
//!
//! Sockets live in the same per-process fd space as files (see `fd::FdKind`), so
//! `read`/`write`/`close` work on them transparently — the file syscall bodies
//! call `socket_recv`/`socket_send`/`socket_type_of` here when an fd is a socket.
//! Blocking operations (connect/send/recv/ping) run with interrupts enabled via
//! `with_blocking_net` so the timer keeps ticking; for Ring-3 callers DNS/ping use
//! the restartable-syscall path (`SYS_RETRY`) instead of busy-waiting. This module
//! talks to `drivers::network` for the actual protocol work.

use alloc::vec::Vec;

use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::{check_permission, Capability};

use super::abi::{SyscallError, SyscallResult, MAX_IO_SIZE, MAX_PATH_LEN};
use super::copy::{copy_c_string_from_user, copy_from_user, copy_to_user, validate_user_range};
use super::fd::{FileDescriptor, ProcessFdTable, FD_TABLES};
use super::{fill_fixed, SYS_RETRY};

// Wire layouts now live in the shared ABI crate (single source of truth).
use mikro_abi::{NetArp as SysNetArp, NetIface as SysNetIface, NetRoute as SysNetRoute};

use crate::drivers::network as net;
use crate::drivers::network::{IpAddr, SockErr};

pub(super) fn ipv4_from_packed(v: u64) -> crate::drivers::network::Ipv4Address {
    crate::drivers::network::Ipv4Address([
        (v >> 24) as u8,
        (v >> 16) as u8,
        (v >> 8) as u8,
        v as u8,
    ])
}

pub(super) fn ipv4_to_packed(ip: crate::drivers::network::Ipv4Address) -> i64 {
    ((ip.0[0] as i64) << 24)
        | ((ip.0[1] as i64) << 16)
        | ((ip.0[2] as i64) << 8)
        | (ip.0[3] as i64)
}

// ── BSD socket syscalls ───────────────────────────────────────────────────────
//
// Sockets live in the same per-process fd space as files (see `FdKind`), so
// read()/write()/close() work on them transparently. Blocking operations
// (connect/send/recv) spin-poll the NIC, so they run with interrupts enabled and
// the shell marked "command active" — the same dance `sys_net_ping` uses, so the
// timer ticks the clock (and routes Ctrl-C) without rescheduling away.

/// Run a blocking on-the-wire operation with interrupts enabled.
pub(super) fn with_blocking_net<T>(pid: ProcessId, f: impl FnOnce() -> T) -> T {
    // `command_active` stops the timer from scheduling away — necessary only when
    // the blocking op runs on the *kernel shell's* command stack (pid 0). For a
    // Ring-3 process the syscall runs on its own kernel stack and the timer's
    // `in_user_syscall` guard already refuses to dispatch away mid-syscall; setting
    // the flag there would instead freeze every other process (the GUI compositor
    // included) and suppress timer wakeups, so output can't stream until the op
    // finishes. Leave preemption/wakeups enabled for user processes.
    let kernel_ctx = pid == 0;
    let prev = if kernel_ctx {
        Some(crate::shell::set_command_active(true))
    } else {
        None
    };
    let were_enabled = x86_64::instructions::interrupts::are_enabled();
    x86_64::instructions::interrupts::enable();
    let r = f();
    if !were_enabled {
        x86_64::instructions::interrupts::disable();
    }
    if let Some(prev) = prev {
        crate::shell::set_command_active(prev);
    }
    r
}

/// Resolve an fd to its kernel socket id (ENOTSOCK if it's a file).
pub(super) fn socket_id_for_fd(pid: ProcessId, fd: i32) -> Result<u32, SyscallError> {
    let tables = FD_TABLES.lock();
    let table = tables.get(&pid).ok_or(SyscallError::EBADF)?;
    table.get(fd)?.socket_id().ok_or(SyscallError::ENOTSOCK)
}

pub(super) fn socket_type_of(id: u32) -> Result<crate::drivers::network::SocketType, SyscallError> {
    use crate::drivers::network::NETWORK;
    NETWORK.lock().get_socket(id).map(|s| s.socket_type).ok_or(SyscallError::EBADF)
}

fn sockerr(e: SockErr) -> SyscallError {
    match e {
        SockErr::Again => SyscallError::EAGAIN,
        SockErr::NotConn | SockErr::Pipe => SyscallError::ENOTCONN,
        SockErr::IsConn | SockErr::Inval => SyscallError::EINVAL,
        SockErr::Reset => SyscallError::ECONNRESET,
        SockErr::Refused => SyscallError::ECONNREFUSED,
        SockErr::TimedOut => SyscallError::ETIMEDOUT,
        SockErr::NetUnreach => SyscallError::ENETUNREACH,
        SockErr::BadSock => SyscallError::EBADF,
        SockErr::MsgSize => SyscallError::EMSGSIZE,
        SockErr::AddrInUse => SyscallError::EBUSY,
        SockErr::Io => SyscallError::EIO,
        SockErr::HostUnreach => HOSTUNREACH_CARRIER,
    }
}

/// `-EHOSTUNREACH`. Not a `SyscallError` variant (that enum lives outside the
/// network code), so inside the socket paths it travels as `ENXIO` — which no
/// socket data path otherwise produces — and `fix_errno` turns it into the raw
/// value at the syscall boundary (the dispatcher passes raw negatives through,
/// as `pipe` does for EPIPE).
const EHOSTUNREACH_RAW: i64 = -113;
const HOSTUNREACH_CARRIER: SyscallError = SyscallError::ENXIO;

fn fix_errno(r: SyscallResult) -> SyscallResult {
    match r {
        Err(SyscallError::ENXIO) => Ok(EHOSTUNREACH_RAW),
        r => r,
    }
}

/// Positive errno for SO_ERROR.
fn sockerr_errno(e: SockErr) -> i64 {
    match e {
        SockErr::HostUnreach => -EHOSTUNREACH_RAW,
        e => -(sockerr(e) as i64),
    }
}

/// Outcome of one blocking-socket step.
enum Step<T> {
    Ready(T),
    /// Not ready: the caller returns `SYS_RETRY` (the gate sleeps a tick and
    /// re-runs the syscall).
    Retry,
}

/// Run a non-blocking socket operation the way a blocking call expects:
/// poll the stack, try once; on `Again` either report EAGAIN (non-blocking
/// socket), ask for a restart (Ring-3), or, for the kernel shell (pid 0, no
/// restart machinery), spin with interrupts enabled for up to 30 s.
fn drive<T>(pid: ProcessId, nonblock: bool, mut step: impl FnMut() -> Result<T, SockErr>) -> Result<Step<T>, SyscallError> {
    net::net_poll();
    match step() {
        Ok(v) => Ok(Step::Ready(v)),
        Err(SockErr::Again) if nonblock => Err(SyscallError::EAGAIN),
        Err(SockErr::Again) if pid != 0 => Ok(Step::Retry),
        Err(SockErr::Again) => with_blocking_net(pid, || {
            let start = crate::kernel::interrupts::get_ticks();
            let limit = crate::kernel::interrupts::ms_to_ticks(30_000);
            loop {
                net::net_poll();
                match step() {
                    Ok(v) => return Ok(Step::Ready(v)),
                    Err(SockErr::Again) => {}
                    Err(e) => return Err(sockerr(e)),
                }
                if crate::kernel::interrupts::get_ticks().wrapping_sub(start) > limit {
                    return Err(SyscallError::EAGAIN);
                }
                if crate::shell::interrupt_requested() {
                    return Err(SyscallError::EINTR);
                }
                core::hint::spin_loop();
            }
        }),
        Err(e) => Err(sockerr(e)),
    }
}

fn sock_flags(id: u32) -> (bool, u32) {
    net::NETWORK.lock().get_socket(id).map(|s| (s.nonblocking, s.rcv_timeout_ms)).unwrap_or((false, 0))
}

/// Send-timeout bookkeeping (SO_SNDTIMEO) across `SYS_RETRY` re-runs, like
/// `recv_timed_out`.
fn send_timed_out(id: u32) -> bool {
    let now = crate::kernel::interrupts::get_ticks();
    let mut netg = net::NETWORK.lock();
    let Some(s) = netg.get_socket_mut(id) else { return true };
    if s.snd_timeout_ms == 0 {
        return false;
    }
    if s.snd_wait_start == 0 {
        s.snd_wait_start = now.max(1);
        return false;
    }
    if now.wrapping_sub(s.snd_wait_start) > crate::kernel::interrupts::ms_to_ticks(s.snd_timeout_ms as u64) {
        s.snd_wait_start = 0;
        return true;
    }
    false
}

fn send_wait_done(id: u32) {
    if let Some(s) = net::NETWORK.lock().get_socket_mut(id) {
        s.snd_wait_start = 0;
    }
}

/// Receive-timeout bookkeeping across `SYS_RETRY` re-runs: returns true once
/// the socket's receive timeout has elapsed (and resets the wait).
fn recv_timed_out(id: u32) -> bool {
    let now = crate::kernel::interrupts::get_ticks();
    let mut netg = net::NETWORK.lock();
    let Some(s) = netg.get_socket_mut(id) else { return true };
    if s.rcv_timeout_ms == 0 {
        return false;
    }
    if s.wait_start == 0 {
        s.wait_start = now.max(1);
        return false;
    }
    if now.wrapping_sub(s.wait_start) > crate::kernel::interrupts::ms_to_ticks(s.rcv_timeout_ms as u64) {
        s.wait_start = 0;
        return true;
    }
    false
}

fn recv_wait_done(id: u32) {
    if let Some(s) = net::NETWORK.lock().get_socket_mut(id) {
        s.wait_start = 0;
    }
}

fn install_socket_fd(pid: ProcessId, id: u32) -> Result<i32, SyscallError> {
    // Per-process socket quota (3.4): cap how many sockets one process can hold
    // so it can't exhaust the kernel socket table / network resources.
    const MAX_SOCKETS_PER_PROCESS: usize = 32;
    let mut tables = FD_TABLES.lock();
    let table = tables.entry(pid).or_insert_with(ProcessFdTable::new);
    if table.socket_count() >= MAX_SOCKETS_PER_PROCESS {
        drop(tables);
        net::close_socket(id);
        return Err(SyscallError::EMFILE);
    }
    match table.alloc(FileDescriptor::socket(id)) {
        Ok(fd) => Ok(fd),
        Err(e) => {
            drop(tables);
            net::close_socket(id);
            Err(e)
        }
    }
}

/// socket(domain, type, protocol) → fd. AF_INET (2) or AF_INET6 (10);
/// type 1 = STREAM/TCP, 2 = DGRAM/UDP.
pub(super) fn sys_socket(pid: ProcessId, domain: u64, sock_type: u64, _protocol: u64) -> SyscallResult {
    use crate::drivers::network::SocketType;
    if domain == mikro_abi::AF_UNIX {
        // Local IPC: no network authority needed (still counts against the
        // per-process socket quota).
        let stream = match sock_type {
            1 => true,
            2 => false,
            _ => return Err(SyscallError::EPROTONOSUPPORT),
        };
        let id = net::unix::create(stream);
        return Ok(install_socket_fd(pid, id)? as i64);
    }
    check_permission(pid, Capability::NET_CREATE)?;
    let v6 = match domain {
        2 => false,
        10 => true,
        _ => return Err(SyscallError::EINVAL),
    };
    let st = match sock_type {
        1 => SocketType::Tcp,
        2 => SocketType::Udp,
        _ => return Err(SyscallError::EPROTONOSUPPORT),
    };
    let id = {
        let mut n = net::NETWORK.lock();
        let id = n.create_socket(st);
        if let Some(s) = n.get_socket_mut(id) {
            s.v6 = v6;
            s.local = IpAddr::unspecified(v6);
            s.remote = IpAddr::unspecified(v6);
        }
        id
    };
    Ok(install_socket_fd(pid, id)? as i64)
}

fn sockaddr_to_ip(sa: &mikro_abi::SockAddr) -> Result<IpAddr, SyscallError> {
    match sa.family as u64 {
        mikro_abi::AF_INET => Ok(IpAddr::V4(net::Ipv4Address(sa.ip4()))),
        mikro_abi::AF_INET6 => Ok(IpAddr::V6(net::Ipv6Address(sa.addr))),
        _ => Err(SyscallError::EINVAL),
    }
}

fn ip_to_sockaddr(ip: IpAddr, port: u16) -> mikro_abi::SockAddr {
    match ip {
        IpAddr::V4(a) => mikro_abi::SockAddr::v4(a.0, port),
        IpAddr::V6(a) => mikro_abi::SockAddr::v6(a.0, port),
    }
}

fn do_bind(pid: ProcessId, fd: i32, ip: IpAddr, port: u16) -> SyscallResult {
    check_permission(pid, Capability::NET_BIND)?;
    let id = socket_id_for_fd(pid, fd)?;
    if matches!(socket_type_of(id)?, crate::drivers::network::SocketType::Unix) {
        return Err(SyscallError::EINVAL);
    }
    net::sock_bind(id, ip, port).map_err(sockerr)?;
    Ok(0)
}

fn do_connect(pid: ProcessId, fd: i32, ip: IpAddr, port: u16) -> SyscallResult {
    use crate::drivers::network::SocketType;
    check_permission(pid, Capability::NET_CONNECT)?;
    let id = socket_id_for_fd(pid, fd)?;
    match socket_type_of(id)? {
        SocketType::Udp => {
            net::udp_connect(id, ip, port).map_err(sockerr)?;
            Ok(0)
        }
        SocketType::Tcp => {
            // The handshake always blocks (re-run until it completes or fails).
            match drive(pid, false, || match net::tcp::tcp_connect_step(id, ip, port) {
                Ok(true) => Ok(()),
                Ok(false) => Err(SockErr::Again),
                Err(e) => Err(e),
            })? {
                Step::Ready(()) => Ok(0),
                Step::Retry => Ok(SYS_RETRY),
            }
        }
        SocketType::Raw | SocketType::Unix => Err(SyscallError::EINVAL),
    }
}

/// bind(fd, ip_packed, port) — assign a local IPv4 address/port (an AF_INET6
/// socket accepts only ip 0 here, meaning `::`).
pub(super) fn sys_bind(pid: ProcessId, fd: i32, ip_packed: u64, port: u64) -> SyscallResult {
    let id = socket_id_for_fd(pid, fd)?;
    let v6 = net::NETWORK.lock().get_socket(id).map(|s| s.v6).ok_or(SyscallError::EBADF)?;
    let ip = if v6 {
        if ip_packed != 0 {
            return Err(SyscallError::EINVAL);
        }
        IpAddr::V6(net::Ipv6Address::UNSPECIFIED)
    } else {
        IpAddr::V4(ipv4_from_packed(ip_packed))
    };
    do_bind(pid, fd, ip, port as u16)
}

/// connect(fd, ip_packed, port) — record the peer (UDP) or run the TCP
/// handshake (IPv4).
pub(super) fn sys_connect(pid: ProcessId, fd: i32, ip_packed: u64, port: u64) -> SyscallResult {
    fix_errno(do_connect(pid, fd, IpAddr::V4(ipv4_from_packed(ip_packed)), port as u16))
}

/// send(fd, buf, len) — transmit on a connected socket.
pub(super) fn sys_send(pid: ProcessId, fd: i32, buf_ptr: u64, len: u64) -> SyscallResult {
    let id = socket_id_for_fd(pid, fd)?;
    let data = copy_from_user(pid, buf_ptr, len as usize, MAX_IO_SIZE)?;
    socket_send(pid, id, &data)
}

/// recv(fd, buf, len) — receive from a connected/bound socket (blocking).
pub(super) fn sys_recv(pid: ProcessId, fd: i32, buf_ptr: u64, len: u64) -> SyscallResult {
    let id = socket_id_for_fd(pid, fd)?;
    let max = (len as usize).min(MAX_IO_SIZE);
    validate_user_range(pid, buf_ptr, max, true)?;
    socket_recv(pid, id, buf_ptr, max)
}

/// Shared send path (also used by write() on a socket fd). TCP: blocks while
/// the send buffer is full, may accept fewer bytes than offered (the return
/// value says how many). UDP: one datagram. AF_UNIX: stream bytes / one
/// datagram to the connected peer.
pub(super) fn socket_send(pid: ProcessId, id: u32, data: &[u8]) -> SyscallResult {
    fix_errno(send_common(pid, id, None, data, false))
}

/// Where a datagram goes (sendto).
enum Dest {
    Inet(IpAddr, u16),
    Unix(alloc::string::String),
}

fn send_common(pid: ProcessId, id: u32, to: Option<Dest>, data: &[u8], dontwait: bool) -> SyscallResult {
    use crate::drivers::network::SocketType;
    let st = socket_type_of(id)?;
    let (nonblock, _) = sock_flags(id);
    let nonblock = nonblock || dontwait;
    let r = match (st, to) {
        (SocketType::Udp, None) => drive(pid, nonblock, || net::udp_send(id, data))?,
        (SocketType::Udp, Some(Dest::Inet(ip, port))) => drive(pid, nonblock, || net::udp_sendto(id, Some((ip, port)), data))?,
        (SocketType::Tcp, _) => drive(pid, nonblock, || net::tcp::tcp_write(id, data))?,
        (SocketType::Unix, None) => drive(pid, nonblock, || net::unix::write(id, data))?,
        (SocketType::Unix, Some(Dest::Unix(path))) => drive(pid, nonblock, || net::unix::sendto(id, Some(&path), data))?,
        (SocketType::Udp, Some(Dest::Unix(_))) | (SocketType::Unix, Some(Dest::Inet(..))) => {
            return Err(SyscallError::EINVAL)
        }
        (SocketType::Raw, _) => return Err(SyscallError::EPROTONOSUPPORT),
    };
    match r {
        Step::Ready(n) => {
            send_wait_done(id);
            crate::kernel::process::PROCESS_MANAGER.lock().add_net_bytes(pid, n as u64);
            Ok(n as i64)
        }
        Step::Retry => {
            if send_timed_out(id) {
                Err(SyscallError::EAGAIN)
            } else {
                Ok(SYS_RETRY)
            }
        }
    }
}

/// Who sent what `recv_common` returned.
enum Sender {
    None,
    Inet(IpAddr, u16),
    Unix(Option<alloc::string::String>),
}

/// Shared recv path (also used by read() on a socket fd). Blocks until data,
/// EOF (0) or the socket's receive timeout (EAGAIN; default 5 s for IP
/// sockets, see `sock_ctl` / SO_RCVTIMEO).
pub(super) fn socket_recv(pid: ProcessId, id: u32, buf_ptr: u64, max: usize) -> SyscallResult {
    fix_errno(recv_common(pid, id, buf_ptr, max, 0).map(|(n, _)| n))
}

fn recv_common(pid: ProcessId, id: u32, buf_ptr: u64, max: usize, flags: u64) -> Result<(i64, Sender), SyscallError> {
    use crate::drivers::network::SocketType;
    let st = socket_type_of(id)?;
    let (nonblock, _) = sock_flags(id);
    let nonblock = nonblock || flags & mikro_abi::MSG_DONTWAIT != 0;
    let peek = flags & mikro_abi::MSG_PEEK != 0;
    let r = match st {
        SocketType::Udp => drive(pid, nonblock, || net::udp_recv_from(id, peek).map(|(d, a, p)| (d, Sender::Inet(a, p))))?,
        SocketType::Tcp => drive(pid, nonblock, || {
            let r = if peek { net::tcp::tcp_peek(id, max) } else { net::tcp::tcp_read(id, max) };
            r.map(|d| (d, Sender::None))
        })?,
        SocketType::Unix => match net::unix::is_stream(id) {
            Some(true) => drive(pid, nonblock, || net::unix::read(id, max, peek).map(|d| (d, Sender::None)))?,
            _ => drive(pid, nonblock, || net::unix::recvfrom(id, peek).map(|(d, f)| (d, Sender::Unix(f))))?,
        },
        SocketType::Raw => return Err(SyscallError::EPROTONOSUPPORT),
    };
    match r {
        Step::Ready((data, from)) => {
            recv_wait_done(id);
            let n = data.len().min(max);
            if n > 0 {
                copy_to_user(pid, buf_ptr, &data[..n])?;
            }
            crate::kernel::process::PROCESS_MANAGER.lock().add_net_bytes(pid, n as u64);
            Ok((n as i64, from))
        }
        Step::Retry => {
            if recv_timed_out(id) {
                Err(SyscallError::EAGAIN)
            } else {
                Ok((SYS_RETRY, Sender::None))
            }
        }
    }
}

/// `listen(fd, backlog)` — put a bound TCP socket into LISTEN (backlog 0 =
/// default 8, max 32).
pub(super) fn sys_listen(pid: ProcessId, fd: i32, backlog: u64) -> SyscallResult {
    let id = socket_id_for_fd(pid, fd)?;
    if matches!(socket_type_of(id)?, crate::drivers::network::SocketType::Unix) {
        net::unix::listen(id, backlog).map_err(sockerr)?;
        return Ok(0);
    }
    check_permission(pid, Capability::NET_BIND)?;
    net::tcp::tcp_listen(id, backlog).map_err(sockerr)?;
    Ok(0)
}

/// `accept(fd, addr_ptr, len_ptr)` — wait for an inbound connection on a
/// listening socket and return a new fd for it. If `addr_ptr` is non-zero the
/// peer is written there as a `SockAddr` (and its size, 24, as a u32 at
/// `len_ptr` when that is non-zero). Non-blocking sockets get EAGAIN.
pub(super) fn sys_accept(pid: ProcessId, fd: i32, addr_ptr: u64, len_ptr: u64) -> SyscallResult {
    let listen_id = socket_id_for_fd(pid, fd)?;
    let (nonblock, _) = sock_flags(listen_id);
    if matches!(socket_type_of(listen_id)?, crate::drivers::network::SocketType::Unix) {
        // AF_UNIX: the peer address is not written (it does not fit a
        // `SockAddr`; use sock_unix getpeername); *len_ptr = 0.
        let r = drive(pid, nonblock, || match net::unix::accept(listen_id) {
            Ok(Some(c)) => Ok(c),
            Ok(None) => Err(SockErr::Again),
            Err(e) => Err(e),
        })?;
        let child = match r {
            Step::Ready(c) => c,
            Step::Retry => return Ok(SYS_RETRY),
        };
        let newfd = install_socket_fd(pid, child)?;
        if len_ptr != 0 {
            super::copy::copy_object_to_user(pid, len_ptr, &0u32)?;
        }
        return Ok(newfd as i64);
    }
    let r = drive(pid, nonblock, || match net::tcp::tcp_accept(listen_id) {
        Ok(Some(c)) => Ok(c),
        Ok(None) => Err(SockErr::Again),
        Err(e) => Err(e),
    })?;
    let (child, peer, port) = match r {
        Step::Ready(c) => c,
        Step::Retry => return Ok(SYS_RETRY),
    };
    let newfd = install_socket_fd(pid, child)?;
    if addr_ptr != 0 {
        let sa = ip_to_sockaddr(peer, port);
        super::copy::copy_object_to_user(pid, addr_ptr, &sa)?;
    }
    if len_ptr != 0 {
        super::copy::copy_object_to_user(pid, len_ptr, &(core::mem::size_of::<mikro_abi::SockAddr>() as u32))?;
    }
    Ok(newfd as i64)
}

/// `sock_addr(fd, op, sockaddr_ptr)`: 0 bind, 1 connect, 2 getsockname,
/// 3 getpeername (IPv4 or IPv6 `SockAddr`).
pub(super) fn sys_sock_addr(pid: ProcessId, fd: i32, op: u64, sa_ptr: u64) -> SyscallResult {
    match op {
        0 | 1 => {
            let sa: mikro_abi::SockAddr = super::copy::copy_object_from_user(pid, sa_ptr)?;
            let ip = sockaddr_to_ip(&sa)?;
            fix_errno(if op == 0 { do_bind(pid, fd, ip, sa.port) } else { do_connect(pid, fd, ip, sa.port) })
        }
        2 | 3 => {
            let id = socket_id_for_fd(pid, fd)?;
            if matches!(socket_type_of(id)?, crate::drivers::network::SocketType::Unix) {
                return Err(SyscallError::EINVAL); // use sock_unix
            }
            let (ip, port) = {
                let n = net::NETWORK.lock();
                let s = n.get_socket(id).ok_or(SyscallError::EBADF)?;
                if op == 2 { (s.local, s.local_port) } else { (s.remote, s.remote_port) }
            };
            if op == 3 && port == 0 {
                return Err(SyscallError::ENOTCONN);
            }
            super::copy::copy_object_to_user(pid, sa_ptr, &ip_to_sockaddr(ip, port))?;
            Ok(0)
        }
        _ => Err(SyscallError::EINVAL),
    }
}

/// `sock_ctl(fd, op, arg)`: 0 non-blocking on/off, 1 receive timeout (ms,
/// 0 = forever), 2 shutdown (`SHUT_RD`|`SHUT_WR`), 3 poll → `SOCK_POLL_*`.
pub(super) fn sys_sock_ctl(pid: ProcessId, fd: i32, op: u64, arg: u64) -> SyscallResult {
    use crate::drivers::network::SocketType;
    let id = socket_id_for_fd(pid, fd)?;
    match op {
        0 | 1 => {
            let mut n = net::NETWORK.lock();
            let s = n.get_socket_mut(id).ok_or(SyscallError::EBADF)?;
            if op == 0 {
                s.nonblocking = arg != 0;
            } else {
                s.rcv_timeout_ms = arg.min(u32::MAX as u64) as u32;
            }
            Ok(0)
        }
        2 => match socket_type_of(id)? {
            SocketType::Tcp => {
                net::tcp::tcp_shutdown(id, arg & 3).map_err(sockerr)?;
                Ok(0)
            }
            SocketType::Unix => {
                net::unix::shutdown(id, arg & 3).map_err(sockerr)?;
                Ok(0)
            }
            _ => Ok(0),
        },
        3 => {
            net::net_poll();
            sock_poll_bits(id).map_err(sockerr)
        }
        _ => Err(SyscallError::EINVAL),
    }
}

/// `SOCK_POLL_*` readiness of any socket.
fn sock_poll_bits(id: u32) -> Result<i64, SockErr> {
    use crate::drivers::network::SocketType;
    let st = net::NETWORK.lock().get_socket(id).map(|s| s.socket_type).ok_or(SockErr::BadSock)?;
    match st {
        SocketType::Tcp => net::tcp::tcp_poll(id),
        SocketType::Unix => net::unix::poll(id),
        _ => net::udp_poll(id),
    }
}

/// `resolve_addr(host_ptr, sockaddr_out, family)`: family 0 = AAAA then A,
/// 2 = A only, 10 = AAAA only. Literal addresses resolve without DNS. Returns
/// the family written (2 or 10), ENOENT if nothing resolved.
pub(super) fn sys_net_resolve_addr(pid: ProcessId, host_ptr: u64, out_ptr: u64, family: u64) -> SyscallResult {
    use crate::drivers::network::{DnsStepAny, QTYPE_A, QTYPE_AAAA};
    check_permission(pid, Capability::NET_CONNECT)?;
    let host = copy_c_string_from_user(pid, host_ptr, MAX_PATH_LEN)?;
    let host = host.trim();
    let write = |ip: IpAddr| -> SyscallResult {
        super::copy::copy_object_to_user(pid, out_ptr, &ip_to_sockaddr(ip, 0))?;
        Ok(if ip.is_v6() { 10 } else { 2 })
    };
    if let Some(a) = net::Ipv6Address::from_str(host) {
        return if family == 2 { Err(SyscallError::ENOENT) } else { write(IpAddr::V6(a)) };
    }
    if let Some(a) = net::Ipv4Address::from_str(host) {
        return if family == 10 { Err(SyscallError::ENOENT) } else { write(IpAddr::V4(a)) };
    }
    let order: &[u16] = match family {
        0 => &[QTYPE_AAAA, QTYPE_A],
        2 => &[QTYPE_A],
        10 => &[QTYPE_AAAA],
        _ => return Err(SyscallError::EINVAL),
    };
    let timeout = crate::kernel::interrupts::ms_to_ticks(1500);
    let run = || -> Option<Option<IpAddr>> {
        for &q in order {
            loop {
                // Ring-3: one step per (re-)run. A failed AAAA is negatively
                // cached, so the re-run skips straight to the A lookup.
                match net::dns_step_q(pid, host, q, timeout) {
                    DnsStepAny::Done(ip) => return Some(Some(ip)),
                    DnsStepAny::Failed => break,
                    DnsStepAny::Pending if pid != 0 => return None,
                    DnsStepAny::Pending => core::hint::spin_loop(),
                }
            }
        }
        Some(None)
    };
    let r = if pid == 0 { with_blocking_net(pid, run) } else { run() };
    match r {
        None => Ok(SYS_RETRY),
        Some(Some(ip)) => write(ip),
        Some(None) => Err(SyscallError::ENOENT),
    }
}

/// `ping6(addr16_ptr, seq, timeout_ms)` — one ICMPv6 echo; RTT in ms.
pub(super) fn sys_net_ping6(pid: ProcessId, addr_ptr: u64, seq: u64, timeout: u64) -> SyscallResult {
    use crate::drivers::network::PingStep;
    check_permission(pid, Capability::NET_CONNECT)?;
    let a: [u8; 16] = super::copy::copy_object_from_user(pid, addr_ptr)?;
    let dest = IpAddr::V6(net::Ipv6Address(a));
    let timeout_ticks = crate::kernel::interrupts::ms_to_ticks(timeout.max(1));
    let run = || loop {
        match net::ping_step_any(pid, dest, seq as u16, timeout_ticks) {
            PingStep::Done(ms) => return Ok(ms as i64),
            PingStep::TimedOut => return Err(SyscallError::EAGAIN),
            PingStep::Error => return Err(SyscallError::ENETUNREACH),
            PingStep::Pending if pid != 0 => return Ok(SYS_RETRY),
            PingStep::Pending => core::hint::spin_loop(),
        }
    };
    if pid == 0 { with_blocking_net(pid, run) } else { run() }
}

/// `net_sockets(buf, max)` — `NetSockInfo` records for every TCP/UDP socket.
pub(super) fn sys_net_sockets(pid: ProcessId, buf_ptr: u64, max: u64) -> SyscallResult {
    check_permission(pid, Capability::NET_DIAG)?;
    net::net_poll();
    let rows = net::socket_table();
    // Owner pids from the fd tables.
    let owners: Vec<(u32, u32)> = {
        let tables = FD_TABLES.lock();
        let mut v = Vec::new();
        for (p, t) in tables.iter() {
            for d in t.fds.iter().flatten() {
                if let Some(id) = d.socket_id() {
                    v.push((id, *p as u32));
                }
            }
        }
        v
    };
    let n = rows.len().min(max as usize);
    let mut buf = Vec::with_capacity(n * core::mem::size_of::<mikro_abi::NetSockInfo>());
    for r in rows.iter().take(n) {
        let mut e = mikro_abi::NetSockInfo::zeroed();
        e.id = r.0;
        e.proto = r.1;
        e.family = if r.1 == 0 { 1 } else if r.2 { 6 } else { 4 };
        e.state = r.3;
        e.flags = r.4;
        e.local_addr = r.5.to_bytes16();
        e.local_port = r.6;
        e.remote_addr = r.7.to_bytes16();
        e.remote_port = r.8;
        e.rx_queued = r.9;
        e.tx_queued = r.10;
        e.pid = owners.iter().find(|o| o.0 == r.0).map(|o| o.1).unwrap_or(0);
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&e as *const mikro_abi::NetSockInfo) as *const u8,
                core::mem::size_of::<mikro_abi::NetSockInfo>(),
            )
        };
        buf.extend_from_slice(bytes);
    }
    if !buf.is_empty() {
        copy_to_user(pid, buf_ptr, &buf)?;
    }
    Ok(n as i64)
}

/// `net_addrs6(buf, max)` — IPv6 interface addresses, then the default router
/// (`ADDR6_F_ROUTER`) and RA-learned DNS servers (`ADDR6_F_DNS`).
pub(super) fn sys_net_addrs6(pid: ProcessId, buf_ptr: u64, max: u64) -> SyscallResult {
    use mikro_abi::{NetAddr6, ADDR6_F_AUTOCONF, ADDR6_F_DNS, ADDR6_F_ROUTER, ADDR6_SCOPE_GLOBAL, ADDR6_SCOPE_HOST, ADDR6_SCOPE_LINK};
    check_permission(pid, Capability::NET_DIAG)?;
    net::net_poll();
    let now = crate::kernel::interrupts::get_ticks();
    let left = |until: u64| -> u32 {
        if until == 0 {
            u32::MAX
        } else {
            (until.saturating_sub(now) / crate::kernel::interrupts::TIMER_FREQ_HZ.max(1)).min(u32::MAX as u64 - 1) as u32
        }
    };
    let scope = |a: &net::Ipv6Address| {
        if *a == net::Ipv6Address::LOOPBACK {
            ADDR6_SCOPE_HOST
        } else if a.is_link_local() {
            ADDR6_SCOPE_LINK
        } else {
            ADDR6_SCOPE_GLOBAL
        }
    };
    let mut recs: Vec<NetAddr6> = Vec::new();
    for (iface, a, plen, auto, until) in net::ipv6::addresses() {
        let mut e = NetAddr6::zeroed();
        fill_fixed(&mut e.iface, iface.as_bytes());
        e.addr = a.0;
        e.prefix_len = plen;
        e.scope = scope(&a);
        e.flags = if auto { ADDR6_F_AUTOCONF } else { 0 };
        e.valid_secs = left(until);
        recs.push(e);
    }
    if let Some(r) = net::ipv6::default_router() {
        let mut e = NetAddr6::zeroed();
        fill_fixed(&mut e.iface, b"eth0");
        e.addr = r.addr.0;
        e.scope = scope(&r.addr);
        e.flags = ADDR6_F_ROUTER;
        e.valid_secs = left(r.until);
        recs.push(e);
    }
    for (a, until) in net::ipv6::dns_servers() {
        let mut e = NetAddr6::zeroed();
        fill_fixed(&mut e.iface, b"eth0");
        e.addr = a.0;
        e.scope = scope(&a);
        e.flags = ADDR6_F_DNS;
        e.valid_secs = left(until);
        recs.push(e);
    }
    let n = recs.len().min(max as usize);
    let mut buf = Vec::with_capacity(n * core::mem::size_of::<NetAddr6>());
    for e in recs.iter().take(n) {
        let bytes = unsafe {
            core::slice::from_raw_parts((e as *const NetAddr6) as *const u8, core::mem::size_of::<NetAddr6>())
        };
        buf.extend_from_slice(bytes);
    }
    if !buf.is_empty() {
        copy_to_user(pid, buf_ptr, &buf)?;
    }
    Ok(n as i64)
}

/// Send one ICMP echo and wait for the reply.
/// `ip_packed` is the destination as a big-endian-packed u32; `seq` the ICMP
/// sequence; `timeout` the wait budget in PIT ticks. Returns the round-trip
/// time in milliseconds (>= 0) or a negative errno.
pub(super) fn sys_net_ping(pid: ProcessId, ip_packed: u64, seq: u64, timeout: u64) -> SyscallResult {
    use crate::drivers::network::PingStep;
    // Outbound network use: NET_CONNECT (USER_DEFAULT, so ping/nslookup/terminal
    // keep working; guests — which have no network authority — are refused).
    check_permission(pid, Capability::NET_CONNECT)?;
    let dest = ipv4_from_packed(ip_packed);
    // Non-blocking, restartable: send the echo once, then poll one packet per
    // call. While the reply is outstanding return SYS_RETRY — the syscall gate
    // then deschedules this process and re-runs the call later, so the rest of
    // the system keeps running instead of freezing in a busy-wait. For a kernel-
    // shell ping (pid 0) there's no restart machinery, so fall back to the old
    // blocking path.
    // `timeout` is milliseconds from userspace; convert to ticks at the current rate.
    let timeout_ticks = crate::kernel::interrupts::ms_to_ticks(timeout.max(1));
    if pid == 0 {
        let prev = crate::shell::set_command_active(true);
        let were = x86_64::instructions::interrupts::are_enabled();
        x86_64::instructions::interrupts::enable();
        let r = crate::drivers::network::ping_once(dest, seq as u16, timeout_ticks);
        if !were {
            x86_64::instructions::interrupts::disable();
        }
        crate::shell::set_command_active(prev);
        return match r {
            Ok(ms) => Ok(ms as i64),
            Err("request timed out") => Err(SyscallError::EAGAIN),
            Err(_) => Err(SyscallError::EIO),
        };
    }
    match crate::drivers::network::ping_step(pid, dest, seq as u16, timeout_ticks) {
        PingStep::Done(ms) => Ok(ms as i64),
        PingStep::TimedOut => Err(SyscallError::EAGAIN),
        PingStep::Error => Err(SyscallError::EIO),
        PingStep::Pending => Ok(SYS_RETRY),
    }
}

/// Resolve a NUL-terminated hostname (or dotted-quad) to an IPv4 address,
/// returned as a big-endian-packed u32. Returns ENOENT if it cannot resolve.
pub(super) fn sys_net_resolve(pid: ProcessId, host_ptr: u64) -> SyscallResult {
    use crate::drivers::network::DnsStep;
    check_permission(pid, Capability::NET_CONNECT)?;
    let host = copy_c_string_from_user(pid, host_ptr, MAX_PATH_LEN)?;
    // Kernel shell (pid 0) has no restart machinery → blocking fallback.
    if pid == 0 {
        return match crate::drivers::network::resolve_host(&host) {
            Some(ip) => Ok(ipv4_to_packed(ip)),
            None => Err(SyscallError::ENOENT),
        };
    }
    // Ring-3: cooperative, non-freezing DNS via the restartable-syscall path.
    match crate::drivers::network::dns_step(pid, &host, crate::kernel::interrupts::ms_to_ticks(1500)) {
        DnsStep::Done(ip) => Ok(ipv4_to_packed(ip)),
        DnsStep::Failed => Err(SyscallError::ENOENT),
        DnsStep::Pending => Ok(SYS_RETRY),
    }
}

/// `net_ifctl(op, arg)` — administer the link. Requires NET_ADMIN.
///   op 0 = bring eth0 down       (instant)
///   op 1 = bring eth0 up         (instant; reuses the existing/DHCP config)
///   op 2 = DHCP renew on eth0     (blocking; refreshes the lease)
///   op 3 = read eth0's IPv4 config into the `NetConfig` at `arg`
///   op 4 = set a static IPv4 config from the `NetConfig` at `arg`
///          (0 = rejected as invalid; see `network::set_static_config`)
///   op 5 = add the route described by the `NetRoute` at `arg` (gateway 0 =
///          on-link; empty iface = eth0; flags are derived)
///   op 6 = delete the route matching the `NetRoute`'s destination + netmask
///   op 7 = set the DNS server only (`arg` = packed IPv4; mode unchanged)
///   op 8 = persist the live eth0 config (DHCP or static, with DNS) to the
///          `net_*` keys of /etc/system/desktop.conf — the keys the Settings
///          app uses, re-applied by the compositor at boot
/// Returns 1 on success, 0 if the operation had no effect (op 2 DHCP failed,
/// or the interface was missing), or a negative errno.
pub(super) fn sys_net_ifctl(pid: ProcessId, op: u64, arg: u64) -> SyscallResult {
    check_permission(pid, Capability::NET_ADMIN)?;
    match op {
        0 => Ok(crate::drivers::network::set_link("eth0", false) as i64),
        1 => Ok(crate::drivers::network::set_link("eth0", true) as i64),
        2 => {
            // Make sure the link is up first, then refresh the lease. DHCP busy-
            // polls the NIC, so run it with interrupts enabled.
            crate::drivers::network::set_link("eth0", true);
            let ok = with_blocking_net(pid, crate::drivers::network::dhcp_renew);
            Ok(ok as i64)
        }
        3 => {
            let (ip, mask, gw, dns, dhcp) = crate::drivers::network::eth0_config().ok_or(SyscallError::ENXIO)?;
            let cfg = mikro_abi::NetConfig { ip: ip.0, netmask: mask.0, gateway: gw.0, dns: dns.0, dhcp: dhcp as u32 };
            super::copy::copy_object_to_user(pid, arg, &cfg)?;
            Ok(1)
        }
        4 => {
            let cfg: mikro_abi::NetConfig = super::copy::copy_object_from_user(pid, arg)?;
            use crate::drivers::network::Ipv4Address as A;
            let ok = crate::drivers::network::set_static_config(A(cfg.ip), A(cfg.netmask), A(cfg.gateway), A(cfg.dns));
            crate::serial_println!(
                "[net] pid {} static eth0 config {}/{} gw {} dns {}: {}",
                pid,
                A(cfg.ip).to_string(),
                A(cfg.netmask).to_string(),
                A(cfg.gateway).to_string(),
                A(cfg.dns).to_string(),
                if ok { "applied" } else { "rejected" }
            );
            Ok(ok as i64)
        }
        5 => {
            // Route add from the `NetRoute` at `arg` (flags ignored: derived).
            let r: SysNetRoute = super::copy::copy_object_from_user(pid, arg)?;
            use crate::drivers::network::Ipv4Address as A;
            let iface = core::str::from_utf8(r.iface_bytes()).map_err(|_| SyscallError::EINVAL)?;
            let iface = if iface.is_empty() { "eth0" } else { iface };
            match crate::drivers::network::route_add(A(r.destination), A(r.netmask), A(r.gateway), iface, r.metric) {
                Ok(()) => Ok(1),
                Err("route exists") => Err(SyscallError::EEXIST),
                Err("no such interface") => Err(SyscallError::ENXIO),
                Err("gateway not on-link") => Err(SyscallError::ENETUNREACH),
                Err("routing table full") => Err(SyscallError::ENOMEM),
                Err(_) => Err(SyscallError::EINVAL),
            }
        }
        7 => {
            // Set the DNS resolver only (`arg` = big-endian-packed IPv4).
            let ok = crate::drivers::network::set_dns(ipv4_from_packed(arg));
            crate::serial_println!("[net] pid {} dns {}: {}", pid, ipv4_from_packed(arg).to_string(), if ok { "applied" } else { "rejected" });
            Ok(ok as i64)
        }
        8 => {
            // Persist eth0's current mode/config to /etc/system/desktop.conf.
            persist_net_config()?;
            crate::serial_println!("[net] pid {} saved eth0 config to {}", pid, DESKTOP_CONF);
            Ok(1)
        }
        6 => {
            // Route delete: exact (destination, netmask) of the `NetRoute` at `arg`.
            let r: SysNetRoute = super::copy::copy_object_from_user(pid, arg)?;
            use crate::drivers::network::Ipv4Address as A;
            if crate::drivers::network::route_del(A(r.destination), A(r.netmask)) {
                Ok(1)
            } else {
                Err(SyscallError::ENOENT)
            }
        }
        _ => Err(SyscallError::EINVAL),
    }
}

/// `getrandom(buf, len, flags)` — fill a user buffer from the kernel CSPRNG
/// (ChaCha20 DRBG, `kernel::rng`). `flags` must be 0 (the pool never blocks once
/// seeded, and it is seeded at boot). At most `MAX_IO_SIZE` bytes per call;
/// returns the number of bytes written. Ungated: randomness is not a privilege.
pub(super) fn sys_getrandom(pid: ProcessId, buf_ptr: u64, len: u64, flags: u64) -> SyscallResult {
    if flags != 0 {
        return Err(SyscallError::EINVAL);
    }
    let n = (len as usize).min(MAX_IO_SIZE);
    if n == 0 {
        return Ok(0);
    }
    validate_user_range(pid, buf_ptr, n, true)?;
    let mut buf = alloc::vec![0u8; n];
    crate::kernel::rng::fill(&mut buf);
    let r = copy_to_user(pid, buf_ptr, &buf);
    buf.fill(0);
    r?;
    Ok(n as i64)
}

/// `net_fw(op, a, b)` — administer the inbound packet filter.
///
/// Rule packing (shared with `libmikro::fw_*`):
///   spec `a`: bits 0..16 port_hi, 16..32 port_lo, 32..40 proto (0 any, 1 ICMP,
///             6 TCP, 17 UDP), bit 40 = drop (else accept), bits 48..56 =
///             insert position + 1 (0 = append)
///   src  `b`: bits 0..32 source IPv4 (big-endian packed), 32..40 prefix length
///
///   op 0 = add rule (spec a, src b)                          NET_ADMIN
///   op 1 = list: write up to b `[spec, src, hits]` u64 triples at a → count
///   op 2 = flush all rules (back to default-allow)          NET_ADMIN
///   op 3 = delete rule at index a                           NET_ADMIN
///   op 4 = total packets dropped by the filter
pub(super) fn sys_net_firewall(pid: ProcessId, op: u64, a: u64, b: u64) -> SyscallResult {
    use crate::drivers::network::{self as net, FwRule};
    match op {
        0 => {
            check_permission(pid, Capability::NET_ADMIN)?;
            let rule = FwRule {
                drop: a & (1 << 40) != 0,
                proto: (a >> 32) as u8,
                port_lo: (a >> 16) as u16,
                port_hi: a as u16,
                src: ipv4_from_packed(b & 0xffff_ffff),
                src_prefix: (b >> 32) as u8,
                hits: 0,
            };
            let pos = ((a >> 48) & 0xff) as usize;
            let index = if pos == 0 { None } else { Some(pos - 1) };
            match net::fw_add(rule, index) {
                Ok(()) => Ok(1),
                Err("rule table full") => Err(SyscallError::ENOMEM),
                Err(_) => Err(SyscallError::EINVAL),
            }
        }
        1 => {
            check_permission(pid, Capability::NET_DIAG)?;
            let (rules, _) = net::fw_list();
            let n = rules.len().min(b as usize);
            let mut out: Vec<u8> = Vec::with_capacity(n * 24);
            for r in rules.iter().take(n) {
                let spec = (r.port_hi as u64)
                    | ((r.port_lo as u64) << 16)
                    | ((r.proto as u64) << 32)
                    | ((r.drop as u64) << 40);
                let src = (ipv4_to_packed(r.src) as u64 & 0xffff_ffff) | ((r.src_prefix as u64) << 32);
                out.extend_from_slice(&spec.to_le_bytes());
                out.extend_from_slice(&src.to_le_bytes());
                out.extend_from_slice(&r.hits.to_le_bytes());
            }
            if !out.is_empty() {
                copy_to_user(pid, a, &out)?;
            }
            Ok(n as i64)
        }
        2 => {
            check_permission(pid, Capability::NET_ADMIN)?;
            net::fw_flush();
            Ok(1)
        }
        3 => {
            check_permission(pid, Capability::NET_ADMIN)?;
            if net::fw_del(a as usize) { Ok(1) } else { Err(SyscallError::ENOENT) }
        }
        4 => {
            check_permission(pid, Capability::NET_DIAG)?;
            Ok(net::fw_list().1 as i64)
        }
        _ => Err(SyscallError::EINVAL),
    }
}

/// `ntp_sync(server_ptr, flags)` — SNTP query (and by default set the clock).
/// `server_ptr` = 0 uses `pool.ntp.org`. flags bit0 = query only. Returns the
/// server time as Unix seconds. Blocking with interrupts enabled (bounded by
/// the DNS + 3×1.5 s NTP retry budget; Ctrl-C aborts with EINTR).
pub(super) fn sys_ntp_sync(pid: ProcessId, server_ptr: u64, flags: u64) -> SyscallResult {
    let query_only = flags & 1 != 0;
    check_permission(pid, Capability::NET_CONNECT)?;
    if !query_only {
        check_permission(pid, Capability::SYS_SET_TIME)?;
    }
    let server = if server_ptr == 0 {
        alloc::string::String::from(crate::drivers::network::NTP_DEFAULT_SERVER)
    } else {
        copy_c_string_from_user(pid, server_ptr, MAX_PATH_LEN)?
    };
    let res = with_blocking_net(pid, || {
        if query_only {
            crate::drivers::network::ntp_query(&server).map(|(t, _)| t)
        } else {
            crate::drivers::network::ntp_sync(&server).map(|(t, _)| t)
        }
    });
    match res {
        Ok(t) => {
            if !query_only {
                crate::serial_println!("[ntp] pid {} set the clock via NTP ({}) -> {}", pid, server, t);
            }
            Ok(t as i64)
        }
        Err("interrupted") => Err(SyscallError::EINTR),
        Err("cannot resolve NTP server") => Err(SyscallError::ENOENT),
        Err("NTP request timed out") => Err(SyscallError::ETIMEDOUT),
        Err("network unreachable") | Err("no route to host (ARP failed)") => Err(SyscallError::ENETUNREACH),
        Err(_) => Err(SyscallError::EIO),
    }
}

/// Fill the user buffer with up to `max` `SysNetIface` records. Returns the
/// number written.
pub(super) fn sys_net_ifaces(pid: ProcessId, buf_ptr: u64, max: u64) -> SyscallResult {
    use crate::drivers::network::{InterfaceState, NETWORK};
    check_permission(pid, Capability::NET_DIAG)?;
    let net = NETWORK.lock();
    let n = (net.interfaces.len()).min(max as usize);
    let mut buf = Vec::with_capacity(n * core::mem::size_of::<SysNetIface>());
    for iface in net.interfaces.iter().take(n) {
        let mut e: SysNetIface = unsafe { core::mem::zeroed() };
        fill_fixed(&mut e.name, iface.name.as_bytes());
        e.mac = iface.mac.0;
        e.ip = iface.ip.0;
        e.netmask = iface.netmask.0;
        e.gateway = iface.gateway.0;
        e.state = if iface.state == InterfaceState::Up { 1 } else { 0 };
        e.mtu = if iface.name == "lo" { 65536 } else { 1500 };
        e.rx_packets = iface.rx_packets;
        e.tx_packets = iface.tx_packets;
        e.rx_bytes = iface.rx_bytes;
        e.tx_bytes = iface.tx_bytes;
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&e as *const SysNetIface) as *const u8,
                core::mem::size_of::<SysNetIface>(),
            )
        };
        buf.extend_from_slice(bytes);
    }
    drop(net);
    copy_to_user(pid, buf_ptr, &buf)?;
    Ok(n as i64)
}

/// Fill the user buffer with up to `max` `SysNetArp` records. Returns the
/// number written.
pub(super) fn sys_net_arp(pid: ProcessId, buf_ptr: u64, max: u64) -> SyscallResult {
    use crate::drivers::network::NETWORK;
    check_permission(pid, Capability::NET_DIAG)?;
    let net = NETWORK.lock();
    let n = net.arp_cache.len().min(max as usize);
    let mut buf = Vec::with_capacity(n * core::mem::size_of::<SysNetArp>());
    for entry in net.arp_cache.iter().take(n) {
        let mut e: SysNetArp = unsafe { core::mem::zeroed() };
        e.ip = entry.ip.0;
        e.mac = entry.mac.0;
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&e as *const SysNetArp) as *const u8,
                core::mem::size_of::<SysNetArp>(),
            )
        };
        buf.extend_from_slice(bytes);
    }
    drop(net);
    copy_to_user(pid, buf_ptr, &buf)?;
    Ok(n as i64)
}

/// Fill the user buffer with up to `max` `SysNetRoute` records. Returns the
/// number written.
pub(super) fn sys_net_routes(pid: ProcessId, buf_ptr: u64, max: u64) -> SyscallResult {
    use crate::drivers::network::NETWORK;
    check_permission(pid, Capability::NET_DIAG)?;
    let net = NETWORK.lock();
    let n = net.routes.len().min(max as usize);
    let mut buf = Vec::with_capacity(n * core::mem::size_of::<SysNetRoute>());
    for r in net.routes.iter().take(n) {
        let mut e: SysNetRoute = unsafe { core::mem::zeroed() };
        e.destination = r.destination.0;
        e.netmask = r.netmask.0;
        e.gateway = r.gateway.0;
        e.flags = r.flags.0 as u32;
        e.metric = r.metric;
        fill_fixed(&mut e.iface, r.iface.as_bytes());
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&e as *const SysNetRoute) as *const u8,
                core::mem::size_of::<SysNetRoute>(),
            )
        };
        buf.extend_from_slice(bytes);
    }
    drop(net);
    copy_to_user(pid, buf_ptr, &buf)?;
    Ok(n as i64)
}

// ── sendto / recvfrom / socket options / poll / AF_UNIX / stats (306-311) ────

/// Parse a user socket address (`SockAddr` or `SockAddrUn`, told apart by the
/// leading family) of `len` bytes.
fn dest_from_user(pid: ProcessId, ptr: u64, len: u64) -> Result<Dest, SyscallError> {
    let len = (len as usize).min(core::mem::size_of::<mikro_abi::SockAddrUn>());
    if len < 2 {
        return Err(SyscallError::EINVAL);
    }
    let raw = copy_from_user(pid, ptr, len, core::mem::size_of::<mikro_abi::SockAddrUn>())?;
    let family = u16::from_le_bytes([raw[0], raw[1]]) as u64;
    if family == mikro_abi::AF_UNIX {
        let p = &raw[2..];
        let end = p.iter().position(|&b| b == 0).unwrap_or(p.len());
        let path = core::str::from_utf8(&p[..end]).map_err(|_| SyscallError::EINVAL)?;
        return Ok(Dest::Unix(alloc::string::String::from(path)));
    }
    if raw.len() < core::mem::size_of::<mikro_abi::SockAddr>() {
        return Err(SyscallError::EINVAL);
    }
    let sa: mikro_abi::SockAddr = super::copy::copy_object_from_user(pid, ptr)?;
    Ok(Dest::Inet(sockaddr_to_ip(&sa)?, sa.port))
}

/// `sendto(fd, buf, len, flags, addr_ptr, addr_len)`.
pub(super) fn sys_sock_sendto(
    pid: ProcessId,
    fd: i32,
    buf_ptr: u64,
    len: u64,
    flags: u64,
    addr_ptr: u64,
    addr_len: u64,
) -> SyscallResult {
    let id = socket_id_for_fd(pid, fd)?;
    let data = copy_from_user(pid, buf_ptr, len as usize, MAX_IO_SIZE)?;
    let to = if addr_ptr == 0 {
        None
    } else {
        let d = dest_from_user(pid, addr_ptr, addr_len)?;
        if matches!(d, Dest::Inet(..)) {
            check_permission(pid, Capability::NET_CONNECT)?;
        }
        Some(d)
    };
    fix_errno(send_common(pid, id, to, &data, flags & mikro_abi::MSG_DONTWAIT != 0))
}

/// `recvfrom(fd, buf, len, flags, addr_ptr, addr_len)`.
pub(super) fn sys_sock_recvfrom(
    pid: ProcessId,
    fd: i32,
    buf_ptr: u64,
    len: u64,
    flags: u64,
    addr_ptr: u64,
    addr_len: u64,
) -> SyscallResult {
    let id = socket_id_for_fd(pid, fd)?;
    let max = (len as usize).min(MAX_IO_SIZE);
    validate_user_range(pid, buf_ptr, max, true)?;
    let (n, from) = match recv_common(pid, id, buf_ptr, max, flags) {
        Ok(v) => v,
        Err(e) => return fix_errno(Err(e)),
    };
    if n == SYS_RETRY {
        return Ok(SYS_RETRY);
    }
    if addr_ptr != 0 {
        match from {
            Sender::Inet(ip, port) if addr_len as usize >= core::mem::size_of::<mikro_abi::SockAddr>() => {
                super::copy::copy_object_to_user(pid, addr_ptr, &ip_to_sockaddr(ip, port))?;
            }
            Sender::Unix(p) if addr_len as usize >= core::mem::size_of::<mikro_abi::SockAddrUn>() => {
                let sa = mikro_abi::SockAddrUn::new(p.as_deref().unwrap_or("").as_bytes());
                super::copy::copy_object_to_user(pid, addr_ptr, &sa)?;
            }
            _ => {}
        }
    }
    Ok(n)
}

/// `-ENOPROTOOPT` (raw; see `fix_errno`).
const ENOPROTOOPT_RAW: i64 = -92;

/// `sockopt(fd, op, level, name, value)`: op 0 = get → value, 1 = set.
pub(super) fn sys_sock_opt(pid: ProcessId, fd: i32, op: u64, level: u64, name: u64, value: u64) -> SyscallResult {
    use crate::drivers::network::SocketType;
    use mikro_abi::*;
    let id = socket_id_for_fd(pid, fd)?;
    let set = match op {
        0 => false,
        1 => true,
        _ => return Err(SyscallError::EINVAL),
    };
    let now = crate::kernel::interrupts::get_ticks();
    let mut n = net::NETWORK.lock();
    let s = n.get_socket_mut(id).ok_or(SyscallError::EBADF)?;
    let ty = s.socket_type;
    let stream = match ty {
        SocketType::Tcp => true,
        SocketType::Unix => s.unix.as_ref().map_or(false, |u| u.stream),
        _ => false,
    };
    let tcp = ty == SocketType::Tcp;
    let ms_val = value.min(u32::MAX as u64) as u32;
    let ro = |set: bool, v: i64| -> SyscallResult { if set { Err(SyscallError::EINVAL) } else { Ok(v) } };
    match (level, name) {
        (SOL_SOCKET, SO_REUSEADDR) => {
            if set {
                s.reuse_addr = value != 0;
            }
            Ok(s.reuse_addr as i64)
        }
        (SOL_SOCKET, SO_TYPE) => ro(set, if stream { SOCK_STREAM as i64 } else { SOCK_DGRAM as i64 }),
        (SOL_SOCKET, SO_ERROR) => {
            if set {
                return Err(SyscallError::EINVAL);
            }
            // TCP's connection error stays sticky for read/write; the ICMP
            // soft error is consumed.
            let e = if tcp { s.tcb.error.or_else(|| s.icmp_err.take()) } else { s.icmp_err.take() };
            Ok(e.map_or(0, sockerr_errno))
        }
        (SOL_SOCKET, SO_SNDBUF) => ro(
            set,
            match ty {
                SocketType::Tcp => net::tcp::SND_BUF_CAP as i64,
                SocketType::Unix => net::unix::STREAM_BUF as i64,
                _ => 65535,
            },
        ),
        (SOL_SOCKET, SO_RCVBUF) => ro(
            set,
            match ty {
                SocketType::Tcp => net::tcp::RCV_BUF_CAP as i64,
                SocketType::Unix => net::unix::STREAM_BUF as i64,
                _ => 256 * 1024,
            },
        ),
        (SOL_SOCKET, SO_RCVTIMEO) => {
            if set {
                s.rcv_timeout_ms = ms_val;
            }
            Ok(s.rcv_timeout_ms as i64)
        }
        (SOL_SOCKET, SO_SNDTIMEO) => {
            if set {
                s.snd_timeout_ms = ms_val;
            }
            Ok(s.snd_timeout_ms as i64)
        }
        (SOL_SOCKET, SO_KEEPALIVE) if tcp => {
            if set {
                s.tcb.keepalive = value != 0;
                s.tcb.last_rx = now.max(1);
                s.tcb.ka_sent = 0;
            }
            Ok(s.tcb.keepalive as i64)
        }
        (IPPROTO_TCP, TCP_NODELAY) if tcp => {
            if set {
                s.tcb.nodelay = value != 0;
            }
            Ok(s.tcb.nodelay as i64)
        }
        (IPPROTO_TCP, TCP_KEEPIDLE) | (IPPROTO_TCP, TCP_KEEPINTVL) if tcp => {
            let idle = name == TCP_KEEPIDLE;
            if set {
                if value == 0 || value > 32767 {
                    return Err(SyscallError::EINVAL);
                }
                if idle {
                    s.tcb.ka_idle_s = value as u32;
                } else {
                    s.tcb.ka_intvl_s = value as u32;
                }
            }
            Ok(if idle { s.tcb.ka_idle_s } else { s.tcb.ka_intvl_s } as i64)
        }
        (IPPROTO_TCP, TCP_KEEPCNT) if tcp => {
            if set {
                if value == 0 || value > 127 {
                    return Err(SyscallError::EINVAL);
                }
                s.tcb.ka_cnt = value as u8;
            }
            Ok(s.tcb.ka_cnt as i64)
        }
        (IPPROTO_IP, IP_TTL) if ty != SocketType::Unix => {
            if set {
                if value == 0 || value > 255 {
                    return Err(SyscallError::EINVAL);
                }
                s.ttl = value as u8;
            }
            Ok(s.ttl as i64)
        }
        (IPPROTO_IP, IP_RECVERR) if ty != SocketType::Unix => {
            if set {
                return Err(SyscallError::EINVAL);
            }
            Ok(match s.last_icmp.take() {
                Some((router, t, c)) => {
                    (ipv4_to_packed(router) & 0xffff_ffff) | ((t as i64) << 32) | ((c as i64) << 40) | (1 << 48)
                }
                None => 0,
            })
        }
        _ => Ok(ENOPROTOOPT_RAW),
    }
}

// ── poll ──────────────────────────────────────────────────────────────────────

const POLL_MAX: usize = 64;

/// Blocking polls in progress: (pid, fds_ptr, start tick, last re-run tick).
/// A `SYS_RETRY` re-run finds its start here; an entry not re-run for 500 ms
/// is stale (that poll was interrupted) and a new poll starts afresh.
static POLL_WAITS: spin::Mutex<Vec<(ProcessId, u64, u64, u64)>> = spin::Mutex::new(Vec::new());

enum PollKind {
    Sock(u32),
    PipeRead,
    PipeWrite,
    File,
    Invalid,
}

/// Fill `revents` for every entry; returns how many are non-zero.
fn poll_scan(pid: ProcessId, fds: &mut [mikro_abi::PollFd]) -> i64 {
    use mikro_abi::{POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT};
    let kinds: Vec<PollKind> = {
        let tables = FD_TABLES.lock();
        let table = tables.get(&pid);
        fds.iter()
            .map(|p| {
                let Some(d) = table.and_then(|t| t.get(p.fd).ok()) else { return PollKind::Invalid };
                if let Some(id) = d.socket_id() {
                    PollKind::Sock(id)
                } else if d.pipe_reader().is_some() {
                    PollKind::PipeRead
                } else if d.pipe_writer().is_some() {
                    PollKind::PipeWrite
                } else {
                    PollKind::File
                }
            })
            .collect()
    };
    let mut ready = 0;
    for (p, k) in fds.iter_mut().zip(kinds) {
        p.revents = 0;
        if p.fd < 0 {
            continue;
        }
        let have: i16 = match k {
            PollKind::Invalid => POLLNVAL,
            // No readiness query is exported by the pipe module: pipe ends
            // report ready (a read/write may then still block).
            PollKind::PipeRead => POLLIN,
            PollKind::PipeWrite => POLLOUT,
            PollKind::File => POLLIN | POLLOUT,
            PollKind::Sock(id) => match sock_poll_bits(id) {
                Ok(b) => {
                    let mut r = 0;
                    if b & mikro_abi::SOCK_POLL_IN != 0 {
                        r |= POLLIN;
                    }
                    if b & mikro_abi::SOCK_POLL_OUT != 0 {
                        r |= POLLOUT;
                    }
                    if b & mikro_abi::SOCK_POLL_HUP != 0 {
                        r |= POLLHUP;
                    }
                    if b & mikro_abi::SOCK_POLL_ERR != 0 {
                        r |= POLLERR;
                    }
                    r
                }
                Err(_) => POLLNVAL,
            },
        };
        p.revents = have & (p.events | POLLERR | POLLHUP | POLLNVAL);
        if p.revents != 0 {
            ready += 1;
        }
    }
    ready
}

/// `poll(fds_ptr, nfds, timeout_ms)`.
pub(super) fn sys_poll(pid: ProcessId, fds_ptr: u64, nfds: u64, timeout: u64) -> SyscallResult {
    let n = nfds as usize;
    if n > POLL_MAX {
        return Err(SyscallError::EINVAL);
    }
    let sz = core::mem::size_of::<mikro_abi::PollFd>();
    let mut fds: Vec<mikro_abi::PollFd> = Vec::with_capacity(n);
    if n > 0 {
        validate_user_range(pid, fds_ptr, n * sz, true)?;
        let raw = copy_from_user(pid, fds_ptr, n * sz, POLL_MAX * sz)?;
        for c in raw.chunks_exact(sz) {
            fds.push(mikro_abi::PollFd {
                fd: i32::from_le_bytes([c[0], c[1], c[2], c[3]]),
                events: i16::from_le_bytes([c[4], c[5]]),
                revents: 0,
            });
        }
    }
    let timeout = timeout as i64; // < 0 = forever
    let write_back = |fds: &[mikro_abi::PollFd]| -> Result<(), SyscallError> {
        if fds.is_empty() {
            return Ok(());
        }
        let mut out = Vec::with_capacity(fds.len() * sz);
        for p in fds {
            out.extend_from_slice(&p.fd.to_le_bytes());
            out.extend_from_slice(&p.events.to_le_bytes());
            out.extend_from_slice(&p.revents.to_le_bytes());
        }
        copy_to_user(pid, fds_ptr, &out)
    };
    let done = |pid: ProcessId| POLL_WAITS.lock().retain(|w| !(w.0 == pid && w.1 == fds_ptr));
    net::net_poll();
    let ready = poll_scan(pid, &mut fds);
    if ready > 0 || timeout == 0 {
        done(pid);
        write_back(&fds)?;
        return Ok(ready);
    }
    let ticks = |ms: i64| crate::kernel::interrupts::ms_to_ticks(ms as u64);
    if pid == 0 {
        // Kernel shell: no restart machinery — spin with interrupts on.
        let r = with_blocking_net(pid, || {
            let start = crate::kernel::interrupts::get_ticks();
            loop {
                net::net_poll();
                let r = poll_scan(pid, &mut fds);
                if r > 0 {
                    return Ok(r);
                }
                if timeout > 0 && crate::kernel::interrupts::get_ticks().wrapping_sub(start) > ticks(timeout) {
                    return Ok(0);
                }
                if crate::shell::interrupt_requested() {
                    return Err(SyscallError::EINTR);
                }
                core::hint::spin_loop();
            }
        })?;
        write_back(&fds)?;
        return Ok(r);
    }
    let now = crate::kernel::interrupts::get_ticks();
    let mut w = POLL_WAITS.lock();
    let stale = ticks(500).max(2);
    match w.iter().position(|e| e.0 == pid && e.1 == fds_ptr) {
        Some(i) if now.wrapping_sub(w[i].3) <= stale => {
            w[i].3 = now;
            if timeout > 0 && now.wrapping_sub(w[i].2) > ticks(timeout) {
                w.remove(i);
                drop(w);
                write_back(&fds)?;
                return Ok(0);
            }
        }
        other => {
            if let Some(i) = other {
                w.remove(i);
            }
            if w.len() >= 256 {
                w.remove(0);
            }
            w.push((pid, fds_ptr, now, now));
        }
    }
    Ok(SYS_RETRY)
}

// ── AF_UNIX addressing ────────────────────────────────────────────────────────

/// `sock_unix(fd, op, ptr, len)`: 0 bind(path), 1 connect(path),
/// 2 getsockname / 3 getpeername → `SockAddrUn` at ptr, 4 socketpair(type =
/// len) → [i32; 2] at ptr.
pub(super) fn sys_sock_unix(pid: ProcessId, fd: i32, op: u64, ptr: u64, len: u64) -> SyscallResult {
    use crate::drivers::network::SocketType;
    if op == 4 {
        let stream = match len {
            1 => true,
            2 => false,
            _ => return Err(SyscallError::EPROTONOSUPPORT),
        };
        validate_user_range(pid, ptr, 8, true)?;
        let (a, b) = net::unix::socketpair(stream);
        let fa = match install_socket_fd(pid, a) {
            Ok(f) => f,
            Err(e) => {
                net::close_socket(b);
                return Err(e);
            }
        };
        let fb = match install_socket_fd(pid, b) {
            Ok(f) => f,
            Err(e) => {
                // Undo the first descriptor (the socket closes with it).
                if let Some(t) = FD_TABLES.lock().get_mut(&pid) {
                    let _ = t.close(fa);
                }
                net::close_socket(a);
                return Err(e);
            }
        };
        let mut out = [0u8; 8];
        out[..4].copy_from_slice(&fa.to_le_bytes());
        out[4..].copy_from_slice(&fb.to_le_bytes());
        copy_to_user(pid, ptr, &out)?;
        return Ok(0);
    }
    let id = socket_id_for_fd(pid, fd)?;
    if !matches!(socket_type_of(id)?, SocketType::Unix) {
        return Err(SyscallError::EINVAL);
    }
    match op {
        0 | 1 => {
            let raw = copy_from_user(pid, ptr, len as usize, net::unix::PATH_MAX + 1)?;
            let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            let path = core::str::from_utf8(&raw[..end]).map_err(|_| SyscallError::EINVAL)?;
            if op == 0 {
                net::unix::bind(id, path).map_err(sockerr)?;
                return Ok(0);
            }
            let (nonblock, _) = sock_flags(id);
            match drive(pid, nonblock, || net::unix::connect(id, path))? {
                Step::Ready(()) => Ok(0),
                Step::Retry => Ok(SYS_RETRY),
            }
        }
        2 | 3 => {
            let name = net::unix::name(id, op == 3).map_err(sockerr)?;
            let sa = mikro_abi::SockAddrUn::new(name.as_deref().unwrap_or("").as_bytes());
            super::copy::copy_object_to_user(pid, ptr, &sa)?;
            Ok(0)
        }
        _ => Err(SyscallError::EINVAL),
    }
}

// ── statistics ────────────────────────────────────────────────────────────────

/// `net_stats(kind, buf, max)`: 0 = protocol counters (u64 array in
/// `NET_STAT_NAMES` order), 1 = `NetSockStats` per socket.
pub(super) fn sys_net_stats(pid: ProcessId, kind: u64, buf_ptr: u64, max: u64) -> SyscallResult {
    use crate::drivers::network::SocketType;
    check_permission(pid, Capability::NET_DIAG)?;
    match kind {
        0 => {
            let snap = net::stats::snapshot();
            let n = snap.len().min(max as usize);
            let mut out = Vec::with_capacity(n * 8);
            for v in snap.iter().take(n) {
                out.extend_from_slice(&v.to_le_bytes());
            }
            if !out.is_empty() {
                copy_to_user(pid, buf_ptr, &out)?;
            }
            Ok(n as i64)
        }
        1 => {
            let recs: Vec<mikro_abi::NetSockStats> = {
                let n = net::NETWORK.lock();
                n.sockets
                    .iter()
                    .filter(|s| s.socket_type != SocketType::Raw)
                    .take(max as usize)
                    .map(|s| {
                        let mut r = mikro_abi::NetSockStats::zeroed();
                        r.id = s.id;
                        (r.proto, r.family) = match s.socket_type {
                            SocketType::Tcp => (6, if s.v6 { 6 } else { 4 }),
                            SocketType::Udp => (17, if s.v6 { 6 } else { 4 }),
                            _ => (0, 1),
                        };
                        r.rx_packets = s.stats.rx_packets;
                        r.tx_packets = s.stats.tx_packets;
                        r.rx_bytes = s.stats.rx_bytes;
                        r.tx_bytes = s.stats.tx_bytes;
                        r.drops = s.stats.drops;
                        r.retrans = s.stats.retrans;
                        r
                    })
                    .collect()
            };
            let sz = core::mem::size_of::<mikro_abi::NetSockStats>();
            let mut out = Vec::with_capacity(recs.len() * sz);
            for r in recs.iter() {
                let bytes = unsafe { core::slice::from_raw_parts((r as *const mikro_abi::NetSockStats) as *const u8, sz) };
                out.extend_from_slice(bytes);
            }
            if !out.is_empty() {
                copy_to_user(pid, buf_ptr, &out)?;
            }
            Ok(recs.len() as i64)
        }
        _ => Err(SyscallError::EINVAL),
    }
}

// ── persisted network configuration ──────────────────────────────────────────

/// The file the Settings app (apps/gui desktop_config.rs) persists its network
/// mode to; `ifconfig` writes the same keys so both agree, and the compositor
/// re-applies a static configuration from it at every boot.
const DESKTOP_CONF: &str = "/etc/system/desktop.conf";

/// Rewrite the `net_*` keys of `/etc/system/desktop.conf` from eth0's live
/// configuration (other keys are preserved). DHCP mode writes `net_static=0`
/// and leaves the remembered manual values alone.
fn persist_net_config() -> Result<(), SyscallError> {
    use crate::servers::filesystem::FILESYSTEM;
    use alloc::string::String;
    let (ip, mask, gw, dns, dhcp) = net::eth0_config().ok_or(SyscallError::ENXIO)?;
    let fmt = |a: net::Ipv4Address| a.to_string();
    let old: Vec<u8> = FILESYSTEM.lock().read_file(DESKTOP_CONF).map(|b| b.to_vec()).unwrap_or_default();
    let old = String::from_utf8_lossy(&old);
    let mine: &[&str] = if dhcp { &["net_static"] } else { &["net_static", "net_ip", "net_mask", "net_gw", "net_dns"] };
    let mut out = String::new();
    for line in old.lines() {
        let key = line.split_once('=').map(|(k, _)| k.trim()).unwrap_or("");
        if mine.contains(&key) {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(if dhcp { "net_static=0\n" } else { "net_static=1\n" });
    if !dhcp {
        for (k, v) in [("net_ip", ip), ("net_mask", mask), ("net_gw", gw), ("net_dns", dns)] {
            out.push_str(k);
            out.push('=');
            out.push_str(&fmt(v));
            out.push('\n');
        }
    }
    let path = {
        let mut fs = FILESYSTEM.lock();
        if !fs.exists(DESKTOP_CONF) {
            let _ = fs.create_dir_all("/etc/system");
            fs.create_file("/etc/system", "desktop.conf").map_err(|_| SyscallError::EIO)?;
            // Owned by the desktop shell's service user, as main.rs sets it up.
            let _ = fs.set_owner(DESKTOP_CONF, 1, 1);
            let _ = fs.set_mode(DESKTOP_CONF, 0o644);
        }
        fs.write_file(DESKTOP_CONF, out.as_bytes()).map_err(|_| SyscallError::EIO)?;
        fs.canonical_path(DESKTOP_CONF)
    };
    super::persist::sync_content_to_disk(&path, out.as_bytes())
}
