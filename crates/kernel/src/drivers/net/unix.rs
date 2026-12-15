//! AF_UNIX (local) sockets: SOCK_STREAM and SOCK_DGRAM.
//!
//! A Unix socket is an ordinary entry in `NETWORK.sockets` (type
//! `SocketType::Unix`) carrying a `UnixState`, so it shares the socket id
//! space, the per-process fd table, `read`/`write`/`close`, `poll` and the
//! socket options with IP sockets. Everything happens under the NETWORK lock;
//! nothing touches the wire.
//!
//! Names live in a kernel-wide *abstract namespace* keyed by the path string
//! given to `bind` (no VFS node is created, so there is nothing to unlink and
//! no stale socket files after a crash; a name is released when its socket
//! closes). There are no per-name permissions — like Linux abstract sockets,
//! any process can connect to a bound name.
//!
//! Stream sockets: `connect` to a listening name queues a new server-side
//! socket on the listener (bounded by its backlog; a full backlog makes the
//! connect wait) and returns at once, connected. Each side has a 64 KiB
//! receive buffer the peer writes into; closing (or `shutdown(SHUT_WR)`) gives
//! the peer EOF after the buffered data, and writing to a closed peer is EPIPE.
//! Datagram sockets: `sendto(name)` (or the `connect`ed default) queues one
//! message, with the sender's name, on the socket bound to that name (at most
//! 64 queued; full = wait / EAGAIN). `socketpair` creates two connected sockets.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

use super::{NetworkStack, SockErr, SocketType, NETWORK};

pub const STREAM_BUF: usize = 64 * 1024;
const DGRAM_QUEUE: usize = 64;
const DGRAM_MAX: usize = 64 * 1024;
const BACKLOG_DEFAULT: usize = 8;
const BACKLOG_MAX: usize = 64;
pub const PATH_MAX: usize = 107;

pub struct UnixState {
    pub stream: bool,
    /// Bound name.
    pub path: Option<String>,
    /// Stream: the connected peer socket (0 = none / gone).
    pub peer: u32,
    /// Stream: the peer's name (getpeername). Datagram: the connected default
    /// destination.
    pub peer_path: Option<String>,
    pub connected: bool,
    pub listening: bool,
    pub backlog: usize,
    pub accept_q: VecDeque<u32>,
    /// Stream receive buffer.
    pub rx: VecDeque<u8>,
    /// Datagram receive queue: (sender name, message).
    pub dgrams: VecDeque<(Option<String>, Vec<u8>)>,
    /// The peer closed or shut down its write side: EOF after `rx` drains.
    pub peer_closed: bool,
    pub rd_shut: bool,
    pub wr_shut: bool,
    /// Accepted socket: the listener's name (its getsockname).
    pub accepted_name: Option<String>,
}

impl UnixState {
    fn new(stream: bool) -> Self {
        UnixState {
            stream,
            path: None,
            peer: 0,
            peer_path: None,
            connected: false,
            listening: false,
            backlog: BACKLOG_DEFAULT,
            accept_q: VecDeque::new(),
            rx: VecDeque::new(),
            dgrams: VecDeque::new(),
            peer_closed: false,
            rd_shut: false,
            wr_shut: false,
            accepted_name: None,
        }
    }
}

fn st(net: &NetworkStack, id: u32) -> Result<&UnixState, SockErr> {
    net.get_socket(id).and_then(|s| s.unix.as_deref()).ok_or(SockErr::BadSock)
}

fn st_mut(net: &mut NetworkStack, id: u32) -> Result<&mut UnixState, SockErr> {
    net.get_socket_mut(id).and_then(|s| s.unix.as_deref_mut()).ok_or(SockErr::BadSock)
}

fn new_sock(net: &mut NetworkStack, stream: bool) -> u32 {
    let id = net.create_socket(SocketType::Unix);
    if let Some(s) = net.get_socket_mut(id) {
        s.unix = Some(Box::new(UnixState::new(stream)));
        // Local IPC: blocking reads wait indefinitely (IP sockets default to 5 s).
        s.rcv_timeout_ms = 0;
    }
    id
}

