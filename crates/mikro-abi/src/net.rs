//! Networking boundary types: address-family/socket constants and the
//! interface / ARP / route records returned by the `net_*` syscalls.

use crate::static_assert_size;

// Socket address families / types (AF_INET only, for now).
pub const AF_INET: u64 = 2;
pub const SOCK_STREAM: u64 = 1; // TCP
pub const SOCK_DGRAM: u64 = 2; // UDP

/// Network interface info returned by `net_ifaces`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NetIface {
    pub name: [u8; 16],
    pub mac: [u8; 6],
    pub _pad: [u8; 2],
    pub ip: [u8; 4],
    pub netmask: [u8; 4],
    pub gateway: [u8; 4],
    pub state: u32, // 1 = up, 0 = down
    pub mtu: u32,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}
static_assert_size!(NetIface, 80);

impl NetIface {
    pub const fn zeroed() -> Self {
        NetIface {
            name: [0; 16],
            mac: [0; 6],
            _pad: [0; 2],
            ip: [0; 4],
            netmask: [0; 4],
            gateway: [0; 4],
            state: 0,
            mtu: 0,
            rx_packets: 0,
            tx_packets: 0,
            rx_bytes: 0,
            tx_bytes: 0,
        }
    }
    pub fn name_bytes(&self) -> &[u8] {
        let len = self.name.iter().position(|&b| b == 0).unwrap_or(self.name.len());
        &self.name[..len]
    }
    pub fn is_up(&self) -> bool {
        self.state == 1
    }
}

/// ARP cache entry returned by `net_arp`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NetArp {
    pub ip: [u8; 4],
    pub mac: [u8; 6],
    pub _pad: [u8; 2],
}
static_assert_size!(NetArp, 12);

impl NetArp {
    pub const fn zeroed() -> Self {
        NetArp { ip: [0; 4], mac: [0; 6], _pad: [0; 2] }
    }
}

/// Routing-table entry returned by `net_routes`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NetRoute {
    pub destination: [u8; 4],
    pub netmask: [u8; 4],
    pub gateway: [u8; 4],
    pub flags: u32,
    pub metric: u32,
    pub iface: [u8; 16],
}
static_assert_size!(NetRoute, 36);

impl NetRoute {
    pub const fn zeroed() -> Self {
        NetRoute {
            destination: [0; 4],
            netmask: [0; 4],
            gateway: [0; 4],
            flags: 0,
            metric: 0,
            iface: [0; 16],
        }
    }
    pub fn iface_bytes(&self) -> &[u8] {
        let len = self.iface.iter().position(|&b| b == 0).unwrap_or(self.iface.len());
        &self.iface[..len]
    }
}

/// Pack a 4-byte IPv4 address into the big-endian u32 the kernel expects.
pub fn ipv4_pack(ip: [u8; 4]) -> u64 {
    ((ip[0] as u64) << 24) | ((ip[1] as u64) << 16) | ((ip[2] as u64) << 8) | (ip[3] as u64)
}

/// Unpack a big-endian u32 (as returned by `resolve`) into 4 bytes.
pub fn ipv4_unpack(v: u64) -> [u8; 4] {
    [(v >> 24) as u8, (v >> 16) as u8, (v >> 8) as u8, v as u8]
}

/// IPv4 configuration of eth0, read/written via `net_ifctl` ops 3 / 4.
/// `dhcp` = 1 when the address came from a DHCP lease, 0 when set manually.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct NetConfig {
    pub ip: [u8; 4],
    pub netmask: [u8; 4],
    pub gateway: [u8; 4],
    pub dns: [u8; 4],
    pub dhcp: u32,
}
static_assert_size!(NetConfig, 20);

// ── IPv6 / generic socket addresses (syscalls 278-283) ────────────────────────

pub const AF_INET6: u64 = 10;

/// A socket address for `sock_addr` / `resolve_addr` / `accept`. IPv4 uses
/// `addr[0..4]` (rest zero); IPv6 uses all 16 bytes. `family` is `AF_INET` (2)
/// or `AF_INET6` (10). `port` is in host byte order.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SockAddr {
    pub family: u16,
    pub port: u16,
    pub scope_id: u32,
    pub addr: [u8; 16],
}
static_assert_size!(SockAddr, 24);