/// Create an unbound AF_UNIX socket.
pub fn create(stream: bool) -> u32 {
    new_sock(&mut NETWORK.lock(), stream)
}

/// The socket bound to `path` (of the given kind).
fn lookup(net: &NetworkStack, path: &str, stream: bool) -> Option<u32> {
    net.sockets
        .iter()
        .find(|s| s.unix.as_ref().map_or(false, |u| u.stream == stream && u.path.as_deref() == Some(path)))
        .map(|s| s.id)
}

fn valid_path(path: &str) -> bool {
    !path.is_empty() && path.len() <= PATH_MAX && !path.bytes().any(|b| b == 0)
}

pub fn bind(id: u32, path: &str) -> Result<(), SockErr> {
    if !valid_path(path) {
        return Err(SockErr::Inval);
    }
    let mut net = NETWORK.lock();
    let taken = net.sockets.iter().any(|s| s.unix.as_ref().map_or(false, |u| u.path.as_deref() == Some(path)));
    let u = st_mut(&mut net, id)?;
    if u.path.is_some() {
        return Err(SockErr::Inval);
    }
    if taken {
        return Err(SockErr::AddrInUse);
    }
    u.path = Some(String::from(path));
    Ok(())
}

pub fn listen(id: u32, backlog: u64) -> Result<(), SockErr> {
    let mut net = NETWORK.lock();
    let u = st_mut(&mut net, id)?;
    if !u.stream || u.connected {
        return Err(SockErr::Inval);
    }
    if u.path.is_none() {
        return Err(SockErr::Inval);
    }
    u.listening = true;
    u.backlog = if backlog == 0 { BACKLOG_DEFAULT } else { (backlog as usize).min(BACKLOG_MAX) };
    Ok(())
}

/// connect(): stream → queue a server-side socket on the listener (Again
/// while its backlog is full); datagram → set the default destination.
pub fn connect(id: u32, path: &str) -> Result<(), SockErr> {
    if !valid_path(path) {
        return Err(SockErr::Inval);
    }
    let mut net = NETWORK.lock();
    let (stream, connected, listening, my_path) = {
        let u = st(&net, id)?;
        (u.stream, u.connected, u.listening, u.path.clone())
    };
    if !stream {
        if lookup(&net, path, false).is_none() {
            return Err(SockErr::Refused);
        }
        let u = st_mut(&mut net, id)?;
        u.peer_path = Some(String::from(path));
        u.connected = true;
        return Ok(());
    }
    if connected {
        return Err(SockErr::IsConn);
    }
    if listening {
        return Err(SockErr::Inval);
    }
    let Some(lid) = lookup(&net, path, true) else { return Err(SockErr::Refused) };
    {
        let l = st(&net, lid)?;
        if !l.listening {
            return Err(SockErr::Refused);
        }
        if l.accept_q.len() >= l.backlog {
            return Err(SockErr::Again);
        }
    }
    let child = new_sock(&mut net, true);
    {
        let c = st_mut(&mut net, child)?;
        c.accepted_name = Some(String::from(path));
        c.peer = id;
        c.peer_path = my_path;
        c.connected = true;
    }
    {
        let u = st_mut(&mut net, id)?;
        u.peer = child;
        u.peer_path = Some(String::from(path));
        u.connected = true;
    }
    st_mut(&mut net, lid)?.accept_q.push_back(child);
    Ok(())
}

/// Take one pending connection. Ok(None) = none yet.
pub fn accept(id: u32) -> Result<Option<u32>, SockErr> {
    let mut net = NETWORK.lock();
    let u = st_mut(&mut net, id)?;
    if !u.listening {
        return Err(SockErr::Inval);
    }
    Ok(u.accept_q.pop_front())
}