impl SockAddr {
    pub const fn zeroed() -> Self {
        SockAddr { family: 0, port: 0, scope_id: 0, addr: [0; 16] }
    }
    pub fn v4(ip: [u8; 4], port: u16) -> Self {
        let mut addr = [0u8; 16];
        addr[..4].copy_from_slice(&ip);
        SockAddr { family: AF_INET as u16, port, scope_id: 0, addr }
    }
    pub fn v6(ip: [u8; 16], port: u16) -> Self {
        SockAddr { family: AF_INET6 as u16, port, scope_id: 0, addr: ip }
    }
    pub fn is_v6(&self) -> bool {
        self.family == AF_INET6 as u16
    }
    pub fn ip4(&self) -> [u8; 4] {
        [self.addr[0], self.addr[1], self.addr[2], self.addr[3]]
    }
}

/// `sock_ctl` operations.
pub const SOCK_CTL_NONBLOCK: u64 = 0;
pub const SOCK_CTL_RCVTIMEO: u64 = 1;
pub const SOCK_CTL_SHUTDOWN: u64 = 2;
pub const SOCK_CTL_POLL: u64 = 3;
/// `sock_ctl(.., SOCK_CTL_SHUTDOWN, how)` bits.
pub const SHUT_RD: u64 = 1;
pub const SHUT_WR: u64 = 2;
/// `SOCK_CTL_POLL` result bits.
pub const SOCK_POLL_IN: i64 = 1; // data (or EOF) readable / connection to accept
pub const SOCK_POLL_OUT: i64 = 2; // send buffer has room
pub const SOCK_POLL_HUP: i64 = 4; // peer closed its side (EOF after buffered data)
pub const SOCK_POLL_ERR: i64 = 8; // reset / refused / timed out

/// TCP states as reported in `NetSockInfo::state`.
pub const TCP_CLOSED: u8 = 0;
pub const TCP_LISTEN: u8 = 1;
pub const TCP_SYN_SENT: u8 = 2;
pub const TCP_SYN_RCVD: u8 = 3;
pub const TCP_ESTABLISHED: u8 = 4;
pub const TCP_FIN_WAIT1: u8 = 5;
pub const TCP_FIN_WAIT2: u8 = 6;
pub const TCP_CLOSE_WAIT: u8 = 7;
pub const TCP_CLOSING: u8 = 8;
pub const TCP_LAST_ACK: u8 = 9;
pub const TCP_TIME_WAIT: u8 = 10;

/// Name of a `TCP_*` state code (netstat).
pub fn tcp_state_name(s: u8) -> &'static str {
    match s {
        TCP_LISTEN => "LISTEN",
        TCP_SYN_SENT => "SYN_SENT",
        TCP_SYN_RCVD => "SYN_RCVD",
        TCP_ESTABLISHED => "ESTABLISHED",
        TCP_FIN_WAIT1 => "FIN_WAIT1",
        TCP_FIN_WAIT2 => "FIN_WAIT2",
        TCP_CLOSE_WAIT => "CLOSE_WAIT",
        TCP_CLOSING => "CLOSING",
        TCP_LAST_ACK => "LAST_ACK",
        TCP_TIME_WAIT => "TIME_WAIT",
        _ => "CLOSED",
    }
}

/// One socket as listed by `net_sockets` (netstat). Addresses use the
/// `SockAddr` convention (IPv4 in the first 4 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NetSockInfo {
    pub id: u32,
    /// 6 = TCP, 17 = UDP.
    pub proto: u8,
    /// 4 or 6.
    pub family: u8,
    /// `TCP_*` state (UDP: 0 unbound/closed, 4 bound).
    pub state: u8,
    /// bit0 = orphaned (closed by its owner, still finishing), bit1 = not yet
    /// accepted (queued on a listener).
    pub flags: u8,
    pub local_port: u16,
    pub remote_port: u16,
    pub local_addr: [u8; 16],
    pub remote_addr: [u8; 16],
    /// Bytes waiting to be read / waiting to be sent or acknowledged.
    pub rx_queued: u32,
    pub tx_queued: u32,
    /// Owning pid (0 = kernel / orphaned).
    pub pid: u32,
}
static_assert_size!(NetSockInfo, 56);

impl NetSockInfo {
    pub const fn zeroed() -> Self {
        NetSockInfo {
            id: 0,
            proto: 0,
            family: 0,
            state: 0,
            flags: 0,
            local_port: 0,
            remote_port: 0,
            local_addr: [0; 16],
            remote_addr: [0; 16],
            rx_queued: 0,
            tx_queued: 0,
            pid: 0,
        }
    }
}

/// One IPv6 address record from `net_addrs6`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NetAddr6 {
    pub iface: [u8; 16],
    pub addr: [u8; 16],
    pub prefix_len: u8,
    /// `ADDR6_SCOPE_*`.
    pub scope: u8,
    /// `ADDR6_F_*`.
    pub flags: u8,
    pub _pad: u8,
    /// Remaining valid lifetime in seconds (u32::MAX = forever).
    pub valid_secs: u32,
}
static_assert_size!(NetAddr6, 40);

pub const ADDR6_SCOPE_GLOBAL: u8 = 0;
pub const ADDR6_SCOPE_LINK: u8 = 1;
pub const ADDR6_SCOPE_HOST: u8 = 2;
/// Address configured by SLAAC from a router advertisement.
pub const ADDR6_F_AUTOCONF: u8 = 1;
/// Not an interface address: the default router (from an RA).
pub const ADDR6_F_ROUTER: u8 = 2;
/// Not an interface address: a DNS server learned from an RA (RDNSS).
pub const ADDR6_F_DNS: u8 = 4;

impl NetAddr6 {
    pub const fn zeroed() -> Self {
        NetAddr6 { iface: [0; 16], addr: [0; 16], prefix_len: 0, scope: 0, flags: 0, _pad: 0, valid_secs: 0 }
    }
    pub fn iface_bytes(&self) -> &[u8] {
        let len = self.iface.iter().position(|&b| b == 0).unwrap_or(self.iface.len());
        &self.iface[..len]
    }
}

// ── Sockets wave 3: sendto/recvfrom, options, poll, AF_UNIX, stats (306-311) ──

/// Local (AF_UNIX) sockets: `socket(AF_UNIX, SOCK_STREAM | SOCK_DGRAM, 0)`.
pub const AF_UNIX: u64 = 1;

/// AF_UNIX address for `sock_unix` / `sendto` / `recvfrom`. `path` is
/// NUL-terminated (or fills all 108 bytes). Names live in a kernel-wide
/// abstract namespace (no filesystem node is created); a socketpair or an
/// unbound sender has an empty path.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SockAddrUn {
    pub family: u16,
    pub path: [u8; 108],
}
static_assert_size!(SockAddrUn, 110);

impl SockAddrUn {
    pub const fn zeroed() -> Self {
        SockAddrUn { family: AF_UNIX as u16, path: [0; 108] }
    }
    pub fn new(path: &[u8]) -> Self {
        let mut a = Self::zeroed();
        let n = path.len().min(107);
        a.path[..n].copy_from_slice(&path[..n]);
        a
    }
    pub fn path_bytes(&self) -> &[u8] {
        let len = self.path.iter().position(|&b| b == 0).unwrap_or(self.path.len());
        &self.path[..len]
    }
}

/// `recvfrom` flags.
pub const MSG_PEEK: u64 = 0x2;
pub const MSG_DONTWAIT: u64 = 0x40;