/// Stream write: append to the peer's receive buffer (partial writes when it
/// is nearly full; Again when full).
pub fn write(id: u32, data: &[u8]) -> Result<usize, SockErr> {
    let mut net = NETWORK.lock();
    let (stream, connected, wr_shut, peer) = {
        let u = st(&net, id)?;
        (u.stream, u.connected, u.wr_shut, u.peer)
    };
    if !stream {
        drop(net);
        return sendto(id, None, data);
    }
    if !connected {
        return Err(SockErr::NotConn);
    }
    if wr_shut || peer == 0 {
        return Err(SockErr::Pipe);
    }
    if data.is_empty() {
        return Ok(0);
    }
    let p = match st_mut(&mut net, peer) {
        Ok(p) => p,
        Err(_) => return Err(SockErr::Pipe),
    };
    if p.rd_shut {
        return Err(SockErr::Pipe);
    }
    let room = STREAM_BUF.saturating_sub(p.rx.len());
    if room == 0 {
        return Err(SockErr::Again);
    }
    let n = room.min(data.len());
    p.rx.extend(data[..n].iter().copied());
    if let Some(s) = net.get_socket_mut(peer) {
        s.stats.rx_packets += 1;
        s.stats.rx_bytes += n as u64;
    }
    if let Some(s) = net.get_socket_mut(id) {
        s.stats.tx_packets += 1;
        s.stats.tx_bytes += n as u64;
    }
    Ok(n)
}

/// Stream read of up to `max` bytes (Ok(empty) = EOF). Datagram sockets
/// return one message.
pub fn read(id: u32, max: usize, peek: bool) -> Result<Vec<u8>, SockErr> {
    let mut net = NETWORK.lock();
    let u = st_mut(&mut net, id)?;
    if !u.stream {
        drop(net);
        return recvfrom(id, peek).map(|(d, _)| d);
    }
    if !u.rx.is_empty() && max > 0 {
        let n = max.min(u.rx.len());
        return Ok(if peek { u.rx.range(..n).copied().collect() } else { u.rx.drain(..n).collect() });
    }
    if u.peer_closed || u.rd_shut {
        return Ok(Vec::new());
    }
    if !u.connected {
        return Err(SockErr::NotConn);
    }
    Err(SockErr::Again)
}

/// Datagram send to `to` (None = connected default).
pub fn sendto(id: u32, to: Option<&str>, data: &[u8]) -> Result<usize, SockErr> {
    let mut net = NETWORK.lock();
    let (stream, from, def) = {
        let u = st(&net, id)?;
        (u.stream, u.path.clone(), u.peer_path.clone())
    };
    if stream {
        drop(net);
        return write(id, data);
    }
    if data.len() > DGRAM_MAX {
        return Err(SockErr::MsgSize);
    }
    let dest = match to {
        Some(p) => String::from(p),
        None => def.ok_or(SockErr::NotConn)?,
    };
    let Some(tid) = lookup(&net, &dest, false) else { return Err(SockErr::Refused) };
    let t = st_mut(&mut net, tid)?;
    if t.rd_shut {
        return Err(SockErr::Refused);
    }
    if t.dgrams.len() >= DGRAM_QUEUE {
        return Err(SockErr::Again);
    }
    t.dgrams.push_back((from, data.to_vec()));
    if let Some(s) = net.get_socket_mut(tid) {
        s.stats.rx_packets += 1;
        s.stats.rx_bytes += data.len() as u64;
    }
    if let Some(s) = net.get_socket_mut(id) {
        s.stats.tx_packets += 1;
        s.stats.tx_bytes += data.len() as u64;
    }
    Ok(data.len())
}

/// Datagram receive: (message, sender name).
pub fn recvfrom(id: u32, peek: bool) -> Result<(Vec<u8>, Option<String>), SockErr> {
    let mut net = NETWORK.lock();
    let u = st_mut(&mut net, id)?;
    if u.stream {
        let peer = u.peer_path.clone();
        drop(net);
        return read(id, STREAM_BUF, peek).map(|d| (d, peer));
    }
    if peek {
        if let Some((f, d)) = u.dgrams.front() {
            return Ok((d.clone(), f.clone()));
        }
    } else if let Some((f, d)) = u.dgrams.pop_front() {
        return Ok((d, f));
    }
    if u.rd_shut {
        return Ok((Vec::new(), None));
    }
    Err(SockErr::Again)
}

/// Readiness bits (`SOCK_POLL_*`).
pub fn poll(id: u32) -> Result<i64, SockErr> {
    let net = NETWORK.lock();
    let u = st(&net, id)?;
    let mut r = 0i64;
    let eof = u.stream && (u.peer_closed || u.rd_shut);
    if !u.rx.is_empty() || !u.dgrams.is_empty() || eof || !u.accept_q.is_empty() {
        r |= 1;
    }
    if u.stream {
        if u.connected && !u.wr_shut && u.peer != 0 {
            let room = net
                .get_socket(u.peer)
                .and_then(|p| p.unix.as_deref())
                .map_or(false, |p| p.rx.len() < STREAM_BUF && !p.rd_shut);
            if room {
                r |= 2;
            }
        }
        if eof {
            r |= 4;
        }
        if u.connected && (u.peer == 0 || u.peer_closed) && u.rx.is_empty() {
            r |= 4;
        }
    } else {
        r |= 2;
    }
    Ok(r)
}

pub fn shutdown(id: u32, how: u64) -> Result<(), SockErr> {
    let mut net = NETWORK.lock();
    let (stream, connected, peer) = {
        let u = st(&net, id)?;
        (u.stream, u.connected, u.peer)
    };
    if stream && !connected {
        return Err(SockErr::NotConn);
    }
    let u = st_mut(&mut net, id)?;
    if how & 1 != 0 {
        u.rd_shut = true;
        u.rx.clear();
        u.dgrams.clear();
    }
    if how & 2 != 0 {
        u.wr_shut = true;
        if peer != 0 {
            if let Ok(p) = st_mut(&mut net, peer) {
                p.peer_closed = true;
            }
        }
    }
    Ok(())
}

/// Close: the peer sees EOF, a listener's unaccepted connections are closed,
/// the name is released.
pub fn close(id: u32) {
    let mut net = NETWORK.lock();
    close_locked(&mut net, id);
}

fn close_locked(net: &mut NetworkStack, id: u32) {
    let Ok(u) = st_mut(net, id) else { return };
    let peer = u.peer;
    let pending: Vec<u32> = u.accept_q.drain(..).collect();
    if peer != 0 {
        if let Ok(p) = st_mut(net, peer) {
            p.peer_closed = true;
            p.peer = 0;
        }
    }
    net.sockets.retain(|s| s.id != id);
    for c in pending {
        close_locked(net, c);
    }
}

/// Two connected sockets.
pub fn socketpair(stream: bool) -> (u32, u32) {
    let mut net = NETWORK.lock();
    let a = new_sock(&mut net, stream);
    let b = new_sock(&mut net, stream);
    if stream {
        if let Ok(u) = st_mut(&mut net, a) {
            u.peer = b;
            u.connected = true;
        }
        if let Ok(u) = st_mut(&mut net, b) {
            u.peer = a;
            u.connected = true;
        }
    } else {
        // Unnamed datagram pair: give each an internal name so they can
        // address each other (hidden from bind collisions by the prefix).
        let na = alloc::format!("\u{1}pair-{}", a);
        let nb = alloc::format!("\u{1}pair-{}", b);
        if let Ok(u) = st_mut(&mut net, a) {
            u.path = Some(na.clone());
            u.peer_path = Some(nb.clone());
            u.connected = true;
        }
        if let Ok(u) = st_mut(&mut net, b) {
            u.path = Some(nb);
            u.peer_path = Some(na);
            u.connected = true;
        }
    }
    (a, b)
}

/// getsockname / getpeername.
pub fn name(id: u32, peer: bool) -> Result<Option<String>, SockErr> {
    let net = NETWORK.lock();
    let u = st(&net, id)?;
    let n = if peer {
        if !u.connected {
            return Err(SockErr::NotConn);
        }
        u.peer_path.clone()
    } else {
        u.path.clone().or_else(|| u.accepted_name.clone())
    };
    // Internal socketpair names are not exposed.
    Ok(n.filter(|p| !p.starts_with('\u{1}')))
}

/// Is this a stream (vs datagram) Unix socket?
pub fn is_stream(id: u32) -> Option<bool> {
    let net = NETWORK.lock();
    st(&net, id).ok().map(|u| u.stream)
}