/// `sockopt` levels.
pub const SOL_SOCKET: u64 = 1;
pub const IPPROTO_IP: u64 = 0;
pub const IPPROTO_TCP: u64 = 6;
/// `SOL_SOCKET` options.
pub const SO_REUSEADDR: u64 = 2;
/// Read-only: `SOCK_STREAM` / `SOCK_DGRAM`.
pub const SO_TYPE: u64 = 3;
/// Read-only: pending socket error as a positive errno (cleared by reading).
pub const SO_ERROR: u64 = 4;
/// Read-only: buffer capacities in bytes.
pub const SO_SNDBUF: u64 = 7;
pub const SO_RCVBUF: u64 = 8;
pub const SO_KEEPALIVE: u64 = 9;
/// Milliseconds (0 = wait forever).
pub const SO_RCVTIMEO: u64 = 20;
pub const SO_SNDTIMEO: u64 = 21;
/// `IPPROTO_TCP` options. TCP_NODELAY defaults to 1 on MikroOS (no Nagle);
/// setting 0 enables Nagle's algorithm. KEEP* values are seconds / a count.
pub const TCP_NODELAY: u64 = 1;
pub const TCP_KEEPIDLE: u64 = 4;
pub const TCP_KEEPINTVL: u64 = 5;
pub const TCP_KEEPCNT: u64 = 6;
/// `IPPROTO_IP` options. IP_TTL = unicast TTL for UDP datagrams (1..255).
pub const IP_TTL: u64 = 2;
/// Read-only: the last ICMP error reported to this socket, packed as
/// `src_ipv4 (bits 0..32, big-endian packed) | type << 32 | code << 40 |
/// 1 << 48` (0 = none). Reading clears it. Used by `traceroute`.
pub const IP_RECVERR: u64 = 11;

/// One `poll` entry (Linux `struct pollfd` layout).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct PollFd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}
static_assert_size!(PollFd, 8);

pub const POLLIN: i16 = 0x01;
pub const POLLPRI: i16 = 0x02;
pub const POLLOUT: i16 = 0x04;
pub const POLLERR: i16 = 0x08;
pub const POLLHUP: i16 = 0x10;
pub const POLLNVAL: i16 = 0x20;

/// Per-socket traffic counters from `net_stats(1, ..)`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NetSockStats {
    pub id: u32,
    /// 6 = TCP, 17 = UDP, 0 = AF_UNIX.
    pub proto: u8,
    /// 4, 6, or 1 (AF_UNIX).
    pub family: u8,
    pub _pad: u16,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    /// Datagrams dropped on a full receive queue / segments dropped.
    pub drops: u64,
    /// TCP segments retransmitted.
    pub retrans: u64,
}
static_assert_size!(NetSockStats, 56);

impl NetSockStats {
    pub const fn zeroed() -> Self {
        NetSockStats { id: 0, proto: 0, family: 0, _pad: 0, rx_packets: 0, tx_packets: 0, rx_bytes: 0, tx_bytes: 0, drops: 0, retrans: 0 }
    }
}

/// Protocol counters returned by `net_stats(0, ..)`, in this order (indices
/// are stable; new counters are only ever appended).
pub const NET_STAT_NAMES: [&str; 36] = [
    "Ip.InReceives",
    "Ip.InHdrErrors",
    "Ip.InDelivers",
    "Ip.OutRequests",
    "Ip.FragCreates",
    "Ip.FragOKs",
    "Ip.FragFails",
    "Ip.ReasmReqds",
    "Ip.ReasmOKs",
    "Ip.ReasmFails",
    "Ip.ReasmTimeout",
    "Ip.InUnknownProtos",
    "Icmp.InMsgs",
    "Icmp.InDestUnreachs",
    "Icmp.InTimeExcds",
    "Icmp.InEchos",
    "Icmp.InEchoReps",
    "Icmp.OutMsgs",
    "Icmp.OutDestUnreachs",
    "Icmp.OutTimeExcds",
    "Icmp.OutEchoReps",
    "Udp.InDatagrams",
    "Udp.NoPorts",
    "Udp.InErrors",
    "Udp.OutDatagrams",
    "Udp.RcvbufErrors",
    "Tcp.ActiveOpens",
    "Tcp.PassiveOpens",
    "Tcp.AttemptFails",
    "Tcp.EstabResets",
    "Tcp.InSegs",
    "Tcp.OutSegs",
    "Tcp.RetransSegs",
    "Tcp.OutRsts",
    "Tcp.KeepAliveProbes",
    "Tcp.KeepAliveDrops",
];
pub const NET_STAT_COUNT: usize = NET_STAT_NAMES.len();
